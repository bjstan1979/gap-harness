#[path = "codex_catalog.rs"]
mod catalog;
#[path = "codex_wire.rs"]
mod wire;
#[path = "codex_write.rs"]
mod write;
#[path = "codex_ws.rs"]
mod ws;

#[cfg(test)]
use catalog::{
    BUILTIN_CATALOG_MS, builtin_codex_models, merge_codex_catalogs, normalize_reasoning_effort,
};
#[path = "codex_efforts.rs"]
mod efforts;
pub(crate) fn raw_edit_enabled() -> bool {
    write::enabled()
}

pub use catalog::{cap_context_window, context_window_for, list_codex_models};
pub use efforts::thinking_levels;
#[path = "codex_timing.rs"]
mod timing;
use wire::{build_codex_responses_body, clamp_prompt_cache_key, parse_responses_sse_stream};
use ws::{CodexWsPool, WsStreamOutcome, WsStreamRequest, resolve_codex_ws_url};

use crate::provider::auth_store::{AuthStore, OAuthEntry, decode_jwt_payload, now_epoch_ms};
#[cfg(test)]
use crate::provider::types::ChatMessage;
use crate::provider::types::{ChatRequest, ModelInfo, StreamEvent};
use anyhow::{Context, Result, anyhow, bail};
use base64::Engine as _;
use reqwest::header::{HeaderMap, HeaderValue};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::mpsc;

const CLIENT_ID: &str = "app_EMoamEEZ73f0CkXaXp7hrann";
const AUTHORIZE_URL: &str = "https://auth.openai.com/oauth/authorize";
const TOKEN_URL: &str = "https://auth.openai.com/oauth/token";
const REDIRECT_URI: &str = "http://localhost:1455/auth/callback";
const DEVICE_USER_CODE_URL: &str = "https://auth.openai.com/api/accounts/deviceauth/usercode";
const DEVICE_TOKEN_URL: &str = "https://auth.openai.com/api/accounts/deviceauth/token";
const DEVICE_VERIFICATION_URI: &str = "https://auth.openai.com/codex/device";
const DEVICE_REDIRECT_URI: &str = "https://auth.openai.com/deviceauth/callback";
const SCOPE: &str = "openid profile email offline_access";
const JWT_CLAIM_PATH: &str = "https://api.openai.com/auth";
const DEFAULT_CODEX_BASE_URL: &str = "https://chatgpt.com/backend-api";

fn codex_user_agent() -> String {
    format!(
        "gap-harness/{} ({}; {})",
        env!("CARGO_PKG_VERSION"),
        std::env::consts::OS,
        std::env::consts::ARCH,
    )
}

fn oauth_callback_host() -> String {
    std::env::var("GAP_OAUTH_CALLBACK_HOST")
        .or_else(|_| std::env::var("PI_OAUTH_CALLBACK_HOST"))
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "127.0.0.1".into())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QuotaWindow {
    pub used_percent: u8,
    pub window_seconds: u64,
    pub reset_after_seconds: Option<u64>,
}

impl QuotaWindow {
    pub fn remaining_percent(&self) -> u8 {
        100u8.saturating_sub(self.used_percent.min(100))
    }

    pub fn label(&self) -> String {
        format_quota_window_label(self.window_seconds)
    }

    pub fn format_compact(&self) -> String {
        let lbl = self.label();
        let rem = self.remaining_percent();
        match self.reset_after_seconds {
            Some(secs) if secs > 0 => format!("{lbl} {rem}% left ({})", format_quota_reset(secs)),
            _ => format!("{lbl} {rem}% left"),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AccountQuota {
    pub plan_type: Option<String>,
    pub limit_reached: bool,
    pub primary: Option<QuotaWindow>,
    pub secondary: Option<QuotaWindow>,
}

impl AccountQuota {
    pub fn format_summary(&self) -> String {
        let mut parts = Vec::new();
        if let Some(w) = &self.primary {
            parts.push(w.format_compact());
        }
        if let Some(w) = &self.secondary {
            parts.push(w.format_compact());
        }
        if parts.is_empty() {
            if self.limit_reached {
                "limit reached".into()
            } else {
                "quota ok".into()
            }
        } else {
            parts.join(" · ")
        }
    }
}

pub fn format_quota_window_label(seconds: u64) -> String {
    if seconds == 0 {
        return "win".into();
    }
    if seconds.is_multiple_of(86_400) {
        format!("{}d", seconds / 86_400)
    } else if seconds.is_multiple_of(3_600) {
        format!("{}h", seconds / 3_600)
    } else if seconds.is_multiple_of(60) {
        format!("{}m", seconds / 60)
    } else {
        format!("{seconds}s")
    }
}

pub fn format_quota_reset(seconds: u64) -> String {
    if seconds < 60 {
        return "<1m".into();
    }
    let mins = seconds / 60;
    if mins < 60 {
        return format!("{mins}m");
    }
    let hours = mins / 60;
    let rem_mins = mins % 60;
    if hours < 24 {
        return if rem_mins == 0 {
            format!("{hours}h")
        } else {
            format!("{hours}h{rem_mins:02}m")
        };
    }
    let days = hours / 24;
    let rem_hours = hours % 24;
    if rem_hours == 0 {
        format!("{days}d")
    } else {
        format!("{days}d{rem_hours}h")
    }
}

fn parse_quota_window(v: &Value) -> Option<QuotaWindow> {
    let used = v.get("used_percent").and_then(Value::as_u64)?;
    let window_seconds = v
        .get("limit_window_seconds")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let reset_after_seconds = v.get("reset_after_seconds").and_then(Value::as_u64);
    Some(QuotaWindow {
        used_percent: used.min(100) as u8,
        window_seconds,
        reset_after_seconds,
    })
}

pub fn parse_codex_quota(body: &Value) -> Option<AccountQuota> {
    let rl = body.get("rate_limit")?;
    let primary = rl.get("primary_window").and_then(parse_quota_window);
    let secondary = rl.get("secondary_window").and_then(parse_quota_window);
    let limit_reached = rl
        .get("limit_reached")
        .and_then(Value::as_bool)
        .unwrap_or(false)
        || rl.get("allowed").and_then(Value::as_bool) == Some(false);
    let plan_type = body
        .get("plan_type")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    if primary.is_none() && secondary.is_none() && !limit_reached {
        return None;
    }
    Some(AccountQuota {
        plan_type,
        limit_reached,
        primary,
        secondary,
    })
}

#[derive(Debug)]
struct VerbosityRefused;

impl std::fmt::Display for VerbosityRefused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Codex rejected text.verbosity")
    }
}

fn verbosity_refused(event: &Value) -> bool {
    let error = event.pointer("/response/error").unwrap_or(&event["error"]);
    let message = error["message"]
        .as_str()
        .unwrap_or_default()
        .to_ascii_lowercase();
    let unsupported = matches!(
        error["code"].as_str(),
        Some("unsupported_parameter" | "unknown_parameter")
    );
    let named = match error["param"].as_str() {
        Some(param) => param == "text.verbosity",
        None => message.contains("'text.verbosity'") || message.contains("\"text.verbosity\""),
    };
    named
        && (unsupported
            || (error["type"] == "invalid_request_error"
                && (message.contains("unsupported parameter")
                    || message.contains("not supported")
                    || message.contains("unknown parameter"))))
}

fn extract_account(c: &OAuthEntry) -> Result<String> {
    extract_chatgpt_account_id(&c.access)
        .or_else(|| c.extra.get("accountId")?.as_str().map(str::to_owned))
        .ok_or_else(|| anyhow!("Failed to extract chatgpt_account_id from Codex JWT"))
}

type Refusals = std::sync::Arc<std::sync::Mutex<std::collections::HashSet<(String, String)>>>;

#[derive(Clone)]
pub struct CodexProvider {
    base_url: String,
    pub(super) auth_store: AuthStore,
    http: reqwest::Client,
    ws_pool: CodexWsPool,
    // Endpoint is fixed per provider; isolate by account and model within it.
    refused_verbosity: Refusals,
}

impl CodexProvider {
    pub fn new(auth_store: AuthStore) -> Result<Self> {
        let base_url = std::env::var("CODEX_BASE_URL")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| DEFAULT_CODEX_BASE_URL.into());
        let http = super::timing::http()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(Duration::from_secs(15))
            .tcp_keepalive(Some(Duration::from_secs(30)))
            .tcp_keepalive_interval(Some(Duration::from_secs(10)))
            .pool_idle_timeout(Some(Duration::from_secs(45)))
            .build()?;
        Ok(Self {
            base_url,
            auth_store,
            http,
            ws_pool: CodexWsPool::new(),
            refused_verbosity: Refusals::default(),
        })
    }

    pub fn release_session_ws(&self, session_id: &str) {
        if let Some(key) = clamp_prompt_cache_key(session_id) {
            self.ws_pool.release_session(&key);
        }
    }

    pub async fn prewarm_ws(&self, cache_route_id: &str) {
        let Some(route) = clamp_prompt_cache_key(cache_route_id) else {
            return;
        };
        let url = self.resolve_url();
        let Some(ws_url) = resolve_codex_ws_url(&url) else {
            return;
        };
        let Ok((_, cred)) = self.ensure_fresh_cred().await else {
            return;
        };
        let Ok(account_id) = extract_account(&cred) else {
            return;
        };
        let mut headers = HeaderMap::new();
        let Ok(auth) = HeaderValue::from_str(&format!("Bearer {}", cred.access)) else {
            return;
        };
        let Ok(acct) = HeaderValue::from_str(&account_id) else {
            return;
        };
        headers.insert("authorization", auth);
        headers.insert("chatgpt-account-id", acct);
        headers.insert("originator", HeaderValue::from_static("pi"));
        if let Ok(ua) = HeaderValue::from_str(&codex_user_agent()) {
            headers.insert("user-agent", ua);
        }
        if let Ok(sid) = HeaderValue::from_str(&route) {
            headers.insert("session-id", sid);
        }
        let req_id = uuid::Uuid::now_v7().to_string();
        if let Ok(v) = HeaderValue::from_str(&req_id) {
            headers.insert("x-client-request-id", v);
        }
        self.ws_pool
            .prewarm(&ws_url, &headers, &account_id, &route)
            .await;
    }

    pub fn refresh_efforts_if_stale(&self) {
        if !efforts::fresh() {
            let client = self.clone();
            tokio::spawn(async move {
                let _ = client.fetch_live_models().await;
            });
        }
    }

    pub async fn list_models(&self) -> Vec<ModelInfo> {
        if let Ok(live) = self.fetch_live_models().await
            && !live.is_empty()
        {
            return live;
        }
        list_codex_models()
    }

    /// Concurrently fetches 5-hour and 7-day Codex usage quotas for all saved accounts.
    pub async fn fetch_all_account_quotas(
        auth_store: AuthStore,
    ) -> std::collections::HashMap<String, AccountQuota> {
        let Ok(provider) = Self::new(auth_store.clone()) else {
            return std::collections::HashMap::new();
        };
        let Ok(entries) = auth_store.list_account_entries("openai-codex") else {
            return std::collections::HashMap::new();
        };
        let futs = entries.into_iter().map(|(name, entry)| {
            let p = provider.clone();
            let store = auth_store.clone();
            async move {
                let quota = p
                    .fetch_account_quota(&store, &name, entry)
                    .await
                    .ok()
                    .flatten();
                (name, quota)
            }
        });
        futures::future::join_all(futs)
            .await
            .into_iter()
            .filter_map(|(name, q)| q.map(|quota| (name, quota)))
            .collect()
    }

    fn usage_url(&self) -> String {
        let norm = self.base_url.trim_end_matches('/');
        if let Some(prefix) = norm.strip_suffix("/codex/responses") {
            format!("{prefix}/wham/usage")
        } else if let Some(prefix) = norm.strip_suffix("/codex") {
            format!("{prefix}/wham/usage")
        } else {
            format!("{norm}/wham/usage")
        }
    }

    pub(crate) async fn quota_for(&self, name: &str) -> Option<AccountQuota> {
        let (_, entry) = self
            .auth_store
            .list_account_entries("openai-codex")
            .ok()?
            .into_iter()
            .find(|(n, _)| n == name)?;
        self.fetch_account_quota(&self.auth_store, name, entry)
            .await
            .ok()
            .flatten()
    }

    async fn fetch_account_quota(
        &self,
        store: &AuthStore,
        name: &str,
        mut entry: OAuthEntry,
    ) -> Result<Option<AccountQuota>> {
        let rotate = |old| refresh_codex_token(&self.http, old);
        if entry.is_expiring(now_epoch_ms()) && !entry.refresh.is_empty() {
            entry = store
                .refresh_profile("openai-codex", name, &entry, false, rotate)
                .await?;
        }
        let account_id = extract_chatgpt_account_id(&entry.access)
            .or_else(|| {
                entry
                    .extra
                    .get("accountId")
                    .and_then(|v| v.as_str())
                    .map(str::to_owned)
            })
            .ok_or_else(|| anyhow!("Missing chatgpt_account_id"))?;
        let url = self.usage_url();
        let mut resp = self
            .http
            .get(&url)
            .header("authorization", format!("Bearer {}", entry.access))
            .header("chatgpt-account-id", &account_id)
            .header("originator", "pi")
            .header("accept", "application/json")
            .timeout(Duration::from_secs(8))
            .send()
            .await?;
        if matches!(resp.status().as_u16(), 401 | 403) && !entry.refresh.is_empty() {
            if let Ok(refreshed) = store
                .refresh_profile("openai-codex", name, &entry, true, rotate)
                .await
            {
                let next_acc = extract_chatgpt_account_id(&refreshed.access).unwrap_or(account_id);
                resp = self
                    .http
                    .get(&url)
                    .header("authorization", format!("Bearer {}", refreshed.access))
                    .header("chatgpt-account-id", next_acc)
                    .header("originator", "pi")
                    .header("accept", "application/json")
                    .timeout(Duration::from_secs(8))
                    .send()
                    .await?;
            }
        }
        if !resp.status().is_success() {
            bail!("Codex usage HTTP {}", resp.status());
        }
        let body: Value = resp.json().await?;
        Ok(parse_codex_quota(&body))
    }

    async fn fetch_live_models(&self) -> Result<Vec<ModelInfo>> {
        let (_key, cred) = self.ensure_fresh_cred().await?;
        let account_id = extract_chatgpt_account_id(&cred.access)
            .or_else(|| {
                cred.extra
                    .get("accountId")
                    .and_then(|v| v.as_str())
                    .map(|s| s.to_string())
            })
            .ok_or_else(|| anyhow!("Missing chatgpt_account_id"))?;
        let norm = self.base_url.trim_end_matches('/');
        let models_url = if let Some(prefix) = norm.strip_suffix("/codex/responses") {
            format!("{prefix}/codex/models")
        } else if norm.ends_with("/codex") {
            format!("{norm}/models")
        } else {
            format!("{norm}/codex/models")
        };
        let resp = self
            .http
            .get(&models_url)
            .query(&[("client_version", "0.180.0")])
            .header("authorization", format!("Bearer {}", cred.access))
            .header("chatgpt-account-id", &account_id)
            .header("originator", "pi")
            .header("accept", "application/json")
            .timeout(Duration::from_secs(8))
            .send()
            .await?;
        if !resp.status().is_success() {
            bail!("Codex models HTTP {}", resp.status());
        }
        let body: Value = resp.json().await?;
        let arr = body
            .get("models")
            .and_then(Value::as_array)
            .ok_or_else(|| anyhow!("Missing models array"))?;
        efforts::save(norm, &account_id, arr);
        let mut out = Vec::new();
        for item in arr {
            let Some(slug) = item
                .get("slug")
                .or_else(|| item.get("id"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            else {
                continue;
            };
            if item
                .get("visibility")
                .and_then(Value::as_str)
                .is_some_and(|v| v.eq_ignore_ascii_case("hide"))
                || item.get("supported_in_api").and_then(Value::as_bool) == Some(false)
            {
                continue;
            }
            let name = item
                .get("display_name")
                .or_else(|| item.get("name"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or(slug)
                .to_owned();
            let raw_context_window = item
                .get("context_window")
                .or_else(|| item.get("max_context_tokens"))
                .and_then(Value::as_u64)
                .filter(|&v| v > 0)
                .map(|v| v as usize)
                .or_else(|| context_window_for(slug))
                .unwrap_or(272_000);
            let context_window = cap_context_window(slug, raw_context_window);
            let max_output_tokens = item
                .get("max_output_tokens")
                .and_then(Value::as_u64)
                .filter(|&v| v > 0)
                .map(|v| v as usize)
                .unwrap_or(128_000);
            out.push(ModelInfo {
                id: slug.to_owned(),
                name,
                provider: crate::provider::types::ProviderKind::Codex,
                context_window,
                max_output_tokens,
                supports_reasoning: true,
            });
        }
        Ok(out)
    }

    fn resolve_url(&self) -> String {
        let norm = self.base_url.trim_end_matches('/');
        if norm.ends_with("/codex/responses") {
            norm.to_string()
        } else if norm.ends_with("/codex") {
            format!("{norm}/responses")
        } else {
            format!("{norm}/codex/responses")
        }
    }

    async fn ensure_fresh_cred(&self) -> Result<(String, OAuthEntry)> {
        let (key, _) = self
            .auth_store
            .get_codex_oauth()
            .ok_or_else(|| anyhow!("Codex not authenticated — run /login codex"))?;
        let http = self.http.clone();
        let entry = self
            .auth_store
            .ensure_fresh_oauth(&key, move |old| async move {
                refresh_codex_token(&http, old).await
            })
            .await?;
        Ok((key, entry))
    }

    pub async fn login_browser<F>(
        &self,
        account_name: Option<&str>,
        on_url: F,
    ) -> Result<(String, OAuthEntry)>
    where
        F: FnOnce(&str),
    {
        let (verifier, challenge) = generate_pkce();
        let state = uuid::Uuid::new_v4().simple().to_string();
        let auth_url = format!(
            "{AUTHORIZE_URL}?response_type=code&client_id={CLIENT_ID}&redirect_uri={}&scope={}&code_challenge={challenge}&code_challenge_method=S256&state={state}&id_token_add_organizations=true&codex_cli_simplified_flow=true&originator=pi",
            urlencoding_simple(REDIRECT_URI),
            urlencoding_simple(SCOPE),
        );

        let bind_addr = format!("{}:1455", oauth_callback_host());
        let listener = TcpListener::bind(&bind_addr)
            .await
            .with_context(|| format!("Failed to bind {bind_addr} for Codex OAuth callback"))?;
        on_url(&auth_url);

        let (code, got_state) =
            tokio::time::timeout(Duration::from_secs(300), wait_for_oauth_callback(listener))
                .await
                .context("Codex OAuth browser callback timed out")??;

        if got_state.as_deref() != Some(state.as_str()) {
            bail!("Codex OAuth state mismatch");
        }

        let entry = exchange_codex_code(&self.http, &code, &verifier, REDIRECT_URI).await?;
        let saved_name = self
            .auth_store
            .save_account("openai-codex", account_name, &entry)
            .await?;
        Ok((saved_name, entry))
    }

    pub async fn login_device_code<F>(
        &self,
        account_name: Option<&str>,
        on_prompt: F,
    ) -> Result<(String, OAuthEntry)>
    where
        F: FnOnce(&str, &str),
    {
        let raw_resp = self
            .http
            .post(DEVICE_USER_CODE_URL)
            .json(&json!({ "client_id": CLIENT_ID }))
            .send()
            .await?;
        if raw_resp.status().as_u16() == 404 {
            bail!(
                "OpenAI Codex device code login is not enabled for this server. Use browser login or verify the server URL."
            );
        }
        let raw_resp = super::check_status(raw_resp)
            .await
            .context("OpenAI Codex device code request failed")?;
        let resp: Value = raw_resp.json().await?;

        let device_auth_id = resp
            .get("device_auth_id")
            .and_then(|v| v.as_str())
            .ok_or_else(|| anyhow!("Missing device_auth_id: {resp}"))?
            .to_string();
        let user_code = resp
            .get("user_code")
            .and_then(|v| v.as_str())
            .ok_or_else(|| anyhow!("Missing user_code: {resp}"))?
            .to_string();
        let interval_sec = resp
            .get("interval")
            .and_then(|v| {
                v.as_u64()
                    .or_else(|| v.as_str().and_then(|s| s.parse().ok()))
            })
            .unwrap_or(5);

        on_prompt(DEVICE_VERIFICATION_URI, &user_code);

        let deadline = Instant::now() + Duration::from_secs(15 * 60);
        let mut sleep_secs = interval_sec.max(2);
        while Instant::now() < deadline {
            let r = self
                .http
                .post(DEVICE_TOKEN_URL)
                .json(&json!({ "device_auth_id": device_auth_id, "user_code": user_code }))
                .send()
                .await?;
            if r.status().is_success() {
                let j: Value = r.json().await?;
                let code = j
                    .get("authorization_code")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| anyhow!("Missing authorization_code"))?;
                let verifier = j
                    .get("code_verifier")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| anyhow!("Missing code_verifier"))?;
                let entry =
                    exchange_codex_code(&self.http, code, verifier, DEVICE_REDIRECT_URI).await?;
                let saved_name = self
                    .auth_store
                    .save_account("openai-codex", account_name, &entry)
                    .await?;
                return Ok((saved_name, entry));
            }
            let status = r.status().as_u16();
            if status != 403 && status != 404 {
                let body = r.text().await.unwrap_or_default();
                let err_code = serde_json::from_str::<Value>(&body).ok().and_then(|j| {
                    j.get("error").and_then(|e| {
                        e.as_str()
                            .or_else(|| e.get("code").and_then(Value::as_str))
                            .map(str::to_owned)
                    })
                });
                let is_slow_down =
                    err_code.as_deref() == Some("slow_down") || body.contains("slow_down");
                let is_pending = matches!(
                    err_code.as_deref(),
                    Some("deviceauth_authorization_pending" | "authorization_pending")
                ) || body.contains("authorization_pending");
                if is_slow_down {
                    sleep_secs = (sleep_secs + 5).min(30);
                } else if !is_pending {
                    bail!("Codex device auth failed ({status}): {body}");
                }
            }
            tokio::time::sleep(Duration::from_secs(sleep_secs)).await;
        }
        bail!("Codex device code login timed out")
    }

    pub async fn stream_chat(
        &self,
        req: ChatRequest,
        tx: mpsc::UnboundedSender<StreamEvent>,
        probe: Option<&crate::provider::cache_trace::Probe>,
    ) -> Result<()> {
        let auth = self.ensure_fresh_cred().await?;
        let key = (extract_account(&auth.1)?, req.model.clone());
        let refused = || {
            self.refused_verbosity
                .lock()
                .unwrap_or_else(|e| e.into_inner())
        };
        let mut body = build_codex_responses_body(&req);
        // Compaction has no tools and should not get a shorter summary.
        let level = if req.tools.is_empty() || refused().contains(&key) {
            None
        } else {
            efforts::verbosity(&self.base_url, &key.0, &key.1)
        };
        if let Some(level) = &level {
            body["text"] = json!({"verbosity":level});
        }
        let result = self.stream_once(&req, auth, body, tx.clone(), probe).await;
        if level.is_some() && result.as_ref().is_err_and(|e| e.is::<VerbosityRefused>()) {
            refused().insert(key);
            let auth = self.ensure_fresh_cred().await?;
            return self
                .stream_once(&req, auth, build_codex_responses_body(&req), tx, probe)
                .await;
        }
        result
    }

    async fn stream_once(
        &self,
        req: &ChatRequest,
        (cred_key, mut cred): (String, OAuthEntry),
        mut body: Value,
        tx: mpsc::UnboundedSender<StreamEvent>,
        probe: Option<&crate::provider::cache_trace::Probe>,
    ) -> Result<()> {
        if let Some(probe) = probe {
            probe.observe(&body);
        }
        let url = self.resolve_url();
        // Local WS pool key stays per-actor (`req.session_id`) so parallel subagents
        // each keep their own dedicated WebSocket + `previous_response_id` delta chain.
        // The wire `session-id` header carries `effective_prompt_cache_key()` so the
        // WS upgrade L7 router pins sibling workers onto the same KV-cache shard.
        let ws_pool_key = clamp_prompt_cache_key(&req.session_id);
        let cache_route_id = clamp_prompt_cache_key(req.effective_prompt_cache_key());
        let user_agent = codex_user_agent();

        let build_headers = |c: &OAuthEntry, client_request_id: &str| -> Result<HeaderMap> {
            let account_id = extract_account(c)?;
            let mut headers = HeaderMap::new();
            headers.insert(
                "authorization",
                HeaderValue::from_str(&format!("Bearer {}", c.access))?,
            );
            headers.insert("chatgpt-account-id", HeaderValue::from_str(&account_id)?);
            headers.insert(
                "openai-beta",
                HeaderValue::from_static("responses=experimental"),
            );
            headers.insert("originator", HeaderValue::from_static("pi"));
            if let Ok(ua) = HeaderValue::from_str(&user_agent) {
                headers.insert("user-agent", ua);
            }
            headers.insert("accept", HeaderValue::from_static("text/event-stream"));
            headers.insert("content-type", HeaderValue::from_static("application/json"));
            if let Some(ref sid) = cache_route_id
                && let Ok(v) = HeaderValue::from_str(sid)
            {
                headers.insert("session-id", v);
            }
            if !client_request_id.is_empty()
                && let Ok(v) = HeaderValue::from_str(client_request_id)
            {
                headers.insert("x-client-request-id", v);
            }
            Ok(headers)
        };

        // Preferred path matching Pi: persistent Codex WebSocket with `previous_response_id`
        // delta continuation, transparently falling back to SSE on pre-event transport failure.
        if self.ws_pool.should_try_ws(ws_pool_key.as_deref())
            && let Some(ws_url) = resolve_codex_ws_url(&url)
            && let Ok(account_id) = extract_account(&cred)
        {
            let ws_req_id = ws_pool_key
                .clone()
                .unwrap_or_else(|| uuid::Uuid::now_v7().to_string());
            if let Ok(ws_headers) = build_headers(&cred, &ws_req_id) {
                match self
                    .ws_pool
                    .stream(
                        WsStreamRequest {
                            ws_url: &ws_url,
                            headers: &ws_headers,
                            model: &req.model,
                            full_body: &body,
                            session_key: ws_pool_key.as_deref(),
                            cache_route_id: cache_route_id.as_deref(),
                            account_id: &account_id,
                        },
                        &tx,
                    )
                    .await?
                {
                    WsStreamOutcome::Completed => return Ok(()),
                    WsStreamOutcome::FallbackToSse => {}
                }
            }
        }

        // Fresh per-attempt client request ID on HTTP SSE so retries do not collide
        // with a stuck upstream request while keeping `session-id` stable for cache routing.
        let encoding = codex_body_encoding(&url);
        let send_post = |c: &OAuthEntry, req_id: &str, payload: &Value, enc: CodexBodyEncoding| {
            let http = self.http.clone();
            let url = url.clone();
            let headers_res = build_headers(c, req_id);
            let encoded_res = encode_codex_request_body(payload, enc);
            async move {
                let mut headers = headers_res?;
                let (bytes, content_encoding) = encoded_res?;
                if let Some(ce) = content_encoding {
                    headers.insert("content-encoding", HeaderValue::from_static(ce));
                }
                Ok::<reqwest::Response, anyhow::Error>(
                    http.post(&url).headers(headers).body(bytes).send().await?,
                )
            }
        };

        let sse_req_id = uuid::Uuid::now_v7().to_string();
        let timing = timing::start(timing::ping_enabled());
        let mut active_encoding = encoding;
        let mut resp = send_post(&cred, &sse_req_id, &body, active_encoding).await?;

        // Fallback to uncompressed JSON if an upstream proxy rejects Content-Encoding: zstd.
        if active_encoding == CodexBodyEncoding::Zstd && resp.status().as_u16() == 415 {
            active_encoding = CodexBodyEncoding::None;
            let retry_req_id = uuid::Uuid::now_v7().to_string();
            resp = send_post(&cred, &retry_req_id, &body, active_encoding).await?;
        }

        // 401/403 mid-flight single token refresh + retry
        if matches!(resp.status().as_u16(), 401 | 403) && !cred.refresh.is_empty() {
            let http = self.http.clone();
            match self
                .auth_store
                .replace_oauth(&cred_key, &cred, move |old| async move {
                    refresh_codex_token(&http, old).await
                })
                .await
            {
                Ok(next) => {
                    cred = next;
                    let retry_req_id = uuid::Uuid::now_v7().to_string();
                    resp = send_post(&cred, &retry_req_id, &body, active_encoding).await?;
                }
                Err(e) if super::retryable(&e) => return Err(e),
                Err(_) => {}
            }
        }

        // Some Codex gateways refuse an output limit. It only trims compaction
        // summaries, so losing it is better than losing compaction.
        if resp.status().as_u16() == 400 && body.get("max_output_tokens").is_some() {
            let text = resp.text().await.unwrap_or_default();
            if !text.contains("max_output_tokens") {
                bail!("HTTP 400 Bad Request: {text}");
            }
            if let Some(fields) = body.as_object_mut() {
                fields.remove("max_output_tokens");
            }
            let retry_req_id = uuid::Uuid::now_v7().to_string();
            resp = send_post(&cred, &retry_req_id, &body, active_encoding).await?;
        }

        if resp.status().as_u16() == 400 && body.pointer("/text/verbosity").is_some() {
            let text = resp.text().await.unwrap_or_default();
            let err = anyhow!("HTTP 400 Bad Request: {text}");
            if serde_json::from_str::<Value>(&text).is_ok_and(|v| verbosity_refused(&v)) {
                return Err(err.context(VerbosityRefused));
            }
            return Err(err);
        }
        let resp = super::check_status(resp).await?;
        let _ = tx.send(StreamEvent::Transport {
            name: "sse",
            delta: None,
        });
        let _ =
            parse_responses_sse_stream(&req.model, resp, tx, timing, write::offered(&body)).await?;
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CodexBodyEncoding {
    Zstd,
    None,
}

fn codex_body_encoding(url: &str) -> CodexBodyEncoding {
    if let Ok(raw) = std::env::var("GAP_CODEX_ENCODING") {
        return match raw.trim().to_ascii_lowercase().as_str() {
            "none" | "off" | "0" | "false" | "identity" => CodexBodyEncoding::None,
            _ => CodexBodyEncoding::Zstd,
        };
    }
    if is_loopback_http(url) {
        CodexBodyEncoding::None
    } else {
        CodexBodyEncoding::Zstd
    }
}

fn is_loopback_http(url: &str) -> bool {
    let Some(rest) = url.strip_prefix("http://") else {
        return false;
    };
    let host = rest.split(['/', '?', '#']).next().unwrap_or("");
    let host = host.split('@').next_back().unwrap_or(host);
    let host = if host.starts_with('[') {
        host.split(']').next().unwrap_or("").trim_start_matches('[')
    } else {
        host.split(':').next().unwrap_or("")
    };
    matches!(host, "127.0.0.1" | "localhost" | "::1")
}

fn encode_codex_request_body(
    body: &Value,
    encoding: CodexBodyEncoding,
) -> Result<(Vec<u8>, Option<&'static str>)> {
    let json_bytes = serde_json::to_vec(body)?;
    match encoding {
        CodexBodyEncoding::Zstd => match zstd::bulk::compress(&json_bytes, 3) {
            Ok(compressed) => Ok((compressed, Some("zstd"))),
            Err(_) => Ok((json_bytes, None)),
        },
        CodexBodyEncoding::None => Ok((json_bytes, None)),
    }
}

pub fn is_terminal_rate_limit_error(error_text: &str) -> bool {
    let lower = error_text.to_ascii_lowercase();
    [
        "gousagelimiterror",
        "freeusagelimiterror",
        "monthly usage limit reached",
        "usage_limit_reached",
        "usage limit has been reached",
        "usage_not_included",
        "plan_limit_reached",
        "available balance",
        "insufficient_quota",
        "out of budget",
        "quota exceeded",
        "billing",
    ]
    .iter()
    .any(|needle| lower.contains(needle))
}

pub(super) fn parse_retry_after_ms(headers: &HeaderMap) -> Option<u64> {
    if let Some(ms) = headers
        .get("retry-after-ms")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.trim().parse::<u64>().ok())
    {
        return Some(ms);
    }
    headers
        .get("retry-after")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| retry_after_secs(s.trim(), chrono::Utc::now()))
        .map(|secs| secs.saturating_mul(1000))
}

/// Seconds or an HTTP date.
fn retry_after_secs(value: &str, now: chrono::DateTime<chrono::Utc>) -> Option<u64> {
    value.parse().ok().or_else(|| {
        let at = chrono::DateTime::parse_from_rfc2822(value).ok()?;
        u64::try_from((at.to_utc() - now).num_seconds()).ok()
    })
}

pub fn extract_chatgpt_account_id(access_token: &str) -> Option<String> {
    let payload = decode_jwt_payload(access_token)?;
    payload
        .get(JWT_CLAIM_PATH)
        .and_then(|v| v.get("chatgpt_account_id"))
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string())
}

fn generate_pkce() -> (String, String) {
    let verifier = format!(
        "{}{}",
        uuid::Uuid::new_v4().simple(),
        uuid::Uuid::new_v4().simple()
    );
    let digest = Sha256::digest(verifier.as_bytes());
    let challenge = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(digest);
    (verifier, challenge)
}

fn urlencoding_simple(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char);
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

async fn wait_for_oauth_callback(listener: TcpListener) -> Result<(String, Option<String>)> {
    // Browsers open spare connections and ask for a favicon. Only a request for
    // the callback path is an answer; the caller bounds the total wait.
    loop {
        let (mut socket, _) = listener.accept().await?;
        let mut buf = vec![0u8; 8192];
        let read = tokio::time::timeout(Duration::from_secs(2), socket.read(&mut buf)).await;
        let Ok(Ok(n)) = read else { continue };
        let request = String::from_utf8_lossy(&buf[..n]).into_owned();
        let target = request.split_whitespace().nth(1).unwrap_or("");
        let (path, query) = target.split_once('?').unwrap_or((target, ""));
        let mut url = reqwest::Url::parse(REDIRECT_URI)?;
        url.set_query(Some(query));
        let (mut code, mut state, mut refusal) = (None, None, None);
        for (key, value) in url.query_pairs().filter(|(_, value)| !value.is_empty()) {
            match key.as_ref() {
                "code" => code = Some(value.into_owned()),
                "state" => state = Some(value.into_owned()),
                "error" => refusal = Some(value.into_owned()),
                _ => {}
            }
        }
        if path != "/auth/callback" || (code.is_none() && refusal.is_none()) {
            let _ = socket
                .write_all(
                    b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                )
                .await;
            continue;
        }
        let title = if code.is_some() {
            "login complete"
        } else {
            "login was refused"
        };
        let html = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nConnection: close\r\n\r\n<html><body><h2>gap-harness Codex {title}</h2><p>You can close this tab.</p></body></html>"
        );
        let _ = socket.write_all(html.as_bytes()).await;
        let _ = socket.shutdown().await;
        return match code {
            Some(code) => Ok((code, state)),
            None => bail!("Codex login was refused: {}", refusal.unwrap_or_default()),
        };
    }
}

async fn exchange_codex_code(
    http: &reqwest::Client,
    code: &str,
    verifier: &str,
    redirect_uri: &str,
) -> Result<OAuthEntry> {
    let resp = http
        .post(TOKEN_URL)
        .timeout(std::time::Duration::from_secs(15))
        .form(&[
            ("grant_type", "authorization_code"),
            ("client_id", CLIENT_ID),
            ("code", code),
            ("code_verifier", verifier),
            ("redirect_uri", redirect_uri),
        ])
        .send()
        .await?;
    read_codex_token_response(resp, None).await
}

async fn refresh_codex_token(http: &reqwest::Client, old: OAuthEntry) -> Result<OAuthEntry> {
    let resp = http
        .post(TOKEN_URL)
        .timeout(std::time::Duration::from_secs(15))
        .form(&[
            ("grant_type", "refresh_token"),
            ("refresh_token", old.refresh.as_str()),
            ("client_id", CLIENT_ID),
        ])
        .send()
        .await?;
    read_codex_token_response(resp, Some(old)).await
}

async fn read_codex_token_response(
    resp: reqwest::Response,
    previous: Option<OAuthEntry>,
) -> Result<OAuthEntry> {
    let resp = super::check_status(resp)
        .await
        .context("Codex token request failed")?;
    let j: Value = resp.json().await?;
    let access = j
        .get("access_token")
        .and_then(|v| v.as_str())
        .ok_or_else(|| anyhow!("Missing access_token in Codex token response"))?
        .to_string();
    let refresh = j
        .get("refresh_token")
        .and_then(|v| v.as_str())
        .map(str::to_string)
        // A server that does not rotate the token may leave it out (RFC 6749, 6).
        .or_else(|| previous.as_ref().map(|old| old.refresh.clone()))
        .ok_or_else(|| anyhow!("Missing refresh_token in Codex token response"))?;
    let expires_in = j.get("expires_in").and_then(|v| v.as_i64()).unwrap_or(3600);
    let mut extra = previous.map(|old| old.extra).unwrap_or_default();
    if let Some(acc) = extract_chatgpt_account_id(&access) {
        extra.insert("accountId".into(), json!(acc));
    }
    if let Some(payload) = decode_jwt_payload(&access) {
        if let Some(plan) = payload
            .get(JWT_CLAIM_PATH)
            .and_then(|v| v.get("chatgpt_plan_type"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            extra.insert("planType".into(), json!(plan));
        }
        if let Some(email) = payload
            .get("https://api.openai.com/profile")
            .and_then(|v| v.get("email"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            extra.insert("email".into(), json!(email));
        }
    }
    if !extra.contains_key("email")
        && let Some(id_tok) = j.get("id_token").and_then(Value::as_str)
        && let Some(email) = decode_jwt_payload(id_tok)
            .and_then(|p| p.get("email").and_then(Value::as_str).map(str::to_owned))
            .filter(|s| !s.is_empty())
    {
        extra.insert("email".into(), json!(email));
    }
    Ok(OAuthEntry {
        auth_type: "oauth".into(),
        access,
        refresh,
        expires: now_epoch_ms() + expires_in * 1000,
        extra,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_chatgpt_account_id_from_jwt() {
        let payload = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .encode(r#"{"https://api.openai.com/auth":{"chatgpt_account_id":"acct_12345"}}"#);
        let jwt = format!("hdr.{payload}.sig");
        assert_eq!(
            extract_chatgpt_account_id(&jwt).as_deref(),
            Some("acct_12345")
        );
    }

    #[tokio::test]
    async fn login_callback_ignores_spare_connections_and_other_paths() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let waiting = tokio::spawn(wait_for_oauth_callback(listener));
        drop(tokio::net::TcpStream::connect(addr).await.unwrap());
        for path in ["/favicon.ico", "/auth/callback?code=a%2Bb%3Dc&state=xyz"] {
            let mut socket = tokio::net::TcpStream::connect(addr).await.unwrap();
            let request = format!("GET {path} HTTP/1.1\r\nHost: localhost\r\n\r\n");
            socket.write_all(request.as_bytes()).await.unwrap();
            let mut reply = Vec::new();
            let _ = socket.read_to_end(&mut reply).await;
        }
        let (code, state) = waiting.await.unwrap().unwrap();
        assert_eq!((code.as_str(), state.as_deref()), ("a+b=c", Some("xyz")));
    }

    #[test]
    fn pkce_challenge_is_base64url_sha256() {
        let (v, c) = generate_pkce();
        assert_eq!(v.len(), 64);
        assert!(!c.contains('='));
        assert!(!c.contains('+'));
        assert!(!c.contains('/'));
    }

    #[test]
    fn reads_retry_after_as_seconds_or_date() {
        let now = chrono::DateTime::parse_from_rfc2822("Tue, 22 Dec 2026 10:00:00 GMT")
            .unwrap()
            .to_utc();
        assert_eq!(retry_after_secs("7", now), Some(7));
        assert_eq!(
            retry_after_secs("Tue, 22 Dec 2026 10:01:30 GMT", now),
            Some(90)
        );
        assert_eq!(retry_after_secs("Tue, 22 Dec 2026 09:00:00 GMT", now), None);
        assert_eq!(retry_after_secs("soon", now), None);
    }

    #[test]
    fn distinguishes_terminal_quota_errors() {
        assert!(is_terminal_rate_limit_error("Error: insufficient_quota"));
        assert!(is_terminal_rate_limit_error("Monthly usage limit reached"));
        assert!(is_terminal_rate_limit_error(
            r#"{"error":{"type":"usage_limit_reached","message":"The usage limit has been reached","plan_type":"plus","resets_in_seconds":1294}}"#
        ));
        assert!(!is_terminal_rate_limit_error(
            "rate_limit_exceeded, try again in 2s"
        ));
    }

    #[test]
    fn parses_codex_wham_usage_quota() {
        let body = json!({
            "plan_type": "plus",
            "rate_limit": {
                "allowed": false,
                "limit_reached": true,
                "primary_window": {
                    "used_percent": 100,
                    "limit_window_seconds": 18000,
                    "reset_after_seconds": 1020
                },
                "secondary_window": {
                    "used_percent": 32,
                    "limit_window_seconds": 604800,
                    "reset_after_seconds": 568378
                }
            }
        });
        let q = parse_codex_quota(&body).expect("quota parsed");
        assert!(q.limit_reached);
        assert_eq!(q.plan_type.as_deref(), Some("plus"));
        assert_eq!(q.primary.as_ref().unwrap().remaining_percent(), 0);
        assert_eq!(q.secondary.as_ref().unwrap().remaining_percent(), 68);
        assert_eq!(q.format_summary(), "5h 0% left (17m) · 7d 68% left (6d13h)");
    }

    #[test]
    fn merges_pi_codex_catalog_without_downgrading_newer_builtin_models() {
        let old_store = json!({
            "openai-codex": {
                "lastModified": BUILTIN_CATALOG_MS - 10_000,
                "models": [
                    {"id": "gpt-6.1-sol", "name": "Old 6.1", "api": "openai-codex-responses", "contextWindow": 272000, "type": "chat"},
                    {"id": "gpt-legacy-extra", "name": "Extra", "api": "openai-codex-responses", "contextWindow": 200000, "type": "chat"},
                    {"id": "gpt-image-1", "name": "Img", "api": "openai-images", "type": "image"}
                ]
            }
        });
        let merged = merge_codex_catalogs(builtin_codex_models(), Some(&old_store), None);
        assert_eq!(merged[0].id, "gpt-6.3-astra");
        assert_eq!(
            merged
                .iter()
                .find(|m| m.id == "gpt-6.1-sol")
                .unwrap()
                .context_window,
            500_000,
            "older store must not overwrite newer builtin context window"
        );
        assert!(merged.iter().any(|m| m.id == "gpt-legacy-extra"));
        assert!(!merged.iter().any(|m| m.id == "gpt-image-1"));

        let newer_store = json!({
            "openai-codex": {
                "lastModified": BUILTIN_CATALOG_MS + 10_000,
                "models": [
                    {"id": "gpt-6.4-nova", "name": "GPT-6.4 Nova", "api": "openai-codex-responses", "contextWindow": 1000000, "type": "chat"},
                    {"id": "gpt-6.3-astra", "name": "GPT-6.3 Astra+", "api": "openai-codex-responses", "contextWindow": 500000, "type": "chat"}
                ]
            }
        });
        let config = json!({
            "providers": {
                "openai-codex": {
                    "modelOverrides": {
                        "gpt-6.4-nova": { "contextWindow": 750000 }
                    }
                }
            }
        });
        let merged =
            merge_codex_catalogs(builtin_codex_models(), Some(&newer_store), Some(&config));
        assert_eq!(merged[0].id, "gpt-6.4-nova");
        assert_eq!(
            merged[0].context_window, 500_000,
            "gpt-6.1+ models must be capped at 500k"
        );
        assert_eq!(
            merged
                .iter()
                .find(|m| m.id == "gpt-6.3-astra")
                .unwrap()
                .context_window,
            272_000,
            "-astra models must be capped at 272k"
        );
        assert_eq!(cap_context_window("gpt-6.1-sol", 1_000_000), 500_000);
        assert_eq!(cap_context_window("gpt-6.2-astra", 500_000), 272_000);
        assert_eq!(cap_context_window("gpt-6-sol", 500_000), 272_000);
        assert_eq!(cap_context_window("gpt-5.3-codex-spark", 128_000), 128_000);
    }

    #[test]
    fn codex_oauth_body_encoding_defaults_to_zstd_and_roundtrips() {
        assert_eq!(
            codex_body_encoding("https://chatgpt.com/backend-api/codex/responses"),
            CodexBodyEncoding::Zstd
        );
        assert_eq!(
            codex_body_encoding("http://127.0.0.1:8080/codex/responses"),
            CodexBodyEncoding::None
        );
        let payload = json!({"model": "gpt-6.2-sol", "input": [{"role": "user", "content": "hi"}]});
        let (compressed, enc) =
            encode_codex_request_body(&payload, CodexBodyEncoding::Zstd).unwrap();
        assert_eq!(enc, Some("zstd"));
        let raw = zstd::bulk::decompress(&compressed, 64 * 1024).unwrap();
        let decoded: Value = serde_json::from_slice(&raw).unwrap();
        assert_eq!(decoded, payload);
    }

    #[test]
    fn normalizes_reasoning_effort_for_active_codex_models() {
        assert_eq!(
            normalize_reasoning_effort("gpt-6.3-astra", "minimal"),
            Some("low")
        );
        assert_eq!(normalize_reasoning_effort("gpt-6.3-astra", "none"), None);
        assert_eq!(normalize_reasoning_effort("gpt-6.3-astra", "off"), None);
        assert_eq!(normalize_reasoning_effort("gpt-6.2-sol", "off"), None);
        assert_eq!(
            normalize_reasoning_effort("gpt-6.3-astra", "max"),
            Some("max")
        );
        assert_eq!(
            normalize_reasoning_effort("gpt-6.3-astra", "xhigh"),
            Some("xhigh")
        );
        assert_eq!(
            normalize_reasoning_effort("gpt-5.5", "minimal"),
            Some("low")
        );
    }

    #[test]
    fn codex_tools_keep_optional_fields_optional() {
        let req = ChatRequest {
            session_id: "test".into(), prompt_cache_key: None, model: "gpt-6.2-sol".into(),
            system_prompt: String::new(), messages: vec![],
            tools: ["read", "bash", "edit", "other"].into_iter().map(|name| crate::provider::types::ToolSpec {
                name:name.into(), description:String::new(),
                parameters: serde_json::json!({"type":"object","properties":{"optional":{"type":"string"}}}),
            }).collect(),
            tool_choice: crate::provider::types::ToolChoice::Auto,
            max_tokens: None, reasoning_effort: None,
        };
        let body = build_codex_responses_body(&req);
        let tools = body["tools"].as_array().unwrap();
        assert_eq!(tools.len(), 4);
        for (wire, name) in tools.iter().zip(["read", "bash", "other"]) {
            assert_eq!(wire["type"], "function");
            assert_eq!(wire["name"], name);
            assert_eq!(wire["strict"], false);
            assert_eq!(wire["parameters"], req.tools[0].parameters);
        }
        assert_eq!(tools[3]["type"], "custom");
        assert_eq!(tools[3]["name"], "edit");
    }

    #[test]
    fn codex_responses_body_omits_reasoning_when_effort_is_off() {
        let req = ChatRequest {
            session_id: "s1".into(),
            prompt_cache_key: None,
            model: "gpt-6.2-sol".into(),
            system_prompt: "sys".into(),
            messages: vec![ChatMessage::user("hi")],
            tools: Vec::new(),
            tool_choice: crate::provider::types::ToolChoice::Auto,
            max_tokens: None,
            reasoning_effort: Some("off".into()),
        };
        let body = build_codex_responses_body(&req);
        assert!(body.get("reasoning").is_none(), "{body}");
    }

    #[test]
    fn codex_responses_body_serializes_tool_images_as_input_image() {
        use crate::provider::types::ImageAttachment;

        let req = ChatRequest {
            session_id: "s1".into(),
            prompt_cache_key: None,
            model: "gpt-6.2-sol".into(),
            system_prompt: "sys".into(),
            messages: vec![ChatMessage::Tool {
                process: None,
                tool_call_id: "call_1".into(),
                tool_name: "read".into(),
                content: "Read image file [image/png]".into(),
                is_error: false,
                images: vec![ImageAttachment {
                    mime_type: "image/png".into(),
                    data: "AAAA".into(),
                }],
            }],
            tools: Vec::new(),
            tool_choice: crate::provider::types::ToolChoice::Auto,
            max_tokens: None,
            reasoning_effort: None,
        };
        let body = build_codex_responses_body(&req);
        let output = &body["input"][1]["output"];
        assert_eq!(body["input"][1]["type"], "function_call_output");
        assert_eq!(output[0]["type"], "input_text");
        assert_eq!(output[0]["text"], "Read image file [image/png]");
        assert_eq!(output[1]["type"], "input_image");
        assert_eq!(output[1]["detail"], "auto");
        assert_eq!(output[1]["image_url"], "data:image/png;base64,AAAA");
    }

    #[test]
    fn legacy_assistant_json_without_responses_deserializes_cleanly() {
        let legacy = json!({
            "role": "assistant",
            "content": "hello",
            "thinking": "step",
            "tool_calls": []
        });
        let parsed: ChatMessage = serde_json::from_value(legacy).unwrap();
        match parsed {
            ChatMessage::Assistant {
                content, responses, ..
            } => {
                assert_eq!(content, "hello");
                assert!(responses.is_none());
            }
            other => panic!("unexpected: {other:?}"),
        }
    }
}
