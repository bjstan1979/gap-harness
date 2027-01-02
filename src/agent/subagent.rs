//! Native in-process concurrent, async, and Critical-Path DAG subagent execution (`subagent` tool).
//!
//! Spawns lightweight child `AgentRuntime` instances directly inside the parent's
//! Tokio runtime, sharing the parent's `ProviderClient` HTTP/2 connection pool and
//! Codex WebSocket warm pool (0ms process startup, zero auth reload, route-affined
//! WS socket reuse and background pre-dial during sibling warmup):
//! - `action = "run"` (default): synchronous concurrent fan-out or multi-stage DAG (1..12 units,
//!   bounded concurrency tuned to upstream scaling curve).
//! - `action = "start"`: non-blocking async spawn registered in `ChannelHub`; returns
//!   immediately so parent work overlaps with background workers or autonomous DAGs.
//! - `action = "status"`: 0ms status inspection of async workers.
//! - `action = "wait"`: wait for all or next completing async worker(s), apply
//!   serialized `auto_merge`, and collect structured results + public API outlines.
//! - `action = "cancel"`: cancel running async worker(s) immediately.
//! - Worktree-safe automatic context inheritance via `ContextBroker`, versioned
//!   `SharedContract`, artifact-level upstream handoff, inherited reasoning effort,
//!   and optional post-merge authorized `VerificationRecipe` execution.

use crate::agent::channels::{AsyncWorkerOutcome, ChannelHub, PendingMerge};
use crate::agent::context_broker::{ContextBroker, UpstreamArtifact};
use crate::agent::execution_graph::{
    self, ExecutionPlan, GraphUnit, MAX_GRAPH_UNITS, VerificationRecipe,
};
use crate::agent::fs_tools::changed_file_outline;
use crate::agent::runner::{
    AgentEvent, AgentRuntime, SubagentActivity, SubagentMode, SubagentStatus,
};
use crate::agent::session::{RunStatus, SessionStore};
use crate::agent::tool::Tool;
use crate::agent::tools::{ToolOutput, resolve_path};
use crate::provider::ProviderClient;
use crate::provider::types::{ChatMessage, Usage};
use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};
use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Instant;
use tokio::sync::{mpsc, watch};
use tokio::task::JoinSet;

#[path = "worktree_cache.rs"]
mod worktree_cache;
#[path = "worktree_merge.rs"]
mod worktree_merge;

pub(crate) const DEFAULT_EXPLORE_MAX_CALLS: u64 = 90;
pub(crate) const DEFAULT_WORKER_MAX_CALLS: u64 = 150;
pub(crate) const MAX_SUBAGENT_CALLS: u64 = 300;
const MAX_OUTLINE_FILES: usize = 8;
const MAX_OUTLINE_TOTAL_CHARS: usize = 2_400;
const MAX_BATCH_OUTLINE_FILES: usize = 8;
const MAX_BATCH_OUTLINE_CHARS: usize = 2_400;

/// Serializes `git merge` + `git worktree remove` on the parent repository so
/// parallel workers never collide on `.git/index.lock`.
static GIT_MERGE_LOCK: Mutex<()> = Mutex::new(());

#[derive(Clone)]
pub struct ParentSubagentCtx {
    pub parent_request: std::sync::Arc<str>,
    pub constraints: super::constraints::Rules,
    pub provider: ProviderClient,
    pub parent_model: String,
    pub parent_subagent_models: crate::model_default::ProviderSubagentModels,
    pub parent_context_window: usize,
    pub parent_reasoning_effort: Option<String>,
    pub parent_session_id: String,
    pub parent_session_path: PathBuf,
    pub parent_env_context: String,
    pub mcp_servers: std::sync::Arc<super::mcp_hub::ClientServers>,
    pub depth: u8,
    pub channels: ChannelHub,
    pub context_broker: ContextBroker,
    pub parent_cancel: watch::Receiver<bool>,
    pub events: Option<mpsc::UnboundedSender<AgentEvent>>,
}

fn compact_clip(text: &str, max_chars: usize) -> String {
    let clean: String = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut chars = clean.chars();
    let head: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{head}…")
    } else {
        head
    }
}

fn short_path_label(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let norm = trimmed.replace('\\', "/");
    let parts: Vec<&str> = norm.split('/').filter(|s| !s.is_empty()).collect();
    if parts.len() <= 2 {
        norm
    } else {
        format!("…/{}/{}", parts[parts.len() - 2], parts[parts.len() - 1])
    }
}

/// One line on what a sub-agent is doing: icon, tool and its main argument.
pub(crate) fn format_subagent_tool_action(name: &str, args: &Value) -> String {
    let Some(tool) = Tool::parse(name) else {
        return format!("⚙ {name}");
    };
    let text = |key: &str| args.get(key).and_then(Value::as_str).unwrap_or_default();
    let detail = match tool {
        Tool::Read => {
            let path = short_path_label(text("path"));
            match args.get("offset").and_then(Value::as_u64) {
                Some(offset) if offset > 1 && !path.is_empty() => format!("{path}:{offset}"),
                _ => path,
            }
        }
        Tool::Edit => {
            if let Some(patch) = args.get("patch").and_then(Value::as_str) {
                match crate::agent::edit::patch::extract_paths(patch).as_slice() {
                    [] => "patch".into(),
                    [single] => short_path_label(single),
                    many => format!("{} files", many.len()),
                }
            } else {
                match args.get("files").and_then(Value::as_array) {
                    Some(files) => match files.as_slice() {
                        [file] if file["path"].is_string() => {
                            short_path_label(file["path"].as_str().unwrap_or_default())
                        }
                        files => format!("{} files", files.len()),
                    },
                    None if args.get("retry").is_some_and(Value::is_string) => "retry".into(),
                    None => short_path_label(text("path")),
                }
            }
        }
        Tool::Bash => compact_clip(text("command"), 56),
        Tool::Grep => {
            let pattern = compact_clip(text("pattern"), 32);
            let path = short_path_label(text("path"));
            if pattern.is_empty() || path.is_empty() {
                pattern
            } else {
                format!("{pattern} in {path}")
            }
        }
        Tool::Glob => compact_clip(text("pattern"), 40),
        Tool::Undo => short_path_label(text("path")),
        Tool::BgTask => {
            let subject = match text("command") {
                "" => text("id"),
                command => command,
            };
            format!("{} {}", text("action"), compact_clip(subject, 40))
        }
        Tool::WebSearch => compact_clip(text("query"), 44),
        Tool::WebFetch => compact_clip(text("url"), 48),
        Tool::Skill | Tool::ScriptCall => compact_clip(text("name"), 40),
        Tool::McpCall => compact_clip(text("tool"), 40),
        Tool::RepoMap
        | Tool::ToolSearch
        | Tool::HistoryRef
        | Tool::McpSearch
        | Tool::ToolRegister
        | Tool::Subagent
        | Tool::UpdatePlan
        | Tool::Schedule => String::new(),
    };
    format!("{} {name} {}", tool.traits().icon, detail.trim())
        .trim_end()
        .to_owned()
}

fn emit_subagent_activity(
    events: Option<&mpsc::UnboundedSender<AgentEvent>>,
    activity: SubagentActivity,
) {
    if let Some(tx) = events {
        let _ = tx.send(AgentEvent::SubagentUpdate(activity));
    }
}

#[derive(Debug, Clone)]
struct SubagentSpec {
    label: String,
    prompt: String,
    mode: SubagentMode,
    model: Option<String>,
    reasoning_effort: Option<String>,
    cwd: Option<String>,
    worktree: bool,
    auto_merge: bool,
    branch: Option<String>,
    shared_context_files: Vec<String>,
    context_files: Vec<String>,
    auto_context: bool,
    depends_on: Vec<String>,
    produces: Vec<String>,
    verify: Option<VerificationRecipe>,
    max_calls: u64,
}

#[derive(Debug, Clone)]
struct ParsedBatch {
    specs: Vec<SubagentSpec>,
    contract: Option<Value>,
    verify: Option<VerificationRecipe>,
    plan: ExecutionPlan,
}

#[derive(Debug, Clone)]
pub struct WorktreeHandle {
    repo_root: PathBuf,
    cwd_prefix: PathBuf,
    path: PathBuf,
    branch: String,
    base_commit: String,
    git_dir: PathBuf,
    parent_ref: String,
}

fn parse_string_list(v: Option<&Value>) -> Vec<String> {
    let Some(arr) = v.and_then(Value::as_array) else {
        return Vec::new();
    };
    arr.iter()
        .filter_map(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
        .collect()
}

#[derive(Default)]
struct SharedTaskDefaults {
    mode: Option<String>,
    model: Option<String>,
    reasoning_effort: Option<String>,
    worktree: Option<bool>,
    auto_merge: Option<bool>,
    context_files: Vec<String>,
    auto_context: Option<bool>,
    max_calls: Option<u64>,
}

fn parse_one_spec(
    v: &Value,
    index: usize,
    shared: &SharedTaskDefaults,
    parse_unit_verify: bool,
) -> Result<SubagentSpec> {
    let prompt = v
        .get("prompt")
        .or_else(|| v.get("task"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .with_context(|| format!("subagent task #{} requires a non-empty 'prompt'", index + 1))?
        .to_owned();
    let explicit_mode = v
        .get("mode")
        .and_then(Value::as_str)
        .or(shared.mode.as_deref())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_ascii_lowercase);
    let explicit_worktree = v.get("worktree").and_then(Value::as_bool);
    let auto_merge = v
        .get("auto_merge")
        .and_then(Value::as_bool)
        .or(shared.auto_merge)
        .unwrap_or(false);
    // Ergonomic inference: auto_merge implies worktree=true unless explicitly disabled;
    // worktree=true implies mode='worker' when mode is omitted (still rejects explicit mode='explore').
    let worktree = explicit_worktree.or(shared.worktree).unwrap_or(auto_merge);
    anyhow::ensure!(
        !worktree || super::sandbox::root().is_none(),
        "workspace-write does not permit external worktrees"
    );
    let mode_str = explicit_mode.unwrap_or_else(|| {
        if worktree {
            "worker".to_owned()
        } else {
            "explore".to_owned()
        }
    });
    let mode = match mode_str.as_str() {
        "explore" | "readonly" | "read_only" => SubagentMode::Explore,
        "worker" | "write" | "coder" => SubagentMode::Worker,
        other => bail!("Unknown subagent mode '{other}'. Use 'explore' or 'worker'."),
    };
    ensure!(
        !(worktree && mode == SubagentMode::Explore),
        "subagent worktree=true is only supported for mode='worker'"
    );
    ensure!(
        !(auto_merge && !worktree),
        "subagent auto_merge=true requires worktree=true"
    );
    let label = v
        .get("name")
        .or_else(|| v.get("id"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
        .unwrap_or_else(|| format!("sub-{}", index + 1));
    let model = v
        .get("model")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
        .or_else(|| shared.model.clone());
    let reasoning_effort = v
        .get("reasoning_effort")
        .or_else(|| v.get("effort"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
        .or_else(|| shared.reasoning_effort.clone());
    let cwd = v
        .get("cwd")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned);
    let branch = v
        .get("branch")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned);
    let mut shared_context_files = Vec::new();
    let mut context_files = Vec::new();
    let mut seen = BTreeSet::new();
    for p in &shared.context_files {
        if seen.insert(p.clone()) {
            shared_context_files.push(p.clone());
        }
    }
    for p in parse_string_list(v.get("context_files")) {
        if seen.insert(p.clone()) {
            context_files.push(p);
        }
    }
    let depends_on = parse_string_list(v.get("depends_on"));
    let produces = parse_string_list(v.get("produces"));
    let verify = if parse_unit_verify {
        execution_graph::parse_verify_recipe(v.get("verify"))?
    } else {
        None
    };
    let default_calls = match mode {
        SubagentMode::Explore => DEFAULT_EXPLORE_MAX_CALLS,
        SubagentMode::Worker | SubagentMode::Root => DEFAULT_WORKER_MAX_CALLS,
    };
    let max_calls = v
        .get("max_calls")
        .or_else(|| v.get("maxCalls"))
        .and_then(Value::as_u64)
        .filter(|&n| n > 0)
        .or(shared.max_calls)
        .unwrap_or(default_calls)
        .min(MAX_SUBAGENT_CALLS);

    Ok(SubagentSpec {
        label,
        prompt,
        mode,
        model,
        reasoning_effort,
        cwd,
        worktree,
        auto_merge,
        branch,
        shared_context_files,
        context_files,
        auto_context: v
            .get("auto_context")
            .and_then(Value::as_bool)
            .or(shared.auto_context)
            .unwrap_or(true),
        depends_on,
        produces,
        verify,
        max_calls,
    })
}

fn parse_batch(args: &Value) -> Result<ParsedBatch> {
    let shared = SharedTaskDefaults {
        mode: args
            .get("mode")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned),
        model: args
            .get("model")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned),
        reasoning_effort: args
            .get("reasoning_effort")
            .or_else(|| args.get("effort"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned),
        worktree: args.get("worktree").and_then(Value::as_bool),
        auto_merge: args.get("auto_merge").and_then(Value::as_bool),
        context_files: parse_string_list(args.get("context_files")),
        auto_context: args.get("auto_context").and_then(Value::as_bool),
        max_calls: args
            .get("max_calls")
            .or_else(|| args.get("maxCalls"))
            .and_then(Value::as_u64)
            .filter(|&n| n > 0),
    };
    let specs = if let Some(arr) = args.get("tasks").and_then(Value::as_array) {
        ensure!(!arr.is_empty(), "subagent 'tasks' array cannot be empty");
        ensure!(
            arr.len() <= MAX_GRAPH_UNITS,
            "subagent accepts at most {MAX_GRAPH_UNITS} units per call"
        );
        arr.iter()
            .enumerate()
            .map(|(i, v)| parse_one_spec(v, i, &shared, true))
            .collect::<Result<Vec<_>>>()?
    } else {
        vec![parse_one_spec(
            args,
            0,
            &SharedTaskDefaults::default(),
            false,
        )?]
    };
    let contract = args.get("contract").filter(|v| !v.is_null()).cloned();
    let verify = execution_graph::parse_verify_recipe(args.get("verify"))?;
    let graph_units: Vec<GraphUnit> = specs
        .iter()
        .enumerate()
        .map(|(i, s)| GraphUnit {
            index: i,
            name: s.label.clone(),
            depends_on: s.depends_on.clone(),
        })
        .collect();
    let plan = execution_graph::validate_and_score(&graph_units)?;
    Ok(ParsedBatch {
        specs,
        contract,
        verify,
        plan,
    })
}

#[derive(Clone, Copy)]
pub(super) struct ModelOverrides<'a> {
    pub global: Option<&'a str>,
    pub worker: Option<&'a str>,
    pub fast: Option<&'a str>,
}

impl ModelOverrides<'_> {
    pub(super) fn resolve(self, role: SubagentMode, parent: &str) -> (String, &'static str) {
        self.resolve_with(role, parent, |key| std::env::var(key).ok())
    }

    fn resolve_with(
        self,
        role: SubagentMode,
        parent: &str,
        env: impl Fn(&str) -> Option<String>,
    ) -> (String, &'static str) {
        fn clean(v: Option<&str>) -> Option<String> {
            v.map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
        }
        let setting = |key| clean(env(key).as_deref());
        match role {
            SubagentMode::Worker => {
                if let Some(m) = clean(self.worker) {
                    return if m.eq_ignore_ascii_case("parent") {
                        (parent.into(), "parent (/worker-model)")
                    } else {
                        (m, "custom (/worker-model)")
                    };
                }
                if let Some(m) = setting("GAP_WORKER_MODEL") {
                    return if m.eq_ignore_ascii_case("parent") {
                        (parent.into(), "env (GAP_WORKER_MODEL=parent)")
                    } else {
                        (m, "env (GAP_WORKER_MODEL)")
                    };
                }
            }
            SubagentMode::Explore => {
                if let Some(m) = clean(self.fast) {
                    return (m, "custom (/fast-model)");
                }
                if let Some(m) = setting("GAP_FAST_MODEL") {
                    return (m, "env (GAP_FAST_MODEL)");
                }
                if let Some(m) = setting("GAP_EXPLORE_MODEL") {
                    return (m, "env (GAP_EXPLORE_MODEL)");
                }
            }
            SubagentMode::Root => {}
        }
        if let Some(m) = clean(self.global) {
            return (
                m,
                if role == SubagentMode::Root {
                    "custom (/subagent-model)"
                } else {
                    "global (/subagent-model)"
                },
            );
        }
        if let Some(m) = setting("GAP_SUBAGENT_MODEL") {
            return (m, "env (GAP_SUBAGENT_MODEL)");
        }
        (parent.into(), "active model")
    }
}

#[test]
fn roles_inherit_parent_only_after_specific_and_global_defaults() {
    let settings = ModelOverrides {
        global: None,
        worker: None,
        fast: None,
    };
    for role in [SubagentMode::Worker, SubagentMode::Explore] {
        assert_eq!(
            settings.resolve_with(role, "endpoint/main", |_| None),
            ("endpoint/main".into(), "active model")
        );
        assert_eq!(
            settings.resolve_with(role, "endpoint/main", |key| (key == "GAP_SUBAGENT_MODEL")
                .then(|| "shared".into())),
            ("shared".into(), "env (GAP_SUBAGENT_MODEL)")
        );
    }
}

#[test]
fn role_overrides_precede_global_and_report_the_selected_source() {
    let settings = ModelOverrides {
        global: Some(" global "),
        worker: Some(" Parent "),
        fast: Some(" "),
    };
    let env = |key: &str| match key {
        "GAP_FAST_MODEL" => Some(" ".into()),
        "GAP_EXPLORE_MODEL" => Some(" legacy ".into()),
        _ => Some("other".into()),
    };
    assert_eq!(
        settings.resolve_with(SubagentMode::Worker, "main", env),
        ("main".into(), "parent (/worker-model)")
    );
    assert_eq!(
        settings.resolve_with(SubagentMode::Explore, "main", env),
        ("legacy".into(), "env (GAP_EXPLORE_MODEL)")
    );
    assert_eq!(
        settings.resolve_with(SubagentMode::Explore, "main", |_| None),
        ("global".into(), "global (/subagent-model)")
    );
    assert_eq!(
        settings
            .resolve_with(SubagentMode::Explore, "main", |_| Some("fast".into()))
            .0,
        "fast"
    );
}

fn qualify_for_parent(chosen: String, parent: &ParentSubagentCtx) -> String {
    if parent.provider.kind() == crate::provider::types::ProviderKind::Custom
        && !chosen.contains('/')
        && let Some((endpoint, _)) = parent.parent_model.split_once('/')
    {
        return format!("{endpoint}/{chosen}");
    }
    chosen
}

fn pick_model(spec: &SubagentSpec, parent: &ParentSubagentCtx) -> String {
    if let Some(ref explicit) = spec.model {
        let trimmed = explicit.trim();
        if !trimmed.is_empty() {
            return qualify_for_parent(trimmed.to_owned(), parent);
        }
    }
    let overrides = ModelOverrides {
        global: parent.parent_subagent_models.subagent.as_deref(),
        worker: parent.parent_subagent_models.worker.as_deref(),
        fast: parent.parent_subagent_models.fast.as_deref(),
    };
    qualify_for_parent(overrides.resolve(spec.mode, &parent.parent_model).0, parent)
}

/// Resolve explicit task > environment > configured role effort > parent without an adaptive effort tier.
fn select_reasoning_effort(
    task: Option<&str>,
    env: Option<&str>,
    configured: Option<&str>,
    parent: Option<&str>,
    provider: crate::provider::types::ProviderKind,
    model: &str,
) -> Option<String> {
    let requested = [task, env, configured]
        .into_iter()
        .flatten()
        .map(str::trim)
        .find(|value| !value.is_empty());
    let level = match requested.map(str::to_ascii_lowercase) {
        Some(level) if level != "inherit" => level,
        _ => parent?.trim().to_ascii_lowercase(),
    };
    match level.as_str() {
        "" | "default" => None,
        "off" | "none" => Some("off".into()),
        _ => Some(crate::model_default::clamp_thinking_level(
            provider, model, &level,
        )),
    }
}

/// Short bounded warmup cap before releasing sibling subagents 2..N in an
/// initial wave so sibling #1 lands first and warms the shared prompt-cache
/// prefix. Siblings are released immediately once sibling #1 receives its first
/// server event, or when this cap elapses.
fn sibling_warmup_stagger(initial_ready: usize, env_ms: Option<&str>) -> std::time::Duration {
    if initial_ready <= 1 {
        return std::time::Duration::ZERO;
    }
    let ms = match env_ms.map(str::trim).filter(|s| !s.is_empty()) {
        Some(raw) => match raw.parse::<u64>() {
            Ok(0) => 0,
            Ok(v) => v.min(5_000),
            Err(_) => 2_500,
        },
        None => 2_500,
    };
    std::time::Duration::from_millis(ms)
}

/// Event-driven sibling warmup latch. Sibling #0 calls `signal()` on its first
/// model response event (or on drop via `WarmupSignalGuard` so waiters never hang).
#[derive(Clone)]
struct SiblingWarmupGate {
    tx: watch::Sender<bool>,
    rx: watch::Receiver<bool>,
}

impl SiblingWarmupGate {
    fn new() -> Self {
        let (tx, rx) = watch::channel(false);
        Self { tx, rx }
    }

    fn signal(&self) {
        let _ = self.tx.send_if_modified(|ready| {
            if *ready {
                false
            } else {
                *ready = true;
                true
            }
        });
    }

    async fn wait(&self, cap: std::time::Duration, cancel: &mut watch::Receiver<bool>) {
        if cap.is_zero() || *self.rx.borrow() || *cancel.borrow() {
            return;
        }
        let mut rx = self.rx.clone();
        let wait_ready = async {
            while !*rx.borrow() {
                if rx.changed().await.is_err() {
                    break;
                }
            }
        };
        tokio::select! {
            _ = wait_ready => {}
            _ = tokio::time::sleep(cap) => {}
            _ = cancel.changed() => {}
        }
    }
}

struct WarmupSignalGuard(Option<SiblingWarmupGate>);

impl WarmupSignalGuard {
    fn signal(&mut self) {
        if let Some(gate) = self.0.take() {
            gate.signal();
        }
    }
}

impl Drop for WarmupSignalGuard {
    fn drop(&mut self) {
        self.signal();
    }
}

fn subagent_cache_route_id(parent_session_id: &str, mode: SubagentMode) -> String {
    let mode_tag = match mode {
        SubagentMode::Explore => "explore",
        SubagentMode::Worker => "worker",
        SubagentMode::Root => "root",
    };
    format!("{parent_session_id}-{mode_tag}")
}

fn sanitize_branch_part(raw: &str) -> String {
    let mut out: String = raw
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.') {
                c
            } else {
                '-'
            }
        })
        .collect();
    while out.contains("--") {
        out = out.replace("--", "-");
    }
    out.trim_matches(['-', '.']).to_owned()
}

fn git_command(root: &Path) -> std::process::Command {
    let mut cmd = std::process::Command::new("git");
    super::secrets::strip(&mut cmd);
    cmd.current_dir(root);
    for key in [
        "GIT_DIR",
        "GIT_COMMON_DIR",
        "GIT_WORK_TREE",
        "GIT_INDEX_FILE",
        "GIT_OBJECT_DIRECTORY",
        "GIT_NAMESPACE",
    ] {
        cmd.env_remove(key);
    }
    cmd
}

fn run_git(dir: &Path, args: &[&str]) -> Result<String> {
    let out = git_command(dir)
        .args(args)
        .output()
        .with_context(|| format!("Failed to run git {:?}", args))?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr).trim().to_owned();
        bail!("git {} failed: {stderr}", args.join(" "));
    }
    Ok(String::from_utf8(out.stdout)?
        .trim_end_matches(['\r', '\n'])
        .to_owned())
}

fn run_git_with_identity(dir: &Path, args: &[&str]) -> Result<String> {
    let mut full = vec![
        "-c",
        "user.name=gap-harness",
        "-c",
        "user.email=gap-harness@local",
    ];
    full.extend_from_slice(args);
    run_git(dir, &full)
}

fn worktree_parent(temp: &Path) -> Result<PathBuf> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::{DirBuilderExt, MetadataExt};
        // SAFETY: geteuid has no arguments and cannot fail.
        let uid = unsafe { libc::geteuid() };
        let root = temp.join(format!("gap-harness-worktrees-{uid}"));
        if let Err(e) = std::fs::DirBuilder::new().mode(0o700).create(&root)
            && e.kind() != std::io::ErrorKind::AlreadyExists
        {
            return Err(e.into());
        }
        let meta = std::fs::symlink_metadata(&root)?;
        ensure!(
            meta.is_dir() && meta.uid() == uid && meta.mode() & 0o077 == 0,
            "Refusing unsafe worktree directory {}",
            root.display()
        );
        Ok(root)
    }
    #[cfg(not(unix))]
    {
        let root = temp.join("gap-harness-worktrees");
        std::fs::create_dir_all(&root)?;
        Ok(root)
    }
}

fn create_worktree(
    base_dir: &Path,
    label: &str,
    custom_branch: Option<&str>,
) -> Result<WorktreeHandle> {
    let repo_root = PathBuf::from(run_git(base_dir, &["rev-parse", "--show-toplevel"])?);
    ensure!(repo_root.is_absolute(), "invalid repository root");
    let cwd_prefix = base_dir
        .canonicalize()?
        .strip_prefix(repo_root.canonicalize()?)?
        .to_owned();
    let base_commit = full_head(&repo_root)?;
    let parent_ref = parent_branch(&repo_root)?;
    let short_id = &uuid::Uuid::new_v4().simple().to_string()[..8];
    let clean_label = sanitize_branch_part(label);
    let suffix = if clean_label.is_empty() {
        short_id.to_owned()
    } else {
        format!("{clean_label}-{short_id}")
    };
    let branch = custom_branch
        .map(ToOwned::to_owned)
        .unwrap_or_else(|| format!("gap-sub/{suffix}"));
    run_git(
        &repo_root,
        &["check-ref-format", &format!("refs/heads/{branch}")],
    )?;
    let wt_parent = worktree_parent(&std::env::temp_dir())?;
    let path = wt_parent.join(format!("wt-{suffix}"));
    let path_str = path.to_str().context("Non-UTF8 worktree path")?;
    run_git(
        &repo_root,
        &["worktree", "add", "-b", &branch, path_str, &base_commit],
    )
    .with_context(|| {
        format!(
            "worktree creation failed for {branch} at {}",
            path.display()
        )
    })?;
    let git_dir = linked_git_dir(&path).with_context(|| {
        format!(
            "cannot identify created worktree; retained {branch} at {}",
            path.display()
        )
    })?;
    Ok(WorktreeHandle {
        cwd_prefix,
        parent_ref,
        git_dir,
        repo_root,
        path,
        branch,
        base_commit,
    })
}

fn normalized_outline_signatures(outline: &str) -> Vec<&str> {
    outline
        .lines()
        .filter_map(|line| {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                return None;
            }
            Some(
                trimmed
                    .split_once(" | ")
                    .map(|(_, decl)| decl.trim())
                    .unwrap_or(trimmed),
            )
        })
        .collect()
}

fn outline_unchanged_from_git(root: &Path, base_ref: &str, rel: &str, current: &str) -> bool {
    let spec = format!("{base_ref}:{rel}");
    let Ok(out) = git_command(root).args(["show", &spec]).output() else {
        return false;
    };
    if !out.status.success() {
        return false;
    }
    let Ok(old_text) = std::str::from_utf8(&out.stdout) else {
        return false;
    };
    let old_outline = crate::agent::fs_tools::extract_outline(old_text, Path::new(rel));
    normalized_outline_signatures(&old_outline) == normalized_outline_signatures(current)
}

fn collect_changed_outlines(
    worktree_path: &Path,
    changed_files: &[String],
    base_ref: Option<&str>,
) -> Option<Value> {
    let mut map = serde_json::Map::new();
    let mut total_chars = 0usize;
    let git_ref = base_ref.or_else(|| worktree_path.join(".git").exists().then_some("HEAD"));
    for rel in changed_files.iter().take(MAX_OUTLINE_FILES) {
        if total_chars >= MAX_OUTLINE_TOTAL_CHARS {
            break;
        }
        let Some(outline) = changed_file_outline(&worktree_path.join(rel)) else {
            continue;
        };
        if let Some(base) = git_ref
            && outline_unchanged_from_git(worktree_path, base, rel, &outline)
        {
            continue;
        }
        let clipped = crate::agent::shell::truncate_middle(
            outline.trim(),
            (MAX_OUTLINE_TOTAL_CHARS - total_chars).min(800),
        );
        total_chars += clipped.chars().count();
        map.insert(rel.clone(), Value::String(clipped));
    }
    if map.is_empty() {
        None
    } else {
        Some(Value::Object(map))
    }
}

/// Enforces a batch-wide outline budget across collected worker results so
/// multi-worker `wait`/`run` payloads never flood the parent context with
/// redundant symbol tables.
pub(crate) fn trim_batch_outlines(results: &mut [Value]) {
    let mut total_files = 0usize;
    let mut total_chars = 0usize;
    for res in results.iter_mut() {
        let Some(Value::Object(map)) = res.get_mut("outlines") else {
            continue;
        };
        let mut kept = serde_json::Map::new();
        for (path, val) in map.iter() {
            if total_files >= MAX_BATCH_OUTLINE_FILES || total_chars >= MAX_BATCH_OUTLINE_CHARS {
                break;
            }
            let Some(text) = val.as_str() else {
                continue;
            };
            let rem = MAX_BATCH_OUTLINE_CHARS - total_chars;
            if rem < 80 {
                break;
            }
            let target = rem.min(600);
            let clipped = if text.chars().count() <= target {
                text.to_owned()
            } else {
                // Account for the middle truncation marker so total stays strictly within budget.
                let mut s =
                    crate::agent::shell::truncate_middle(text, target.saturating_sub(48).max(40));
                if s.chars().count() > rem {
                    s = s.chars().take(rem).collect();
                }
                s
            };
            total_chars += clipped.chars().count();
            total_files += 1;
            kept.insert(path.clone(), Value::String(clipped));
        }
        if kept.is_empty() {
            if let Some(obj) = res.as_object_mut() {
                obj.remove("outlines");
            }
        } else {
            *map = kept;
        }
    }
}

fn parent_branch(repo: &Path) -> Result<String> {
    // Unlike a failing symbolic-ref, detached HEAD is a valid creation state.
    run_git(repo, &["rev-parse", "--symbolic-full-name", "HEAD"])
}

fn linked_git_dir(path: &Path) -> Result<PathBuf> {
    ensure!(
        path.join(".git").symlink_metadata()?.is_file(),
        "expected linked worktree"
    );
    Ok(PathBuf::from(run_git(path, &["rev-parse", "--absolute-git-dir"])?).canonicalize()?)
}

fn full_head(dir: &Path) -> Result<String> {
    let oid = run_git(dir, &["rev-parse", "--verify", "HEAD^{commit}"])?;
    ensure!(
        matches!(oid.len(), 40 | 64) && oid.bytes().all(|b| b.is_ascii_hexdigit()),
        "invalid HEAD in {}",
        dir.display()
    );
    Ok(oid)
}

impl WorktreeHandle {
    fn retained(&self, reason: &str) -> Value {
        json!({
            "branch": self.branch, "worktree_path": self.path, "base_commit": self.base_commit,
            "cleaned_up": false, "error": reason,
        })
    }

    fn inspect(&self) -> Result<(String, String)> {
        // Git would otherwise discover an enclosing repository on a missing .git.
        let dir = &self.path;
        ensure!(
            linked_git_dir(dir)? == self.git_dir,
            "worktree registration changed"
        );
        worktree_merge::ensure_idle(&self.git_dir)?;
        ensure!(
            parent_branch(&self.repo_root)? == self.parent_ref,
            "parent branch changed"
        );
        run_git(
            &self.repo_root,
            &["merge-base", "--is-ancestor", &self.base_commit, "HEAD"],
        )
        .context("parent HEAD no longer descends from worktree base")?;
        let top = run_git(dir, &["rev-parse", "--show-toplevel"])?;
        ensure!(
            std::fs::canonicalize(top)? == dir.canonicalize()?,
            "worktree root changed"
        );
        let common = |p: &Path| -> Result<PathBuf> {
            Ok(p.join(run_git(p, &["rev-parse", "--git-common-dir"])?)
                .canonicalize()?)
        };
        ensure!(
            common(dir)? == common(&self.repo_root)?,
            "worktree repository changed"
        );
        let reference = format!("refs/heads/{}", self.branch);
        let registered = run_git(&self.repo_root, &["worktree", "list", "--porcelain", "-z"])?;
        let owner = format!("branch {reference}");
        ensure!(
            registered.split('\0').filter(|line| *line == owner).count() == 1,
            "worker branch has missing or multiple checkouts"
        );
        ensure!(
            run_git(dir, &["symbolic-ref", "HEAD"])? == reference,
            "worktree branch changed"
        );
        let head = full_head(dir)?;
        ensure!(
            run_git(&self.repo_root, &["rev-parse", "--verify", &reference])? == head,
            "worktree ref changed"
        );
        run_git(
            dir,
            &["merge-base", "--is-ancestor", &self.base_commit, &head],
        )
        .context("worktree HEAD no longer descends from its base")?;
        let status = run_git(
            dir,
            &[
                "status",
                "--porcelain",
                "--untracked-files=all",
                "--ignore-submodules=none",
            ],
        )?;
        Ok((head, status))
    }

    fn check_clean(&self, expected: &str) -> Result<()> {
        let (head, status) = self.inspect()?;
        ensure!(
            head == expected && status.is_empty(),
            "worktree changed since completion"
        );
        Ok(())
    }

    fn cleanup(&self, expected: &str) -> Result<()> {
        self.check_clean(expected)?;
        // Removal may discard ignored files even without --force. Don't guess
        // whether such files are reproducible; cache cleanup already ran.
        ensure!(
            run_git(
                &self.path,
                &["ls-files", "--others", "--ignored", "--exclude-standard"]
            )?
            .is_empty(),
            "worktree contains ignored files"
        );
        run_git(
            &self.repo_root,
            &["merge-base", "--is-ancestor", expected, "HEAD"],
        )?;
        let path = self.path.to_str().context("non-UTF8 worktree path")?;
        // Refuse cleanup when the index can conceal tracked modifications.
        let flags = run_git(&self.path, &["ls-files", "-v", "-z"])?;
        ensure!(
            flags.split_terminator('\0').all(|s| s.starts_with("H ")),
            "worktree has skip-worktree, assume-unchanged or unmerged entries"
        );
        run_git(&self.repo_root, &["worktree", "remove", path])?;
        ensure!(
            !self.path.try_exists()? && !self.git_dir.try_exists()?,
            "worktree removal incomplete"
        );
        // Compare-and-delete: a concurrent branch update must survive cleanup.
        run_git(
            &self.repo_root,
            &[
                "update-ref",
                "--no-deref",
                "-d",
                &format!("refs/heads/{}", self.branch),
                expected,
            ],
        )
        .context("worktree removed but branch cleanup failed")?;
        Ok(())
    }
}

type Finalized = (Value, Option<PendingMerge>, Option<Value>);

fn finalize_worktree(
    wt: &WorktreeHandle,
    worker_name: &str,
    auto_merge: bool,
    status: RunStatus,
    cancel: &watch::Receiver<bool>,
    parent_cancel: &watch::Receiver<bool>,
) -> Finalized {
    let eligible =
        || status == RunStatus::Completed && !*cancel.borrow() && !*parent_cancel.borrow();
    let finish = || -> Result<Finalized> {
        ensure!(
            eligible(),
            "worker did not complete or was cancelled; retained for inspection"
        );
        wt.inspect()?;
        worktree_cache::clean_transient_worktree_artifacts(&wt.path)?;
        let (mut head, mut changes) = wt.inspect()?;
        if auto_merge && !changes.is_empty() {
            ensure!(eligible(), "cancelled before staging");
            run_git(&wt.path, &["add", "-A"])?;
            let msg = format!("subagent({worker_name}): apply changes");
            ensure!(eligible(), "cancelled before commit");
            run_git_with_identity(&wt.path, &["commit", "-q", "-m", &msg])?;
            (head, changes) = wt.inspect()?;
            ensure!(changes.is_empty(), "worktree changed during auto-commit");
        }
        ensure!(eligible(), "cancelled during finalization");
        let committed = head != wt.base_commit;
        if !committed && changes.is_empty() {
            wt.cleanup(&head)?;
            return Ok((
                json!({"branch":wt.branch,"cleaned_up":true,"changes":false}),
                None,
                None,
            ));
        }
        let mut info = json!({
            "branch": wt.branch, "worktree_path": wt.path, "base_commit": wt.base_commit,
            "head_commit": head, "committed": committed, "dirty": !changes.is_empty(),
            "cleaned_up": false,
        });
        if !changes.is_empty() {
            info["uncommitted_status"] = json!(changes);
        }
        let mut args = vec!["diff", "--stat"];
        let range = format!("{}..{head}", wt.base_commit);
        if committed {
            args.push(&range);
        }
        let stat = run_git(&wt.path, &args)?;
        if !stat.is_empty() {
            info["diff_stat"] = json!(stat);
        }
        let changed_files: Vec<String> = if committed {
            run_git(&wt.path, &["diff", "--name-only", "-z", &range])?
                .split_terminator('\0')
                .map(str::to_owned)
                .collect()
        } else {
            Vec::new()
        };
        if !changed_files.is_empty() {
            info["changed_files"] = json!(changed_files);
        }
        let outlines = collect_changed_outlines(&wt.path, &changed_files, Some(&wt.base_commit));
        ensure!(eligible(), "cancelled before merge handoff");
        let pending = (auto_merge && committed && changes.is_empty()).then(|| PendingMerge {
            worker_name: worker_name.into(),
            worktree: wt.clone(),
            head,
            changed_files,
            cancel: cancel.clone(),
            parent_cancel: parent_cancel.clone(),
        });
        Ok((info, pending, outlines))
    };
    finish().unwrap_or_else(|e| (wt.retained(&format!("{e:#}")), None, None))
}

/// Single admission point for synchronous, DAG, wait and reactive merges.
pub fn apply_pending_merge(
    result: &mut Value,
    pending: PendingMerge,
    channels: &ChannelHub,
    current: &watch::Receiver<bool>,
) -> bool {
    let _guard = GIT_MERGE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let wt = &pending.worktree;
    let cancelled =
        || *pending.cancel.borrow() || *pending.parent_cancel.borrow() || *current.borrow();
    let merge = if result["status"] != "completed" || cancelled() {
        Err((false, "Worker did not complete or was cancelled".to_owned()))
    } else {
        wt.check_clean(&pending.head)
            .map_err(|err| (false, format!("{err:#}")))
            .and_then(|()| {
                worktree_merge::merge_parent(
                    &wt.repo_root,
                    &pending.head,
                    &pending.worker_name,
                    cancelled,
                )
            })
    };
    let info = &mut result["worktree"];
    info["auto_merged"] = json!(merge.is_ok());
    if let Err((conflict, err)) = merge {
        info["merge_conflict"] = json!(conflict);
        info["merge_error"] = json!(err);
        if result["status"] == "completed" {
            result["status"] = json!(if cancelled() { "cancelled" } else { "failed" });
        }
        return false;
    }
    match wt.cleanup(&pending.head) {
        Ok(()) => info["cleaned_up"] = json!(true),
        Err(err) => info["cleanup_error"] = json!(format!("{err:#}")),
    }
    channels.record_merged_files(&pending.changed_files);
    let mut file_preview = pending
        .changed_files
        .iter()
        .take(6)
        .cloned()
        .collect::<Vec<_>>()
        .join(", ");
    if pending.changed_files.len() > 6 {
        file_preview.push_str(&format!(
            ", ... (+{} more)",
            pending.changed_files.len() - 6
        ));
    }
    channels.push_workspace_event(format!(
        "auto-merged worker '{}' ({} file(s): {})",
        pending.worker_name,
        pending.changed_files.len(),
        file_preview
    ));
    true
}

#[allow(clippy::too_many_arguments)]
async fn run_one_subagent(
    spec: SubagentSpec,
    base_cwd: PathBuf,
    parent: ParentSubagentCtx,
    cancel_rx: watch::Receiver<bool>,
    worker_id: Option<String>,
    ui_id: String,
    contract: Option<Value>,
    upstream: Vec<UpstreamArtifact>,
    shared_workspace_concurrent: bool,
    warmup_signal: Option<SiblingWarmupGate>,
) -> AsyncWorkerOutcome {
    let mut warmup_guard = WarmupSignalGuard(warmup_signal);
    let started = Instant::now();
    let mode_label = match spec.mode {
        SubagentMode::Explore => "explore",
        SubagentMode::Worker | SubagentMode::Root => "worker",
    }
    .to_owned();
    let model = pick_model(&spec, &parent);
    let emit_status = |status: SubagentStatus, action: String, tool_calls: u64, done: bool| {
        emit_subagent_activity(
            parent.events.as_ref(),
            SubagentActivity {
                id: ui_id.clone(),
                name: spec.label.clone(),
                mode: mode_label.clone(),
                model: model.clone(),
                status,
                action: action.clone(),
                tool_calls,
                elapsed_ms: done.then(|| started.elapsed().as_millis() as u64),
                prompt: (!done).then(|| spec.prompt.clone()),
                detail_line: Some(action),
                ..Default::default()
            },
        );
    };
    emit_status(SubagentStatus::Running, "starting…".into(), 0, false);

    let target_dir = match spec.cwd.as_deref() {
        Some(raw) => resolve_path(&base_cwd, raw),
        None => base_cwd.clone(),
    };
    if !target_dir.is_dir() {
        let err = format!("Working directory does not exist: {}", target_dir.display());
        emit_status(
            SubagentStatus::Failed,
            format!("failed: {}", compact_clip(&err, 60)),
            0,
            true,
        );
        return AsyncWorkerOutcome {
            result: json!({
                "name": spec.label,
                "status": "failed",
                "error": err,
            }),
            pending_merge: None,
            pending_verify: None,
            elapsed_s: 0.0,
        };
    }

    let worktree = if spec.worktree {
        emit_status(
            SubagentStatus::Running,
            "creating worktree…".into(),
            0,
            false,
        );
        match create_worktree(&target_dir, &spec.label, spec.branch.as_deref()) {
            Ok(wt) => Some(wt),
            Err(e) => {
                let err = format!("Failed to create git worktree: {e:#}");
                emit_status(
                    SubagentStatus::Failed,
                    format!("failed: {}", compact_clip(&err, 60)),
                    0,
                    true,
                );
                return AsyncWorkerOutcome {
                    result: json!({
                        "name": spec.label,
                        "status": "failed",
                        "error": err,
                    }),
                    pending_merge: None,
                    pending_verify: None,
                    elapsed_s: 0.0,
                };
            }
        }
    } else {
        None
    };

    let run_cwd = worktree
        .as_ref()
        .map(|w| w.path.join(&w.cwd_prefix))
        .unwrap_or_else(|| target_dir.clone());
    let sub_dir = parent.parent_session_path.with_extension("subagents");
    let _ = std::fs::create_dir_all(&sub_dir);
    let sub_id = format!(
        "{}-{}",
        sanitize_branch_part(&spec.label),
        &uuid::Uuid::new_v4().simple().to_string()[..8]
    );
    let session_path = sub_dir.join(format!("{sub_id}.jsonl"));
    let session = match SessionStore::open_at(session_path) {
        Ok(s) => s,
        Err(e) => {
            let err = format!("Cannot create subagent session: {e:#}");
            emit_status(
                SubagentStatus::Failed,
                format!("failed: {}", compact_clip(&err, 60)),
                0,
                true,
            );
            let wt_info = worktree
                .as_ref()
                .map(|wt| wt.retained("worker startup failed"));
            return AsyncWorkerOutcome {
                result: json!({
                    "name": spec.label,
                    "status": "failed",
                    "error": err,
                    "worktree": wt_info,
                }),
                pending_merge: None,
                pending_verify: None,
                elapsed_s: 0.0,
            };
        }
    };

    let mut child = match AgentRuntime::new_subagent(
        run_cwd.clone(),
        model.clone(),
        session,
        spec.mode,
        parent.depth + 1,
        parent.parent_env_context.clone(),
        spec.max_calls,
    ) {
        Ok(rt) => rt,
        Err(e) => {
            let err = format!("Cannot initialize subagent runtime: {e:#}");
            emit_status(
                SubagentStatus::Failed,
                format!("failed: {}", compact_clip(&err, 60)),
                0,
                true,
            );
            let wt_info = worktree
                .as_ref()
                .map(|wt| wt.retained("worker startup failed"));
            return AsyncWorkerOutcome {
                result: json!({
                    "name": spec.label,
                    "status": "failed",
                    "error": err,
                    "worktree": wt_info,
                }),
                pending_merge: None,
                pending_verify: None,
                elapsed_s: 0.0,
            };
        }
    };
    child.prompt_cache_key = Some(subagent_cache_route_id(
        &parent.parent_session_id,
        spec.mode,
    ));
    child.constraints = parent.constraints.clone();
    child.mcp_servers = std::sync::Arc::clone(&parent.mcp_servers);
    child.context_window = if model == parent.parent_model {
        parent.parent_context_window
    } else {
        crate::model_default::ModelDefault::context_window_for(None, parent.provider.kind(), &model)
    };
    child.reasoning_effort = select_reasoning_effort(
        spec.reasoning_effort.as_deref(),
        std::env::var("GAP_SUBAGENT_EFFORT").ok().as_deref(),
        parent.parent_subagent_models.effective_effort(spec.mode),
        parent.parent_reasoning_effort.as_deref(),
        parent.provider.kind(),
        &model,
    );
    child.telemetry = parent.channels.telemetry().clone();
    child.actor_name = spec.label.clone();
    child.unit_verify = spec.verify.clone();
    child.unit_produces = spec.produces.clone();

    let capsule = parent.context_broker.compose_subagent_prompt(
        &spec.prompt,
        &spec.shared_context_files,
        &spec.context_files,
        spec.auto_context,
        contract.as_ref(),
        &upstream,
        &run_cwd,
        &target_dir,
        spec.worktree,
    );
    // Pre-populate the child's FileViewTracker with untruncated files verified
    // against run_cwd so direct edits (including whole-file `content` rewrites)
    // work on Turn 1 without false "never been read" rejections while retaining
    // full hash staleness protection.
    if !capsule.full_disk_views.is_empty() {
        let mut views = child.views.lock().unwrap_or_else(|e| e.into_inner());
        for (path, bytes) in &capsule.full_disk_views {
            views.record_preloaded(path, bytes);
        }
    }
    let inherited_files = capsule.inherited_files;
    // Keep request text out of file discovery: only the assignment may
    // implicitly preload paths. The explicit assignment stays last.
    let mut final_prompt = capsule.prompt;
    if !parent.parent_request.is_empty() && !spec.prompt.contains(parent.parent_request.as_ref()) {
        final_prompt = format!(
            "<parent_request>\n{}\n</parent_request>\n\nApply only the task requirements relevant to the assignment below; ignore parent orchestration directives (e.g. using subagents or other units' deliverables). Later user instructions take precedence.\n\n{final_prompt}",
            parent.parent_request
        );
    }
    if spec.worktree && spec.auto_merge {
        final_prompt = format!(
            "[Harness: isolated auto_merge worktree — use relative paths inside your working directory; the harness automatically removes transient caches (e.g. __pycache__), commits, and merges your changes.]\n\n{final_prompt}"
        );
    } else if spec.worktree {
        final_prompt = format!(
            "[Harness: isolated git worktree — use relative paths inside your working directory so all edits stay isolated in this worktree.]\n\n{final_prompt}"
        );
    }

    let (ev_tx, mut ev_rx) = mpsc::unbounded_channel();
    let channels_for_telemetry = parent.channels.clone();
    let parent_events_for_child = parent.events.clone();
    let ui_id_for_child = ui_id.clone();
    let label_for_child = spec.label.clone();
    let mode_for_child = mode_label.clone();
    let model_for_child = model.clone();
    let mut collector_warmup = WarmupSignalGuard(warmup_guard.0.take());
    let usage_collector = tokio::spawn(async move {
        #[derive(PartialEq, Eq)]
        enum Phase {
            Idle,
            Thinking,
            Writing,
            Tool,
        }
        let mut total = Usage::default();
        let mut requests = 0u64;
        let mut tool_calls = 0u64;
        let mut last_error: Option<String> = None;
        let mut phase = Phase::Idle;
        let emit_child = |action: String, calls: u64, detail_line: Option<String>| {
            emit_subagent_activity(
                parent_events_for_child.as_ref(),
                SubagentActivity {
                    id: ui_id_for_child.clone(),
                    name: label_for_child.clone(),
                    mode: mode_for_child.clone(),
                    model: model_for_child.clone(),
                    status: SubagentStatus::Running,
                    action,
                    tool_calls: calls,
                    elapsed_ms: None,
                    detail_line,
                    ..Default::default()
                },
            );
        };
        while let Some(ev) = ev_rx.recv().await {
            match ev {
                AgentEvent::ExecutionTiming {
                    phase: "model_ttft",
                    ..
                } => {
                    collector_warmup.signal();
                }
                AgentEvent::Usage { usage, .. } => {
                    collector_warmup.signal();
                    total.add(&usage);
                    requests += 1;
                }
                AgentEvent::ThinkingDelta(_) => {
                    collector_warmup.signal();
                    if phase != Phase::Thinking {
                        phase = Phase::Thinking;
                        emit_child("thinking…".into(), tool_calls, None);
                    }
                }
                AgentEvent::TextDelta(_) => {
                    collector_warmup.signal();
                    if phase != Phase::Writing {
                        phase = Phase::Writing;
                        emit_child("writing response…".into(), tool_calls, None);
                    }
                }
                AgentEvent::ToolCallStart { name, args, .. } => {
                    collector_warmup.signal();
                    phase = Phase::Tool;
                    let action = format_subagent_tool_action(&name, &args);
                    if let Some(ref wid) = worker_id {
                        channels_for_telemetry.update_worker_activity(
                            wid,
                            tool_calls,
                            action.clone(),
                        );
                    }
                    let log = format!("▶ {action}");
                    emit_child(action, tool_calls, Some(log));
                }
                AgentEvent::ToolCallEnd {
                    name,
                    is_error,
                    output_preview,
                    ..
                } => {
                    tool_calls += 1;
                    phase = Phase::Idle;
                    let status = if is_error { "err" } else { "ok" };
                    let icon = if is_error { "✗" } else { "✓" };
                    if let Some(ref wid) = worker_id {
                        channels_for_telemetry.update_worker_activity(
                            wid,
                            tool_calls,
                            format!("last: {name} ({status})"),
                        );
                    }
                    let log = if is_error && !output_preview.trim().is_empty() {
                        format!(
                            "{icon} {name}: {}",
                            compact_clip(output_preview.trim(), 120)
                        )
                    } else {
                        format!("{icon} {name}")
                    };
                    emit_child(format!("{icon} {name} · thinking…"), tool_calls, Some(log));
                }
                AgentEvent::Retry(note) => {
                    phase = Phase::Idle;
                    let msg = format!("retrying: {}", compact_clip(&note, 60));
                    emit_child(msg.clone(), tool_calls, Some(msg));
                }
                AgentEvent::Error { message: e, .. } => {
                    let msg = format!("error: {}", compact_clip(&e, 60));
                    emit_child(msg.clone(), tool_calls, Some(msg));
                    last_error = Some(e);
                }
                _ => {}
            }
        }
        (total, requests, tool_calls, last_error)
    });

    let direct_ignored = if worktree.is_none() {
        Some(crate::gap::evidence::ignored_directories(&base_cwd))
    } else {
        None
    };
    let pre_direct_snap = direct_ignored
        .as_ref()
        .map(|ignored| crate::gap::workspace::Workspace::capture(&base_cwd, ignored));

    let run_res =
        Box::pin(child.run_turn(&parent.provider, final_prompt, ev_tx, cancel_rx.clone())).await;
    parent
        .provider
        .release_session_ws(&child.session.session_id);
    let (usage, requests, tool_calls, last_error) = usage_collector
        .await
        .unwrap_or_else(|_| (Usage::default(), 0, 0, None));

    let answer = extract_last_assistant_text(&child.session);
    let direct_modified: Vec<String> = if worktree.is_none() {
        let raw_mods = collect_session_edited_paths(&child.session.entries);
        let base_canon = std::fs::canonicalize(&base_cwd).unwrap_or_else(|_| base_cwd.clone());
        let mut tool_rels = Vec::new();
        for p in raw_mods {
            let abs = resolve_path(&run_cwd, &p);
            let abs_canon = std::fs::canonicalize(&abs).unwrap_or(abs);
            if let Ok(rel) = abs_canon.strip_prefix(&base_canon) {
                let norm = rel.to_string_lossy().replace('\\', "/");
                if !norm.is_empty() && !tool_rels.contains(&norm) {
                    tool_rels.push(norm);
                }
            }
        }
        let mut workspace_changes = tool_rels.clone();
        if let (Some(pre_snap), Some(ignored)) = (pre_direct_snap.as_ref(), direct_ignored.as_ref())
        {
            let post_snap = crate::gap::workspace::Workspace::capture(&base_cwd, ignored);
            for changed in pre_snap.changes(&post_snap) {
                let norm = changed.to_string_lossy().replace('\\', "/");
                if !norm.is_empty() && !workspace_changes.contains(&norm) {
                    workspace_changes.push(norm);
                }
            }
        }
        if !workspace_changes.is_empty() {
            parent.channels.record_merged_files(&workspace_changes);
        }
        // When multiple writers share the same workspace concurrently (async
        // start or concurrent worktree=false batches), a directory snapshot
        // diff includes edits from siblings and the parent. Keep those in
        // parent evidence tracking above, but attribute only this worker's own
        // edit/write paths to its `modified_files` and `outlines`.
        if shared_workspace_concurrent {
            tool_rels
        } else {
            workspace_changes
        }
    } else {
        Vec::new()
    };
    let (wt_info, pending_merge, mut outlines) = match worktree.as_ref() {
        Some(wt) => {
            emit_status(
                SubagentStatus::Running,
                if spec.auto_merge {
                    "merging worktree…".into()
                } else {
                    "finalizing worktree…".into()
                },
                tool_calls,
                false,
            );
            let (mut info, mut pending, outs) = finalize_worktree(
                wt,
                &spec.label,
                spec.auto_merge,
                run_res.as_ref().copied().unwrap_or(RunStatus::Failed),
                &cancel_rx,
                &parent.parent_cancel,
            );
            if let Some(merge) = pending.as_mut() {
                let parent = base_cwd.canonicalize().unwrap_or_else(|_| base_cwd.clone());
                let root = wt
                    .repo_root
                    .canonicalize()
                    .unwrap_or_else(|_| wt.repo_root.clone());
                for file in &mut merge.changed_files {
                    let absolute = root.join(&*file);
                    *file = absolute
                        .strip_prefix(&parent)
                        .unwrap_or(&absolute)
                        .to_string_lossy()
                        .replace('\\', "/");
                }
                if !merge.changed_files.is_empty() {
                    info["changed_files"] = json!(merge.changed_files);
                }
            }
            (Some(info), pending, outs)
        }
        None => {
            let outs = if !direct_modified.is_empty() {
                collect_changed_outlines(&base_cwd, &direct_modified, None)
            } else {
                None
            };
            (None, None, outs)
        }
    };
    if outlines.is_none() && !spec.produces.is_empty() {
        outlines = collect_changed_outlines(&run_cwd, &spec.produces, None);
    }
    let elapsed_s = (started.elapsed().as_secs_f64() * 10.0).round() / 10.0;

    let (status_str, error_msg) = match run_res {
        Ok(RunStatus::Completed) => ("completed", None),
        Ok(RunStatus::BudgetExhausted) => ("budget_exhausted", last_error),
        Ok(RunStatus::Cancelled) => ("cancelled", Some("cancelled".into())),
        Ok(RunStatus::Interrupted) => ("interrupted", last_error),
        Ok(RunStatus::Failed) | Ok(RunStatus::Running) => ("failed", last_error),
        Err(e) => ("failed", Some(format!("{e:#}"))),
    };

    let mut evidence = child.gate.tracker.evidence_receipt(&run_cwd);
    let stats = collect_session_evidence_stats(&child.session.entries);
    if let Some(obj) = evidence.as_object_mut() {
        obj.insert("files_read".into(), json!(stats.files_read));
        obj.insert("grep_truncated".into(), json!(stats.grep_truncated));
        obj.insert("bash_calls".into(), json!(stats.bash_calls));
    }

    let mut out = json!({
        "name": spec.label,
        "mode": match spec.mode {
            SubagentMode::Explore => "explore",
            SubagentMode::Worker | SubagentMode::Root => "worker",
        },
        "model": model,
        "status": status_str,
        "elapsed_s": elapsed_s,
        "requests": requests,
        "tool_calls": tool_calls,
        "max_calls": spec.max_calls,
        "input_tokens": usage.input_tokens,
        "output_tokens": usage.output_tokens,
        "cached_tokens": usage.cached_tokens,
        "evidence": evidence,
        "result": answer,
    });
    if let Some(uv) = child.last_unit_verify.take() {
        out["unit_verify"] = uv;
    }
    if !inherited_files.is_empty() {
        out["inherited_context_files"] = json!(inherited_files);
    }
    if !direct_modified.is_empty() {
        out["modified_files"] = json!(direct_modified);
    }
    if let Some(err) = error_msg {
        out["error"] = json!(err);
    }
    if let Some(wt) = wt_info {
        if let Some(error) = wt.get("error")
            && status_str == "completed"
        {
            out["status"] = json!(if *cancel_rx.borrow() || *parent.parent_cancel.borrow() {
                "cancelled"
            } else {
                "failed"
            });
            out["error"] = error.clone();
        }
        out["worktree"] = wt;
    }
    if let Some(outs) = outlines {
        out["outlines"] = outs;
    }
    let final_status_str = out["status"].as_str().unwrap_or("completed");
    let changed_count = pending_merge
        .as_ref()
        .map(|m| m.changed_files.len())
        .unwrap_or(direct_modified.len());
    let (final_status, final_action) = match final_status_str {
        "completed" => (
            SubagentStatus::Completed,
            if changed_count > 0 {
                format!("done ({changed_count} file(s))")
            } else {
                "done".into()
            },
        ),
        "cancelled" => (SubagentStatus::Cancelled, "cancelled".into()),
        _ => {
            let err = out["error"].as_str().unwrap_or(final_status_str);
            (
                SubagentStatus::Failed,
                format!("failed: {}", compact_clip(err, 60)),
            )
        }
    };
    let final_modified = pending_merge
        .as_ref()
        .map(|m| m.changed_files.clone())
        .unwrap_or_else(|| direct_modified.clone());
    let final_error = out["error"].as_str().map(str::to_owned);
    let final_result = (!answer.trim().is_empty()).then(|| compact_clip(&answer, 16_000));
    emit_subagent_activity(
        parent.events.as_ref(),
        SubagentActivity {
            id: ui_id.clone(),
            name: spec.label.clone(),
            mode: mode_label.clone(),
            model: model.clone(),
            status: final_status,
            action: final_action.clone(),
            tool_calls,
            elapsed_ms: Some(started.elapsed().as_millis() as u64),
            prompt: Some(spec.prompt.clone()),
            detail_line: Some(final_action),
            result: final_result,
            error: final_error,
            modified_files: final_modified,
            tokens: Some((usage.input_tokens, usage.output_tokens, usage.cached_tokens)),
        },
    );
    AsyncWorkerOutcome {
        result: out,
        pending_merge,
        pending_verify: None,
        elapsed_s,
    }
}

fn extract_last_assistant_text(session: &SessionStore) -> String {
    let mut texts: Vec<&str> = Vec::new();
    for entry in &session.entries {
        if let crate::agent::session::SessionPayload::Message {
            message: ChatMessage::Assistant { content, .. },
        } = &entry.payload
        {
            let trimmed = content.trim();
            if !trimmed.is_empty() {
                texts.push(content.as_str());
            }
        }
    }
    let Some(&last) = texts.last() else {
        return String::new();
    };
    let last_chars = last.trim().chars().count();
    // If the final turn is only a brief closing confirmation while an earlier
    // assistant message carried the substantive report, preserve both so the
    // parent agent does not lose key findings.
    if last_chars < 240 && texts.len() >= 2 {
        if let Some(&substantive) = texts[..texts.len() - 1].iter().rev().find(|t| {
            let n = t.trim().chars().count();
            n >= 240 && n > last_chars.saturating_mul(2)
        }) {
            return format!("{substantive}\n\n{last}");
        }
    }
    last.to_owned()
}

struct SessionEvidenceStats {
    files_read: usize,
    grep_truncated: usize,
    bash_calls: usize,
}

fn collect_session_evidence_stats(
    entries: &[crate::agent::session::SessionEntry],
) -> SessionEvidenceStats {
    use crate::agent::session::SessionPayload;
    let mut read_paths = BTreeSet::new();
    let mut grep_truncated = 0usize;
    let mut bash_calls = 0usize;
    for entry in entries {
        match &entry.payload {
            SessionPayload::Message {
                message: ChatMessage::Assistant { tool_calls, .. },
            } => {
                for call in tool_calls {
                    match call.name.as_str() {
                        "read" => {
                            if let Ok(args) = serde_json::from_str::<Value>(&call.arguments)
                                && let Some(p) = args.get("path").and_then(Value::as_str)
                                && !p.trim().is_empty()
                            {
                                read_paths.insert(p.trim().to_owned());
                            }
                        }
                        "bash" => bash_calls += 1,
                        _ => {}
                    }
                }
            }
            SessionPayload::Message {
                message:
                    ChatMessage::Tool {
                        tool_name, content, ..
                    },
            } if tool_name == "grep" => {
                let lower = content.to_ascii_lowercase();
                if lower.contains("truncated")
                    || lower.contains("limit reached")
                    || lower.contains("more matches")
                    || lower.contains("omitted")
                {
                    grep_truncated += 1;
                }
            }
            _ => {}
        }
    }
    SessionEvidenceStats {
        files_read: read_paths.len(),
        grep_truncated,
        bash_calls,
    }
}

fn collect_session_edited_paths(entries: &[crate::agent::session::SessionEntry]) -> Vec<String> {
    use crate::agent::session::SessionPayload;
    let mut paths = Vec::new();
    let mut calls = &[][..];
    for (index, entry) in entries.iter().enumerate() {
        match &entry.payload {
            SessionPayload::Message {
                message: ChatMessage::Assistant { tool_calls, .. },
            } => calls = tool_calls.as_slice(),
            SessionPayload::Message {
                message:
                    ChatMessage::Tool {
                        tool_call_id,
                        tool_name,
                        content,
                        is_error,
                        ..
                    },
            } if matches!(tool_name.as_str(), "edit" | "write") => {
                let applied =
                    !*is_error || crate::gap::evidence::split_verification(content).is_some();
                if !applied {
                    continue;
                }
                let Some(call) = calls
                    .iter()
                    .find(|c| c.id == *tool_call_id && c.name == *tool_name)
                else {
                    continue;
                };
                let Ok(args) = serde_json::from_str::<Value>(&call.arguments) else {
                    continue;
                };
                let mut args = if !args["retry"].is_null() {
                    let Ok(resolved) = crate::agent::edit_retry::resolve(&entries[..index], &args)
                    else {
                        continue;
                    };
                    resolved
                } else {
                    args
                };
                crate::agent::edit::generated::recover_targets(&mut args, content);
                for p in crate::gap::evidence::write_edit_paths(&args) {
                    if !paths.iter().any(|existing| existing == p) {
                        paths.push(p.to_owned());
                    }
                }
            }
            SessionPayload::WorkerChanges { paths: merged } => {
                for p in merged {
                    if !paths.iter().any(|existing| existing == p) {
                        paths.push(p.clone());
                    }
                }
            }
            _ => {}
        }
    }
    paths
}

#[allow(clippy::too_many_arguments)]
fn run_one_subagent_boxed(
    spec: SubagentSpec,
    base_cwd: PathBuf,
    parent: ParentSubagentCtx,
    cancel_rx: watch::Receiver<bool>,
    worker_id: Option<String>,
    ui_id: String,
    contract: Option<Value>,
    upstream: Vec<UpstreamArtifact>,
    shared_workspace_concurrent: bool,
    warmup_signal: Option<SiblingWarmupGate>,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = AsyncWorkerOutcome> + Send>> {
    Box::pin(run_one_subagent(
        spec,
        base_cwd,
        parent,
        cancel_rx,
        worker_id,
        ui_id,
        contract,
        upstream,
        shared_workspace_concurrent,
        warmup_signal,
    ))
}

struct GraphExecutionResult {
    outcomes: Vec<AsyncWorkerOutcome>,
    verification: Option<Value>,
    pending_verify: Option<VerificationRecipe>,
}

pub enum ParentSubagentActionResult {
    Wait {
        outcomes: Vec<AsyncWorkerOutcome>,
        still_running: usize,
    },
    Run {
        outcomes: Vec<AsyncWorkerOutcome>,
        verification: Option<Value>,
        pending_verify: Option<VerificationRecipe>,
    },
}

fn build_upstream_artifact(spec: &SubagentSpec, result: &Value) -> UpstreamArtifact {
    let status = result
        .get("status")
        .and_then(Value::as_str)
        .unwrap_or("completed")
        .to_owned();
    let mut changed_files: Vec<String> = result
        .pointer("/worktree/changed_files")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(ToOwned::to_owned)
                .collect()
        })
        .unwrap_or_default();
    if changed_files.is_empty() {
        changed_files = spec.produces.clone();
    }
    let outlines = result.get("outlines").cloned();
    let summary = result
        .get("result")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    UpstreamArtifact {
        unit_name: spec.label.clone(),
        status,
        changed_files,
        outlines,
        summary,
    }
}

/// Only a successful unit can unlock dependent work. The speculative path
/// deliberately leaves the pending merge to the accepted tool batch.
fn settle_graph_unit(
    outcome: &mut AsyncWorkerOutcome,
    merge_on_complete: bool,
    channels: &ChannelHub,
    cancel: &watch::Receiver<bool>,
) -> bool {
    if merge_on_complete && let Some(pending) = outcome.pending_merge.take() {
        return apply_pending_merge(&mut outcome.result, pending, channels, cancel);
    }
    outcome.result["status"] == "completed" && !*cancel.borrow()
}

/// Critical-Path DAG executor: dispatches ready units sorted by descending remaining
/// critical-path depth `L(i)` up to the configured concurrency, auto-merges completed
/// worktrees so downstream waves branch from updated HEAD, unlocks dependents with
/// zero parent round-trips, and optionally runs a post-merge authorized `verify` recipe.
async fn execute_batch_graph(
    batch: ParsedBatch,
    cwd: PathBuf,
    parent: ParentSubagentCtx,
    cancel_rx: watch::Receiver<bool>,
    merge_on_complete: bool,
    progress_worker_id: Option<String>,
) -> GraphExecutionResult {
    let n = batch.specs.len();
    let max_conc = crate::config::ExecutionConfig::from_env().concurrency;
    let mut outcomes: Vec<Option<AsyncWorkerOutcome>> = (0..n).map(|_| None).collect();
    let mut artifacts: HashMap<usize, UpstreamArtifact> = HashMap::new();
    let mut unit_ok: Vec<Option<bool>> = vec![None; n];
    let mut remaining_deps: Vec<usize> = batch.plan.dep_indices.iter().map(Vec::len).collect();
    let mut ready: Vec<usize> = (0..n).filter(|&i| remaining_deps[i] == 0).collect();
    let ui_ids: Vec<String> = (0..n)
        .map(|_| format!("s-{}", &uuid::Uuid::new_v4().simple().to_string()[..8]))
        .collect();
    for (idx, spec) in batch.specs.iter().enumerate() {
        if remaining_deps[idx] > 0 {
            let deps: Vec<&str> = batch.plan.dep_indices[idx]
                .iter()
                .map(|&d| batch.specs[d].label.as_str())
                .collect();
            let mode = match spec.mode {
                SubagentMode::Explore => "explore",
                SubagentMode::Worker | SubagentMode::Root => "worker",
            };
            emit_subagent_activity(
                parent.events.as_ref(),
                SubagentActivity {
                    id: ui_ids[idx].clone(),
                    name: spec.label.clone(),
                    mode: mode.into(),
                    model: pick_model(spec, &parent),
                    status: SubagentStatus::Queued,
                    action: format!("waiting on {}", deps.join(", ")),
                    tool_calls: 0,
                    elapsed_ms: None,
                    prompt: Some(spec.prompt.clone()),
                    detail_line: Some(format!("waiting on {}", deps.join(", "))),
                    ..Default::default()
                },
            );
        }
    }
    let mut running_names: HashMap<usize, String> = HashMap::new();
    let mut done_count: usize = 0;

    let mut join_set: JoinSet<(usize, AsyncWorkerOutcome)> = JoinSet::new();

    let sort_ready = |list: &mut Vec<usize>, priorities: &[u32]| {
        list.sort_by(|&a, &b| priorities[b].cmp(&priorities[a]).then_with(|| a.cmp(&b)));
    };
    sort_ready(&mut ready, &batch.plan.priorities);

    let direct_workers = batch
        .specs
        .iter()
        .filter(|s| !s.worktree && s.mode == SubagentMode::Worker)
        .count();
    let shared_workspace_concurrent = progress_worker_id.is_some()
        || direct_workers > 1
        || parent.channels.running_worker_count() > 0;
    let initial_stagger = sibling_warmup_stagger(
        ready.len().min(max_conc),
        std::env::var("GAP_SUBAGENT_STAGGER_MS").ok().as_deref(),
    );
    let warmup_gate = (!initial_stagger.is_zero()).then(SiblingWarmupGate::new);
    let mut initial_spawned = 0usize;
    let spawn_ready = |ready: &mut Vec<usize>,
                       join_set: &mut JoinSet<(usize, AsyncWorkerOutcome)>,
                       running_names: &mut HashMap<usize, String>,
                       artifacts: &HashMap<usize, UpstreamArtifact>,
                       initial_wave: bool,
                       initial_spawned: &mut usize| {
        while join_set.len() < max_conc && !ready.is_empty() {
            let idx = ready.remove(0);
            let spec = batch.specs[idx].clone();
            let upstream: Vec<UpstreamArtifact> = batch.plan.dep_indices[idx]
                .iter()
                .filter_map(|dep_i| artifacts.get(dep_i).cloned())
                .collect();
            running_names.insert(idx, spec.label.clone());
            let cwd_buf = cwd.clone();
            let parent_clone = parent.clone();
            let mut cancel = cancel_rx.clone();
            let contract = batch.contract.clone();
            let ui_id = ui_ids[idx].clone();
            let is_warmup_leader = initial_wave && *initial_spawned == 0;
            let wait_for_warmup = initial_wave && *initial_spawned > 0;
            let gate = warmup_gate.clone();
            if initial_wave {
                *initial_spawned += 1;
            }
            join_set.spawn(async move {
                let signal_gate = if is_warmup_leader { gate.clone() } else { None };
                if wait_for_warmup
                    && let Some(ref g) = gate
                    && !*cancel.borrow()
                {
                    let route = subagent_cache_route_id(&parent_clone.parent_session_id, spec.mode);
                    let prewarm = parent_clone.provider.prewarm_ws(&route);
                    let wait = g.wait(initial_stagger, &mut cancel);
                    tokio::join!(prewarm, wait);
                }
                let outcome = run_one_subagent_boxed(
                    spec,
                    cwd_buf,
                    parent_clone,
                    cancel,
                    None,
                    ui_id,
                    contract,
                    upstream,
                    shared_workspace_concurrent,
                    signal_gate,
                )
                .await;
                (idx, outcome)
            });
        }
    };

    spawn_ready(
        &mut ready,
        &mut join_set,
        &mut running_names,
        &artifacts,
        true,
        &mut initial_spawned,
    );
    if let Some(ref wid) = progress_worker_id {
        let active: Vec<String> = running_names.values().cloned().collect();
        parent.channels.update_worker_activity(
            wid,
            done_count as u64,
            format!("{done_count}/{n} done; running: {}", active.join(", ")),
        );
    }

    let mut join_errors: Vec<String> = Vec::new();
    while let Some(joined) = join_set.join_next().await {
        let (idx, mut outcome) = match joined {
            Ok(pair) => pair,
            Err(err) => {
                // Record panic/abort error instead of discarding it silently.
                join_errors.push(err.to_string());
                continue;
            }
        };
        running_names.remove(&idx);
        done_count += 1;

        let clean = settle_graph_unit(
            &mut outcome,
            merge_on_complete,
            &parent.channels,
            &cancel_rx,
        );
        unit_ok[idx] = Some(clean);
        artifacts.insert(
            idx,
            build_upstream_artifact(&batch.specs[idx], &outcome.result),
        );
        outcomes[idx] = Some(outcome);

        // Unlock downstream units whose dependencies all settled.
        let mut queue_check: Vec<usize> = batch.plan.dependents[idx].clone();
        while let Some(dep_target) = queue_check.pop() {
            if outcomes[dep_target].is_some() {
                continue;
            }
            if remaining_deps[dep_target] > 0 {
                remaining_deps[dep_target] -= 1;
            }
            if remaining_deps[dep_target] == 0 {
                let failed_dep = batch.plan.dep_indices[dep_target]
                    .iter()
                    .find(|&&d| unit_ok[d] != Some(true))
                    .map(|&d| batch.specs[d].label.clone());
                if let Some(bad_name) = failed_dep {
                    unit_ok[dep_target] = Some(false);
                    done_count += 1;
                    let mode = match batch.specs[dep_target].mode {
                        SubagentMode::Explore => "explore",
                        SubagentMode::Worker | SubagentMode::Root => "worker",
                    };
                    emit_subagent_activity(
                        parent.events.as_ref(),
                        SubagentActivity {
                            id: ui_ids[dep_target].clone(),
                            name: batch.specs[dep_target].label.clone(),
                            mode: mode.into(),
                            model: pick_model(&batch.specs[dep_target], &parent),
                            status: SubagentStatus::Skipped,
                            action: format!("skipped ({bad_name} failed)"),
                            tool_calls: 0,
                            elapsed_ms: Some(0),
                            prompt: Some(batch.specs[dep_target].prompt.clone()),
                            detail_line: Some(format!("skipped ({bad_name} failed)")),
                            error: Some(format!(
                                "Skipped because upstream dependency '{bad_name}' failed or had a merge conflict"
                            )),
                            ..Default::default()
                        },
                    );
                    outcomes[dep_target] = Some(AsyncWorkerOutcome {
                        result: json!({
                            "name": batch.specs[dep_target].label,
                            "status": "skipped",
                            "error": format!("Skipped because upstream dependency '{bad_name}' failed or had a merge conflict"),
                        }),
                        pending_merge: None,
                        pending_verify: None,
                        elapsed_s: 0.0,
                    });
                    // Propagate skip downstream.
                    for &next_child in &batch.plan.dependents[dep_target] {
                        queue_check.push(next_child);
                    }
                } else {
                    ready.push(dep_target);
                }
            }
        }

        sort_ready(&mut ready, &batch.plan.priorities);
        if !*cancel_rx.borrow() {
            spawn_ready(
                &mut ready,
                &mut join_set,
                &mut running_names,
                &artifacts,
                false,
                &mut initial_spawned,
            );
        }
        if let Some(ref wid) = progress_worker_id {
            let active: Vec<String> = running_names.values().cloned().collect();
            let detail = if active.is_empty() {
                format!("{done_count}/{n} done")
            } else {
                format!("{done_count}/{n} done; running: {}", active.join(", "))
            };
            parent
                .channels
                .update_worker_activity(wid, done_count as u64, detail);
        }
    }

    let final_outcomes: Vec<AsyncWorkerOutcome> = outcomes
        .into_iter()
        .enumerate()
        .map(|(i, opt)| {
            opt.unwrap_or_else(|| {
                let mode = match batch.specs[i].mode {
                    SubagentMode::Explore => "explore",
                    SubagentMode::Worker | SubagentMode::Root => "worker",
                };
                let emit_missing = |status: SubagentStatus, action: &str| {
                    emit_subagent_activity(
                        parent.events.as_ref(),
                        SubagentActivity {
                            id: ui_ids[i].clone(),
                            name: batch.specs[i].label.clone(),
                            mode: mode.into(),
                            model: pick_model(&batch.specs[i], &parent),
                            status,
                            action: action.into(),
                            tool_calls: 0,
                            elapsed_ms: Some(0),
                            prompt: Some(batch.specs[i].prompt.clone()),
                            detail_line: Some(action.into()),
                            error: Some(action.into()),
                            ..Default::default()
                        },
                    );
                };
                if running_names.contains_key(&i) {
                    emit_missing(SubagentStatus::Failed, "aborted unexpectedly");
                    let detail = if join_errors.is_empty() {
                        "Subagent task panicked or aborted unexpectedly".to_owned()
                    } else {
                        format!(
                            "Subagent task panicked or aborted unexpectedly: {}",
                            join_errors.join("; ")
                        )
                    };
                    AsyncWorkerOutcome {
                        result: json!({
                            "name": batch.specs[i].label,
                            "status": "failed",
                            "error": detail,
                        }),
                        pending_merge: None,
                        pending_verify: None,
                        elapsed_s: 0.0,
                    }
                } else if !join_errors.is_empty() && !*cancel_rx.borrow() {
                    emit_missing(SubagentStatus::Skipped, "skipped (upstream aborted)");
                    AsyncWorkerOutcome {
                        result: json!({"name":batch.specs[i].label,"status":"skipped","error":"Upstream subagent panicked or aborted"}),
                        pending_merge:None,pending_verify:None,elapsed_s:0.0,
                    }
                } else {
                    emit_missing(SubagentStatus::Cancelled, "cancelled");
                    AsyncWorkerOutcome {
                        result: json!({
                            "name": batch.specs[i].label,
                            "status": "cancelled",
                            "error": "Not started due to cancellation",
                        }),
                        pending_merge: None,
                        pending_verify: None,
                        elapsed_s: 0.0,
                    }
                }
            })
        })
        .collect();

    // Hand off optional post-merge VerificationRecipe to the parent runtime so
    // live evidence, persisted budget reservation, and pre-verify
    // workspace baseline are enforced right before executing the shell command.
    let (verification, pending_verify) = if let Some(ref recipe) = batch.verify {
        let all_clean = unit_ok.iter().all(|&ok| ok == Some(true));
        if !all_clean {
            (
                Some(json!({
                    "command": recipe.command,
                    "skipped": true,
                    "reason": "Skipped because one or more units did not complete or merge cleanly",
                })),
                None,
            )
        } else if *cancel_rx.borrow() {
            (
                Some(json!({
                    "command": recipe.command,
                    "skipped": true,
                    "reason": "Cancelled before verification",
                })),
                None,
            )
        } else {
            (None, Some(recipe.clone()))
        }
    } else {
        (None, None)
    };

    GraphExecutionResult {
        outcomes: final_outcomes,
        verification,
        pending_verify,
    }
}

#[cfg(test)]
/// Finalize deferred outcomes (running serialized `auto_merge` if requested) and format JSON.
pub fn finalize_outcomes(
    mut outcomes: Vec<AsyncWorkerOutcome>,
    channels: &ChannelHub,
    cancel_rx: &watch::Receiver<bool>,
) -> Result<String> {
    let mut results = Vec::with_capacity(outcomes.len());
    for outcome in &mut outcomes {
        if let Some(pending) = outcome.pending_merge.take() {
            apply_pending_merge(&mut outcome.result, pending, channels, cancel_rx);
        }
        results.push(outcome.result.clone());
    }
    if results.len() == 1 {
        Ok(serde_json::to_string_pretty(&results[0])?)
    } else {
        Ok(serde_json::to_string_pretty(
            &json!({ "results": results }),
        )?)
    }
}

pub async fn execute_parent_owned(
    call_id: &str,
    args: &Value,
    cwd: &Path,
    parent: &ParentSubagentCtx,
    mut cancel_rx: watch::Receiver<bool>,
    events: Option<&mpsc::UnboundedSender<AgentEvent>>,
) -> Result<ParentSubagentActionResult> {
    ensure!(
        parent.depth < 1,
        "Nested subagent calls are disabled; execute the assigned task directly."
    );
    let action = args
        .get("action")
        .and_then(Value::as_str)
        .unwrap_or("run")
        .trim()
        .to_ascii_lowercase();

    match action.as_str() {
        "wait" => {
            let ids = parse_string_list(args.get("ids"));
            let filter = (!ids.is_empty()).then_some(ids.as_slice());
            let wait_all = args
                .get("wait_all")
                .and_then(Value::as_bool)
                .unwrap_or(true);
            let timeout_secs = args.get("timeout").and_then(Value::as_u64).unwrap_or(300);
            if let Some(tx) = events {
                let _ = tx.send(AgentEvent::ToolProgress {
                    id: call_id.to_owned(),
                    tail: "Waiting for async subagent worker(s)...".into(),
                });
            }
            let (mut outcomes, still_running) = parent
                .channels
                .wait_workers(filter, wait_all, timeout_secs, &mut cancel_rx)
                .await?;
            for outcome in &mut outcomes {
                if let Some(pending) = outcome.pending_merge.take() {
                    apply_pending_merge(&mut outcome.result, pending, &parent.channels, &cancel_rx);
                }
            }
            Ok(ParentSubagentActionResult::Wait {
                outcomes,
                still_running,
            })
        }
        "run" => {
            let batch = parse_batch(args)?;
            let count = batch.specs.len();
            if let Some(tx) = events {
                let names: Vec<&str> = batch.specs.iter().map(|s| s.label.as_str()).collect();
                let _ = tx.send(AgentEvent::ToolProgress {
                    id: call_id.to_owned(),
                    tail: format!(
                        "Running {count} in-process subagent(s): {}",
                        names.join(", ")
                    ),
                });
            }
            let graph_res = execute_batch_graph(
                batch,
                cwd.to_path_buf(),
                parent.clone(),
                cancel_rx,
                true,
                None,
            )
            .await;
            Ok(ParentSubagentActionResult::Run {
                outcomes: graph_res.outcomes,
                verification: graph_res.verification,
                pending_verify: graph_res.pending_verify,
            })
        }
        other => bail!("Parent-owned subagent execution does not support action '{other}'."),
    }
}

/// Judge completed/collected outcomes, not start acknowledgements or status snapshots.
pub(super) fn result_is_error(result: &Value) -> bool {
    let status_bad = result["status"].as_str().is_some_and(|s| s != "completed");
    let worktree = &result["worktree"];
    status_bad
        || !result["error"].is_null()
        || !worktree["merge_error"].is_null()
        || worktree["merge_conflict"] == true
        || result["results"]
            .as_array()
            .is_some_and(|children| children.iter().any(result_is_error))
}

pub async fn execute(
    call_id: &str,
    args: &Value,
    cwd: &Path,
    parent: &ParentSubagentCtx,
    cancel_rx: watch::Receiver<bool>,
    events: Option<&mpsc::UnboundedSender<AgentEvent>>,
) -> Result<ToolOutput> {
    ensure!(
        parent.depth < 1,
        "Nested subagent calls are disabled; execute the assigned task directly."
    );
    let action = args
        .get("action")
        .and_then(Value::as_str)
        .unwrap_or("run")
        .trim()
        .to_ascii_lowercase();

    let result = match action.as_str() {
        "status" | "cancel" => {
            let ids = parse_string_list(args.get("ids"));
            let filter = (!ids.is_empty()).then_some(ids.as_slice());
            if action == "status" {
                parent.channels.worker_status_json(filter)
            } else {
                parent.channels.cancel_workers(filter)
            }
        }
        "start" => {
            let batch = parse_batch(args)?;
            // If the batch uses DAG dependencies or a post-merge verification recipe,
            // run it as a single autonomous Critical-Path DAG coordinator in background
            // so waves unlock with zero parent round-trips and verification runs on merge.
            if batch.plan.has_dependencies || batch.verify.is_some() {
                let id = format!("dag-{}", &uuid::Uuid::new_v4().simple().to_string()[..8]);
                let unit_names: Vec<String> = batch.specs.iter().map(|s| s.label.clone()).collect();
                let label = format!("dag({} units)", batch.specs.len());
                let worker_cancel = parent.channels.register_worker(
                    id.clone(),
                    label.clone(),
                    "dag".into(),
                    parent.parent_model.clone(),
                );
                let cwd_buf = cwd.to_path_buf();
                let parent_clone = parent.clone();
                let id_for_task = id.clone();
                let label_for_task = label.clone();
                let started_at = Instant::now();
                tokio::spawn(async move {
                    let graph_res = execute_batch_graph(
                        batch,
                        cwd_buf,
                        parent_clone.clone(),
                        worker_cancel,
                        true,
                        Some(id_for_task.clone()),
                    )
                    .await;
                    let results: Vec<Value> =
                        graph_res.outcomes.into_iter().map(|o| o.result).collect();
                    let all_ok = results
                        .iter()
                        .all(|r| r.get("status").and_then(Value::as_str) == Some("completed"));
                    let mut payload = json!({
                        "name": label_for_task,
                        "mode": "dag",
                        "status": if all_ok { "completed" } else { "partial" },
                        "results": results,
                    });
                    if let Some(v) = graph_res.verification {
                        payload["verification"] = v;
                    }
                    let elapsed_s = (started_at.elapsed().as_secs_f64() * 10.0).round() / 10.0;
                    parent_clone.channels.complete_worker(
                        &id_for_task,
                        AsyncWorkerOutcome {
                            result: payload,
                            pending_merge: None,
                            pending_verify: graph_res.pending_verify,
                            elapsed_s,
                        },
                    );
                });
                if let Some(tx) = events {
                    let _ = tx.send(AgentEvent::ToolProgress {
                        id: call_id.to_owned(),
                        tail: format!("Started async DAG ({}): {}", id, unit_names.join(", ")),
                    });
                }
                return format_output(
                    json!({
                        "status": "started",
                        "workers": [{
                            "id": id,
                            "name": label,
                            "mode": "dag",
                            "units": unit_names,
                        }],
                    }),
                    false,
                );
            }

            let mut started = Vec::with_capacity(batch.specs.len());
            let contract = batch.contract;
            let group_id = (batch.specs.len() >= 2)
                .then(|| format!("g-{}", &uuid::Uuid::new_v4().simple().to_string()[..8]));
            let mut planned = Vec::with_capacity(batch.specs.len());
            let mut member_ids = Vec::with_capacity(batch.specs.len());
            for spec in batch.specs {
                let id = format!("w-{}", &uuid::Uuid::new_v4().simple().to_string()[..8]);
                let model = pick_model(&spec, parent);
                let mode_str = match spec.mode {
                    SubagentMode::Explore => "explore",
                    SubagentMode::Worker | SubagentMode::Root => "worker",
                }
                .to_owned();
                let worker_cancel = parent.channels.register_worker_in_group(
                    id.clone(),
                    spec.label.clone(),
                    mode_str.clone(),
                    model.clone(),
                    group_id.clone(),
                );
                member_ids.push(id.clone());
                started.push(json!({
                    "id": id,
                    "name": spec.label,
                    "mode": mode_str,
                    "model": model,
                }));
                planned.push((id, spec, worker_cancel));
            }
            if let Some(gid) = group_id.clone() {
                parent.channels.register_worker_group(gid, member_ids);
            }
            let max_conc = crate::config::ExecutionConfig::from_env().concurrency;
            let conc_sem = std::sync::Arc::new(tokio::sync::Semaphore::new(max_conc));
            let initial_stagger = sibling_warmup_stagger(
                planned.len().min(max_conc),
                std::env::var("GAP_SUBAGENT_STAGGER_MS").ok().as_deref(),
            );
            let warmup_gate = (!initial_stagger.is_zero()).then(SiblingWarmupGate::new);
            for (spawn_idx, (id, spec, mut worker_cancel)) in planned.into_iter().enumerate() {
                let cwd_buf = cwd.to_path_buf();
                let parent_clone = parent.clone();
                let id_for_task = id.clone();
                let contract_clone = contract.clone();
                let sem = std::sync::Arc::clone(&conc_sem);
                let gate = warmup_gate.clone();
                let is_warmup_leader = spawn_idx == 0;
                let wait_for_warmup = spawn_idx > 0 && spawn_idx < max_conc;
                tokio::spawn(async move {
                    let signal_gate = if is_warmup_leader { gate.clone() } else { None };
                    if wait_for_warmup
                        && let Some(ref g) = gate
                        && !*worker_cancel.borrow()
                    {
                        let route =
                            subagent_cache_route_id(&parent_clone.parent_session_id, spec.mode);
                        let prewarm = parent_clone.provider.prewarm_ws(&route);
                        let wait = g.wait(initial_stagger, &mut worker_cancel);
                        tokio::join!(prewarm, wait);
                    }
                    let permit = tokio::select! {
                        p = sem.acquire_owned() => p.ok(),
                        _ = worker_cancel.changed() => None,
                    };
                    let outcome = if permit.is_none() || *worker_cancel.borrow() {
                        AsyncWorkerOutcome {
                            result: json!({
                                "name": spec.label,
                                "status": "cancelled",
                                "error": "cancelled",
                            }),
                            pending_merge: None,
                            pending_verify: None,
                            elapsed_s: 0.0,
                        }
                    } else {
                        run_one_subagent_boxed(
                            spec,
                            cwd_buf,
                            parent_clone.clone(),
                            worker_cancel,
                            Some(id_for_task.clone()),
                            id_for_task.clone(),
                            contract_clone,
                            Vec::new(),
                            true,
                            signal_gate,
                        )
                        .await
                    };
                    drop(permit);
                    parent_clone.channels.complete_worker(&id_for_task, outcome);
                });
            }
            if let Some(tx) = events {
                let names: Vec<&str> = started.iter().filter_map(|w| w["name"].as_str()).collect();
                let _ = tx.send(AgentEvent::ToolProgress {
                    id: call_id.to_owned(),
                    tail: format!(
                        "Started {} async subagent(s): {}",
                        started.len(),
                        names.join(", ")
                    ),
                });
            }
            let mut payload = json!({
                "status": "started",
                "workers": started,
                "hint": "Continue non-overlapping work now; if no independent work remains, end your turn with no tool calls to wait at 0 tokens (completions auto-merge and wake you automatically), or call subagent(action='wait') only if you must block mid-turn.",
            });
            if let Some(gid) = group_id {
                payload["group_id"] = json!(gid);
            }
            payload
        }
        "run" | "wait" => {
            match execute_parent_owned(call_id, args, cwd, parent, cancel_rx, events).await? {
                ParentSubagentActionResult::Wait {
                    outcomes,
                    still_running,
                } => {
                    let mut results: Vec<_> = outcomes.into_iter().map(|o| o.result).collect();
                    trim_batch_outlines(&mut results);
                    json!({"collected": results.len(), "still_running": still_running, "results": results})
                }
                ParentSubagentActionResult::Run {
                    outcomes,
                    verification,
                    ..
                } => {
                    let mut results: Vec<_> = outcomes.into_iter().map(|o| o.result).collect();
                    trim_batch_outlines(&mut results);
                    if results.len() == 1 && verification.is_none() {
                        results.pop().expect("one outcome")
                    } else {
                        let mut payload = json!({ "results": results });
                        if let Some(v) = verification {
                            payload["verification"] = v;
                        }
                        payload
                    }
                }
            }
        }
        other => bail!(
            "Unknown subagent action '{other}'. Use 'run', 'start', 'status', 'wait', or 'cancel'."
        ),
    };
    let is_error = matches!(action.as_str(), "run" | "wait") && result_is_error(&result);
    format_output(result, is_error)
}

fn format_output(result: Value, is_error: bool) -> Result<ToolOutput> {
    Ok(ToolOutput {
        process: None,
        content: serde_json::to_string_pretty(&result)?,
        is_error,
        images: Vec::new(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn aggregated_outcome_detects_nested_merge_failure_not_report_text() {
        let successful = json!({"status": "completed", "result": "failed to find matches"});
        let failed = json!({"status": "completed", "worktree": {"merge_error": "merge refused"}});
        assert!(!result_is_error(&json!({"results": [successful.clone()]})));
        assert!(result_is_error(
            &json!({"status": "completed", "results": [successful, failed]})
        ));
        assert!(result_is_error(&json!({"status": "partial"})));
    }

    #[test]
    fn parses_single_and_batch_subagent_specs_with_context_files_dag_and_verify() {
        let single = parse_batch(&json!({"prompt": "find entrypoints"})).unwrap();
        assert_eq!(single.specs.len(), 1);
        assert_eq!(single.specs[0].mode, SubagentMode::Explore);
        assert_eq!(single.specs[0].max_calls, DEFAULT_EXPLORE_MAX_CALLS);
        assert!(!single.specs[0].auto_merge);
        assert!(!single.plan.has_dependencies);

        assert!(parse_batch(&json!({"prompt": "x", "mode": "explore", "worktree": true})).is_err());
        assert!(
            parse_batch(
                &json!({"prompt": "x", "mode": "worker", "worktree": false, "auto_merge": true})
            )
            .is_err()
        );
        // Omitting mode with worktree=true infers worker; omitting worktree with auto_merge=true infers worktree=true.
        let inferred = parse_batch(&json!({"prompt": "x", "auto_merge": true})).unwrap();
        assert_eq!(inferred.specs[0].mode, SubagentMode::Worker);
        assert!(inferred.specs[0].worktree);
        assert!(inferred.specs[0].auto_merge);

        let batch = parse_batch(&json!({
            "mode": "worker",
            "worktree": true,
            "context_files": ["SPEC.md"],
            "auto_merge": true,
            "contract": {"version": 1, "style": "strict"},
            "verify": {"command": "pytest -q", "timeout": 90},
            "tasks": [
                {"name": "impl-a", "prompt": "implement a", "context_files": ["a.py"], "produces": ["a.py"]},
                {"name": "impl-b", "prompt": "implement b", "depends_on": ["impl-a"], "auto_merge": false}
            ]
        }))
        .unwrap();
        assert_eq!(batch.specs.len(), 2);
        assert!(batch.plan.has_dependencies);
        assert!(batch.contract.is_some());
        assert_eq!(batch.verify.as_ref().unwrap().command, "pytest -q");
        assert_eq!(batch.specs[0].mode, SubagentMode::Worker);
        assert!(batch.specs[0].worktree);
        assert!(batch.specs[0].auto_merge);
        assert_eq!(batch.specs[0].shared_context_files, vec!["SPEC.md"]);
        assert_eq!(batch.specs[0].context_files, vec!["a.py"]);
        assert_eq!(batch.specs[0].produces, vec!["a.py"]);
        assert_eq!(batch.specs[1].depends_on, vec!["impl-a"]);
        assert!(!batch.specs[1].auto_merge);
        assert_eq!(batch.plan.priorities[0], 2);
        assert_eq!(batch.plan.priorities[1], 1);
    }

    #[test]
    fn auto_context_defaults_on_and_supports_batch_and_task_overrides() {
        assert!(parse_batch(&json!({"prompt":"check"})).unwrap().specs[0].auto_context);
        assert!(
            !parse_batch(&json!({"prompt":"check", "auto_context":false}))
                .unwrap()
                .specs[0]
                .auto_context
        );
        let specs = parse_batch(&json!({
            "auto_context": false,
            "tasks": [{"prompt":"inherit"}, {"prompt":"override", "auto_context":true}]
        }))
        .unwrap()
        .specs;
        assert!(!specs[0].auto_context);
        assert!(specs[1].auto_context);
    }

    #[test]
    fn max_calls_uses_role_defaults_inherits_top_level_and_clamps_to_ceiling() {
        let explore = parse_batch(&json!({"prompt": "scan repo"})).unwrap().specs;
        assert_eq!(explore[0].max_calls, DEFAULT_EXPLORE_MAX_CALLS);
        assert_eq!(explore[0].max_calls, 90);

        let worker = parse_batch(&json!({"prompt": "edit file", "mode": "worker"}))
            .unwrap()
            .specs;
        assert_eq!(worker[0].max_calls, DEFAULT_WORKER_MAX_CALLS);
        assert_eq!(worker[0].max_calls, 150);

        let clamped = parse_batch(&json!({"prompt": "deep audit", "max_calls": 999}))
            .unwrap()
            .specs;
        assert_eq!(clamped[0].max_calls, MAX_SUBAGENT_CALLS);
        assert_eq!(clamped[0].max_calls, 300);

        let batch = parse_batch(&json!({
            "max_calls": 160,
            "tasks": [
                {"name": "inherit", "prompt": "a"},
                {"name": "override", "prompt": "b", "max_calls": 45},
                {"name": "clamped", "prompt": "c", "max_calls": 500}
            ]
        }))
        .unwrap()
        .specs;
        assert_eq!(batch[0].max_calls, 160);
        assert_eq!(batch[1].max_calls, 45);
        assert_eq!(batch[2].max_calls, MAX_SUBAGENT_CALLS);
    }

    #[test]
    fn subagent_effort_prefers_explicit_then_environment_then_configured_then_inheritance() {
        let effort = |task, env, configured, parent| {
            select_reasoning_effort(
                task,
                env,
                configured,
                parent,
                crate::provider::types::ProviderKind::Codex,
                "gpt-5.5",
            )
        };
        assert_eq!(effort(None, None, None, None), None);
        assert_eq!(
            effort(None, None, None, Some("high")).as_deref(),
            Some("high")
        );
        assert_eq!(
            effort(None, None, Some("medium"), Some("high")).as_deref(),
            Some("medium")
        );
        assert_eq!(
            effort(None, Some("low"), Some("medium"), Some("high")).as_deref(),
            Some("low")
        );
        assert_eq!(
            effort(Some(" Medium "), Some("low"), Some("high"), Some("high")).as_deref(),
            Some("medium")
        );
        assert_eq!(
            effort(Some("inherit"), Some("low"), Some("medium"), Some("high")).as_deref(),
            Some("high")
        );
        assert_eq!(
            effort(Some("inherit"), Some("low"), Some("medium"), None),
            None
        );
        assert_eq!(
            effort(Some("off"), Some("low"), Some("medium"), Some("high")).as_deref(),
            Some("off")
        );
        assert_eq!(
            effort(Some("minimal"), None, None, None).as_deref(),
            Some("low")
        );
    }

    #[test]
    fn sibling_warmup_stagger_respects_fanout_and_env() {
        assert_eq!(sibling_warmup_stagger(1, None), std::time::Duration::ZERO);
        assert_eq!(
            sibling_warmup_stagger(3, None),
            std::time::Duration::from_millis(2_500)
        );
        assert_eq!(
            sibling_warmup_stagger(3, Some("0")),
            std::time::Duration::ZERO
        );
        assert_eq!(
            sibling_warmup_stagger(3, Some("800")),
            std::time::Duration::from_millis(800)
        );
        assert_eq!(
            sibling_warmup_stagger(3, Some("99999")),
            std::time::Duration::from_millis(5_000)
        );
    }

    #[tokio::test]
    async fn sibling_warmup_gate_releases_immediately_on_signal_or_drop() {
        let gate = SiblingWarmupGate::new();
        let (_tx, mut cancel) = watch::channel(false);
        let waiter = gate.clone();
        let started = Instant::now();
        let h = tokio::spawn(async move {
            waiter
                .wait(std::time::Duration::from_secs(5), &mut cancel)
                .await;
        });
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        gate.signal();
        h.await.unwrap();
        assert!(
            started.elapsed() < std::time::Duration::from_secs(1),
            "signaled gate must release immediately without sleeping for the cap"
        );

        let gate2 = SiblingWarmupGate::new();
        let (_tx2, mut cancel2) = watch::channel(false);
        let waiter2 = gate2.clone();
        let guard = WarmupSignalGuard(Some(gate2));
        let started2 = Instant::now();
        let h2 = tokio::spawn(async move {
            waiter2
                .wait(std::time::Duration::from_secs(5), &mut cancel2)
                .await;
        });
        drop(guard);
        h2.await.unwrap();
        assert!(started2.elapsed() < std::time::Duration::from_secs(1));
    }

    #[test]
    fn trim_batch_outlines_caps_files_and_total_chars_across_workers() {
        let mut results: Vec<Value> = (0..5)
            .map(|w| {
                let mut map = serde_json::Map::new();
                for f in 0..4 {
                    map.insert(
                        format!("w{w}_f{f}.py"),
                        json!(format!("1 | def fn_{w}_{f}():\n{}", "x".repeat(300))),
                    );
                }
                json!({ "name": format!("worker-{w}"), "outlines": Value::Object(map) })
            })
            .collect();
        trim_batch_outlines(&mut results);
        let total_files: usize = results
            .iter()
            .filter_map(|r| r.get("outlines").and_then(Value::as_object))
            .map(|m| m.len())
            .sum();
        let total_chars: usize = results
            .iter()
            .filter_map(|r| r.get("outlines").and_then(Value::as_object))
            .flat_map(|m| m.values())
            .filter_map(Value::as_str)
            .map(|s| s.chars().count())
            .sum();
        assert!(
            total_files <= MAX_BATCH_OUTLINE_FILES,
            "files={total_files}"
        );
        assert!(
            total_chars <= MAX_BATCH_OUTLINE_CHARS,
            "chars={total_chars}"
        );
        // Later workers whose budget was exhausted have `outlines` removed cleanly.
        assert!(results[4].get("outlines").is_none());
    }

    #[test]
    fn extracts_full_final_assistant_body() {
        let dir = tempfile::tempdir().unwrap();
        let mut session = SessionStore::open_at(dir.path().join("subagent.jsonl")).unwrap();
        let content = format!(
            "  {} ORIGINAL MIDDLE {}\n",
            "界".repeat(8_000),
            "界".repeat(8_000)
        );
        session
            .append(crate::agent::session::SessionPayload::Message {
                message: ChatMessage::Assistant {
                    content: content.clone(),
                    thinking: String::new(),
                    tool_calls: Vec::new(),
                    anthropic: None,
                    responses: None,
                },
            })
            .unwrap();
        assert_eq!(extract_last_assistant_text(&session), content);
    }

    #[test]
    fn worktree_auto_merge_merges_commits_extracts_outlines_and_cleans_up() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        run_git(&repo, &["init", "-q"]).unwrap();
        run_git(&repo, &["config", "user.name", "Test"]).unwrap();
        run_git(&repo, &["config", "user.email", "test@example.com"]).unwrap();
        std::fs::write(repo.join("base.py"), "BASE = 1\n").unwrap();
        run_git(&repo, &["add", "."]).unwrap();
        run_git(&repo, &["commit", "-q", "-m", "init"]).unwrap();

        let wt = create_worktree(&repo, "mod-worker", None).unwrap();
        std::fs::write(
            wt.path.join("module_a.py"),
            "class Engine:\n    def run(self):\n        return 42\n",
        )
        .unwrap();
        std::fs::create_dir_all(wt.path.join("__pycache__")).unwrap();
        std::fs::write(wt.path.join("__pycache__/module_a.cpython-312.pyc"), b"pyc").unwrap();
        std::fs::write(repo.join("base.py"), "BASE = 2\n").unwrap();
        let (_tx, rx) = watch::channel(false);
        let (mut info, pending, outlines) =
            finalize_worktree(&wt, "mod-worker", true, RunStatus::Completed, &rx, &rx);
        assert!(
            pending.is_some(),
            "dirty worktree with auto_merge should auto-commit"
        );
        let outs = outlines.expect("should extract outline");
        assert!(
            outs["module_a.py"]
                .as_str()
                .unwrap()
                .contains("class Engine")
        );

        let channels = ChannelHub::new();
        let mut res = json!({"status":"completed", "name": "mod-worker", "worktree": info.take()});
        assert!(apply_pending_merge(
            &mut res,
            pending.unwrap(),
            &channels,
            &rx
        ));
        assert_eq!(res["worktree"]["auto_merged"], true);
        assert_eq!(res["worktree"]["cleaned_up"], true);
        assert!(!wt.path.exists());
        assert!(repo.join("module_a.py").is_file());
        assert_eq!(channels.drain_merged_files(), vec!["module_a.py"]);
    }

    #[test]
    fn pick_model_respects_runtime_subagent_worker_and_fast_overrides() {
        let store = crate::provider::auth_store::AuthStore::new(
            std::env::temp_dir().join(format!("gap_subagent_pick_{}.json", std::process::id())),
        );
        let provider =
            ProviderClient::new(crate::provider::types::ProviderKind::Codex, store).unwrap();
        let (_tx, rx) = watch::channel(false);
        let mut parent = ParentSubagentCtx {
            parent_request: "test".into(),
            constraints: Default::default(),
            provider,
            parent_model: "gpt-6.2-sol".into(),
            parent_subagent_models: crate::model_default::ProviderSubagentModels {
                subagent: Some("gpt-6.2-mini".into()),
                worker: None,
                fast: Some("gpt-5.3-codex-spark".into()),
                ..Default::default()
            },
            parent_context_window: 200_000,
            parent_reasoning_effort: Some("medium".into()),
            parent_session_id: "test-session".into(),
            parent_session_path: PathBuf::from("/tmp/session.jsonl"),
            parent_env_context: String::new(),
            depth: 0,
            channels: ChannelHub::new(),
            context_broker: ContextBroker::new(),
            mcp_servers: Default::default(),
            parent_cancel: rx,
            events: None,
        };
        let make_spec = |mode: SubagentMode, model: Option<&str>| SubagentSpec {
            label: "t".into(),
            prompt: "p".into(),
            mode,
            model: model.map(str::to_owned),
            reasoning_effort: None,
            cwd: None,
            worktree: false,
            auto_merge: false,
            branch: None,
            shared_context_files: Vec::new(),
            context_files: Vec::new(),
            auto_context: true,
            depends_on: Vec::new(),
            produces: Vec::new(),
            verify: None,
            max_calls: 20,
        };

        // Explore uses fast_model over global subagent_model.
        assert_eq!(
            pick_model(&make_spec(SubagentMode::Explore, None), &parent),
            "gpt-5.3-codex-spark"
        );
        // Worker falls back to global subagent_model when worker_model is None.
        assert_eq!(
            pick_model(&make_spec(SubagentMode::Worker, None), &parent),
            "gpt-6.2-mini"
        );
        // Worker-specific model overrides global subagent_model.
        parent.parent_subagent_models.worker = Some("gpt-6.2-codex".into());
        assert_eq!(
            pick_model(&make_spec(SubagentMode::Worker, None), &parent),
            "gpt-6.2-codex"
        );
        // Worker = "parent" pins back to parent_model even when global subagent_model is set.
        parent.parent_subagent_models.worker = Some("parent".into());
        assert_eq!(
            pick_model(&make_spec(SubagentMode::Worker, None), &parent),
            "gpt-6.2-sol"
        );
        // Explicit spec.model overrides all runtime defaults.
        assert_eq!(
            pick_model(
                &make_spec(SubagentMode::Worker, Some("explicit-m")),
                &parent
            ),
            "explicit-m"
        );
        // Clearing all overrides falls back to parent_model.
        parent.parent_subagent_models = Default::default();
        assert_eq!(
            pick_model(&make_spec(SubagentMode::Explore, None), &parent),
            "gpt-6.2-sol"
        );
    }

    #[test]
    fn format_subagent_tool_action_produces_concise_single_line_labels() {
        assert_eq!(
            format_subagent_tool_action("read", &json!({"path": "/a/b/src/main.rs", "offset": 42})),
            "◈ read …/src/main.rs:42"
        );
        assert_eq!(
            format_subagent_tool_action("read", &json!({"path": "main.gd", "offset": 1})),
            "◈ read main.gd"
        );
        assert_eq!(
            format_subagent_tool_action(
                "edit",
                &json!({"files": [{"path": "a.rs"}, {"path": "b.rs"}]})
            ),
            "✎ edit 2 files"
        );
        assert_eq!(
            format_subagent_tool_action("edit", &json!({"retry": "call_123"})),
            "✎ edit retry"
        );
        assert_eq!(
            format_subagent_tool_action("bash", &json!({"command": "cargo test\n  --locked"})),
            "❯ bash cargo test --locked"
        );
        assert_eq!(
            format_subagent_tool_action(
                "grep",
                &json!({"pattern": "AgentEvent", "path": "src/tui"})
            ),
            "⌕ grep AgentEvent in src/tui"
        );
    }

    #[test]
    fn collect_session_edited_paths_tracks_edits_retries_and_skips_dry_runs() {
        use crate::agent::session::{SessionEntry, SessionPayload};
        use crate::provider::types::ToolCall;

        let mk = |id: &str, payload: SessionPayload| SessionEntry {
            id: id.into(),
            timestamp: String::new(),
            payload,
        };
        let entries = vec![
            mk(
                "e1",
                SessionPayload::Message {
                    message: ChatMessage::Assistant {
                        content: String::new(),
                        thinking: String::new(),
                        tool_calls: vec![
                            ToolCall {
                                id: "c_ok".into(),
                                name: "edit".into(),
                                arguments: json!({"path": "src/a.rs", "content": "ok"}).to_string(),
                            },
                            ToolCall {
                                id: "c_dry".into(),
                                name: "edit".into(),
                                arguments:
                                    json!({"path": "src/dry.rs", "content": "x", "dryRun": true})
                                        .to_string(),
                            },
                            ToolCall {
                                id: "c_err".into(),
                                name: "edit".into(),
                                arguments: json!({"path": "src/err.rs", "content": "x"})
                                    .to_string(),
                            },
                            ToolCall {
                                id: "c_vfail".into(),
                                name: "edit".into(),
                                arguments: json!({
                                    "files": [
                                        {"path": "src/b.rs", "content": "b"},
                                        {"path": "src/c.rs", "content": "c"}
                                    ],
                                    "verify": "cargo test"
                                })
                                .to_string(),
                            },
                        ],
                        anthropic: None,
                        responses: None,
                    },
                },
            ),
            mk(
                "e2",
                SessionPayload::Message {
                    message: ChatMessage::Tool {
                        tool_call_id: "c_ok".into(),
                        tool_name: "edit".into(),
                        content: "Created src/a.rs".into(),
                        is_error: false,
                        images: Vec::new(),
                        process: None,
                    },
                },
            ),
            mk(
                "e4",
                SessionPayload::Message {
                    message: ChatMessage::Tool {
                        tool_call_id: "c_err".into(),
                        tool_name: "edit".into(),
                        content: "Error: failed".into(),
                        is_error: true,
                        images: Vec::new(),
                        process: None,
                    },
                },
            ),
            mk(
                "e5",
                SessionPayload::Message {
                    message: ChatMessage::Tool {
                        tool_call_id: "c_vfail".into(),
                        tool_name: "edit".into(),
                        content: crate::gap::evidence::verified_edit_output(
                            true,
                            None,
                            "test failed",
                            "diff",
                        ),
                        is_error: true,
                        images: Vec::new(),
                        process: None,
                    },
                },
            ),
        ];

        assert_eq!(
            collect_session_edited_paths(&entries),
            vec!["src/a.rs", "src/b.rs", "src/c.rs"]
        );
    }

    #[test]
    fn subagents_have_full_main_tools_and_gap_gate_enabled() {
        let dir = tempfile::tempdir().unwrap();
        for mode in [SubagentMode::Explore, SubagentMode::Worker] {
            let rt = AgentRuntime::new_subagent(
                dir.path().to_path_buf(),
                "test-model".into(),
                SessionStore::open_at(dir.path().join(format!("{mode:?}.jsonl"))).unwrap(),
                mode,
                1,
                String::new(),
                30,
            )
            .unwrap();
            assert!(
                rt.gate.enable_evidence,
                "GapGate must be enabled for {mode:?}"
            );
            for name in [
                "read",
                "glob",
                "grep",
                "repo_map",
                "edit",
                "bash",
                "bg_task",
                "tool_search",
                "history_ref",
                "web_fetch",
                "web_search",
                "skill",
                "mcp_search",
                "mcp_call",
                "tool_register",
                "script_call",
                "update_plan",
                "undo",
            ] {
                assert!(
                    rt.is_tool_allowed(name),
                    "tool {name} must be allowed in {mode:?}"
                );
            }
            assert!(!rt.is_tool_allowed("subagent"));
            assert!(!rt.is_tool_allowed("schedule"));
        }
    }

    #[test]
    fn parse_batch_accepts_per_task_verify_independently_of_batch_verify() {
        let batch = parse_batch(&json!({
            "verify": "cargo test --workspace",
            "tasks": [
                {"name": "a", "prompt": "audit a", "verify": "python3 -c 'assert True'"},
                {"name": "b", "prompt": "fix b", "mode": "worker", "verify": {"command": "pytest -q", "timeout": 45}}
            ]
        }))
        .unwrap();
        assert_eq!(
            batch.verify.as_ref().map(|v| v.command.as_str()),
            Some("cargo test --workspace")
        );
        assert_eq!(
            batch.specs[0].verify.as_ref().map(|v| v.command.as_str()),
            Some("python3 -c 'assert True'")
        );
        assert_eq!(
            batch.specs[1].verify.as_ref().map(|v| v.command.as_str()),
            Some("pytest -q")
        );
        assert_eq!(
            batch.specs[1].verify.as_ref().map(|v| v.timeout_secs),
            Some(45)
        );
    }

    #[test]
    fn session_evidence_stats_counts_reads_bash_and_grep_truncation() {
        use crate::agent::session::{SessionEntry, SessionPayload};
        use crate::provider::types::ToolCall;
        let mk = |id: &str, payload: SessionPayload| SessionEntry {
            id: id.into(),
            timestamp: String::new(),
            payload,
        };
        let entries = vec![
            mk(
                "e1",
                SessionPayload::Message {
                    message: ChatMessage::Assistant {
                        content: String::new(),
                        thinking: String::new(),
                        tool_calls: vec![
                            ToolCall {
                                id: "c1".into(),
                                name: "read".into(),
                                arguments: r#"{"path":"a.py"}"#.into(),
                            },
                            ToolCall {
                                id: "c2".into(),
                                name: "read".into(),
                                arguments: r#"{"path":"a.py"}"#.into(),
                            },
                            ToolCall {
                                id: "c3".into(),
                                name: "read".into(),
                                arguments: r#"{"path":"b.py"}"#.into(),
                            },
                            ToolCall {
                                id: "c4".into(),
                                name: "bash".into(),
                                arguments: r#"{"command":"python3 check.py"}"#.into(),
                            },
                        ],
                        responses: None,
                        anthropic: None,
                    },
                },
            ),
            mk(
                "e2",
                SessionPayload::Message {
                    message: ChatMessage::Tool {
                        tool_call_id: "c5".into(),
                        tool_name: "grep".into(),
                        content: "a.py:1: hit\n[truncated: limit reached]".into(),
                        is_error: false,
                        images: Vec::new(),
                        process: None,
                    },
                },
            ),
        ];
        let stats = collect_session_evidence_stats(&entries);
        assert_eq!(stats.files_read, 2);
        assert_eq!(stats.bash_calls, 1);
        assert_eq!(stats.grep_truncated, 1);
    }
}

#[cfg(test)]
#[path = "worktree_tests.rs"]
mod worktree_tests;
