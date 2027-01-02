mod anthropic_wire;
pub mod auth_store;
pub(crate) mod cache_trace;
mod chat_wire;
pub mod codebuddy;
pub mod codex;
pub mod custom;
mod network;
mod sse;
pub(crate) mod timing;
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

    /// Whether to count replayed thinking, and whether it covers earlier turns.
    pub(crate) fn reasoning_replay(&self, model: &str) -> (bool, bool) {
        match self {
            Self::CodeBuddy(p) => (p.replays_reasoning(model), false),
            Self::Codex(_) => (false, false),
            Self::Custom(p) => p.reasoning_replay(model),
        }
    }

    /// Notify the provider after a session compaction so sticky routing IDs
    /// (such as CodeBuddy's `X-Conversation-ID`) rotate cleanly.
    pub fn on_session_compacted(&self, session_id: &str) {
        if let Self::CodeBuddy(p) = self {
            p.reset_conversation(session_id);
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
        probe: Option<&crate::provider::cache_trace::Probe>,
        allow_empty: bool,
    ) -> Result<()> {
        let retries = network_retries();
        let fast_limit = setting("GAP_FAST_CONNECT_RETRIES", 3);
        let mut streak = network::FastFailures::default();
        for attempt in 0..=retries {
            let _ = tx.send(StreamEvent::AttemptStarted);
            let started = std::time::Instant::now();
            let mut first = None;
            let (result, connections) =
                timing::measure(self.attempt(req.clone(), &tx, probe, allow_empty, &mut first))
                    .await;
            let elapsed = started.elapsed();
            let mut row = timing::Attempt {
                duration_ms: elapsed.as_millis() as u64,
                first_event_ms: first.map(|t| t.duration_since(started).as_millis() as u64),
                backoff_ms: 0,
                error: None,
                connections,
            };
            let err = match result {
                Ok(()) => {
                    let _ = tx.send(StreamEvent::AttemptTiming(row));
                    return Ok(());
                }
                Err(e) => e,
            };
            let transient = err.downcast_ref::<Interrupted>();
            let effective_retries = transient
                .and_then(|e| e.max_retries)
                .map_or(retries, |cap| retries.min(cap));
            let transport = network::transport_class(&err);
            let class = transport.unwrap_or_else(|| {
                let Some(e) = transient else { return "other" };
                if e.empty_response {
                    "empty_response"
                } else if e.message.starts_with("HTTP 429") {
                    "rate_limit"
                } else if e.message.starts_with("HTTP ") {
                    "http_transient"
                } else if matches!(
                    e.message.as_str(),
                    "Stream idle timeout" | "Stream total timeout"
                ) {
                    "stream_timeout"
                } else {
                    "stream_interrupted"
                }
            });
            row.error = Some(class);
            let _ = tx.send(StreamEvent::AttemptTiming(row));
            let fast_limit =
                streak.exhausted(class, elapsed, fast_limit) && attempt < effective_retries;
            let _ = tx.send(StreamEvent::AttemptFailed { class, fast_limit });
            if fast_limit || attempt >= effective_retries || !retryable(&err) {
                if transport.is_some() && retryable(&err) {
                    let why = if fast_limit {
                        "fast connection retry limit"
                    } else {
                        "retry limit"
                    };
                    return Err(interrupted(format!(
                        "Network failure ({class}, {why}, {} attempts)",
                        attempt + 1
                    )));
                }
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
            let reason = transport
                .map(str::to_owned)
                .unwrap_or_else(|| compact_retry_reason(&err));
            let _ = tx.send(StreamEvent::Retry(format!(
                "Stream interrupted ({reason}); retry {}/{effective_retries} in {delay} ms",
                attempt + 1
            )));
            let wait = std::time::Instant::now();
            tokio::time::sleep(std::time::Duration::from_millis(delay)).await;
            let _ = tx.send(StreamEvent::BackoffElapsed(
                wait.elapsed().as_millis() as u64
            ));
        }
        unreachable!()
    }

    // Text is provisional. Release the whole tool batch only after a valid terminal event.
    async fn attempt(
        &self,
        req: ChatRequest,
        out: &mpsc::UnboundedSender<StreamEvent>,
        probe: Option<&cache_trace::Probe>,
        allow_empty: bool,
        first: &mut Option<std::time::Instant>,
    ) -> Result<()> {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let send = async {
            match self {
                Self::CodeBuddy(p) => p.stream_chat(req, tx, probe).await,
                Self::Codex(p) => p.stream_chat(req, tx, probe).await,
                Self::Custom(p) => p.stream_chat(req, tx, probe).await,
            }
        };
        tokio::pin!(send);
        let idle =
            std::time::Duration::from_secs(setting("GAP_STREAM_IDLE_SECS", 180).clamp(1, 3600));
        let total = setting("GAP_STREAM_TOTAL_SECS", 0);
        let started = std::time::Instant::now();
        let mut calls = Vec::new();
        let mut replay = None;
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
            if first.is_none()
                && matches!(
                    &event,
                    Some(
                        StreamEvent::TextDelta(_)
                            | StreamEvent::ThinkingDelta(_)
                            | StreamEvent::FirstToolDelta
                            | StreamEvent::ToolCallReady(_)
                            | StreamEvent::ToolCallDone(_)
                    )
                )
            {
                *first = Some(std::time::Instant::now());
            }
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
                    // A tool without parameters is often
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
                Some(StreamEvent::ResponsesReplay(r)) => replay = Some(r),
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
        if !text && calls.is_empty() && !allow_empty {
            return Err(empty_model_response());
        }
        for tc in calls {
            let _ = out.send(StreamEvent::ToolCallDone(tc));
        }
        if let Some(replay) = replay {
            let _ = out.send(StreamEvent::ResponsesReplay(replay));
        }
        let _ = out.send(StreamEvent::Done { stop_reason });
        Ok(())
    }

    pub fn release_session_ws(&self, session_id: &str) {
        if let Self::Codex(c) = self {
            c.release_session_ws(session_id);
        }
    }

    pub async fn prewarm_ws(&self, cache_route_id: &str) {
        if let Self::Codex(c) = self {
            c.prewarm_ws(cache_route_id).await;
        }
    }
}

pub(crate) fn codex_raw_edit_enabled() -> bool {
    codex::raw_edit_enabled()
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
    max_retries: Option<u64>,
    empty_response: bool,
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
        max_retries: None,
        empty_response: false,
    }
    .into()
}

fn empty_model_response() -> anyhow::Error {
    Interrupted {
        message: "Empty model response".into(),
        retry_ms: None,
        // A completed stream with zero text and zero tool calls is rarely fixed
        // by 6 identical blind retries; cap to 1 blind retry and let the runner
        // issue a single corrective prompt if needed.
        max_retries: Some(1),
        empty_response: true,
    }
    .into()
}

pub fn is_empty_response(error: &anyhow::Error) -> bool {
    error
        .downcast_ref::<Interrupted>()
        .is_some_and(|e| e.empty_response)
}

#[cfg(test)]
pub(crate) fn empty_response_for_test() -> anyhow::Error {
    empty_model_response()
}

fn extract_request_id(text: &str) -> Option<&str> {
    let lower = text.to_ascii_lowercase();
    for marker in ["request id ", "request_id=", "request-id: "] {
        if let Some(pos) = lower.find(marker) {
            let rest = text[pos + marker.len()..].trim_start();
            let token = rest
                .split(|c: char| {
                    c.is_whitespace() || matches!(c, ',' | ';' | ')' | ']' | '"' | '\'')
                })
                .next()
                .map(|s| s.trim_end_matches('.'))
                .filter(|s| !s.is_empty());
            if token.is_some() {
                return token;
            }
        }
    }
    None
}

fn compact_retry_reason(err: &anyhow::Error) -> String {
    let raw = err.to_string();
    let collapsed = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.is_empty() {
        return "transient error".into();
    }
    // Preserve OpenAI's trailing request ID instead of cutting off mid help-center URL.
    if collapsed.starts_with("An error occurred while processing your request.") {
        if let Some(req_id) = extract_request_id(&collapsed) {
            return format!("Server error (request ID {req_id})");
        }
        return "Server error (upstream processing failure)".into();
    }
    let max_chars = 120;
    if collapsed.chars().count() > max_chars {
        let req_suffix = extract_request_id(&collapsed).map(|id| format!(" (request ID {id})"));
        let reserve = req_suffix
            .as_ref()
            .map_or(1, |s| s.chars().count().saturating_add(1));
        let keep = max_chars.saturating_sub(reserve).max(20);
        let mut out: String = collapsed.chars().take(keep).collect();
        out.push('…');
        if let Some(suffix) = req_suffix {
            out.push_str(&suffix);
        }
        out
    } else {
        collapsed
    }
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
        return Err(Interrupted {
            message,
            retry_ms,
            max_retries: None,
            empty_response: false,
        }
        .into());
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

    #[test]
    fn empty_response_is_retryable_and_identifiable() {
        let err = empty_model_response();
        assert!(retryable(&err));
        assert!(is_empty_response(&err));
        assert!(!is_empty_response(&interrupted("Stream idle timeout")));
        assert_eq!(compact_retry_reason(&err), "Empty model response");
    }

    #[test]
    fn compact_retry_reason_collapses_whitespace_and_truncates() {
        let long = anyhow::anyhow!("HTTP 502:\n  <html>\t{}</html>", "x".repeat(200));
        let reason = compact_retry_reason(&long);
        assert!(!reason.contains('\n') && !reason.contains('\t'));
        assert!(reason.ends_with('…'));
        assert_eq!(reason.chars().count(), 120);
    }

    #[test]
    fn compact_retry_reason_preserves_openai_request_id() {
        let err = anyhow::anyhow!(
            "An error occurred while processing your request. You can retry your request, or contact us through our help center at https://help.openai.com if the error persists. Please include the request ID req_9f8e7d6c in your message."
        );
        assert_eq!(
            compact_retry_reason(&err),
            "Server error (request ID req_9f8e7d6c)"
        );
    }
}
