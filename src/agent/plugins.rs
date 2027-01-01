//! Opt-in user plugin host supporting both v1 one-shot hooks and v2 long-lived
//! stdio JSON-RPC 2.0 plugins across TUI, Headless, and ACP modes.
mod rpc;

use self::rpc::{LogBuffer, RpcPluginClient};
use crate::agent::session::{RunStatus, SessionEntry, SessionPayload};
use crate::agent::tool::{Tool, ToolTier};
use crate::agent::tools::ToolOutput;
use crate::provider::types::{ChatMessage, ToolSpec};
use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    io::Write as _,
    path::{Path, PathBuf},
    process::Stdio,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    process::Command,
    sync::{Mutex as AsyncMutex, oneshot, watch},
};

pub type Outputs = BTreeMap<String, String>;

const MAX_PROMPT_SECTION_BYTES: usize = 8_192;
const MAX_TURN_MESSAGE_BYTES: usize = 8_192;
const MAX_V1_REPLY_BYTES: usize = 8_192;
const MAX_TOOL_OUTPUT_BYTES: usize = 64 * 1024;
const MAX_COMPACT_SUMMARY_BYTES: usize = 64 * 1024;
const MAX_PENDING_NEXT_TURN: usize = 16;
pub const MAX_PLUGIN_CONTINUATIONS: u8 = 3;
const DEFAULT_STARTUP_TIMEOUT_MS: u64 = 5_000;
const DEFAULT_REQUEST_TIMEOUT_MS: u64 = 10_000;
const MAX_REQUEST_TIMEOUT_MS: u64 = 300_000;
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
pub enum PluginDialogKind {
    Confirm {
        message: String,
    },
    Select {
        items: Vec<String>,
    },
    Input {
        placeholder: String,
        initial: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PluginDialogResponse {
    Confirmed(bool),
    Selected { index: usize, value: String },
    Text(String),
    Cancelled,
}

#[derive(Clone)]
pub struct PluginDialogRequest {
    pub plugin_id: String,
    pub title: String,
    pub kind: PluginDialogKind,
    pub timeout_ms: Option<u64>,
    pub(super) reply: Arc<Mutex<Option<oneshot::Sender<PluginDialogResponse>>>>,
}

impl PluginDialogRequest {
    pub fn respond(&self, response: PluginDialogResponse) {
        if let Some(tx) = self.reply.lock().unwrap_or_else(|e| e.into_inner()).take() {
            let _ = tx.send(response);
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeliveryMode {
    Steer,
    FollowUp,
    NextTurn,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PluginSendMessage {
    pub plugin_id: String,
    pub content: String,
    pub deliver_as: DeliveryMode,
    pub trigger_turn: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct StoredPluginEntry {
    pub id: String,
    pub timestamp: String,
    pub plugin_id: String,
    pub kind: String,
    pub data: Value,
}

#[derive(Default)]
pub(super) struct PluginEntryStore {
    journal: Mutex<PluginJournal>,
    next_turn: Mutex<Vec<String>>,
}

#[derive(Default)]
struct PluginJournal {
    entries: Vec<StoredPluginEntry>,
    committed: usize,
}

impl PluginEntryStore {
    pub(super) fn hydrate(&self, session_entries: &[SessionEntry]) {
        let mut loaded = Vec::new();
        for e in session_entries {
            if let SessionPayload::PluginEntry {
                plugin_entry_id,
                plugin_timestamp,
                plugin_id,
                kind,
                data,
            } = &e.payload
            {
                loaded.push(StoredPluginEntry {
                    id: plugin_entry_id.as_ref().unwrap_or(&e.id).clone(),
                    timestamp: plugin_timestamp.as_ref().unwrap_or(&e.timestamp).clone(),
                    plugin_id: plugin_id.clone(),
                    kind: kind.clone(),
                    data: data.clone(),
                });
            }
        }
        *self.journal.lock().unwrap_or_else(|e| e.into_inner()) = PluginJournal {
            committed: loaded.len(),
            entries: loaded,
        };
        // Hydration starts a session; a same-session plugin reload skips this step.
        self.take_next_turn();
    }

    pub(super) fn append(&self, plugin_id: String, kind: String, data: Value) -> StoredPluginEntry {
        let entry = StoredPluginEntry {
            id: uuid::Uuid::now_v7().to_string(),
            timestamp: chrono::Utc::now().to_rfc3339(),
            plugin_id,
            kind,
            data,
        };
        self.journal
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .entries
            .push(entry.clone());
        entry
    }

    pub(super) fn query(
        &self,
        plugin_id: &str,
        kind: Option<&str>,
        limit: usize,
    ) -> Vec<StoredPluginEntry> {
        let guard = self.journal.lock().unwrap_or_else(|e| e.into_inner());
        let matching: Vec<StoredPluginEntry> = guard
            .entries
            .iter()
            .filter(|e| e.plugin_id == plugin_id && kind.is_none_or(|k| e.kind == k))
            .cloned()
            .collect();
        let skip = matching.len().saturating_sub(limit);
        matching.into_iter().skip(skip).collect()
    }

    fn persist(
        &self,
        session: &mut super::session::SessionStore,
        mut batch: Vec<SessionPayload>,
    ) -> Result<()> {
        let mut journal = self.journal.lock().unwrap_or_else(|e| e.into_inner());
        if journal.committed == journal.entries.len() {
            drop(journal);
            return session.append_all(batch);
        }
        batch.extend(journal.entries[journal.committed..].iter().map(|entry| {
            SessionPayload::PluginEntry {
                plugin_entry_id: Some(entry.id.clone()),
                plugin_timestamp: Some(entry.timestamp.clone()),
                plugin_id: entry.plugin_id.clone(),
                kind: entry.kind.clone(),
                data: entry.data.clone(),
            }
        }));
        // Only acknowledge the pending prefix after the entire batch is durable.
        session.append_all(batch)?;
        journal.committed = journal.entries.len();
        Ok(())
    }

    pub(super) fn push_next_turn(&self, content: String) {
        let mut guard = self.next_turn.lock().unwrap_or_else(|e| e.into_inner());
        if guard.len() >= MAX_PENDING_NEXT_TURN {
            guard.remove(0);
        }
        guard.push(content);
    }

    pub(super) fn take_next_turn(&self) -> Vec<String> {
        std::mem::take(&mut *self.next_turn.lock().unwrap_or_else(|e| e.into_inner()))
    }
}

#[derive(Clone)]
pub enum PluginUiEvent {
    Notify {
        plugin_id: String,
        level: UiNotifyLevel,
        message: String,
    },
    Status {
        key: String,
        text: Option<String>,
    },
    Widget {
        key: String,
        lines: Option<Vec<String>>,
    },
    Dialog(PluginDialogRequest),
    CommandsChanged(Vec<PluginCommandDef>),
    SendMessage(PluginSendMessage),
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
        Self(Arc::new(|ev| {
            if let PluginUiEvent::Dialog(req) = ev {
                req.respond(PluginDialogResponse::Cancelled);
            }
        }))
    }

    pub fn stderr() -> Self {
        Self(Arc::new(|ev| match ev {
            PluginUiEvent::Notify {
                plugin_id,
                level,
                message,
            } => {
                let tag = match level {
                    UiNotifyLevel::Info => "info",
                    UiNotifyLevel::Warning => "warn",
                    UiNotifyLevel::Error => "error",
                };
                let _ = writeln!(std::io::stderr(), "[plugin:{plugin_id}:{tag}] {message}");
            }
            PluginUiEvent::Dialog(req) => req.respond(PluginDialogResponse::Cancelled),
            _ => {}
        }))
    }

    pub fn from_fn(f: impl Fn(PluginUiEvent) + Send + Sync + 'static) -> Self {
        Self(Arc::new(f))
    }

    pub fn emit(&self, event: PluginUiEvent) {
        (self.0)(event);
    }
}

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
pub enum InputOutcome {
    Continue(String),
    Handled,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ToolBeforeCallOutcome {
    Allow { input: Value },
    Block { reason: String, terminate: bool },
}

pub struct PluginToolOutcome {
    pub output: ToolOutput,
    pub terminate: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CommandOutcome {
    pub notice: Option<String>,
    pub prompt: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SettleDecision {
    pub continue_turn: bool,
    pub message: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CompactBeforeOutcome {
    Default,
    Cancel { reason: String },
    CustomSummary { plugin_id: String, summary: String },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PluginToolDef {
    pub plugin_id: String,
    pub name: String,
    pub description: String,
    pub parameters: Value,
    pub tier: ToolTier,
    pub prompt_snippet: String,
    pub prompt_guidelines: Vec<String>,
    pub sequential: bool,
}

impl PluginToolDef {
    pub fn to_tool_spec(&self) -> ToolSpec {
        ToolSpec {
            name: self.name.clone(),
            description: self.description.clone(),
            parameters: self.parameters.clone(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PluginSubcommandDef {
    pub name: String,
    pub description: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PluginCommandDef {
    pub plugin_id: String,
    pub original_name: String,
    /// Invocable slash command including leading `/`, unique across built-ins and plugins.
    pub invoked_name: String,
    pub description: String,
    pub usage: String,
    pub takes_arg: bool,
    pub requires_arg: bool,
    pub subcommands: Vec<PluginSubcommandDef>,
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
    pub tools: Vec<String>,
    pub commands: Vec<String>,
}

#[derive(Debug, Clone, Copy, Default)]
pub(super) struct UiCapabilities {
    pub notify: bool,
    pub status: bool,
    pub widget: bool,
    pub dialog: bool,
}

#[derive(Debug, Clone, Copy, Default)]
pub(super) struct PluginCapabilities {
    pub ui: UiCapabilities,
    pub session_entries: bool,
    pub send_message: bool,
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
        tools: Vec<String>,
    },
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

/// Maps subscribed event name -> optional tool-name allowlist (`None` = all tools).
type EventFilterMap = BTreeMap<String, Option<BTreeSet<String>>>;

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
    events: EventFilterMap,
    caps: PluginCapabilities,
    allow_tools: bool,
    allow_commands: bool,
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

fn valid_ident(s: &str) -> bool {
    (1..=64).contains(&s.len())
        && s.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'_')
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
/// collisions only against other currently valid enabled plugins.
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
                    && other.output.as_ref().is_some_and(|f| f.name == field.name)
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
        !key.is_empty() && key.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_'),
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
        } else if let Some(var) = raw.strip_prefix("${ENV:").and_then(|s| s.strip_suffix('}')) {
            let val = std::env::var(var).with_context(|| {
                format!("missing required env var '{var}' for plugin env '{k}'")
            })?;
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

fn merge_event_filter(map: &mut EventFilterMap, name: String, tools: Option<BTreeSet<String>>) {
    match (map.get_mut(&name), tools) {
        (Some(existing), Some(new_set)) => {
            if let Some(cur) = existing {
                cur.extend(new_set);
            }
        }
        (Some(existing), None) => {
            *existing = None;
        }
        (None, filter) => {
            map.insert(name, filter);
        }
    }
}

fn filter_matches(filter: &Option<BTreeSet<String>>, tool_name: &str) -> bool {
    match filter {
        None => true,
        Some(set) => set.contains(tool_name),
    }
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

    let (
        transport,
        modes,
        startup_timeout_ms,
        request_timeout_ms,
        events,
        caps,
        allow_tools,
        allow_commands,
    ) = match raw.api_version {
        1 => {
            ensure!(
                raw.event.as_deref() == Some("turn.completed"),
                "v1 plugin {} must declare event \"turn.completed\"",
                raw.id
            );
            let timeout = raw.timeout_ms.context("v1 plugin missing timeout_ms")?;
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
            let mut events = EventFilterMap::new();
            events.insert("turn.completed".into(), None);
            (
                TransportKind::Oneshot,
                modes,
                DEFAULT_STARTUP_TIMEOUT_MS,
                timeout,
                events,
                PluginCapabilities::default(),
                false,
                false,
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
            let modes = raw
                .modes
                .unwrap_or_else(|| vec![PluginMode::Tui, PluginMode::Headless, PluginMode::Acp]);
            let raw_caps = raw.capabilities.unwrap_or_default();
            let mut events = EventFilterMap::new();
            for sub in &raw_caps.events {
                match sub {
                    RawEventSub::Name(name) => {
                        ensure!(
                            is_known_v2_event(name),
                            "unknown event '{name}' in plugin {}",
                            raw.id
                        );
                        merge_event_filter(&mut events, name.clone(), None);
                    }
                    RawEventSub::Filtered { name, tools } => {
                        ensure!(
                            is_known_v2_event(name),
                            "unknown event '{name}' in plugin {}",
                            raw.id
                        );
                        let set: BTreeSet<String> = tools
                            .iter()
                            .map(|t| t.trim().to_owned())
                            .filter(|t| !t.is_empty())
                            .collect();
                        let filter = if set.is_empty() { None } else { Some(set) };
                        merge_event_filter(&mut events, name.clone(), filter);
                    }
                }
            }
            if transport == TransportKind::Oneshot && events.is_empty() {
                events.insert("agent.settled".into(), None);
            }
            let mut ui_caps = UiCapabilities::default();
            for cap in &raw_caps.ui {
                match cap.as_str() {
                    "notify" => ui_caps.notify = true,
                    "status" => ui_caps.status = true,
                    "widget" => ui_caps.widget = true,
                    "dialog" => ui_caps.dialog = true,
                    other => bail!("unknown ui capability '{other}' in plugin {}", raw.id),
                }
            }
            let plugin_caps = PluginCapabilities {
                ui: ui_caps,
                session_entries: raw_caps.session_entries,
                send_message: raw_caps.send_message,
            };
            (
                transport,
                modes,
                startup,
                request,
                events,
                plugin_caps,
                raw_caps.tools,
                raw_caps.commands,
            )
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
        caps,
        allow_tools,
        allow_commands,
        output: raw.output,
        dir,
        from_cli,
        config,
    })
}

fn parse_init_tools(
    plugin_id: &str,
    val: &Value,
    seen_tools: &mut BTreeSet<String>,
    warnings: &mut Vec<String>,
) -> Vec<PluginToolDef> {
    let Some(arr) = val.get("tools").and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for item in arr {
        let Some(name) = item.get("name").and_then(Value::as_str).map(str::trim) else {
            continue;
        };
        if !valid_ident(name) {
            warnings.push(format!("skipped tool with invalid name '{name}'"));
            continue;
        }
        if Tool::parse(name).is_some() {
            warnings.push(format!(
                "skipped tool '{name}' (cannot shadow built-in tool)"
            ));
            continue;
        }
        if !seen_tools.insert(name.to_owned()) {
            warnings.push(format!("skipped duplicate plugin tool '{name}'"));
            continue;
        }
        let description = item
            .get("description")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("Plugin tool")
            .chars()
            .take(1024)
            .collect::<String>();
        let parameters = match item.get("parameters") {
            Some(v @ Value::Object(_)) => v.clone(),
            _ => json!({ "type": "object", "properties": {} }),
        };
        let tier = match item.get("tier").and_then(Value::as_str) {
            Some("resident") => ToolTier::Resident,
            _ => ToolTier::Deferred,
        };
        let prompt_snippet = item
            .get("prompt_snippet")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(&description)
            .chars()
            .take(200)
            .collect::<String>();
        let prompt_guidelines = item
            .get("prompt_guidelines")
            .and_then(Value::as_array)
            .map(|g| {
                g.iter()
                    .filter_map(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .take(8)
                    .map(|s| s.chars().take(400).collect::<String>())
                    .collect()
            })
            .unwrap_or_default();
        let sequential = matches!(
            item.get("concurrency").and_then(Value::as_str),
            Some("sequential")
        );
        out.push(PluginToolDef {
            plugin_id: plugin_id.to_owned(),
            name: name.to_owned(),
            description,
            parameters,
            tier,
            prompt_snippet,
            prompt_guidelines,
            sequential,
        });
    }
    out
}

fn parse_init_commands(
    plugin_id: &str,
    val: &Value,
    used_invoked: &mut BTreeSet<String>,
    warnings: &mut Vec<String>,
) -> Vec<PluginCommandDef> {
    let Some(arr) = val.get("commands").and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for item in arr {
        let Some(raw_name) = item
            .get("name")
            .and_then(Value::as_str)
            .map(|s| s.trim().trim_start_matches('/'))
        else {
            continue;
        };
        if !valid_ident(raw_name) {
            warnings.push(format!("skipped command with invalid name '{raw_name}'"));
            continue;
        }
        let base = format!("/{raw_name}");
        let invoked_name = if !crate::tui::slash::is_known(&base) && !used_invoked.contains(&base) {
            base
        } else {
            let mut n = 2usize;
            loop {
                let candidate = format!("/{raw_name}:{n}");
                if !crate::tui::slash::is_known(&candidate) && !used_invoked.contains(&candidate) {
                    break candidate;
                }
                n += 1;
            }
        };
        used_invoked.insert(invoked_name.clone());

        let description = item
            .get("description")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("Plugin command")
            .chars()
            .take(120)
            .collect::<String>();
        let usage = item
            .get("usage")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("")
            .chars()
            .take(80)
            .collect::<String>();
        let requires_arg = item
            .get("requires_arg")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let takes_arg = item
            .get("takes_arg")
            .and_then(Value::as_bool)
            .unwrap_or(requires_arg || !usage.is_empty());
        let subcommands = item
            .get("subcommands")
            .and_then(Value::as_array)
            .map(|subs| {
                subs.iter()
                    .filter_map(|s| {
                        let name = s.get("name").and_then(Value::as_str)?.trim();
                        if name.is_empty() || name.contains(char::is_whitespace) {
                            return None;
                        }
                        let desc = s
                            .get("description")
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .unwrap_or("")
                            .chars()
                            .take(120)
                            .collect::<String>();
                        Some(PluginSubcommandDef {
                            name: name.to_owned(),
                            description: desc,
                        })
                    })
                    .take(32)
                    .collect()
            })
            .unwrap_or_default();
        out.push(PluginCommandDef {
            plugin_id: plugin_id.to_owned(),
            original_name: raw_name.to_owned(),
            invoked_name,
            description,
            usage,
            takes_arg,
            requires_arg,
            subcommands,
        });
    }
    out
}

struct ManagedPlugin {
    spec: PluginSpec,
    state: PluginRuntimeState,
    client: Option<Arc<RpcPluginClient>>,
    logs: SharedLogs,
    subscribed_events: EventFilterMap,
    tools: Vec<PluginToolDef>,
    commands: Vec<PluginCommandDef>,
}

struct HostInner {
    plugins: Vec<ManagedPlugin>,
    active_status_keys: Arc<Mutex<BTreeSet<String>>>,
    active_widget_keys: Arc<Mutex<BTreeSet<String>>>,
}

type SharedLogs = Arc<Mutex<LogBuffer>>;
type LogRegistryMap = BTreeMap<String, (Option<String>, SharedLogs)>;

struct RpcTarget {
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
    /// Fast sync cache of active output trailer fields.
    fields: Mutex<Vec<Field>>,
    /// Fast sync cache of snapshots for `/plugin status` and `/plugin list`.
    snapshots: Mutex<Vec<PluginSnapshot>>,
    /// Fast sync map of per-plugin log buffers + last error for `/plugin logs <id>`.
    log_registry: Mutex<LogRegistryMap>,
    /// Fast sync cache of registered plugin tools.
    tools: Mutex<Vec<PluginToolDef>>,
    /// Fast sync cache of registered plugin slash commands.
    commands: Mutex<Vec<PluginCommandDef>>,
    /// Fast sync cache of `tool.before_call` tool filters for zero-IPC hot paths.
    before_call_filters: Mutex<Vec<Option<BTreeSet<String>>>>,
    /// Fast sync cache of `tool.after_result` tool filters for zero-IPC hot paths.
    after_result_filters: Mutex<Vec<Option<BTreeSet<String>>>>,
    /// Fast sync flag for whether any active plugin subscribes to `input`.
    has_input_hook: AtomicBool,
    /// Fast sync flags for Phase 3 hooks (zero IPC on hot paths when unsubscribed).
    has_before_settle: AtomicBool,
    has_before_compact: AtomicBool,
    has_context_transform: AtomicBool,
    /// Thread-safe session plugin-entry & next-turn message store.
    entry_store: Arc<PluginEntryStore>,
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
            tools: Mutex::new(Vec::new()),
            commands: Mutex::new(Vec::new()),
            before_call_filters: Mutex::new(Vec::new()),
            after_result_filters: Mutex::new(Vec::new()),
            has_input_hook: AtomicBool::new(false),
            has_before_settle: AtomicBool::new(false),
            has_before_compact: AtomicBool::new(false),
            has_context_transform: AtomicBool::new(false),
            entry_store: Arc::new(PluginEntryStore::default()),
            inner: AsyncMutex::new(HostInner {
                plugins: Vec::new(),
                active_status_keys: Arc::new(Mutex::new(BTreeSet::new())),
                active_widget_keys: Arc::new(Mutex::new(BTreeSet::new())),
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
            let lines = buf.lock().unwrap_or_else(|e| e.into_inner()).snapshot();
            (err.clone(), lines)
        })
    }

    pub fn plugin_tools(&self) -> Vec<PluginToolDef> {
        self.tools.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    pub fn is_plugin_tool(&self, name: &str) -> bool {
        self.tools
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .any(|t| t.name == name)
    }

    pub fn is_plugin_tool_sequential(&self, name: &str) -> bool {
        self.tools
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .find(|t| t.name == name)
            .is_some_and(|t| t.sequential)
    }

    pub fn has_before_call_hook(&self, tool_name: &str) -> bool {
        if self.options.disabled {
            return false;
        }
        self.before_call_filters
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .any(|f| filter_matches(f, tool_name))
    }

    pub fn has_after_result_hook(&self, tool_name: &str) -> bool {
        if self.options.disabled {
            return false;
        }
        self.after_result_filters
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .any(|f| filter_matches(f, tool_name))
    }

    pub fn commands(&self) -> Vec<PluginCommandDef> {
        self.commands
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    pub fn hydrate_session_entries(&self, session_entries: &[SessionEntry]) {
        self.entry_store.hydrate(session_entries);
    }

    pub(crate) fn has_pending_entries(&self) -> bool {
        let journal = self
            .entry_store
            .journal
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        journal.committed < journal.entries.len()
    }

    pub(super) fn persist_batch(
        &self,
        session: &mut super::session::SessionStore,
        batch: Vec<SessionPayload>,
    ) -> Result<()> {
        self.entry_store.persist(session, batch)
    }

    pub fn enqueue_next_turn(&self, content: String) {
        self.entry_store.push_next_turn(content);
    }

    pub fn take_next_turn_messages(&self) -> Vec<String> {
        self.entry_store.take_next_turn()
    }

    pub fn has_before_settle_hook(&self) -> bool {
        !self.options.disabled && self.has_before_settle.load(Ordering::Relaxed)
    }

    pub fn has_before_compact_hook(&self) -> bool {
        !self.options.disabled && self.has_before_compact.load(Ordering::Relaxed)
    }

    pub fn has_context_transform_hook(&self) -> bool {
        !self.options.disabled && self.has_context_transform.load(Ordering::Relaxed)
    }

    pub fn find_command(&self, invoked_name: &str) -> Option<PluginCommandDef> {
        self.commands
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .find(|c| c.invoked_name.eq_ignore_ascii_case(invoked_name))
            .cloned()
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
        let mut tools = Vec::new();
        let mut commands = Vec::new();
        let mut before_filters = Vec::new();
        let mut after_filters = Vec::new();
        let mut any_input = false;
        let mut any_before_settle = false;
        let mut any_before_compact = false;
        let mut any_context_transform = false;

        for p in &inner.plugins {
            // A failed gate remains a policy constraint until the session is
            // stopped or reloaded; losing its client must not remove the hook.
            if !matches!(p.state, PluginRuntimeState::Stopped)
                && let Some(filter) = p.subscribed_events.get("tool.before_call")
            {
                before_filters.push(filter.clone());
            }
            let active = matches!(
                p.state,
                PluginRuntimeState::Ready | PluginRuntimeState::Running
            );
            if active {
                if let Some(ref f) = p.spec.output {
                    fields.push(f.clone());
                }
                if p.client.is_some() {
                    tools.extend(p.tools.iter().cloned());
                    commands.extend(p.commands.iter().cloned());
                    if let Some(filter) = p.subscribed_events.get("tool.after_result") {
                        after_filters.push(filter.clone());
                    }
                    if p.subscribed_events.contains_key("input") {
                        any_input = true;
                    }
                    if p.subscribed_events.contains_key("turn.before_settle") {
                        any_before_settle = true;
                    }
                    if p.subscribed_events.contains_key("session.before_compact") {
                        any_before_compact = true;
                    }
                    if p.subscribed_events.contains_key("context.transform") {
                        any_context_transform = true;
                    }
                }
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
                events: p.subscribed_events.keys().cloned().collect(),
                tools: p.tools.iter().map(|t| t.name.clone()).collect(),
                commands: p.commands.iter().map(|c| c.invoked_name.clone()).collect(),
            });
        }
        *self.fields.lock().unwrap_or_else(|e| e.into_inner()) = fields;
        *self.snapshots.lock().unwrap_or_else(|e| e.into_inner()) = snaps;
        *self.log_registry.lock().unwrap_or_else(|e| e.into_inner()) = log_map;
        *self.tools.lock().unwrap_or_else(|e| e.into_inner()) = tools;
        *self.commands.lock().unwrap_or_else(|e| e.into_inner()) = commands.clone();
        *self
            .before_call_filters
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = before_filters;
        *self
            .after_result_filters
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = after_filters;
        self.has_input_hook.store(any_input, Ordering::SeqCst);
        self.has_before_settle
            .store(any_before_settle, Ordering::SeqCst);
        self.has_before_compact
            .store(any_before_compact, Ordering::SeqCst);
        self.has_context_transform
            .store(any_context_transform, Ordering::SeqCst);
        self.ui_sink.emit(PluginUiEvent::CommandsChanged(commands));
    }

    /// Load manifests with per-plugin fault isolation, initialize v2 daemons,
    /// register tools/commands, and dispatch `event/session_start`.
    pub async fn start_session(&self, reason: &str, ctx: &SessionContext) {
        if self.options.disabled {
            return;
        }
        let mut inner = self.inner.lock().await;
        shutdown_plugins_locked(
            &mut inner,
            "restart",
            Duration::from_millis(500),
            &self.ui_sink,
        )
        .await;

        let mut loaded = Vec::new();
        let mut seen_ids = BTreeSet::new();
        let mut seen_fields = BTreeSet::new();
        let mut seen_tools = BTreeSet::new();
        let mut used_commands = BTreeSet::new();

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
                    tools: Vec::new(),
                    commands: Vec::new(),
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
                        tools: Vec::new(),
                        commands: Vec::new(),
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
                                tools: Vec::new(),
                                commands: Vec::new(),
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
                        has_ui: self.mode.has_ui(),
                        caps: spec.caps,
                        ui_sink: sink,
                        entry_store: Arc::clone(&self.entry_store),
                        status_keys: Arc::clone(&inner.active_status_keys),
                        widget_keys: Arc::clone(&inner.active_widget_keys),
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
                                tools: Vec::new(),
                                commands: Vec::new(),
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
                                    tools: Vec::new(),
                                    commands: Vec::new(),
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
                                subscribed.retain(|k, _| requested.contains(k));
                            }
                            let mut warnings = Vec::new();
                            let reg_tools = if spec.allow_tools {
                                parse_init_tools(&spec.id, &res, &mut seen_tools, &mut warnings)
                            } else {
                                Vec::new()
                            };
                            let reg_commands = if spec.allow_commands {
                                parse_init_commands(
                                    &spec.id,
                                    &res,
                                    &mut used_commands,
                                    &mut warnings,
                                )
                            } else {
                                Vec::new()
                            };
                            for w in warnings {
                                if let Ok(mut g) = logs.lock() {
                                    g.push(format!("[host] {w}"));
                                }
                                self.emit_notice(&spec.id, UiNotifyLevel::Warning, w);
                            }

                            let mut managed = ManagedPlugin {
                                spec,
                                state: PluginRuntimeState::Running,
                                client: Some(client),
                                logs,
                                subscribed_events: subscribed,
                                tools: reg_tools,
                                commands: reg_commands,
                            };
                            if managed.subscribed_events.contains_key("session.start") {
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
                                tools: Vec::new(),
                                commands: Vec::new(),
                            });
                        }
                    }
                }
            }
        }
        self.sync_caches(&inner);
    }

    pub async fn reload(&self, ctx: &SessionContext) -> Vec<PluginSnapshot> {
        self.shutdown_session("reload", Duration::from_millis(1_000))
            .await;
        self.start_session("reload", ctx).await;
        self.snapshots()
    }

    pub async fn shutdown_session(&self, reason: &str, drain_timeout: Duration) {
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
        let mut inner = self.inner.lock().await;
        shutdown_plugins_locked(&mut inner, reason, drain_timeout, &self.ui_sink).await;
        self.sync_caches(&inner);
    }

    /// Dispatch `event/input` to subscribed v2 plugins. Transforms chain in load order;
    /// first `handled` short-circuits and skips agent execution.
    pub async fn on_input(&self, text: &str, source: &str) -> InputOutcome {
        if self.options.disabled || !self.has_input_hook.load(Ordering::Relaxed) {
            return InputOutcome::Continue(text.to_owned());
        }
        let targets: Vec<RpcTarget> = {
            let inner = self.inner.lock().await;
            inner
                .plugins
                .iter()
                .filter(|p| p.subscribed_events.contains_key("input"))
                .filter_map(|p| {
                    p.client.as_ref().map(|c| RpcTarget {
                        id: p.spec.id.clone(),
                        client: Arc::clone(c),
                        timeout: Duration::from_millis(p.spec.request_timeout_ms),
                        logs: Arc::clone(&p.logs),
                    })
                })
                .collect()
        };
        let mut current = text.to_owned();
        let mut dead = Vec::new();
        for target in targets {
            let params = json!({
                "text": current,
                "source": source,
            });
            match target
                .client
                .call("event/input", params, target.timeout)
                .await
            {
                Ok(val) => match val.get("action").and_then(Value::as_str) {
                    Some("handled") => {
                        if !dead.is_empty() {
                            self.mark_dead(dead).await;
                        }
                        return InputOutcome::Handled;
                    }
                    Some("transform") => {
                        if let Some(next) = val.get("text").and_then(Value::as_str) {
                            current = next.to_owned();
                        }
                    }
                    _ => {}
                },
                Err(err) => {
                    let msg = format!("input hook failed: {err:#}");
                    if let Ok(mut g) = target.logs.lock() {
                        g.push(format!("[host] {msg}"));
                    }
                    self.emit_notice(
                        &target.id,
                        UiNotifyLevel::Warning,
                        format!("Plugin {}: {msg}", target.id),
                    );
                    if !target.client.is_alive() {
                        dead.push((target.id, msg));
                    }
                }
            }
        }
        if !dead.is_empty() {
            self.mark_dead(dead).await;
        }
        InputOutcome::Continue(current)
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
        let targets: Vec<RpcTarget> = {
            let inner = self.inner.lock().await;
            inner
                .plugins
                .iter()
                .filter(|p| p.subscribed_events.contains_key("before_turn"))
                .filter_map(|p| {
                    p.client.as_ref().map(|c| RpcTarget {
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
        for RpcTarget {
            id,
            client,
            timeout,
            logs,
        } in targets
        {
            match client
                .call("event/before_turn", params.clone(), timeout)
                .await
            {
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
                        additions
                            .messages
                            .push(clip_bytes(msg, MAX_TURN_MESSAGE_BYTES));
                    }
                }
                Err(err) => {
                    let msg = format!("before_turn failed: {err:#}");
                    if let Ok(mut g) = logs.lock() {
                        g.push(format!("[host] {msg}"));
                    }
                    self.emit_notice(&id, UiNotifyLevel::Warning, format!("Plugin {id}: {msg}"));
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

    /// Dispatch `event/tool_before_call` to matching gate plugins in load order.
    ///
    /// Fail-closed: if any subscribed gate plugin errors, crashes, or times out,
    /// the tool call is blocked rather than silently allowed.
    pub async fn on_tool_before_call(
        &self,
        tool_call_id: &str,
        tool_name: &str,
        mut input: Value,
        cancel_rx: watch::Receiver<bool>,
    ) -> ToolBeforeCallOutcome {
        if !self.has_before_call_hook(tool_name) {
            return ToolBeforeCallOutcome::Allow { input };
        }
        let targets: Vec<Result<RpcTarget, (String, String)>> = {
            let inner = self.inner.lock().await;
            inner
                .plugins
                .iter()
                .filter(|p| {
                    !matches!(p.state, PluginRuntimeState::Stopped)
                        && p.subscribed_events
                            .get("tool.before_call")
                            .is_some_and(|f| filter_matches(f, tool_name))
                })
                .map(|p| {
                    let Some(c) = p.client.as_ref() else {
                        let reason = match &p.state {
                            PluginRuntimeState::Errored(reason) => reason.clone(),
                            _ => "plugin unavailable".to_owned(),
                        };
                        return Err((p.spec.id.clone(), reason));
                    };
                    let base_ms = p.spec.request_timeout_ms;
                    let effective_ms = if p.spec.caps.ui.dialog {
                        base_ms.max(60_000)
                    } else {
                        base_ms
                    };
                    Ok(RpcTarget {
                        id: p.spec.id.clone(),
                        client: Arc::clone(c),
                        timeout: Duration::from_millis(effective_ms),
                        logs: Arc::clone(&p.logs),
                    })
                })
                .collect()
        };

        let mut dead = Vec::new();
        for target in targets {
            let target = match target {
                Ok(target) => target,
                Err((id, reason)) => {
                    return ToolBeforeCallOutcome::Block {
                        reason: format!("Plugin {id} gate unavailable: {reason}"),
                        terminate: false,
                    };
                }
            };
            let params = json!({
                "tool_call_id": tool_call_id,
                "tool_name": tool_name,
                "input": input,
            });
            match target
                .client
                .call_cancellable(
                    "event/tool_before_call",
                    params,
                    target.timeout,
                    Some(cancel_rx.clone()),
                )
                .await
            {
                Ok(val) => {
                    if val.get("block").and_then(Value::as_bool) == Some(true) {
                        let reason = val
                            .get("reason")
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .map(ToOwned::to_owned)
                            .unwrap_or_else(|| format!("Blocked by plugin {}", target.id));
                        let terminate = val
                            .get("terminate")
                            .and_then(Value::as_bool)
                            .unwrap_or(false);
                        if !dead.is_empty() {
                            self.mark_dead(dead).await;
                        }
                        return ToolBeforeCallOutcome::Block { reason, terminate };
                    }
                    if let Some(patched @ Value::Object(_)) = val.get("input") {
                        input = patched.clone();
                    }
                }
                Err(err) => {
                    let msg = format!("tool.before_call failed (fail-closed): {err:#}");
                    if let Ok(mut g) = target.logs.lock() {
                        g.push(format!("[host] {msg}"));
                    }
                    self.emit_notice(
                        &target.id,
                        UiNotifyLevel::Error,
                        format!("Plugin {}: {msg}", target.id),
                    );
                    if !target.client.is_alive() {
                        dead.push((target.id.clone(), msg.clone()));
                    }
                    if !dead.is_empty() {
                        self.mark_dead(dead).await;
                    }
                    return ToolBeforeCallOutcome::Block {
                        reason: format!("Plugin {} gate error: {err:#}", target.id),
                        terminate: false,
                    };
                }
            }
        }
        if !dead.is_empty() {
            self.mark_dead(dead).await;
        }
        ToolBeforeCallOutcome::Allow { input }
    }

    /// Dispatch `event/tool_after_result` middleware chain in load order.
    /// Preserves `output.process` unless explicitly replaced.
    pub async fn on_tool_after_result(
        &self,
        tool_call_id: &str,
        tool_name: &str,
        input: &Value,
        output: &mut ToolOutput,
    ) {
        if !self.has_after_result_hook(tool_name) {
            return;
        }
        let targets: Vec<RpcTarget> = {
            let inner = self.inner.lock().await;
            inner
                .plugins
                .iter()
                .filter(|p| {
                    p.subscribed_events
                        .get("tool.after_result")
                        .is_some_and(|f| filter_matches(f, tool_name))
                })
                .filter_map(|p| {
                    p.client.as_ref().map(|c| RpcTarget {
                        id: p.spec.id.clone(),
                        client: Arc::clone(c),
                        timeout: Duration::from_millis(p.spec.request_timeout_ms),
                        logs: Arc::clone(&p.logs),
                    })
                })
                .collect()
        };

        let mut dead = Vec::new();
        for target in targets {
            let params = json!({
                "tool_call_id": tool_call_id,
                "tool_name": tool_name,
                "input": input,
                "content": output.content,
                "is_error": output.is_error,
                "process": output.process,
            });
            match target
                .client
                .call("event/tool_after_result", params, target.timeout)
                .await
            {
                Ok(val) => {
                    if let Some(content) = val.get("content").and_then(Value::as_str) {
                        output.content = clip_bytes(content, MAX_TOOL_OUTPUT_BYTES);
                    }
                    if let Some(is_error) = val.get("is_error").and_then(Value::as_bool) {
                        output.is_error = is_error;
                    }
                    if let Some(proc_val) = val.get("process") {
                        if proc_val.is_null() {
                            output.process = None;
                        } else if let Ok(parsed) = serde_json::from_value(proc_val.clone()) {
                            output.process = Some(parsed);
                        }
                    }
                }
                Err(err) => {
                    let msg = format!("tool.after_result failed: {err:#}");
                    if let Ok(mut g) = target.logs.lock() {
                        g.push(format!("[host] {msg}"));
                    }
                    self.emit_notice(
                        &target.id,
                        UiNotifyLevel::Warning,
                        format!("Plugin {}: {msg}", target.id),
                    );
                    if !target.client.is_alive() {
                        dead.push((target.id, msg));
                    }
                }
            }
        }
        if !dead.is_empty() {
            self.mark_dead(dead).await;
        }
    }

    /// Execute a plugin-registered tool via `tool/execute`.
    pub async fn execute_tool(
        &self,
        turn_id: uuid::Uuid,
        tool_call_id: &str,
        tool_name: &str,
        args: &Value,
        cancel_rx: watch::Receiver<bool>,
        on_progress: impl Fn(String) + Send + Sync + 'static,
    ) -> Option<PluginToolOutcome> {
        let target: RpcTarget = {
            let inner = self.inner.lock().await;
            inner.plugins.iter().find_map(|p| {
                if !p.tools.iter().any(|t| t.name == tool_name) {
                    return None;
                }
                p.client.as_ref().map(|c| {
                    let base_ms = p.spec.request_timeout_ms;
                    let effective_ms = if p.spec.caps.ui.dialog {
                        base_ms.max(60_000)
                    } else {
                        base_ms.max(30_000)
                    };
                    RpcTarget {
                        id: p.spec.id.clone(),
                        client: Arc::clone(c),
                        timeout: Duration::from_millis(effective_ms),
                        logs: Arc::clone(&p.logs),
                    }
                })
            })?
        };

        target
            .client
            .register_progress(tool_call_id.to_owned(), Arc::new(on_progress));
        let params = json!({
            "turn_id": turn_id.to_string(),
            "tool_call_id": tool_call_id,
            "name": tool_name,
            "arguments": args,
        });
        let res = target
            .client
            .call_cancellable("tool/execute", params, target.timeout, Some(cancel_rx))
            .await;
        target.client.unregister_progress(tool_call_id);

        match res {
            Ok(val) => {
                let content = val
                    .get("content")
                    .and_then(Value::as_str)
                    .map(|s| clip_bytes(s, MAX_TOOL_OUTPUT_BYTES))
                    .unwrap_or_else(|| val.to_string());
                let is_error = val
                    .get("is_error")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let terminate = val
                    .get("terminate")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                Some(PluginToolOutcome {
                    output: ToolOutput {
                        process: None,
                        content,
                        images: Vec::new(),
                        is_error,
                    },
                    terminate,
                })
            }
            Err(err) => {
                let msg = format!("tool '{tool_name}' failed: {err:#}");
                if let Ok(mut g) = target.logs.lock() {
                    g.push(format!("[host] {msg}"));
                }
                if !target.client.is_alive() {
                    self.mark_dead(vec![(target.id.clone(), msg.clone())]).await;
                }
                Some(PluginToolOutcome {
                    output: ToolOutput {
                        process: None,
                        content: format!("Error: {msg}"),
                        images: Vec::new(),
                        is_error: true,
                    },
                    terminate: false,
                })
            }
        }
    }

    /// Execute a plugin-registered slash command via `command/execute`.
    pub async fn execute_command(
        &self,
        invoked_name: &str,
        args: &str,
        ctx: &SessionContext,
    ) -> Option<Result<CommandOutcome>> {
        let (cmd_def, target) = {
            let inner = self.inner.lock().await;
            inner.plugins.iter().find_map(|p| {
                let def = p
                    .commands
                    .iter()
                    .find(|c| c.invoked_name.eq_ignore_ascii_case(invoked_name))?
                    .clone();
                let c = p.client.as_ref()?;
                let base_ms = p.spec.request_timeout_ms;
                let effective_ms = if p.spec.caps.ui.dialog {
                    base_ms.max(60_000)
                } else {
                    base_ms
                };
                Some((
                    def,
                    RpcTarget {
                        id: p.spec.id.clone(),
                        client: Arc::clone(c),
                        timeout: Duration::from_millis(effective_ms),
                        logs: Arc::clone(&p.logs),
                    },
                ))
            })?
        };
        let params = json!({
            "name": cmd_def.original_name,
            "invoked_name": cmd_def.invoked_name,
            "args": args,
            "cwd": ctx.cwd.display().to_string(),
            "session_id": ctx.session_id,
            "model": ctx.model,
            "provider": ctx.provider,
        });
        match target
            .client
            .call("command/execute", params, target.timeout)
            .await
        {
            Ok(val) => {
                let notice = val
                    .get("notice")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(|s| clip_bytes(s, MAX_TURN_MESSAGE_BYTES));
                let prompt = val
                    .get("prompt")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(ToOwned::to_owned);
                Some(Ok(CommandOutcome { notice, prompt }))
            }
            Err(err) => {
                let msg = format!("command {} failed: {err:#}", cmd_def.invoked_name);
                if let Ok(mut g) = target.logs.lock() {
                    g.push(format!("[host] {msg}"));
                }
                if !target.client.is_alive() {
                    self.mark_dead(vec![(target.id, msg.clone())]).await;
                }
                Some(Err(anyhow::anyhow!("{msg}")))
            }
        }
    }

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

    pub async fn dispatch_settled(&self, event: SettledEvent) {
        if self.options.disabled {
            return;
        }
        enum Action {
            V1(PluginSpec, SharedLogs),
            V2Oneshot(PluginSpec, SharedLogs),
            V2Rpc(PluginSpec, Arc<RpcPluginClient>, SharedLogs),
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
                    TransportKind::Oneshot => (matches!(p.state, PluginRuntimeState::Ready)
                        && p.subscribed_events.contains_key("agent.settled"))
                    .then(|| Action::V2Oneshot(p.spec.clone(), Arc::clone(&p.logs))),
                    TransportKind::Stdio => {
                        if !p.subscribed_events.contains_key("agent.settled") {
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
                if p.subscribed_events.contains_key("ui_prompt.start")
                    && let Some(ref client) = p.client
                {
                    let _ = client.notify("event/ui_prompt_start", params.clone());
                }
            }
        });
    }

    pub fn notify_ui_prompt_end(self: &Arc<Self>) {
        if self.options.disabled {
            return;
        }
        let host = Arc::clone(self);
        tokio::spawn(async move {
            let inner = host.inner.lock().await;
            for p in &inner.plugins {
                if p.subscribed_events.contains_key("ui_prompt.end")
                    && let Some(ref client) = p.client
                {
                    let _ = client.notify("event/ui_prompt_end", json!({}));
                }
            }
        });
    }

    /// Actionable final settle boundary (`turn.before_settle`). Chained across
    /// subscribed plugins; guarded by `MAX_PLUGIN_CONTINUATIONS` in the runner.
    pub async fn on_turn_before_settle(
        &self,
        turn_id: uuid::Uuid,
        ctx: &SessionContext,
        final_text: &str,
        continuation_count: u8,
    ) -> SettleDecision {
        let mut decision = SettleDecision::default();
        if !self.has_before_settle_hook() || continuation_count >= MAX_PLUGIN_CONTINUATIONS {
            return decision;
        }
        let targets: Vec<RpcTarget> = {
            let inner = self.inner.lock().await;
            inner
                .plugins
                .iter()
                .filter(|p| p.subscribed_events.contains_key("turn.before_settle"))
                .filter_map(|p| {
                    p.client.as_ref().map(|c| RpcTarget {
                        id: p.spec.id.clone(),
                        client: Arc::clone(c),
                        timeout: Duration::from_millis(p.spec.request_timeout_ms),
                        logs: Arc::clone(&p.logs),
                    })
                })
                .collect()
        };

        let mut dead = Vec::new();
        for target in targets {
            let params = json!({
                "turn_id": turn_id.to_string(),
                "session_id": ctx.session_id,
                "cwd": ctx.cwd.display().to_string(),
                "model": ctx.model,
                "provider": ctx.provider,
                "final_text": final_text,
                "continuation_count": continuation_count,
                "continue": decision.continue_turn,
                "message": decision.message,
            });
            match target
                .client
                .call("event/turn_before_settle", params, target.timeout)
                .await
            {
                Ok(val) => {
                    if let Some(cont) = val.get("continue").and_then(Value::as_bool) {
                        decision.continue_turn = cont;
                    }
                    if let Some(msg) = val
                        .get("message")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                    {
                        decision.message = Some(clip_bytes(msg, MAX_TURN_MESSAGE_BYTES));
                    }
                }
                Err(err) => {
                    let msg = format!("turn.before_settle failed: {err:#}");
                    if let Ok(mut g) = target.logs.lock() {
                        g.push(format!("[host] {msg}"));
                    }
                    self.emit_notice(
                        &target.id,
                        UiNotifyLevel::Warning,
                        format!("Plugin {}: {msg}", target.id),
                    );
                    if !target.client.is_alive() {
                        dead.push((target.id, msg));
                    }
                }
            }
        }
        if !dead.is_empty() {
            self.mark_dead(dead).await;
        }
        decision
    }

    /// Compaction pre-hook (`session.before_compact`). First plugin that cancels or
    /// provides a custom summary wins.
    pub async fn on_session_before_compact(
        &self,
        reason: &str,
        messages_to_summarize: usize,
        total_active_messages: usize,
        custom_instructions: Option<&str>,
        first_id: &str,
        last_id: &str,
    ) -> CompactBeforeOutcome {
        if !self.has_before_compact_hook() {
            return CompactBeforeOutcome::Default;
        }
        let targets: Vec<RpcTarget> = {
            let inner = self.inner.lock().await;
            inner
                .plugins
                .iter()
                .filter(|p| p.subscribed_events.contains_key("session.before_compact"))
                .filter_map(|p| {
                    p.client.as_ref().map(|c| RpcTarget {
                        id: p.spec.id.clone(),
                        client: Arc::clone(c),
                        timeout: Duration::from_millis(p.spec.request_timeout_ms.max(30_000)),
                        logs: Arc::clone(&p.logs),
                    })
                })
                .collect()
        };

        let params = json!({
            "reason": reason,
            "messages_to_summarize": messages_to_summarize,
            "total_active_messages": total_active_messages,
            "custom_instructions": custom_instructions,
            "first_id": first_id,
            "last_id": last_id,
        });

        let mut dead = Vec::new();
        for target in targets {
            match target
                .client
                .call(
                    "event/session_before_compact",
                    params.clone(),
                    target.timeout,
                )
                .await
            {
                Ok(val) => {
                    if val.get("cancel").and_then(Value::as_bool) == Some(true) {
                        let reason = val
                            .get("reason")
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .unwrap_or("cancelled by plugin")
                            .to_owned();
                        if !dead.is_empty() {
                            self.mark_dead(dead).await;
                        }
                        return CompactBeforeOutcome::Cancel { reason };
                    }
                    if let Some(summary) = val
                        .get("summary")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                    {
                        if !dead.is_empty() {
                            self.mark_dead(dead).await;
                        }
                        return CompactBeforeOutcome::CustomSummary {
                            plugin_id: target.id,
                            summary: clip_bytes(summary, MAX_COMPACT_SUMMARY_BYTES),
                        };
                    }
                }
                Err(err) => {
                    let msg = format!("session.before_compact failed: {err:#}");
                    if let Ok(mut g) = target.logs.lock() {
                        g.push(format!("[host] {msg}"));
                    }
                    self.emit_notice(
                        &target.id,
                        UiNotifyLevel::Warning,
                        format!("Plugin {}: {msg}", target.id),
                    );
                    if !target.client.is_alive() {
                        dead.push((target.id, msg));
                    }
                }
            }
        }
        if !dead.is_empty() {
            self.mark_dead(dead).await;
        }
        CompactBeforeOutcome::Default
    }

    /// Compaction post-notification (`session.compacted`).
    pub async fn on_session_compacted(
        &self,
        reason: &str,
        summary: &str,
        kept_from_index: usize,
        from_plugin: bool,
    ) {
        if self.options.disabled {
            return;
        }
        let targets: Vec<RpcTarget> = {
            let inner = self.inner.lock().await;
            inner
                .plugins
                .iter()
                .filter(|p| p.subscribed_events.contains_key("session.compacted"))
                .filter_map(|p| {
                    p.client.as_ref().map(|c| RpcTarget {
                        id: p.spec.id.clone(),
                        client: Arc::clone(c),
                        timeout: Duration::from_millis(p.spec.request_timeout_ms),
                        logs: Arc::clone(&p.logs),
                    })
                })
                .collect()
        };
        if targets.is_empty() {
            return;
        }
        let params = json!({
            "reason": reason,
            "summary": summary,
            "kept_from_index": kept_from_index,
            "from_plugin": from_plugin,
        });
        for target in targets {
            let _ = target
                .client
                .notify("event/session_compacted", params.clone());
        }
    }

    /// Non-destructive message projection (`context.transform`) right before a provider
    /// request. System prompt and tool declarations stay owned by the harness.
    pub async fn on_context_transform(&self, mut messages: Vec<ChatMessage>) -> Vec<ChatMessage> {
        if !self.has_context_transform_hook() {
            return messages;
        }
        let targets: Vec<RpcTarget> = {
            let inner = self.inner.lock().await;
            inner
                .plugins
                .iter()
                .filter(|p| p.subscribed_events.contains_key("context.transform"))
                .filter_map(|p| {
                    p.client.as_ref().map(|c| RpcTarget {
                        id: p.spec.id.clone(),
                        client: Arc::clone(c),
                        timeout: Duration::from_millis(p.spec.request_timeout_ms),
                        logs: Arc::clone(&p.logs),
                    })
                })
                .collect()
        };
        let mut dead = Vec::new();
        for target in targets {
            let Ok(encoded) = serde_json::to_value(&messages) else {
                break;
            };
            match target
                .client
                .call(
                    "event/context_transform",
                    json!({ "messages": encoded }),
                    target.timeout,
                )
                .await
            {
                Ok(val) => {
                    if let Some(arr) = val.get("messages")
                        && !arr.is_null()
                    {
                        match serde_json::from_value::<Vec<ChatMessage>>(arr.clone()) {
                            Ok(next) if !next.is_empty() => {
                                messages = next;
                            }
                            Ok(_) => {
                                if let Ok(mut g) = target.logs.lock() {
                                    g.push(
                                        "[host] context.transform returned empty messages; ignored"
                                            .into(),
                                    );
                                }
                            }
                            Err(err) => {
                                if let Ok(mut g) = target.logs.lock() {
                                    g.push(format!(
                                        "[host] context.transform invalid messages: {err}"
                                    ));
                                }
                            }
                        }
                    }
                }
                Err(err) => {
                    let msg = format!("context.transform failed: {err:#}");
                    if let Ok(mut g) = target.logs.lock() {
                        g.push(format!("[host] {msg}"));
                    }
                    self.emit_notice(
                        &target.id,
                        UiNotifyLevel::Warning,
                        format!("Plugin {}: {msg}", target.id),
                    );
                    if !target.client.is_alive() {
                        dead.push((target.id, msg));
                    }
                }
            }
        }
        if !dead.is_empty() {
            self.mark_dead(dead).await;
        }
        messages
    }

    /// Best-effort notification when the active provider/model changes.
    pub fn notify_model_changed(
        self: &Arc<Self>,
        provider: &str,
        model: &str,
        previous_provider: Option<&str>,
        previous_model: Option<&str>,
    ) {
        if self.options.disabled {
            return;
        }
        let host = Arc::clone(self);
        let params = json!({
            "provider": provider,
            "model": model,
            "previous_provider": previous_provider,
            "previous_model": previous_model,
        });
        tokio::spawn(async move {
            let inner = host.inner.lock().await;
            for p in &inner.plugins {
                if p.subscribed_events.contains_key("model.changed")
                    && let Some(ref client) = p.client
                {
                    let _ = client.notify("event/model_changed", params.clone());
                }
            }
        });
    }

    /// Best-effort notification when reasoning effort changes.
    pub fn notify_effort_changed(
        self: &Arc<Self>,
        effort: Option<&str>,
        previous_effort: Option<&str>,
    ) {
        if self.options.disabled {
            return;
        }
        let host = Arc::clone(self);
        let params = json!({
            "effort": effort,
            "previous_effort": previous_effort,
        });
        tokio::spawn(async move {
            let inner = host.inner.lock().await;
            for p in &inner.plugins {
                if p.subscribed_events.contains_key("effort.changed")
                    && let Some(ref client) = p.client
                {
                    let _ = client.notify("event/effort_changed", params.clone());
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
            clear_keys_for(&inner.active_status_keys, &id, |key| {
                self.ui_sink.emit(PluginUiEvent::Status { key, text: None });
            });
            clear_keys_for(&inner.active_widget_keys, &id, |key| {
                self.ui_sink
                    .emit(PluginUiEvent::Widget { key, lines: None });
            });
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
            if p.subscribed_events.contains_key("session.shutdown") && !timeout.is_zero() {
                let budget = timeout.min(Duration::from_millis(1_000));
                let _ = client
                    .call("event/session_shutdown", params.clone(), budget)
                    .await;
            }
            client
                .shutdown(timeout.min(Duration::from_millis(500)))
                .await;
        }
        let pid = p.spec.id.clone();
        clear_keys_for(&inner.active_status_keys, &pid, |key| {
            ui_sink.emit(PluginUiEvent::Status { key, text: None });
        });
        clear_keys_for(&inner.active_widget_keys, &pid, |key| {
            ui_sink.emit(PluginUiEvent::Widget { key, lines: None });
        });
        if !matches!(p.state, PluginRuntimeState::Errored(_)) {
            p.state = PluginRuntimeState::Stopped;
        }
    }
    inner.plugins.clear();
    if let Ok(mut keys) = inner.active_status_keys.lock() {
        keys.clear();
    }
    if let Ok(mut keys) = inner.active_widget_keys.lock() {
        keys.clear();
    }
}

fn clear_keys_for(
    active_keys: &Arc<Mutex<BTreeSet<String>>>,
    plugin_id: &str,
    mut emit: impl FnMut(String),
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
        emit(key);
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
            events: EventFilterMap::new(),
            caps: PluginCapabilities::default(),
            allow_tools: false,
            allow_commands: false,
            output: None,
            dir: PathBuf::new(),
            from_cli,
            config: Value::Null,
        },
        state: PluginRuntimeState::Errored(msg),
        client: None,
        logs,
        subscribed_events: EventFilterMap::new(),
        tools: Vec::new(),
        commands: Vec::new(),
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

async fn invoke_oneshot(spec: &PluginSpec, payload: String, logs: &SharedLogs) -> Result<()> {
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
/// by `extract()`. Non-trailer lines flush immediately without stalling live output.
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
