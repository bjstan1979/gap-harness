use crate::provider::auth_store::{AuthStore, OAuthEntry, now_epoch_ms};
use crate::provider::chat_wire::{build_openai_completions_body, parse_openai_sse_stream};
#[cfg(test)]
use crate::provider::types::ChatMessage;
use crate::provider::types::{ChatRequest, ModelInfo, ProviderKind, StreamEvent};
use anyhow::{Result, anyhow, bail};
use base64::Engine as _;
use reqwest::header::{HeaderMap, HeaderName, HeaderValue};
use serde_json::Value;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::mpsc;

const PROVIDER_ID: &str = "codebuddy";
const CHAT_COMPLETIONS_PATH: &str = "/v2/chat/completions";
const PLATFORM: &str = "VSCode";
const APP_VERSION: &str = "4.9.29177644";
const IDE_NAME: &str = "VSCode";
const IDE_TYPE: &str = "VSCode";
const IDE_VERSION: &str = "1.119.0";
const PRODUCT: &str = "SaaS";
const AGENT_INTENT: &str = "craft";
const ENV_ID: &str = "production";
const DISCOVERY_CACHE_TTL: Duration = Duration::from_secs(300);
const REFRESH_COOLDOWN: Duration = Duration::from_secs(15);
const RETRY_DELAYS_MS: [u64; 4] = [1000, 4000, 10000, 25000];

#[derive(Debug, Clone)]
pub struct CodeBuddyConfig {
    pub server_url: String,
    pub domain: String,
    pub api_key: Option<String>,
    pub stable_conversation_id: bool,
    pub tenant_id: Option<String>,
    pub enterprise_id: Option<String>,
    pub user_id: Option<String>,
    pub transient_400_retries: usize,
}

impl CodeBuddyConfig {
    pub fn from_env() -> Self {
        let endpoint = env_non_empty("CODEBUDDY_ENDPOINT");
        let network = std::env::var("CODEBUDDY_NETWORK")
            .unwrap_or_else(|_| "internal".into())
            .to_ascii_lowercase();
        let (server_url, domain) = if let Some(ep) = endpoint {
            let trimmed = ep.trim_end_matches('/').to_string();
            let dom = if trimmed.contains("codebuddy.ai") {
                "www.codebuddy.ai".to_string()
            } else {
                "www.codebuddy.cn".to_string()
            };
            (trimmed, dom)
        } else if network == "internal" || network == "ioa" {
            (
                "https://copilot.tencent.com".into(),
                "www.codebuddy.cn".into(),
            )
        } else {
            ("https://www.codebuddy.ai".into(), "www.codebuddy.ai".into())
        };

        let retries = std::env::var("CODEBUDDY_TRANSIENT_400_RETRIES")
            .ok()
            .and_then(|v| v.parse::<usize>().ok())
            .unwrap_or(4)
            .min(RETRY_DELAYS_MS.len());

        Self {
            server_url,
            domain,
            api_key: env_non_empty("CODEBUDDY_API_KEY"),
            stable_conversation_id: std::env::var("CODEBUDDY_STABLE_CONVERSATION")
                .map(|v| v != "0")
                .unwrap_or(true),
            tenant_id: env_non_empty("CODEBUDDY_TENANT_ID"),
            enterprise_id: env_non_empty("CODEBUDDY_ENTERPRISE_ID"),
            user_id: env_non_empty("CODEBUDDY_USER_ID"),
            transient_400_retries: retries,
        }
    }
}

fn env_non_empty(key: &str) -> Option<String> {
    std::env::var(key)
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CodeBuddyIdentity {
    pub tenant_id: String,
    pub enterprise_id: String,
    pub user_id: String,
}

pub fn resolve_jwt_identity(access_token: &str, cfg: &CodeBuddyConfig) -> CodeBuddyIdentity {
    let payload = decode_jwt_payload(access_token);
    let mut tenant_id = cfg.tenant_id.clone().unwrap_or_default();
    let mut enterprise_id = cfg.enterprise_id.clone().unwrap_or_default();
    let mut user_id = cfg.user_id.clone().unwrap_or_default();

    if let Some(p) = payload {
        if tenant_id.is_empty() {
            if let Some(t) = str_field(&p, &["tenant_id", "tenantId"]) {
                tenant_id = t;
            } else if let Some(iss) = p.get("iss").and_then(|v| v.as_str()) {
                if let Some(idx) = iss.rfind("realms/sso-") {
                    let rest = &iss[idx + "realms/sso-".len()..];
                    if !rest.is_empty() && !rest.contains('/') {
                        tenant_id = rest.to_string();
                    }
                }
            }
        }
        if enterprise_id.is_empty() {
            let roles = p
                .pointer("/realm_access/roles")
                .or_else(|| p.pointer("/resource_access/account/roles"))
                .and_then(|v| v.as_array());
            if let Some(arr) = roles {
                for r in arr.iter().filter_map(|v| v.as_str()) {
                    if let Some(rest) = r.strip_prefix("group-admin:") {
                        if !rest.is_empty() {
                            enterprise_id = rest.to_string();
                            break;
                        }
                    }
                }
            }
            if enterprise_id.is_empty() {
                if let Some(e) =
                    str_field(&p, &["enterprise_id", "enterpriseId", "ent_id", "entId"])
                {
                    enterprise_id = e;
                }
            }
        }
        if user_id.is_empty() {
            if let Some(u) = str_field(&p, &["user_id", "userId", "uid", "sub"]) {
                user_id = u;
            }
        }
    }

    CodeBuddyIdentity {
        tenant_id,
        enterprise_id,
        user_id,
    }
}

fn str_field(v: &Value, keys: &[&str]) -> Option<String> {
    for k in keys {
        if let Some(s) = v.get(*k).and_then(|x| x.as_str()).filter(|s| !s.is_empty()) {
            return Some(s.to_string());
        }
    }
    None
}

fn decode_jwt_payload(token: &str) -> Option<Value> {
    let part = token.split('.').nth(1)?;
    let decoded = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(part)
        .or_else(|_| base64::engine::general_purpose::URL_SAFE.decode(part))
        .ok()?;
    serde_json::from_slice(&decoded).ok()
}

fn trace_id_hex() -> String {
    uuid::Uuid::new_v4().simple().to_string()
}

type CachedModels = (Instant, Vec<ModelInfo>);

#[derive(Clone)]
pub struct CodeBuddyProvider {
    cfg: CodeBuddyConfig,
    pub(super) auth_store: AuthStore,
    http: reqwest::Client,
    conv_ids: Arc<Mutex<HashMap<String, String>>>,
    model_cache: Arc<Mutex<Option<CachedModels>>>,
    last_refresh_failed: Arc<Mutex<Option<Instant>>>,
}

impl CodeBuddyProvider {
    pub fn new(auth_store: AuthStore) -> Result<Self> {
        let http = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(15))
            .build()?;
        Ok(Self {
            cfg: CodeBuddyConfig::from_env(),
            auth_store,
            http,
            conv_ids: Arc::new(Mutex::new(HashMap::new())),
            model_cache: Arc::new(Mutex::new(None)),
            last_refresh_failed: Arc::new(Mutex::new(None)),
        })
    }

    fn conversation_id_for(&self, session_id: &str) -> String {
        if !self.cfg.stable_conversation_id || session_id.is_empty() {
            return trace_id_hex();
        }
        let mut map = self.conv_ids.lock().unwrap();
        if let Some(id) = map.get(session_id) {
            return id.clone();
        }
        if map.len() >= 1000 {
            map.clear();
        }
        let id = trace_id_hex();
        map.insert(session_id.to_string(), id.clone());
        id
    }

    fn build_request_headers(&self, session_id: &str, model_id: &str) -> HeaderMap {
        let mut h = HeaderMap::new();
        let conv_id = self.conversation_id_for(session_id);
        let msg_id = trace_id_hex();
        let trace_id = trace_id_hex();
        let span_id = &trace_id[..16];
        let parent_span_id = &trace_id[16..32];

        let pairs = [
            ("accept", "application/json, text/plain, */*"),
            ("content-type", "application/json"),
            ("x-requested-with", "XMLHttpRequest"),
            ("x-agent-intent", AGENT_INTENT),
            ("x-ide-type", IDE_TYPE),
            ("x-ide-name", IDE_NAME),
            ("x-ide-version", IDE_VERSION),
            ("x-product-version", APP_VERSION),
            ("x-env-id", ENV_ID),
            ("x-domain", &self.cfg.domain),
            ("x-product", PRODUCT),
            ("x-request-id", &msg_id),
            ("x-conversation-id", &conv_id),
            ("x-conversation-request-id", &msg_id),
            ("x-conversation-message-id", &msg_id),
            ("x-request-trace-id", &trace_id),
            ("x-b3-traceid", &trace_id),
            ("x-b3-parentspanid", parent_span_id),
            ("x-b3-spanid", span_id),
            ("x-b3-sampled", "1"),
        ];
        for (k, v) in pairs {
            if let (Ok(name), Ok(val)) = (
                HeaderName::from_bytes(k.as_bytes()),
                HeaderValue::from_str(v),
            ) {
                h.insert(name, val);
            }
        }
        let b3 = format!("{trace_id}-{span_id}-1-{parent_span_id}");
        if let Ok(val) = HeaderValue::from_str(&b3) {
            h.insert("b3", val);
        }
        let ua = format!("{IDE_NAME}/{IDE_VERSION} CodeBuddy/{APP_VERSION}");
        if let Ok(val) = HeaderValue::from_str(&ua) {
            h.insert("user-agent", val);
        }
        if !model_id.is_empty() {
            if let Ok(val) = HeaderValue::from_str(model_id) {
                h.insert("x-model-id", val);
            }
        }
        h
    }

    fn apply_auth_headers(&self, h: &mut HeaderMap, auth: &ActiveAuth) {
        match auth {
            ActiveAuth::ApiKey(key) => {
                if let Ok(v) = HeaderValue::from_str(&format!("Bearer {key}")) {
                    h.insert("authorization", v);
                }
                if let Ok(v) = HeaderValue::from_str(key) {
                    h.insert("x-api-key", v);
                }
            }
            ActiveAuth::OAuth(entry) => {
                if let Ok(v) = HeaderValue::from_str(&format!("Bearer {}", entry.access)) {
                    h.insert("authorization", v);
                }
                let id = resolve_jwt_identity(&entry.access, &self.cfg);
                if !id.tenant_id.is_empty() {
                    if let Ok(v) = HeaderValue::from_str(&id.tenant_id) {
                        h.insert("x-tenant-id", v);
                    }
                }
                if !id.enterprise_id.is_empty() {
                    if let Ok(v) = HeaderValue::from_str(&id.enterprise_id) {
                        h.insert("x-enterprise-id", v);
                    }
                }
                if !id.user_id.is_empty() {
                    if let Ok(v) = HeaderValue::from_str(&id.user_id) {
                        h.insert("x-user-id", v);
                    }
                }
            }
        }
    }

    async fn resolve_auth(&self) -> Result<ActiveAuth> {
        if let Some(key) = &self.cfg.api_key {
            return Ok(ActiveAuth::ApiKey(key.clone()));
        }
        let http = self.http.clone();
        let server_url = self.cfg.server_url.clone();
        let entry = self
            .auth_store
            .ensure_fresh_oauth(PROVIDER_ID, move |old| async move {
                refresh_codebuddy_token(&http, &server_url, old).await
            })
            .await
            .map_err(|e| {
                // An unreachable login server is not a missing login.
                if super::retryable(&e) {
                    e
                } else {
                    e.context("codebuddy not authenticated — run /login codebuddy or set CODEBUDDY_API_KEY")
                }
            })?;
        Ok(ActiveAuth::OAuth(entry))
    }

    fn in_refresh_cooldown(&self) -> bool {
        self.last_refresh_failed
            .lock()
            .unwrap()
            .map(|t| t.elapsed() < REFRESH_COOLDOWN)
            .unwrap_or(false)
    }

    pub async fn login_oauth<F>(
        &self,
        account_name: Option<&str>,
        on_url: F,
    ) -> Result<(String, OAuthEntry)>
    where
        F: FnOnce(&str),
    {
        let state_url = format!(
            "{}/v2/plugin/auth/state?platform={}&ioa=1",
            self.cfg.server_url, PLATFORM
        );
        let resp: Value = self
            .http
            .post(&state_url)
            .header("Accept", "application/json")
            .header("Content-Type", "application/json")
            .header("X-No-Authorization", "true")
            .header("X-No-User-Id", "true")
            .header("X-No-Enterprise-Id", "true")
            .header("X-No-Department-Info", "true")
            .timeout(Duration::from_secs(10))
            .send()
            .await?
            .json()
            .await?;

        if resp.get("code").and_then(|v| v.as_i64()) != Some(0) {
            bail!("CodeBuddy auth state failed: {resp}");
        }
        let state = resp
            .pointer("/data/state")
            .and_then(|v| v.as_str())
            .ok_or_else(|| anyhow!("Missing state in CodeBuddy auth response"))?
            .to_string();
        let auth_url = resp
            .pointer("/data/authUrl")
            .and_then(|v| v.as_str())
            .map(|s| s.to_string())
            .unwrap_or_else(|| {
                format!(
                    "{}/login?platform={}&state={}&ioa=1",
                    self.cfg.server_url, PLATFORM, state
                )
            });

        on_url(&auth_url);

        let deadline = Instant::now() + Duration::from_secs(10 * 60);
        let token_url = format!(
            "{}/v2/plugin/auth/token?state={}",
            self.cfg.server_url, state
        );
        while Instant::now() < deadline {
            if let Ok(r) = self
                .http
                .get(&token_url)
                .header("Accept", "application/json")
                .header("X-No-Authorization", "true")
                .header("X-No-User-Id", "true")
                .header("X-No-Enterprise-Id", "true")
                .header("X-No-Department-Info", "true")
                .timeout(Duration::from_secs(8))
                .send()
                .await
            {
                if let Ok(j) = r.json::<Value>().await {
                    if j.get("code").and_then(|v| v.as_i64()) == Some(0) {
                        if let Some(access) =
                            j.pointer("/data/accessToken").and_then(|v| v.as_str())
                        {
                            let refresh = j
                                .pointer("/data/refreshToken")
                                .and_then(|v| v.as_str())
                                .unwrap_or("")
                                .to_string();
                            let expires_in_ms = j
                                .pointer("/data/expiresIn")
                                .and_then(|v| v.as_i64())
                                .map(|s| s * 1000)
                                .unwrap_or(24 * 60 * 60 * 1000);
                            let identity = resolve_jwt_identity(access, &self.cfg);
                            let mut extra = serde_json::Map::new();
                            if !identity.user_id.is_empty() {
                                extra.insert("userId".into(), Value::String(identity.user_id));
                            }
                            if !identity.tenant_id.is_empty() {
                                extra.insert("tenantId".into(), Value::String(identity.tenant_id));
                            }
                            if !identity.enterprise_id.is_empty() {
                                extra.insert(
                                    "enterpriseId".into(),
                                    Value::String(identity.enterprise_id),
                                );
                            }
                            let entry = OAuthEntry {
                                auth_type: "oauth".into(),
                                access: access.to_string(),
                                refresh,
                                expires: now_epoch_ms() + expires_in_ms,
                                extra,
                            };
                            let saved_name = self
                                .auth_store
                                .save_account(PROVIDER_ID, account_name, &entry)
                                .await?;
                            return Ok((saved_name, entry));
                        }
                    }
                }
            }
            tokio::time::sleep(Duration::from_secs(3)).await;
        }
        bail!("CodeBuddy OAuth login timed out")
    }

    pub async fn list_models(&self) -> Result<Vec<ModelInfo>> {
        {
            let cache = self.model_cache.lock().unwrap();
            if let Some((at, models)) = cache.as_ref() {
                if at.elapsed() < DISCOVERY_CACHE_TTL {
                    return Ok(models.clone());
                }
            }
        }
        let auth = self.resolve_auth().await?;
        let token = match &auth {
            ActiveAuth::ApiKey(k) => k.as_str(),
            ActiveAuth::OAuth(e) => e.access.as_str(),
        };
        let mut h = self.build_request_headers("", "");
        if let Ok(v) = HeaderValue::from_str(&format!("Bearer {token}")) {
            h.insert("authorization", v);
        }

        let resp = self
            .http
            .get(format!("{}/v3/config", self.cfg.server_url))
            .headers(h)
            .timeout(Duration::from_secs(8))
            .send()
            .await;

        let mut models = Vec::new();
        if let Ok(r) = resp {
            if r.status().is_success() {
                if let Ok(body) = r.json::<Value>().await {
                    if body.get("code").and_then(|v| v.as_i64()) == Some(0) {
                        if let Some(arr) = body.pointer("/data/models").and_then(|v| v.as_array()) {
                            for m in arr {
                                let Some(id) = m.get("id").and_then(|v| v.as_str()) else {
                                    continue;
                                };
                                let name = m
                                    .get("name")
                                    .and_then(|v| v.as_str())
                                    .unwrap_or(id)
                                    .to_string();
                                let ctx = m
                                    .get("maxInputTokens")
                                    .and_then(|v| v.as_u64())
                                    .unwrap_or(168_000)
                                    as usize;
                                let max_out = m
                                    .get("maxOutputTokens")
                                    .and_then(|v| v.as_u64())
                                    .unwrap_or(32_000)
                                    as usize;
                                let reasoning = m
                                    .get("supportsReasoning")
                                    .and_then(|v| v.as_bool())
                                    .unwrap_or(false);
                                models.push(ModelInfo {
                                    id: id.to_string(),
                                    name,
                                    provider: ProviderKind::CodeBuddy,
                                    context_window: ctx,
                                    max_output_tokens: max_out,
                                    supports_reasoning: reasoning,
                                });
                            }
                        }
                    }
                }
            }
        }

        let fetched_live = !models.is_empty();
        if fetched_live {
            save_cached_models(&models);
        }

        if models.is_empty() {
            models.push(ModelInfo {
                id: "auto".into(),
                name: "Auto".into(),
                provider: ProviderKind::CodeBuddy,
                context_window: 168_000,
                max_output_tokens: 32_000,
                supports_reasoning: true,
            });
        }

        *self.model_cache.lock().unwrap() = Some((Instant::now(), models.clone()));
        Ok(models)
    }

    pub async fn stream_chat(
        &self,
        req: ChatRequest,
        tx: mpsc::UnboundedSender<StreamEvent>,
    ) -> Result<()> {
        let mut active_auth = self.resolve_auth().await?;
        let body = build_openai_completions_body(&req, false);
        let url = format!("{}{}", self.cfg.server_url, CHAT_COMPLETIONS_PATH);

        let send_once = |auth: &ActiveAuth| {
            let mut headers = self.build_request_headers(&req.session_id, &req.model);
            self.apply_auth_headers(&mut headers, auth);
            self.http.post(&url).headers(headers).json(&body).send()
        };

        let mut resp = send_once(&active_auth).await?;

        if matches!(resp.status().as_u16(), 401 | 403) && !self.in_refresh_cooldown() {
            if let ActiveAuth::OAuth(ref entry) = active_auth {
                if !entry.refresh.is_empty() {
                    let http = self.http.clone();
                    let server_url = self.cfg.server_url.clone();
                    let renewed = self
                        .auth_store
                        .replace_oauth(PROVIDER_ID, entry, move |old| async move {
                            refresh_codebuddy_token(&http, &server_url, old).await
                        })
                        .await;
                    match renewed {
                        Ok(next) => {
                            *self.last_refresh_failed.lock().unwrap() = None;
                            active_auth = ActiveAuth::OAuth(next);
                            resp = send_once(&active_auth).await?;
                        }
                        // An unreachable login server is an outage, not a refusal.
                        Err(e) if super::retryable(&e) => return Err(e),
                        Err(_) => {
                            *self.last_refresh_failed.lock().unwrap() = Some(Instant::now());
                        }
                    }
                }
            }
        }

        for attempt in 0..self.cfg.transient_400_retries {
            if resp.status().as_u16() != 400 {
                break;
            }
            let text = resp.text().await.unwrap_or_default();
            let is_11133 = serde_json::from_str::<Value>(&text)
                .ok()
                .and_then(|v| v.get("code").and_then(|c| c.as_i64()))
                == Some(11133);
            if !is_11133 {
                bail!("codebuddy 400: {text}");
            }

            let delay = RETRY_DELAYS_MS[attempt.min(RETRY_DELAYS_MS.len() - 1)];
            tokio::time::sleep(Duration::from_millis(delay)).await;
            resp = send_once(&active_auth).await?;
        }

        let resp = super::check_status(resp).await?;
        parse_openai_sse_stream(resp, tx, "CodeBuddy").await?;
        Ok(())
    }
}

enum ActiveAuth {
    ApiKey(String),
    OAuth(OAuthEntry),
}

fn gap_models_cache_path() -> Option<std::path::PathBuf> {
    Some(
        crate::agent::home_dir()?
            .join(".gap-harness")
            .join("codebuddy-models-cache.json"),
    )
}

pub(crate) fn pi_models_cache_path() -> Option<std::path::PathBuf> {
    let base = std::env::var("PI_CODING_AGENT_DIR")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .map(std::path::PathBuf::from)
        .or_else(|| Some(crate::agent::home_dir()?.join(".pi/agent")))?;
    Some(base.join("codebuddy-models-cache.json"))
}

fn save_cached_models(models: &[ModelInfo]) {
    let Some(path) = gap_models_cache_path() else {
        return;
    };
    let Ok(payload) = serde_json::to_vec_pretty(&serde_json::json!({ "models": models })) else {
        return;
    };
    let _ = crate::agent::edit::atomic_write_checked(&path, &payload, || Ok(()));
}

fn builtin_codebuddy_context_window(model_id: &str) -> Option<usize> {
    let id = model_id.trim();
    match id {
        "auto" => Some(256_000),
        "hy4std" | "hy4.1-flash" | "hy4.1-flash-paid" => Some(960_000),
        "codewise-default-model-v2" => Some(96_000),
        "step-5" | "space-bunny" | "mimo-v2.6-pro" => Some(1_000_000),
        "codewise-completions"
        | "codewise-rewrite"
        | "codewise-jump"
        | "hunyuan-image-alpha"
        | "nes-gf"
        | "wb-lite" => Some(168_000),
        _ if id.starts_with("deepseek-v4")
            || id.starts_with("kimi-k")
            || id.starts_with("minimax-m")
            || id.starts_with("glm-5") =>
        {
            Some(1_000_000)
        }
        _ => None,
    }
}

pub fn context_window_for(model_id: &str) -> Option<usize> {
    context_window_for_with_paths(
        model_id,
        gap_models_cache_path().as_deref(),
        pi_models_cache_path().as_deref(),
    )
}

/// Whether `model_id` supports reasoning controls according to local model caches
/// (defaults to `true` when unknown, matching `list_models`).
pub fn supports_reasoning(model_id: &str) -> bool {
    let id = model_id.trim();
    if id.is_empty() {
        return false;
    }
    if let Some(path) = gap_models_cache_path()
        && let Ok(bytes) = std::fs::read(path)
        && let Ok(root) = serde_json::from_slice::<Value>(&bytes)
        && let Some(flag) = root
            .get("models")
            .and_then(Value::as_array)
            .and_then(|arr| {
                arr.iter()
                    .find(|m| m.get("id").and_then(Value::as_str) == Some(id))
            })
            .and_then(|m| m.get("supports_reasoning").and_then(Value::as_bool))
    {
        return flag;
    }
    if let Some(path) = pi_models_cache_path()
        && let Ok(bytes) = std::fs::read(path)
        && let Ok(root) = serde_json::from_slice::<Value>(&bytes)
        && let Some(entry) = root
            .get("remote")
            .and_then(Value::as_array)
            .and_then(|arr| {
                arr.iter()
                    .find(|m| m.get("id").and_then(Value::as_str) == Some(id))
            })
        && let Some(reasoning) = entry.get("reasoning")
    {
        return reasoning != &Value::Bool(false);
    }
    true
}

fn context_window_for_with_paths(
    model_id: &str,
    gap_cache: Option<&std::path::Path>,
    pi_cache: Option<&std::path::Path>,
) -> Option<usize> {
    let id = model_id.trim();
    if id.is_empty() {
        return None;
    }
    if let Some(path) = gap_cache
        && let Ok(bytes) = std::fs::read(path)
        && let Ok(root) = serde_json::from_slice::<Value>(&bytes)
        && let Some(ctx) = root
            .get("models")
            .and_then(Value::as_array)
            .and_then(|arr| {
                arr.iter()
                    .find(|m| m.get("id").and_then(Value::as_str) == Some(id))
            })
            .and_then(|m| m.get("context_window").and_then(Value::as_u64))
            .filter(|&w| w > 0)
    {
        return Some(ctx as usize);
    }
    if let Some(path) = pi_cache
        && let Ok(bytes) = std::fs::read(path)
        && let Ok(root) = serde_json::from_slice::<Value>(&bytes)
        && let Some(ctx) = root
            .get("remote")
            .and_then(Value::as_array)
            .and_then(|arr| {
                arr.iter()
                    .find(|m| m.get("id").and_then(Value::as_str) == Some(id))
            })
            .and_then(|m| m.get("maxInputTokens").and_then(Value::as_u64))
            .filter(|&w| w > 0)
    {
        return Some(ctx as usize);
    }
    builtin_codebuddy_context_window(id)
}

async fn refresh_codebuddy_token(
    http: &reqwest::Client,
    server_url: &str,
    old: OAuthEntry,
) -> Result<OAuthEntry> {
    if old.refresh.is_empty() {
        bail!("CodeBuddy OAuth entry has no refresh token");
    }
    let resp = http
        .post(format!("{server_url}/v2/plugin/auth/token/refresh"))
        .header("Accept", "application/json")
        .header("Content-Type", "application/json")
        .header("Authorization", format!("Bearer {}", old.refresh))
        .timeout(Duration::from_secs(8))
        .send()
        .await?;
    let resp: Value = super::check_status(resp).await?.json().await?;
    if resp.get("code").and_then(|v| v.as_i64()) != Some(0) {
        bail!("CodeBuddy token refresh failed: {resp}");
    }
    let access = resp
        .pointer("/data/accessToken")
        .and_then(|v| v.as_str())
        .ok_or_else(|| anyhow!("Missing accessToken in refresh response"))?
        .to_string();
    let refresh = resp
        .pointer("/data/refreshToken")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string())
        .unwrap_or(old.refresh);
    let expires_in_ms = resp
        .pointer("/data/expiresIn")
        .and_then(|v| v.as_i64())
        .map(|s| s * 1000)
        .unwrap_or(24 * 60 * 60 * 1000);

    Ok(OAuthEntry {
        auth_type: "oauth".into(),
        access,
        refresh,
        expires: now_epoch_ms() + expires_in_ms,
        extra: old.extra,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_jwt_identity_with_fallbacks() {
        let payload = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(
            r#"{"iss":"https://auth.example/realms/sso-acme","realm_access":{"roles":["group-admin:ent-42"]},"sub":"u-99"}"#,
        );
        let fake_jwt = format!("eyJhbGciOiJIUzI1NiJ9.{payload}.sig");
        let cfg = CodeBuddyConfig::from_env();
        let id = resolve_jwt_identity(&fake_jwt, &cfg);
        assert_eq!(id.tenant_id, "acme");
        assert_eq!(id.enterprise_id, "ent-42");
        assert_eq!(id.user_id, "u-99");
    }

    #[test]
    fn codebuddy_completions_body_batches_tool_images_into_user_message() {
        use crate::provider::types::ImageAttachment;

        let req = ChatRequest {
            session_id: "s1".into(),
            model: "auto".into(),
            system_prompt: "sys".into(),
            messages: vec![
                ChatMessage::Tool {
                    tool_call_id: "tc_1".into(),
                    tool_name: "read".into(),
                    content: "Read image file [image/png]".into(),
                    is_error: false,
                    images: vec![ImageAttachment {
                        mime_type: "image/png".into(),
                        data: "AAAA".into(),
                    }],
                },
                ChatMessage::Tool {
                    tool_call_id: "tc_2".into(),
                    tool_name: "read".into(),
                    content: "plain text".into(),
                    is_error: false,
                    images: Vec::new(),
                },
            ],
            tools: Vec::new(),
            tool_choice: crate::provider::types::ToolChoice::Auto,
            max_tokens: None,
            reasoning_effort: None,
        };
        let body = build_openai_completions_body(&req, false);
        let msgs = body["messages"].as_array().unwrap();
        assert_eq!(msgs.len(), 4); // system + 2 tool + 1 synthetic user with image_url
        assert_eq!(msgs[1]["role"], "tool");
        assert_eq!(msgs[2]["role"], "tool");
        assert_eq!(msgs[3]["role"], "user");
        assert_eq!(msgs[3]["content"][0]["type"], "text");
        assert_eq!(msgs[3]["content"][1]["type"], "image_url");
        assert_eq!(
            msgs[3]["content"][1]["image_url"]["url"],
            "data:image/png;base64,AAAA"
        );

        // Multiple tool results with images get explicit tool_call_id labels.
        let multi = ChatRequest {
            session_id: "s1".into(),
            model: "auto".into(),
            system_prompt: String::new(),
            messages: vec![
                ChatMessage::Tool {
                    tool_call_id: "tc_a".into(),
                    tool_name: "read".into(),
                    content: "Read image file [image/png]".into(),
                    is_error: false,
                    images: vec![ImageAttachment {
                        mime_type: "image/png".into(),
                        data: "AAAA".into(),
                    }],
                },
                ChatMessage::Tool {
                    tool_call_id: "tc_b".into(),
                    tool_name: "read".into(),
                    content: "Read image file [image/png]".into(),
                    is_error: false,
                    images: vec![ImageAttachment {
                        mime_type: "image/png".into(),
                        data: "BBBB".into(),
                    }],
                },
            ],
            tools: Vec::new(),
            tool_choice: crate::provider::types::ToolChoice::Auto,
            max_tokens: None,
            reasoning_effort: None,
        };
        let multi_body = build_openai_completions_body(&multi, false);
        let multi_user = &multi_body["messages"][2]["content"];
        assert!(multi_user[0]["text"].as_str().unwrap().contains("tc_a"));
        assert!(multi_user[2]["text"].as_str().unwrap().contains("tc_b"));
    }

    #[test]
    fn resolves_codebuddy_context_windows_from_caches_and_baseline() {
        let dir = tempfile::tempdir().unwrap();
        let gap_cache = dir.path().join("gap-cb.json");
        let pi_cache = dir.path().join("pi-cb.json");

        // Baseline lookup when no cache files exist
        assert_eq!(
            context_window_for_with_paths("hy4.1-flash", Some(&gap_cache), Some(&pi_cache)),
            Some(960_000)
        );
        assert_eq!(
            context_window_for_with_paths("auto", Some(&gap_cache), Some(&pi_cache)),
            Some(256_000)
        );
        assert_eq!(
            context_window_for_with_paths(
                "codewise-default-model-v2",
                Some(&gap_cache),
                Some(&pi_cache)
            ),
            Some(96_000)
        );
        assert_eq!(
            context_window_for_with_paths("glm-5.4", Some(&gap_cache), Some(&pi_cache)),
            Some(1_000_000)
        );
        assert_eq!(
            context_window_for_with_paths(
                "unknown-future-model",
                Some(&gap_cache),
                Some(&pi_cache)
            ),
            None
        );

        // Pi read-only cache overrides baseline
        std::fs::write(
            &pi_cache,
            r#"{"remote":[{"id":"hy4.1-flash","maxInputTokens":980000},{"id":"brand-new","maxInputTokens":512000}]}"#,
        )
        .unwrap();
        assert_eq!(
            context_window_for_with_paths("hy4.1-flash", Some(&gap_cache), Some(&pi_cache)),
            Some(980_000)
        );
        assert_eq!(
            context_window_for_with_paths("brand-new", Some(&gap_cache), Some(&pi_cache)),
            Some(512_000)
        );

        // Live gap-harness cache takes highest precedence over Pi cache
        std::fs::write(
            &gap_cache,
            r#"{"models":[{"id":"hy4.1-flash","context_window":990000}]}"#,
        )
        .unwrap();
        assert_eq!(
            context_window_for_with_paths("hy4.1-flash", Some(&gap_cache), Some(&pi_cache)),
            Some(990_000)
        );
    }
}
