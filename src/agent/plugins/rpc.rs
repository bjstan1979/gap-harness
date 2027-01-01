//! Long-lived stdio JSON-RPC 2.0 (LF-delimited JSONL) client for Plugin v2.
use super::{
    DeliveryMode, PluginCapabilities, PluginDialogKind, PluginDialogRequest, PluginDialogResponse,
    PluginEntryStore, PluginSendMessage, PluginUiEvent, PluginUiSink, UiNotifyLevel,
};
use anyhow::{Context, Result, anyhow, bail, ensure};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::path::Path;
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, Command};
use tokio::sync::{Mutex as AsyncMutex, mpsc, oneshot, watch};

const MAX_LINE_BYTES: usize = 4 * 1024 * 1024;
const MAX_LOG_LINES: usize = 200;
const MAX_LOG_BYTES: usize = 64 * 1024;
const MAX_NOTIFY_CHARS: usize = 4_096;
const MAX_STATUS_CHARS: usize = 80;
const MAX_WIDGET_LINES: usize = 6;
const MAX_WIDGET_LINE_CHARS: usize = 200;
const MAX_DIALOG_ITEMS: usize = 64;
const MAX_DIALOG_TEXT_CHARS: usize = 1_024;
const MAX_ENTRY_DATA_BYTES: usize = 64 * 1024;
const MAX_SEND_MESSAGE_CHARS: usize = 8_192;

#[derive(Default)]
pub(super) struct LogBuffer {
    lines: VecDeque<String>,
    bytes: usize,
}

impl LogBuffer {
    pub(super) fn push(&mut self, mut line: String) {
        if line.len() > 2048 {
            let mut cut = 2048;
            while !line.is_char_boundary(cut) {
                cut -= 1;
            }
            line.truncate(cut);
            line.push('…');
        }
        self.bytes += line.len();
        self.lines.push_back(line);
        while self.lines.len() > MAX_LOG_LINES || self.bytes > MAX_LOG_BYTES {
            let Some(old) = self.lines.pop_front() else {
                break;
            };
            self.bytes = self.bytes.saturating_sub(old.len());
        }
    }

    pub(super) fn snapshot(&self) -> Vec<String> {
        self.lines.iter().cloned().collect()
    }
}

type PendingMap = Arc<Mutex<HashMap<u64, oneshot::Sender<Result<Value>>>>>;
type ProgressCallback = Arc<dyn Fn(String) + Send + Sync>;
type ProgressMap = Arc<Mutex<HashMap<String, ProgressCallback>>>;

pub(super) struct SpawnConfig<'a> {
    pub plugin_id: String,
    pub command: &'a [String],
    pub dir: &'a Path,
    pub env_overrides: &'a BTreeMap<String, String>,
    pub has_ui: bool,
    pub caps: PluginCapabilities,
    pub ui_sink: PluginUiSink,
    pub entry_store: Arc<PluginEntryStore>,
    pub status_keys: Arc<Mutex<BTreeSet<String>>>,
    pub widget_keys: Arc<Mutex<BTreeSet<String>>>,
    pub logs: Arc<Mutex<LogBuffer>>,
}

struct IncomingCtx {
    plugin_id: String,
    has_ui: bool,
    pending: PendingMap,
    progress: ProgressMap,
    tx_reply: mpsc::UnboundedSender<String>,
    caps: PluginCapabilities,
    ui_sink: PluginUiSink,
    entry_store: Arc<PluginEntryStore>,
    status_keys: Arc<Mutex<BTreeSet<String>>>,
    widget_keys: Arc<Mutex<BTreeSet<String>>>,
    logs: Arc<Mutex<LogBuffer>>,
}

pub(super) struct RpcPluginClient {
    plugin_id: String,
    next_id: AtomicU64,
    alive: Arc<AtomicBool>,
    pending: PendingMap,
    progress: ProgressMap,
    tx: mpsc::UnboundedSender<String>,
    child: AsyncMutex<Option<Child>>,
    logs: Arc<Mutex<LogBuffer>>,
    writer_task: tokio::task::JoinHandle<()>,
    stdout_task: tokio::task::JoinHandle<()>,
    stderr_task: tokio::task::JoinHandle<()>,
}

impl RpcPluginClient {
    pub(super) fn spawn(cfg: SpawnConfig<'_>) -> Result<Self> {
        let SpawnConfig {
            plugin_id,
            command,
            dir,
            env_overrides,
            has_ui,
            caps,
            ui_sink,
            entry_store,
            status_keys,
            widget_keys,
            logs,
        } = cfg;
        let exe = command.first().context("missing plugin executable")?;
        let mut cmd = Command::new(exe);
        crate::agent::secrets::strip(cmd.as_std_mut());
        for (k, v) in env_overrides {
            cmd.env(k, v);
        }
        #[cfg(windows)]
        cmd.creation_flags(0x08000000);
        let mut child = cmd
            .args(&command[1..])
            .current_dir(dir)
            .kill_on_drop(true)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .with_context(|| format!("failed to spawn plugin {plugin_id}"))?;

        let mut stdin = child.stdin.take().context("plugin stdin pipe missing")?;
        let stdout = child.stdout.take().context("plugin stdout pipe missing")?;
        let stderr = child.stderr.take().context("plugin stderr pipe missing")?;

        let (tx, mut rx) = mpsc::unbounded_channel::<String>();
        let alive = Arc::new(AtomicBool::new(true));
        let pending: PendingMap = Arc::new(Mutex::new(HashMap::new()));
        let progress: ProgressMap = Arc::new(Mutex::new(HashMap::new()));

        let alive_w = Arc::clone(&alive);
        let pending_w = Arc::clone(&pending);
        let writer_task = tokio::spawn(async move {
            while let Some(line) = rx.recv().await {
                if stdin.write_all(line.as_bytes()).await.is_err()
                    || stdin.write_all(b"\n").await.is_err()
                    || stdin.flush().await.is_err()
                {
                    break;
                }
            }
            let _ = stdin.shutdown().await;
            alive_w.store(false, Ordering::SeqCst);
            fail_all_pending(&pending_w, "plugin stdin closed");
        });

        let alive_r = Arc::clone(&alive);
        let incoming_ctx = IncomingCtx {
            plugin_id: plugin_id.clone(),
            has_ui,
            pending: Arc::clone(&pending),
            progress: Arc::clone(&progress),
            tx_reply: tx.clone(),
            caps,
            ui_sink,
            entry_store,
            status_keys,
            widget_keys,
            logs: Arc::clone(&logs),
        };
        let stdout_task = tokio::spawn(async move {
            let mut reader = BufReader::new(stdout);
            let mut buf = Vec::new();
            loop {
                buf.clear();
                match read_lf_line(&mut reader, &mut buf, MAX_LINE_BYTES).await {
                    Ok(0) => break,
                    Ok(_) => {
                        if buf.ends_with(b"\n") {
                            buf.pop();
                        }
                        if buf.ends_with(b"\r") {
                            buf.pop();
                        }
                        if buf.is_empty() {
                            continue;
                        }
                        let Ok(val) = serde_json::from_slice::<Value>(&buf) else {
                            if let Ok(mut guard) = incoming_ctx.logs.lock() {
                                guard.push(format!(
                                    "[protocol] ignored non-JSON stdout line ({} bytes)",
                                    buf.len()
                                ));
                            }
                            continue;
                        };
                        handle_incoming(val, &incoming_ctx);
                    }
                    Err(err) => {
                        if let Ok(mut guard) = incoming_ctx.logs.lock() {
                            guard.push(format!("[protocol] stdout read error: {err}"));
                        }
                        break;
                    }
                }
            }
            alive_r.store(false, Ordering::SeqCst);
            fail_all_pending(&incoming_ctx.pending, "plugin process exited");
        });

        let logs_e = Arc::clone(&logs);
        let stderr_task = tokio::spawn(async move {
            let mut reader = BufReader::new(stderr);
            let mut buf = Vec::new();
            loop {
                buf.clear();
                match read_lf_line(&mut reader, &mut buf, 16 * 1024).await {
                    Ok(0) => break,
                    Ok(_) => {
                        if buf.ends_with(b"\n") {
                            buf.pop();
                        }
                        if buf.ends_with(b"\r") {
                            buf.pop();
                        }
                        let line = String::from_utf8_lossy(&buf).into_owned();
                        if let Ok(mut guard) = logs_e.lock() {
                            guard.push(line);
                        }
                    }
                    Err(_) => break,
                }
            }
        });

        Ok(Self {
            plugin_id,
            next_id: AtomicU64::new(1),
            alive,
            pending,
            progress,
            tx,
            child: AsyncMutex::new(Some(child)),
            logs,
            writer_task,
            stdout_task,
            stderr_task,
        })
    }

    pub(super) fn is_alive(&self) -> bool {
        self.alive.load(Ordering::SeqCst)
    }

    pub(super) async fn call(
        &self,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> Result<Value> {
        self.call_cancellable(method, params, timeout, None).await
    }

    pub(super) async fn call_cancellable(
        &self,
        method: &str,
        params: Value,
        timeout: Duration,
        cancel_rx: Option<watch::Receiver<bool>>,
    ) -> Result<Value> {
        ensure!(self.is_alive(), "plugin {} is not running", self.plugin_id);
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (resp_tx, resp_rx) = oneshot::channel();
        {
            let mut guard = self.pending.lock().unwrap_or_else(|e| e.into_inner());
            guard.insert(id, resp_tx);
        }
        let msg = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        });
        let raw = serde_json::to_string(&msg)?;
        if self.tx.send(raw).is_err() {
            self.pending
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&id);
            bail!("plugin {} writer channel closed", self.plugin_id);
        }

        let wait_fut = async {
            match cancel_rx {
                Some(mut rx) => {
                    tokio::select! {
                        biased;
                        _ = crate::agent::shell::cancelled(&mut rx) => {
                            let _ = self.notify("$/cancelRequest", json!({ "id": id }));
                            Err(anyhow!("cancelled"))
                        }
                        res = resp_rx => match res {
                            Ok(inner) => inner,
                            Err(_) => Err(anyhow!("plugin {} closed before replying to {method}", self.plugin_id)),
                        }
                    }
                }
                None => match resp_rx.await {
                    Ok(inner) => inner,
                    Err(_) => Err(anyhow!(
                        "plugin {} closed before replying to {method}",
                        self.plugin_id
                    )),
                },
            }
        };

        match tokio::time::timeout(timeout, wait_fut).await {
            Ok(Ok(val)) => Ok(val),
            Ok(Err(err)) => {
                self.pending
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .remove(&id);
                Err(err)
            }
            Err(_) => {
                self.pending
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .remove(&id);
                let _ = self.notify("$/cancelRequest", json!({ "id": id }));
                if let Ok(mut guard) = self.logs.lock() {
                    guard.push(format!(
                        "[host] request {method} timed out after {}ms",
                        timeout.as_millis()
                    ));
                }
                bail!("plugin {} timed out on {method}", self.plugin_id)
            }
        }
    }

    pub(super) fn register_progress(&self, tool_call_id: String, cb: ProgressCallback) {
        self.progress
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(tool_call_id, cb);
    }

    pub(super) fn unregister_progress(&self, tool_call_id: &str) {
        self.progress
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(tool_call_id);
    }

    pub(super) fn notify(&self, method: &str, params: Value) -> Result<()> {
        ensure!(self.is_alive(), "plugin {} is not running", self.plugin_id);
        let msg = json!({
            "jsonrpc": "2.0",
            "method": method,
            "params": params,
        });
        let raw = serde_json::to_string(&msg)?;
        self.tx
            .send(raw)
            .map_err(|_| anyhow!("plugin {} writer channel closed", self.plugin_id))
    }

    pub(super) async fn shutdown(&self, timeout: Duration) {
        if self.is_alive() {
            let rpc_budget = timeout.min(Duration::from_millis(500));
            let _ = self.call("shutdown", json!({}), rpc_budget).await;
        }
        self.alive.store(false, Ordering::SeqCst);
        fail_all_pending(&self.pending, "plugin shutting down");
        if let Some(mut child) = self.child.lock().await.take() {
            let wait_budget = timeout.min(Duration::from_millis(500));
            if tokio::time::timeout(wait_budget, child.wait())
                .await
                .is_err()
            {
                let _ = child.kill().await;
                let _ = child.wait().await;
            }
        }
        self.writer_task.abort();
        self.stdout_task.abort();
        self.stderr_task.abort();
    }
}

impl Drop for RpcPluginClient {
    fn drop(&mut self) {
        self.alive.store(false, Ordering::SeqCst);
        fail_all_pending(&self.pending, "plugin dropped");
        self.writer_task.abort();
        self.stdout_task.abort();
        self.stderr_task.abort();
    }
}

fn fail_all_pending(pending: &PendingMap, reason: &str) {
    let mut guard = pending.lock().unwrap_or_else(|e| e.into_inner());
    for (_, tx) in guard.drain() {
        let _ = tx.send(Err(anyhow!("{reason}")));
    }
}

async fn read_lf_line<R: tokio::io::AsyncBufRead + Unpin>(
    reader: &mut R,
    out: &mut Vec<u8>,
    max_bytes: usize,
) -> std::io::Result<usize> {
    let mut total = 0;
    loop {
        let available = reader.fill_buf().await?;
        if available.is_empty() {
            return Ok(total);
        }
        if let Some(pos) = available.iter().position(|&b| b == b'\n') {
            let take = pos + 1;
            if total + take > max_bytes {
                reader.consume(take);
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "JSON-RPC line exceeds maximum size",
                ));
            }
            out.extend_from_slice(&available[..take]);
            reader.consume(take);
            return Ok(total + take);
        }
        let len = available.len();
        if total + len > max_bytes {
            reader.consume(len);
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "JSON-RPC line exceeds maximum size",
            ));
        }
        out.extend_from_slice(available);
        reader.consume(len);
        total += len;
    }
}

fn valid_slot_key(key: &str) -> bool {
    !key.is_empty()
        && key.len() <= 32
        && key
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'_')
}

fn handle_incoming(val: Value, ctx: &IncomingCtx) {
    let plugin_id = ctx.plugin_id.as_str();
    let pending = &ctx.pending;
    let tx_reply = &ctx.tx_reply;
    let ui_caps = ctx.caps.ui;
    let ui_sink = &ctx.ui_sink;
    let status_keys = &ctx.status_keys;
    let widget_keys = &ctx.widget_keys;
    let logs = &ctx.logs;

    let has_method = val.get("method").and_then(Value::as_str).is_some();
    if !has_method {
        if let Some(id) = val.get("id").and_then(Value::as_u64) {
            let waiter = pending
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&id);
            if let Some(tx) = waiter {
                if let Some(err) = val.get("error") {
                    let msg = err
                        .get("message")
                        .and_then(Value::as_str)
                        .unwrap_or("plugin returned JSON-RPC error");
                    let _ = tx.send(Err(anyhow!("{msg}")));
                } else {
                    let result = val.get("result").cloned().unwrap_or(Value::Null);
                    let _ = tx.send(Ok(result));
                }
            }
        }
        return;
    }

    let method = val["method"].as_str().unwrap_or("");
    let req_id = val.get("id").cloned();
    let params = val.get("params").cloned().unwrap_or(Value::Null);

    let reply_err = |code: i64, message: &str| {
        if let Some(id) = &req_id {
            let _ = tx_reply.send(
                json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "error": { "code": code, "message": message }
                })
                .to_string(),
            );
        }
    };
    let reply_ok = |result: Value| {
        if let Some(id) = &req_id {
            let _ = tx_reply.send(
                json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": result
                })
                .to_string(),
            );
        }
    };

    match method {
        "tool/progress" => {
            let call_id = params
                .get("tool_call_id")
                .and_then(Value::as_str)
                .unwrap_or("");
            let text = params
                .get("text")
                .or_else(|| params.get("tail"))
                .and_then(Value::as_str)
                .unwrap_or("");
            if !call_id.is_empty() && !text.is_empty() {
                let cb = ctx
                    .progress
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .get(call_id)
                    .cloned();
                if let Some(cb) = cb {
                    cb(text.chars().take(2000).collect());
                }
            }
        }
        "ui/notify" => {
            if !ui_caps.notify {
                if let Ok(mut g) = logs.lock() {
                    g.push("[host] rejected ui/notify (missing capabilities.ui 'notify')".into());
                }
                reply_err(-32003, "ui/notify capability not declared");
                return;
            }
            let message = params
                .get("message")
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or("");
            if message.is_empty() {
                reply_err(-32602, "missing non-empty message");
                return;
            }
            let clipped: String = message.chars().take(MAX_NOTIFY_CHARS).collect();
            let level = match params.get("level").and_then(Value::as_str) {
                Some("warning" | "warn") => UiNotifyLevel::Warning,
                Some("error") => UiNotifyLevel::Error,
                _ => UiNotifyLevel::Info,
            };
            ui_sink.emit(PluginUiEvent::Notify {
                plugin_id: plugin_id.to_owned(),
                level,
                message: clipped,
            });
            reply_ok(json!({ "ok": true }));
        }
        "ui/status" => {
            if !ui_caps.status {
                if let Ok(mut g) = logs.lock() {
                    g.push("[host] rejected ui/status (missing capabilities.ui 'status')".into());
                }
                reply_err(-32003, "ui/status capability not declared");
                return;
            }
            let key = params
                .get("key")
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or("");
            if !valid_slot_key(key) {
                reply_err(-32602, "invalid status key (use 1..32 chars [a-z0-9_-])");
                return;
            }
            let text = params
                .get("text")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(|s| s.chars().take(MAX_STATUS_CHARS).collect::<String>());
            let full_key = format!("{plugin_id}:{key}");
            if let Ok(mut keys) = status_keys.lock() {
                if text.is_some() {
                    keys.insert(full_key.clone());
                } else {
                    keys.remove(&full_key);
                }
            }
            ui_sink.emit(PluginUiEvent::Status {
                key: full_key,
                text,
            });
            reply_ok(json!({ "ok": true }));
        }
        "ui/widget" => {
            if !ui_caps.widget {
                if let Ok(mut g) = logs.lock() {
                    g.push("[host] rejected ui/widget (missing capabilities.ui 'widget')".into());
                }
                reply_err(-32003, "ui/widget capability not declared");
                return;
            }
            let key = params
                .get("key")
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or("");
            if !valid_slot_key(key) {
                reply_err(-32602, "invalid widget key (use 1..32 chars [a-z0-9_-])");
                return;
            }
            let lines: Option<Vec<String>> = params
                .get("lines")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(Value::as_str)
                        .take(MAX_WIDGET_LINES)
                        .map(|s| s.chars().take(MAX_WIDGET_LINE_CHARS).collect::<String>())
                        .collect::<Vec<_>>()
                })
                .filter(|v| !v.is_empty());
            let full_key = format!("{plugin_id}:{key}");
            if let Ok(mut keys) = widget_keys.lock() {
                if lines.is_some() {
                    keys.insert(full_key.clone());
                } else {
                    keys.remove(&full_key);
                }
            }
            ui_sink.emit(PluginUiEvent::Widget {
                key: full_key,
                lines,
            });
            reply_ok(json!({ "ok": true }));
        }
        "ui/confirm" | "ui/select" | "ui/input" => {
            if !ui_caps.dialog {
                if let Ok(mut g) = logs.lock() {
                    g.push(format!(
                        "[host] rejected {method} (missing capabilities.ui 'dialog')"
                    ));
                }
                reply_err(-32003, "ui dialog capability not declared");
                return;
            }
            let Some(id) = req_id.clone() else {
                return;
            };
            if !ctx.has_ui {
                let cancelled_result = match method {
                    "ui/confirm" => json!({ "confirmed": false, "cancelled": true }),
                    "ui/select" => json!({ "value": null, "index": null, "cancelled": true }),
                    _ => json!({ "value": null, "cancelled": true }),
                };
                let _ = tx_reply.send(
                    json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": cancelled_result
                    })
                    .to_string(),
                );
                return;
            }
            let title = params
                .get("title")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or(plugin_id)
                .chars()
                .take(120)
                .collect::<String>();
            let timeout_ms = params
                .get("timeout_ms")
                .and_then(Value::as_u64)
                .filter(|&ms| ms > 0)
                .map(|ms| ms.min(300_000));

            let kind = match method {
                "ui/confirm" => {
                    let message = params
                        .get("message")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .chars()
                        .take(MAX_DIALOG_TEXT_CHARS)
                        .collect();
                    PluginDialogKind::Confirm { message }
                }
                "ui/select" => {
                    let items: Vec<String> = params
                        .get("items")
                        .and_then(Value::as_array)
                        .map(|arr| {
                            arr.iter()
                                .filter_map(Value::as_str)
                                .take(MAX_DIALOG_ITEMS)
                                .map(|s| s.chars().take(200).collect::<String>())
                                .collect()
                        })
                        .unwrap_or_default();
                    if items.is_empty() {
                        reply_err(-32602, "ui/select requires non-empty items array");
                        return;
                    }
                    PluginDialogKind::Select { items }
                }
                _ => {
                    let placeholder = params
                        .get("placeholder")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .chars()
                        .take(120)
                        .collect();
                    let initial = params
                        .get("initial")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .chars()
                        .take(MAX_DIALOG_TEXT_CHARS)
                        .collect();
                    PluginDialogKind::Input {
                        placeholder,
                        initial,
                    }
                }
            };

            let (reply_tx, reply_rx) = oneshot::channel::<PluginDialogResponse>();
            ui_sink.emit(PluginUiEvent::Dialog(PluginDialogRequest {
                plugin_id: plugin_id.to_owned(),
                title,
                kind,
                timeout_ms,
                reply: Arc::new(Mutex::new(Some(reply_tx))),
            }));

            let tx_out = tx_reply.clone();
            let method_owned = method.to_owned();
            tokio::spawn(async move {
                let response = match timeout_ms {
                    Some(ms) => tokio::time::timeout(Duration::from_millis(ms + 250), reply_rx)
                        .await
                        .ok()
                        .and_then(Result::ok)
                        .unwrap_or(PluginDialogResponse::Cancelled),
                    None => reply_rx
                        .await
                        .unwrap_or(PluginDialogResponse::Cancelled),
                };
                let result = match (method_owned.as_str(), response) {
                    ("ui/confirm", PluginDialogResponse::Confirmed(ok)) => {
                        json!({ "confirmed": ok, "cancelled": false })
                    }
                    ("ui/confirm", _) => json!({ "confirmed": false, "cancelled": true }),
                    ("ui/select", PluginDialogResponse::Selected { index, value }) => {
                        json!({ "index": index, "value": value, "cancelled": false })
                    }
                    ("ui/select", _) => {
                        json!({ "index": null, "value": null, "cancelled": true })
                    }
                    (_, PluginDialogResponse::Text(value)) => {
                        json!({ "value": value, "cancelled": false })
                    }
                    (_, _) => json!({ "value": null, "cancelled": true }),
                };
                let _ = tx_out.send(
                    json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": result
                    })
                    .to_string(),
                );
            });
        }
        "session/append_entry" => {
            if !ctx.caps.session_entries {
                if let Ok(mut g) = logs.lock() {
                    g.push(
                        "[host] rejected session/append_entry (missing capabilities.session_entries)"
                            .into(),
                    );
                }
                reply_err(-32003, "session_entries capability not declared");
                return;
            }
            let kind = params
                .get("kind")
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or("");
            if !valid_slot_key(kind) {
                reply_err(-32602, "invalid entry kind (use 1..32 chars [a-z0-9_-])");
                return;
            }
            let data = params.get("data").cloned().unwrap_or(Value::Null);
            let encoded_len = serde_json::to_string(&data).map(|s| s.len()).unwrap_or(usize::MAX);
            if encoded_len > MAX_ENTRY_DATA_BYTES {
                reply_err(-32602, "entry data exceeds 64 KiB limit");
                return;
            }
            let entry = ctx
                .entry_store
                .append(plugin_id.to_owned(), kind.to_owned(), data);
            reply_ok(json!({
                "ok": true,
                "id": entry.id,
                "timestamp": entry.timestamp,
            }));
        }
        "session/get_entries" => {
            if !ctx.caps.session_entries {
                if let Ok(mut g) = logs.lock() {
                    g.push(
                        "[host] rejected session/get_entries (missing capabilities.session_entries)"
                            .into(),
                    );
                }
                reply_err(-32003, "session_entries capability not declared");
                return;
            }
            let kind = params
                .get("kind")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let limit = params
                .get("limit")
                .and_then(Value::as_u64)
                .map(|n| (n as usize).clamp(1, 500))
                .unwrap_or(200);
            let entries = ctx.entry_store.query(plugin_id, kind, limit);
            reply_ok(json!({ "entries": entries }));
        }
        "agent/send_message" => {
            if !ctx.caps.send_message {
                if let Ok(mut g) = logs.lock() {
                    g.push(
                        "[host] rejected agent/send_message (missing capabilities.send_message)"
                            .into(),
                    );
                }
                reply_err(-32003, "send_message capability not declared");
                return;
            }
            let content = params
                .get("content")
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or("");
            if content.is_empty() {
                reply_err(-32602, "missing non-empty content");
                return;
            }
            let content: String = content.chars().take(MAX_SEND_MESSAGE_CHARS).collect();
            let deliver_as = match params.get("deliver_as").and_then(Value::as_str) {
                Some("steer") => DeliveryMode::Steer,
                Some("next_turn" | "nextTurn") => DeliveryMode::NextTurn,
                _ => DeliveryMode::FollowUp,
            };
            let trigger_turn = params
                .get("trigger_turn")
                .and_then(Value::as_bool)
                .unwrap_or(deliver_as != DeliveryMode::NextTurn);
            if deliver_as == DeliveryMode::NextTurn {
                ctx.entry_store.push_next_turn(content);
            } else {
                ui_sink.emit(PluginUiEvent::SendMessage(PluginSendMessage {
                    plugin_id: plugin_id.to_owned(),
                    content,
                    deliver_as,
                    trigger_turn,
                }));
            }
            reply_ok(json!({ "ok": true }));
        }
        other => {
            if let Ok(mut g) = logs.lock() {
                g.push(format!("[host] unsupported plugin method: {other}"));
            }
            reply_err(-32601, &format!("unsupported method: {other}"));
        }
    }
}
