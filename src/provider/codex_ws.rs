//! Persistent WebSocket transport for OpenAI Codex Responses API with
//! `previous_response_id` delta continuation and automatic SSE fallback,
//! modeled after Pi's `openai-codex-responses.js`.

use super::wire::{CodexStreamState, CompletedCodexTurn, extract_codex_error_code};
use crate::provider::interrupted;
use crate::provider::types::StreamEvent;
use anyhow::{Context, Result, anyhow};
use futures::{SinkExt, StreamExt};
use reqwest::header::HeaderMap;
use serde_json::{Map, Value};
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};
use tokio::net::TcpStream;
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::Message as WsMessage;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::{HeaderName, HeaderValue};
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};

pub(super) const OPENAI_BETA_RESPONSES_WEBSOCKETS: &str = "responses_websockets=2026-02-06";
const WEBSOCKET_CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
const SESSION_WS_IDLE_TTL: Duration = Duration::from_secs(5 * 60);
/// Server drops WebSockets at 60 minutes even mid-response; rotate at 45 minutes.
const SESSION_WS_MAX_AGE: Duration = Duration::from_secs(45 * 60);
const PREVIOUS_RESPONSE_NOT_FOUND_CODE: &str = "previous_response_not_found";
const WEBSOCKET_CONNECTION_LIMIT_REACHED_CODE: &str = "websocket_connection_limit_reached";

type WsStream = WebSocketStream<MaybeTlsStream<TcpStream>>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum CodexTransport {
    Auto,
    WebSocket,
    Sse,
}

impl CodexTransport {
    pub(super) fn from_env() -> Self {
        match std::env::var("GAP_CODEX_TRANSPORT")
            .ok()
            .map(|s| s.trim().to_ascii_lowercase())
            .as_deref()
        {
            Some("sse" | "http") => Self::Sse,
            Some("ws" | "websocket" | "websocket-cached") => Self::WebSocket,
            _ => Self::Auto,
        }
    }
}

fn has_proxy_env() -> bool {
    [
        "HTTPS_PROXY",
        "https_proxy",
        "HTTP_PROXY",
        "http_proxy",
        "ALL_PROXY",
        "all_proxy",
    ]
    .iter()
    .any(|k| std::env::var(k).is_ok_and(|v| !v.trim().is_empty()))
}

pub(super) fn resolve_codex_ws_url(http_url: &str) -> Option<String> {
    if let Some(rest) = http_url.strip_prefix("https://") {
        Some(format!("wss://{rest}"))
    } else if let Some(rest) = http_url.strip_prefix("http://") {
        Some(format!("ws://{rest}"))
    } else if http_url.starts_with("wss://") || http_url.starts_with("ws://") {
        Some(http_url.to_string())
    } else {
        None
    }
}

#[derive(Debug, Clone)]
struct WsContinuation {
    last_request_body: Value,
    last_response_id: String,
    last_response_items: Vec<Value>,
}

struct CachedWsEntry {
    stream: WsStream,
    created_at: Instant,
    last_used_at: Instant,
    continuation: Option<WsContinuation>,
    cache_route_id: Option<String>,
}

impl CachedWsEntry {
    fn is_expired(&self) -> bool {
        self.created_at.elapsed() >= SESSION_WS_MAX_AGE
            || self.last_used_at.elapsed() >= SESSION_WS_IDLE_TTL
    }
}

#[derive(Default)]
struct WsPoolInner {
    /// Checked-in idle sockets keyed by `(session_id, account_id)`.
    idle: HashMap<(String, String), CachedWsEntry>,
    /// Stateless warm sockets recycled from finished subagents or pre-dialed
    /// during sibling warmup, keyed by `(account_id, cache_route_id)` so L7
    /// `session-id` KV-cache shard affinity is preserved.
    warm_idle: HashMap<(String, String), Vec<CachedWsEntry>>,
    /// Sessions currently checked out (concurrent streams open an ephemeral socket).
    busy: HashSet<(String, String)>,
    /// Sessions that failed WebSocket before first event and should use SSE.
    sse_fallback: HashSet<String>,
}

#[derive(Clone, Default)]
pub(super) struct CodexWsPool {
    inner: Arc<Mutex<WsPoolInner>>,
}

struct WsSlotGuard {
    inner: Arc<Mutex<WsPoolInner>>,
    key: Option<(String, String)>,
}

impl WsSlotGuard {
    fn checkin(mut self, entry: Option<CachedWsEntry>) {
        let Some(key) = self.key.take() else {
            return;
        };
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        g.busy.remove(&key);
        if let Some(mut entry) = entry {
            if !entry.is_expired() {
                entry.last_used_at = Instant::now();
                if g.idle.len() > 64 {
                    g.idle.retain(|_, v| !v.is_expired());
                }
                g.idle.insert(key, entry);
            }
        }
    }
}

impl Drop for WsSlotGuard {
    fn drop(&mut self) {
        if let Some(key) = self.key.take() {
            let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            g.busy.remove(&key);
        }
    }
}

impl CodexWsPool {
    pub(super) fn new() -> Self {
        Self::default()
    }

    pub(super) fn should_try_ws(&self, session_key: Option<&str>) -> bool {
        match CodexTransport::from_env() {
            CodexTransport::Sse => return false,
            CodexTransport::WebSocket => {}
            CodexTransport::Auto => {
                if has_proxy_env() {
                    return false;
                }
            }
        }
        if let Some(sid) = session_key {
            let g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if g.sse_fallback.contains(sid) {
                return false;
            }
        }
        true
    }

    fn mark_sse_fallback(&self, session_key: Option<&str>) {
        if let Some(sid) = session_key {
            let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if g.sse_fallback.len() > 512 {
                g.sse_fallback.clear();
            }
            g.sse_fallback.insert(sid.to_owned());
        }
    }

    fn checkout(
        &self,
        key: &(String, String),
        cache_route_id: Option<&str>,
    ) -> (Option<CachedWsEntry>, Option<WsSlotGuard>) {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if g.busy.contains(key) {
            // Concurrent stream on the same session: use an ephemeral socket.
            return (None, None);
        }
        g.busy.insert(key.clone());
        let entry = g.idle.remove(key).filter(|e| !e.is_expired()).or_else(|| {
            let route = cache_route_id?;
            let warm_key = (key.1.clone(), route.to_owned());
            let bucket = g.warm_idle.get_mut(&warm_key)?;
            let mut chosen = None;
            while let Some(candidate) = bucket.pop() {
                if !candidate.is_expired() {
                    chosen = Some(candidate);
                    break;
                }
            }
            if bucket.is_empty() {
                g.warm_idle.remove(&warm_key);
            }
            chosen
        });
        (
            entry,
            Some(WsSlotGuard {
                inner: Arc::clone(&self.inner),
                key: Some(key.clone()),
            }),
        )
    }

    /// Recycle a completed subagent's warm WebSocket (dropping its turn
    /// continuation) so future sibling/next-wave subagents on the same
    /// `(account_id, cache_route_id)` reuse the TLS+WS connection with 0ms dial.
    pub(super) fn release_session(&self, session_key: &str) {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let keys: Vec<(String, String)> = g
            .idle
            .keys()
            .filter(|(sid, _)| sid == session_key)
            .cloned()
            .collect();
        for key in keys {
            if let Some(mut entry) = g.idle.remove(&key)
                && !entry.is_expired()
                && let Some(route) = entry.cache_route_id.clone()
            {
                entry.continuation = None;
                entry.last_used_at = Instant::now();
                Self::insert_warm(&mut g, (key.1, route), entry);
            }
        }
    }

    fn insert_warm(g: &mut WsPoolInner, warm_key: (String, String), entry: CachedWsEntry) {
        const MAX_PER_ROUTE: usize = 8;
        const MAX_TOTAL_WARM: usize = 32;
        g.warm_idle.retain(|_, v| {
            v.retain(|e| !e.is_expired());
            !v.is_empty()
        });
        let total: usize = g.warm_idle.values().map(Vec::len).sum();
        if total >= MAX_TOTAL_WARM {
            return;
        }
        let bucket = g.warm_idle.entry(warm_key).or_default();
        if bucket.len() < MAX_PER_ROUTE {
            bucket.push(entry);
        }
    }

    /// Best-effort background TCP+TLS+WS pre-dial for an upcoming sibling wave.
    pub(super) async fn prewarm(
        &self,
        ws_url: &str,
        headers: &HeaderMap,
        account_id: &str,
        cache_route_id: &str,
    ) {
        if !self.should_try_ws(None) {
            return;
        }
        let warm_key = (account_id.to_owned(), cache_route_id.to_owned());
        {
            let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(bucket) = g.warm_idle.get_mut(&warm_key) {
                bucket.retain(|e| !e.is_expired());
                if bucket.len() >= 4 {
                    return;
                }
            }
        }
        if let Ok(stream) = connect_ws(ws_url, headers).await {
            let now = Instant::now();
            let entry = CachedWsEntry {
                stream,
                created_at: now,
                last_used_at: now,
                continuation: None,
                cache_route_id: Some(cache_route_id.to_owned()),
            };
            let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            Self::insert_warm(&mut g, warm_key, entry);
        }
    }
}

pub(super) enum WsStreamOutcome {
    Completed,
    FallbackToSse,
}

enum AttemptError {
    Api(anyhow::Error, Option<String>),
    Transport {
        err: anyhow::Error,
        events_emitted: bool,
    },
}

async fn connect_ws(ws_url: &str, headers: &HeaderMap) -> Result<WsStream> {
    let mut req = ws_url
        .into_client_request()
        .context("invalid Codex WebSocket URL")?;
    for (name, val) in headers {
        let lower = name.as_str().to_ascii_lowercase();
        if matches!(
            lower.as_str(),
            "accept" | "content-type" | "openai-beta" | "host" | "connection" | "upgrade"
        ) {
            continue;
        }
        if let (Ok(hn), Ok(hv)) = (
            HeaderName::from_bytes(name.as_str().as_bytes()),
            HeaderValue::from_bytes(val.as_bytes()),
        ) {
            req.headers_mut().insert(hn, hv);
        }
    }
    req.headers_mut().insert(
        HeaderName::from_static("openai-beta"),
        HeaderValue::from_static(OPENAI_BETA_RESPONSES_WEBSOCKETS),
    );

    let secure = match req.uri().scheme_str() {
        Some("ws") => false,
        Some("wss") => true,
        _ => anyhow::bail!("Unsupported WebSocket scheme"),
    };
    let port = req
        .uri()
        .port_u16()
        .unwrap_or(if secure { 443 } else { 80 });
    let host = req
        .uri()
        .host()
        .context("missing WebSocket host")?
        .trim_matches(['[', ']'])
        .to_owned();
    let (ws, _resp) = tokio::time::timeout(WEBSOCKET_CONNECT_TIMEOUT, async {
        // Keep HTTP Upgrade outside the TLS measurement but inside the deadline.
        let stream = crate::provider::timing::dial(async {
            let tcp = TcpStream::connect((host.as_str(), port)).await?;
            if !secure {
                return Ok::<_, anyhow::Error>(MaybeTlsStream::Plain(tcp));
            }
            static CONFIG: OnceLock<Arc<rustls::ClientConfig>> = OnceLock::new();
            let cfg = CONFIG.get_or_init(|| Arc::new(crate::provider::timing::tls_config()));
            let name = rustls::pki_types::ServerName::try_from(host)?;
            let tls = tokio_rustls::TlsConnector::from(cfg.clone())
                .connect(name, tcp)
                .await?;
            Ok(MaybeTlsStream::Rustls(tls))
        })
        .await?;
        Ok::<_, anyhow::Error>(tokio_tungstenite::client_async(req, stream).await?)
    })
    .await
    .map_err(|_| anyhow!("Codex WebSocket connect timed out"))?
    .context("Codex WebSocket handshake failed")?;
    Ok(ws)
}

/// Remove fields that legitimately vary between turns without breaking continuation.
fn request_body_without_input(body: &Value) -> Map<String, Value> {
    let mut map = body.as_object().cloned().unwrap_or_default();
    map.remove("input");
    map.remove("previous_response_id");
    map.remove("max_output_tokens");
    map
}

fn get_cached_ws_input_delta(full_body: &Value, cont: &WsContinuation) -> Option<Vec<Value>> {
    if request_body_without_input(full_body) != request_body_without_input(&cont.last_request_body)
    {
        return None;
    }
    let current_input = full_body.get("input")?.as_array()?;
    let prev_input = cont.last_request_body.get("input")?.as_array()?;
    let baseline_len = prev_input.len() + cont.last_response_items.len();
    if current_input.len() < baseline_len {
        return None;
    }
    for (i, expected) in prev_input
        .iter()
        .chain(cont.last_response_items.iter())
        .enumerate()
    {
        if &current_input[i] != expected {
            return None;
        }
    }
    Some(current_input[baseline_len..].to_vec())
}

fn build_ws_request_frame(full_body: &Value, cont: Option<&WsContinuation>) -> (Value, bool) {
    let mut frame_obj = full_body.as_object().cloned().unwrap_or_default();
    let used_delta = if let Some(c) = cont
        && let Some(delta) = get_cached_ws_input_delta(full_body, c)
    {
        frame_obj.insert(
            "previous_response_id".into(),
            Value::String(c.last_response_id.clone()),
        );
        frame_obj.insert("input".into(), Value::Array(delta));
        true
    } else {
        false
    };
    frame_obj.insert("type".into(), Value::String("response.create".into()));
    (Value::Object(frame_obj), used_delta)
}

async fn run_single_ws_turn(
    model: &str,
    stream: &mut WsStream,
    frame: &Value,
    tx: &mpsc::UnboundedSender<StreamEvent>,
) -> std::result::Result<CompletedCodexTurn, AttemptError> {
    let probe = super::timing::ping_enabled();
    let mut timing = super::timing::start(probe);
    let payload = serde_json::to_string(frame).map_err(|e| AttemptError::Transport {
        err: e.into(),
        events_emitted: false,
    })?;
    stream
        .send(WsMessage::Text(payload.into()))
        .await
        .map_err(|e| AttemptError::Transport {
            err: anyhow!("Codex WebSocket send error: {e}"),
            events_emitted: false,
        })?;

    if let Some(t) = &mut timing {
        t.mark("sent_ms");
    }
    let _ = tx.send(StreamEvent::Transport {
        name: "ws",
        delta: Some(frame.get("previous_response_id").is_some()),
    });
    let mut state = CodexStreamState::new(model, super::write::offered(frame));
    let mut events_emitted = false;

    // Only diagnostic runs send control frames. Never wait for a Pong before reading data.
    let mut ping = probe.then(|| {
        let mut ticker = tokio::time::interval(Duration::from_secs(3));
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        (uuid::Uuid::new_v4(), ticker, 0usize)
    });
    loop {
        let next = if let (Some((nonce, ticker, sent)), Some(t)) = (&mut ping, &mut timing) {
            tokio::select! {
                biased;
                msg = stream.next() => msg,
                _ = ticker.tick(), if *sent < 100 => {
                    let mut bytes = nonce.as_bytes().to_vec();
                    bytes.push(t.ping() as u8);
                    *sent += 1;
                    stream.send(WsMessage::Ping(bytes.into())).await.map_err(|e| AttemptError::Transport {
                        err: e.into(), events_emitted
                    })?;
                    continue;
                }
            }
        } else {
            stream.next().await
        };
        let Some(msg) = next else { break };
        let msg = match msg {
            Ok(m) => m,
            Err(e) => {
                return Err(AttemptError::Transport {
                    err: anyhow!("Codex WebSocket read error: {e}"),
                    events_emitted,
                });
            }
        };
        let text = match msg {
            WsMessage::Text(t) => t.to_string(),
            WsMessage::Binary(b) => {
                String::from_utf8(b.to_vec()).map_err(|e| AttemptError::Transport {
                    err: anyhow!("Invalid UTF-8 Codex WebSocket frame: {e}"),
                    events_emitted,
                })?
            }
            WsMessage::Ping(p) => {
                let _ = stream.send(WsMessage::Pong(p)).await;
                continue;
            }
            WsMessage::Pong(p) => {
                if let (Some((nonce, _, _)), Some(t)) = (&ping, &mut timing)
                    && p.len() == 17
                    && p.starts_with(nonce.as_bytes())
                {
                    t.pong(p[16] as usize);
                }
                continue;
            }
            WsMessage::Close(frame) => {
                let reason = frame
                    .map(|f| format!("{} {}", f.code, f.reason))
                    .unwrap_or_else(|| "closed".into());
                return Err(AttemptError::Transport {
                    err: anyhow!("Codex WebSocket closed before response.completed ({reason})"),
                    events_emitted,
                });
            }
            WsMessage::Frame(_) => continue,
        };

        let trimmed = text.trim();
        if trimmed.is_empty() || trimmed == "[DONE]" {
            continue;
        }
        let v: Value = serde_json::from_str(trimmed).map_err(|e| AttemptError::Transport {
            err: anyhow!("Malformed Codex WebSocket JSON: {e}"),
            events_emitted,
        })?;
        if let Some(t) = &mut timing {
            t.observe(&v);
        }
        events_emitted = true;
        match state.handle_event(&v, tx) {
            Ok(true) => break,
            Ok(false) => {}
            Err(e) => {
                let code = extract_codex_error_code(&v).map(str::to_owned);
                return Err(AttemptError::Api(e, code));
            }
        }
    }

    if let Some(t) = timing {
        t.emit(tx);
    }
    state
        .finish(tx, "Codex WebSocket closed before response.completed")
        .map_err(|e| AttemptError::Transport {
            err: e,
            events_emitted,
        })
}

pub(super) struct WsStreamRequest<'a> {
    pub ws_url: &'a str,
    pub headers: &'a HeaderMap,
    pub model: &'a str,
    pub full_body: &'a Value,
    pub session_key: Option<&'a str>,
    pub cache_route_id: Option<&'a str>,
    pub account_id: &'a str,
}

impl CodexWsPool {
    pub(super) async fn stream(
        &self,
        req: WsStreamRequest<'_>,
        tx: &mpsc::UnboundedSender<StreamEvent>,
    ) -> Result<WsStreamOutcome> {
        let cache_key = req
            .session_key
            .map(|sid| (sid.to_owned(), req.account_id.to_owned()));
        let mut retried_missing_continuation = false;
        let mut retried_connection_limit = false;

        loop {
            let (cached_entry, mut slot_guard) = match &cache_key {
                Some(k) => self.checkout(k, req.cache_route_id),
                None => (None, None),
            };
            let reused = cached_entry.is_some();

            let mut entry = match cached_entry {
                Some(e) => e,
                None => match connect_ws(req.ws_url, req.headers).await {
                    Ok(stream) => CachedWsEntry {
                        stream,
                        created_at: Instant::now(),
                        last_used_at: Instant::now(),
                        continuation: None,
                        cache_route_id: req.cache_route_id.map(str::to_owned),
                    },
                    Err(err) => {
                        drop(slot_guard.take());
                        if CodexTransport::from_env() == CodexTransport::WebSocket {
                            return Err(interrupted(err.to_string()));
                        }
                        self.mark_sse_fallback(req.session_key);
                        return Ok(WsStreamOutcome::FallbackToSse);
                    }
                },
            };

            let (frame, used_delta) =
                build_ws_request_frame(req.full_body, entry.continuation.as_ref());
            match run_single_ws_turn(req.model, &mut entry.stream, &frame, tx).await {
                Ok(completed) => {
                    if let Some(resp_id) = completed.response_id {
                        entry.continuation = Some(WsContinuation {
                            last_request_body: req.full_body.clone(),
                            last_response_id: resp_id,
                            last_response_items: completed.replayed_output_items,
                        });
                    } else {
                        entry.continuation = None;
                    }
                    if let Some(guard) = slot_guard.take() {
                        guard.checkin(Some(entry));
                    }
                    return Ok(WsStreamOutcome::Completed);
                }
                Err(AttemptError::Api(err, code)) => {
                    let _ = entry.stream.close(None).await;
                    drop(slot_guard.take());
                    if code.as_deref() == Some(PREVIOUS_RESPONSE_NOT_FOUND_CODE)
                        && used_delta
                        && !retried_missing_continuation
                    {
                        retried_missing_continuation = true;
                        continue;
                    }
                    if code.as_deref() == Some(WEBSOCKET_CONNECTION_LIMIT_REACHED_CODE)
                        && !retried_connection_limit
                    {
                        retried_connection_limit = true;
                        continue;
                    }
                    return Err(err);
                }
                Err(AttemptError::Transport {
                    err,
                    events_emitted,
                }) => {
                    let _ = entry.stream.close(None).await;
                    drop(slot_guard.take());
                    // A stale reused socket that closed before any event arrived should
                    // simply reconnect once with a fresh full-context socket.
                    if reused && !events_emitted && !retried_missing_continuation {
                        retried_missing_continuation = true;
                        continue;
                    }
                    if !events_emitted && CodexTransport::from_env() != CodexTransport::WebSocket {
                        self.mark_sse_fallback(req.session_key);
                        return Ok(WsStreamOutcome::FallbackToSse);
                    }
                    return Err(interrupted(err.to_string()));
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn resolves_ws_url_from_http_endpoints() {
        assert_eq!(
            resolve_codex_ws_url("https://chatgpt.com/backend-api/codex/responses").as_deref(),
            Some("wss://chatgpt.com/backend-api/codex/responses")
        );
        assert_eq!(
            resolve_codex_ws_url("http://127.0.0.1:8080/codex/responses").as_deref(),
            Some("ws://127.0.0.1:8080/codex/responses")
        );
    }

    #[test]
    fn raw_write_continuation_sends_only_the_result() {
        let body = json!({"tools":[super::super::write::spec()],"input":[]});
        let (frame, _) = build_ws_request_frame(&body, None);
        let mut state = CodexStreamState::new("gpt-6.2-sol", super::super::write::offered(&frame));
        let (tx, _rx) = mpsc::unbounded_channel();
        let item = json!({"type":"custom_tool_call","id":"ctc_1","call_id":"call_1",
            "name":"edit","status":"completed","input":"*** Begin Patch\n*** Add File: x\n+first\n+last\n*** End Patch\n"});
        state
            .handle_event(
                &json!({"type":"response.output_item.done","item":item}),
                &tx,
            )
            .unwrap();
        state
            .handle_event(
                &json!({"type":"response.completed","response":{"id":"resp_1"}}),
                &tx,
            )
            .unwrap();
        let completed = state.finish(&tx, "incomplete").unwrap();
        let mut next = body.clone();
        let result = json!({"type":"custom_tool_call_output","call_id":"call_1","output":"ok"});
        next["input"] = json!([item, result]);
        let cont = WsContinuation {
            last_request_body: body,
            last_response_id: "resp_1".into(),
            last_response_items: completed.replayed_output_items,
        };
        let (frame, delta) = build_ws_request_frame(&next, Some(&cont));
        assert!(delta);
        assert_eq!(frame["input"], json!([result]));
    }

    #[test]
    fn builds_delta_continuation_when_prefix_matches_and_ignores_max_output_tokens() {
        let prev_body = json!({
            "model": "gpt-6.2-sol",
            "store": false,
            "stream": true,
            "max_output_tokens": 1000,
            "input": [
                {"role": "developer", "content": [{"type": "input_text", "text": "sys"}]},
                {"role": "user", "content": [{"type": "input_text", "text": "hi"}]}
            ]
        });
        let assistant_out = vec![json!({
            "type": "function_call",
            "id": "fc_1",
            "call_id": "call_1",
            "name": "read",
            "arguments": "{}",
            "status": "completed"
        })];
        let cont = WsContinuation {
            last_request_body: prev_body,
            last_response_id: "resp_1".into(),
            last_response_items: assistant_out.clone(),
        };

        let next_body = json!({
            "model": "gpt-6.2-sol",
            "store": false,
            "stream": true,
            "max_output_tokens": 2000,
            "input": [
                {"role": "developer", "content": [{"type": "input_text", "text": "sys"}]},
                {"role": "user", "content": [{"type": "input_text", "text": "hi"}]},
                assistant_out[0],
                {"type": "function_call_output", "call_id": "call_1", "output": "ok"}
            ]
        });
        let (frame, used_delta) = build_ws_request_frame(&next_body, Some(&cont));
        assert!(used_delta);
        assert_eq!(frame["type"], "response.create");
        assert_eq!(frame["previous_response_id"], "resp_1");
        assert_eq!(frame["input"].as_array().unwrap().len(), 1);
        assert_eq!(frame["input"][0]["type"], "function_call_output");

        // Changing tools invalidates continuation and falls back to full input.
        let mut changed_tools = next_body.clone();
        changed_tools["tools"] = json!([{"type": "function", "name": "bash"}]);
        let (frame2, used_delta2) = build_ws_request_frame(&changed_tools, Some(&cont));
        assert!(!used_delta2);
        assert!(frame2.get("previous_response_id").is_none());
        assert_eq!(frame2["input"].as_array().unwrap().len(), 4);
    }

    #[tokio::test]
    async fn websocket_reuses_connection_and_sends_previous_response_id_delta() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (tcp, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(tcp).await.unwrap();

            // Turn 1: full input
            let msg1 = ws.next().await.unwrap().unwrap();
            let frame1: Value = serde_json::from_str(msg1.to_text().unwrap()).unwrap();
            assert_eq!(frame1["type"], "response.create");
            assert!(frame1.get("previous_response_id").is_none());
            assert_eq!(frame1["input"].as_array().unwrap().len(), 2);

            for ev in [
                json!({"type": "response.created", "response": {"id": "resp_ws_1"}}),
                json!({
                    "type": "response.output_item.done",
                    "item": {
                        "type": "reasoning",
                        "id": "rs_ws_1",
                        "summary": [{"type": "summary_text", "text": "**Check**"}],
                        "encrypted_content": "gAAAA_ws_enc"
                    }
                }),
                json!({
                    "type": "response.output_item.done",
                    "item": {
                        "type": "function_call",
                        "id": "fc_ws_1",
                        "call_id": "call_ws_1",
                        "name": "read",
                        "arguments": r#"{"path":"a.rs"}"#,
                        "status": "completed"
                    }
                }),
                json!({
                    "type": "response.completed",
                    "response": {
                        "id": "resp_ws_1",
                        "status": "completed",
                        "usage": {"input_tokens": 50, "output_tokens": 10, "output_tokens_details":{"reasoning_tokens":3}}
                    }
                }),
            ] {
                ws.send(WsMessage::Text(ev.to_string().into()))
                    .await
                    .unwrap();
            }

            // Turn 2 on SAME socket: must send ONLY delta with previous_response_id!
            let msg2 = ws.next().await.unwrap().unwrap();
            let frame2: Value = serde_json::from_str(msg2.to_text().unwrap()).unwrap();
            assert_eq!(frame2["type"], "response.create");
            assert_eq!(frame2["previous_response_id"], "resp_ws_1");
            assert_eq!(frame2["input"].as_array().unwrap().len(), 1);
            assert_eq!(frame2["input"][0]["type"], "function_call_output");

            for ev in [
                json!({"type": "response.created", "response": {"id": "resp_ws_2"}}),
                json!({"type": "response.output_text.delta", "delta": "All good."}),
                json!({
                    "type": "response.output_item.done",
                    "item": {
                        "type": "message",
                        "id": "msg_ws_2",
                        "phase": "final_answer",
                        "content": [{"type": "output_text", "text": "All good."}]
                    }
                }),
                json!({
                    "type": "response.completed",
                    "response": {
                        "id": "resp_ws_2",
                        "status": "completed",
                        "usage": {"input_tokens": 60, "output_tokens": 5}
                    }
                }),
            ] {
                ws.send(WsMessage::Text(ev.to_string().into()))
                    .await
                    .unwrap();
            }
        });

        let pool = CodexWsPool::new();
        let ws_url = format!("ws://{addr}/codex/responses");
        let headers = HeaderMap::new();

        // Turn 1
        let body1 = json!({
            "model": "gpt-6.2-sol",
            "store": false,
            "stream": true,
            "input": [
                {"role": "developer", "content": [{"type": "input_text", "text": "sys"}]},
                {"role": "user", "content": [{"type": "input_text", "text": "read a.rs"}]}
            ]
        });
        let (tx1, mut rx1) = mpsc::unbounded_channel();
        let (out1, connections) = crate::provider::timing::measure(pool.stream(
            WsStreamRequest {
                ws_url: &ws_url,
                headers: &headers,
                model: "gpt-6.2-sol",
                full_body: &body1,
                session_key: Some("sess-ws-test"),
                cache_route_id: None,
                account_id: "acct-1",
            },
            &tx1,
        ))
        .await;
        let out1 = out1.unwrap();
        assert_eq!(connections.len(), 1);
        assert_eq!(connections[0].tls_ms, None);
        assert!(matches!(out1, WsStreamOutcome::Completed));

        assert!(matches!(
            rx1.try_recv(),
            Ok(StreamEvent::Transport {
                name: "ws",
                delta: Some(false)
            })
        ));
        let mut reasoning = None;
        let mut replay1 = None;
        while let Ok(ev) = rx1.try_recv() {
            if let StreamEvent::ReasoningTokens(n) = ev {
                reasoning = Some(n);
            }
            if let StreamEvent::ResponsesReplay(r) = ev {
                replay1 = Some(r);
            }
        }
        assert_eq!(reasoning, Some(3));
        let replay1 = replay1.expect("turn 1 emitted ResponsesReplay");
        let replayed_items = super::super::wire::serialize_assistant_items(
            "gpt-6.2-sol",
            "",
            &[crate::provider::types::ToolCall {
                id: "call_ws_1".into(),
                name: "read".into(),
                arguments: r#"{"path":"a.rs"}"#.into(),
            }],
            Some(&replay1),
            false,
        );

        // Turn 2: includes turn 1 input + replayed assistant items + tool output
        let mut input2 = body1["input"].as_array().unwrap().clone();
        input2.extend(replayed_items);
        input2.push(json!({
            "type": "function_call_output",
            "call_id": "call_ws_1",
            "output": "fn main() {}"
        }));
        let body2 = json!({
            "model": "gpt-6.2-sol",
            "store": false,
            "stream": true,
            "input": input2
        });
        let (tx2, mut rx2) = mpsc::unbounded_channel();
        let (out2, connections) = crate::provider::timing::measure(pool.stream(
            WsStreamRequest {
                ws_url: &ws_url,
                headers: &headers,
                model: "gpt-6.2-sol",
                full_body: &body2,
                session_key: Some("sess-ws-test"),
                cache_route_id: None,
                account_id: "acct-1",
            },
            &tx2,
        ))
        .await;
        let out2 = out2.unwrap();
        assert!(connections.is_empty());
        assert!(matches!(out2, WsStreamOutcome::Completed));
        assert!(matches!(
            rx2.try_recv(),
            Ok(StreamEvent::Transport {
                name: "ws",
                delta: Some(true)
            })
        ));

        let mut text = String::new();
        while let Ok(ev) = rx2.try_recv() {
            if let StreamEvent::TextDelta(d) = ev {
                text.push_str(&d);
            }
        }
        assert_eq!(text, "All good.");
        server.await.unwrap();
    }

    #[test]
    fn slot_guard_drop_releases_busy_key_without_checkin() {
        let pool = CodexWsPool::new();
        let key = ("sess-cancel".to_owned(), "acct-1".to_owned());

        let (entry1, guard1) = pool.checkout(&key, None);
        assert!(entry1.is_none());
        assert!(guard1.is_some());

        // While guard1 is alive, concurrent checkout cannot own the slot.
        let (_, guard2) = pool.checkout(&key, None);
        assert!(guard2.is_none());

        // Dropping guard1 (e.g. cancelled stream future) immediately frees busy.
        drop(guard1);
        let (_, guard3) = pool.checkout(&key, None);
        assert!(guard3.is_some());
    }

    #[tokio::test]
    async fn dropped_stream_future_does_not_leak_busy_slot() {
        use tokio_tungstenite::accept_async;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (connected_tx, connected_rx) = tokio::sync::oneshot::channel();
        let server = tokio::spawn(async move {
            let (tcp, _) = listener.accept().await.unwrap();
            let mut ws = accept_async(tcp).await.unwrap();
            // Wait for the client's first request frame, signal ready, then stall until client drops.
            let _ = ws.next().await;
            let _ = connected_tx.send(());
            let _ = ws.next().await;
        });

        let pool = CodexWsPool::new();
        let ws_url = format!("ws://{addr}/codex/responses");
        let headers = HeaderMap::new();
        let body = json!({
            "model": "gpt-6.2-sol",
            "store": false,
            "stream": true,
            "input": [{"role": "user", "content": [{"type": "input_text", "text": "hi"}]}]
        });
        let (tx, _rx) = mpsc::unbounded_channel();
        {
            let stream_fut = pool.stream(
                WsStreamRequest {
                    ws_url: &ws_url,
                    headers: &headers,
                    model: "gpt-6.2-sol",
                    full_body: &body,
                    session_key: Some("sess-drop"),
                    cache_route_id: None,
                    account_id: "acct-1",
                },
                &tx,
            );
            tokio::pin!(stream_fut);
            tokio::select! {
                _ = &mut stream_fut => panic!("stalled server should not finish stream"),
                _ = connected_rx => {}
            }
            // Leaving this block drops the in-flight stream future
            // (simulates user steer / cancel / timeout).
        }

        let key = ("sess-drop".to_owned(), "acct-1".to_owned());
        let (_, guard) = pool.checkout(&key, None);
        assert!(
            guard.is_some(),
            "busy slot must be released when stream future is dropped"
        );
        server.await.unwrap();
    }

    #[tokio::test]
    async fn released_subagent_ws_is_reused_by_next_sibling_on_same_route() {
        use tokio_tungstenite::accept_async;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            // Only ONE TCP connection should ever be accepted for two distinct subagent sessions.
            let (tcp, _) = listener.accept().await.unwrap();
            let mut ws = accept_async(tcp).await.unwrap();
            for (idx, resp_id) in ["resp_sub_1", "resp_sub_2"].into_iter().enumerate() {
                let raw = ws.next().await.unwrap().unwrap().into_text().unwrap();
                let frame: Value = serde_json::from_str(&raw).unwrap();
                assert!(
                    frame.get("previous_response_id").is_none(),
                    "recycled socket must clear continuation on turn {idx}"
                );
                let completed = json!({
                    "type": "response.completed",
                    "response": {
                        "id": resp_id,
                        "status": "completed",
                        "output": [{"type":"message","role":"assistant","content":[{"type":"output_text","text":"ok"}]}],
                        "usage": {"input_tokens": 10, "output_tokens": 2}
                    }
                });
                ws.send(WsMessage::Text(completed.to_string().into()))
                    .await
                    .unwrap();
            }
        });

        let pool = CodexWsPool::new();
        let ws_url = format!("ws://{addr}/codex/responses");
        let headers = HeaderMap::new();
        let body = json!({
            "model": "gpt-6.1-terra",
            "store": false,
            "stream": true,
            "input": [{"role": "user", "content": [{"type": "input_text", "text": "hi"}]}]
        });

        let (tx1, _rx1) = mpsc::unbounded_channel();
        let (res1, conns1) = crate::provider::timing::measure(pool.stream(
            WsStreamRequest {
                ws_url: &ws_url,
                headers: &headers,
                model: "gpt-6.1-terra",
                full_body: &body,
                session_key: Some("sub-1"),
                cache_route_id: Some("parent-worker"),
                account_id: "acct-1",
            },
            &tx1,
        ))
        .await;
        assert!(matches!(res1.unwrap(), WsStreamOutcome::Completed));
        assert_eq!(conns1.len(), 1);

        // Release sub-1's finished socket back to the warm pool for the same route.
        pool.release_session("sub-1");

        // Subagent 2 checks out the recycled warm socket with 0 new TCP/TLS dials.
        let (tx2, _rx2) = mpsc::unbounded_channel();
        let (res2, conns2) = crate::provider::timing::measure(pool.stream(
            WsStreamRequest {
                ws_url: &ws_url,
                headers: &headers,
                model: "gpt-6.1-terra",
                full_body: &body,
                session_key: Some("sub-2"),
                cache_route_id: Some("parent-worker"),
                account_id: "acct-1",
            },
            &tx2,
        ))
        .await;
        assert!(matches!(res2.unwrap(), WsStreamOutcome::Completed));
        assert!(
            conns2.is_empty(),
            "expected zero new connections when reusing warm subagent WS"
        );
        server.await.unwrap();
    }
}
