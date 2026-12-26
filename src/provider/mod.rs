pub mod auth_store;
mod chat_wire;
pub mod codebuddy;
pub mod codex;
pub mod custom;
pub mod types;

use anyhow::Result;
use auth_store::AuthStore;
use codebuddy::CodeBuddyProvider;
use codex::CodexProvider;
use custom::CustomProvider;
use futures::stream::FuturesUnordered;
use futures::{FutureExt, StreamExt};
use tokio::sync::mpsc;
use types::{ChatRequest, ModelInfo, ProviderKind, StreamEvent};

#[derive(Clone)]
pub enum ProviderClient {
    CodeBuddy(CodeBuddyProvider),
    Codex(CodexProvider),
    Custom(CustomProvider),
}

impl ProviderClient {
    pub fn new(kind: ProviderKind, auth_store: AuthStore) -> Result<Self> {
        match kind {
            ProviderKind::CodeBuddy => Ok(Self::CodeBuddy(CodeBuddyProvider::new(auth_store)?)),
            ProviderKind::Codex => Ok(Self::Codex(CodexProvider::new(auth_store)?)),
            ProviderKind::Custom => Ok(Self::Custom(CustomProvider::new()?)),
        }
    }

    pub fn kind(&self) -> ProviderKind {
        match self {
            Self::CodeBuddy(_) => ProviderKind::CodeBuddy,
            Self::Codex(_) => ProviderKind::Codex,
            Self::Custom(_) => ProviderKind::Custom,
        }
    }

    pub fn for_kind(&self, kind: ProviderKind) -> Result<Self> {
        if kind == self.kind() {
            return Ok(self.clone());
        }
        let store = match self {
            Self::CodeBuddy(p) => p.auth_store.clone(),
            Self::Codex(p) => p.auth_store.clone(),
            Self::Custom(_) => AuthStore::default_path()?,
        };
        Self::new(kind, store)
    }

    /// Asks for the models on offer and calls `on_update` with all that are
    /// known, in a stable order, whenever more arrive, along with what went
    /// wrong since the last call. A slow server does not hold up the others.
    ///
    /// With `switchable`, every provider with credentials is asked, this one
    /// first, as soon as custom endpoints are configured.
    pub async fn list_models(
        &self,
        switchable: Option<&AuthStore>,
        mut on_update: impl FnMut(Vec<ModelInfo>, Vec<String>),
    ) {
        let mut clients = vec![];
        let mut notes = Vec::new();
        if let Some(auth_store) = switchable {
            (clients, notes) = self.other_clients(auth_store);
        }
        let mut sources = Vec::new();
        for client in std::iter::once(self).chain(&clients) {
            match client {
                Self::Custom(p) => match p.endpoints() {
                    Ok(names) => sources.extend(names.into_iter().map(|name| (client, name))),
                    Err(e) => notes.push(format!("{e:#}")),
                },
                _ => sources.push((client, String::new())),
            }
        }
        let mut lists: Vec<Vec<ModelInfo>> = vec![Vec::new(); sources.len()];
        let mut pending: FuturesUnordered<_> = sources
            .into_iter()
            .enumerate()
            .map(|(slot, (client, endpoint))| async move {
                let list = match client {
                    Self::CodeBuddy(p) => p.list_models().await.map_err(|e| e.to_string()),
                    Self::Codex(p) => Ok(p.list_models().await),
                    Self::Custom(p) => p
                        .list_endpoint(&endpoint)
                        .await
                        .map_err(|e| format!("{endpoint}: {e:#}")),
                };
                (slot, list)
            })
            .collect();
        loop {
            let next = pending.next().await;
            let finished = next.is_none();
            // Whatever is ready together is reported together.
            let ready = next.into_iter().chain(std::iter::from_fn(|| {
                pending.next().now_or_never().flatten()
            }));
            for (slot, list) in ready {
                match list {
                    Ok(models) => lists[slot] = models,
                    Err(note) => notes.push(note),
                }
            }
            if !finished || !notes.is_empty() {
                on_update(lists.concat(), std::mem::take(&mut notes));
            }
            if pending.is_empty() {
                return;
            }
        }
    }

    fn other_clients(&self, auth_store: &AuthStore) -> (Vec<Self>, Vec<String>) {
        let mut clients = Vec::new();
        let mut notes = Vec::new();
        if self.kind() != ProviderKind::Custom
            && let Err(e) = custom::Config::load()
        {
            notes.push(e.to_string());
        }
        for kind in [
            ProviderKind::Custom,
            ProviderKind::Codex,
            ProviderKind::CodeBuddy,
        ] {
            if kind != self.kind() && has_credentials(kind, auth_store) {
                match Self::new(kind, auth_store.clone()) {
                    Ok(client) => clients.push(client),
                    Err(e) => notes.push(e.to_string()),
                }
            }
        }
        (clients, notes)
    }

    pub async fn stream_chat(
        &self,
        req: ChatRequest,
        tx: mpsc::UnboundedSender<StreamEvent>,
    ) -> Result<()> {
        let retries = network_retries();
        for attempt in 0..=retries {
            let err = match self.attempt(req.clone(), &tx).await {
                Ok(()) => return Ok(()),
                Err(e) => e,
            };
            let transient = err.downcast_ref::<Interrupted>();
            if attempt == retries || !retryable(&err) {
                return Err(err);
            }
            let delay = match transient.and_then(|e| e.retry_ms) {
                // The server knows when it will accept us; asking earlier only
                // burns the remaining attempts.
                Some(ms) => ms.clamp(
                    10,
                    setting("GAP_RETRY_AFTER_MAX_SECS", 900)
                        .max(1)
                        .saturating_mul(1000),
                ),
                None => jittered((1000 << attempt.min(6)).min(60_000)),
            };
            let _ = tx.send(StreamEvent::Retry(format!(
                "Stream interrupted; retry {}/{retries} in {delay} ms",
                attempt + 1
            )));
            tokio::time::sleep(std::time::Duration::from_millis(delay)).await;
        }
        unreachable!()
    }

    // Text is provisional. Release the whole tool batch only after a valid terminal event.
    async fn attempt(
        &self,
        req: ChatRequest,
        out: &mpsc::UnboundedSender<StreamEvent>,
    ) -> Result<()> {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let send = async {
            match self {
                Self::CodeBuddy(p) => p.stream_chat(req, tx).await,
                Self::Codex(p) => p.stream_chat(req, tx).await,
                Self::Custom(p) => p.stream_chat(req, tx).await,
            }
        };
        tokio::pin!(send);
        let idle =
            std::time::Duration::from_secs(setting("GAP_STREAM_IDLE_SECS", 180).clamp(1, 3600));
        let total = setting("GAP_STREAM_TOTAL_SECS", 0);
        let started = std::time::Instant::now();
        let mut calls = Vec::new();
        let mut ids = std::collections::HashSet::new();
        let mut text = false;
        let mut done = None;
        let mut finished = false;
        loop {
            let remaining = std::time::Duration::from_secs(total).saturating_sub(started.elapsed());
            if total > 0 && remaining.is_zero() {
                return Err(interrupted("Stream total timeout"));
            }
            let event = tokio::select! {
                biased;
                result = &mut send, if !finished => {
                    result?;
                    finished = true;
                    continue;
                }
                event = rx.recv() => event,
                _ = tokio::time::sleep(if total == 0 { idle } else { idle.min(remaining) }) => return Err(interrupted(if total > 0 && remaining <= idle { "Stream total timeout" } else { "Stream idle timeout" })),
            };
            match event {
                None => break,
                Some(StreamEvent::ToolCallReady(mut tc)) => {
                    if tc.arguments.trim().is_empty() {
                        tc.arguments = "{}".into();
                    }
                    if !tc.id.is_empty()
                        && !tc.name.trim().is_empty()
                        && serde_json::from_str::<serde_json::Value>(&tc.arguments)
                            .is_ok_and(|v| v.is_object())
                    {
                        let _ = out.send(StreamEvent::ToolCallReady(tc));
                    }
                }
                Some(StreamEvent::ToolCallDone(mut tc)) => {
                    // A tool without parameters, such as gap_review, is often
                    // called with nothing at all. That is complete, not broken.
                    if tc.arguments.trim().is_empty() {
                        tc.arguments = "{}".into();
                    }
                    if tc.id.is_empty() || !ids.insert(tc.id.clone()) || tc.name.trim().is_empty() {
                        return Err(rejected("a tool call had no name or a duplicate id"));
                    }
                    if !serde_json::from_str::<serde_json::Value>(&tc.arguments)
                        .is_ok_and(|v| v.is_object())
                    {
                        return Err(rejected(format!(
                            "the arguments of `{}` were not a JSON object",
                            tc.name
                        )));
                    }
                    let _ = out.send(StreamEvent::ToolCallReady(tc.clone()));
                    calls.push(tc);
                }
                Some(StreamEvent::Done { stop_reason }) => done = Some(stop_reason),
                Some(other) => {
                    if let StreamEvent::TextDelta(ref s) = other {
                        text |= !s.trim().is_empty();
                    }
                    let _ = out.send(other);
                }
            }
        }
        if !finished {
            send.await?;
        }
        let stop_reason = done.ok_or_else(|| interrupted("Missing terminal event"))?;
        if !text && calls.is_empty() {
            return Err(interrupted("Empty model response"));
        }
        for tc in calls {
            let _ = out.send(StreamEvent::ToolCallDone(tc));
        }
        let _ = out.send(StreamEvent::Done { stop_reason });
        Ok(())
    }
}

pub fn has_credentials(kind: ProviderKind, auth_store: &AuthStore) -> bool {
    match kind {
        ProviderKind::CodeBuddy => {
            auth_store.get_oauth("codebuddy").ok().flatten().is_some()
                || std::env::var("CODEBUDDY_API_KEY").is_ok_and(|s| !s.is_empty())
        }
        ProviderKind::Codex => auth_store.get_codex_oauth().is_some(),
        ProviderKind::Custom => custom::Config::load().is_ok_and(|c| !c.is_empty()),
    }
}

/// Whether a model recorded earlier can be asked again here and now.
pub fn is_available(kind: ProviderKind, model: &str, auth_store: &AuthStore) -> bool {
    has_credentials(kind, auth_store)
        && (kind != ProviderKind::Custom || custom::Config::load().is_ok_and(|c| c.knows(model)))
}

fn setting(name: &str, default: u64) -> u64 {
    std::env::var(name)
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(default)
}

fn network_retries() -> u64 {
    setting("GAP_NETWORK_RETRIES", 6).min(30)
}

/// How often one step may be sent back to the model for a usable response.
/// Follows the network setting so that 0 still means "never ask twice".
pub fn correction_limit() -> u64 {
    network_retries().min(2)
}

// Sub-agents started together must not retry together.
fn jittered(ms: u64) -> u64 {
    let half = ms / 2;
    half + uuid::Uuid::new_v4().as_u128() as u64 % (half + 1)
}

/// The transport worked but the response cannot be used. Sending the same
/// request again is not a remedy; telling the model what was wrong can be.
#[derive(Debug)]
struct Rejected(String);

impl std::fmt::Display for Rejected {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Unusable model response: {}", self.0)
    }
}
impl std::error::Error for Rejected {}

fn rejected(reason: impl Into<String>) -> anyhow::Error {
    Rejected(reason.into()).into()
}

pub fn rejected_output(error: &anyhow::Error) -> Option<&str> {
    error.downcast_ref::<Rejected>().map(|r| r.0.as_str())
}

#[cfg(test)]
pub(crate) fn rejected_for_test(reason: impl Into<String>) -> anyhow::Error {
    rejected(reason)
}

/// Shared OAuth login dispatcher for CLI and TUI surfaces.
pub async fn login_target<F>(
    target: &str,
    account_name: Option<&str>,
    auth_store: AuthStore,
    mut notify: F,
) -> Result<String>
where
    F: FnMut(String) + Send,
{
    let dest = auth_store.path().display().to_string();
    match target {
        "codebuddy" => {
            let p = CodeBuddyProvider::new(auth_store)?;
            let (name, _) = p
                .login_oauth(account_name, |url| {
                    notify(format!("Open in browser to login CodeBuddy:\n{url}"))
                })
                .await?;
            Ok(format!(
                "CodeBuddy account '{name}' saved & activated ({dest})"
            ))
        }
        "codex" => {
            let p = CodexProvider::new(auth_store)?;
            let (name, _) = p
                .login_browser(account_name, |url| {
                    notify(format!("Open in browser to login Codex:\n{url}"))
                })
                .await?;
            Ok(format!("Codex account '{name}' saved & activated ({dest})"))
        }
        "codex-device" => {
            let p = CodexProvider::new(auth_store)?;
            let (name, _) = p
                .login_device_code(account_name, |url, code| {
                    notify(format!("Visit {url} and enter code: {code}"))
                })
                .await?;
            Ok(format!("Codex account '{name}' saved & activated ({dest})"))
        }
        "custom" => {
            let path = custom::config_path()?;
            anyhow::bail!(
                "Custom endpoints use API keys. Set api_key_env or api_key in {}",
                path.display()
            )
        }
        other => {
            anyhow::bail!("Unknown login target '{other}'. Use codebuddy, codex, or codex-device.")
        }
    }
}

#[derive(Debug)]
struct Interrupted {
    message: String,
    retry_ms: Option<u64>,
}

impl std::fmt::Display for Interrupted {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}
impl std::error::Error for Interrupted {}

fn interrupted(message: impl Into<String>) -> anyhow::Error {
    Interrupted {
        message: message.into(),
        retry_ms: None,
    }
    .into()
}

async fn check_status(resp: reqwest::Response) -> Result<reqwest::Response> {
    let status = resp.status();
    if status.is_success() {
        return Ok(resp);
    }
    let retry_ms = codex::parse_retry_after_ms(resp.headers());
    let body = resp.text().await.unwrap_or_default();
    let message = format!("HTTP {status}: {body}");
    if is_transient_status(status.as_u16()) && !codex::is_terminal_rate_limit_error(&body) {
        return Err(Interrupted { message, retry_ms }.into());
    }
    anyhow::bail!(message)
}

/// Includes the 52x and 529 codes that proxies and overloaded backends use.
fn is_transient_status(status: u16) -> bool {
    matches!(status, 408 | 425 | 429 | 500 | 502..=504 | 507..=599)
}

/// Error codes delivered inside a stream that already answered 200.
fn is_transient_code(code: &serde_json::Value) -> bool {
    match code {
        serde_json::Value::Number(n) => n
            .as_u64()
            .and_then(|n| u16::try_from(n).ok())
            .is_some_and(is_transient_status),
        serde_json::Value::String(s) => matches!(
            s.as_str(),
            "server_error"
                | "internal_error"
                | "rate_limit_exceeded"
                | "temporarily_unavailable"
                | "server_is_overloaded"
                | "overloaded_error"
                | "overloaded"
                | "slow_down"
        ),
        _ => false,
    }
}

pub fn retryable(error: &anyhow::Error) -> bool {
    error.is::<Interrupted>()
        || error
            .downcast_ref::<reqwest::Error>()
            .is_some_and(|e| e.is_connect() || e.is_timeout() || e.is_body() || e.is_request())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn classifies_transient_failures() {
        for status in [408, 425, 429, 500, 502, 503, 504, 520, 524, 529] {
            assert!(is_transient_status(status), "{status}");
        }
        for status in [400, 401, 403, 404, 413, 422, 501, 505] {
            assert!(!is_transient_status(status), "{status}");
        }
        assert!(
            is_transient_code(&json!("server_is_overloaded")) && is_transient_code(&json!(503))
        );
        assert!(!is_transient_code(&json!("invalid_request")) && !is_transient_code(&json!(null)));
    }

    #[test]
    fn rejected_output_is_not_a_network_problem() {
        let error = rejected("cut off").context("outer");
        assert_eq!(rejected_output(&error), Some("cut off"));
        assert!(!retryable(&error));
        assert!(retryable(&interrupted("x").context("outer")));
    }

    #[test]
    fn jitter_stays_within_the_upper_half() {
        assert!((0..200).all(|_| (500..=1000).contains(&jittered(1000))));
    }
}
