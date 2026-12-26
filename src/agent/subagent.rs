//! Native in-process concurrent, async, and Critical-Path DAG subagent execution (`subagent` tool).
//!
//! Spawns lightweight child `AgentRuntime` instances directly inside the parent's
//! Tokio runtime, sharing the parent's `ProviderClient` HTTP/2 connection pool
//! (0ms startup, zero TLS re-handshake, zero auth reload):
//! - `action = "run"` (default): synchronous concurrent fan-out or multi-stage DAG (1..12 units,
//!   bounded concurrency tuned to upstream scaling curve).
//! - `action = "start"`: non-blocking async spawn registered in `ChannelHub`; returns
//!   immediately so parent work overlaps with background workers or autonomous DAGs.
//! - `action = "status"`: 0ms status inspection of async workers.
//! - `action = "wait"`: wait for all or next completing async worker(s), apply
//!   serialized `auto_merge`, and collect structured results + public API outlines.
//! - `action = "cancel"`: cancel running async worker(s) immediately.
//! - Worktree-safe automatic context inheritance via `ContextBroker`, versioned
//!   `SharedContract`, artifact-level upstream handoff, worker adaptive reasoning effort,
//!   and optional post-merge authorized `VerificationRecipe` execution.

use crate::agent::channels::{AsyncWorkerOutcome, ChannelHub, PendingMerge};
use crate::agent::context_broker::{ContextBroker, UpstreamArtifact};
use crate::agent::execution_graph::{
    self, ExecutionPlan, GraphUnit, MAX_GRAPH_UNITS, VerificationRecipe,
};
use crate::agent::fs_tools::extract_outline;
use crate::agent::runner::{AgentEvent, AgentRuntime, EffortAuthority, SubagentMode};
use crate::agent::session::{RunStatus, SessionStore};
use crate::agent::tools::resolve_path;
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

const DEFAULT_EXPLORE_MAX_CALLS: u64 = 24;
const DEFAULT_WORKER_MAX_CALLS: u64 = 60;
const MAX_SUBAGENT_CALLS: u64 = 120;
const MAX_RESULT_TEXT_CHARS: usize = 12_000;
const MAX_OUTLINE_FILES: usize = 8;
const MAX_OUTLINE_TOTAL_CHARS: usize = 3_200;

/// Serializes `git merge` + `git worktree remove` on the parent repository so
/// parallel workers never collide on `.git/index.lock`.
static GIT_MERGE_LOCK: Mutex<()> = Mutex::new(());

#[derive(Clone)]
pub struct ParentSubagentCtx {
    pub parent_request: std::sync::Arc<str>,
    pub provider: ProviderClient,
    pub parent_model: String,
    pub parent_subagent_model: Option<String>,
    pub parent_worker_model: Option<String>,
    pub parent_fast_model: Option<String>,
    pub parent_context_window: usize,
    pub parent_reasoning_effort: Option<String>,
    pub parent_session_path: PathBuf,
    pub parent_env_context: String,
    pub depth: u8,
    pub channels: ChannelHub,
    pub context_broker: ContextBroker,
    pub parent_cancel: watch::Receiver<bool>,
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
    context_files: Vec<String>,
    depends_on: Vec<String>,
    produces: Vec<String>,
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
}

fn parse_one_spec(v: &Value, index: usize, shared: &SharedTaskDefaults) -> Result<SubagentSpec> {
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
    let mut context_files = Vec::new();
    let mut seen = BTreeSet::new();
    for p in shared
        .context_files
        .iter()
        .cloned()
        .chain(parse_string_list(v.get("context_files")))
    {
        if seen.insert(p.clone()) {
            context_files.push(p);
        }
    }
    let depends_on = parse_string_list(v.get("depends_on"));
    let produces = parse_string_list(v.get("produces"));
    let default_calls = match mode {
        SubagentMode::Explore => DEFAULT_EXPLORE_MAX_CALLS,
        SubagentMode::Worker | SubagentMode::Root => DEFAULT_WORKER_MAX_CALLS,
    };
    let max_calls = v
        .get("max_calls")
        .or_else(|| v.get("maxCalls"))
        .and_then(Value::as_u64)
        .filter(|&n| n > 0)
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
        context_files,
        depends_on,
        produces,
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
    };
    let specs = if let Some(arr) = args.get("tasks").and_then(Value::as_array) {
        ensure!(!arr.is_empty(), "subagent 'tasks' array cannot be empty");
        ensure!(
            arr.len() <= MAX_GRAPH_UNITS,
            "subagent accepts at most {MAX_GRAPH_UNITS} units per call"
        );
        arr.iter()
            .enumerate()
            .map(|(i, v)| parse_one_spec(v, i, &shared))
            .collect::<Result<Vec<_>>>()?
    } else {
        vec![parse_one_spec(args, 0, &SharedTaskDefaults::default())?]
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
            weight: 1,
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

/// Whether a `subagent` tool call is safe for speculative mid-stream early dispatch
/// (strictly read-only `explore` subagents with zero git/worktree or working-tree mutations
/// before the parent stream commits).
pub fn is_early_dispatch_safe(args: &Value) -> bool {
    let action = args
        .get("action")
        .and_then(Value::as_str)
        .unwrap_or("run")
        .trim()
        .to_ascii_lowercase();
    if action != "run" {
        return false;
    }
    let Ok(batch) = parse_batch(args) else {
        return false;
    };
    if batch.plan.has_dependencies || batch.verify.is_some() {
        return false;
    }
    !batch.specs.is_empty()
        && batch
            .specs
            .iter()
            .all(|s| s.mode == SubagentMode::Explore && !s.worktree)
}

pub fn resolve_fast_model(runtime_fast: Option<&str>) -> Option<String> {
    if let Some(m) = runtime_fast.map(str::trim).filter(|s| !s.is_empty()) {
        return Some(m.to_owned());
    }
    for key in ["GAP_FAST_MODEL", "GAP_EXPLORE_MODEL"] {
        if let Ok(v) = std::env::var(key) {
            let trimmed = v.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_owned());
            }
        }
    }
    None
}

pub fn resolve_worker_model(runtime_worker: Option<&str>) -> Option<String> {
    if let Some(m) = runtime_worker.map(str::trim).filter(|s| !s.is_empty()) {
        return Some(m.to_owned());
    }
    if let Ok(v) = std::env::var("GAP_WORKER_MODEL") {
        let trimmed = v.trim();
        if !trimmed.is_empty() {
            return Some(trimmed.to_owned());
        }
    }
    None
}

pub fn resolve_subagent_model(runtime_subagent: Option<&str>) -> Option<String> {
    if let Some(m) = runtime_subagent.map(str::trim).filter(|s| !s.is_empty()) {
        return Some(m.to_owned());
    }
    if let Ok(v) = std::env::var("GAP_SUBAGENT_MODEL") {
        let trimmed = v.trim();
        if !trimmed.is_empty() {
            return Some(trimmed.to_owned());
        }
    }
    None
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
    if spec.mode == SubagentMode::Worker
        && let Some(wm) = resolve_worker_model(parent.parent_worker_model.as_deref())
    {
        if wm.eq_ignore_ascii_case("parent") {
            return parent.parent_model.clone();
        }
        return qualify_for_parent(wm, parent);
    }
    if spec.mode == SubagentMode::Explore
        && let Some(fast) = resolve_fast_model(parent.parent_fast_model.as_deref())
    {
        return qualify_for_parent(fast, parent);
    }
    if let Some(sub) = resolve_subagent_model(parent.parent_subagent_model.as_deref()) {
        return qualify_for_parent(sub, parent);
    }
    parent.parent_model.clone()
}

/// Resolve `(base_effort, escalation_effort, authority)` for a subagent.
///
/// Distinguishes `UserPinned` (`GAP_SUBAGENT_EFFORT` env var) from LLM-supplied
/// schema hints (`AgentHint` -> `EffortAuthority::Adaptive`):
/// - Workers run fast `low` effort by default on clean steps (even when an LLM
///   auto-fills `"reasoning_effort": "medium"` in a strict function schema), while
///   automatically escalating to `escalation_effort` (typically parent's `medium`)
///   whenever a tool or verification failure occurs.
/// - Explicit `"high"` keeps `"high"` for Step 0 and failure escalation, dropping
///   clean intermediate steps to `"low"`.
fn pick_effort_policy(
    spec: &SubagentSpec,
    worker_model: &str,
    parent: &ParentSubagentCtx,
) -> (Option<String>, Option<String>, EffortAuthority) {
    let parse_level = |raw: &str| -> Option<String> {
        let t = raw.trim().to_ascii_lowercase();
        if t.is_empty() {
            None
        } else if matches!(t.as_str(), "off" | "none") {
            Some("off".into())
        } else if t == "inherit" {
            parent.parent_reasoning_effort.clone()
        } else {
            Some(t)
        }
    };

    if let Ok(env_effort) = std::env::var("GAP_SUBAGENT_EFFORT")
        && !env_effort.trim().is_empty()
    {
        let pinned = parse_level(&env_effort);
        return (pinned.clone(), pinned, EffortAuthority::UserPinned);
    }

    let parent_deep = parent.parent_reasoning_effort.clone();
    let parent_explicitly_off = parent_deep
        .as_deref()
        .is_some_and(|e| matches!(e.trim().to_ascii_lowercase().as_str(), "off" | "none"));
    let supports_low = !parent_explicitly_off
        && crate::model_default::supports_default_adaptive_low(
            parent.provider.kind(),
            worker_model,
        );
    let default_fast = if parent_explicitly_off {
        Some("off".into())
    } else if supports_low {
        Some("low".into())
    } else {
        None
    };

    if spec.mode == SubagentMode::Explore {
        let eff = spec
            .reasoning_effort
            .as_deref()
            .and_then(parse_level)
            .or_else(|| default_fast.clone());
        let bounded = match eff.as_deref() {
            Some("medium" | "high") if supports_low => Some("low".into()),
            _ => eff,
        };
        return (bounded.clone(), bounded, EffortAuthority::Adaptive);
    }

    // Worker adaptive effort policy:
    // - Clean steps run at `low` whenever the model supports it (even when parent is
    //   at unset `default` or when an LLM schema-filled `"medium"`).
    // - On error/failure, escalate to `parent_deep` (explicit parent effort, or `None`
    //   = server full default depth when parent was unset).
    // - If parent explicitly set `/effort off`, keep `"off"` on both base and escalation.
    match spec
        .reasoning_effort
        .as_deref()
        .map(|s| s.trim().to_ascii_lowercase())
    {
        Some(ref s) if matches!(s.as_str(), "off" | "none") => (
            Some("off".into()),
            if parent_explicitly_off {
                Some("off".into())
            } else {
                parent_deep
            },
            EffortAuthority::Adaptive,
        ),
        Some(ref s) if s == "high" => (
            Some("high".into()),
            Some("high".into()),
            EffortAuthority::Adaptive,
        ),
        Some(ref s) if s == "medium" || s == "inherit" => {
            let base = if supports_low {
                Some("low".into())
            } else {
                default_fast
            };
            (base, parent_deep, EffortAuthority::Adaptive)
        }
        Some(ref s) if !s.is_empty() => (
            Some(s.clone()),
            parent_deep.or_else(|| Some(s.clone())),
            EffortAuthority::Adaptive,
        ),
        _ => (default_fast, parent_deep, EffortAuthority::Adaptive),
    }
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

fn create_worktree(
    base_dir: &Path,
    label: &str,
    custom_branch: Option<&str>,
) -> Result<WorktreeHandle> {
    let repo_root = PathBuf::from(run_git(base_dir, &["rev-parse", "--show-toplevel"])?);
    ensure!(repo_root.is_absolute(), "invalid repository root");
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
    let wt_parent = std::env::temp_dir().join("gap-harness-worktrees");
    std::fs::create_dir_all(&wt_parent)?;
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
        parent_ref,
        git_dir,
        repo_root,
        path,
        branch,
        base_commit,
    })
}

fn collect_changed_outlines(worktree_path: &Path, changed_files: &[String]) -> Option<Value> {
    let mut map = serde_json::Map::new();
    let mut total_chars = 0usize;
    for rel in changed_files.iter().take(MAX_OUTLINE_FILES) {
        if total_chars >= MAX_OUTLINE_TOTAL_CHARS {
            break;
        }
        let full = worktree_path.join(rel);
        if !full.is_file() {
            continue;
        }
        let Ok(text) = std::fs::read_to_string(&full) else {
            continue;
        };
        let outline = extract_outline(&text, &full);
        let trimmed = outline.trim();
        if trimmed.is_empty() || trimmed.starts_with("(no structural") {
            continue;
        }
        let clipped = crate::agent::shell::truncate_middle(
            trimmed,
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
        let outlines = collect_changed_outlines(&wt.path, &changed_files);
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
    channels.push_workspace_event(format!(
        "auto-merged worker '{}' ({} file(s): {})",
        pending.worker_name,
        pending.changed_files.len(),
        pending
            .changed_files
            .iter()
            .take(6)
            .cloned()
            .collect::<Vec<_>>()
            .join(", ")
    ));
    true
}

async fn run_one_subagent(
    spec: SubagentSpec,
    base_cwd: PathBuf,
    parent: ParentSubagentCtx,
    cancel_rx: watch::Receiver<bool>,
    worker_id: Option<String>,
    contract: Option<Value>,
    upstream: Vec<UpstreamArtifact>,
) -> AsyncWorkerOutcome {
    let started = Instant::now();
    let target_dir = match spec.cwd.as_deref() {
        Some(raw) => resolve_path(&base_cwd, raw),
        None => base_cwd.clone(),
    };
    if !target_dir.is_dir() {
        return AsyncWorkerOutcome {
            result: json!({
                "name": spec.label,
                "status": "failed",
                "error": format!("Working directory does not exist: {}", target_dir.display()),
            }),
            pending_merge: None,
            pending_verify: None,
            elapsed_s: 0.0,
        };
    }

    let worktree = if spec.worktree {
        match create_worktree(&target_dir, &spec.label, spec.branch.as_deref()) {
            Ok(wt) => Some(wt),
            Err(e) => {
                return AsyncWorkerOutcome {
                    result: json!({
                        "name": spec.label,
                        "status": "failed",
                        "error": format!("Failed to create git worktree: {e:#}"),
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
        .map(|w| w.path.clone())
        .unwrap_or_else(|| target_dir.clone());
    let model = pick_model(&spec, &parent);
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
            let wt_info = worktree
                .as_ref()
                .map(|wt| wt.retained("worker startup failed"));
            return AsyncWorkerOutcome {
                result: json!({
                    "name": spec.label,
                    "status": "failed",
                    "error": format!("Cannot create subagent session: {e:#}"),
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
            let wt_info = worktree
                .as_ref()
                .map(|wt| wt.retained("worker startup failed"));
            return AsyncWorkerOutcome {
                result: json!({
                    "name": spec.label,
                    "status": "failed",
                    "error": format!("Cannot initialize subagent runtime: {e:#}"),
                    "worktree": wt_info,
                }),
                pending_merge: None,
                pending_verify: None,
                elapsed_s: 0.0,
            };
        }
    };
    child.context_window = parent.parent_context_window;
    let (base_effort, esc_effort, effort_auth) = pick_effort_policy(&spec, &model, &parent);
    child.reasoning_effort = base_effort;
    child.escalation_effort = esc_effort;
    child.effort_authority = effort_auth;
    child.telemetry = parent.channels.telemetry().clone();
    child.actor_name = spec.label.clone();

    let capsule = parent.context_broker.compose_subagent_prompt(
        &spec.prompt,
        &spec.context_files,
        contract.as_ref(),
        &upstream,
        &run_cwd,
        &target_dir,
        spec.worktree,
    );
    // Pre-populate the child's FileViewTracker with untruncated files verified
    // against run_cwd so direct edits/writes work on Turn 1 without false
    // "never been read" warnings while retaining full hash staleness protection.
    if !capsule.full_disk_views.is_empty() {
        let mut views = child.views.lock().unwrap_or_else(|e| e.into_inner());
        for (path, bytes) in &capsule.full_disk_views {
            views.record(path, bytes);
        }
    }
    let inherited_files = capsule.inherited_files;
    // Keep request text out of file discovery: only the assignment may
    // implicitly preload paths. The explicit assignment stays last.
    let mut final_prompt = capsule.prompt;
    if !parent.parent_request.is_empty() && !spec.prompt.contains(parent.parent_request.as_ref()) {
        final_prompt = format!(
            "<parent_request>\n{}\n</parent_request>\n\nApply these requirements only within the assignment below. Later user instructions take precedence.\n\n{final_prompt}",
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
    let usage_collector = tokio::spawn(async move {
        let mut total = Usage::default();
        let mut requests = 0u64;
        let mut tool_calls = 0u64;
        let mut last_error: Option<String> = None;
        while let Some(ev) = ev_rx.recv().await {
            match ev {
                AgentEvent::Usage { usage, .. } => {
                    total.add(&usage);
                    requests += 1;
                }
                AgentEvent::ToolCallStart { name, .. } => {
                    if let Some(ref wid) = worker_id {
                        channels_for_telemetry.update_worker_activity(
                            wid,
                            tool_calls,
                            format!("running {name}"),
                        );
                    }
                }
                AgentEvent::ToolCallEnd { name, is_error, .. } => {
                    tool_calls += 1;
                    if let Some(ref wid) = worker_id {
                        let status = if is_error { "err" } else { "ok" };
                        channels_for_telemetry.update_worker_activity(
                            wid,
                            tool_calls,
                            format!("last: {name} ({status})"),
                        );
                    }
                }
                AgentEvent::Error(e) => {
                    last_error = Some(e);
                }
                _ => {}
            }
        }
        (total, requests, tool_calls, last_error)
    });

    let run_res =
        Box::pin(child.run_turn(&parent.provider, final_prompt, ev_tx, cancel_rx.clone())).await;
    let (usage, requests, tool_calls, last_error) = usage_collector
        .await
        .unwrap_or_else(|_| (Usage::default(), 0, 0, None));

    let answer = extract_last_assistant_text(&child.session);
    let direct_modified: Vec<String> = if worktree.is_none() && spec.mode == SubagentMode::Worker {
        let raw_mods = child.gate.tracker.modified_paths();
        let base_canon = std::fs::canonicalize(&base_cwd).unwrap_or_else(|_| base_cwd.clone());
        let mut rels = Vec::new();
        for p in raw_mods {
            let abs = resolve_path(&run_cwd, &p);
            let abs_canon = std::fs::canonicalize(&abs).unwrap_or(abs);
            if let Ok(rel) = abs_canon.strip_prefix(&base_canon) {
                let norm = rel.to_string_lossy().replace('\\', "/");
                if !norm.is_empty() && !rels.contains(&norm) {
                    rels.push(norm);
                }
            }
        }
        if !rels.is_empty() {
            parent.channels.record_merged_files(&rels);
        }
        rels
    } else {
        Vec::new()
    };
    let (wt_info, pending_merge, mut outlines) = match worktree.as_ref() {
        Some(wt) => {
            let (info, pending, outs) = finalize_worktree(
                wt,
                &spec.label,
                spec.auto_merge,
                run_res.as_ref().copied().unwrap_or(RunStatus::Failed),
                &cancel_rx,
                &parent.parent_cancel,
            );
            (Some(info), pending, outs)
        }
        None => {
            let outs = if !direct_modified.is_empty() {
                collect_changed_outlines(&base_cwd, &direct_modified)
            } else {
                None
            };
            (None, None, outs)
        }
    };
    if outlines.is_none() && !spec.produces.is_empty() {
        outlines = collect_changed_outlines(&run_cwd, &spec.produces);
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
        "input_tokens": usage.input_tokens,
        "output_tokens": usage.output_tokens,
        "cached_tokens": usage.cached_tokens,
        "result": crate::agent::shell::truncate_middle(&answer, MAX_RESULT_TEXT_CHARS),
    });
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
    AsyncWorkerOutcome {
        result: out,
        pending_merge,
        pending_verify: None,
        elapsed_s,
    }
}

fn extract_last_assistant_text(session: &SessionStore) -> String {
    for entry in session.entries.iter().rev() {
        if let crate::agent::session::SessionPayload::Message {
            message: ChatMessage::Assistant { content, .. },
        } = &entry.payload
        {
            let trimmed = content.trim();
            if !trimmed.is_empty() {
                return trimmed.to_owned();
            }
        }
    }
    String::new()
}

fn run_one_subagent_boxed(
    spec: SubagentSpec,
    base_cwd: PathBuf,
    parent: ParentSubagentCtx,
    cancel_rx: watch::Receiver<bool>,
    worker_id: Option<String>,
    contract: Option<Value>,
    upstream: Vec<UpstreamArtifact>,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = AsyncWorkerOutcome> + Send>> {
    Box::pin(run_one_subagent(
        spec, base_cwd, parent, cancel_rx, worker_id, contract, upstream,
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
/// critical-path depth `L(i)` up to `max_concurrent_units()`, auto-merges completed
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
    let max_conc = execution_graph::max_concurrent_units();
    let mut outcomes: Vec<Option<AsyncWorkerOutcome>> = (0..n).map(|_| None).collect();
    let mut artifacts: HashMap<usize, UpstreamArtifact> = HashMap::new();
    let mut unit_ok: Vec<Option<bool>> = vec![None; n];
    let mut remaining_deps: Vec<usize> = batch.plan.dep_indices.iter().map(Vec::len).collect();
    let mut ready: Vec<usize> = (0..n).filter(|&i| remaining_deps[i] == 0).collect();
    let mut running_names: HashMap<usize, String> = HashMap::new();
    let mut done_count: usize = 0;

    let mut join_set: JoinSet<(usize, AsyncWorkerOutcome)> = JoinSet::new();

    let sort_ready = |list: &mut Vec<usize>, priorities: &[u32]| {
        list.sort_by(|&a, &b| priorities[b].cmp(&priorities[a]).then_with(|| a.cmp(&b)));
    };
    sort_ready(&mut ready, &batch.plan.priorities);

    let spawn_ready = |ready: &mut Vec<usize>,
                       join_set: &mut JoinSet<(usize, AsyncWorkerOutcome)>,
                       running_names: &mut HashMap<usize, String>,
                       artifacts: &HashMap<usize, UpstreamArtifact>| {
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
            let cancel = cancel_rx.clone();
            let contract = batch.contract.clone();
            join_set.spawn(async move {
                let outcome = run_one_subagent_boxed(
                    spec,
                    cwd_buf,
                    parent_clone,
                    cancel,
                    None,
                    contract,
                    upstream,
                )
                .await;
                (idx, outcome)
            });
        }
    };

    spawn_ready(&mut ready, &mut join_set, &mut running_names, &artifacts);
    if let Some(ref wid) = progress_worker_id {
        let active: Vec<String> = running_names.values().cloned().collect();
        parent.channels.update_worker_activity(
            wid,
            done_count as u64,
            format!("{done_count}/{n} done; running: {}", active.join(", ")),
        );
    }

    while let Some(joined) = join_set.join_next().await {
        let (idx, mut outcome) = match joined {
            Ok(pair) => pair,
            Err(err) => {
                // Task panicked; continue draining remaining tasks cleanly.
                let _ = err;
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
            spawn_ready(&mut ready, &mut join_set, &mut running_names, &artifacts);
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
            opt.unwrap_or_else(|| AsyncWorkerOutcome {
                result: json!({
                    "name": batch.specs[i].label,
                    "status": "cancelled",
                    "error": "Not started due to cancellation",
                }),
                pending_merge: None,
                pending_verify: None,
                elapsed_s: 0.0,
            })
        })
        .collect();

    // Hand off optional post-merge VerificationRecipe to the parent runtime so
    // live gate/review state, persisted budget reservation, and pre-verify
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

/// Execute synchronous subagents WITHOUT merging worktrees yet (used by speculative
/// streaming early dispatch so uncommitted/failed streams never touch the main repo).
pub fn execute_deferred_merge(
    args: Value,
    cwd: PathBuf,
    parent: ParentSubagentCtx,
    cancel_rx: watch::Receiver<bool>,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<Vec<AsyncWorkerOutcome>>> + Send>> {
    Box::pin(async move {
        ensure!(
            parent.depth < 1,
            "Nested subagent calls are disabled; execute the assigned task directly."
        );
        let batch = parse_batch(&args)?;
        let res = execute_batch_graph(batch, cwd, parent, cancel_rx, false, None).await;
        Ok(res.outcomes)
    })
}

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
            let filter = if ids.is_empty() {
                None
            } else {
                Some(ids.as_slice())
            };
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

pub async fn execute(
    call_id: &str,
    args: &Value,
    cwd: &Path,
    parent: &ParentSubagentCtx,
    mut cancel_rx: watch::Receiver<bool>,
    events: Option<&mpsc::UnboundedSender<AgentEvent>>,
) -> Result<String> {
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
        "status" => {
            let ids = parse_string_list(args.get("ids"));
            let filter = if ids.is_empty() {
                None
            } else {
                Some(ids.as_slice())
            };
            Ok(serde_json::to_string_pretty(
                &parent.channels.worker_status_json(filter),
            )?)
        }
        "cancel" => {
            let ids = parse_string_list(args.get("ids"));
            let filter = if ids.is_empty() {
                None
            } else {
                Some(ids.as_slice())
            };
            Ok(serde_json::to_string_pretty(
                &parent.channels.cancel_workers(filter),
            )?)
        }
        "wait" => {
            let ids = parse_string_list(args.get("ids"));
            let filter = if ids.is_empty() {
                None
            } else {
                Some(ids.as_slice())
            };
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
            let mut results = Vec::with_capacity(outcomes.len());
            for outcome in &mut outcomes {
                if let Some(pending) = outcome.pending_merge.take() {
                    apply_pending_merge(&mut outcome.result, pending, &parent.channels, &cancel_rx);
                }
                results.push(outcome.result.clone());
            }
            Ok(serde_json::to_string_pretty(&json!({
                "collected": results.len(),
                "still_running": still_running,
                "results": results,
            }))?)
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
                return Ok(serde_json::to_string_pretty(&json!({
                    "status": "started",
                    "workers": [{
                        "id": id,
                        "name": label,
                        "mode": "dag",
                        "units": unit_names,
                    }],
                }))?);
            }

            let mut started = Vec::with_capacity(batch.specs.len());
            let contract = batch.contract;
            for spec in batch.specs {
                let id = format!("w-{}", &uuid::Uuid::new_v4().simple().to_string()[..8]);
                let model = pick_model(&spec, parent);
                let mode_str = match spec.mode {
                    SubagentMode::Explore => "explore",
                    SubagentMode::Worker | SubagentMode::Root => "worker",
                }
                .to_owned();
                let worker_cancel = parent.channels.register_worker(
                    id.clone(),
                    spec.label.clone(),
                    mode_str.clone(),
                    model.clone(),
                );
                started.push(json!({
                    "id": id,
                    "name": spec.label,
                    "mode": mode_str,
                    "model": model,
                }));
                let cwd_buf = cwd.to_path_buf();
                let parent_clone = parent.clone();
                let id_for_task = id.clone();
                let contract_clone = contract.clone();
                tokio::spawn(async move {
                    let outcome = run_one_subagent_boxed(
                        spec,
                        cwd_buf,
                        parent_clone.clone(),
                        worker_cancel,
                        Some(id_for_task.clone()),
                        contract_clone,
                        Vec::new(),
                    )
                    .await;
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
            Ok(serde_json::to_string_pretty(&json!({
                "status": "started",
                "workers": started,
            }))?)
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
            let results: Vec<Value> = graph_res.outcomes.into_iter().map(|o| o.result).collect();
            if results.len() == 1 && graph_res.verification.is_none() {
                Ok(serde_json::to_string_pretty(&results[0])?)
            } else {
                let mut payload = json!({ "results": results });
                if let Some(v) = graph_res.verification {
                    payload["verification"] = v;
                }
                Ok(serde_json::to_string_pretty(&payload)?)
            }
        }
        other => bail!(
            "Unknown subagent action '{other}'. Use 'run', 'start', 'status', 'wait', or 'cancel'."
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
        assert_eq!(batch.specs[0].context_files, vec!["SPEC.md", "a.py"]);
        assert_eq!(batch.specs[0].produces, vec!["a.py"]);
        assert_eq!(batch.specs[1].depends_on, vec!["impl-a"]);
        assert!(!batch.specs[1].auto_merge);
        assert_eq!(batch.plan.priorities[0], 2);
        assert_eq!(batch.plan.priorities[1], 1);
        assert!(!is_early_dispatch_safe(&json!({
            "mode": "worker",
            "worktree": true,
            "tasks": [
                {"name": "a", "prompt": "a"},
                {"name": "b", "prompt": "b", "depends_on": ["a"]}
            ]
        })));
        // Speculative early dispatch is restricted strictly to read-only explore subagents.
        assert!(is_early_dispatch_safe(&json!({
            "mode": "explore",
            "prompt": "inspect src/main.rs"
        })));
        assert!(!is_early_dispatch_safe(&json!({
            "mode": "worker",
            "worktree": true,
            "prompt": "edit a file"
        })));
        assert!(!is_early_dispatch_safe(&json!({
            "mode": "worker",
            "prompt": "edit in place"
        })));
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
            provider,
            parent_model: "gpt-6.2-sol".into(),
            parent_subagent_model: Some("gpt-6.2-mini".into()),
            parent_worker_model: None,
            parent_fast_model: Some("gpt-5.3-codex-spark".into()),
            parent_context_window: 200_000,
            parent_reasoning_effort: Some("medium".into()),
            parent_session_path: PathBuf::from("/tmp/session.jsonl"),
            parent_env_context: String::new(),
            depth: 0,
            channels: ChannelHub::new(),
            context_broker: ContextBroker::new(),
            parent_cancel: rx,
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
            context_files: Vec::new(),
            depends_on: Vec::new(),
            produces: Vec::new(),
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
        parent.parent_worker_model = Some("gpt-6.2-codex".into());
        assert_eq!(
            pick_model(&make_spec(SubagentMode::Worker, None), &parent),
            "gpt-6.2-codex"
        );
        // Worker = "parent" pins back to parent_model even when global subagent_model is set.
        parent.parent_worker_model = Some("parent".into());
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
        parent.parent_subagent_model = None;
        parent.parent_worker_model = None;
        parent.parent_fast_model = None;
        assert_eq!(
            pick_model(&make_spec(SubagentMode::Explore, None), &parent),
            "gpt-6.2-sol"
        );
    }
}

#[cfg(test)]
#[path = "worktree_tests.rs"]
mod worktree_tests;
