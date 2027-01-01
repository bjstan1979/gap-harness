//! In-process persistent MCP Hub (`mcp_search` and `mcp_call`).
//!
//! Reads MCP server definitions from:
//! 1. `~/.gap-harness/connections.json` (or `GAP_CONNECTIONS_PATH`), supporting both
//!    phimint's `[{name, enabled, transport: {type: "stdio"|"http", ...}}]` format and
//!    standard `{ "mcpServers": { "<name>": { ... } } }` objects.
//! 2. Optional fallback `~/.mcporter/mcporter.json` (`mcpServers`) when a server name is
//!    not already defined in `connections.json`.
//!
//! Connections are lazily established once per server and cached in a process-wide pool
//! (`OnceLock<AsyncMutex<HashMap<...>>>`), avoiding per-call CLI startup and handshake
//! latency. Secret values use `${ENV:VAR}` references resolved at connection time.

use crate::agent::tools::ToolOutput;
use crate::provider::types::ImageAttachment;
use anyhow::{Context, Result, bail, ensure};
use futures::FutureExt as _;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, ChildStdout};
use tokio::sync::{Mutex as AsyncMutex, watch};

const MAX_RPC_BYTES: usize = 32 * 1024 * 1024;
const RPC_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_CALL_TIMEOUT_SECS: u64 = 600;
const MAX_OUTPUT_BYTES: usize = 24_000;
const OUTPUT_TAIL_BYTES: usize = 6_000;
const MAX_MCP_IMAGES: usize = 4;
const MAX_MCP_IMAGE_B64_LEN: usize = 6 * 1024 * 1024;
const AUTO_INLINE_SCHEMA_LIMIT: usize = 6;
const MAX_BATCH_CALLS: usize = 8;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum TransportSpec {
    Stdio {
        command: String,
        #[serde(default)]
        args: Vec<String>,
        #[serde(default)]
        env: BTreeMap<String, String>,
    },
    Http {
        url: String,
        #[serde(default)]
        headers: BTreeMap<String, String>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConnectionEntry {
    pub name: String,
    #[serde(default = "default_true")]
    pub enabled: bool,
    pub transport: TransportSpec,
    #[serde(
        default,
        alias = "timeoutSecs",
        skip_serializing_if = "Option::is_none"
    )]
    pub timeout_secs: Option<u64>,
    /// The session of an ACP client that brought this server along. Two editor
    /// windows may use one name for different servers. Empty for our own files.
    #[serde(skip)]
    pub scope: String,
}

impl ConnectionEntry {
    fn pool_key(&self) -> String {
        if self.scope.is_empty() {
            self.name.clone()
        } else {
            format!("{}/{}", self.scope, self.name)
        }
    }

    /// References are a feature of our own files. A client sends plain values.
    fn resolve(&self, value: &str) -> Result<String> {
        if self.scope.is_empty() {
            resolve_env_refs(value)
        } else {
            Ok(value.to_owned())
        }
    }

    fn call_timeout(&self) -> Duration {
        match self.timeout_secs {
            Some(secs) => Duration::from_secs(secs.clamp(1, MAX_CALL_TIMEOUT_SECS)),
            None => RPC_TIMEOUT,
        }
    }
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone)]
pub struct McpToolMeta {
    pub server: String,
    pub name: String,
    pub description: String,
    pub input_schema: Value,
    pub read_only: bool,
}

pub fn connections_path() -> Option<PathBuf> {
    crate::config::ConfigFile::CONNECTIONS.path()
}

fn mcporter_fallback_path() -> Option<PathBuf> {
    crate::agent::home_dir().map(|h| h.join(".mcporter").join("mcporter.json"))
}

/// Resolve `${ENV:VAR}` placeholders inside an env/header value.
/// Whole-value `${ENV:VAR}` or embedded `${ENV:VAR}` are both supported;
/// missing variables fail immediately with a clear error naming the variable.
pub(crate) fn resolve_env_refs(raw: &str) -> Result<String> {
    let mut out = String::with_capacity(raw.len());
    let mut rest = raw;
    while let Some(start) = rest.find("${ENV:") {
        out.push_str(&rest[..start]);
        let after = &rest[start + 6..];
        let Some(end) = after.find('}') else {
            bail!("Unclosed environment reference");
        };
        let var_name = after[..end].trim();
        ensure!(!var_name.is_empty(), "Empty ${{ENV:}} reference");
        let val = std::env::var(var_name)
            .with_context(|| format!("Environment variable '{var_name}' is not set"))?;
        out.push_str(&val);
        rest = &after[end + 1..];
    }
    out.push_str(rest);
    Ok(out)
}

/// Usable entries, plus one line for every entry that had to be left out.
type ParsedConnections = (Vec<ConnectionEntry>, Vec<String>);

/// A mistake in one entry must not take the other servers down with it.
fn parse_connections(raw: &str) -> Result<ParsedConnections> {
    let v: Value = serde_json::from_str(raw).context("Invalid connections JSON")?;
    let mut out = Vec::new();
    let mut problems = Vec::new();
    if let Some(arr) = v
        .as_array()
        .or_else(|| v.get("connections").and_then(Value::as_array))
    {
        for (i, item) in arr.iter().enumerate() {
            match serde_json::from_value::<ConnectionEntry>(item.clone()) {
                Ok(entry) => out.push(entry),
                Err(_) => problems.push(describe_bad_entry(i, item)),
            }
        }
    }
    if let Some(servers) = v
        .get("mcpServers")
        .or_else(|| v.get("mcp_servers"))
        .and_then(Value::as_object)
    {
        for (name, cfg) in servers {
            match parse_mcp_server_object(name, cfg) {
                Some(entry) => out.push(entry),
                None => problems.push(format!("entry '{name}' has neither 'command' nor 'url'")),
            }
        }
    }
    Ok((out, problems))
}

/// Serde would quote the offending value, which may be a credential.
fn describe_bad_entry(index: usize, item: &Value) -> String {
    let name = item["name"]
        .as_str()
        .map_or_else(|| format!("#{}", index + 1), |name| format!("'{name}'"));
    match item["transport"]["type"].as_str() {
        Some(kind) if !matches!(kind, "stdio" | "http") => {
            format!("entry {name} has unsupported transport '{kind}' (use stdio or http)")
        }
        _ => format!(
            "entry {name} is incomplete or has a field of the wrong type (stdio needs 'command', http needs 'url')"
        ),
    }
}

fn parse_mcp_server_object(name: &str, cfg: &Value) -> Option<ConnectionEntry> {
    let obj = cfg.as_object()?;
    let enabled = obj.get("enabled").and_then(Value::as_bool).unwrap_or(true);
    let timeout_secs = obj
        .get("timeout_secs")
        .or_else(|| obj.get("timeoutSecs"))
        .and_then(Value::as_u64);
    if let Some(cmd) = obj
        .get("command")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let args = obj
            .get("args")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(Value::as_str)
                    .map(ToOwned::to_owned)
                    .collect()
            })
            .unwrap_or_default();
        let env = parse_string_map(obj.get("env"));
        return Some(ConnectionEntry {
            name: name.to_owned(),
            enabled,
            transport: TransportSpec::Stdio {
                command: cmd.to_owned(),
                args,
                env,
            },
            timeout_secs,
            scope: String::new(),
        });
    }
    if let Some(url) = obj
        .get("url")
        .or_else(|| obj.get("baseUrl"))
        .or_else(|| obj.get("base_url"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let headers = parse_string_map(obj.get("headers"));
        return Some(ConnectionEntry {
            name: name.to_owned(),
            enabled,
            transport: TransportSpec::Http {
                url: url.to_owned(),
                headers,
            },
            timeout_secs,
            scope: String::new(),
        });
    }
    None
}

fn parse_string_map(v: Option<&Value>) -> BTreeMap<String, String> {
    let mut map = BTreeMap::new();
    if let Some(obj) = v.and_then(Value::as_object) {
        for (k, val) in obj {
            if let Some(s) = val.as_str() {
                map.insert(k.clone(), s.to_owned());
            }
        }
    }
    map
}

pub fn load_enabled_connections() -> Vec<ConnectionEntry> {
    load_connections(&ClientServers::default()).0
}

/// MCP servers that an ACP client configured for one session.
#[derive(Debug, Default)]
pub struct ClientServers {
    entries: Vec<ConnectionEntry>,
    problems: Vec<String>,
}

impl ClientServers {
    /// `mcpServers` of `session/new`, `session/load` and `session/resume`.
    pub fn from_acp(session: &str, servers: &Value) -> Self {
        let mut out = Self::default();
        for (i, server) in servers.as_array().into_iter().flatten().enumerate() {
            let name = server["name"].as_str().map(str::trim).unwrap_or_default();
            // The protocol names no type for stdio.
            let transport = match server["type"].as_str().unwrap_or("stdio") {
                "stdio" => server["command"].as_str().map(|command| {
                    let args = server["args"].as_array().into_iter().flatten();
                    TransportSpec::Stdio {
                        command: command.to_owned(),
                        args: args.filter_map(Value::as_str).map(str::to_owned).collect(),
                        env: named_values(&server["env"]),
                    }
                }),
                "http" => server["url"].as_str().map(|url| TransportSpec::Http {
                    url: url.to_owned(),
                    headers: named_values(&server["headers"]),
                }),
                _ => None,
            };
            match transport {
                Some(transport) if !name.is_empty() => out.entries.push(ConnectionEntry {
                    name: name.to_owned(),
                    enabled: true,
                    transport,
                    timeout_secs: None,
                    scope: session.to_owned(),
                }),
                _ => out.problems.push(format!(
                    "MCP server #{} ('{name}') from the editor needs a name and a stdio command or an http url",
                    i + 1
                )),
            }
        }
        out
    }

    #[cfg(test)]
    fn names(&self) -> impl Iterator<Item = &str> {
        self.entries.iter().map(|entry| entry.name.as_str())
    }

    pub fn problems(&self) -> &[String] {
        &self.problems
    }
}

/// `[{"name": ..., "value": ...}]`, the ACP form of a string map.
fn named_values(list: &Value) -> BTreeMap<String, String> {
    list.as_array()
        .into_iter()
        .flatten()
        .filter_map(|item| {
            Some((
                item["name"].as_str()?.to_owned(),
                item["value"].as_str()?.to_owned(),
            ))
        })
        .collect()
}

/// Ends the servers of a closed ACP session.
pub async fn close_scope(session: &str) {
    pool()
        .lock()
        .await
        .retain(|_, client| client.entry.scope != session);
}

/// Enabled connections, and what is wrong with the files they come from.
/// Servers of the client come last: the editor is closer to the task.
fn load_connections(client: &ClientServers) -> ParsedConnections {
    let mut by_name: BTreeMap<String, ConnectionEntry> = BTreeMap::new();
    let mut problems = Vec::new();
    // Entries in our own file replace those of the fallback.
    for path in [mcporter_fallback_path(), connections_path()]
        .into_iter()
        .flatten()
        .filter(|path| path.is_file())
    {
        let parsed = std::fs::read_to_string(&path)
            .map_err(anyhow::Error::from)
            .and_then(|raw| parse_connections(&raw));
        match parsed {
            Ok((entries, bad)) => {
                problems.extend(
                    bad.into_iter()
                        .map(|text| format!("{}: {text}", path.display())),
                );
                for e in entries {
                    if e.enabled {
                        by_name.insert(e.name.clone(), e);
                    } else {
                        by_name.remove(&e.name);
                    }
                }
            }
            Err(err) => problems.push(format!("{}: {err:#}", path.display())),
        }
    }
    for entry in &client.entries {
        by_name.insert(entry.name.clone(), entry.clone());
    }
    problems.extend(client.problems.iter().cloned());
    (by_name.into_values().collect(), problems)
}

/// Fast (<1ms) deterministic list of enabled MCP server names for `<environment>`.
pub fn configured_server_names(client: &ClientServers) -> Vec<String> {
    load_connections(client)
        .0
        .into_iter()
        .map(|e| e.name)
        .collect()
}

/// Extract a Tavily API key from enabled MCP connections (e.g. `connections.json`),
/// checking URL query params (`tavilyApiKey`/`api_key`), HTTP headers, and stdio env.
pub fn tavily_key_from_connections() -> Option<String> {
    extract_tavily_key_from_entries(&load_enabled_connections())
}

fn extract_tavily_key_from_entries(entries: &[ConnectionEntry]) -> Option<String> {
    for entry in entries {
        if !entry.enabled {
            continue;
        }
        let name_is_tavily = entry.name.to_ascii_lowercase().contains("tavily");
        match &entry.transport {
            TransportSpec::Http { url, headers } => {
                let resolved_url = resolve_env_refs(url).unwrap_or_default();
                let url_is_tavily = resolved_url.to_ascii_lowercase().contains("tavily");
                if (name_is_tavily || url_is_tavily)
                    && let Ok(parsed) = reqwest::Url::parse(&resolved_url)
                {
                    for (k, v) in parsed.query_pairs() {
                        if matches!(
                            k.to_ascii_lowercase().as_str(),
                            "tavilyapikey" | "tavily_api_key" | "apikey" | "api_key"
                        ) {
                            let trimmed = v.trim();
                            if !trimmed.is_empty() {
                                return Some(trimmed.to_owned());
                            }
                        }
                    }
                }
                if name_is_tavily || url_is_tavily {
                    for (k, v) in headers {
                        let kl = k.to_ascii_lowercase();
                        if kl == "x-tavily-api-key"
                            || kl == "tavily-api-key"
                            || kl == "authorization"
                        {
                            if let Ok(resolved) = resolve_env_refs(v) {
                                let cleaned = resolved
                                    .trim()
                                    .strip_prefix("Bearer ")
                                    .or_else(|| resolved.trim().strip_prefix("bearer "))
                                    .unwrap_or(resolved.trim())
                                    .trim();
                                if !cleaned.is_empty() {
                                    return Some(cleaned.to_owned());
                                }
                            }
                        }
                    }
                }
            }
            TransportSpec::Stdio { env, .. } => {
                if name_is_tavily {
                    for (k, v) in env {
                        if k.eq_ignore_ascii_case("TAVILY_API_KEY")
                            && let Ok(resolved) = resolve_env_refs(v)
                        {
                            let trimmed = resolved.trim();
                            if !trimmed.is_empty() {
                                return Some(trimmed.to_owned());
                            }
                        }
                    }
                }
            }
        }
    }
    None
}

struct StdioConn {
    poisoned: bool,
    _child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
}

impl StdioConn {
    /// The server closed its output, normally because it exited.
    fn closed(&mut self) -> bool {
        self.stdout
            .fill_buf()
            .now_or_never()
            .is_some_and(|read| read.map_or(true, |bytes| bytes.is_empty()))
    }
}

struct HttpConn {
    client: reqwest::Client,
    url: String,
    headers: Vec<(String, String)>,
    session_id: Option<String>,
}

enum ConnInner {
    Stdio(Box<StdioConn>),
    Http(HttpConn),
}

struct McpClient {
    server: String,
    /// What this connection was made from; an edited entry needs a new one.
    entry: ConnectionEntry,
    call_timeout: Duration,
    inner: AsyncMutex<ConnInner>,
    next_id: AtomicU64,
    cached_tools: AsyncMutex<Option<Vec<McpToolMeta>>>,
}

type ClientPool = AsyncMutex<HashMap<String, Arc<McpClient>>>;

fn pool() -> &'static ClientPool {
    static POOL: OnceLock<ClientPool> = OnceLock::new();
    POOL.get_or_init(|| AsyncMutex::new(HashMap::new()))
}

/// Text, images and the server's own `isError`.
type CallResult = (String, Vec<ImageAttachment>, bool);

impl McpClient {
    async fn connect(entry: &ConnectionEntry, cwd: &Path) -> Result<Arc<Self>> {
        let inner = match &entry.transport {
            TransportSpec::Stdio { command, args, env } => {
                let mut cmd = super::shell_launch::child(
                    std::ffi::OsStr::new(command),
                    super::sandbox::root(),
                );
                // Piped stdio still shares the parent console on Windows. wsl.exe
                // enables VT input there, breaking the TUI's native key events.
                #[cfg(windows)]
                cmd.creation_flags(0x08000000); // CREATE_NO_WINDOW
                cmd.args(args)
                    .current_dir(cwd)
                    .stdin(Stdio::piped())
                    .stdout(Stdio::piped())
                    .stderr(Stdio::null())
                    .kill_on_drop(true);
                for (k, v) in env {
                    let resolved = entry
                        .resolve(v)
                        .with_context(|| format!("MCP '{}' env '{}'", entry.name, k))?;
                    cmd.env(k, resolved);
                }
                let mut child = cmd
                    .spawn()
                    .with_context(|| format!("Failed to spawn MCP server '{}'", entry.name))?;
                let stdin = child.stdin.take().context("Missing MCP stdin")?;
                let stdout = child.stdout.take().context("Missing MCP stdout")?;
                ConnInner::Stdio(Box::new(StdioConn {
                    poisoned: false,
                    _child: child,
                    stdin,
                    stdout: BufReader::new(stdout),
                }))
            }
            TransportSpec::Http { url, headers } => {
                let mut resolved_headers = Vec::with_capacity(headers.len());
                for (k, v) in headers {
                    let resolved = entry
                        .resolve(v)
                        .with_context(|| format!("MCP '{}' header '{}'", entry.name, k))?;
                    resolved_headers.push((k.clone(), resolved));
                }
                let url = entry
                    .resolve(url)
                    .with_context(|| format!("MCP '{}' URL", entry.name))?;
                let client = reqwest::Client::builder()
                    .redirect(reqwest::redirect::Policy::none())
                    .build()
                    .context("Failed to build MCP HTTP client")?;
                ConnInner::Http(HttpConn {
                    client,
                    url,
                    headers: resolved_headers,
                    session_id: None,
                })
            }
        };

        let client = Arc::new(Self {
            server: entry.name.clone(),
            entry: entry.clone(),
            call_timeout: entry.call_timeout(),
            inner: AsyncMutex::new(inner),
            next_id: AtomicU64::new(1),
            cached_tools: AsyncMutex::new(None),
        });
        client.initialize().await?;
        Ok(client)
    }

    async fn initialize(&self) -> Result<()> {
        let params = json!({
            "protocolVersion": "2025-03-26",
            "capabilities": {},
            "clientInfo": {
                "name": "gap-harness",
                "version": env!("CARGO_PKG_VERSION"),
            }
        });
        let _ = self.rpc("initialize", params).await?;
        let _ = self.notify("notifications/initialized", json!({})).await;
        Ok(())
    }

    async fn notify(&self, method: &str, params: Value) -> Result<()> {
        let payload = json!({
            "jsonrpc": "2.0",
            "method": method,
            "params": params,
        });
        let mut guard = self.inner.lock().await;
        match &mut *guard {
            ConnInner::Stdio(io) => {
                let mut line = serde_json::to_string(&payload)?;
                line.push('\n');
                io.stdin.write_all(line.as_bytes()).await?;
                io.stdin.flush().await?;
                Ok(())
            }
            ConnInner::Http(http) => {
                let mut req = http
                    .client
                    .post(&http.url)
                    .timeout(RPC_TIMEOUT)
                    .header("Accept", "application/json, text/event-stream")
                    .json(&payload);
                for (k, v) in &http.headers {
                    req = req.header(k.as_str(), v.as_str());
                }
                if let Some(ref sid) = http.session_id {
                    req = req.header("Mcp-Session-Id", sid.as_str());
                }
                let _ = req.send().await;
                Ok(())
            }
        }
    }

    async fn rpc(&self, method: &str, params: Value) -> Result<Value> {
        let timeout = if method == "tools/call" {
            self.call_timeout
        } else {
            RPC_TIMEOUT
        };
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let payload = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        });
        let mut guard = self.inner.lock().await;
        match &mut *guard {
            ConnInner::Stdio(io) => {
                let mut line = serde_json::to_string(&payload)?;
                line.push('\n');
                // Nothing has been written yet, so the caller may start over.
                if io.poisoned || io.closed() {
                    return Err(StaleConnection.into());
                }
                // Keep the flag set on failure or cancellation while holding the lock.
                io.poisoned = true;
                let resp = tokio::time::timeout(timeout, async {
                    io.stdin.write_all(line.as_bytes()).await?;
                    io.stdin.flush().await?;
                    let mut buf = String::new();
                    loop {
                        buf.clear();
                        let n = (&mut io.stdout).take(MAX_RPC_BYTES as u64 + 1).read_line(&mut buf).await?;
                        ensure!(n<=MAX_RPC_BYTES,"MCP response exceeded 32 MiB");
                        if n == 0 {
                            bail!("MCP server '{}' closed stdout", self.server);
                        }
                        let trimmed = buf.trim();
                        if trimmed.is_empty() {
                            continue;
                        }
                        let Ok(msg) = serde_json::from_str::<Value>(trimmed) else {
                            continue;
                        };
                        // Server requests have their own ID space, including IDs
                        // equal to the outstanding client request.
                        if let Some(method) = msg["method"].as_str() {
                            if let Some(request_id) = msg.get("id") {
                                let reply = if method == "ping" {
                                    json!({"jsonrpc":"2.0","id":request_id,"result":{}})
                                } else {
                                    json!({"jsonrpc":"2.0","id":request_id,"error":{"code":-32601,"message":"Method not found"}})
                                };
                                io.stdin.write_all(format!("{reply}\n").as_bytes()).await?;
                                io.stdin.flush().await?;
                            }
                            continue;
                        }
                        if msg.get("id").and_then(Value::as_u64) == Some(id) {
                            return Ok(msg);
                        }
                    }
                })
                .await
                .with_context(|| format!("MCP '{}' RPC '{method}' timed out", self.server))??;
                io.poisoned = false;
                extract_rpc_result(&self.server, method, resp)
            }
            ConnInner::Http(http) => {
                let mut req = http
                    .client
                    .post(&http.url)
                    .timeout(timeout)
                    .header("Accept", "application/json, text/event-stream")
                    .json(&payload);
                for (k, v) in &http.headers {
                    req = req.header(k.as_str(), v.as_str());
                }
                if let Some(ref sid) = http.session_id {
                    req = req.header("Mcp-Session-Id", sid.as_str());
                }
                let mut resp = req
                    .send()
                    .await
                    .map_err(reqwest::Error::without_url)
                    .with_context(|| format!("MCP '{}' HTTP request failed", self.server))?;
                // Only a request carrying a session ID can signal expiry.
                let status = resp.status();
                if status == reqwest::StatusCode::NOT_FOUND && http.session_id.is_some() {
                    return Err(StaleConnection.into());
                }
                if !status.is_success() {
                    bail!("MCP '{}' HTTP {status}", self.server);
                }
                if let Some(sid) = resp
                    .headers()
                    .get("mcp-session-id")
                    .and_then(|v| v.to_str().ok())
                {
                    http.session_id = Some(sid.to_owned());
                }
                let content_type = resp
                    .headers()
                    .get(reqwest::header::CONTENT_TYPE)
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or("")
                    .to_ascii_lowercase();
                let mut bytes = Vec::new();
                let sse = content_type.contains("text/event-stream");
                let mut event_start = 0;
                while let Some(chunk) = resp.chunk().await.map_err(reqwest::Error::without_url)? {
                    ensure!(
                        chunk.len() <= MAX_RPC_BYTES - bytes.len(),
                        "MCP response exceeded 32 MiB"
                    );
                    let offset = bytes.len();
                    bytes.extend_from_slice(&chunk);
                    if sse {
                        for i in offset..bytes.len() {
                            if bytes[i] == b'\n'
                                && (bytes[..=i].ends_with(b"\n\n")
                                    || bytes[..=i].ends_with(b"\n\r\n"))
                            {
                                let event = std::str::from_utf8(&bytes[event_start..=i])?;
                                if let Ok(msg) = parse_sse_jsonrpc(event, id) {
                                    return extract_rpc_result(&self.server, method, msg);
                                }
                                event_start = i + 1;
                            }
                        }
                    }
                }
                let body = String::from_utf8(bytes)?;
                let msg = if content_type.contains("text/event-stream") {
                    parse_sse_jsonrpc(&body, id)?
                } else {
                    serde_json::from_str::<Value>(&body)
                        .with_context(|| format!("MCP '{}' invalid JSON response", self.server))?
                };
                extract_rpc_result(&self.server, method, msg)
            }
        }
    }

    async fn list_tools(&self) -> Result<Vec<McpToolMeta>> {
        {
            let cache = self.cached_tools.lock().await;
            if let Some(tools) = cache.as_ref() {
                return Ok(tools.clone());
            }
        }
        let mut tools = Vec::new();
        let mut params = json!({});
        let mut seen = std::collections::HashSet::new();
        loop {
            let result = self.rpc("tools/list", params).await?;
            if let Some(arr) = result.get("tools").and_then(Value::as_array) {
                for item in arr {
                    let Some(name) = item.get("name").and_then(Value::as_str) else {
                        continue;
                    };
                    let description = item
                        .get("description")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .trim()
                        .to_owned();
                    let input_schema = item
                        .get("inputSchema")
                        .cloned()
                        .unwrap_or_else(|| json!({"type": "object"}));
                    let read_only = item
                        .pointer("/annotations/readOnlyHint")
                        .and_then(Value::as_bool)
                        .unwrap_or(false);
                    tools.push(McpToolMeta {
                        server: self.server.clone(),
                        name: name.to_owned(),
                        description,
                        input_schema,
                        read_only,
                    });
                }
            }
            let Some(cursor) = result["nextCursor"].as_str().filter(|s| !s.is_empty()) else {
                break;
            };
            ensure!(
                seen.insert(cursor.to_owned()) && seen.len() < 1000,
                "Invalid or excessive MCP pagination"
            );
            params = json!({"cursor":cursor});
        }
        *self.cached_tools.lock().await = Some(tools.clone());
        Ok(tools)
    }

    async fn call_tool(&self, tool: &str, arguments: &Value) -> Result<CallResult> {
        let result = self
            .rpc(
                "tools/call",
                json!({
                    "name": tool,
                    "arguments": arguments,
                }),
            )
            .await?;
        let is_error = result
            .get("isError")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let (text, images) = extract_mcp_content(&result);
        Ok((text, images, is_error))
    }
}

#[derive(Debug)]
struct RpcFailure(String);
impl std::fmt::Display for RpcFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}
impl std::error::Error for RpcFailure {}

/// The connection could not carry a request, and the server never saw it.
#[derive(Debug)]
struct StaleConnection;
impl std::fmt::Display for StaleConnection {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("MCP connection was interrupted or closed")
    }
}
impl std::error::Error for StaleConnection {}

fn extract_rpc_result(server: &str, method: &str, msg: Value) -> Result<Value> {
    if let Some(err) = msg.get("error") {
        let detail = err
            .get("message")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned)
            .unwrap_or_else(|| err.to_string());
        return Err(RpcFailure(format!("MCP '{server}' {method} error: {detail}")).into());
    }
    Ok(msg.get("result").cloned().unwrap_or(Value::Null))
}

fn parse_sse_jsonrpc(body: &str, expected_id: u64) -> Result<Value> {
    let mut seen_other = 0usize;
    let mut event = String::new();
    for line in body.lines().chain(std::iter::once("")) {
        if let Some(data) = line.strip_prefix("data:") {
            event.push_str(data.strip_prefix(' ').unwrap_or(data));
            event.push('\n');
        }
        if !line.is_empty() {
            continue;
        }
        let data = std::mem::take(&mut event);
        let trimmed = data.trim();
        if trimmed.is_empty() || trimmed == "[DONE]" {
            continue;
        }
        if let Ok(msg) = serde_json::from_str::<Value>(trimmed) {
            if msg.get("method").is_none()
                && msg.get("id").and_then(Value::as_u64) == Some(expected_id)
            {
                return Ok(msg);
            }
            seen_other += 1;
        }
    }
    if seen_other > 0 {
        bail!(
            "No JSON-RPC response matching id={expected_id} found in SSE stream ({seen_other} non-matching event(s) received)"
        );
    }
    bail!("No JSON-RPC payload found in SSE response")
}

fn extract_mcp_content(result: &Value) -> (String, Vec<ImageAttachment>) {
    let mut parts = Vec::new();
    let mut images = Vec::new();
    if let Some(arr) = result.get("content").and_then(Value::as_array) {
        for item in arr {
            let item_type = item.get("type").and_then(Value::as_str).unwrap_or("");
            if let Some(text) = item.get("text").and_then(Value::as_str) {
                parts.push(text.to_owned());
            } else if item_type == "image" {
                let mime = item
                    .get("mimeType")
                    .or_else(|| item.get("mime_type"))
                    .and_then(Value::as_str)
                    .unwrap_or("image/png");
                if let Some(data) = item.get("data").and_then(Value::as_str) {
                    if data.is_empty() {
                        parts.push(format!("[image omitted: {mime}; empty image payload]"));
                    } else if data.len() > MAX_MCP_IMAGE_B64_LEN {
                        parts.push(format!(
                            "[image omitted: {mime}, {} base64 chars; exceeds max {MAX_MCP_IMAGE_B64_LEN} base64 chars]",
                            data.len()
                        ));
                    } else if images.len() >= MAX_MCP_IMAGES {
                        parts.push(format!(
                            "[image omitted: {mime}, {} base64 chars; cap={MAX_MCP_IMAGES} images]",
                            data.len()
                        ));
                    } else {
                        images.push(ImageAttachment {
                            mime_type: mime.to_owned(),
                            data: data.to_owned(),
                        });
                        parts.push(format!(
                            "[image attached: {mime}, {} base64 chars]",
                            data.len()
                        ));
                    }
                } else {
                    parts.push(format!("[image item without data: {mime}]"));
                }
            } else if item_type == "resource" {
                if let Some(res) = item.get("resource") {
                    let uri = res.get("uri").and_then(Value::as_str).unwrap_or("");
                    if let Some(text) = res.get("text").and_then(Value::as_str) {
                        if uri.is_empty() {
                            parts.push(text.to_owned());
                        } else {
                            parts.push(format!("[resource {uri}]\n{text}"));
                        }
                    } else if let Some(blob) = res.get("blob").and_then(Value::as_str) {
                        let mime = res
                            .get("mimeType")
                            .and_then(Value::as_str)
                            .unwrap_or("application/octet-stream");
                        parts.push(format!(
                            "[binary resource omitted: uri={uri}, mime={mime}, {} base64 chars]",
                            blob.len()
                        ));
                    } else {
                        parts.push(item.to_string());
                    }
                } else {
                    parts.push(item.to_string());
                }
            } else {
                parts.push(item.to_string());
            }
        }
    }
    let raw = if parts.is_empty() {
        serde_json::to_string_pretty(result).unwrap_or_else(|_| result.to_string())
    } else {
        parts.join("\n")
    };
    (raw, images)
}

// A concurrent call may have already installed a healthy replacement.
async fn evict_client(client: &Arc<McpClient>) {
    let mut clients = pool().lock().await;
    if clients
        .get(&client.entry.pool_key())
        .is_some_and(|old| Arc::ptr_eq(old, client))
    {
        clients.remove(&client.entry.pool_key());
    }
}

/// After a cancelled call the server may still be working on it. Dropping the
/// connection ends a stdio server; the next call starts a fresh one.
async fn evict_interrupted(entry: &ConnectionEntry) {
    let key = entry.pool_key();
    let mut clients = pool().lock().await;
    let interrupted = clients.get(&key).is_some_and(|client| {
        client
            .inner
            .try_lock()
            .is_ok_and(|inner| matches!(&*inner, ConnInner::Stdio(io) if io.poisoned))
    });
    if interrupted {
        clients.remove(&key);
    }
}

async fn get_or_connect(entry: &ConnectionEntry, cwd: &Path) -> Result<Arc<McpClient>> {
    {
        let guard = pool().lock().await;
        if let Some(existing) = guard.get(&entry.pool_key()).filter(|c| c.entry == *entry) {
            return Ok(Arc::clone(existing));
        }
    }
    let client = McpClient::connect(entry, cwd).await?;
    let mut guard = pool().lock().await;
    if let Some(existing) = guard.get(&entry.pool_key()).filter(|c| c.entry == *entry) {
        return Ok(Arc::clone(existing));
    }
    guard.insert(entry.pool_key(), Arc::clone(&client));
    Ok(client)
}

/// Repeats a call only when `StaleConnection` proves that it was never sent.
async fn call_on_live_connection(
    entry: &ConnectionEntry,
    cwd: &Path,
    tool: &str,
    arguments: &Value,
) -> Result<(Arc<McpClient>, Result<CallResult>)> {
    let client = get_or_connect(entry, cwd).await?;
    let result = client.call_tool(tool, arguments).await;
    if !matches!(&result, Err(err) if err.is::<StaleConnection>()) {
        return Ok((client, result));
    }
    evict_client(&client).await;
    let client = get_or_connect(entry, cwd).await?;
    let result = client.call_tool(tool, arguments).await;
    Ok((client, result))
}

async fn list_on_live_connection(entry: &ConnectionEntry, cwd: &Path) -> Result<Vec<McpToolMeta>> {
    let mut client = get_or_connect(entry, cwd).await?;
    let mut result = client.list_tools().await;
    if matches!(&result, Err(err) if err.is::<StaleConnection>()) {
        evict_client(&client).await;
        client = get_or_connect(entry, cwd).await?;
        result = client.list_tools().await;
    }
    if let Err(err) = &result
        && !err.is::<RpcFailure>()
    {
        evict_client(&client).await;
    }
    result
}

// Suggest only known alternatives. Never rewrite or retry a possibly mutating call.
fn prefix_hint<'a>(server: &str, tool: &'a str, tools: &[McpToolMeta]) -> Option<&'a str> {
    let short = tool.strip_prefix(server)?.strip_prefix('.')?;
    let known = |name: &str| tools.iter().any(|t| t.server == server && t.name == name);
    (!known(tool) && known(short)).then_some(short)
}

async fn call_hint(client: &McpClient, server: &str, tool: &str, text: &mut String) {
    let catalog = client.cached_tools.lock().await;
    let Some(tools) = catalog.as_deref() else {
        return;
    };
    if let Some(short) = prefix_hint(server, tool, tools) {
        text.push_str(&format!(
            "\nUse server={server:?} tool={short:?} as separate fields."
        ));
    } else if let Some(meta) = tools.iter().find(|t| t.name == tool && t.server == server)
        && let Some(params) = super::tool_face::parameter_hint(&meta.input_schema, 240)
    {
        text.push_str(&format!("\nCached arguments (* required): {params}"));
    }
}

fn problem_suffix(problems: &[String]) -> String {
    if problems.is_empty() {
        String::new()
    } else {
        format!(". Configuration problems: {}", problems.join("; "))
    }
}

fn check_fields(args: &Value, allowed: &[&str], location: &str) -> Result<()> {
    super::tool_face::check_call_fields(args, allowed, location)?;
    if let Some(value) = args.get("server") {
        ensure!(
            value.as_str().is_some_and(|s| !s.trim().is_empty()),
            "{location}.server must be a nonempty string"
        );
    }
    Ok(())
}

/// Search configured MCP servers' tool catalogs; auto-inlines full `inputSchema`
/// when `include_schema=true` or when <= 6 tools match.
pub async fn exec_mcp_search(args: &Value, cwd: &Path, client: &ClientServers) -> Result<String> {
    let (connections, problems) = load_connections(client);
    if connections.is_empty() {
        ensure!(
            problems.is_empty(),
            "No usable MCP servers. {}",
            problems.join("; ")
        );
        let path_hint = connections_path()
            .map(|p| p.display().to_string())
            .unwrap_or_else(|| "~/.gap-harness/connections.json".into());
        return Ok(format!(
            "No MCP servers configured. Add stdio or http servers to {path_hint}."
        ));
    }

    let server_filter = args
        .get("server")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let query = args
        .get("query")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    let query_lower = query.to_ascii_lowercase();
    let terms: Vec<&str> = query_lower.split_whitespace().collect();
    let explicit_schema = args.get("include_schema").and_then(Value::as_bool);

    let targets: Vec<&ConnectionEntry> = connections
        .iter()
        .filter(|c| server_filter.is_none_or(|s| c.name.eq_ignore_ascii_case(s)))
        .collect();
    if targets.is_empty() {
        let names: Vec<&str> = connections.iter().map(|c| c.name.as_str()).collect();
        bail!(
            "Unknown MCP server '{}'. Configured: {}{}",
            server_filter.unwrap_or(""),
            names.join(", "),
            problem_suffix(&problems)
        );
    }

    let mut matched: Vec<McpToolMeta> = Vec::new();
    // Someone asking for one server need not hear about the others.
    let mut errors: Vec<String> = if server_filter.is_none() {
        problems
    } else {
        Vec::new()
    };
    let mut successful_lists = 0;
    // Together, so that a server that does not answer delays the others by nothing.
    let listings = futures::future::join_all(targets.iter().map(|entry| async move {
        (
            entry.name.as_str(),
            list_on_live_connection(entry, cwd).await,
        )
    }))
    .await;
    for (name, listing) in listings {
        match listing {
            Ok(tools) => {
                successful_lists += 1;
                matched.extend(tools.into_iter().filter(|tool| {
                    let hay = format!("{} {} {}", tool.server, tool.name, tool.description)
                        .to_ascii_lowercase();
                    terms.iter().all(|t| hay.contains(t))
                }));
            }
            Err(err) => errors.push(format!("{name}: {err:#}")),
        }
    }

    if successful_lists == 0 && !errors.is_empty() {
        bail!("MCP discovery failed: {}", errors.join("; "));
    }
    if matched.is_empty() {
        let mut msg = "No matching MCP tools found.".to_owned();
        if !errors.is_empty() {
            msg.push_str("\nConnection errors:\n- ");
            msg.push_str(&errors.join("\n- "));
        }
        return Ok(msg);
    }

    let limit = args
        .get("limit")
        .and_then(Value::as_u64)
        .map(|n| (n as usize).clamp(1, 100))
        .unwrap_or(25);
    let include_schema = explicit_schema.unwrap_or(matched.len() <= AUTO_INLINE_SCHEMA_LIMIT);
    let mut lines = vec![format!("Found {} MCP tool(s):", matched.len())];
    let compact = !include_schema && explicit_schema.is_none();
    if compact {
        lines.push("arguments (* required, … incomplete). For full schema narrow query or set include_schema=true.".into());
    }
    for tool in matched.iter().take(limit) {
        let ro = if tool.read_only { " [readOnly]" } else { "" };
        lines.push(format!(
            "- `server={:?} tool={:?}`{ro}: {}",
            tool.server, tool.name, tool.description
        ));
        if include_schema {
            lines.push(format!(
                "  schema: {}",
                serde_json::to_string(&tool.input_schema).unwrap_or_default()
            ));
        } else if compact
            && let Some(params) = super::tool_face::parameter_hint(&tool.input_schema, 128)
        {
            lines.push(format!("  arguments: {params}"));
        }
    }
    if matched.len() > limit {
        lines.push(format!(
            "... ({} more omitted; showing {limit} of {}; narrow query/server or raise limit up to 100)",
            matched.len() - limit,
            matched.len()
        ));
    }
    if !errors.is_empty() {
        lines.push(format!("Connection warnings: {}", errors.join("; ")));
    }
    Ok(lines.join("\n"))
}

/// Invoke 1 or up to 8 MCP tool calls (sequentially in `calls[]` or single `{server, tool, arguments}`).
pub async fn exec_mcp_call(
    args: &Value,
    cwd: &Path,
    session: &Path,
    client: &ClientServers,
    cancel: &mut watch::Receiver<bool>,
) -> Result<ToolOutput> {
    exec_mcp_call_with_connections(args, cwd, session, &load_connections(client), cancel).await
}

async fn exec_mcp_call_with_connections(
    args: &Value,
    cwd: &Path,
    session: &Path,
    (connections, problems): &ParsedConnections,
    cancel: &mut watch::Receiver<bool>,
) -> Result<ToolOutput> {
    ensure!(
        !connections.is_empty() || !problems.is_empty(),
        "No MCP servers configured in connections.json"
    );
    let by_name: HashMap<&str, &ConnectionEntry> =
        connections.iter().map(|c| (c.name.as_str(), c)).collect();

    let is_batch = args.get("calls").is_some();
    if is_batch {
        ensure!(
            args["calls"].is_array(),
            "mcp_call.calls must be an array of 1..8 objects"
        );
        check_fields(
            args,
            &["server", "calls", "stop_on_error"],
            "mcp_call batch",
        )?;
    } else {
        check_fields(
            args,
            &["server", "tool", "arguments", "stop_on_error"],
            "mcp_call",
        )?;
    }
    ensure!(
        args.get("stop_on_error").is_none_or(Value::is_boolean),
        "mcp_call.stop_on_error must be a boolean"
    );
    let stop_on_error = args
        .get("stop_on_error")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let default_server = args
        .get("server")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());

    let mut batch: Vec<(String, String, Value)> = Vec::new();
    if let Some(arr) = args.get("calls").and_then(Value::as_array) {
        ensure!(
            !arr.is_empty() && arr.len() <= MAX_BATCH_CALLS,
            "calls must contain 1..{MAX_BATCH_CALLS} items"
        );
        for (i, item) in arr.iter().enumerate() {
            check_fields(
                item,
                &["server", "tool", "arguments"],
                &format!("calls[{i}]"),
            )?;
            let server = item
                .get("server")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .or(default_server)
                .with_context(|| format!("calls[{i}] requires 'server'"))?;
            let tool = item
                .get("tool")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .with_context(|| format!("calls[{i}] requires 'tool'"))?;
            let call_args = item.get("arguments").cloned().unwrap_or_else(|| json!({}));
            batch.push((server.to_owned(), tool.to_owned(), call_args));
        }
    } else {
        let server =
            default_server.context("mcp_call requires 'server' and 'tool' (or 'calls' array)")?;
        let tool = args
            .get("tool")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .context("mcp_call requires 'tool'")?;
        let call_args = args.get("arguments").cloned().unwrap_or_else(|| json!({}));
        batch.push((server.to_owned(), tool.to_owned(), call_args));
    }

    let total_calls = batch.len();
    let mut outputs = Vec::with_capacity(total_calls);
    let mut images: Vec<ImageAttachment> = Vec::new();
    let mut succeeded = 0usize;
    let mut failed = 0usize;
    let mut skipped = 0usize;
    let mut aborted = false;
    for (idx, (server, tool, call_args)) in batch.into_iter().enumerate() {
        let Some(entry) = by_name.get(server.as_str()).copied() else {
            if !is_batch {
                bail!("Unknown MCP server '{server}'{}", problem_suffix(problems));
            }
            failed += 1;
            outputs.push(format!(
                "### {server}.{tool}\nError: Unknown MCP server '{server}'{}",
                problem_suffix(problems)
            ));
            if stop_on_error {
                skipped = total_calls.saturating_sub(idx + 1);
                if skipped > 0 {
                    outputs.push(format!(
                        "... (stopped on error; {skipped} remaining call(s) skipped)"
                    ));
                }
                break;
            }
            continue;
        };
        let attempt = tokio::select! {
            biased;
            _ = crate::agent::shell::cancelled(cancel) => None,
            attempt = call_on_live_connection(entry, cwd, &tool, &call_args) => Some(attempt),
        };
        let Some(attempt) = attempt else {
            evict_interrupted(entry).await;
            const ABORTED: &str = "MCP call aborted; side effects may be partial";
            if !is_batch {
                bail!(ABORTED);
            }
            // Keep what the earlier calls of the batch already returned.
            aborted = true;
            failed += 1;
            skipped = total_calls.saturating_sub(idx + 1);
            outputs.push(format!(
                "### {server}.{tool}\nError: {ABORTED}. {skipped} remaining call(s) not sent"
            ));
            break;
        };
        let (client, res) = match attempt {
            Ok(pair) => pair,
            Err(err) => {
                if !is_batch {
                    return Err(err);
                }
                failed += 1;
                outputs.push(format!("### {server}.{tool}\nError: {err:#}"));
                if stop_on_error {
                    skipped = total_calls.saturating_sub(idx + 1);
                    if skipped > 0 {
                        outputs.push(format!(
                            "... (stopped on error; {skipped} remaining call(s) skipped)"
                        ));
                    }
                    break;
                }
                continue;
            }
        };
        match res {
            Ok((mut text, mut call_images, is_error)) => {
                let mut dropped_images = 0usize;
                for img in call_images.drain(..) {
                    if images.len() < MAX_MCP_IMAGES {
                        images.push(img);
                    } else {
                        dropped_images += 1;
                    }
                }
                if dropped_images > 0 {
                    text.push_str(&format!(
                        "\n[{dropped_images} image(s) omitted: batch cap={MAX_MCP_IMAGES} images]"
                    ));
                }
                if is_error {
                    call_hint(&client, &server, &tool, &mut text).await;
                    if !is_batch {
                        crate::agent::shell::bound_tool_output(
                            session,
                            "mcp",
                            MAX_OUTPUT_BYTES,
                            OUTPUT_TAIL_BYTES,
                            &mut text,
                        )
                        .await;
                        return Ok(ToolOutput {
                            process: None,
                            content: text,
                            images,
                            is_error: true,
                        });
                    }
                    failed += 1;
                    outputs.push(format!("### {server}.{tool}\nError: {text}"));
                    if stop_on_error {
                        skipped = total_calls.saturating_sub(idx + 1);
                        if skipped > 0 {
                            outputs.push(format!(
                                "... (stopped on error; {skipped} remaining call(s) skipped)"
                            ));
                        }
                        break;
                    }
                    continue;
                }
                succeeded += 1;
                if !is_batch {
                    crate::agent::shell::bound_tool_output(
                        session,
                        "mcp",
                        MAX_OUTPUT_BYTES,
                        OUTPUT_TAIL_BYTES,
                        &mut text,
                    )
                    .await;
                    return Ok(ToolOutput {
                        process: None,
                        content: text,
                        images,
                        is_error: false,
                    });
                }
                outputs.push(format!("### {server}.{tool}\n{text}"));
            }
            Err(err) => {
                // Drop broken client from pool so next call reconnects cleanly.
                if !err.is::<RpcFailure>() {
                    evict_client(&client).await;
                }
                let mut err_text = format!("{err:#}");
                if err.is::<RpcFailure>() {
                    call_hint(&client, &server, &tool, &mut err_text).await;
                }
                if !is_batch {
                    crate::agent::shell::bound_tool_output(
                        session,
                        "mcp",
                        MAX_OUTPUT_BYTES,
                        OUTPUT_TAIL_BYTES,
                        &mut err_text,
                    )
                    .await;
                    bail!("{err_text}");
                }
                failed += 1;
                outputs.push(format!("### {server}.{tool}\nError: {err_text}"));
                if stop_on_error {
                    skipped = total_calls.saturating_sub(idx + 1);
                    if skipped > 0 {
                        outputs.push(format!(
                            "... (stopped on error; {skipped} remaining call(s) skipped)"
                        ));
                    }
                    break;
                }
            }
        }
    }
    let mut combined = if failed > 0 {
        let header = if aborted {
            format!(
                "Batch MCP summary: {succeeded} succeeded, {failed} aborted or failed, {skipped} not sent"
            )
        } else if skipped > 0 {
            format!(
                "Batch MCP summary: {succeeded} succeeded, {failed} failed, {skipped} skipped (stop_on_error=true)"
            )
        } else {
            format!("Batch MCP summary: {succeeded} succeeded, {failed} failed")
        };
        format!("{header}\n\n{}", outputs.join("\n\n"))
    } else {
        outputs.join("\n\n")
    };
    crate::agent::shell::bound_tool_output(
        session,
        "mcp",
        MAX_OUTPUT_BYTES,
        OUTPUT_TAIL_BYTES,
        &mut combined,
    )
    .await;
    Ok(ToolOutput {
        process: None,
        content: combined,
        images,
        is_error: failed > 0 && (succeeded == 0 || stop_on_error || aborted),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse_valid(raw: &str) -> Result<Vec<ConnectionEntry>> {
        let (entries, problems) = parse_connections(raw)?;
        ensure!(problems.is_empty(), "{problems:?}");
        Ok(entries)
    }

    #[test]
    fn servers_of_an_acp_client_are_scoped_and_taken_literally() {
        let servers = ClientServers::from_acp(
            "s1",
            &json!([
                {"name": "fs", "command": "/bin/fs", "args": ["--root", "/w"],
                 "env": [{"name": "TOKEN", "value": "${ENV:NOT_SET_ANYWHERE}"}]},
                {"type": "http", "name": "api", "url": "http://x/mcp",
                 "headers": [{"name": "Authorization", "value": "Bearer secret"}]},
                {"type": "sse", "name": "old", "url": "http://x/sse"},
                {"command": "/bin/unnamed", "args": [], "env": []}
            ]),
        );
        assert_eq!(servers.names().collect::<Vec<_>>(), ["fs", "api"]);
        assert_eq!(servers.problems().len(), 2);
        assert_eq!(servers.entries[0].pool_key(), "s1/fs");
        let TransportSpec::Stdio { env, args, .. } = &servers.entries[0].transport else {
            panic!("expected stdio");
        };
        assert_eq!(args.len(), 2);
        assert_eq!(
            servers.entries[0].resolve(&env["TOKEN"]).unwrap(),
            "${ENV:NOT_SET_ANYWHERE}"
        );
        assert_eq!(
            ClientServers::from_acp("s", &Value::Null).names().count(),
            0
        );
    }

    #[test]
    fn bad_entries_are_reported_without_their_values() {
        let (entries, problems) = parse_connections(
            r#"[{"name":"ok","transport":{"type":"http","url":"http://x"}},
                {"name":"old","transport":{"type":"sse","url":"http://x"}},
                {"name":"typo","transport":{"type":"http","url":"http://x","headers":"Bearer hunter2"}},
                {"transport":{"type":"stdio","command":"x"}}]"#,
        )
        .unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(problems.len(), 3, "{problems:?}");
        assert!(problems[0].contains("'old'") && problems[0].contains("sse"));
        assert!(problems[1].contains("'typo'") && !problems[1].contains("hunter2"));
        assert!(problems[2].contains("#4"));

        let (entries, problems) =
            parse_connections(r#"{"mcpServers":{"a":{"command":"x"},"b":{"cmd":"x"}}}"#).unwrap();
        assert_eq!(entries.len(), 1);
        assert!(problems[0].contains("'b'"), "{problems:?}");
    }

    #[test]
    fn suggests_only_catalogued_short_names_without_shadowing_dotted_tools() {
        let mut tools = vec![McpToolMeta {
            server: "qmd".into(),
            name: "status".into(),
            description: String::new(),
            input_schema: json!({}),
            read_only: true,
        }];
        assert_eq!(prefix_hint("qmd", "qmd.status", &tools), Some("status"));
        assert_eq!(prefix_hint("qmd", "qmd.missing", &tools), None);
        assert_eq!(prefix_hint("qmd", "other.status", &tools), None);
        tools.push(McpToolMeta {
            name: "qmd.status".into(),
            ..tools[0].clone()
        });
        assert_eq!(prefix_hint("qmd", "qmd.status", &tools), None);
    }

    #[test]
    fn parses_both_connections_array_and_mcp_servers_map() {
        let phimint_shape = r#"[
            {
                "name": "qmd",
                "enabled": true,
                "transport": { "type": "stdio", "command": "npx", "args": ["-y", "qmd"] }
            },
            {
                "name": "remote",
                "enabled": false,
                "transport": { "type": "http", "url": "https://example.com/mcp" }
            }
        ]"#;
        let parsed = parse_valid(phimint_shape).unwrap();
        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed[0].name, "qmd");
        assert!(parsed[0].enabled);
        assert!(!parsed[1].enabled);

        let standard_shape = r#"{
            "mcpServers": {
                "docs": { "command": "node", "args": ["server.js"], "env": { "TOKEN": "${ENV:MY_TOK}" } },
                "api": { "url": "https://api.example.com/mcp", "headers": { "Authorization": "Bearer ${ENV:API_KEY}" } }
            }
        }"#;
        let parsed2 = parse_valid(standard_shape).unwrap();
        assert_eq!(parsed2.len(), 2);
        assert!(parsed2.iter().any(|c| c.name == "docs"));
        assert!(parsed2.iter().any(|c| c.name == "api"));
    }

    #[test]
    fn parses_sse_jsonrpc_and_env_refs() {
        let sse =
            "event: message\ndata: {\"jsonrpc\":\"2.0\",\"id\":2,\"result\":{\"tools\":[]}}\n\n";
        let mixed = format!("data: {{\"id\":2,\"method\":\"ping\"}}\n\n{sse}");
        let msg = parse_sse_jsonrpc(&mixed, 2).unwrap();
        assert_eq!(msg["result"]["tools"], json!([]));
        assert_eq!(msg["id"], 2);
        // Must reject mismatched ID instead of silently returning another event.
        assert!(parse_sse_jsonrpc(sse, 99).is_err());
        assert_eq!(
            parse_sse_jsonrpc(&sse.replace(',', ",\ndata: "), 2).unwrap(),
            msg
        );

        assert_eq!(resolve_env_refs("plain-value").unwrap(), "plain-value");
        assert!(resolve_env_refs("${ENV:GAP_NONEXISTENT_TEST_VAR_XYZ}").is_err());
    }

    #[test]
    fn extracts_tavily_key_from_http_url_and_stdio_env() {
        let http_cfg = r#"[
            {
                "name": "tavily",
                "enabled": true,
                "transport": {
                    "type": "http",
                    "url": "https://mcp.tavily.com/mcp/?tavilyApiKey=tvly-test-123",
                    "headers": {}
                }
            }
        ]"#;
        let missing = http_cfg.replace("tvly-test-123", "${ENV:GAP_NONEXISTENT_TEST_VAR_XYZ}");
        assert!(extract_tavily_key_from_entries(&parse_valid(&missing).unwrap()).is_none());
        let entries = parse_valid(http_cfg).unwrap();
        assert_eq!(
            extract_tavily_key_from_entries(&entries).as_deref(),
            Some("tvly-test-123")
        );

        let stdio_cfg = r#"[
            {
                "name": "tavily-local",
                "enabled": true,
                "transport": {
                    "type": "stdio",
                    "command": "node",
                    "args": ["tavily.js"],
                    "env": { "TAVILY_API_KEY": "tvly-stdio-456" }
                }
            }
        ]"#;
        let entries2 = parse_valid(stdio_cfg).unwrap();
        assert_eq!(
            extract_tavily_key_from_entries(&entries2).as_deref(),
            Some("tvly-stdio-456")
        );
    }

    #[test]
    fn extracts_mcp_images_as_attachments_and_summarizes_binary_resources() {
        let result = json!({
            "content": [
                { "type": "text", "text": "Screenshot captured." },
                { "type": "image", "mimeType": "image/png", "data": "iVBORw0KGgo=" },
                { "type": "resource", "resource": { "uri": "file:///a.bin", "mimeType": "application/octet-stream", "blob": "AAAA" } }
            ]
        });
        let (text, images) = extract_mcp_content(&result);
        assert_eq!(images.len(), 1);
        assert_eq!(images[0].mime_type, "image/png");
        assert_eq!(images[0].data, "iVBORw0KGgo=");
        assert!(text.contains("Screenshot captured."), "{text}");
        assert!(text.contains("[image attached: image/png"), "{text}");
        assert!(
            text.contains("[binary resource omitted: uri=file:///a.bin"),
            "{text}"
        );
        assert!(!text.contains("iVBORw0KGgo="), "{text}");
    }

    #[test]
    fn parses_and_clamps_timeout_secs() {
        let raw = r#"[
            {
                "name": "qmd",
                "enabled": true,
                "timeout_secs": 420,
                "transport": { "type": "stdio", "command": "node", "args": [] }
            },
            {
                "name": "too-low",
                "timeout_secs": 0,
                "transport": { "type": "http", "url": "http://127.0.0.1:9999/mcp" }
            },
            {
                "name": "too-high",
                "timeoutSecs": 9999,
                "transport": { "type": "http", "url": "http://127.0.0.1:9999/mcp" }
            }
        ]"#;
        let entries = parse_valid(raw).unwrap();
        assert_eq!(entries[0].call_timeout(), Duration::from_secs(420));
        assert_eq!(entries[1].call_timeout(), Duration::from_secs(1));
        assert_eq!(
            entries[2].call_timeout(),
            Duration::from_secs(MAX_CALL_TIMEOUT_SECS)
        );

        let map_raw = r#"{
            "mcpServers": {
                "qmd": { "url": "http://127.0.0.1:8181/mcp", "timeout_secs": 420 },
                "defaulted": { "command": "node", "args": [] }
            }
        }"#;
        let map_entries = parse_valid(map_raw).unwrap();
        let qmd = map_entries.iter().find(|e| e.name == "qmd").unwrap();
        let def = map_entries.iter().find(|e| e.name == "defaulted").unwrap();
        assert_eq!(qmd.call_timeout(), Duration::from_secs(420));
        assert_eq!(def.call_timeout(), RPC_TIMEOUT);
    }

    #[tokio::test]
    async fn tool_is_error_preserves_pooled_client_while_timeout_evicts() {
        use std::sync::atomic::AtomicUsize;
        use tokio::io::AsyncReadExt;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let init_count = Arc::new(AtomicUsize::new(0));
        let init_counter = Arc::clone(&init_count);

        let server_task = tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let init_counter = Arc::clone(&init_counter);
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 8192];
                    let n = match stream.read(&mut buf).await {
                        Ok(n) if n > 0 => n,
                        _ => return,
                    };
                    let req_str = String::from_utf8_lossy(&buf[..n]);
                    let body = req_str.split_once("\r\n\r\n").map(|(_, b)| b).unwrap_or("");
                    let msg: Value = match serde_json::from_str(body) {
                        Ok(v) => v,
                        Err(_) => return,
                    };
                    let method = msg.get("method").and_then(Value::as_str).unwrap_or("");
                    let id = msg.get("id").cloned();
                    if method == "notifications/initialized" {
                        let _ = stream
                            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                            .await;
                        return;
                    }
                    let result = match method {
                        "initialize" => {
                            init_counter.fetch_add(1, Ordering::SeqCst);
                            json!({
                                "protocolVersion": "2025-03-26",
                                "capabilities": {},
                                "serverInfo": { "name": "stub", "version": "0.1" }
                            })
                        }
                        "tools/list" if msg["params"]["cursor"] == "second" => {
                            json!({"tools":[{"name":"two"}]})
                        }
                        "tools/list" => json!({"tools":[{"name":"one"}],"nextCursor":"second"}),
                        "tools/call" => {
                            let tool = msg
                                .pointer("/params/name")
                                .and_then(Value::as_str)
                                .unwrap_or("");
                            match tool {
                                "fail_arg" => json!({
                                    "isError": true,
                                    "content": [{ "type": "text", "text": "missing provenance" }]
                                }),
                                "slow_call" => {
                                    tokio::time::sleep(Duration::from_millis(1400)).await;
                                    json!({
                                        "content": [{ "type": "text", "text": "too late" }]
                                    })
                                }
                                _ => json!({
                                    "content": [{ "type": "text", "text": "ok" }]
                                }),
                            }
                        }
                        _ => json!({}),
                    };
                    let payload =
                        json!({ "jsonrpc": "2.0", "id": id, "result": result }).to_string();
                    if method == "tools/list" {
                        let response = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n\r\ndata: {payload}\r\n\r\n"
                        );
                        stream.write_all(response.as_bytes()).await.unwrap();
                        tokio::time::sleep(Duration::from_secs(2)).await;
                        return;
                    }
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        payload.len(),
                        payload
                    );
                    let _ = stream.write_all(resp.as_bytes()).await;
                });
            }
        });

        let server_name = format!("stub-{}", uuid::Uuid::new_v4());
        let connections = vec![ConnectionEntry {
            name: server_name.clone(),
            enabled: true,
            transport: TransportSpec::Http {
                url: format!("http://{addr}/mcp"),
                headers: BTreeMap::new(),
            },
            timeout_secs: Some(1),
            scope: String::new(),
        }];
        let dir = tempfile::tempdir().unwrap();
        let session = dir.path().join("session.jsonl");

        // 1. Business-level isError:true returns ToolOutput{is_error:true} without evicting pool.
        let err_out = exec_mcp_call_with_connections(
            &json!({ "server": server_name, "tool": "fail_arg", "arguments": {} }),
            dir.path(),
            &session,
            &(connections.clone(), Vec::new()),
            &mut watch::channel(false).1,
        )
        .await
        .unwrap();
        assert!(err_out.is_error);
        assert_eq!(err_out.content, "missing provenance");
        assert!(pool().lock().await.contains_key(&server_name));

        let client = get_or_connect(&connections[0], dir.path()).await.unwrap();
        let tools = client.list_tools().await.unwrap();
        assert_eq!(tools.len(), 2);
        assert_eq!(tools[1].name, "two");

        // 2. Subsequent call reuses the same pooled client (no second initialize).
        let ok_out = exec_mcp_call_with_connections(
            &json!({ "server": server_name, "tool": "ok_call", "arguments": {} }),
            dir.path(),
            &session,
            &(connections.clone(), Vec::new()),
            &mut watch::channel(false).1,
        )
        .await
        .unwrap();
        assert!(!ok_out.is_error);
        assert_eq!(ok_out.content, "ok");
        assert_eq!(init_count.load(Ordering::SeqCst), 1);

        // 3. Real transport timeout respects timeout_secs=1 and evicts the client from pool.
        let timed_out = exec_mcp_call_with_connections(
            &json!({ "server": server_name, "tool": "slow_call", "arguments": {} }),
            dir.path(),
            &session,
            &(connections.clone(), Vec::new()),
            &mut watch::channel(false).1,
        )
        .await;
        assert!(timed_out.is_err());
        assert!(!pool().lock().await.contains_key(&server_name));

        server_task.abort();
    }
}
