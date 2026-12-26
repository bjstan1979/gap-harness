//! Asynchronous Rust LSP diagnostic backend for the `[verify]` channel.
//!
//! Lazily starts one `rust-analyzer` process per Cargo workspace root, pushes
//! `didOpen` / `didChange` / `didSave` notifications after `.rs` edits, and
//! listens asynchronously for `textDocument/publishDiagnostics`.
//! - Never blocks tool waves (`0ms` on the critical path).
//! - Completely silent when a file has zero error diagnostics.
//! - Drops stale diagnostics using both LSP document `version` and
//!   `ChannelHub` monotonic `generation` tokens.
//! - Deduplicates repeated diagnostics within a publish batch and relies on
//!   `ChannelHub`'s committed alert snapshot to avoid re-emitting unchanged
//!   errors across turns.
//! - Opt out anytime via `GAP_LSP_VERIFY=0` (or `GAP_SHADOW_VERIFY=0`).
//! - Override the LSP executable via `GAP_LSP_RUST_CMD` (e.g. for tests).

use crate::agent::channels::ChannelHub;
use serde_json::{Value, json};
use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex as StdMutex, OnceLock};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, Command};
use tokio::sync::{Mutex as AsyncMutex, oneshot};

const INIT_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_DIAGNOSTICS_SHOWN: usize = 3;
const MAX_ERROR_CHARS: usize = 220;

fn lsp_verify_enabled() -> bool {
    !matches!(
        std::env::var("GAP_LSP_VERIFY").ok().as_deref(),
        Some("0" | "false" | "off" | "no")
    )
}

#[derive(Clone)]
struct TrackedDoc {
    rel_path: String,
    generation: u64,
    version: i64,
    channels: ChannelHub,
}

struct LspClient {
    _child: AsyncMutex<Child>,
    writer: Arc<AsyncMutex<ChildStdin>>,
    tracked: Arc<StdMutex<HashMap<String, TrackedDoc>>>,
}

enum PoolEntry {
    Ready(Arc<LspClient>),
    Unavailable,
}

type LspPool = AsyncMutex<HashMap<PathBuf, PoolEntry>>;

fn pool() -> &'static LspPool {
    static POOL: OnceLock<LspPool> = OnceLock::new();
    POOL.get_or_init(|| AsyncMutex::new(HashMap::new()))
}

/// Spawn non-blocking background LSP notifications for modified `.rs` files.
pub fn spawn_for_rust_paths(
    targets: Vec<(PathBuf, String, u64)>,
    cwd: PathBuf,
    channels: ChannelHub,
) {
    if targets.is_empty() || !lsp_verify_enabled() {
        return;
    }
    tokio::spawn(async move {
        let mut by_root: HashMap<PathBuf, Vec<(PathBuf, String, u64)>> = HashMap::new();
        for item in targets {
            if let Some(root) = find_cargo_workspace_root(&item.0, &cwd) {
                by_root.entry(root).or_default().push(item);
            }
        }
        for (root, files) in by_root {
            let Some(client) = get_or_start_client(&root).await else {
                continue;
            };
            for (path, rel, generation) in files {
                let _ = client
                    .notify_file_changed(&path, rel, generation, &channels)
                    .await;
            }
        }
    });
}

/// Find the Cargo workspace root (preferring an ancestor `Cargo.toml` with `[workspace]`).
pub(crate) fn find_cargo_workspace_root(file_path: &Path, cwd: &Path) -> Option<PathBuf> {
    let start = file_path.parent().unwrap_or(cwd);
    let mut nearest: Option<PathBuf> = None;
    let mut workspace: Option<PathBuf> = None;
    for dir in start.ancestors() {
        let manifest = dir.join("Cargo.toml");
        if manifest.is_file() {
            if nearest.is_none() {
                nearest = Some(dir.to_path_buf());
            }
            if let Ok(text) = std::fs::read_to_string(&manifest)
                && text.lines().any(|l| l.trim() == "[workspace]")
            {
                workspace = Some(dir.to_path_buf());
            }
        }
    }
    let root = workspace.or(nearest)?;
    Some(std::fs::canonicalize(&root).unwrap_or(root))
}

fn lsp_command_spec() -> (String, Vec<String>) {
    if let Ok(raw) = std::env::var("GAP_LSP_RUST_CMD") {
        let trimmed = raw.trim();
        if !trimmed.is_empty() {
            let mut parts = trimmed.split_whitespace();
            if let Some(bin) = parts.next() {
                return (bin.to_owned(), parts.map(str::to_owned).collect());
            }
        }
    }
    ("rust-analyzer".to_owned(), Vec::new())
}

async fn get_or_start_client(root: &Path) -> Option<Arc<LspClient>> {
    let mut guard = pool().lock().await;
    if let Some(entry) = guard.get(root) {
        return match entry {
            PoolEntry::Ready(c) => Some(Arc::clone(c)),
            PoolEntry::Unavailable => None,
        };
    }
    match start_client(root).await {
        Some(client) => {
            guard.insert(root.to_path_buf(), PoolEntry::Ready(Arc::clone(&client)));
            Some(client)
        }
        None => {
            guard.insert(root.to_path_buf(), PoolEntry::Unavailable);
            None
        }
    }
}

async fn start_client(root: &Path) -> Option<Arc<LspClient>> {
    let (program, args) = lsp_command_spec();
    start_client_with_cmd(root, &program, &args, true).await
}

async fn start_client_with_cmd(
    root: &Path,
    program: &str,
    args: &[String],
    remove_from_pool_on_exit: bool,
) -> Option<Arc<LspClient>> {
    let mut cmd = Command::new(program);
    cmd.args(args)
        .current_dir(root)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    let mut child = cmd.spawn().ok()?;
    let stdin = child.stdin.take()?;
    let stdout = child.stdout.take()?;

    let writer = Arc::new(AsyncMutex::new(stdin));
    let tracked: Arc<StdMutex<HashMap<String, TrackedDoc>>> =
        Arc::new(StdMutex::new(HashMap::new()));
    let (init_tx, init_rx) = oneshot::channel::<bool>();

    let reader_writer = Arc::clone(&writer);
    let reader_tracked = Arc::clone(&tracked);
    let root_owned = root.to_path_buf();
    tokio::spawn(async move {
        reader_loop(
            stdout,
            reader_writer,
            reader_tracked,
            Some(init_tx),
            root_owned,
            remove_from_pool_on_exit,
        )
        .await;
    });

    let root_uri = path_to_file_uri(root);
    let root_name = root
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("workspace");
    let init_req = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {
            "processId": std::process::id(),
            "rootUri": root_uri,
            "workspaceFolders": [{ "uri": root_uri, "name": root_name }],
            "capabilities": {
                "textDocument": {
                    "publishDiagnostics": {
                        "versionSupport": true
                    }
                }
            }
        }
    });
    if send_message(&writer, &init_req).await.is_err() {
        let _ = child.kill().await;
        return None;
    }

    let ok = tokio::time::timeout(INIT_TIMEOUT, init_rx)
        .await
        .ok()
        .and_then(|r| r.ok())
        .unwrap_or(false);
    if !ok {
        let _ = child.kill().await;
        return None;
    }

    let initialized = json!({
        "jsonrpc": "2.0",
        "method": "initialized",
        "params": {}
    });
    if send_message(&writer, &initialized).await.is_err() {
        let _ = child.kill().await;
        return None;
    }

    Some(Arc::new(LspClient {
        _child: AsyncMutex::new(child),
        writer,
        tracked,
    }))
}

impl LspClient {
    async fn notify_file_changed(
        &self,
        path: &Path,
        rel_path: String,
        generation: u64,
        channels: &ChannelHub,
    ) -> anyhow::Result<()> {
        let text = tokio::fs::read_to_string(path).await?;
        let uri = path_to_file_uri(path);
        let key = uri_to_canonical_key(&uri);

        let (is_open, version) = {
            let mut map = self.tracked.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(doc) = map.get_mut(&key) {
                doc.rel_path = rel_path;
                doc.generation = generation;
                doc.version += 1;
                doc.channels = channels.clone();
                (true, doc.version)
            } else {
                map.insert(
                    key,
                    TrackedDoc {
                        rel_path,
                        generation,
                        version: 1,
                        channels: channels.clone(),
                    },
                );
                (false, 1)
            }
        };

        if !is_open {
            let open_msg = json!({
                "jsonrpc": "2.0",
                "method": "textDocument/didOpen",
                "params": {
                    "textDocument": {
                        "uri": uri,
                        "languageId": "rust",
                        "version": version,
                        "text": text,
                    }
                }
            });
            send_message(&self.writer, &open_msg).await?;
        } else {
            let change_msg = json!({
                "jsonrpc": "2.0",
                "method": "textDocument/didChange",
                "params": {
                    "textDocument": {
                        "uri": uri,
                        "version": version,
                    },
                    "contentChanges": [{ "text": text }]
                }
            });
            send_message(&self.writer, &change_msg).await?;
            let save_msg = json!({
                "jsonrpc": "2.0",
                "method": "textDocument/didSave",
                "params": {
                    "textDocument": { "uri": uri },
                    "text": text,
                }
            });
            send_message(&self.writer, &save_msg).await?;
        }
        Ok(())
    }
}

async fn reader_loop(
    stdout: tokio::process::ChildStdout,
    writer: Arc<AsyncMutex<ChildStdin>>,
    tracked: Arc<StdMutex<HashMap<String, TrackedDoc>>>,
    mut init_tx: Option<oneshot::Sender<bool>>,
    root: PathBuf,
    remove_from_pool_on_exit: bool,
) {
    let mut reader = BufReader::new(stdout);
    loop {
        let Some(msg) = read_message(&mut reader).await else {
            break;
        };
        if let Some(id) = msg.get("id") {
            if let Some(method) = msg.get("method").and_then(Value::as_str) {
                // Server-to-client request (e.g. workspace/configuration, client/registerCapability).
                let result = if method == "workspace/configuration" {
                    let count = msg
                        .pointer("/params/items")
                        .and_then(Value::as_array)
                        .map_or(0, Vec::len);
                    Value::Array(vec![Value::Null; count])
                } else {
                    Value::Null
                };
                let resp = json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": result,
                });
                let _ = send_message(&writer, &resp).await;
                continue;
            }
            if id.as_i64() == Some(1)
                && let Some(tx) = init_tx.take()
            {
                let ok = msg.get("error").is_none();
                let _ = tx.send(ok);
            }
            continue;
        }
        if msg.get("method").and_then(Value::as_str) == Some("textDocument/publishDiagnostics")
            && let Some(params) = msg.get("params")
        {
            handle_publish_diagnostics(params, &tracked);
        }
    }
    if let Some(tx) = init_tx.take() {
        let _ = tx.send(false);
    }
    if remove_from_pool_on_exit {
        let mut guard = pool().lock().await;
        if matches!(guard.get(&root), Some(PoolEntry::Ready(_))) {
            guard.remove(&root);
        }
    }
}

fn handle_publish_diagnostics(
    params: &Value,
    tracked: &Arc<StdMutex<HashMap<String, TrackedDoc>>>,
) {
    let Some(uri) = params.get("uri").and_then(Value::as_str) else {
        return;
    };
    let published_version = params.get("version").and_then(Value::as_i64);
    let key = uri_to_canonical_key(uri);
    let doc = {
        let map = tracked.lock().unwrap_or_else(|e| e.into_inner());
        map.get(&key).cloned()
    };
    let Some(doc) = doc else {
        return;
    };

    // Drop stale diagnostics from an older document version.
    if let Some(ver) = published_version
        && ver < doc.version
    {
        return;
    }

    let diagnostics = params
        .get("diagnostics")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);

    match format_error_diagnostics(diagnostics) {
        Some(summary) => {
            doc.channels
                .set_verify_diagnostic(doc.rel_path, doc.generation, summary);
        }
        None => {
            // Clean file: clear any prior alert for this generation and emit nothing.
            doc.channels
                .clear_verify_alert_for_generation(&doc.rel_path, doc.generation);
        }
    }
}

fn format_error_diagnostics(diagnostics: &[Value]) -> Option<String> {
    // Deduplicate and sort deterministically by (line, col, code, message).
    let mut unique: BTreeSet<(u64, u64, String, String)> = BTreeSet::new();
    for diag in diagnostics {
        // LSP DiagnosticSeverity::Error == 1. Skip warnings/info/hints.
        let severity = diag.get("severity").and_then(Value::as_u64).unwrap_or(1);
        if severity != 1 {
            continue;
        }
        let line = diag
            .pointer("/range/start/line")
            .and_then(Value::as_u64)
            .unwrap_or(0)
            + 1;
        let col = diag
            .pointer("/range/start/character")
            .and_then(Value::as_u64)
            .unwrap_or(0)
            + 1;
        let code = match diag.get("code") {
            Some(Value::String(s)) => s.trim().to_owned(),
            Some(Value::Number(n)) => n.to_string(),
            _ => String::new(),
        };
        let message = diag
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("")
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .collect::<Vec<_>>()
            .join(" ");
        if message.is_empty() {
            continue;
        }
        unique.insert((line, col, code, message));
    }

    if unique.is_empty() {
        return None;
    }

    let total = unique.len();
    let mut parts: Vec<String> = unique
        .into_iter()
        .take(MAX_DIAGNOSTICS_SHOWN)
        .map(|(line, col, code, msg)| {
            if code.is_empty() {
                format!("L{line}:{col} {msg}")
            } else {
                format!("L{line}:{col} [{code}] {msg}")
            }
        })
        .collect();
    if total > MAX_DIAGNOSTICS_SHOWN {
        parts.push(format!("+{} more", total - MAX_DIAGNOSTICS_SHOWN));
    }
    let joined = parts.join("; ");
    let mut chars = joined.chars();
    let kept: String = chars.by_ref().take(MAX_ERROR_CHARS).collect();
    if chars.next().is_some() {
        Some(format!("{kept}…"))
    } else {
        Some(kept)
    }
}

async fn send_message(writer: &Arc<AsyncMutex<ChildStdin>>, payload: &Value) -> anyhow::Result<()> {
    let body = serde_json::to_vec(payload)?;
    let header = format!("Content-Length: {}\r\n\r\n", body.len());
    let mut guard = writer.lock().await;
    guard.write_all(header.as_bytes()).await?;
    guard.write_all(&body).await?;
    guard.flush().await?;
    Ok(())
}

async fn read_message(reader: &mut BufReader<tokio::process::ChildStdout>) -> Option<Value> {
    let mut content_length: Option<usize> = None;
    let mut line = String::new();
    loop {
        line.clear();
        let n = reader.read_line(&mut line).await.ok()?;
        if n == 0 {
            return None;
        }
        let trimmed = line.trim_end_matches(['\r', '\n']);
        if trimmed.is_empty() {
            break;
        }
        if let Some((k, v)) = trimmed.split_once(':')
            && k.trim().eq_ignore_ascii_case("Content-Length")
        {
            content_length = v.trim().parse::<usize>().ok();
        }
    }
    let len = content_length?;
    let mut buf = vec![0u8; len];
    reader.read_exact(&mut buf).await.ok()?;
    serde_json::from_slice(&buf).ok()
}

pub(crate) fn path_to_file_uri(path: &Path) -> String {
    let canonical = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let raw = canonical.to_string_lossy().replace('\\', "/");
    let raw = raw.strip_prefix("//?/").unwrap_or(&raw);
    let mut encoded = String::with_capacity(raw.len() + 8);
    if raw.starts_with('/') {
        encoded.push_str("file://");
    } else {
        encoded.push_str("file:///");
    }
    for b in raw.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'/' | b'-' | b'_' | b'.' | b'~' | b':' => {
                encoded.push(b as char)
            }
            _ => encoded.push_str(&format!("%{b:02X}")),
        }
    }
    encoded
}

fn uri_to_canonical_key(uri: &str) -> String {
    let stripped = uri
        .strip_prefix("file://localhost")
        .or_else(|| uri.strip_prefix("file://"))
        .unwrap_or(uri);
    let bytes = stripped.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let Ok(hex) = std::str::from_utf8(&bytes[i + 1..i + 3])
            && let Ok(val) = u8::from_str_radix(hex, 16)
        {
            out.push(val);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    let decoded = String::from_utf8_lossy(&out).replace('\\', "/");
    #[cfg(windows)]
    {
        decoded.trim_start_matches('/').to_ascii_lowercase()
    }
    #[cfg(not(windows))]
    {
        decoded
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::channels::RuntimeStatus;

    #[test]
    fn formats_deduplicates_and_filters_only_errors() {
        let diags = vec![
            json!({
                "severity": 2,
                "range": {"start": {"line": 1, "character": 0}},
                "message": "unused variable"
            }),
            json!({
                "severity": 1,
                "code": "E0308",
                "range": {"start": {"line": 9, "character": 4}},
                "message": "mismatched types\nexpected u32"
            }),
            json!({
                "severity": 1,
                "code": "E0308",
                "range": {"start": {"line": 9, "character": 4}},
                "message": "mismatched types\nexpected u32"
            }),
            json!({
                "severity": 1,
                "code": "E0425",
                "range": {"start": {"line": 2, "character": 1}},
                "message": "cannot find value `x`"
            }),
        ];
        let summary = format_error_diagnostics(&diags).expect("expected errors");
        assert_eq!(
            summary,
            "L3:2 [E0425] cannot find value `x`; L10:5 [E0308] mismatched types expected u32"
        );
        // Warnings-only must stay silent.
        assert!(format_error_diagnostics(&diags[..1]).is_none());
    }

    #[tokio::test]
    async fn lsp_client_reports_errors_drops_stale_and_stays_silent_when_clean() {
        if tokio::process::Command::new("python3")
            .arg("--version")
            .output()
            .await
            .is_err()
        {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("Cargo.toml"),
            "[package]\nname = \"demo\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        )
        .unwrap();
        let src = dir.path().join("src");
        std::fs::create_dir_all(&src).unwrap();
        let lib_rs = src.join("lib.rs");
        std::fs::write(&lib_rs, "pub fn broken() -> i32 { \"nope\" }\n").unwrap();

        let mock_lsp = dir.path().join("mock_lsp.py");
        std::fs::write(
            &mock_lsp,
            r#"import json, sys

def send(obj):
    raw = json.dumps(obj).encode("utf-8")
    sys.stdout.buffer.write(f"Content-Length: {len(raw)}\r\n\r\n".encode("ascii") + raw)
    sys.stdout.buffer.flush()

def read():
    length = None
    while True:
        line = sys.stdin.buffer.readline()
        if not line:
            return None
        s = line.decode("ascii", errors="ignore").strip()
        if not s:
            break
        if s.lower().startswith("content-length:"):
            length = int(s.split(":", 1)[1].strip())
    if length is None:
        return None
    return json.loads(sys.stdin.buffer.read(length).decode("utf-8"))

while True:
    msg = read()
    if msg is None:
        break
    method = msg.get("method")
    if method == "initialize":
        send({"jsonrpc": "2.0", "id": msg["id"], "result": {"capabilities": {}}})
    elif method in ("textDocument/didOpen", "textDocument/didChange"):
        td = msg["params"]["textDocument"]
        uri = td["uri"]
        ver = td["version"]
        text = td.get("text") if method == "textDocument/didOpen" else msg["params"]["contentChanges"][0]["text"]
        if "STALE_TEST" in text:
            # First emit a stale version diagnostic, then clean for current version.
            send({
                "jsonrpc": "2.0",
                "method": "textDocument/publishDiagnostics",
                "params": {
                    "uri": uri,
                    "version": ver - 1,
                    "diagnostics": [{
                        "severity": 1,
                        "code": "E0001",
                        "range": {"start": {"line": 0, "character": 0}},
                        "message": "stale error must be ignored",
                    }],
                },
            })
            send({
                "jsonrpc": "2.0",
                "method": "textDocument/publishDiagnostics",
                "params": {"uri": uri, "version": ver, "diagnostics": []},
            })
        elif "nope" in text:
            diag = {
                "severity": 1,
                "code": "E0308",
                "range": {"start": {"line": 0, "character": 25}},
                "message": "mismatched types",
            }
            send({
                "jsonrpc": "2.0",
                "method": "textDocument/publishDiagnostics",
                "params": {"uri": uri, "version": ver, "diagnostics": [diag, diag]},
            })
        else:
            send({
                "jsonrpc": "2.0",
                "method": "textDocument/publishDiagnostics",
                "params": {"uri": uri, "version": ver, "diagnostics": []},
            })
"#,
        )
        .unwrap();

        let args = vec![mock_lsp.to_string_lossy().into_owned()];
        let client = start_client_with_cmd(dir.path(), "python3", &args, false)
            .await
            .expect("mock LSP should initialize");

        let hub = ChannelHub::new();

        // 1. Broken file -> single deduplicated [verify] alert.
        let g1 = hub.clear_verify_alert("src/lib.rs");
        client
            .notify_file_changed(&lib_rs, "src/lib.rs".into(), g1, &hub)
            .await
            .unwrap();
        let mut frame = None;
        for _ in 0..40 {
            if let Some(f) = hub.build_ingress_frame(None, RuntimeStatus::Empty) {
                frame = Some(f);
                break;
            }
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
        let f = frame.expect("expected [verify] LSP alert");
        assert!(
            f.contains("[verify] rust-lsp in src/lib.rs: L1:26 [E0308] mismatched types"),
            "{f}"
        );
        // Duplicate alert in the same publish was deduplicated.
        assert_eq!(f.matches("mismatched types").count(), 1);
        hub.commit_ingress_frame();

        // 2. Identical error on next turn -> deduplicated across turns (silent).
        assert!(
            hub.build_ingress_frame(None, RuntimeStatus::Empty)
                .is_none()
        );

        // 3. Stale version diagnostic + clean current version -> stale dropped, clean silent.
        std::fs::write(&lib_rs, "// STALE_TEST\npub fn ok() -> i32 { 1 }\n").unwrap();
        let g2 = hub.clear_verify_alert("src/lib.rs");
        client
            .notify_file_changed(&lib_rs, "src/lib.rs".into(), g2, &hub)
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(80)).await;
        assert!(
            hub.build_ingress_frame(None, RuntimeStatus::Empty)
                .is_none()
        );
    }

    #[tokio::test]
    #[ignore = "requires rust-analyzer in PATH"]
    async fn real_rust_analyzer_reports_error_and_clears_when_fixed() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("Cargo.toml"),
            "[package]\nname = \"ra_live_smoke\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        )
        .unwrap();
        let src = dir.path().join("src");
        std::fs::create_dir_all(&src).unwrap();
        let lib_rs = src.join("lib.rs");
        std::fs::write(
            &lib_rs,
            "pub fn add(a: i32, b: i32) -> i32 {\n    let x: i32 = \"wrong\";\n    a + b + x\n}\n",
        )
        .unwrap();

        let client = start_client_with_cmd(dir.path(), "rust-analyzer", &[], false)
            .await
            .expect("rust-analyzer should initialize");

        let hub = ChannelHub::new();

        // 1. Broken code -> rust-analyzer asynchronously pushes [verify] rust-lsp error.
        let g1 = hub.clear_verify_alert("src/lib.rs");
        client
            .notify_file_changed(&lib_rs, "src/lib.rs".into(), g1, &hub)
            .await
            .unwrap();
        let mut frame = None;
        for _ in 0..200 {
            if let Some(f) = hub.build_ingress_frame(None, RuntimeStatus::Empty) {
                frame = Some(f);
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        let f = frame.expect("expected real rust-analyzer [verify] diagnostic");
        eprintln!("LIVE_LSP_ERROR_FRAME: {f}");
        assert!(f.contains("[verify] rust-lsp in src/lib.rs:"), "{f}");
        assert!(f.contains("E0308") || f.contains("mismatched types"), "{f}");
        hub.commit_ingress_frame();

        // 2. Identical state on next turn -> deduplicated, silent.
        assert!(
            hub.build_ingress_frame(None, RuntimeStatus::Empty)
                .is_none()
        );

        // 3. Fix the code -> didChange + didSave -> clean diagnostics -> completely silent.
        std::fs::write(
            &lib_rs,
            "pub fn add(a: i32, b: i32) -> i32 {\n    a + b\n}\n",
        )
        .unwrap();
        let g2 = hub.clear_verify_alert("src/lib.rs");
        client
            .notify_file_changed(&lib_rs, "src/lib.rs".into(), g2, &hub)
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_secs(3)).await;
        let after_fix = hub.build_ingress_frame(None, RuntimeStatus::Empty);
        assert!(
            after_fix.is_none(),
            "expected silence when clean, got: {after_fix:?}"
        );
    }
}
