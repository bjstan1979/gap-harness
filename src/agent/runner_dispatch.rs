use super::*;
use crate::agent::subagent::{self, ParentSubagentCtx};
use crate::agent::tools::{
    ExclusiveToolContext, SharedToolEnv, execute_concurrent_tool, execute_exclusive_tool,
    finalize_tool_result, resolve_path,
};
use futures::stream::{FuturesUnordered, StreamExt};
use std::cell::OnceCell;
use std::collections::{HashMap, VecDeque};
use std::path::{Component, PathBuf};
use std::time::Instant;

fn emit_timing(
    events: &mpsc::UnboundedSender<AgentEvent>,
    phase: &'static str,
    tool_id: Option<&str>,
    started: Instant,
) {
    let _ = events.send(AgentEvent::ExecutionTiming {
        phase,
        tool_id: tool_id.map(str::to_owned),
        elapsed_us: started.elapsed().as_micros().min(u64::MAX as u128) as u64,
    });
}

pub(super) fn timed<T>(
    events: &mpsc::UnboundedSender<AgentEvent>,
    phase: &'static str,
    tool_id: Option<&str>,
    operation: impl FnOnce() -> T,
) -> T {
    let started = Instant::now();
    let result = operation();
    emit_timing(events, phase, tool_id, started);
    result
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum BatchOutcome {
    Continue,
    Aborted,
    Terminated,
}

impl BatchOutcome {
    #[cfg(test)]
    fn is_aborted(self) -> bool {
        self == Self::Aborted
    }
}

#[derive(Debug, PartialEq, Eq)]
enum ToolAdmission {
    Allow,
    Block { reason: String },
}

/// Keep boundary journal writes in their original order without counting them
/// as evidence collection as well.
fn time_finalization(
    events: &mpsc::UnboundedSender<AgentEvent>,
    id: &str,
    session: &mut SessionStore,
    finalize: impl FnOnce(&mut dyn FnMut(crate::gap::evidence::BoundaryEvent)),
) {
    let started = Instant::now();
    let mut persist_elapsed = std::time::Duration::ZERO;
    finalize(&mut |event| {
        let started = Instant::now();
        let _ = session.append(SessionPayload::BoundaryEvent { event });
        let elapsed = started.elapsed();
        persist_elapsed += elapsed;
        let _ = events.send(AgentEvent::ExecutionTiming {
            phase: "persistence",
            tool_id: Some(id.to_owned()),
            elapsed_us: elapsed.as_micros() as u64,
        });
    });
    let _ = events.send(AgentEvent::ExecutionTiming {
        phase: "evidence",
        tool_id: Some(id.to_owned()),
        elapsed_us: started
            .elapsed()
            .saturating_sub(persist_elapsed)
            .as_micros() as u64,
    });
}

fn emit_tool_end(
    events: &mpsc::UnboundedSender<AgentEvent>,
    telemetry: &crate::agent::telemetry::TelemetryHub,
    call: &ToolCall,
    out: &ToolOutput,
) {
    if call.name == Tool::Bash.name()
        && !out.is_error
        && out
            .process
            .as_ref()
            .and_then(|p| p.exit_code)
            .is_some_and(|code| code != 0)
    {
        telemetry.record_shell_nonzero_exit();
    }
    let _ = events.send(AgentEvent::ToolCallEnd {
        process: out.process.clone(),
        id: call.id.clone(),
        name: call.name.clone(),
        is_error: out.is_error,
        output: out.content.clone(),
        output_preview: compact_preview(&out.content, 120),
    });
}

pub(super) struct EarlyTask {
    pub name: String,
    pub arguments: String,
    pub handle: tokio::task::JoinHandle<ToolOutput>,
}

/// Only the last call can yield automatically: later waves may depend on its exit.
/// Start under worker ownership once, so the ID, rollback and completion receipt
/// survive a restart even if the initial wait is interrupted.
pub(super) fn allow_shell_yield(call: &mut ToolCall) {
    use crate::agent::shell;
    use serde_json::json;
    if call.name != Tool::Bash.name() {
        return;
    }
    let Ok(mut args @ Value::Object(_)) = serde_json::from_str(&call.arguments) else {
        return;
    };
    let Some(cmd) = args["command"].as_str() else {
        return;
    };
    if args.get("action").is_some()
        || !(args["background"].is_null() || args["background"] == false)
    {
        return;
    }
    let network = shell::network_timeout(cmd).is_some();
    let wait = match args["yield_ms"].as_u64() {
        Some(0) => return,
        Some(n) => n,
        None if args["yield_ms"].is_null()
            && (network || matches!(cmd.split_whitespace().next(), Some("curl" | "gh"))) =>
        {
            10_000
        }
        _ => return,
    };
    let timeout = shell::foreground_timeout(cmd, args["timeout"].as_u64());
    if wait >= timeout * 1000 {
        return;
    }
    args.as_object_mut().unwrap().remove("background");
    args["action"] = json!("start");
    args["lifecycle"] = json!("linked");
    args["callback"] = json!(true);
    // Let jobs::start clamp an implicit network budget to the host ceiling.
    if args["timeout"].as_u64().is_some_and(|n| n > 0) || !network {
        args["timeout"] = json!(timeout);
    }
    args["yield_ms"] = json!(wait);
    call.name = Tool::BgTask.name().into();
    call.arguments = args.to_string();
}

/// Normalize provider defaults before persistence so callbacks, recovery,
/// and evidence all see the same job, with the original call id.
pub(super) fn canonical_call(mut call: ToolCall) -> ToolCall {
    // Some providers fill every optional edit field. An empty draft ID
    // denotes a fresh edit, never a request to replay a previous write.
    if call.name == Tool::Edit.name()
        && let Ok(Value::Object(mut fields)) = serde_json::from_str(&call.arguments)
    {
        // Some models send a single operation next to path. Only lift it
        // when the target and operation are unambiguous.
        let mut changed = false;
        if fields.contains_key("path")
            && fields.contains_key("newText")
            && ["retry", "fixes", "content", "edits", "files"]
                .iter()
                .all(|k| !fields.contains_key(*k))
        {
            let mut op = serde_json::Map::new();
            for key in [
                "oldText",
                "newText",
                "nearLine",
                "replaceAll",
                "startLine",
                "endLine",
                "beforeLine",
                "afterLine",
            ] {
                if let Some(v) = fields.remove(key) {
                    op.insert(key.into(), v);
                }
            }
            fields.insert("edits".into(), Value::Array(vec![Value::Object(op)]));
            changed = true;
        }
        if fields
            .get("retry")
            .and_then(Value::as_str)
            .is_some_and(|s| s.trim().is_empty())
        {
            changed = true;
            fields.remove("retry");
            for key in ["fixes", "files", "edits"] {
                if fields
                    .get(key)
                    .and_then(Value::as_array)
                    .is_some_and(Vec::is_empty)
                {
                    fields.remove(key);
                }
            }
            if fields
                .get("verify")
                .and_then(Value::as_str)
                .is_some_and(|s| s.trim().is_empty())
            {
                fields.remove("verify");
                fields.remove("verify_timeout_sec");
            }
            // Preserve content, including empty strings, so edit validation rejects it.
            let batch = fields.get("files").is_some_and(Value::is_array);
            if batch && fields.get("path").and_then(Value::as_str) == Some("") {
                fields.remove("path");
            }
        }
        if changed {
            call.arguments = Value::Object(fields).to_string();
        }
    }
    if call.name == Tool::Bash.name()
        && let Ok(Value::Object(mut args)) = serde_json::from_str(&call.arguments)
        && args.get("background") == Some(&Value::Bool(true))
        && !args.contains_key("action")
    {
        args.remove("background");
        args.insert("action".into(), Value::String("start".into()));
        call.name = Tool::BgTask.name().into();
        call.arguments = Value::Object(args).to_string();
    }
    call
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WaveKind {
    /// Sideband control plane (`update_plan`) — executes inline in 0ms without splitting data waves.
    Control,
    /// Read-only / exploration calls (`read`, `glob`, `grep`, `history_ref`, `bg_task` inspect, `undo` list).
    Read,
    /// A wave with file mutations and any reads proven independent of them.
    Write,
    /// Independent shell / background job starts / subagents (`bash`, `bg_task` start, `subagent`).
    Exec,
    /// Session-mutating or barrier calls (`schedule`, `undo` revert).
    Exclusive,
}

struct PreparedCall {
    orig_idx: usize,
    kind: WaveKind,
    tc: ToolCall,
    preview: String,
    parsed: std::result::Result<Value, String>,
}

#[derive(Debug)]
enum Access {
    Unknown,
    Independent,
    File(PathBuf),
    Files {
        targets: Vec<PathBuf>,
        manifest: Option<PathBuf>,
    },
    Tree(PathBuf),
}

impl Access {
    fn write_targets(&self) -> Option<&[PathBuf]> {
        match self {
            Self::File(path) => Some(std::slice::from_ref(path)),
            Self::Files { targets, .. } => Some(targets.as_slice()),
            _ => None,
        }
    }

    fn conflicts_with_write(
        &self,
        write: &Self,
        cwd: &Path,
        ignore_paths: &OnceCell<Vec<PathBuf>>,
    ) -> bool {
        let Some(targets) = write.write_targets() else {
            return true;
        };
        match self {
            Self::Unknown => true,
            Self::Independent => false,
            Self::File(path) => targets.iter().any(|t| paths_overlap(path, t)),
            Self::Files {
                targets: mine,
                manifest,
            } => mine
                .iter()
                .chain(manifest.iter())
                .any(|p| targets.iter().any(|t| paths_overlap(p, t))),
            Self::Tree(root) => targets.iter().any(|target| {
                paths_overlap(root, target) || affects_ignore_rules(target, cwd, ignore_paths)
            }),
        }
    }
}

fn paths_overlap(a: &Path, b: &Path) -> bool {
    a.starts_with(b) || b.starts_with(a)
}

fn comparison_path(path: PathBuf) -> PathBuf {
    #[cfg(windows)]
    return PathBuf::from(path.to_string_lossy().to_lowercase());
    #[cfg(not(windows))]
    path
}

/// Resolve existing aliases, including symlinked parents of newly created files.
/// A dangling link or an inaccessible/ambiguous prefix is not proof of independence.
fn scoped_path(path: &Path) -> Option<PathBuf> {
    if let Ok(real) = std::fs::canonicalize(path) {
        return Some(comparison_path(real));
    }
    let mut prefix = path;
    loop {
        if prefix.symlink_metadata().err()?.kind() != std::io::ErrorKind::NotFound {
            return None;
        }
        prefix = prefix.parent()?;
        if let Ok(real) = prefix.canonicalize() {
            let suffix = path.strip_prefix(prefix).ok()?;
            if suffix
                .components()
                .all(|c| matches!(c, Component::Normal(_)))
            {
                return Some(comparison_path(real.join(suffix)));
            }
            return None;
        }
    }
}

fn affects_ignore_rules(target: &Path, cwd: &Path, ignore_paths: &OnceCell<Vec<PathBuf>>) -> bool {
    // Walkers also consult ignore rules above and outside the search root.
    target.components().any(|c| {
        matches!(
            c.as_os_str().to_str(),
            Some(
                ".git"
                    | ".jj"
                    | ".ignore"
                    | ".gitignore"
                    | ".gitconfig"
                    | "gitconfig"
                    | "commondir"
                    | "exclude"
            )
        )
    }) || ignore_paths
        .get_or_init(|| {
            ["GIT_CONFIG_GLOBAL", "GIT_CONFIG_SYSTEM"]
                .into_iter()
                .filter_map(std::env::var_os)
                .map(PathBuf::from)
                .chain(ignore::gitignore::gitconfig_excludes_path())
                .chain(
                    std::env::var_os("XDG_CONFIG_HOME")
                        .map(|p| PathBuf::from(p).join("git").join("config")),
                )
                .chain(dirs::home_dir().map(|p| p.join(".config").join("git").join("config")))
                .chain(dirs::home_dir().map(|p| p.join(".gitconfig")))
                .chain([PathBuf::from("/etc/gitconfig")])
                .filter_map(|p| scoped_path(&cwd.join(p)))
                .collect()
        })
        .iter()
        .any(|p| paths_overlap(p, target))
}

fn subagent_needs_exclusive(args: &Value) -> bool {
    let action = args
        .get("action")
        .and_then(Value::as_str)
        .unwrap_or("run")
        .trim()
        .to_ascii_lowercase();
    action == "wait" || (action == "run" && args.get("verify").is_some_and(|v| !v.is_null()))
}

/// Conservative classifier for side-effect-free read-only `bash` commands that
/// may share a committed read wave. Never authorize speculative execution
/// from command text. Any shell metacharacter that could
/// redirect, chain, background, or run subshells returns `false`.
pub(crate) fn is_readonly_bash(args: &Value) -> bool {
    let background_ok = args["background"].is_null()
        || args["background"] == false
        || (args["background"] == "false" && args.get("action").is_none());
    if !background_ok || args.get("action").is_some() {
        return false;
    }
    let Some(raw) = args.get("command").and_then(Value::as_str) else {
        return false;
    };
    let cmd = raw.trim();
    if cmd.is_empty() {
        return false;
    }
    // Reject newlines, chaining, redirection, subshells, and backgrounding.
    if cmd.contains('\n')
        || cmd.contains('\r')
        || cmd.contains(';')
        || cmd.contains("&&")
        || cmd.contains("||")
        || cmd.contains('>')
        || cmd.contains('<')
        || cmd.contains('`')
        || cmd.contains("$(")
        || cmd.contains('&')
    {
        return false;
    }
    // Single-pipe pipelines are safe only when every stage is strictly read-only.
    let mut saw_stage = false;
    for stage in cmd.split('|') {
        let stage = stage.trim();
        if stage.is_empty() || !is_readonly_shell_stage(stage) {
            return false;
        }
        saw_stage = true;
    }
    saw_stage
}

fn is_readonly_shell_stage(stage: &str) -> bool {
    let tokens: Vec<&str> = stage.split_whitespace().collect();
    let Some(&head) = tokens.first() else {
        return false;
    };
    let rest = &tokens[1..];
    match head {
        "ls" | "pwd" | "whoami" | "id" | "uname" | "date" | "which" | "type" | "cat" | "head"
        | "tail" | "wc" | "stat" | "file" | "du" | "df" | "realpath" | "readlink" | "basename"
        | "dirname" | "grep" | "egrep" | "fgrep" | "ag" | "cut" | "tr" | "nl" => true,
        "rg" => !rest
            .iter()
            .any(|t| *t == "--pre" || t.starts_with("--pre=")),
        "sort" => !rest.iter().any(|t| {
            (t.starts_with('-') && !t.starts_with("--") && t.contains('o'))
                || *t == "--output"
                || t.starts_with("--output=")
        }),
        "find" => !rest.iter().any(|t| {
            matches!(
                *t,
                "-delete"
                    | "-exec"
                    | "-execdir"
                    | "-ok"
                    | "-okdir"
                    | "-fprint"
                    | "-fprint0"
                    | "-fprintf"
                    | "-fls"
            )
        }),
        "git" => is_readonly_git(rest),
        _ => false,
    }
}

fn is_readonly_git(args: &[&str]) -> bool {
    let mut i = 0;
    while i < args.len() {
        match args[i] {
            "-C" | "--git-dir" | "--work-tree" => i += 2,
            a if a == "--no-pager"
                || a.starts_with("--git-dir=")
                || a.starts_with("--work-tree=") =>
            {
                i += 1;
            }
            _ => break,
        }
    }
    let Some(&sub) = args.get(i) else {
        return false;
    };
    let sub_args = &args[i + 1..];
    if sub_args.iter().any(|a| a.starts_with("--output")) {
        return false;
    }
    match sub {
        "status" | "diff" | "log" | "show" | "rev-parse" | "ls-files" | "ls-tree" | "blame"
        | "shortlog" | "describe" | "rev-list" | "grep" | "cat-file" => true,
        "remote" => sub_args.is_empty() || sub_args == ["-v"] || sub_args == ["--verbose"],
        "tag" => {
            sub_args.is_empty()
                || sub_args.iter().all(|a| {
                    matches!(*a, "-l" | "--list" | "-n" | "--sort")
                        || a.starts_with("--sort=")
                        || a.starts_with("--list")
                })
        }
        "branch" => sub_args.iter().all(|a| {
            matches!(
                *a,
                "-a" | "--all"
                    | "-r"
                    | "--remotes"
                    | "-v"
                    | "-vv"
                    | "--verbose"
                    | "--list"
                    | "--show-current"
                    | "--no-color"
            )
        }),
        _ => false,
    }
}

fn classify_call(name: &str, args: &Value) -> WaveKind {
    let Some(tool) = Tool::parse(name) else {
        return WaveKind::Exclusive;
    };
    match tool {
        Tool::UpdatePlan | Tool::ToolSearch => WaveKind::Control,
        Tool::Read
        | Tool::Glob
        | Tool::Grep
        | Tool::RepoMap
        | Tool::WebFetch
        | Tool::WebSearch
        | Tool::Skill
        | Tool::McpSearch
        | Tool::HistoryRef => WaveKind::Read,
        Tool::Bash if is_readonly_bash(args) => WaveKind::Read,
        Tool::BgTask if matches!(args["action"].as_str(), Some("list" | "status" | "wait")) => {
            WaveKind::Read
        }
        Tool::Undo if args["action"].as_str() == Some("list") => WaveKind::Read,
        Tool::Edit if !args["sourceFile"].is_null() => WaveKind::Exclusive,
        Tool::Edit => WaveKind::Write,
        Tool::Subagent if subagent_needs_exclusive(args) => WaveKind::Exclusive,
        Tool::Bash | Tool::BgTask | Tool::Subagent | Tool::McpCall | Tool::ScriptCall => {
            WaveKind::Exec
        }
        Tool::Undo | Tool::Schedule | Tool::ToolRegister => WaveKind::Exclusive,
    }
}

impl PreparedCall {
    fn has_verify(&self) -> bool {
        matches!(self.tc.name.as_str(), "edit" | "write")
            && self
                .parsed
                .as_ref()
                .is_ok_and(|args| !args["verify"].is_null())
    }

    fn target(&self, cwd: &Path) -> Option<PathBuf> {
        self.parsed.as_ref().ok()?["path"]
            .as_str()
            .filter(|raw| !raw.trim().is_empty())
            .map(|raw| resolve_path(cwd, raw))
    }

    fn access(&self, cwd: &Path) -> Access {
        let Some(tool) = Tool::parse(&self.tc.name) else {
            return Access::Unknown;
        };
        match tool {
            Tool::Edit => {
                if let Some(path) = self.target(cwd).and_then(|p| scoped_path(&p)) {
                    return Access::File(path);
                }
                let Ok(args) = &self.parsed else {
                    return Access::Unknown;
                };
                let manifest = args["patchFile"]
                    .as_str()
                    .filter(|s| !s.trim().is_empty())
                    .map(|raw| resolve_path(cwd, raw));
                let scoped_manifest = match manifest.as_deref() {
                    Some(p) => match scoped_path(p) {
                        Some(real) => Some(real),
                        None => return Access::Unknown,
                    },
                    None => None,
                };
                let raw_targets: Vec<String> = if let Some(patch_text) = args["patch"].as_str() {
                    if crate::agent::edit::patch::has_apply_file(patch_text) {
                        return Access::Unknown;
                    }
                    crate::agent::edit::patch::extract_paths(patch_text)
                        .into_iter()
                        .map(str::to_owned)
                        .collect()
                } else if let Some(arr) = args["files"].as_array() {
                    let mut out = Vec::with_capacity(arr.len());
                    for entry in arr {
                        let Some(raw) = entry["path"].as_str().filter(|s| !s.trim().is_empty())
                        else {
                            return Access::Unknown;
                        };
                        out.push(raw.to_owned());
                    }
                    out
                } else if let Some(raw_manifest) =
                    args["patchFile"].as_str().filter(|s| !s.trim().is_empty())
                {
                    let Ok(text) = crate::agent::edit::generated::load(cwd, raw_manifest) else {
                        return Access::Unknown;
                    };
                    let Ok(entries) =
                        serde_json::from_str::<Vec<crate::agent::edit::generated::Entry>>(&text)
                    else {
                        return Access::Unknown;
                    };
                    entries.into_iter().map(|e| e.path).collect()
                } else {
                    return Access::Unknown;
                };
                if raw_targets.is_empty() {
                    return Access::Unknown;
                }
                let mut targets = Vec::with_capacity(raw_targets.len());
                for raw in raw_targets {
                    let Some(real) = scoped_path(&resolve_path(cwd, &raw)) else {
                        return Access::Unknown;
                    };
                    targets.push(real);
                }
                Access::Files {
                    targets,
                    manifest: scoped_manifest,
                }
            }
            Tool::Read => {
                self.target(cwd)
                    .and_then(|p| scoped_path(&p))
                    .map_or(Access::Unknown, |path| {
                        if path.is_dir() {
                            Access::Tree(path)
                        } else {
                            Access::File(path)
                        }
                    })
            }
            Tool::Glob | Tool::Grep | Tool::RepoMap => {
                let path = self.target(cwd).unwrap_or_else(|| cwd.to_path_buf());
                scoped_path(&path).map_or(Access::Unknown, Access::Tree)
            }
            Tool::WebFetch | Tool::WebSearch => Access::Independent,
            Tool::Bash
            | Tool::BgTask
            | Tool::ToolSearch
            | Tool::HistoryRef
            | Tool::Skill
            | Tool::McpSearch
            | Tool::McpCall
            | Tool::ToolRegister
            | Tool::ScriptCall
            | Tool::Subagent
            | Tool::UpdatePlan
            | Tool::Undo
            | Tool::Schedule => Access::Unknown,
        }
    }
}

const REDACTED_EDIT_HINT: &str = "\n[Harness] This file or error output matched a configured provider credential and was redacted as [REDACTED]. Do not match [REDACTED] in oldText; use line-based edits or edit outside the redacted lines.";

fn value_contains_redacted(value: &Value) -> bool {
    match value {
        Value::String(s) => s.contains("[REDACTED]"),
        Value::Array(items) => items.iter().any(value_contains_redacted),
        Value::Object(map) => map.values().any(value_contains_redacted),
        _ => false,
    }
}

fn redact_tool_output(tool_name: &str, args: Option<&Value>, out: &mut ToolOutput) {
    let redacted = crate::agent::secrets::redact(&mut out.content);
    if tool_name == Tool::Edit.name()
        && out.is_error
        && (redacted || args.is_some_and(value_contains_redacted))
        && !out.content.contains("was redacted as [REDACTED]")
    {
        out.content.push_str(REDACTED_EDIT_HINT);
    }
}

struct AdmittedWave {
    decisions: Vec<Option<ToolAdmission>>,
    claimed: Vec<Option<EarlyTask>>,
}

fn admit_tool(name: &str, enabled: bool, budget: &TurnBudget) -> ToolAdmission {
    if !enabled {
        ToolAdmission::Block {
            reason: format!("Tool '{name}' is disabled in this subagent mode"),
        }
    } else if budget.spent() {
        ToolAdmission::Block {
            reason: "Blocked: turn resource limit reached; not executed".into(),
        }
    } else {
        ToolAdmission::Allow
    }
}

fn plan_batch(
    tool_calls: Vec<ToolCall>,
    entries: &[crate::agent::session::SessionEntry],
) -> (Vec<PreparedCall>, VecDeque<PreparedCall>) {
    let total = tool_calls.len();
    let (control_calls, mut data) = prepare_calls(tool_calls);
    for item in &mut data {
        let Ok(request) = &item.parsed else { continue };
        if item.tc.name != Tool::Edit.name() || request["retry"].is_null() {
            continue;
        }
        use crate::agent::edit_retry::{INVALID, resolve};
        item.parsed = if total == 1 {
            resolve(entries, request).map_err(|e| format!("{INVALID}{e}"))
        } else {
            Err(format!("{INVALID}Send one retry alone."))
        };
        item.kind = item.parsed.as_ref().map_or(WaveKind::Exclusive, |args| {
            classify_call(Tool::Edit.name(), args)
        });
    }
    (control_calls, data)
}

/// Sideband calls do not fragment data waves, and all calls retain their original
/// position for journaling.
fn prepare_calls(calls: Vec<ToolCall>) -> (Vec<PreparedCall>, VecDeque<PreparedCall>) {
    let mut control = Vec::new();
    let mut data = VecDeque::new();
    for (orig_idx, tc) in calls.into_iter().enumerate() {
        let preview = compact_preview(&tc.arguments, 80);
        let parsed = serde_json::from_str::<Value>(&tc.arguments).map_err(|err| {
            format!(
                "Error: Invalid JSON arguments for tool '{}': {err}",
                tc.name
            )
        });
        let kind = parsed
            .as_ref()
            .map_or(WaveKind::Exclusive, |args| classify_call(&tc.name, args));
        let item = PreparedCall {
            orig_idx,
            tc,
            preview,
            parsed,
            kind,
        };
        if kind == WaveKind::Control {
            control.push(item);
        } else {
            data.push_back(item);
        }
    }
    (control, data)
}

/// Admit a contiguous, conflict-free wave. Resolve paths at its boundary, not
/// at batch entry: an earlier shell or file tool may change path aliases.
fn next_wave(
    data: &mut VecDeque<PreparedCall>,
    cwd: &Path,
) -> Option<(WaveKind, Vec<PreparedCall>)> {
    let first = data.pop_front()?;
    let mut kind = first.kind;
    let mut wave_has_verify = first.has_verify();
    let mut wave = vec![first];
    let mut accesses = Vec::new();
    let ignore_paths = OnceCell::new();
    while let Some(next) = data.front() {
        match (kind, next.kind) {
            (WaveKind::Read | WaveKind::Write, WaveKind::Read | WaveKind::Write) => {
                if wave_has_verify && next.kind == WaveKind::Read {
                    break;
                }
                if kind == WaveKind::Write || next.kind == WaveKind::Write {
                    // Read-only waves do not need filesystem identity checks.
                    accesses.extend(wave[accesses.len()..].iter().map(|item| item.access(cwd)));
                    let access = next.access(cwd);
                    let conflicts = wave
                        .iter()
                        .zip(&accesses)
                        .any(|(prior, prior_access)| match (prior.kind, next.kind) {
                            (WaveKind::Write, _) => {
                                access.conflicts_with_write(prior_access, cwd, &ignore_paths)
                            }
                            (_, WaveKind::Write) => {
                                prior_access.conflicts_with_write(&access, cwd, &ignore_paths)
                            }
                            _ => false,
                        });
                    if conflicts {
                        break;
                    }
                    accesses.push(access);
                    kind = WaveKind::Write;
                }
                wave_has_verify |= next.has_verify();
            }
            (WaveKind::Exec, WaveKind::Exec) => {}
            _ => break,
        }
        wave.push(data.pop_front().expect("front checked above"));
    }
    Some((kind, wave))
}

impl AgentRuntime {
    pub(super) fn build_subagent_ctx(
        &self,
        provider: &ProviderClient,
        turn: &Turn,
        cancel: &watch::Receiver<bool>,
        events: Option<&mpsc::UnboundedSender<AgentEvent>>,
    ) -> ParentSubagentCtx {
        ParentSubagentCtx {
            provider: provider.clone(),
            parent_request: turn.delegation_request().into(),
            constraints: self.constraints.clone(),
            parent_model: self.model.clone(),
            parent_subagent_models: self.subagent_models.clone(),
            parent_context_window: self.context_window,
            parent_reasoning_effort: self.reasoning_effort.clone(),
            parent_session_id: self.session.session_id.clone(),
            parent_session_path: self.session.path.clone(),
            parent_env_context: self.env_context.clone(),
            mcp_servers: std::sync::Arc::clone(&self.mcp_servers),
            depth: self.subagent_depth,
            channels: self.channels.clone(),
            context_broker: self.context_broker.clone(),
            parent_cancel: cancel.clone(),
            events: events.cloned(),
        }
    }

    pub(super) fn ingest_merged_files(&mut self) -> Result<bool> {
        self.ingest_merged_files_with_timing(None)
    }

    fn ingest_merged_files_with_timing(
        &mut self,
        timing: Option<(&mpsc::UnboundedSender<AgentEvent>, Option<&str>)>,
    ) -> Result<bool> {
        let merged_files = self.channels.drain_merged_files();
        if merged_files.is_empty() {
            return Ok(false);
        }
        let started = Instant::now();
        let append = self.session.append(SessionPayload::WorkerChanges {
            paths: merged_files.clone(),
        });
        if let Some((events, id)) = timing {
            emit_timing(events, "persistence", id, started);
        }
        append?;
        if self.gate.armed && self.gate.enable_evidence {
            let started = Instant::now();
            self.gate
                .tracker
                .record_external_modifications(&merged_files, &self.cwd);
            if let Some((events, id)) = timing {
                emit_timing(events, "evidence", id, started);
            }
        }
        Ok(true)
    }

    pub(super) async fn run_authorized_auto_verify(
        &mut self,
        recipe: &crate::agent::execution_graph::VerificationRecipe,
        budget: &mut TurnBudget,
        cancel_rx: &mut watch::Receiver<bool>,
    ) -> Result<(Value, bool)> {
        if self.subagent_mode != SubagentMode::Root || budget.spent() {
            return Ok((
                serde_json::json!({
                    "command": recipe.command,
                    "skipped": true,
                    "reason": "Auto-verification requires a root turn with remaining budget",
                }),
                false,
            ));
        }
        if *cancel_rx.borrow() {
            return Ok((
                serde_json::json!({
                    "command": recipe.command,
                    "skipped": true,
                    "reason": "Cancelled before verification",
                }),
                false,
            ));
        }
        // Reserve and persist budget BEFORE executing the shell command.
        budget.calls = budget.calls.saturating_add(1);
        budget.save(&mut self.session)?;

        if self.gate.armed && self.gate.enable_evidence {
            self.gate.tracker.before_auto_verify(&self.cwd);
        }
        let v = crate::agent::execution_graph::run_verification_recipe(
            recipe,
            &self.cwd,
            &self.session.path,
            self.session.turn_id,
            cancel_rx,
        )
        .await;
        self.session.append(SessionPayload::AutoVerify {
            process: v.process.clone(),
            command: v.command.clone(),
            cwd: v.cwd.clone(),
            is_error: v.is_error,
            output: v.output.clone(),
        })?;
        if self.gate.armed && self.gate.enable_evidence {
            self.gate.tracker.record_auto_verify(
                &v.command,
                &v.cwd,
                v.is_error,
                &v.output,
                &self.cwd,
                v.process.as_ref(),
            );
        }
        let v_args = serde_json::json!({
            "command": v.command,
            "cwd": v.cwd,
        });
        if let Some(mut event) =
            crate::gap::evidence::detect_boundary_event("bash", &v_args, v.is_error, &self.cwd)
        {
            event.time_ms = crate::gap::gate::now_ms();
            self.session.append(SessionPayload::BoundaryEvent {
                event: event.clone(),
            })?;
            self.gate.record_boundary_event(event);
        }
        // Use the same check verdict as the tracker. A recipe can exit
        // successfully without establishing that any check passed.
        use crate::gap::evidence::Outcome;
        let check = v.process.as_ref().and_then(|p| p.verification);
        let passed = match check {
            Some(Outcome::Passed) => Some(!v.is_error),
            Some(Outcome::Failed) => Some(false),
            _ => None,
        };
        let v_json = serde_json::json!({
            "command": v.command,
            "cwd": v.cwd,
            "passed": passed,
            "process":v.process,
            "elapsed_s": v.elapsed_s,
            "output": v.output,
        });
        Ok((v_json, v.is_error))
    }

    fn flush_ordered_slots(
        &mut self,
        slots: &mut [Option<ChatMessage>],
        next_persist: &mut usize,
        events: &mpsc::UnboundedSender<AgentEvent>,
    ) -> Result<()> {
        let mut batch: Vec<SessionPayload> = Vec::new();
        let mut single_id: Option<String> = None;
        let mut has_subagent = false;
        while *next_persist < slots.len() {
            let Some(msg) = slots[*next_persist].take() else {
                break;
            };
            let ChatMessage::Tool {
                tool_call_id,
                tool_name,
                ..
            } = &msg
            else {
                unreachable!("only tool messages enter ordered slots");
            };
            has_subagent |= tool_name == Tool::Subagent.name();
            if batch.is_empty() {
                single_id = Some(tool_call_id.clone());
            } else {
                single_id = None;
            }
            batch.push(SessionPayload::Message { message: msg });
            *next_persist += 1;
        }
        if has_subagent {
            self.snapshot_worker_collection(&mut batch, false);
        }
        if !batch.is_empty() {
            timed(events, "persistence", single_id.as_deref(), || {
                self.session.append_all(batch)
            })?;
        }
        Ok(())
    }

    /// Reserve in model order. Persist charges before launching any new work.
    fn admit_wave(
        &mut self,
        wave_kind: WaveKind,
        wave: &[PreparedCall],
        budget: &mut TurnBudget,
        early_tasks: &mut HashMap<String, EarlyTask>,
        event_tx: &mpsc::UnboundedSender<AgentEvent>,
        queued_at: Instant,
    ) -> Result<AdmittedWave> {
        let mut decisions: Vec<Option<ToolAdmission>> = Vec::with_capacity(wave.len());
        let mut claimed: Vec<Option<EarlyTask>> = Vec::with_capacity(wave.len());
        let mut charged_any = false;

        for item in wave {
            let args_val = item.parsed.as_ref().cloned().unwrap_or(Value::Null);
            let _ = event_tx.send(AgentEvent::ToolCallStart {
                id: item.tc.id.clone(),
                name: item.tc.name.clone(),
                args: args_val,
                args_preview: if item.preview.is_empty() {
                    "{}".into()
                } else {
                    item.preview.clone()
                },
            });
            let early = early_tasks.remove(&item.tc.id).and_then(|t| {
                if t.name == item.tc.name && t.arguments == item.tc.arguments {
                    Some(t)
                } else {
                    t.handle.abort();
                    None
                }
            });
            if item.parsed.is_err() {
                if let Some(e) = early {
                    e.handle.abort();
                }
                decisions.push(None);
                claimed.push(None);
                emit_timing(event_tx, "schedule_wait", Some(&item.tc.id), queued_at);
                continue;
            }
            let decision = admit_tool(&item.tc.name, self.is_tool_allowed(&item.tc.name), budget);
            if decision == ToolAdmission::Allow {
                budget.calls = budget.calls.saturating_add(1);
                charged_any = true;
                let ptools = self.plugins.plugin_tools();
                self.tool_face.mount_with_plugins(&item.tc.name, &ptools);
                claimed.push(early);
            } else {
                if let Some(e) = early {
                    e.handle.abort();
                }
                claimed.push(None);
            }
            decisions.push(Some(decision));
            emit_timing(event_tx, "schedule_wait", Some(&item.tc.id), queued_at);
        }

        // Unclaimed speculative reads in later waves may conflict with this
        // wave's mutations. Never reuse them after the wave executes.
        if wave_kind == WaveKind::Write {
            abort_early_tasks(std::mem::take(early_tasks));
        }

        if charged_any {
            timed(event_tx, "persistence", None, || {
                budget.save(&mut self.session)
            })?;
        }

        Ok(AdmittedWave { decisions, claimed })
    }

    /// Runs sideband control calls (`update_plan`) inline and data/exec calls in
    /// uninterrupted parallel waves while persisting results in exact model order;
    /// claims any speculative early-dispatched tasks from `stream_step`.
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn run_tool_batch(
        &mut self,
        provider: Option<&ProviderClient>,
        tool_calls: Vec<ToolCall>,
        (turn, budget): (&Turn, &mut TurnBudget),
        event_tx: &mpsc::UnboundedSender<AgentEvent>,
        cancel_rx: &mut watch::Receiver<bool>,
        mut early_tasks: HashMap<String, EarlyTask>,
        mut steered: impl FnMut() -> bool,
    ) -> Result<BatchOutcome> {
        // Scheduling wait measures time from batch entry to admission (including any
        // preceding waves), not time spent inside the tool or waiting for ordered writes.
        let queued_at = Instant::now();
        let total = tool_calls.len();
        let can_yield_check = self.is_tool_allowed(Tool::BgTask.name());
        let (control_calls, mut data) = plan_batch(tool_calls, &self.session.entries);
        if self.subagent_mode == SubagentMode::Root && !self.plugins.is_disabled() {
            for item in &mut data {
                if item.parsed.is_ok()
                    && self.plugins.is_plugin_tool(&item.tc.name)
                    && !self.plugins.is_plugin_tool_sequential(&item.tc.name)
                {
                    item.kind = WaveKind::Exec;
                }
            }
        }
        let mut slots: Vec<Option<ChatMessage>> = vec![None; total];
        let mut next_persist = 0usize;
        let mut all_terminated = total > 0;

        // On abort, preserve completed controls behind gaps. Recovery closes only missing calls.
        let flush_on_abort =
            |runtime: &mut Self, slots: &mut [Option<ChatMessage>], next: usize| {
                let Some(last) = slots.iter().rposition(Option::is_some) else {
                    return Ok(());
                };
                let mut first = next;
                for (slot, (tool_call_id, tool_name)) in slots[next..=last]
                    .iter_mut()
                    .zip(recovery::dangling_tool_calls(&runtime.session))
                {
                    slot.get_or_insert_with(|| ChatMessage::Tool {
                        tool_call_id,
                        tool_name,
                        process: None,
                        images: Vec::new(),
                        content: "(not run: turn aborted by user)".into(),
                        is_error: true,
                    });
                }
                runtime.flush_ordered_slots(slots, &mut first, event_tx)
            };

        // 1. Execute sideband control plane (`update_plan`) in 0ms without breaking data waves.
        for item in control_calls {
            if *cancel_rx.borrow() {
                abort_early_tasks(early_tasks);
                flush_on_abort(self, &mut slots, next_persist)?;
                return Ok(BatchOutcome::Aborted);
            }
            if steered() {
                let msg = skipped_tool_message(&item, event_tx, queued_at);
                slots[item.orig_idx] = Some(msg);
                all_terminated = false;
                self.flush_ordered_slots(&mut slots, &mut next_persist, event_tx)?;
                continue;
            }
            let orig_idx = item.orig_idx;
            let (msg, terminated) = self
                .run_exclusive_item(
                    provider,
                    item,
                    (turn, budget),
                    event_tx,
                    cancel_rx,
                    queued_at,
                )
                .await?;
            all_terminated &= terminated;
            slots[orig_idx] = Some(msg);
            self.flush_ordered_slots(&mut slots, &mut next_persist, event_tx)?;
        }

        // 2. Execute data & barrier waves.
        while let Some((wave_kind, mut wave)) = next_wave(&mut data, &self.cwd) {
            // Exec and exclusive waves can have unknown side effects. In a mixed
            // wave any early result claimed here is independent of every write in
            // the wave, and the stream stops launching early reads at mutations.
            if matches!(wave_kind, WaveKind::Exec | WaveKind::Exclusive) {
                abort_early_tasks(std::mem::take(&mut early_tasks));
            }
            if *cancel_rx.borrow() {
                abort_early_tasks(early_tasks);
                flush_on_abort(self, &mut slots, next_persist)?;
                return Ok(BatchOutcome::Aborted);
            }
            if steered() {
                for item in wave {
                    if let Some(early) = early_tasks.remove(&item.tc.id) {
                        early.handle.abort();
                    }
                    let orig_idx = item.orig_idx;
                    slots[orig_idx] = Some(skipped_tool_message(&item, event_tx, queued_at));
                    all_terminated = false;
                }
                self.flush_ordered_slots(&mut slots, &mut next_persist, event_tx)?;
                continue;
            }

            if wave_kind == WaveKind::Exclusive {
                for item in wave {
                    if *cancel_rx.borrow() {
                        abort_early_tasks(early_tasks);
                        flush_on_abort(self, &mut slots, next_persist)?;
                        return Ok(BatchOutcome::Aborted);
                    }
                    if steered() {
                        if let Some(early) = early_tasks.remove(&item.tc.id) {
                            early.handle.abort();
                        }
                        let orig_idx = item.orig_idx;
                        slots[orig_idx] = Some(skipped_tool_message(&item, event_tx, queued_at));
                        all_terminated = false;
                        self.flush_ordered_slots(&mut slots, &mut next_persist, event_tx)?;
                        continue;
                    }
                    let orig_idx = item.orig_idx;
                    let (msg, terminated) = self
                        .run_exclusive_item(
                            provider,
                            item,
                            (turn, budget),
                            event_tx,
                            cancel_rx,
                            queued_at,
                        )
                        .await?;
                    all_terminated &= terminated;
                    slots[orig_idx] = Some(msg);
                    self.flush_ordered_slots(&mut slots, &mut next_persist, event_tx)?;
                }
                continue;
            }

            // Concurrent wave: emit starts, charge budget once for the wave,
            // run sequential plugin `tool.before_call` gates, then run concurrently.
            let AdmittedWave {
                mut decisions,
                mut claimed,
            } = self.admit_wave(
                wave_kind,
                &wave,
                budget,
                &mut early_tasks,
                event_tx,
                queued_at,
            )?;

            let mut wave_terminated = vec![false; wave.len()];
            if self.subagent_mode == SubagentMode::Root && !self.plugins.is_disabled() {
                for idx in 0..wave.len() {
                    if decisions[idx] != Some(ToolAdmission::Allow) {
                        continue;
                    }
                    if !self.plugins.has_before_call_hook(&wave[idx].tc.name) {
                        continue;
                    }
                    let Ok(orig_args) = wave[idx].parsed.clone() else {
                        continue;
                    };
                    match self
                        .plugins
                        .on_tool_before_call(
                            &wave[idx].tc.id,
                            &wave[idx].tc.name,
                            orig_args.clone(),
                            cancel_rx.clone(),
                        )
                        .await
                    {
                        crate::agent::plugins::ToolBeforeCallOutcome::Allow { input } => {
                            if input != orig_args {
                                if let Some(early) = claimed[idx].take() {
                                    early.handle.abort();
                                }
                                wave[idx].parsed = Ok(input);
                            }
                        }
                        crate::agent::plugins::ToolBeforeCallOutcome::Block {
                            reason,
                            terminate,
                        } => {
                            if let Some(early) = claimed[idx].take() {
                                early.handle.abort();
                            }
                            decisions[idx] = Some(ToolAdmission::Block { reason });
                            wave_terminated[idx] = terminate;
                        }
                    }
                }
            }

            let mut check_wave = false;
            // Snapshot evidence baseline at most once before any check-like bash calls in this wave.
            if self.gate.armed && self.gate.enable_evidence {
                for (item, decision) in wave.iter().zip(&decisions) {
                    if item.tc.name == Tool::Bash.name()
                        && *decision == Some(ToolAdmission::Allow)
                        && let Ok(ref args) = item.parsed
                    {
                        let observed = timed(event_tx, "evidence", Some(&item.tc.id), || {
                            self.gate.tracker.before_shell(args, &self.cwd)
                        });
                        if observed {
                            check_wave = true;
                            break;
                        }
                    }
                }
            }

            let outputs = {
                let subagent_ctx = provider
                    .filter(|_| {
                        wave.iter()
                            .any(|item| item.tc.name == Tool::Subagent.name())
                    })
                    .map(|prov| self.build_subagent_ctx(prov, turn, cancel_rx, Some(event_tx)));
                let env = SharedToolEnv {
                    cwd: &self.cwd,
                    views: &self.views,
                    undo: &self.undo,
                    session: &self.session,
                    events: Some(event_tx),
                    subagent_ctx,
                    context_broker: (self.subagent_mode == SubagentMode::Root)
                        .then_some(&self.context_broker),
                    mcp_servers: &self.mcp_servers,
                };
                let plugins_arc = Arc::clone(&self.plugins);
                let turn_id = self.session.turn_id;
                let is_root = self.subagent_mode == SubagentMode::Root;
                let mut pending: FuturesUnordered<_> = wave
                    .iter()
                    .zip(&decisions)
                    .zip(claimed)
                    .enumerate()
                    .map(|(idx, ((item, decision), maybe_early))| {
                        let cancel = cancel_rx.clone();
                        let env_ref = &env;
                        let plugins_ref = Arc::clone(&plugins_arc);
                        let mut terminated = wave_terminated[idx];
                        async move {
                            let mut out = match (&item.parsed, decision, maybe_early) {
                                (Err(msg), _, _) => ToolOutput {
                                    process: None,
                                    content: msg.clone(),
                                    images: Vec::new(),
                                    is_error: true,
                                },
                                (Ok(_), Some(ToolAdmission::Allow), Some(early)) => {
                                    let mut cancel = cancel;
                                    let mut handle = early.handle;
                                    // The speculative body may have completed before batch entry.
                                    // Report only the join wait here, never label it as body time.
                                    let started = Instant::now();
                                    let joined = tokio::select! {
                                        biased;
                                        _ = crate::agent::shell::cancelled(&mut cancel) => {
                                            handle.abort();
                                            None
                                        }
                                        res = &mut handle => Some(res),
                                    };
                                    emit_timing(
                                        event_tx,
                                        "speculative_join_wait",
                                        Some(&item.tc.id),
                                        started,
                                    );
                                    match joined {
                                        Some(Ok(out)) => out,
                                        Some(Err(e)) => ToolOutput {
                                            process: None,
                                            content: format!("Error: early task failed: {e}"),
                                            images: Vec::new(),
                                            is_error: true,
                                        },
                                        None => ToolOutput {
                                            process: None,
                                            content: "Error: Command aborted".into(),
                                            images: Vec::new(),
                                            is_error: true,
                                        },
                                    }
                                }
                                (Ok(args), Some(ToolAdmission::Allow), None) => {
                                    let started = Instant::now();
                                    let out = if is_root
                                        && plugins_ref.is_plugin_tool(&item.tc.name)
                                    {
                                        let ev_progress = event_tx.clone();
                                        let call_id_prog = item.tc.id.clone();
                                        match plugins_ref
                                            .execute_tool(
                                                turn_id,
                                                &item.tc.id,
                                                &item.tc.name,
                                                args,
                                                cancel,
                                                move |tail| {
                                                    let _ = ev_progress.send(
                                                        AgentEvent::ToolProgress {
                                                            id: call_id_prog.clone(),
                                                            tail: truncate_middle(&tail, 2000),
                                                        },
                                                    );
                                                },
                                            )
                                            .await
                                        {
                                            Some(res) => {
                                                terminated = res.terminate;
                                                res.output
                                            }
                                            None => ToolOutput {
                                                process: None,
                                                content: format!(
                                                    "Error: plugin tool '{}' unavailable",
                                                    item.tc.name
                                                ),
                                                images: Vec::new(),
                                                is_error: true,
                                            },
                                        }
                                    } else if can_yield_check
                                        && item.orig_idx + 1 == total
                                        && item.tc.name == Tool::Bash.name()
                                        && jobs::can_yield_check(args)
                                    {
                                        jobs::run_check(
                                            args,
                                            env_ref.cwd,
                                            env_ref.session,
                                            cancel,
                                            |tail| {
                                                let _ = event_tx.send(AgentEvent::ToolProgress {
                                                    id: item.tc.id.clone(),
                                                    tail: truncate_middle(tail, 2000),
                                                });
                                            },
                                        )
                                        .await
                                    } else {
                                        execute_concurrent_tool(
                                            &item.tc.id,
                                            &item.tc.name,
                                            args,
                                            env_ref,
                                            cancel,
                                        )
                                        .await
                                    };
                                    emit_timing(event_tx, "tool_body", Some(&item.tc.id), started);
                                    out
                                }
                                (_, Some(ToolAdmission::Block { reason }), _) => {
                                    blocked_tool_output(reason)
                                }
                                (_, None, _) => unreachable!(),
                            };
                            if item.tc.name == Tool::Edit.name()
                                && decision.as_ref() == Some(&ToolAdmission::Allow)
                            {
                                let mut targets = String::new();
                                if !out.is_error
                                    && out
                                        .content
                                        .starts_with(crate::agent::edit::generated::TARGETS)
                                    && let Some(end) = out.content.find('\n')
                                {
                                    targets = out.content.drain(..=end).collect();
                                }
                                crate::agent::shell::bound_edit_output(
                                    &env_ref.session.path,
                                    &mut out.content,
                                )
                                .await;
                                out.content.insert_str(0, &targets);
                            }
                            redact_tool_output(&item.tc.name, item.parsed.as_ref().ok(), &mut out);
                            let defer_verify = matches!(item.tc.name.as_str(), "edit" | "write")
                                && decision.as_ref() == Some(&ToolAdmission::Allow)
                                && !out.is_error
                                && item.parsed.as_ref().is_ok_and(|a| a["verify"].is_string());
                            if !defer_verify
                                && is_root
                                && decision.as_ref() == Some(&ToolAdmission::Allow)
                                && let Ok(ref args) = item.parsed
                                && plugins_ref.has_after_result_hook(&item.tc.name)
                            {
                                plugins_ref
                                    .on_tool_after_result(
                                        &item.tc.id,
                                        &item.tc.name,
                                        args,
                                        &mut out,
                                    )
                                    .await;
                            }
                            (idx, out, terminated, defer_verify)
                        }
                    })
                    .collect();
                let mut outputs: Vec<Option<(ToolOutput, bool, bool)>> =
                    (0..wave.len()).map(|_| None).collect();
                while let Some((idx, out, terminated, defer_verify)) = pending.next().await {
                    // Completion is a live notification of the bounded body output.
                    // Ordered finalization below owns evidence processing on the
                    // model/journal result; never send a second completion event.
                    // Calls with deferred inline verify emit ToolCallEnd after verify finishes.
                    if wave[idx].tc.name == Tool::Edit.name() && out.is_error {
                        self.telemetry.record_edit_error(false);
                    }
                    if !defer_verify {
                        emit_tool_end(event_tx, &self.telemetry, &wave[idx].tc, &out);
                    }
                    outputs[idx] = Some((out, terminated, defer_verify));
                }
                outputs
            };

            // Feed any auto-merged worker files directly into SessionStore and GAP's EvidenceTracker.
            self.ingest_merged_files_with_timing(Some((event_tx, None)))?;

            if check_wave {
                timed(event_tx, "evidence", None, || {
                    self.gate.tracker.begin_check_results(&self.cwd)
                });
            }
            // Phase 1 finalization: finalize every applied write/edit in wave order
            // so EvidenceTracker and FileViewTracker see all wave writes before any
            // deferred inline verify command runs.
            let mut staged: Vec<(PreparedCall, ToolOutput, bool, bool)> =
                Vec::with_capacity(wave.len());
            for (mut item, out) in wave.into_iter().zip(outputs) {
                let (mut out, terminated, defer_verify) = out.expect("all wave futures completed");
                all_terminated &= terminated;
                if let Ok(ref mut args) = item.parsed {
                    if item.tc.name == Tool::Edit.name() && !out.is_error {
                        crate::agent::edit::generated::recover_targets(args, &out.content);
                    }
                    time_finalization(event_tx, &item.tc.id, &mut self.session, |persist| {
                        finalize_tool_result(
                            &item.tc.name,
                            args,
                            &mut out,
                            &[],
                            &self.cwd,
                            &mut self.gate,
                            persist,
                        );
                    });
                }
                staged.push((item, out, terminated, defer_verify));
            }
            if check_wave {
                self.gate.tracker.end_check_results();
            }

            // Phase 2: run deferred inline verify commands sequentially after all
            // disjoint wave writes are on disk, deduplicating identical commands.
            let mut seen_verifies: HashMap<
                String,
                (bool, Option<crate::gap::evidence::ProcessStatus>),
            > = HashMap::new();
            for (item, mut out, _terminated, defer_verify) in staged {
                if defer_verify && let Ok(ref args) = item.parsed {
                    let cmd_key = args["verify"].as_str().unwrap_or("").trim().to_owned();
                    if let Some((verify_err, proc_status)) = seen_verifies.get(&cmd_key) {
                        out.is_error = *verify_err;
                        out.process = proc_status.clone();
                        out.content = crate::gap::evidence::verified_edit_output(
                            *verify_err,
                            out.process.as_ref(),
                            "[verify deduplicated: identical command already ran after all wave writes applied]",
                            &out.content,
                        );
                    } else {
                        self.run_inline_verify(&item.tc.id, args, &mut out, event_tx, cancel_rx)
                            .await;
                        seen_verifies.insert(cmd_key, (out.is_error, out.process.clone()));
                    }
                    redact_tool_output(&item.tc.name, Some(args), &mut out);
                    if self.subagent_mode == SubagentMode::Root
                        && self.plugins.has_after_result_hook(&item.tc.name)
                    {
                        self.plugins
                            .on_tool_after_result(&item.tc.id, &item.tc.name, args, &mut out)
                            .await;
                    }
                    emit_tool_end(event_tx, &self.telemetry, &item.tc, &out);
                }
                let _ = event_tx.send(AgentEvent::GapStatus(self.gap_status_label().into()));
                slots[item.orig_idx] = Some(ChatMessage::Tool {
                    process: out.process,
                    tool_call_id: item.tc.id,
                    tool_name: item.tc.name,
                    content: out.content,
                    is_error: out.is_error,
                    images: out.images,
                });
            }
            self.flush_ordered_slots(&mut slots, &mut next_persist, event_tx)?;
        }

        abort_early_tasks(early_tasks);
        self.flush_ordered_slots(&mut slots, &mut next_persist, event_tx)?;
        if *cancel_rx.borrow() {
            Ok(BatchOutcome::Aborted)
        } else if all_terminated {
            Ok(BatchOutcome::Terminated)
        } else {
            Ok(BatchOutcome::Continue)
        }
    }

    async fn run_exclusive_item(
        &mut self,
        provider: Option<&ProviderClient>,
        item: PreparedCall,
        (turn, budget): (&Turn, &mut TurnBudget),
        event_tx: &mpsc::UnboundedSender<AgentEvent>,
        cancel_rx: &mut watch::Receiver<bool>,
        queued_at: Instant,
    ) -> Result<(ChatMessage, bool)> {
        let preview = if item.preview.is_empty() {
            "{}".into()
        } else {
            item.preview
        };
        let mut args = match item.parsed {
            Ok(v) => v,
            Err(msg) => {
                if item.tc.name == Tool::Edit.name() {
                    self.telemetry.record_edit_error(false);
                }
                let _ = event_tx.send(AgentEvent::ToolCallStart {
                    id: item.tc.id.clone(),
                    name: item.tc.name.clone(),
                    args: Value::Null,
                    args_preview: preview,
                });
                emit_timing(event_tx, "schedule_wait", Some(&item.tc.id), queued_at);
                let _ = event_tx.send(AgentEvent::ToolCallEnd {
                    process: None,
                    id: item.tc.id.clone(),
                    name: item.tc.name.clone(),
                    is_error: true,
                    output: msg.clone(),
                    output_preview: compact_preview(&msg, 120),
                });
                return Ok((
                    ChatMessage::Tool {
                        process: None,
                        tool_call_id: item.tc.id,
                        tool_name: item.tc.name,
                        content: msg,
                        is_error: true,
                        images: Vec::new(),
                    },
                    false,
                ));
            }
        };
        let _ = event_tx.send(AgentEvent::ToolCallStart {
            id: item.tc.id.clone(),
            name: item.tc.name.clone(),
            args: args.clone(),
            args_preview: preview,
        });

        let mut decision = admit_tool(&item.tc.name, self.is_tool_allowed(&item.tc.name), budget);
        emit_timing(event_tx, "schedule_wait", Some(&item.tc.id), queued_at);
        if decision == ToolAdmission::Allow {
            let ptools = self.plugins.plugin_tools();
            self.tool_face.mount_with_plugins(&item.tc.name, &ptools);
            budget.calls = budget.calls.saturating_add(1);
            timed(event_tx, "persistence", Some(&item.tc.id), || {
                budget.save(&mut self.session)
            })?;
        }

        let mut terminated = false;
        if decision == ToolAdmission::Allow
            && self.subagent_mode == SubagentMode::Root
            && self.plugins.has_before_call_hook(&item.tc.name)
        {
            match self
                .plugins
                .on_tool_before_call(&item.tc.id, &item.tc.name, args.clone(), cancel_rx.clone())
                .await
            {
                crate::agent::plugins::ToolBeforeCallOutcome::Allow { input } => {
                    args = input;
                }
                crate::agent::plugins::ToolBeforeCallOutcome::Block { reason, terminate } => {
                    decision = ToolAdmission::Block { reason };
                    terminated = terminate;
                }
            }
        }

        let allowed = decision == ToolAdmission::Allow;
        let (mut out, undone_paths) = match decision {
            ToolAdmission::Allow if item.tc.name == Tool::ToolSearch.name() => {
                let started = Instant::now();
                let all_specs = self.all_tool_specs();
                let ptools = self.plugins.plugin_tools();
                let content = self
                    .tool_face
                    .execute_search_with_plugins(&args, &all_specs, &ptools);
                emit_timing(event_tx, "tool_body", Some(&item.tc.id), started);
                (
                    ToolOutput {
                        process: None,
                        content,
                        images: Vec::new(),
                        is_error: false,
                    },
                    Vec::new(),
                )
            }
            ToolAdmission::Allow
                if self.subagent_mode == SubagentMode::Root
                    && self.plugins.is_plugin_tool(&item.tc.name) =>
            {
                let started = Instant::now();
                let ev_progress = event_tx.clone();
                let call_id_prog = item.tc.id.clone();
                let res = self
                    .plugins
                    .execute_tool(
                        self.session.turn_id,
                        &item.tc.id,
                        &item.tc.name,
                        &args,
                        cancel_rx.clone(),
                        move |tail| {
                            let _ = ev_progress.send(AgentEvent::ToolProgress {
                                id: call_id_prog.clone(),
                                tail: truncate_middle(&tail, 2000),
                            });
                        },
                    )
                    .await;
                emit_timing(event_tx, "tool_body", Some(&item.tc.id), started);
                match res {
                    Some(outcome) => {
                        terminated = outcome.terminate;
                        (outcome.output, Vec::new())
                    }
                    None => (
                        ToolOutput {
                            process: None,
                            content: format!("Error: plugin tool '{}' unavailable", item.tc.name),
                            images: Vec::new(),
                            is_error: true,
                        },
                        Vec::new(),
                    ),
                }
            }
            ToolAdmission::Allow if item.tc.name == Tool::ToolRegister.name() => {
                let started = Instant::now();
                let out = match crate::agent::script_tools::exec_tool_register(&args) {
                    Ok(content) => ToolOutput {
                        process: None,
                        content,
                        images: Vec::new(),
                        is_error: false,
                    },
                    Err(e) => ToolOutput {
                        process: None,
                        content: format!("Error: {e:#}"),
                        images: Vec::new(),
                        is_error: true,
                    },
                };
                emit_timing(event_tx, "tool_body", Some(&item.tc.id), started);
                (out, Vec::new())
            }
            ToolAdmission::Allow if item.tc.name == Tool::Subagent.name() => match provider {
                Some(prov) => {
                    let parent_ctx = self.build_subagent_ctx(prov, turn, cancel_rx, Some(event_tx));
                    let started = Instant::now();
                    let result = subagent::execute_parent_owned(
                        &item.tc.id,
                        &args,
                        &self.cwd,
                        &parent_ctx,
                        cancel_rx.clone(),
                        Some(event_tx),
                    )
                    .await;
                    emit_timing(event_tx, "tool_body", Some(&item.tc.id), started);
                    match result {
                        Ok(subagent::ParentSubagentActionResult::Wait {
                            mut outcomes,
                            still_running,
                        }) => {
                            self.ingest_merged_files_with_timing(Some((
                                event_tx,
                                Some(&item.tc.id),
                            )))?;
                            let mut verify_failed = false;
                            let mut results = Vec::with_capacity(outcomes.len());
                            for outcome in &mut outcomes {
                                if let Some(recipe) = outcome.pending_verify.take() {
                                    let (v_json, v_err) = self
                                        .run_authorized_auto_verify(&recipe, budget, cancel_rx)
                                        .await?;
                                    outcome.result["verification"] = v_json;
                                    verify_failed |= v_err;
                                }
                                results.push(outcome.result.clone());
                            }
                            subagent::trim_batch_outlines(&mut results);
                            let has_error =
                                verify_failed || results.iter().any(subagent::result_is_error);
                            let content = serde_json::to_string_pretty(&serde_json::json!({
                                "collected": results.len(),
                                "still_running": still_running,
                                "results": results,
                            }))?;
                            (
                                ToolOutput {
                                    process: None,
                                    content,
                                    images: Vec::new(),
                                    is_error: has_error,
                                },
                                Vec::new(),
                            )
                        }
                        Ok(subagent::ParentSubagentActionResult::Run {
                            outcomes,
                            mut verification,
                            pending_verify,
                        }) => {
                            self.ingest_merged_files_with_timing(Some((
                                event_tx,
                                Some(&item.tc.id),
                            )))?;
                            let mut verify_failed = false;
                            if let Some(recipe) = pending_verify {
                                let (v_json, v_err) = self
                                    .run_authorized_auto_verify(&recipe, budget, cancel_rx)
                                    .await?;
                                verification = Some(v_json);
                                verify_failed |= v_err;
                            }
                            let mut results: Vec<Value> =
                                outcomes.into_iter().map(|o| o.result).collect();
                            subagent::trim_batch_outlines(&mut results);
                            let has_error =
                                verify_failed || results.iter().any(subagent::result_is_error);
                            let content = if results.len() == 1 && verification.is_none() {
                                serde_json::to_string_pretty(&results[0])?
                            } else {
                                let mut payload = serde_json::json!({ "results": results });
                                if let Some(v) = verification {
                                    payload["verification"] = v;
                                }
                                serde_json::to_string_pretty(&payload)?
                            };
                            (
                                ToolOutput {
                                    process: None,
                                    content,
                                    images: Vec::new(),
                                    is_error: has_error,
                                },
                                Vec::new(),
                            )
                        }
                        Err(e) => (
                            ToolOutput {
                                process: None,
                                content: format!("Error: {e:#}"),
                                images: Vec::new(),
                                is_error: true,
                            },
                            Vec::new(),
                        ),
                    }
                }
                None => (
                    ToolOutput {
                        process: None,
                        content:
                            "Error: subagent tool is unavailable without an active provider context"
                                .into(),
                        images: Vec::new(),
                        is_error: true,
                    },
                    Vec::new(),
                ),
            },
            ToolAdmission::Allow => {
                let mut ctx = ExclusiveToolContext {
                    call_id: &item.tc.id,
                    cwd: &self.cwd,
                    views: &self.views,
                    undo: &self.undo,
                    #[cfg(test)]
                    gate: &mut self.gate,
                    session: &mut self.session,
                    cancel_rx,
                    events: Some(event_tx),
                    mcp_servers: &self.mcp_servers,
                };
                let started = Instant::now();
                let result = execute_exclusive_tool(&item.tc.name, &args, &mut ctx).await;
                emit_timing(event_tx, "tool_body", Some(&item.tc.id), started);
                result
            }
            ToolAdmission::Block { reason } => (blocked_tool_output(&reason), Vec::new()),
        };

        redact_tool_output(&item.tc.name, Some(&args), &mut out);
        let verify = matches!(item.tc.name.as_str(), "edit" | "write")
            && !out.is_error
            && args["verify"].is_string();
        if item.tc.name == Tool::Edit.name() {
            // Keep resolved paths out of the bounded diff so truncation cannot
            // lose evidence, even for long workspace paths.
            let mut targets = String::new();
            if !out.is_error
                && out
                    .content
                    .starts_with(crate::agent::edit::generated::TARGETS)
                && let Some(end) = out.content.find('\n')
            {
                crate::agent::edit::generated::recover_targets(&mut args, &out.content);
                targets = out.content.drain(..=end).collect();
            }
            crate::agent::shell::bound_edit_output(&self.session.path, &mut out.content).await;
            out.content.insert_str(0, &targets);
        }
        time_finalization(event_tx, &item.tc.id, &mut self.session, |persist| {
            finalize_tool_result(
                &item.tc.name,
                &args,
                &mut out,
                &undone_paths,
                &self.cwd,
                &mut self.gate,
                persist,
            );
        });
        if item.tc.name == Tool::Edit.name() && out.is_error {
            self.telemetry.record_edit_error(false);
        }
        if verify {
            self.run_inline_verify(&item.tc.id, &args, &mut out, event_tx, cancel_rx)
                .await;
        }
        let _ = event_tx.send(AgentEvent::GapStatus(self.gap_status_label().into()));
        redact_tool_output(&item.tc.name, Some(&args), &mut out);
        if allowed
            && self.subagent_mode == SubagentMode::Root
            && self.plugins.has_after_result_hook(&item.tc.name)
        {
            self.plugins
                .on_tool_after_result(&item.tc.id, &item.tc.name, &args, &mut out)
                .await;
        }
        emit_tool_end(event_tx, &self.telemetry, &item.tc, &out);
        if item.tc.name == Tool::Schedule.name() && !out.is_error {
            let _ = event_tx.send(AgentEvent::Alarms(self.alarms()));
        }
        if item.tc.name == Tool::UpdatePlan.name() && !out.is_error {
            let _ = event_tx.send(AgentEvent::Plan(self.session.latest_plan()));
        }
        Ok((
            ChatMessage::Tool {
                process: out.process,
                tool_call_id: item.tc.id,
                tool_name: item.tc.name,
                content: out.content,
                is_error: out.is_error,
                images: out.images,
            },
            terminated,
        ))
    }

    async fn run_inline_verify(
        &mut self,
        call_id: &str,
        args: &Value,
        out: &mut ToolOutput,
        event_tx: &mpsc::UnboundedSender<AgentEvent>,
        cancel_rx: &watch::Receiver<bool>,
    ) {
        let verify_targets = crate::agent::edit::snapshot_verify_targets(
            &self.views,
            &self.cwd,
            &crate::gap::evidence::write_edit_paths(args),
        );
        let check =
            serde_json::json!({"command":args["verify"], "timeout":args["verify_timeout_sec"]});
        if self.gate.armed && self.gate.enable_evidence {
            self.gate.tracker.before_shell(&check, &self.cwd);
        }
        let env = SharedToolEnv {
            cwd: &self.cwd,
            views: &self.views,
            undo: &self.undo,
            session: &self.session,
            events: Some(event_tx),
            subagent_ctx: None,
            context_broker: None,
            mcp_servers: &self.mcp_servers,
        };
        // Keep the original command for evidence and journal replay.
        let mut execution = check.clone();
        let script = args["verify"].as_str().unwrap();
        #[cfg(windows)]
        let bash = crate::agent::shell_launch::launch(script)
            .0
            .to_string_lossy()
            .to_ascii_lowercase()
            .ends_with("bash.exe");
        #[cfg(not(windows))]
        let bash = true;
        if bash {
            execution["command"] = format!("set -o pipefail\n{script}").into();
        }
        let mut result =
            execute_concurrent_tool(call_id, "bash", &execution, &env, cancel_rx.clone()).await;
        let verify_modified =
            crate::agent::edit::refresh_verify_targets(&self.views, &verify_targets);
        if !verify_modified.is_empty() {
            out.content.push_str(&format!(
                "\n[note: verify modified edited file(s): {}; line numbers may have shifted — use oldText or read before line-based edits]",
                verify_modified.join(", ")
            ));
        }
        time_finalization(event_tx, call_id, &mut self.session, |persist| {
            finalize_tool_result(
                "bash",
                &check,
                &mut result,
                &[],
                &self.cwd,
                &mut self.gate,
                persist,
            );
        });
        let verify_err = result.is_error || result.process.as_ref().is_some_and(|s| s.failed());
        out.process = result.process.take();
        out.is_error = verify_err;
        if verify_err {
            self.telemetry.record_edit_error(true);
            let context =
                crate::agent::edit::verify_context(&result.content, &self.cwd, &verify_targets);
            if !context.is_empty() {
                let at = if out
                    .content
                    .starts_with(crate::agent::edit::generated::TARGETS)
                {
                    out.content.find('\n').map_or(0, |pos| pos + 1)
                } else {
                    0
                };
                out.content.insert_str(at, &context);
            }
        }
        out.content = crate::gap::evidence::verified_edit_output(
            verify_err,
            out.process.as_ref(),
            &result.content,
            &out.content,
        );
    }
}

pub(super) fn abort_early_tasks(tasks: HashMap<String, EarlyTask>) {
    for (_, task) in tasks {
        task.handle.abort();
    }
}

fn skipped_tool_message(
    item: &PreparedCall,
    event_tx: &mpsc::UnboundedSender<AgentEvent>,
    queued_at: Instant,
) -> ChatMessage {
    emit_timing(event_tx, "schedule_wait", Some(&item.tc.id), queued_at);
    let skip_msg = "[Skipped] Not run because user sent an immediate message.".to_string();
    let _ = event_tx.send(AgentEvent::ToolCallEnd {
        process: None,
        id: item.tc.id.clone(),
        name: item.tc.name.clone(),
        is_error: true,
        output: skip_msg.clone(),
        output_preview: skip_msg.clone(),
    });
    ChatMessage::Tool {
        process: None,
        tool_call_id: item.tc.id.clone(),
        tool_name: item.tc.name.clone(),
        content: skip_msg,
        is_error: true,
        images: Vec::new(),
    }
}

fn blocked_tool_output(reason: &str) -> ToolOutput {
    let content =
        if reason.starts_with("Error:") || reason.starts_with('[') || reason.starts_with("Blocked")
        {
            reason.to_owned()
        } else {
            format!("[Blocked by harness] {reason}")
        };
    ToolOutput {
        process: None,
        content,
        images: Vec::new(),
        is_error: true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tc(id: &str, name: &str, args: &str) -> ToolCall {
        ToolCall {
            id: id.into(),
            name: name.into(),
            arguments: args.into(),
        }
    }

    #[test]
    fn admission_preserves_denial_precedence_and_does_not_charge() {
        let mut budget = TurnBudget::default().with_max_calls(Some(1));
        assert_eq!(admit_tool("read", true, &budget), ToolAdmission::Allow);
        assert_eq!(budget.calls, 0);
        budget.calls = 1;
        assert!(
            matches!(admit_tool("read",true,&budget),ToolAdmission::Block{reason} if reason.contains("limit"))
        );
        assert!(
            matches!(admit_tool("edit",false,&budget),ToolAdmission::Block{reason} if reason.contains("disabled"))
        );
        assert_eq!(budget.calls, 1);
    }

    #[test]
    fn edit_retry_cannot_share_a_batch_with_control_calls() {
        let (controls, data) = plan_batch(
            vec![
                tc("1", "update_plan", "{}"),
                tc("2", "edit", r#"{"retry":1}"#),
            ],
            &[],
        );
        assert_eq!(controls.len(), 1);
        assert_eq!(data[0].orig_idx, 1);
        assert_eq!(data[0].kind, WaveKind::Exclusive);
        assert!(data[0].parsed.as_ref().unwrap_err().contains("alone"));
    }

    #[test]
    fn shell_yield_keeps_foreground_and_background_contracts() {
        use serde_json::json;
        let route = |args: Value| {
            let mut call = canonical_call(tc("id", "bash", &args.to_string()));
            allow_shell_yield(&mut call);
            (
                call.name,
                serde_json::from_str::<Value>(&call.arguments).unwrap(),
            )
        };
        for cmd in [
            "npm ci",
            "git -C repo fetch",
            "gh api repos/a/b",
            "curl -I localhost",
        ] {
            let (name, args) = route(json!({"command":cmd}));
            assert_eq!(name, "bg_task");
            assert_eq!(args["yield_ms"], 10000);
            assert_eq!(args["lifecycle"], "linked");
            assert_eq!(args["callback"], true);
        }
        for args in [
            json!({"command":"git status"}),
            json!({"command":"npm ci","yield_ms":0}),
            json!({"command":"git fetch","timeout":4}),
        ] {
            assert_eq!(route(args).0, "bash");
        }
        let (_, explicit) = route(json!({"command":"sleep 20","yield_ms":25,"timeout":65}));
        assert_eq!(explicit["timeout"], 65);
        assert_eq!(explicit["yield_ms"], 25);
        let (_, bg) = route(json!({"command":"npm ci","background":true,"callback":false}));
        assert!(bg.get("yield_ms").is_none());
        assert_eq!(bg["callback"], false);
    }

    #[test]
    fn empty_retry_preserves_real_edits_and_validation() {
        use serde_json::json;
        let normalized = |args: Value| -> Value {
            let call = canonical_call(tc("id", "edit", &args.to_string()));
            serde_json::from_str(&call.arguments).unwrap()
        };
        let flat = json!({"path":"x","afterLine":2,"newText":"tail","verify":"exit 7"});
        assert_eq!(
            normalized(flat),
            json!({"path":"x","edits":[{"afterLine":2,"newText":"tail"}],"verify":"exit 7"})
        );
        let create =
            json!({"path":"new","content":"","edits":[],"files":[],"fixes":[],"retry":" "});
        assert_eq!(normalized(create), json!({"path":"new","content":""}));
        let batch =
            json!({"files":[{"path":"a","edits":[{"oldText":"a","newText":""}]}],"verify":"check"});
        let mut padded = batch.clone();
        for key in ["retry", "path", "content"] {
            padded[key] = json!("");
        }
        let mut expected = batch;
        expected["content"] = json!("");
        assert_eq!(normalized(padded), expected);
        let ambiguous = json!({"path":"a","content":"new","edits":[{}],"fixes":[{}]});
        let mut invalid = ambiguous.clone();
        invalid["retry"] = json!("");
        assert_eq!(normalized(invalid), ambiguous);
        for retry in [json!("draft"), json!(42)] {
            let args = json!({"retry":retry,"fixes":[]});
            assert_eq!(normalized(args.clone()), args);
        }
    }

    fn partition_waves(
        calls: Vec<ToolCall>,
        cwd: &Path,
    ) -> (Vec<PreparedCall>, Vec<(WaveKind, Vec<PreparedCall>)>) {
        let (control, mut data) = prepare_calls(calls);
        (
            control,
            std::iter::from_fn(|| next_wave(&mut data, cwd)).collect(),
        )
    }

    #[test]
    fn reading_directory_observes_parent_ignore_writes() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("src")).unwrap();
        let (_, waves) = partition_waves(
            vec![
                tc(
                    "ignore",
                    "edit",
                    r#"{"path":".gitignore","content":"src/"}"#,
                ),
                tc("list", "read", r#"{"path":"src"}"#),
            ],
            dir.path(),
        );
        assert_eq!(waves.len(), 2);
    }

    #[test]
    fn mixed_waves_stop_at_search_scope_and_unknown_access() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path();
        let calls = vec![
            tc("grep", "grep", r#"{"path":"src","pattern":"marker"}"#),
            tc(
                "independent",
                "edit",
                r#"{"path":"output.txt","content":"x"}"#,
            ),
            tc("read", "read", r#"{"path":"input.txt"}"#),
            tc("inside", "edit", r#"{"path":"src/new.txt","content":"x"}"#),
            tc(
                "ignore",
                "edit",
                r#"{"path":".gitignore","content":"src/"}"#,
            ),
            tc("glob", "glob", r#"{"path":"src","pattern":"*"}"#),
            tc("shell", "bash", r#"{"command":"git status"}"#),
            tc("after", "edit", r#"{"path":"other.txt","content":"x"}"#),
            tc("unknown", "mcp_call", "{}"),
            tc("last", "read", r#"{"path":"input.txt"}"#),
        ];
        let (_, waves) = partition_waves(calls, cwd);
        let ids: Vec<Vec<&str>> = waves
            .iter()
            .map(|(_, wave)| wave.iter().map(|item| item.tc.id.as_str()).collect())
            .collect();
        assert_eq!(
            ids,
            [
                vec!["grep", "independent", "read"],
                vec!["inside", "ignore"],
                vec!["glob", "shell"],
                vec!["after"],
                vec!["unknown"],
                vec!["last"],
            ]
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_new_target_through_a_symlinked_parent_is_not_independent() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path();
        std::fs::create_dir(cwd.join("real")).unwrap();
        std::os::unix::fs::symlink("real", cwd.join("alias")).unwrap();
        let (_, waves) = partition_waves(
            vec![
                tc("write", "edit", r#"{"path":"alias/new","content":"x"}"#),
                tc("read", "read", r#"{"path":"real/new"}"#),
            ],
            cwd,
        );
        assert_eq!(waves.len(), 2);
    }

    #[tokio::test]
    async fn independent_write_and_read_finish_while_grep_is_pending() {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path().join("ws");
        std::fs::create_dir_all(ws.join("src")).unwrap();
        std::fs::write(ws.join("input.txt"), "unrelated input").unwrap();
        let session = SessionStore::open_at(dir.path().join("session.jsonl")).unwrap();
        let mut rt =
            AgentRuntime::assemble_isolated(ws.clone(), "test-model".into(), session).unwrap();
        let turn = Turn::new("check mixed wave".into());
        let mut budget = TurnBudget::load(&rt.session, None).unwrap();
        let (event_tx, mut events) = mpsc::unbounded_channel();
        let (_cancel_tx, mut cancel_rx) = watch::channel(false);
        let grep = tc("slow", "grep", r#"{"path":"src","pattern":"marker"}"#);
        let (release, wait) = tokio::sync::oneshot::channel();
        let early = HashMap::from([(
            grep.id.clone(),
            EarlyTask {
                name: grep.name.clone(),
                arguments: grep.arguments.clone(),
                handle: tokio::spawn(async move {
                    wait.await.unwrap();
                    ToolOutput {
                        process: None,
                        content: "grep released".into(),
                        images: vec![],
                        is_error: false,
                    }
                }),
            },
        )]);
        let calls = vec![
            grep,
            tc("before", "read", r#"{"path":"input.txt"}"#),
            tc(
                "write",
                "edit",
                r#"{"path":"output.txt","content":"new content"}"#,
            ),
            tc("independent", "read", r#"{"path":"input.txt"}"#),
            tc("dependent", "read", r#"{"path":"./output.txt"}"#),
        ];
        let rendezvous = async {
            let mut fast = 0;
            while let Some(event) = events.recv().await {
                if let AgentEvent::ToolCallEnd {
                    id,
                    output,
                    is_error,
                    ..
                } = event
                {
                    assert!(!is_error, "{id}: {output}");
                    match id.as_str() {
                        "write" | "independent" => fast += 1,
                        "before" => {}
                        _ => panic!("{id} finished before grep was released"),
                    }
                    if fast == 2 {
                        break;
                    }
                }
            }
            release.send(()).unwrap();
        };
        let (result, ()) = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            tokio::join!(
                rt.run_tool_batch(
                    None,
                    calls,
                    (&turn, &mut budget),
                    &event_tx,
                    &mut cancel_rx,
                    early,
                    || false
                ),
                rendezvous
            )
        })
        .await
        .expect("unrelated calls should finish without waiting for grep");
        assert!(!result.unwrap().is_aborted());
        let results: Vec<_> = rt
            .session
            .entries
            .iter()
            .filter_map(|entry| match &entry.payload {
                SessionPayload::Message {
                    message:
                        ChatMessage::Tool {
                            tool_call_id,
                            content,
                            ..
                        },
                } => Some((tool_call_id.as_str(), content.as_str())),
                _ => None,
            })
            .collect();
        assert_eq!(
            results.iter().map(|(id, _)| *id).collect::<Vec<_>>(),
            ["slow", "before", "write", "independent", "dependent"]
        );
        assert!(results[4].1.contains("new content"));
    }

    #[test]
    fn partitions_sideband_control_and_uninterrupted_parallel_waves() {
        let cwd = Path::new("/tmp");
        let calls = vec![
            tc("1", "read", r#"{"path":"a.rs"}"#),
            tc(
                "1b",
                "update_plan",
                r#"{"steps":[{"id":"s1","goal":"g","status":"in_progress"}]}"#,
            ),
            tc("2", "grep", r#"{"pattern":"foo"}"#),
            tc("3", "glob", r#"{"pattern":"*.rs"}"#),
            tc("4", "edit", r#"{"path":"a.rs","content":"x"}"#),
            tc("5", "edit", r#"{"path":"b.rs","edits":[]}"#),
            tc("6", "edit", r#"{"path":"a.rs","edits":[]}"#), // conflicts with #4 -> new wave
            tc("7", "bash", r#"{"command":"echo 1"}"#),
            tc("8", "bash", r#"{"command":"echo 2"}"#),
            tc("9", "schedule", r#"{}"#),
        ];
        let (control, waves) = partition_waves(calls, cwd);
        assert_eq!(control.len(), 1);
        assert_eq!(control[0].tc.id, "1b");
        assert_eq!(waves.len(), 5);
        // Sideband update_plan did NOT split the Read wave!
        assert_eq!((waves[0].0, waves[0].1.len()), (WaveKind::Read, 3));
        assert_eq!((waves[1].0, waves[1].1.len()), (WaveKind::Write, 2));
        assert_eq!((waves[2].0, waves[2].1.len()), (WaveKind::Write, 1));
        assert_eq!((waves[3].0, waves[3].1.len()), (WaveKind::Exec, 2));
        assert_eq!((waves[4].0, waves[4].1.len()), (WaveKind::Exclusive, 1));
    }

    #[test]
    fn readonly_bash_classifier_accepts_safe_queries_and_rejects_mutations() {
        for safe in [
            r#"{"command":"git status -sb"}"#,
            r#"{"command":"git -C repo diff --stat"}"#,
            r#"{"command":"git log -n 5 --oneline"}"#,
            r#"{"command":"git branch --show-current"}"#,
            r#"{"command":"rg -n fn src/ | wc -l"}"#,
            r#"{"command":"ls -la src | head -n 20"}"#,
            r#"{"command":"find src -name '*.rs'"}"#,
        ] {
            let v: Value = serde_json::from_str(safe).unwrap();
            assert!(is_readonly_bash(&v), "expected readonly: {safe}");
        }
        for unsafe_cmd in [
            r#"{"command":"sort -uo out in"}"#,
            r#"{"command":"rg --pre=filter pattern"}"#,
            r#"{"command":"find . -fprint0 output"}"#,
            r#"{"command":"uniq input file"}"#,
            r#"{"command":"git diff --output=patch"}"#,
            r#"{"command":"cargo test"}"#,
            r#"{"command":"git checkout main"}"#,
            r#"{"command":"git branch -D old"}"#,
            r#"{"command":"git status > out.txt"}"#,
            r#"{"command":"ls && rm -rf tmp"}"#,
            r#"{"command":"ls; touch x"}"#,
            r#"{"command":"find . -delete"}"#,
            r#"{"command":"find . -exec rm {} +"}"#,
            r#"{"command":"sort -o out.txt in.txt"}"#,
            r#"{"command":"cat $(touch pwn)"}"#,
            r#"{"command":"ls","background":true}"#,
        ] {
            let v: Value = serde_json::from_str(unsafe_cmd).unwrap();
            assert!(!is_readonly_bash(&v), "expected non-readonly: {unsafe_cmd}");
        }
    }

    #[test]
    fn readonly_bash_merges_into_read_wave_without_barrier() {
        let cwd = Path::new("/tmp");
        let calls = vec![
            tc("1", "read", r#"{"path":"a.rs"}"#),
            tc("2", "bash", r#"{"command":"git status -sb"}"#),
            tc("3", "grep", r#"{"pattern":"foo"}"#),
            tc("4", "bash", r#"{"command":"rg -n bar src | head -n 5"}"#),
            tc("5", "bash", r#"{"command":"cargo test"}"#),
        ];
        let (_control, waves) = partition_waves(calls, cwd);
        assert_eq!(waves.len(), 2);
        assert_eq!((waves[0].0, waves[0].1.len()), (WaveKind::Read, 4));
        assert_eq!((waves[1].0, waves[1].1.len()), (WaveKind::Exec, 1));
    }

    #[tokio::test]
    async fn abort_keeps_completed_control_after_unstarted_call() {
        let dir = tempfile::tempdir().unwrap();
        let session = SessionStore::open_at(dir.path().join("session.jsonl")).unwrap();
        let mut rt =
            AgentRuntime::assemble_isolated(dir.path().to_owned(), "test".into(), session).unwrap();
        let calls = vec![
            tc("r", "read", r#"{"path":"missing"}"#),
            tc("p", "tool_search", r#"{"names":["web_fetch"]}"#),
        ];
        rt.session
            .append(SessionPayload::Message {
                message: ChatMessage::Assistant {
                    content: String::new(),
                    thinking: String::new(),
                    tool_calls: calls.clone(),
                    anthropic: None,
                    responses: None,
                },
            })
            .unwrap();
        let mut budget = TurnBudget::load(&rt.session, None).unwrap();
        let (tx, _events) = mpsc::unbounded_channel();
        let (cancel, mut rx) = watch::channel(false);
        let result = rt
            .run_tool_batch(
                None,
                calls,
                (&Turn::new("cancel".into()), &mut budget),
                &tx,
                &mut rx,
                HashMap::new(),
                || {
                    cancel.send_replace(true);
                    false
                },
            )
            .await
            .unwrap();
        assert!(result.is_aborted());
        assert!(recovery::dangling_tool_calls(&rt.session).is_empty());
        assert!(
            matches!(&rt.session.entries.last().unwrap().payload,SessionPayload::Message{message:ChatMessage::Tool{tool_call_id,content,..}} if tool_call_id=="p" && content.contains("web_fetch"))
        );
    }

    #[tokio::test]
    async fn parallel_exec_wave_runs_concurrently_and_preserves_order() {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path().join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        let session = SessionStore::open_at(dir.path().join("session.jsonl")).unwrap();
        let mut rt = AgentRuntime::assemble_isolated(ws, "test-model".into(), session).unwrap();
        let turn = Turn::new("parallel check".into());
        let mut budget = TurnBudget::load(&rt.session, None).unwrap();
        let (event_tx, _event_rx) = mpsc::unbounded_channel();
        let (_cancel_tx, mut cancel_rx) = watch::channel(false);

        // File-barrier rendezvous proves all 3 bash calls execute concurrently in the same
        // wave (sideband update_plan does not split the wave) without wall-clock flakiness.
        let calls = vec![
            tc(
                "c1",
                "bash",
                r#"{"command":"touch ready1; i=0; while [ ! -f ready2 ] || [ ! -f ready3 ]; do i=$((i+1)); [ $i -gt 200 ] && echo timeout && exit 1; sleep 0.05; done; echo first"}"#,
            ),
            tc(
                "p1",
                "update_plan",
                r#"{"steps":[{"id":"s1","goal":"run","status":"in_progress"}]}"#,
            ),
            tc(
                "c2",
                "bash",
                r#"{"command":"touch ready2; i=0; while [ ! -f ready1 ] || [ ! -f ready3 ]; do i=$((i+1)); [ $i -gt 200 ] && echo timeout && exit 1; sleep 0.05; done; echo second"}"#,
            ),
            tc(
                "c3",
                "bash",
                r#"{"command":"touch ready3; i=0; while [ ! -f ready1 ] || [ ! -f ready2 ]; do i=$((i+1)); [ $i -gt 200 ] && echo timeout && exit 1; sleep 0.05; done; echo third"}"#,
            ),
        ];
        let aborted = rt
            .run_tool_batch(
                None,
                calls,
                (&turn, &mut budget),
                &event_tx,
                &mut cancel_rx,
                HashMap::new(),
                || false,
            )
            .await
            .unwrap();
        assert!(!aborted.is_aborted());

        let results: Vec<(&str, &str)> = rt
            .session
            .entries
            .iter()
            .filter_map(|e| match &e.payload {
                SessionPayload::Message {
                    message:
                        ChatMessage::Tool {
                            tool_call_id,
                            content,
                            ..
                        },
                } => Some((tool_call_id.as_str(), content.trim())),
                _ => None,
            })
            .collect();
        assert_eq!(results.len(), 4);
        assert_eq!(results[0], ("c1", "first"));
        assert_eq!(results[1].0, "p1");
        assert_eq!(results[2], ("c2", "second"));
        assert_eq!(results[3], ("c3", "third"));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn draft_corrections_reuse_prevalidated_files_and_verify_once() {
        use serde_json::json;
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path().join("ws");
        std::fs::create_dir(&ws).unwrap();
        let path = ws.join("calc.py");
        std::fs::write(&path, "a = 1\nb = 2\nc = 3\n").unwrap();
        let session = SessionStore::open_at(dir.path().join("session.jsonl")).unwrap();
        let mut rt = AgentRuntime::assemble_isolated(ws.clone(), "test".into(), session).unwrap();
        rt.gate.begin_request();
        rt.views
            .lock()
            .unwrap()
            .record(&path, &std::fs::read(&path).unwrap());
        let turn = Turn::new("fix".into());
        let mut budget = TurnBudget::load(&rt.session, None).unwrap();
        let (tx, _events) = mpsc::unbounded_channel();
        let (_cancel, mut rx) = watch::channel(false);
        let test = "import unittest, calc\nclass T(unittest.TestCase):\n def test_n(self): self.assertEqual(calc.a + calc.b + calc.c, 60)\n";
        std::fs::write(ws.join("test_calc.py"), "placeholder").unwrap();
        let cases = [
            (
                "bad",
                json!({"files":[{"path":"test_calc.py","edits":[{"oldText":"placeholder","newText":test}]},{"path":"calc.py","edits":[
                {"startLine":1,"newText":"a = 10"},{"startLine":2,"endLine":1,".newText":"","newText":"b = 20"}]}],"verify":"python3 -m unittest test_calc.py"}),
                true,
            ),
            (
                "correct-key",
                json!({"retry":"bad","fixes":[{"file":2,"op":2,"removeField":".newText"}]}),
                true,
            ),
            (
                "wrong-index",
                json!({"retry":"correct-key","fixes":[{"file":0,"op":2,"endLine":2}]}),
                true,
            ),
            (
                "apply",
                json!({"retry":"correct-key","fixes":[{"file":2,"op":2,"endLine":2},{"file":2,"op":3,"startLine":3,"newText":"c = 30"}]}),
                false,
            ),
            (
                "again",
                json!({"retry":"apply","verify":"touch leaked"}),
                true,
            ),
        ];
        for (id, args, error) in cases {
            let call = tc(id, "edit", &args.to_string());
            rt.session
                .append(SessionPayload::Message {
                    message: ChatMessage::Assistant {
                        content: String::new(),
                        thinking: String::new(),
                        tool_calls: vec![call.clone()],
                        anthropic: None,
                        responses: None,
                    },
                })
                .unwrap();
            let aborted = rt
                .run_tool_batch(
                    None,
                    vec![call],
                    (&turn, &mut budget),
                    &tx,
                    &mut rx,
                    HashMap::new(),
                    || false,
                )
                .await
                .unwrap();
            assert!(!aborted.is_aborted(), "{id}");
            let SessionPayload::Message {
                message:
                    ChatMessage::Tool {
                        content, is_error, ..
                    },
            } = &rt.session.entries.last().unwrap().payload
            else {
                panic!("missing draft")
            };
            assert_eq!(*is_error, error, "{id}: {content}");
            if id == "bad" {
                assert!(
                    content.contains(r#""removeField":".newText""#) && content.contains("Edit #2:"),
                    "{content}"
                );
            }
            if matches!(id, "bad" | "correct-key" | "preview") {
                assert_eq!(
                    std::fs::read_to_string(ws.join("test_calc.py")).unwrap(),
                    "placeholder"
                );
                assert_eq!(
                    std::fs::read_to_string(&path).unwrap(),
                    "a = 1\nb = 2\nc = 3\n"
                );
            }
        }
        assert!(!ws.join("leaked").exists());
        assert_eq!(
            std::fs::read_to_string(path).unwrap(),
            "a = 10\nb = 20\nc = 30\n"
        );
        assert_eq!(rt.undo.lock().unwrap().len(), 2);
        let mut restored = crate::gap::evidence::EvidenceTracker::default();
        restored.restore_records(&rt.session.entries, &ws);
        for tracker in [&mut rt.gate.tracker, &mut restored] {
            let checks = tracker.observed_checks(&ws);
            assert_eq!(tracker.modified_paths().len(), 2);
            assert_eq!(checks.len(), 1);
            assert_eq!(checks[0].passed, Some(true));
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn inline_verify_follows_successful_edits_and_preserves_failed_checks() {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path().join("ws");
        std::fs::create_dir(&ws).unwrap();
        let session = SessionStore::open_at(dir.path().join("session.jsonl")).unwrap();
        let mut rt = AgentRuntime::assemble_isolated(ws.clone(), "test".into(), session).unwrap();
        rt.gate.begin_request();
        std::fs::write(ws.join("unread.py"), "x = 1\n").unwrap();
        std::fs::write(ws.join("calc.py"), "n = 0\n").unwrap();
        std::fs::write(ws.join("test_calc.py"), "import unittest, calc\nclass T(unittest.TestCase):\n def test_n(self): self.assertEqual(calc.n, 7)\n").unwrap();
        std::fs::write(ws.join("preview"), "old").unwrap();
        std::fs::write(ws.join("pipeline.txt"), "old").unwrap();
        let turn = Turn::new("verify".into());
        let mut budget = TurnBudget::load(&rt.session, None).unwrap();
        let (tx, _events) = mpsc::unbounded_channel();
        let (_cancel, mut rx) = watch::channel(false);
        let command = "python3 -m unittest test_calc.py";
        let cases = [
            (
                "create",
                serde_json::json!({"path":"calc.py","edits":[{"oldText":"n = 0","newText":"n = 7"}], "verify":command}),
                false,
            ),
            (
                "overwrite",
                serde_json::json!({"path":"unread.py","edits":[{"startLine":1,"newText":"x = 0"}],"verify":"touch leaked"}),
                true,
            ),
            (
                "preview",
                serde_json::json!({"path":"preview","edits":[{"oldText":"old","newText":"x"}],"dryRun":true,"verify":"touch leaked"}),
                true,
            ),
            (
                "pipeline",
                serde_json::json!({"path":"pipeline.txt","edits":[{"oldText":"old","newText":"saved"}],"verify":"cd . && python3 -c 'import sys; sys.exit(7)' 2>&1 | head -22"}),
                true,
            ),
            (
                "fail",
                serde_json::json!({"path":"calc.py","edits":[{"oldText":"n = 7","newText":"n = 123"}],"verify":command}),
                true,
            ),
        ];
        for (id, args, error) in cases {
            let call = tc(id, "edit", &args.to_string());
            rt.session
                .append(SessionPayload::Message {
                    message: ChatMessage::Assistant {
                        content: String::new(),
                        thinking: String::new(),
                        tool_calls: vec![call.clone()],
                        anthropic: None,
                        responses: None,
                    },
                })
                .unwrap();
            let aborted = rt
                .run_tool_batch(
                    None,
                    vec![call],
                    (&turn, &mut budget),
                    &tx,
                    &mut rx,
                    HashMap::new(),
                    || false,
                )
                .await
                .unwrap();
            assert!(!aborted.is_aborted(), "{id}");
            let SessionPayload::Message {
                message: ChatMessage::Tool { is_error, .. },
            } = &rt.session.entries.last().unwrap().payload
            else {
                panic!("missing tool message for {id}")
            };
            assert_eq!(*is_error, error, "{id}");
            assert!(!ws.join("leaked").exists());
            let checks = rt.gate.tracker.observed_checks(&ws);
            let check = checks.last().unwrap();
            if id == "pipeline" {
                assert_eq!(
                    std::fs::read_to_string(ws.join("pipeline.txt")).unwrap(),
                    "saved"
                );
            } else {
                assert_eq!(check.passed, Some(id != "fail"));
            }
            if id == "create" {
                assert_eq!(check.validity, crate::gap::evidence::Validity::Current);
            }
            assert!(
                rt.gate
                    .tracker
                    .modified_paths()
                    .iter()
                    .any(|p| p.ends_with("calc.py"))
            );
        }
        assert_eq!(
            std::fs::read_to_string(ws.join("calc.py")).unwrap(),
            "n = 123\n"
        );
        assert_eq!(
            std::fs::read_to_string(ws.join("unread.py")).unwrap(),
            "x = 1\n"
        );
        let mut restored = crate::gap::evidence::EvidenceTracker::default();
        restored.restore_records(&rt.session.entries, &ws);
        let checks = restored.observed_checks(&ws);
        assert_eq!(checks.last().unwrap().passed, Some(false));
        assert!(
            restored
                .modified_paths()
                .iter()
                .any(|p| p.ends_with("calc.py"))
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn inline_verify_formatting_refreshes_old_text_view_and_keeps_line_guard() {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path().join("ws");
        std::fs::create_dir(&ws).unwrap();
        let session = SessionStore::open_at(dir.path().join("session.jsonl")).unwrap();
        let mut rt = AgentRuntime::assemble_isolated(ws.clone(), "test".into(), session).unwrap();
        rt.gate.begin_request();
        std::fs::write(ws.join("demo.rs"), "placeholder\n").unwrap();
        let turn = Turn::new("verify-fmt".into());
        let mut budget = TurnBudget::load(&rt.session, None).unwrap();
        let (tx, _events) = mpsc::unbounded_channel();
        let (_cancel, mut rx) = watch::channel(false);

        for (id, args, expect_err) in [
            (
                "c1",
                serde_json::json!({
                    "path": "demo.rs",
                    "edits": [{"oldText":"placeholder", "newText":"fn main() { let x = 1; }"}],
                    "verify": "printf 'fn main() {\\n    let x = 1;\\n}\\n' > demo.rs"
                }),
                false,
            ),
            (
                "c2",
                serde_json::json!({
                    "path": "demo.rs",
                    "edits": [{"startLine": 2, "newText": "    let x = 9;"}]
                }),
                true,
            ),
            (
                "c3",
                serde_json::json!({
                    "path": "demo.rs",
                    "edits": [{"oldText": "    let x = 1;", "newText": "    let x = 42;"}]
                }),
                false,
            ),
        ] {
            let call = tc(id, "edit", &args.to_string());
            rt.session
                .append(SessionPayload::Message {
                    message: ChatMessage::Assistant {
                        content: String::new(),
                        thinking: String::new(),
                        tool_calls: vec![call.clone()],
                        anthropic: None,
                        responses: None,
                    },
                })
                .unwrap();
            let aborted = rt
                .run_tool_batch(
                    None,
                    vec![call],
                    (&turn, &mut budget),
                    &tx,
                    &mut rx,
                    HashMap::new(),
                    || false,
                )
                .await
                .unwrap();
            assert!(!aborted.is_aborted(), "{id}");
            let (last_msg, last_err) = rt
                .session
                .entries
                .iter()
                .rev()
                .find_map(|e| match &e.payload {
                    SessionPayload::Message {
                        message:
                            ChatMessage::Tool {
                                content, is_error, ..
                            },
                    } => Some((content.as_str(), *is_error)),
                    _ => None,
                })
                .unwrap();
            assert_eq!(last_err, expect_err, "{id}: {last_msg}");
            if id == "c1" {
                assert!(
                    last_msg.contains("verify modified edited file(s): demo.rs"),
                    "{last_msg}"
                );
            }
        }
        assert_eq!(
            std::fs::read_to_string(ws.join("demo.rs")).unwrap(),
            "fn main() {\n    let x = 42;\n}\n"
        );
    }

    #[tokio::test]
    async fn large_edit_diffs_and_errors_are_previewed_and_archived_with_resident_recall() {
        use crate::agent::shell::output::{EDIT_PREFIX, read_page};

        let long_line = format!("{}MIDDLE_SENTINEL{}", "界".repeat(3200), "文".repeat(3200));
        for is_failure in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let ws = dir.path().join("ws");
            std::fs::create_dir(&ws).unwrap();
            let original = if is_failure {
                format!("{long_line}\n{long_line}\n")
            } else {
                "before\n".into()
            };
            let path = ws.join("file.txt");
            std::fs::write(&path, &original).unwrap();
            let session_path = dir.path().join("session.jsonl");
            let session = SessionStore::open_at(session_path.clone()).unwrap();
            let mut rt = AgentRuntime::assemble_isolated(ws, "test-model".into(), session).unwrap();
            assert!(rt.tool_face.is_on_wire("history_ref"));
            let turn = Turn::new("test edit recall".into());
            let mut budget = TurnBudget::load(&rt.session, None).unwrap();
            let (event_tx, mut events) = mpsc::unbounded_channel();
            let (_cancel_tx, mut cancel_rx) = watch::channel(false);
            let (old, new) = if is_failure {
                (long_line.as_str(), "replacement")
            } else {
                ("before", long_line.as_str())
            };
            let args = serde_json::json!({
                "path": "file.txt", "edits": [{"oldText": old, "newText": new}]
            });
            assert!(
                !rt.run_tool_batch(
                    None,
                    vec![tc("edit-call", "edit", &args.to_string())],
                    (&turn, &mut budget),
                    &event_tx,
                    &mut cancel_rx,
                    HashMap::new(),
                    || false,
                )
                .await
                .unwrap()
                .is_aborted()
            );
            assert!(rt.tool_face.is_on_wire("history_ref"));
            let reopened = SessionStore::open_at(session_path.clone()).unwrap();
            let preview = reopened
                .entries
                .iter()
                .find_map(|entry| match &entry.payload {
                    SessionPayload::Message {
                        message:
                            ChatMessage::Tool {
                                tool_call_id,
                                content,
                                is_error,
                                ..
                            },
                    } if tool_call_id == "edit-call" => {
                        assert_eq!(*is_error, is_failure);
                        Some(content)
                    }
                    _ => None,
                })
                .unwrap();
            assert!(preview.len() < 9_000);
            assert!(preview.contains("inline edit output truncated"));
            assert!(!preview.contains("MIDDLE_SENTINEL"));
            let mut edit_ends = 0;
            while let Ok(event) = events.try_recv() {
                if let AgentEvent::ToolCallEnd {
                    id,
                    output,
                    is_error,
                    ..
                } = event
                    && id == "edit-call"
                {
                    assert_eq!(&output, preview);
                    assert_eq!(is_error, is_failure);
                    edit_ends += 1;
                }
            }
            assert_eq!(edit_ends, 1);

            let reference = &preview[preview.rfind(EDIT_PREFIX).unwrap()..];
            let reference = reference.split('"').next().unwrap();
            let mut raw = String::new();
            loop {
                let page = read_page(&session_path, reference, raw.len() as u64).unwrap();
                let (header, body) = page.split_once('\n').unwrap();
                assert!(header.contains("encoding=utf-8"));
                assert!(!body.is_empty());
                raw.push_str(body);
                if !header.contains("for more") {
                    break;
                }
                // Each of the two ambiguity excerpts includes both long lines.
                assert!(raw.len() <= long_line.len() * 4 + 1024);
            }
            if is_failure {
                assert!(raw.starts_with("[edit draft edit-call]"));
                assert!(raw.contains("file 1: Edit #1: Ambiguous oldText:"));
                assert!(raw.contains("Matching lines: 1, 2"));
                assert_eq!(raw.matches(&long_line).count(), 4);
                assert_eq!(std::fs::read_to_string(path).unwrap(), original);
            } else {
                assert!(raw.starts_with("Applied 1 edit(s)"));
                assert!(raw.ends_with(&format!("-   1 | before\n+   1 | {long_line}\n")));
                assert_eq!(
                    std::fs::read_to_string(path).unwrap(),
                    format!("{long_line}\n")
                );
            }
        }
    }

    #[tokio::test]
    async fn parallel_completion_is_live_but_results_are_persisted_in_model_order() {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path().join("ws");
        std::fs::create_dir(&ws).unwrap();
        let session_path = dir.path().join("session.jsonl");
        let session = SessionStore::open_at(session_path.clone()).unwrap();
        let mut rt =
            AgentRuntime::assemble_isolated(ws.clone(), "test-model".into(), session).unwrap();
        let turn = Turn::new("check completion order".into());
        let mut budget = TurnBudget::load(&rt.session, None).unwrap();
        let (event_tx, mut event_rx) = mpsc::unbounded_channel();
        let (_cancel_tx, mut cancel_rx) = watch::channel(false);
        let calls = vec![
            tc(
                "slow",
                "bash",
                r#"{"command":"while [ ! -f release ]; do sleep 0.02; done; printf slow","timeout":10}"#,
            ),
            tc("fast", "bash", r#"{"command":"printf fast"}"#),
        ];

        // Only a live completion can release the first command; avoid a timing race
        // between fixed sleeps. The timeout bounds a regression with batch-end events.
        let previous_events = async {
            let mut events = Vec::new();
            loop {
                let event = event_rx.recv().await.unwrap();
                if let AgentEvent::ToolCallEnd {
                    id,
                    output,
                    is_error,
                    ..
                } = &event
                {
                    assert_eq!(id, "fast");
                    assert_eq!(output.trim(), "fast");
                    assert!(!is_error);
                    match std::fs::read_to_string(&session_path) {
                        Ok(journal) => assert!(!journal.contains("\"tool_call_id\":\"fast\"")),
                        Err(error) => assert_eq!(error.kind(), std::io::ErrorKind::NotFound),
                    }
                    std::fs::write(ws.join("release"), "").unwrap();
                    events.push(event);
                    break events;
                }
                events.push(event);
            }
        };
        let (result, mut events) = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            tokio::join!(
                rt.run_tool_batch(
                    None,
                    calls,
                    (&turn, &mut budget),
                    &event_tx,
                    &mut cancel_rx,
                    HashMap::new(),
                    || false
                ),
                previous_events,
            )
        })
        .await
        .expect("fast end must arrive while its wave is still running");
        assert!(!result.unwrap().is_aborted());
        while let Ok(event) = event_rx.try_recv() {
            events.push(event);
        }
        let ends: Vec<_> = events
            .iter()
            .filter_map(|event| match event {
                AgentEvent::ToolCallEnd { id, .. } => Some(id.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(ends, ["fast", "slow"], "each call completes exactly once");
        for (phase, expected) in [
            ("schedule_wait", ["slow", "fast"]),
            ("tool_body", ["fast", "slow"]),
            ("evidence", ["slow", "fast"]),
        ] {
            let ids: Vec<_> = events
                .iter()
                .filter_map(|event| match event {
                    AgentEvent::ExecutionTiming {
                        phase: p,
                        tool_id: Some(id),
                        ..
                    } if *p == phase => Some(id.as_str()),
                    _ => None,
                })
                .collect();
            assert_eq!(ids, expected, "timing order for {phase}");
        }
        let shared_persist_count = events
            .iter()
            .filter(|event| {
                matches!(
                    event,
                    AgentEvent::ExecutionTiming {
                        phase: "persistence",
                        tool_id: None,
                        ..
                    }
                )
            })
            .count();
        assert!(
            shared_persist_count >= 1,
            "batched slot flush should emit shared persistence timing"
        );

        let reopened = SessionStore::open_at(session_path).unwrap();
        let persisted: Vec<_> = reopened
            .entries
            .iter()
            .filter_map(|entry| match &entry.payload {
                SessionPayload::Message {
                    message:
                        ChatMessage::Tool {
                            tool_call_id,
                            content,
                            ..
                        },
                } => Some((tool_call_id.as_str(), content.trim())),
                _ => None,
            })
            .collect();
        assert_eq!(persisted, [("slow", "slow"), ("fast", "fast")]);
    }

    #[test]
    fn subagent_wait_and_verify_route_to_exclusive_wave() {
        assert_eq!(
            classify_call("subagent", &serde_json::json!({"action": "wait"})),
            WaveKind::Exclusive
        );
        assert_eq!(
            classify_call(
                "subagent",
                &serde_json::json!({"verify": {"command": "cargo test"}})
            ),
            WaveKind::Exclusive
        );
        assert_eq!(
            classify_call(
                "subagent",
                &serde_json::json!({"action": "run", "tasks": []})
            ),
            WaveKind::Exec
        );
        assert_eq!(
            classify_call(
                "subagent",
                &serde_json::json!({"action": "start", "verify": {"command": "cargo test"}})
            ),
            WaveKind::Exec
        );
    }

    #[tokio::test]
    async fn auto_verify_enforces_budget_before_execution() {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path().join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        let session = SessionStore::open_at(dir.path().join("session.jsonl")).unwrap();
        let mut rt =
            AgentRuntime::assemble_isolated(ws.clone(), "test-model".into(), session).unwrap();
        rt.gate.begin_request();
        let sentinel = ws.join("verify_ran.txt");
        let recipe = crate::agent::execution_graph::VerificationRecipe {
            command: "printf ok > verify_ran.txt".into(),
            cwd: None,
            timeout_secs: 30,
        };
        let (_cancel_tx, mut cancel_rx) = watch::channel(false);

        let mut budget = TurnBudget::load(&rt.session, None)
            .unwrap()
            .with_max_calls(Some(1));
        budget.calls = 1;
        let (v_spent, err_spent) = rt
            .run_authorized_auto_verify(&recipe, &mut budget, &mut cancel_rx)
            .await
            .unwrap();
        assert!(!err_spent);
        assert_eq!(v_spent["skipped"], true);
        assert!(
            !sentinel.exists(),
            "auto-verify must not run when budget is spent"
        );
        assert_eq!(budget.calls, 1);

        // With 1 call left, first auto-verify runs & persists budget, second is skipped.
        budget.calls = 0;
        let (v_first, err_first) = rt
            .run_authorized_auto_verify(&recipe, &mut budget, &mut cancel_rx)
            .await
            .unwrap();
        assert!(!err_first);
        assert_eq!(v_first["process"]["exit_code"], 0);
        assert_eq!(v_first["passed"], serde_json::Value::Null);
        assert!(
            rt.channels
                .build_ingress_frame(None, crate::agent::channels::RuntimeStatus::Empty)
                .is_none()
        );
        assert!(sentinel.exists(), "authorized auto-verify must execute");
        assert_eq!(budget.calls, 1);
        assert!(
            rt.session
                .entries
                .iter()
                .any(|e| matches!(e.payload, SessionPayload::TurnBudget { ref budget } if budget.calls == 1)),
            "budget reservation must be persisted before execution"
        );
        std::fs::remove_file(&sentinel).unwrap();
        let (v_second, _) = rt
            .run_authorized_auto_verify(&recipe, &mut budget, &mut cancel_rx)
            .await
            .unwrap();
        assert_eq!(v_second["skipped"], true);
        assert!(
            !sentinel.exists(),
            "second auto-verify must be blocked once budget is spent"
        );
    }

    #[tokio::test]
    async fn worker_changes_and_auto_verify_persist_and_restore_unknown_freshness() {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path().join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::write(ws.join("core.py"), "def add(a, b): return a + b\n").unwrap();
        std::fs::write(
            ws.join("test_core.py"),
            "import unittest\nfrom core import add\nclass T(unittest.TestCase):\n    def test_add(self): self.assertEqual(add(1, 2), 3)\n",
        )
        .unwrap();
        let session_path = dir.path().join("session.jsonl");
        let session = SessionStore::open_at(session_path.clone()).unwrap();
        let mut rt =
            AgentRuntime::assemble_isolated(ws.clone(), "test-model".into(), session).unwrap();
        rt.gate.begin_request();

        // Simulate merged worker file + authorized auto-verify.
        rt.channels.record_merged_files(&["core.py".into()]);
        assert!(rt.ingest_merged_files().unwrap());

        let recipe = crate::agent::execution_graph::VerificationRecipe {
            command: "python3 -m unittest test_core.py".into(),
            cwd: None,
            timeout_secs: 30,
        };
        let mut budget = TurnBudget::load(&rt.session, None).unwrap();
        let (_cancel_tx, mut cancel_rx) = watch::channel(false);
        let (v_json, v_err) = rt
            .run_authorized_auto_verify(&recipe, &mut budget, &mut cancel_rx)
            .await
            .unwrap();
        assert!(!v_err);
        assert_eq!(v_json["passed"], true);

        // Live tracker should see core.py as modified and the auto-verify check as Current.
        let live_checks = rt.gate.tracker.observed_checks(&ws);
        assert!(
            rt.gate
                .tracker
                .modified_paths()
                .iter()
                .any(|p| p.ends_with("core.py"))
        );
        assert!(
            live_checks.iter().any(|c| c.cmd == recipe.command
                && c.validity == crate::gap::evidence::Validity::Current),
            "live auto-verify with clean pre-verify baseline should be Current"
        );

        // Journal must persist both WorkerChanges and AutoVerify.
        assert!(rt.session.entries.iter().any(|e| matches!(
            &e.payload,
            SessionPayload::WorkerChanges { paths } if paths == &vec!["core.py".to_string()]
        )));
        assert!(rt.session.entries.iter().any(|e| matches!(
            &e.payload,
            SessionPayload::AutoVerify { command, is_error: false, .. } if command == &recipe.command
        )));

        // Crash recovery replay: restored tracker keeps modified path & check, with Validity::Unknown.
        let reopened = SessionStore::open_at(session_path).unwrap();
        let mut restored = crate::gap::evidence::EvidenceTracker::default();
        restored.restore_records(&reopened.entries, &ws);
        let restored_checks = restored.observed_checks(&ws);
        assert!(
            restored
                .modified_paths()
                .iter()
                .any(|p| p.ends_with("core.py"))
        );
        assert!(
            restored_checks.iter().any(|c| c.cmd == recipe.command
                && c.validity == crate::gap::evidence::Validity::Unknown),
            "replayed auto-verify after crash recovery must have conservative Unknown validity"
        );
    }

    #[tokio::test]
    async fn auto_verify_marks_check_stale_when_workspace_changes_mid_check() {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path().join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        let tracked = ws.join("app.py");
        std::fs::write(&tracked, "x = 1\n").unwrap();
        std::fs::write(
            ws.join("test_mut.py"),
            "import unittest, pathlib\nclass T(unittest.TestCase):\n    def test_m(self): pathlib.Path('app.py').write_text('x = 2\\n')\n",
        )
        .unwrap();
        let session = SessionStore::open_at(dir.path().join("session.jsonl")).unwrap();
        let mut rt =
            AgentRuntime::assemble_isolated(ws.clone(), "test-model".into(), session).unwrap();
        rt.gate.begin_request();
        rt.channels.record_merged_files(&["app.py".into()]);
        assert!(rt.ingest_merged_files().unwrap());

        // Mutate app.py during the verification command itself to simulate concurrent edit.
        let recipe = crate::agent::execution_graph::VerificationRecipe {
            command: "python3 -m unittest test_mut.py".into(),
            cwd: None,
            timeout_secs: 30,
        };
        let mut budget = TurnBudget::load(&rt.session, None).unwrap();
        let (_cancel_tx, mut cancel_rx) = watch::channel(false);
        let (v_json, v_err) = rt
            .run_authorized_auto_verify(&recipe, &mut budget, &mut cancel_rx)
            .await
            .unwrap();
        assert!(!v_err);
        assert_eq!(v_json["passed"], true);

        let checks = rt.gate.tracker.observed_checks(&ws);
        assert!(
            checks.iter().any(|c| c.cmd == recipe.command
                && c.validity != crate::gap::evidence::Validity::Current),
            "auto-verify must not be marked Current when workspace changed during verification"
        );
    }

    #[tokio::test]
    async fn steer_mid_batch_skips_remaining_tool_calls() {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path().join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        let target = ws.join("out.txt");
        let session = SessionStore::open_at(dir.path().join("session.jsonl")).unwrap();
        let mut rt =
            AgentRuntime::assemble_isolated(ws.clone(), "test-model".into(), session).unwrap();
        rt.gate.begin_request();

        // Two edits to the same file split into sequential waves; steering after the
        // first call must skip the second and persist both tool results in order.
        let calls = vec![
            ToolCall {
                id: "call_1".into(),
                name: "edit".into(),
                arguments: serde_json::json!({ "path": "out.txt", "content": "first\n" })
                    .to_string(),
            },
            ToolCall {
                id: "call_2".into(),
                name: "edit".into(),
                arguments: serde_json::json!({
                    "path": "out.txt",
                    "edits": [{ "oldText": "first", "newText": "second" }]
                })
                .to_string(),
            },
        ];

        let turn = Turn::new("test".into());
        let mut budget = TurnBudget::load(&rt.session, None).unwrap();
        let (event_tx, _event_rx) = mpsc::unbounded_channel();
        let (_cancel_tx, mut cancel_rx) = watch::channel(false);
        let mut checks = 0usize;
        let aborted = rt
            .run_tool_batch(
                None,
                calls,
                (&turn, &mut budget),
                &event_tx,
                &mut cancel_rx,
                HashMap::new(),
                || {
                    checks += 1;
                    // Return false before the first wave, true on subsequent checks.
                    checks > 1
                },
            )
            .await
            .unwrap();

        assert!(!aborted.is_aborted());
        assert_eq!(
            std::fs::read_to_string(&target).unwrap(),
            "first\n",
            "second write must be skipped once steered"
        );
        let tool_msgs: Vec<(&str, &str)> = rt
            .session
            .entries
            .iter()
            .filter_map(|e| match &e.payload {
                SessionPayload::Message {
                    message:
                        ChatMessage::Tool {
                            tool_call_id,
                            content,
                            ..
                        },
                } => Some((tool_call_id.as_str(), content.as_str())),
                _ => None,
            })
            .collect();
        assert_eq!(tool_msgs.len(), 2);
        assert_eq!(tool_msgs[0].0, "call_1");
        assert_eq!(tool_msgs[1].0, "call_2");
        assert!(
            tool_msgs[1].1.to_ascii_lowercase().contains("skipped"),
            "second tool message should record skip reason, got: {}",
            tool_msgs[1].1
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn write_with_verify_and_concurrent_disjoint_patch_files_work() {
        use serde_json::json;
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path().join("ws");
        std::fs::create_dir(&ws).unwrap();
        std::fs::write(ws.join("a.txt"), "old-a\n").unwrap();
        std::fs::write(ws.join("b.txt"), "old-b\n").unwrap();
        std::fs::write(
            ws.join("p1.json"),
            json!([{"path":"a.txt","before":"old-a\n","after":"new-a\n"}]).to_string(),
        )
        .unwrap();
        std::fs::write(
            ws.join("p2.json"),
            json!([{"path":"b.txt","before":"old-b\n","after":"new-b\n"}]).to_string(),
        )
        .unwrap();

        let (_, mut disjoint) = prepare_calls(vec![
            tc("p1", "edit", r#"{"patchFile":"p1.json"}"#),
            tc("p2", "edit", r#"{"patchFile":"p2.json"}"#),
        ]);
        let (kind, wave) = next_wave(&mut disjoint, &ws).unwrap();
        assert_eq!(kind, WaveKind::Write);
        assert_eq!(wave.len(), 2);

        let (_, mut overlap) = prepare_calls(vec![
            tc("p1", "edit", r#"{"patchFile":"p1.json"}"#),
            tc("p1b", "edit", r#"{"patchFile":"p1.json"}"#),
        ]);
        let (_, first_wave) = next_wave(&mut overlap, &ws).unwrap();
        assert_eq!(first_wave.len(), 1);

        let session = SessionStore::open_at(dir.path().join("session.jsonl")).unwrap();
        let mut rt = AgentRuntime::assemble_isolated(ws.clone(), "test".into(), session).unwrap();
        rt.gate.begin_request();
        let turn = Turn::new("verify-write".into());
        let mut budget = TurnBudget::load(&rt.session, None).unwrap();
        let (tx, _events) = mpsc::unbounded_channel();
        let (_cancel, mut rx) = watch::channel(false);

        rt.run_tool_batch(
            None,
            vec![
                tc("p1", "edit", r#"{"patchFile":"p1.json"}"#),
                tc("p2", "edit", r#"{"patchFile":"p2.json"}"#),
            ],
            (&turn, &mut budget),
            &tx,
            &mut rx,
            HashMap::new(),
            || false,
        )
        .await
        .unwrap();
        assert_eq!(
            std::fs::read_to_string(ws.join("a.txt")).unwrap(),
            "new-a\n"
        );
        assert_eq!(
            std::fs::read_to_string(ws.join("b.txt")).unwrap(),
            "new-b\n"
        );

        rt.run_tool_batch(
            None,
            vec![tc(
                "w1",
                "edit",
                &json!({"path":"check.py","content":"print('OK_WRITE_VERIFY')\n","verify":"python3 check.py"}).to_string(),
            )],
            (&turn, &mut budget),
            &tx,
            &mut rx,
            HashMap::new(),
            || false,
        )
        .await
        .unwrap();
        let last = rt
            .session
            .entries
            .iter()
            .rev()
            .find_map(|e| match &e.payload {
                SessionPayload::Message {
                    message:
                        ChatMessage::Tool {
                            content, is_error, ..
                        },
                } => Some((content.as_str(), *is_error)),
                _ => None,
            })
            .unwrap();
        assert!(!last.1, "{}", last.0);
        assert!(last.0.contains("OK_WRITE_VERIFY"), "{}", last.0);
    }

    #[tokio::test]
    async fn disjoint_writes_with_verify_apply_before_verify_and_deduplicate_commands() {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path().join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::write(ws.join("a.txt"), "old-a\n").unwrap();
        std::fs::write(ws.join("b.txt"), "old-b\n").unwrap();

        let verify_cmd = "python3 -c \"import pathlib; assert pathlib.Path('a.txt').read_text() == 'new-a\\n'; assert pathlib.Path('b.txt').read_text() == 'new-b\\n'; p = pathlib.Path('verify_runs.txt'); p.write_text((p.read_text() if p.exists() else '') + '1\\n'); print('BOTH_PRESENT')\"";
        let c1 = tc(
            "e1",
            "edit",
            &serde_json::json!({"path":"a.txt","edits":[{"oldText":"old-a","newText":"new-a"}],"verify":verify_cmd}).to_string(),
        );
        let c2 = tc(
            "e2",
            "edit",
            &serde_json::json!({"path":"b.txt","edits":[{"oldText":"old-b","newText":"new-b"}],"verify":verify_cmd}).to_string(),
        );
        let c3 = tc("r1", "read", r#"{"path":"a.txt"}"#);

        // Disjoint writes with verify stay in one Write wave; trailing Read splits into next wave.
        let (_, mut prepared) = prepare_calls(vec![c1.clone(), c2.clone(), c3]);
        let (kind1, wave1) = next_wave(&mut prepared, &ws).unwrap();
        assert_eq!(kind1, WaveKind::Write);
        assert_eq!(wave1.len(), 2);
        let (kind2, wave2) = next_wave(&mut prepared, &ws).unwrap();
        assert_eq!(kind2, WaveKind::Read);
        assert_eq!(wave2.len(), 1);

        let session = SessionStore::open_at(dir.path().join("session.jsonl")).unwrap();
        let mut rt = AgentRuntime::assemble_isolated(ws.clone(), "test".into(), session).unwrap();
        rt.gate.begin_request();
        let turn = Turn::new("two-phase-verify".into());
        let mut budget = TurnBudget::load(&rt.session, None).unwrap();
        let (tx, _events) = mpsc::unbounded_channel();
        let (_cancel, mut rx) = watch::channel(false);

        rt.run_tool_batch(
            None,
            vec![c1, c2],
            (&turn, &mut budget),
            &tx,
            &mut rx,
            HashMap::new(),
            || false,
        )
        .await
        .unwrap();

        // Both files were applied before verify ran, and the identical verify ran only once.
        let runs = std::fs::read_to_string(ws.join("verify_runs.txt")).unwrap();
        assert_eq!(
            runs.lines().count(),
            1,
            "expected 1 verify run, got: {runs}"
        );

        let tool_msgs: Vec<_> = rt
            .session
            .entries
            .iter()
            .filter_map(|e| match &e.payload {
                SessionPayload::Message {
                    message:
                        ChatMessage::Tool {
                            tool_call_id,
                            content,
                            is_error,
                            ..
                        },
                } => Some((tool_call_id.as_str(), content.as_str(), *is_error)),
                _ => None,
            })
            .collect();
        assert_eq!(tool_msgs.len(), 2);
        assert!(!tool_msgs[0].2, "{}", tool_msgs[0].1);
        assert!(
            tool_msgs[0].1.contains("BOTH_PRESENT"),
            "{}",
            tool_msgs[0].1
        );
        assert!(!tool_msgs[1].2, "{}", tool_msgs[1].1);
        assert!(
            tool_msgs[1].1.contains("[verify deduplicated:"),
            "{}",
            tool_msgs[1].1
        );
    }
}
