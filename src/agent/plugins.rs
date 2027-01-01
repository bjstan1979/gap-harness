//! Opt-in user plugin host supporting both v1 one-shot hooks and v2 long-lived
//! stdio JSON-RPC 2.0 plugins across TUI, Headless, and ACP modes.
mod rpc;

use self::rpc::{LogBuffer, RpcPluginClient};
use crate::agent::session::RunStatus;
use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::{Path, PathBuf},
    process::Stdio,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    process::Command,
    sync::Mutex as AsyncMutex,
};

pub type Outputs = BTreeMap<String, String>;

const MAX_PROMPT_SECTION_BYTES: usize = 8_192;
const MAX_TURN_MESSAGE_BYTES: usize = 8_192;
const MAX_V1_REPLY_BYTES: usize = 8_192;
const DEFAULT_STARTUP_TIMEOUT_MS: u64 = 5_000;
const DEFAULT_REQUEST_TIMEOUT_MS: u64 = 10_000;
const MAX_REQUEST_TIMEOUT_MS: u64 = 60_000;
const MAX_STARTUP_TIMEOUT_MS: u64 = 30_000;
const MAX_V1_TIMEOUT_MS: u64 = 30_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PluginMode {
    Tui,
    Headless,
    Acp,
}

impl PluginMode {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Tui => "tui",
            Self::Headless => "headless",
            Self::Acp => "acp",
        }
    }

    pub const fn has_ui(self) -> bool {
        matches!(self, Self::Tui)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UiNotifyLevel {
    Info,
    Warning,
    Error,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PluginUiEvent {
    Notify {
        plugin_id: String,
        level: UiNotifyLevel,
        message: String,
    },
    Status {
        plugin_id: String,
        key: String,
        text: Option<String>,
    },
}

#[derive(Clone)]
pub struct PluginUiSink(Arc<dyn Fn(PluginUiEvent) + Send + Sync>);

impl Default for PluginUiSink {
    fn default() -> Self {
        Self::noop()
    }
}

impl PluginUiSink {
    pub fn noop() -> Self {
        Self(Arc::new(|_| {}))
    }

    pub fn stderr() -> Self {
        Self(Arc::new(|ev| {
            if let PluginUiEvent::Notify {
                plugin_id,
                level,
                message,
            } = ev
            {
                let tag = match level {
                    UiNotifyLevel::Info => "info",
                    UiNotifyLevel::Warning => "warn",
                    UiNotifyLevel::Error => "error",
                };
                let _ = writeln!(std::io::stderr(), "[plugin:{plugin_id}:{tag}] {message}");
            }
        }))
    }

    pub fn from_fn(f: impl Fn(PluginUiEvent) + Send + Sync + 'static) -> Self {
        Self(Arc::new(f))
    }

    pub fn emit(&self, event: PluginUiEvent) {
        (self.0)(event);
    }
}

use std::io::Write as _;

#[derive(Debug, Clone, Default)]
pub struct PluginOptions {
    pub extra_paths: Vec<PathBuf>,
    pub disabled: bool,
}

#[derive(Debug, Clone)]
pub struct SessionContext {
    pub cwd: PathBuf,
    pub session_id: String,
    pub session_file: PathBuf,
    pub model: String,
    pub provider: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PromptSection {
    pub plugin_id: String,
    pub tag: String,
    pub content: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TurnAdditions {
    pub prompt_sections: Vec<PromptSection>,
    pub messages: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct SettledEvent {
    pub turn_id: uuid::Uuid,
    pub session_id: String,
    pub status: RunStatus,
    pub final_text: String,
    pub outputs: Outputs,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PluginRuntimeState {
    Ready,
    Running,
    Stopped,
    Errored(String),
}

impl PluginRuntimeState {
    pub fn label(&self) -> String {
        match self {
            Self::Ready => "ready".into(),
            Self::Running => "running".into(),
            Self::Stopped => "stopped".into(),
            Self::Errored(msg) => format!("errored: {msg}"),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PluginSnapshot {
    pub id: String,
    pub api_version: u32,
    pub transport: &'static str,
    pub description: String,
    pub from_cli: bool,
    pub state: PluginRuntimeState,
    pub events: Vec<String>,
}

#[derive(Debug, Clone, Copy, Default)]
pub(super) struct UiCapabilities {
    pub notify: bool,
    pub status: bool,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawManifest {
    id: String,
    api_version: u32,
    #[serde(default)]
    transport: Option<String>,
    #[serde(default)]
    description: Option<String>,
    #[serde(default)]
    event: Option<String>,
    #[serde(default)]
    modes: Option<Vec<PluginMode>>,
    command: Vec<String>,
    #[serde(default)]
    windows_command: Option<Vec<String>>,
    #[serde(default)]
    env: BTreeMap<String, String>,
    #[serde(default)]
    timeout_ms: Option<u64>,
    #[serde(default)]
    startup_timeout_ms: Option<u64>,
    #[serde(default)]
    request_timeout_ms: Option<u64>,
    #[serde(default)]
    capabilities: Option<RawCapabilities>,
    #[serde(default)]
    output: Option<Field>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawCapabilities {
    #[serde(default)]
    events: Vec<RawEventSub>,
    #[serde(default)]
    ui: Vec<String>,
    #[serde(default)]
    tools: bool,
    #[serde(default)]
    commands: bool,
    #[serde(default)]
    session_entries: bool,
    #[serde(default)]
    send_message: bool,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(untagged)]
enum RawEventSub {
    Name(String),
    Filtered {
        name: String,
        #[serde(default)]
        #[allow(dead_code)]
        tools: Vec<String>,
    },
}

impl RawEventSub {
    fn name(&self) -> &str {
        match self {
            Self::Name(s) => s,
            Self::Filtered { name, .. } => name,
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct Field {
    name: String,
    instruction: String,
    max_chars: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TransportKind {
    Oneshot,
    Stdio,
}

impl TransportKind {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Oneshot => "oneshot",
            Self::Stdio => "stdio",
        }
    }
}

#[derive(Debug, Clone)]
struct PluginSpec {
    id: String,
    api_version: u32,
    transport: TransportKind,
    description: String,
    modes: Vec<PluginMode>,
    command: Vec<String>,
    env: BTreeMap<String, String>,
    startup_timeout_ms: u64,
    request_timeout_ms: u64,
    events: BTreeSet<String>,
    ui_caps: UiCapabilities,
    output: Option<Field>,
    dir: PathBuf,
    from_cli: bool,
    config: Value,
}

#[derive(Debug, Clone, Default)]
struct PluginsConfig {
    enabled: Vec<String>,
    config: BTreeMap<String, Value>,
    object_format: bool,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum RawPluginsConfig {
    Array(Vec<String>),
    Object {
        #[serde(default)]
        enabled: Vec<String>,
        #[serde(default)]
        config: BTreeMap<String, Value>,
    },
}

fn valid(s: &str) -> bool {
    (1..=64).contains(&s.len())
        && s.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

fn valid_tag(s: &str) -> bool {
    (1..=48).contains(&s.len())
        && s.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'_')
}

fn read_plugins_config(root: &Path) -> Result<PluginsConfig> {
    let path = root.join("plugins.json");
    if !path.try_exists()? {
        return Ok(PluginsConfig::default());
    }
    let raw: RawPluginsConfig =
        serde_json::from_slice(&fs::read(&path)?).context("invalid plugins.json")?;
    let cfg = match raw {
        RawPluginsConfig::Array(enabled) => PluginsConfig {
            enabled,
            config: BTreeMap::new(),
            object_format: false,
        },
        RawPluginsConfig::Object { enabled, config } => PluginsConfig {
            enabled,
            config,
            object_format: true,
        },
    };
    ensure!(
        cfg.enabled.iter().all(|id| valid(id)),
        "invalid id in plugins.json"
    );
    ensure!(
        cfg.config.keys().all(|id| valid(id)),
        "invalid config key in plugins.json"
    );
    Ok(cfg)
}

fn serialize_plugins_config(cfg: &PluginsConfig) -> Result<Vec<u8>> {
    if cfg.object_format || !cfg.config.is_empty() {
        serde_json::to_vec_pretty(&json!({
            "enabled": cfg.enabled,
            "config": cfg.config,
        }))
        .map_err(Into::into)
    } else {
        serde_json::to_vec_pretty(&cfg.enabled).map_err(Into::into)
    }
}

pub fn root() -> Result<PathBuf> {
    let home = super::home_dir().context("missing plugin home")?;
    ensure!(home.is_absolute(), "plugin home must be absolute");
    Ok(home.join(".gap-harness"))
}

pub fn installed(root: &Path) -> Result<BTreeMap<String, bool>> {
    let mut rows = BTreeMap::new();
    let dir = root.join("plugins");
    if dir.try_exists()? {
        for entry in fs::read_dir(dir)? {
            let entry = entry?;
            let id = entry.file_name().to_string_lossy().into_owned();
            if valid(&id) && entry.path().join("plugin.json").is_file() {
                rows.insert(id, false);
            }
        }
    }
    for id in read_plugins_config(root)?.enabled {
        rows.insert(id, true);
    }
    Ok(rows)
}

/// Enable or disable an installed plugin in `plugins.json`.
///
/// Fault-isolated: enabling plugin B validates plugin B and checks output field
/// collisions only against other currently valid enabled plugins, so an unrelated
/// broken plugin A never blocks managing plugin B.
pub fn set_enabled(root: &Path, id: &str, on: bool) -> Result<()> {
    ensure!(valid(id), "invalid plugin id");
    let before = read_plugins_config(root)?;
    let mut next = before.clone();
    if on {
        let dir = root.join("plugins").join(id);
        let target = load_manifest(&dir, Some(id), false, Value::Null)?;
        if let Some(ref field) = target.output {
            for other_id in &before.enabled {
                if other_id == id {
                    continue;
                }
                let other_dir = root.join("plugins").join(other_id);
                if let Ok(other) = load_manifest(&other_dir, Some(other_id), false, Value::Null)
                    && other
                        .output
                        .as_ref()
                        .is_some_and(|f| f.name == field.name)
                {
                    bail!(
                        "output field '{}' conflicts with enabled plugin '{}'",
                        field.name,
                        other_id
                    );
                }
            }
        }
        if !next.enabled.iter().any(|item| item == id) {
            next.enabled.push(id.to_owned());
        }
    } else {
        next.enabled.retain(|item| item != id);
        ensure!(
            next.enabled != before.enabled
                || root.join("plugins").join(id).join("plugin.json").is_file(),
            "unknown plugin: {id}"
        );
    }
    if next.enabled != before.enabled {
        let bytes = serialize_plugins_config(&next)?;
        super::edit::atomic_write_checked(&root.join("plugins.json"), &bytes, || {
            ensure!(
                read_plugins_config(root)?.enabled == before.enabled,
                "plugins.json changed; try again"
            );
            Ok(())
        })?;
    }
    Ok(())
}

fn validate_env_ref(key: &str, val: &str) -> Result<()> {
    ensure!(
        !key.is_empty()
            && key
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_'),
        "invalid env key '{key}'"
    );
    let inner = val
        .strip_prefix("${ENV:")
        .or_else(|| val.strip_prefix("${ENV?:"))
        .and_then(|s| s.strip_suffix('}'));
    let valid_ref = inner.is_some_and(|name| {
        !name.is_empty() && !name.contains(['$', '{', '}']) && name.trim() == name
    });
    ensure!(
        valid_ref,
        "env['{key}'] must be a ${{ENV:VAR}} or ${{ENV?:VAR}} reference; literal secrets are refused"
    );
    Ok(())
}

fn resolve_plugin_env(specs: &BTreeMap<String, String>) -> Result<BTreeMap<String, String>> {
    let mut resolved = BTreeMap::new();
    for (k, raw) in specs {
        if let Some(var) = raw
            .strip_prefix("${ENV?:")
            .and_then(|s| s.strip_suffix('}'))
        {
            if let Ok(val) = std::env::var(var) {
                resolved.insert(k.clone(), val);
            }
        } else if let Some(var) = raw
            .strip_prefix("${ENV:")
            .and_then(|s| s.strip_suffix('}'))
        {
            let val = std::env::var(var)
                .with_context(|| format!("missing required env var '{var}' for plugin env '{k}'"))?;
            resolved.insert(k.clone(), val);
        } else {
            bail!("invalid env reference for '{k}'");
        }
    }
    Ok(resolved)
}

fn is_known_v2_event(name: &str) -> bool {
    matches!(
        name,
        "session.start"
            | "session.shutdown"
            | "before_turn"
            | "agent.settled"
            | "ui_prompt.start"
            | "ui_prompt.end"
            | "input"
            | "tool.before_call"
            | "tool.after_result"
            | "turn.before_settle"
            | "session.before_compact"
            | "session.compacted"
            | "context.transform"
            | "model.changed"
            | "effort.changed"
    )
}

fn load_manifest(
    dir_or_file: &Path,
    expected_id: Option<&str>,
    from_cli: bool,
    config: Value,
) -> Result<PluginSpec> {
    let (dir, manifest_path) = if dir_or_file.is_file() {
        let parent = dir_or_file
            .parent()
            .context("plugin manifest has no parent directory")?
            .to_path_buf();
        (parent, dir_or_file.to_path_buf())
    } else {
        (dir_or_file.to_path_buf(), dir_or_file.join("plugin.json"))
    };
    let raw_bytes = fs::read(&manifest_path)
        .with_context(|| format!("cannot read {}", manifest_path.display()))?;
    let mut raw: RawManifest = serde_json::from_slice(&raw_bytes)
        .with_context(|| format!("invalid manifest {}", manifest_path.display()))?;

    ensure!(valid(&raw.id), "invalid plugin id: {}", raw.id);
    if let Some(expected) = expected_id {
        ensure!(
            raw.id == expected,
            "plugin id '{}' does not match directory '{}'",
            raw.id,
            expected
        );
    }

    for (k, v) in &raw.env {
        validate_env_ref(k, v)?;
    }

    if let Some(ref f) = raw.output {
        ensure!(
            valid(&f.name)
                && (1..=4096).contains(&f.max_chars)
                && !f.instruction.trim().is_empty()
                && f.instruction.len() <= 2048,
            "invalid output field in plugin {}",
            raw.id
        );
    }

    let (transport, modes, startup_timeout_ms, request_timeout_ms, events, ui_caps) =
        match raw.api_version {
            1 => {
                ensure!(
                    raw.event.as_deref() == Some("turn.completed"),
                    "v1 plugin {} must declare event \"turn.completed\"",
                    raw.id
                );
                let timeout = raw
                    .timeout_ms
                    .context("v1 plugin missing timeout_ms")?;
                ensure!(
                    (1..=MAX_V1_TIMEOUT_MS).contains(&timeout),
                    "v1 plugin {} timeout_ms must be 1..={MAX_V1_TIMEOUT_MS}",
                    raw.id
                );
                ensure!(
                    raw.transport.is_none() || raw.transport.as_deref() == Some("oneshot"),
                    "v1 plugin {} only supports oneshot transport",
                    raw.id
                );
                let modes = raw.modes.unwrap_or_else(|| vec![PluginMode::Tui]);
                let mut events = BTreeSet::new();
                events.insert("turn.completed".into());
                (
                    TransportKind::Oneshot,
                    modes,
                    DEFAULT_STARTUP_TIMEOUT_MS,
                    timeout,
                    events,
                    UiCapabilities::default(),
                )
            }
            2 => {
                let transport = match raw.transport.as_deref().unwrap_or("stdio") {
                    "stdio" => TransportKind::Stdio,
                    "oneshot" => TransportKind::Oneshot,
                    other => bail!("unsupported transport '{other}' in plugin {}", raw.id),
                };
                let startup = raw.startup_timeout_ms.unwrap_or(DEFAULT_STARTUP_TIMEOUT_MS);
                let request = raw
                    .request_timeout_ms
                    .or(raw.timeout_ms)
                    .unwrap_or(DEFAULT_REQUEST_TIMEOUT_MS);
                ensure!(
                    (500..=MAX_STARTUP_TIMEOUT_MS).contains(&startup),
                    "plugin {} startup_timeout_ms must be 500..={MAX_STARTUP_TIMEOUT_MS}",
                    raw.id
                );
                ensure!(
                    (100..=MAX_REQUEST_TIMEOUT_MS).contains(&request),
                    "plugin {} request_timeout_ms must be 100..={MAX_REQUEST_TIMEOUT_MS}",
                    raw.id
                );
                let modes = raw.modes.unwrap_or_else(|| {
                    vec![PluginMode::Tui, PluginMode::Headless, PluginMode::Acp]
                });
                let caps = raw.capabilities.unwrap_or_default();
                let mut events = BTreeSet::new();
                for sub in &caps.events {
                    let name = sub.name();
                    ensure!(
                        is_known_v2_event(name),
                        "unknown event '{name}' in plugin {}",
                        raw.id
                    );
                    events.insert(name.to_owned());
                }
                if transport == TransportKind::Oneshot && events.is_empty() {
                    events.insert("agent.settled".into());
                }
                let mut ui_caps = UiCapabilities::default();
                for cap in &caps.ui {
                    match cap.as_str() {
                        "notify" => ui_caps.notify = true,
                        "status" => ui_caps.status = true,
                        "widget" | "dialog" => {}
                        other => bail!("unknown ui capability '{other}' in plugin {}", raw.id),
                    }
                }
                let _ = (
                    caps.tools,
                    caps.commands,
                    caps.session_entries,
                    caps.send_message,
                );
                (transport, modes, startup, request, events, ui_caps)
            }
            v => bail!("unsupported api_version {v} in plugin {}", raw.id),
        };

    if cfg!(windows)
        && let Some(args) = raw.windows_command.take()
    {
        raw.command = args;
    }
    let exe = raw
        .command
        .first_mut()
        .context("missing plugin executable")?;
    #[cfg(windows)]
    if let Some(suffix) = exe.strip_prefix("${USERPROFILE}/") {
        *exe = PathBuf::from(std::env::var_os("USERPROFILE").context("missing USERPROFILE")?)
            .join(suffix)
            .to_string_lossy()
            .into_owned();
    }
    ensure!(
        Path::new(exe).is_absolute(),
        "plugin {} requires absolute executable",
        raw.id
    );

    Ok(PluginSpec {
        id: raw.id,
        api_version: raw.api_version,
        transport,
        description: raw.description.unwrap_or_default(),
        modes,
        command: raw.command,
        env: raw.env,
        startup_timeout_ms,
        request_timeout_ms,
        events,
        ui_caps,
        output: raw.output,
        dir,
        from_cli,
        config,
    })
}

struct ManagedPlugin {
    spec: PluginSpec,
    state: PluginRuntimeState,
    client: Option<Arc<RpcPluginClient>>,
    logs: Arc<Mutex<LogBuffer>>,
    subscribed_events: BTreeSet<String>,
}

struct HostInner {
    plugins: Vec<ManagedPlugin>,
    active_status_keys: Arc<Mutex<BTreeSet<String>>>,
}

type SharedLogs = Arc<Mutex<LogBuffer>>;
type LogRegistryMap = BTreeMap<String, (Option<String>, SharedLogs)>;

struct BeforeTurnTarget {
    id: String,
    client: Arc<RpcPluginClient>,
    timeout: Duration,
    logs: SharedLogs,
}

/// Unified session plugin host shared between `AgentRuntime` and frontends.
pub struct PluginHost {
    root: Option<PathBuf>,
    mode: PluginMode,
    options: PluginOptions,
    ui_sink: PluginUiSink,
    /// Fast sync cache of active output trailer fields (avoids async locking during streaming).
    fields: Mutex<Vec<Field>>,
    /// Fast sync cache of snapshots for `/plugin status` and `/plugin list`.
    snapshots: Mutex<Vec<PluginSnapshot>>,
    /// Fast sync map of per-plugin log buffers + last error for `/plugin logs <id>`.
    log_registry: Mutex<LogRegistryMap>,
    /// Active plugins and v2 daemon handles.
    inner: AsyncMutex<HostInner>,
    /// Background `agent_settled` tasks drained on `shutdown_session`.
    in_flight: AsyncMutex<Vec<tokio::task::JoinHandle<()>>>,
}

impl Default for PluginHost {
    fn default() -> Self {
        Self::disabled()
    }
}

impl PluginHost {
    pub fn disabled() -> Self {
        Self::with_root(
            None,
            PluginMode::Headless,
            PluginOptions {
                extra_paths: Vec::new(),
                disabled: true,
            },
            PluginUiSink::noop(),
        )
    }

    pub fn new(mode: PluginMode, options: PluginOptions, ui_sink: PluginUiSink) -> Self {
        let root = root().ok();
        Self::with_root(root, mode, options, ui_sink)
    }

    pub fn with_root(
        root: Option<PathBuf>,
        mode: PluginMode,
        options: PluginOptions,
        ui_sink: PluginUiSink,
    ) -> Self {
        Self {
            root,
            mode,
            options,
            ui_sink,
            fields: Mutex::new(Vec::new()),
            snapshots: Mutex::new(Vec::new()),
            log_registry: Mutex::new(BTreeMap::new()),
            inner: AsyncMutex::new(HostInner {
                plugins: Vec::new(),
                active_status_keys: Arc::new(Mutex::new(BTreeSet::new())),
            }),
            in_flight: AsyncMutex::new(Vec::new()),
        }
    }

    pub fn is_disabled(&self) -> bool {
        self.options.disabled
    }

    pub fn snapshots(&self) -> Vec<PluginSnapshot> {
        self.snapshots
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    pub fn logs(&self, id: &str) -> Option<(Option<String>, Vec<String>)> {
        let guard = self.log_registry.lock().unwrap_or_else(|e| e.into_inner());
        guard.get(id).map(|(err, buf)| {
            let lines = buf
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .snapshot();
            (err.clone(), lines)
        })
    }

    fn emit_notice(&self, plugin_id: &str, level: UiNotifyLevel, message: impl Into<String>) {
        self.ui_sink.emit(PluginUiEvent::Notify {
            plugin_id: plugin_id.to_owned(),
            level,
            message: message.into(),
        });
    }

    fn sync_caches(&self, inner: &HostInner) {
        let mut fields = Vec::new();
        let mut snaps = Vec::new();
        let mut log_map = BTreeMap::new();
        for p in &inner.plugins {
            if matches!(
                p.state,
                PluginRuntimeState::Ready | PluginRuntimeState::Running
            ) && let Some(ref f) = p.spec.output
            {
                fields.push(f.clone());
            }
            let err = match &p.state {
                PluginRuntimeState::Errored(msg) => Some(msg.clone()),
                _ => None,
            };
            log_map.insert(p.spec.id.clone(), (err, Arc::clone(&p.logs)));
            snaps.push(PluginSnapshot {
                id: p.spec.id.clone(),
                api_version: p.spec.api_version,
                transport: p.spec.transport.as_str(),
                description: p.spec.description.clone(),
                from_cli: p.spec.from_cli,
                state: p.state.clone(),
                events: p.subscribed_events.iter().cloned().collect(),
            });
        }
        *self.fields.lock().unwrap_or_else(|e| e.into_inner()) = fields;
        *self.snapshots.lock().unwrap_or_else(|e| e.into_inner()) = snaps;
        *self.log_registry.lock().unwrap_or_else(|e| e.into_inner()) = log_map;
    }

    /// Load manifests with per-plugin fault isolation, initialize v2 daemons,
    /// and dispatch `event/session_start`.
    pub async fn start_session(&self, reason: &str, ctx: &SessionContext) {
        if self.options.disabled {
            return;
        }
        let mut inner = self.inner.lock().await;
        // Shutdown any prior instances first.
        shutdown_plugins_locked(&mut inner, "restart", Duration::from_millis(500), &self.ui_sink)
            .await;

        let mut loaded = Vec::new();
        let mut seen_ids = BTreeSet::new();
        let mut seen_fields = BTreeSet::new();

        // 1. Load plugins enabled in plugins.json
        if let Some(ref root) = self.root {
            match read_plugins_config(root) {
                Ok(cfg) => {
                    for id in cfg.enabled {
                        if !seen_ids.insert(id.clone()) {
                            self.emit_notice(
                                &id,
                                UiNotifyLevel::Warning,
                                format!("Duplicate plugin '{id}' skipped"),
                            );
                            continue;
                        }
                        let dir = root.join("plugins").join(&id);
                        let pcfg = cfg.config.get(&id).cloned().unwrap_or(Value::Null);
                        match load_manifest(&dir, Some(&id), false, pcfg) {
                            Ok(spec) => loaded.push(spec),
                            Err(err) => {
                                let msg = format!("{err:#}");
                                self.emit_notice(
                                    &id,
                                    UiNotifyLevel::Error,
                                    format!("Plugin {id} failed to load: {msg}"),
                                );
                                inner.plugins.push(errored_placeholder(id, false, msg));
                            }
                        }
                    }
                }
                Err(err) => {
                    self.emit_notice(
                        "plugins",
                        UiNotifyLevel::Error,
                        format!("plugins.json invalid (installed plugins skipped): {err:#}"),
                    );
                }
            }
        }

        // 2. Load CLI `--plugin <path>` entries
        for extra in &self.options.extra_paths {
            let label = extra
                .file_stem()
                .or_else(|| extra.file_name())
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_else(|| "cli-plugin".into());
            match load_manifest(extra, None, true, Value::Null) {
                Ok(spec) => {
                    if !seen_ids.insert(spec.id.clone()) {
                        self.emit_notice(
                            &spec.id,
                            UiNotifyLevel::Warning,
                            format!("Duplicate CLI plugin '{}' skipped", spec.id),
                        );
                        continue;
                    }
                    loaded.push(spec);
                }
                Err(err) => {
                    let msg = format!("{err:#}");
                    self.emit_notice(
                        &label,
                        UiNotifyLevel::Error,
                        format!("CLI plugin {} failed to load: {msg}", extra.display()),
                    );
                    inner.plugins.push(errored_placeholder(label, true, msg));
                }
            }
        }

        // 3. Filter by mode, check output field collisions, spawn v2 daemons
        for spec in loaded {
            if !spec.modes.contains(&self.mode) {
                continue;
            }
            if let Some(ref f) = spec.output
                && !seen_fields.insert(f.name.clone())
            {
                let msg = format!("duplicate output field '{}'", f.name);
                self.emit_notice(
                    &spec.id,
                    UiNotifyLevel::Error,
                    format!("Plugin {} disabled: {msg}", spec.id),
                );
                let logs = Arc::new(Mutex::new(LogBuffer::default()));
                if let Ok(mut g) = logs.lock() {
                    g.push(format!("[host] {msg}"));
                }
                inner.plugins.push(ManagedPlugin {
                    subscribed_events: spec.events.clone(),
                    spec,
                    state: PluginRuntimeState::Errored(msg),
                    client: None,
                    logs,
                });
                continue;
            }

            let logs = Arc::new(Mutex::new(LogBuffer::default()));
            match spec.transport {
                TransportKind::Oneshot => {
                    let events = spec.events.clone();
                    inner.plugins.push(ManagedPlugin {
                        spec,
                        state: PluginRuntimeState::Ready,
                        client: None,
                        logs,
                        subscribed_events: events,
                    });
                }
                TransportKind::Stdio => {
                    let env_resolved = match resolve_plugin_env(&spec.env) {
                        Ok(env) => env,
                        Err(err) => {
                            let msg = format!("{err:#}");
                            if let Ok(mut g) = logs.lock() {
                                g.push(format!("[host] {msg}"));
                            }
                            self.emit_notice(
                                &spec.id,
                                UiNotifyLevel::Error,
                                format!("Plugin {} failed to start: {msg}", spec.id),
                            );
                            inner.plugins.push(ManagedPlugin {
                                subscribed_events: spec.events.clone(),
                                spec,
                                state: PluginRuntimeState::Errored(msg),
                                client: None,
                                logs,
                            });
                            continue;
                        }
                    };
                    let sink = self.ui_sink.clone();
                    let client = match RpcPluginClient::spawn(rpc::SpawnConfig {
                        plugin_id: spec.id.clone(),
                        command: &spec.command,
                        dir: &spec.dir,
                        env_overrides: &env_resolved,
                        ui_caps: spec.ui_caps,
                        ui_sink: sink,
                        status_keys: Arc::clone(&inner.active_status_keys),
                        logs: Arc::clone(&logs),
                    }) {
                        Ok(c) => Arc::new(c),
                        Err(err) => {
                            let msg = format!("{err:#}");
                            if let Ok(mut g) = logs.lock() {
                                g.push(format!("[host] {msg}"));
                            }
                            self.emit_notice(
                                &spec.id,
                                UiNotifyLevel::Error,
                                format!("Plugin {} failed to spawn: {msg}", spec.id),
                            );
                            inner.plugins.push(ManagedPlugin {
                                subscribed_events: spec.events.clone(),
                                spec,
                                state: PluginRuntimeState::Errored(msg),
                                client: None,
                                logs,
                            });
                            continue;
                        }
                    };

                    let init_params = json!({
                        "api_version": 2,
                        "host": {
                            "name": "gap-harness",
                            "version": env!("CARGO_PKG_VERSION"),
                        },
                        "plugin_id": spec.id,
                        "mode": self.mode.as_str(),
                        "has_ui": self.mode.has_ui(),
                        "cwd": ctx.cwd.display().to_string(),
                        "session_id": ctx.session_id,
                        "session_file": ctx.session_file.display().to_string(),
                        "config": spec.config,
                    });
                    let timeout = Duration::from_millis(spec.startup_timeout_ms);
                    match client.call("initialize", init_params, timeout).await {
                        Ok(res) => {
                            let ok = res.get("ok").and_then(Value::as_bool).unwrap_or(true);
                            if !ok {
                                let msg = res
                                    .get("error")
                                    .and_then(Value::as_str)
                                    .unwrap_or("plugin rejected initialize")
                                    .to_owned();
                                client.shutdown(Duration::from_millis(300)).await;
                                self.emit_notice(
                                    &spec.id,
                                    UiNotifyLevel::Error,
                                    format!("Plugin {} rejected init: {msg}", spec.id),
                                );
                                inner.plugins.push(ManagedPlugin {
                                    subscribed_events: spec.events.clone(),
                                    spec,
                                    state: PluginRuntimeState::Errored(msg),
                                    client: None,
                                    logs,
                                });
                                continue;
                            }
                            let mut subscribed = spec.events.clone();
                            if let Some(arr) = res.get("events").and_then(Value::as_array) {
                                let requested: BTreeSet<String> = arr
                                    .iter()
                                    .filter_map(Value::as_str)
                                    .map(ToOwned::to_owned)
                                    .collect();
                                // Narrow to events declared in manifest.
                                subscribed = subscribed
                                    .intersection(&requested)
                                    .cloned()
                                    .collect();
                            }
                            let mut managed = ManagedPlugin {
                                spec,
                                state: PluginRuntimeState::Running,
                                client: Some(client),
                                logs,
                                subscribed_events: subscribed,
                            };
                            if managed.subscribed_events.contains("session.start") {
                                let params = json!({
                                    "reason": reason,
                                    "cwd": ctx.cwd.display().to_string(),
                                    "session_id": ctx.session_id,
                                    "session_file": ctx.session_file.display().to_string(),
                                    "mode": self.mode.as_str(),
                                    "model": ctx.model,
                                    "provider": ctx.provider,
                                });
                                let req_timeout =
                                    Duration::from_millis(managed.spec.request_timeout_ms);
                                if let Some(ref c) = managed.client
                                    && let Err(err) =
                                        c.call("event/session_start", params, req_timeout).await
                                {
                                    let msg = format!("session_start failed: {err:#}");
                                    if let Ok(mut g) = managed.logs.lock() {
                                        g.push(format!("[host] {msg}"));
                                    }
                                    self.emit_notice(
                                        &managed.spec.id,
                                        UiNotifyLevel::Warning,
                                        format!("Plugin {}: {msg}", managed.spec.id),
                                    );
                                    if !c.is_alive() {
                                        managed.state = PluginRuntimeState::Errored(msg);
                                        managed.client = None;
                                    }
                                }
                            }
                            inner.plugins.push(managed);
                        }
                        Err(err) => {
                            let msg = format!("initialize failed: {err:#}");
                            if let Ok(mut g) = logs.lock() {
                                g.push(format!("[host] {msg}"));
                            }
                            client.shutdown(Duration::from_millis(300)).await;
                            self.emit_notice(
                                &spec.id,
                                UiNotifyLevel::Error,
                                format!("Plugin {} init failed: {msg}", spec.id),
                            );
                            inner.plugins.push(ManagedPlugin {
                                subscribed_events: spec.events.clone(),
                                spec,
                                state: PluginRuntimeState::Errored(msg),
                                client: None,
                                logs,
                            });
                        }
                    }
                }
            }
        }
        self.sync_caches(&inner);
    }

    /// Gracefully shut down current plugins, reload manifests, and start fresh.
    pub async fn reload(&self, ctx: &SessionContext) -> Vec<PluginSnapshot> {
        self.shutdown_session("reload", Duration::from_millis(1_000))
            .await;
        self.start_session("reload", ctx).await;
        self.snapshots()
    }

    /// Drain in-flight settled hooks, emit `event/session_shutdown`, and stop daemons.
    pub async fn shutdown_session(&self, reason: &str, drain_timeout: Duration) {
        // 1. Drain any background `agent_settled` dispatches within budget.
        let handles: Vec<_> = {
            let mut guard = self.in_flight.lock().await;
            std::mem::take(&mut *guard)
        };
        if !handles.is_empty() && !drain_timeout.is_zero() {
            let _ = tokio::time::timeout(drain_timeout, async move {
                for h in handles {
                    let _ = h.await;
                }
            })
            .await;
        }
        // 2. Shut down all managed plugins.
        let mut inner = self.inner.lock().await;
        shutdown_plugins_locked(&mut inner, reason, drain_timeout, &self.ui_sink).await;
        self.sync_caches(&inner);
    }

    /// Dispatch `event/before_turn` to subscribed v2 plugins and collect structured additions.
    pub async fn on_before_turn(
        &self,
        turn_id: uuid::Uuid,
        ctx: &SessionContext,
        prompt: &str,
    ) -> TurnAdditions {
        let mut additions = TurnAdditions::default();
        if self.options.disabled {
            return additions;
        }
        let targets: Vec<BeforeTurnTarget> = {
            let inner = self.inner.lock().await;
            inner
                .plugins
                .iter()
                .filter(|p| p.subscribed_events.contains("before_turn"))
                .filter_map(|p| {
                    p.client.as_ref().map(|c| BeforeTurnTarget {
                        id: p.spec.id.clone(),
                        client: Arc::clone(c),
                        timeout: Duration::from_millis(p.spec.request_timeout_ms),
                        logs: Arc::clone(&p.logs),
                    })
                })
                .collect()
        };
        if targets.is_empty() {
            return additions;
        }

        let params = json!({
            "turn_id": turn_id.to_string(),
            "session_id": ctx.session_id,
            "cwd": ctx.cwd.display().to_string(),
            "model": ctx.model,
            "provider": ctx.provider,
            "prompt": prompt,
        });

        let mut dead = Vec::new();
        for BeforeTurnTarget {
            id,
            client,
            timeout,
            logs,
        } in targets
        {
            match client.call("event/before_turn", params.clone(), timeout).await {
                Ok(val) => {
                    if let Some(sections) = val.get("prompt_sections").and_then(Value::as_array) {
                        let mut bytes_used = 0usize;
                        for item in sections {
                            let Some(tag) = item.get("tag").and_then(Value::as_str) else {
                                continue;
                            };
                            let Some(content) = item.get("content").and_then(Value::as_str) else {
                                continue;
                            };
                            let content = content.trim();
                            if !valid_tag(tag) || content.is_empty() {
                                continue;
                            }
                            if bytes_used + content.len() > MAX_PROMPT_SECTION_BYTES {
                                break;
                            }
                            bytes_used += content.len();
                            additions.prompt_sections.push(PromptSection {
                                plugin_id: id.clone(),
                                tag: tag.to_owned(),
                                content: content.to_owned(),
                            });
                        }
                    }
                    if let Some(msg) = val
                        .get("message")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                    {
                        let clipped = clip_bytes(msg, MAX_TURN_MESSAGE_BYTES);
                        additions.messages.push(clipped);
                    }
                }
                Err(err) => {
                    let msg = format!("before_turn failed: {err:#}");
                    if let Ok(mut g) = logs.lock() {
                        g.push(format!("[host] {msg}"));
                    }
                    self.emit_notice(
                        &id,
                        UiNotifyLevel::Warning,
                        format!("Plugin {id}: {msg}"),
                    );
                    if !client.is_alive() {
                        dead.push((id, msg));
                    }
                }
            }
        }
        if !dead.is_empty() {
            self.mark_dead(dead).await;
        }
        additions
    }

    /// Spawn `agent_settled` dispatch in the background (non-blocking for TUI) while
    /// tracking the handle so `shutdown_session` can drain it cleanly.
    pub fn dispatch_settled_background(self: &Arc<Self>, event: SettledEvent) {
        if self.options.disabled {
            return;
        }
        let host = Arc::clone(self);
        let handle = tokio::spawn(async move {
            host.dispatch_settled(event).await;
        });
        let host_track = Arc::clone(self);
        tokio::spawn(async move {
            let mut guard = host_track.in_flight.lock().await;
            guard.retain(|h| !h.is_finished());
            guard.push(handle);
        });
    }

    /// Dispatch `agent_settled` (and v1 `turn.completed`) in enablement order.
    pub async fn dispatch_settled(&self, event: SettledEvent) {
        if self.options.disabled {
            return;
        }
        enum Action {
            V1(PluginSpec, Arc<Mutex<LogBuffer>>),
            V2Oneshot(PluginSpec, Arc<Mutex<LogBuffer>>),
            V2Rpc(
                PluginSpec,
                Arc<RpcPluginClient>,
                Arc<Mutex<LogBuffer>>,
            ),
        }
        let actions: Vec<Action> = {
            let inner = self.inner.lock().await;
            inner
                .plugins
                .iter()
                .filter_map(|p| match p.spec.transport {
                    TransportKind::Oneshot if p.spec.api_version == 1 => {
                        matches!(p.state, PluginRuntimeState::Ready)
                            .then(|| Action::V1(p.spec.clone(), Arc::clone(&p.logs)))
                    }
                    TransportKind::Oneshot => {
                        (matches!(p.state, PluginRuntimeState::Ready)
                            && p.subscribed_events.contains("agent.settled"))
                        .then(|| Action::V2Oneshot(p.spec.clone(), Arc::clone(&p.logs)))
                    }
                    TransportKind::Stdio => {
                        if !p.subscribed_events.contains("agent.settled") {
                            return None;
                        }
                        p.client.as_ref().map(|c| {
                            Action::V2Rpc(p.spec.clone(), Arc::clone(c), Arc::clone(&p.logs))
                        })
                    }
                })
                .collect()
        };

        let mut dead = Vec::new();
        for action in actions {
            match action {
                Action::V1(spec, logs) => {
                    if event.status != RunStatus::Completed {
                        continue;
                    }
                    let mut output = Outputs::new();
                    if let Some(ref field) = spec.output {
                        let Some(value) = event.outputs.get(&field.name) else {
                            continue;
                        };
                        output.insert(field.name.clone(), value.clone());
                    }
                    let payload = json!({
                        "api_version": 1,
                        "event": "turn.completed",
                        "turn_id": event.turn_id.to_string(),
                        "output": output,
                    });
                    let timeout = Duration::from_millis(spec.request_timeout_ms);
                    match tokio::time::timeout(
                        timeout,
                        invoke_oneshot(&spec, payload.to_string(), &logs),
                    )
                    .await
                    {
                        Ok(Ok(())) => {}
                        Ok(Err(err)) => {
                            if let Ok(mut g) = logs.lock() {
                                g.push(format!("[host] delivery failed: {err:#}"));
                            }
                            self.emit_notice(
                                &spec.id,
                                UiNotifyLevel::Warning,
                                format!("Plugin {}: delivery not confirmed", spec.id),
                            );
                        }
                        Err(_) => {
                            if let Ok(mut g) = logs.lock() {
                                g.push(format!(
                                    "[host] timed out after {}ms",
                                    spec.request_timeout_ms
                                ));
                            }
                            self.emit_notice(
                                &spec.id,
                                UiNotifyLevel::Warning,
                                format!("Plugin {} timed out", spec.id),
                            );
                        }
                    }
                }
                Action::V2Oneshot(spec, logs) => {
                    let mut output = Outputs::new();
                    if let Some(ref field) = spec.output
                        && let Some(value) = event.outputs.get(&field.name)
                    {
                        output.insert(field.name.clone(), value.clone());
                    }
                    let payload = json!({
                        "api_version": 2,
                        "event": "agent.settled",
                        "turn_id": event.turn_id.to_string(),
                        "session_id": event.session_id,
                        "status": run_status_str(event.status),
                        "aborted": event.status == RunStatus::Cancelled,
                        "final_text": event.final_text,
                        "outputs": output,
                    });
                    let timeout = Duration::from_millis(spec.request_timeout_ms);
                    match tokio::time::timeout(
                        timeout,
                        invoke_oneshot(&spec, payload.to_string(), &logs),
                    )
                    .await
                    {
                        Ok(Ok(())) => {}
                        Ok(Err(err)) => {
                            if let Ok(mut g) = logs.lock() {
                                g.push(format!("[host] agent.settled failed: {err:#}"));
                            }
                            self.emit_notice(
                                &spec.id,
                                UiNotifyLevel::Warning,
                                format!("Plugin {}: delivery not confirmed", spec.id),
                            );
                        }
                        Err(_) => {
                            if let Ok(mut g) = logs.lock() {
                                g.push(format!(
                                    "[host] timed out after {}ms",
                                    spec.request_timeout_ms
                                ));
                            }
                            self.emit_notice(
                                &spec.id,
                                UiNotifyLevel::Warning,
                                format!("Plugin {} timed out", spec.id),
                            );
                        }
                    }
                }
                Action::V2Rpc(spec, client, logs) => {
                    let mut output = Outputs::new();
                    if let Some(ref field) = spec.output
                        && let Some(value) = event.outputs.get(&field.name)
                    {
                        output.insert(field.name.clone(), value.clone());
                    }
                    let params = json!({
                        "turn_id": event.turn_id.to_string(),
                        "session_id": event.session_id,
                        "status": run_status_str(event.status),
                        "aborted": event.status == RunStatus::Cancelled,
                        "final_text": event.final_text,
                        "outputs": output,
                    });
                    let timeout = Duration::from_millis(spec.request_timeout_ms);
                    if let Err(err) = client.call("event/agent_settled", params, timeout).await {
                        let msg = format!("agent.settled failed: {err:#}");
                        if let Ok(mut g) = logs.lock() {
                            g.push(format!("[host] {msg}"));
                        }
                        self.emit_notice(
                            &spec.id,
                            UiNotifyLevel::Warning,
                            format!("Plugin {}: {msg}", spec.id),
                        );
                        if !client.is_alive() {
                            dead.push((spec.id, msg));
                        }
                    }
                }
            }
        }
        if !dead.is_empty() {
            self.mark_dead(dead).await;
        }
    }

    /// Best-effort notification when the UI enters a blocking user prompt/picker.
    pub fn notify_ui_prompt_start(self: &Arc<Self>, kind: &str, title: &str) {
        if self.options.disabled {
            return;
        }
        let host = Arc::clone(self);
        let kind = kind.to_owned();
        let title = title.to_owned();
        tokio::spawn(async move {
            let inner = host.inner.lock().await;
            let params = json!({ "kind": kind, "title": title });
            for p in &inner.plugins {
                if p.subscribed_events.contains("ui_prompt.start")
                    && let Some(ref client) = p.client
                {
                    let _ = client.notify("event/ui_prompt_start", params.clone());
                }
            }
        });
    }

    /// Best-effort notification when the UI leaves a blocking user prompt/picker.
    pub fn notify_ui_prompt_end(self: &Arc<Self>) {
        if self.options.disabled {
            return;
        }
        let host = Arc::clone(self);
        tokio::spawn(async move {
            let inner = host.inner.lock().await;
            for p in &inner.plugins {
                if p.subscribed_events.contains("ui_prompt.end")
                    && let Some(ref client) = p.client
                {
                    let _ = client.notify("event/ui_prompt_end", json!({}));
                }
            }
        });
    }

    async fn mark_dead(&self, dead: Vec<(String, String)>) {
        let mut inner = self.inner.lock().await;
        for (id, reason) in dead {
            if let Some(p) = inner.plugins.iter_mut().find(|p| p.spec.id == id) {
                p.state = PluginRuntimeState::Errored(reason);
                p.client = None;
            }
            clear_status_keys_for(&inner.active_status_keys, &id, &self.ui_sink);
        }
        self.sync_caches(&inner);
    }

    pub fn append_prompt(&self, base: &mut String) {
        let fields = self.fields.lock().unwrap_or_else(|e| e.into_inner());
        for f in fields.iter() {
            base.push_str(&format!(
                "\nOptional final trailer (separate last line, max {} chars): <gap-{}>{}</gap-{}>",
                f.max_chars, f.name, f.instruction, f.name
            ));
        }
    }

    pub fn extract(&self, text: &mut String) -> Outputs {
        let fields = self.fields.lock().unwrap_or_else(|e| e.into_inner());
        extract_with_fields(&fields, text)
    }

    pub fn filter(&self) -> Filter {
        let fields: Vec<String> = self
            .fields
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .map(|f| f.name.clone())
            .collect();
        Filter {
            fields,
            pending: String::new(),
        }
    }
}

fn extract_with_fields(fields: &[Field], text: &mut String) -> Outputs {
    let mut out = Outputs::new();
    if fields.is_empty() {
        return out;
    }
    while let Some((body, line)) = text.trim_end().rsplit_once("\n<gap-") {
        let Some((name, rest)) = line.split_once('>') else {
            break;
        };
        let Some(field) = fields.iter().find(|f| f.name == name) else {
            break;
        };
        let Some(value) = rest.strip_suffix(&format!("</gap-{name}>")) else {
            break;
        };
        if value.contains(['\n', '\r', '<']) {
            break;
        }
        let value = value.trim();
        if !value.is_empty() && value.chars().count() <= field.max_chars {
            out.entry(name.to_owned())
                .or_insert_with(|| value.to_owned());
        }
        text.truncate(body.len());
    }
    out
}

async fn shutdown_plugins_locked(
    inner: &mut HostInner,
    reason: &str,
    timeout: Duration,
    ui_sink: &PluginUiSink,
) {
    let params = json!({ "reason": reason });
    for p in &mut inner.plugins {
        if let Some(client) = p.client.take() {
            if p.subscribed_events.contains("session.shutdown") && !timeout.is_zero() {
                let budget = timeout.min(Duration::from_millis(1_000));
                let _ = client.call("event/session_shutdown", params.clone(), budget).await;
            }
            client.shutdown(timeout.min(Duration::from_millis(500))).await;
        }
        clear_status_keys_for(&inner.active_status_keys, &p.spec.id, ui_sink);
        if !matches!(p.state, PluginRuntimeState::Errored(_)) {
            p.state = PluginRuntimeState::Stopped;
        }
    }
    inner.plugins.clear();
    if let Ok(mut keys) = inner.active_status_keys.lock() {
        keys.clear();
    }
}

fn clear_status_keys_for(
    active_keys: &Arc<Mutex<BTreeSet<String>>>,
    plugin_id: &str,
    ui_sink: &PluginUiSink,
) {
    let prefix = format!("{plugin_id}:");
    let removed: Vec<String> = if let Ok(mut keys) = active_keys.lock() {
        let matching: Vec<String> = keys
            .iter()
            .filter(|k| k.starts_with(&prefix))
            .cloned()
            .collect();
        for k in &matching {
            keys.remove(k);
        }
        matching
    } else {
        Vec::new()
    };
    for key in removed {
        ui_sink.emit(PluginUiEvent::Status {
            plugin_id: plugin_id.to_owned(),
            key,
            text: None,
        });
    }
}

fn errored_placeholder(id: String, from_cli: bool, msg: String) -> ManagedPlugin {
    let logs = Arc::new(Mutex::new(LogBuffer::default()));
    if let Ok(mut g) = logs.lock() {
        g.push(format!("[host] {msg}"));
    }
    ManagedPlugin {
        spec: PluginSpec {
            id,
            api_version: 0,
            transport: TransportKind::Oneshot,
            description: String::new(),
            modes: Vec::new(),
            command: Vec::new(),
            env: BTreeMap::new(),
            startup_timeout_ms: DEFAULT_STARTUP_TIMEOUT_MS,
            request_timeout_ms: DEFAULT_REQUEST_TIMEOUT_MS,
            events: BTreeSet::new(),
            ui_caps: UiCapabilities::default(),
            output: None,
            dir: PathBuf::new(),
            from_cli,
            config: Value::Null,
        },
        state: PluginRuntimeState::Errored(msg),
        client: None,
        logs,
        subscribed_events: BTreeSet::new(),
    }
}

fn run_status_str(status: RunStatus) -> &'static str {
    match status {
        RunStatus::Running => "running",
        RunStatus::Completed => "completed",
        RunStatus::Cancelled => "cancelled",
        RunStatus::Interrupted => "interrupted",
        RunStatus::Failed => "failed",
        RunStatus::BudgetExhausted => "budget_exhausted",
    }
}

fn clip_bytes(s: &str, max_bytes: usize) -> String {
    if s.len() <= max_bytes {
        return s.to_owned();
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…", &s[..end])
}

async fn invoke_oneshot(
    spec: &PluginSpec,
    payload: String,
    logs: &Arc<Mutex<LogBuffer>>,
) -> Result<()> {
    let env_overrides = resolve_plugin_env(&spec.env)?;
    let mut cmd = Command::new(&spec.command[0]);
    super::secrets::strip(cmd.as_std_mut());
    for (k, v) in env_overrides {
        cmd.env(k, v);
    }
    #[cfg(windows)]
    cmd.creation_flags(0x08000000);
    let mut child = cmd
        .args(&spec.command[1..])
        .current_dir(&spec.dir)
        .kill_on_drop(true)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    if let Some(mut stdin) = child.stdin.take() {
        stdin.write_all(payload.as_bytes()).await?;
        let _ = stdin.shutdown().await;
    }
    let mut reply = Vec::new();
    if let Some(stdout) = child.stdout.take() {
        stdout
            .take((MAX_V1_REPLY_BYTES + 1) as u64)
            .read_to_end(&mut reply)
            .await?;
    }
    let mut err_bytes = Vec::new();
    if let Some(stderr) = child.stderr.take() {
        let _ = stderr.take(16_384).read_to_end(&mut err_bytes).await;
    }
    if !err_bytes.is_empty()
        && let Ok(mut guard) = logs.lock()
    {
        for line in String::from_utf8_lossy(&err_bytes).lines() {
            guard.push(line.to_owned());
        }
    }
    ensure!(
        reply.len() <= MAX_V1_REPLY_BYTES && child.wait().await?.success(),
        "plugin failed"
    );
    let receipt: Value = serde_json::from_slice(&reply)?;
    ensure!(receipt["ok"] == true, "plugin rejected event");
    Ok(())
}

/// Streaming trailer filter: delays ONLY suffix lines that could still be stripped
/// by `extract()`. Non-trailer lines (including mid-response mentions of `<gap-...>`
/// followed by body text) flush immediately without stalling the live stream.
pub struct Filter {
    fields: Vec<String>,
    pending: String,
}

impl Filter {
    pub fn push(&mut self, delta: String) -> String {
        if self.fields.is_empty() || (self.pending.is_empty() && !delta.contains('\n')) {
            return delta;
        }
        self.pending.push_str(&delta);
        let keep_from = self.buffered_suffix_start();
        if keep_from == 0 {
            String::new()
        } else if keep_from >= self.pending.len() {
            std::mem::take(&mut self.pending)
        } else {
            self.pending.drain(..keep_from).collect()
        }
    }

    pub fn finish(mut self, host: &PluginHost) -> String {
        host.extract(&mut self.pending);
        self.pending
    }

    /// Find the earliest byte index in `self.pending` that could still be part of
    /// a contiguous trailing `<gap-...>` block (plus trailing whitespace) stripped
    /// by `extract()`. Returns `self.pending.len()` if nothing needs buffering.
    fn buffered_suffix_start(&self) -> usize {
        let s = self.pending.as_str();
        let Some(last_nl) = s.rfind('\n') else {
            return s.len();
        };
        let last_line = &s[last_nl + 1..];
        if !is_possible_trailer_tail(last_line, &self.fields) {
            return s.len();
        }
        let mut keep_from = last_nl;
        let mut cursor = last_nl;
        while let Some(prev_nl) = s[..cursor].rfind('\n') {
            let line = &s[prev_nl + 1..cursor];
            if line.trim().is_empty() || is_complete_trailer_line(line, &self.fields) {
                keep_from = prev_nl;
                cursor = prev_nl;
            } else {
                break;
            }
        }
        keep_from
    }
}

fn is_complete_trailer_line(line: &str, fields: &[String]) -> bool {
    let trimmed = line.trim_end();
    let Some(rest) = trimmed.strip_prefix("<gap-") else {
        return false;
    };
    let Some((name, after_gt)) = rest.split_once('>') else {
        return false;
    };
    if !fields.iter().any(|f| f == name) {
        return false;
    }
    let Some(value) = after_gt.strip_suffix(&format!("</gap-{name}>")) else {
        return false;
    };
    !value.contains(['\n', '\r', '<'])
}

fn is_possible_trailer_tail(line: &str, fields: &[String]) -> bool {
    if line.is_empty() || line.chars().all(char::is_whitespace) {
        return true;
    }
    if "<gap-".starts_with(line) {
        return true;
    }
    let Some(rest) = line.strip_prefix("<gap-") else {
        return false;
    };
    let Some((name, after_gt)) = rest.split_once('>') else {
        return fields.iter().any(|f| f.starts_with(rest));
    };
    if !fields.iter().any(|f| f == name) {
        return false;
    }
    if let Some(lt) = after_gt.find('<') {
        if after_gt[..lt].contains('\r') {
            return false;
        }
        let tail = &after_gt[lt..];
        let close = format!("</gap-{name}>");
        if close.starts_with(tail) {
            return true;
        }
        tail.strip_prefix(&close)
            .is_some_and(|after_close| after_close.trim().is_empty())
    } else {
        !after_gt.contains('\r')
    }
}

#[cfg(test)]
mod tests;
