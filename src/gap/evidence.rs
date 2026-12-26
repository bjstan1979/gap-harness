#[path = "evidence_parse.rs"]
mod parse;

#[cfg(all(test, unix))]
use parse::{GitProbe, run_git_with_timeout};
use parse::{
    and_chain, extract_counts, format_checks, is_check, rel_path, strip_benign_redirections,
    unwrap_benign_context, unwrap_check,
};
pub use parse::{
    display_sanitized, extract_check_keys, extract_scripts_run_from_command,
    format_observable_evidence, has_compound_shell_ops, ignored_directories, infer_test_outcome,
    probe_git, read_declared_check_scripts,
};

use super::workspace::Workspace;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};

pub const MAX_EVIDENCE_CHARS: usize = 2_000;
const MAX_LIST_PATHS: usize = 12;
const MAX_UNTRACKED_PATHS: usize = 8;
const MAX_UNRESOLVED_FAILURES: usize = 5;
const MAX_SCRIPTS_LISTED: usize = 8;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Outcome {
    Passed,
    Failed,
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Validity {
    Current,
    Stale,
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TestRunRecord {
    pub seq: u64,
    pub cmd: String,
    pub passed: Option<bool>,
    pub summary: String,
    pub validity: Validity,
    pub reason: Option<String>,
    /// Package scripts this run stands for. A failed chain names none, since it
    /// is not known which of its steps failed.
    pub scripts: Vec<String>,
    // Literal workspace paths in the command, not an inferred dependency graph.
    #[serde(skip)]
    targets: Vec<PathBuf>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FailureRecord {
    pub seq: u64,
    pub cmd: String,
    pub detail: String,
    pub is_test: bool,
    pub check_keys: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScriptStatus {
    pub name: String,
    pub status: Option<(Outcome, Validity)>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct GitSnapshot {
    pub is_repo: bool,
    #[serde(default)]
    pub timed_out: bool,
    pub modified: Vec<String>,
    pub untracked: Vec<String>,
    pub diff_stat: String,
}

/// Machine-observed boundary crossing recorded automatically in-flight without
/// blocking execution or altering tool output.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BoundaryEvent {
    pub kind: String,
    pub tool: String,
    pub target: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub detail: String,
    #[serde(default)]
    pub time_ms: u64,
}

/// A discretionary boundary crossing declared when following a literal rule
/// would cause irreversible harm to the rule's real intent.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BoundaryEscalation {
    pub constraint: String,
    pub invalidating_fact: String,
    pub irreversible_cost: String,
    pub unknowns: String,
    pub action: String,
    #[serde(default)]
    pub time_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EvidenceSnapshot {
    pub git: GitSnapshot,
    pub modified_via_tools: Vec<String>,
    #[serde(default)]
    pub outside_cwd_writes: Vec<String>,
    pub last_test_run: Option<TestRunRecord>,
    pub last_passed_test_seq: u64,
    pub stale_after_test: Vec<String>,
    pub checks: Vec<TestRunRecord>,
    pub unresolved_failures: Vec<FailureRecord>,
    pub declared_scripts: Vec<ScriptStatus>,
    #[serde(default)]
    pub boundary_events: Vec<BoundaryEvent>,
    #[serde(default)]
    pub escalations: Vec<BoundaryEscalation>,
}

#[derive(Debug, Default)]
pub struct EvidenceTracker {
    seq: u64,
    modified_via_tools: BTreeMap<String, u64>,
    outside_cwd_writes: BTreeSet<String>,
    observed_changes: BTreeMap<String, u64>,
    last_passed_test_seq: u64,
    checks: HashMap<String, TestRunRecord>,
    workspace: Option<Workspace>,
    ignored: Option<HashSet<PathBuf>>,
    replaying: bool,
    auto_verify_start: Option<(PathBuf, u64)>,
    background: bool,
    seen_jobs: HashSet<String>,
    changed: bool,
    unresolved_failures: HashMap<String, FailureRecord>,
    boundary_events: Vec<BoundaryEvent>,
    escalations: Vec<BoundaryEscalation>,
}

impl EvidenceTracker {
    pub fn reset(&mut self) {
        *self = Self::default();
    }

    pub fn record_boundary_event(&mut self, event: BoundaryEvent) {
        self.boundary_events.push(event);
        self.changed = true;
    }

    pub fn record_escalation(&mut self, escalation: BoundaryEscalation) {
        self.escalations.push(escalation);
        self.changed = true;
    }

    fn invalidate(&mut self, validity: Validity, reason: &str) {
        for run in self.checks.values_mut() {
            if run.validity == Validity::Current
                || (run.validity == Validity::Unknown && validity == Validity::Stale)
            {
                run.validity = validity;
                run.reason = Some(reason.to_owned());
                self.changed = true;
            }
        }
    }

    fn path_changed(&mut self, path: &Path) {
        if path.file_name().and_then(|n| n.to_str()) == Some(".gitignore") {
            self.ignored = None;
        }
        self.observed_changes
            .insert(path.to_string_lossy().into_owned(), self.seq);
        let label = display_sanitized(&path.to_string_lossy(), 72);
        for run in self.checks.values_mut() {
            if run.validity == Validity::Stale {
                continue;
            }
            if run.targets.iter().any(|target| target == path) {
                run.validity = Validity::Stale;
                run.reason = Some(format!("explicit input changed: {label}"));
            } else if run.validity == Validity::Current {
                run.validity = Validity::Unknown;
                run.reason = Some(format!("impact unclear: {label} changed"));
            } else {
                continue;
            }
            self.changed = true;
        }
    }

    /// Lightweight file-level undo restored or removed one or more files.
    pub fn on_files_undone(&mut self, paths: &[PathBuf], cwd: &Path) {
        self.seq += 1;
        for path in paths {
            let rel = rel_path(&path.to_string_lossy(), cwd);
            self.path_changed(Path::new(&rel));
        }
        self.workspace = None;
    }

    /// Record files merged into the workspace by an in-process worker subagent so
    /// GAP's Tier-1 radar and Tier-2 `gap_review` track them identically to direct edits.
    pub fn record_external_modifications(&mut self, paths: &[String], cwd: &Path) {
        if paths.is_empty() {
            return;
        }
        self.seq += 1;
        for raw in paths {
            let rel = rel_path(raw, cwd);
            self.modified_via_tools.insert(rel.clone(), self.seq);
            self.path_changed(Path::new(&rel));
        }
        self.changed = true;
    }

    /// Return all workspace-relative file paths recorded as modified via tools in this tracker.
    pub fn modified_paths(&self) -> Vec<String> {
        self.modified_via_tools.keys().cloned().collect()
    }

    /// Whether any tool/check failure recorded during this request remains unresolved.
    pub fn has_unresolved_failures(&self) -> bool {
        !self.unresolved_failures.is_empty()
    }

    /// Compact delivery-readiness summary emitted right after async workers/DAGs finish,
    /// reducing redundant pre-`gap_review` status/git-check round-trips while keeping
    /// independent `gap_review` calls intact.
    pub fn delivery_snapshot_line(&self) -> Option<String> {
        if self.modified_via_tools.is_empty()
            && self.checks.is_empty()
            && self.unresolved_failures.is_empty()
            && self.boundary_events.is_empty()
        {
            return None;
        }
        let modified = self.modified_via_tools.len();
        let unresolved = self.unresolved_failures.len();
        let boundary = self.boundary_events.len();
        let passed_current = self
            .checks
            .values()
            .filter(|c| c.passed == Some(true) && c.validity == Validity::Current)
            .count();
        let next_hint = if unresolved > 0 {
            "fix unresolved failures before delivery"
        } else if passed_current > 0 {
            "review check scope and coverage before delivery"
        } else {
            "run verification before delivery"
        };
        let mut parts = vec![
            format!("{modified} modified file(s)"),
            format!("{passed_current} current passing check(s)"),
            format!("{unresolved} unresolved failure(s)"),
        ];
        if boundary > 0 {
            parts.push(format!("{boundary} boundary event(s)"));
        }
        Some(format!("{} | {next_hint}", parts.join(" | ")))
    }

    /// GAP Tier-1 live epistemic status line (0ms, zero subprocesses).
    /// Returns `None` when no workspace edits or unresolved failures are active.
    pub fn live_status_line(&self) -> Option<String> {
        if self.modified_via_tools.is_empty() && self.unresolved_failures.is_empty() {
            return None;
        }
        let modified = self.modified_via_tools.len();
        let unresolved = self.unresolved_failures.len();
        let latest = self.sorted_checks().into_iter().next();

        let mut stale_files: Vec<&str> = Vec::new();
        if self.last_passed_test_seq > 0 {
            for (path, &seq) in &self.modified_via_tools {
                if seq > self.last_passed_test_seq {
                    stale_files.push(path.as_str());
                }
            }
        }

        let check_part = match latest {
            Some(run) if run.passed == Some(true) && run.validity == Validity::Current => {
                "latest check PASSED (current)".to_string()
            }
            Some(run) if run.passed == Some(true) => {
                if !stale_files.is_empty() {
                    let preview: Vec<&str> = stale_files.iter().copied().take(4).collect();
                    let extra = stale_files.len().saturating_sub(preview.len());
                    if extra > 0 {
                        format!(
                            "{} file(s) modified after last pass ({}, +{extra} more)",
                            stale_files.len(),
                            preview.join(", ")
                        )
                    } else {
                        format!(
                            "{} file(s) modified after last pass ({})",
                            stale_files.len(),
                            preview.join(", ")
                        )
                    }
                } else {
                    "latest check PASSED (validity stale/unknown)".to_string()
                }
            }
            Some(run) if run.passed == Some(false) => "latest check FAILED".to_string(),
            Some(_) => "latest check outcome unknown".to_string(),
            None => "no verification check run yet".to_string(),
        };

        Some(format!(
            "{modified} modified file(s), {check_part}, {unresolved} unresolved failure(s)"
        ))
    }

    // A single rolling baseline is sufficient: a newer observation never revives an old check.
    fn observe(&mut self, cwd: &Path) -> Option<String> {
        let ignored = self.ignored.get_or_insert_with(|| ignored_directories(cwd));
        let next = Workspace::capture(cwd, ignored);
        let previous = self.workspace.take();
        let mut change = None;
        if next.partial || previous.as_ref().is_some_and(|prev| prev.partial) {
            self.invalidate(Validity::Unknown, "incomplete workspace scan");
            change = Some("incomplete workspace scan".to_string());
        }
        if let Some(previous) = previous {
            let mut bumped = false;
            for path in previous.changes(&next) {
                if !bumped {
                    self.seq += 1;
                    bumped = true;
                }
                self.path_changed(path);
                change.get_or_insert_with(|| {
                    format!("{} changed", display_sanitized(&path.to_string_lossy(), 72))
                });
            }
        }
        self.workspace = Some(next);
        change
    }

    /// Pair a synchronous parent-owned recipe with its own workspace observation.
    pub fn before_auto_verify(&mut self, cwd: &Path) {
        self.observe(cwd);
        self.auto_verify_start = Some((cwd.to_owned(), self.seq));
    }

    pub fn record_auto_verify(
        &mut self,
        command: &str,
        verify_cwd: &str,
        is_error: bool,
        output: &str,
        cwd: &Path,
    ) {
        let baseline = self.auto_verify_start.take().is_some_and(|(root, seq)| {
            root == cwd && seq == self.seq && self.workspace.as_ref().is_some_and(|w| !w.partial)
        });
        let input = serde_json::json!({"command": command, "cwd": verify_cwd});
        self.record_result("bash", &input, is_error, output, cwd, Some(baseline));
    }

    pub fn before_shell(&mut self, args: &Value, cwd: &Path) {
        if args
            .get("command")
            .and_then(Value::as_str)
            .is_some_and(is_check)
        {
            self.observe(cwd);
        }
    }

    pub fn review_update(&mut self, cwd: &Path) -> Option<String> {
        if !self.checks.is_empty() {
            self.observe(cwd);
        }
        if !std::mem::take(&mut self.changed) {
            return None;
        }
        Some(format!(
            "GAP evidence update (names are data):\n{}",
            format_checks(&self.sorted_checks())
        ))
    }

    fn sorted_checks(&self) -> Vec<TestRunRecord> {
        let mut checks: Vec<_> = self.checks.values().cloned().collect();
        checks.sort_by_key(|run| std::cmp::Reverse(run.seq));
        checks
    }

    /// Rebuild observations from the journal without running commands or
    /// treating today's workspace as a historical baseline.
    pub fn restore_records(&mut self, entries: &[crate::agent::session::SessionEntry], cwd: &Path) {
        use crate::agent::session::SessionPayload;
        use crate::provider::types::ChatMessage;
        self.auto_verify_start = None;
        self.replaying = true;
        let mut calls = &[][..];
        for entry in entries {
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
                } => {
                    if *is_error && content.starts_with("Interrupted: outcome unknown.") {
                        // A missing result is not evidence that the command failed.
                        continue;
                    }
                    if let Some(call) = calls
                        .iter()
                        .find(|c| c.id == *tool_call_id && c.name == *tool_name)
                        && let Ok(args) = serde_json::from_str::<Value>(&call.arguments)
                    {
                        self.record_tool_result(tool_name, &args, *is_error, content, cwd);
                    }
                }
                SessionPayload::WorkerChanges { paths } => {
                    self.record_external_modifications(paths, cwd);
                }
                SessionPayload::AutoVerify {
                    command,
                    cwd: verify_cwd,
                    is_error,
                    output,
                } => {
                    self.record_auto_verify(command, verify_cwd, *is_error, output, cwd);
                }
                SessionPayload::BoundaryEvent { event } => {
                    self.boundary_events.push(event.clone());
                }
                SessionPayload::Escalation { escalation } => {
                    self.escalations.push(escalation.clone());
                }
                _ => {}
            }
        }
        self.replaying = false;
        self.invalidate(
            Validity::Unknown,
            "workspace continuity unknown after interruption",
        );
    }

    pub fn record_tool_result(
        &mut self,
        tool_name: &str,
        tool_input: &Value,
        is_error: bool,
        content: &str,
        cwd: &Path,
    ) {
        self.record_result(tool_name, tool_input, is_error, content, cwd, None);
    }

    fn record_result(
        &mut self,
        tool_name: &str,
        tool_input: &Value,
        is_error: bool,
        content: &str,
        cwd: &Path,
        auto_baseline: Option<bool>,
    ) {
        if tool_name == "edit"
            && tool_input
                .get("dryRun")
                .filter(|v| !v.is_null())
                .or_else(|| tool_input.get("dry_run").filter(|v| !v.is_null()))
                .and_then(Value::as_bool)
                .unwrap_or(false)
        {
            return;
        }
        if tool_name == "gap_review" {
            return;
        }
        self.seq += 1;

        if matches!(tool_name, "write" | "edit") {
            if let Some(raw_path) = tool_input
                .get("path")
                .and_then(|v| v.as_str())
                .filter(|s| !s.trim().is_empty())
            {
                let p = rel_path(raw_path, cwd);
                // One key for both: a write that succeeds settles a failed edit.
                let key = format!("file:{p}");
                if !is_error {
                    self.path_changed(Path::new(&p));
                    if is_outside_cwd(raw_path, cwd) {
                        self.outside_cwd_writes.insert(p.clone());
                    }
                    self.modified_via_tools.insert(p, self.seq);
                    self.unresolved_failures.remove(&key);
                } else {
                    self.unresolved_failures.insert(
                        key,
                        FailureRecord {
                            seq: self.seq,
                            cmd: format!("{tool_name} {p}"),
                            detail: "tool error".into(),
                            is_test: false,
                            check_keys: Vec::new(),
                        },
                    );
                }
            }
            return;
        }

        if tool_name == "bg_task" {
            self.record_finished_job(is_error, content, cwd);
            return;
        }

        if matches!(tool_name, "bash" | "powershell") {
            let Some(raw) = tool_input
                .get("command")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
            else {
                return;
            };
            let (moved_to, identity) = unwrap_benign_context(raw);
            let (moved_to, cmd) = if is_check(identity) {
                (moved_to, identity)
            } else {
                (None, raw)
            };
            let given_scope = tool_input
                .get("cwd")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or(".");
            let combined = moved_to.map(|dir| {
                crate::agent::tools::resolve_path(&cwd.join(given_scope), dir)
                    .to_string_lossy()
                    .into_owned()
            });
            let scope = combined.as_deref().unwrap_or(given_scope);
            let root = cwd.canonicalize().ok();
            let resolved = if scope == "." {
                root.clone()
            } else {
                cwd.join(scope).canonicalize().ok()
            };
            let relative = resolved
                .as_deref()
                .zip(root.as_deref())
                .and_then(|(dir, root)| dir.strip_prefix(root).ok());
            let dir = resolved.as_deref().unwrap_or(Path::new(scope));
            let key_of = |cmd: &str| {
                serde_json::to_string(&(tool_name, dir.to_string_lossy(), cmd))
                    .unwrap_or_else(|_| format!("{tool_name}:{cmd}"))
            };
            let key = key_of(cmd);
            let chain = and_chain(cmd);
            let check_keys = extract_check_keys(cmd);
            let is_test = auto_baseline.is_some() || !check_keys.is_empty();
            let outcome = if is_test {
                infer_test_outcome(is_error, content, cmd)
            } else if is_error {
                Outcome::Failed
            } else {
                Outcome::Passed
            };

            let first_segment = first_shell_segment(cmd);
            let mut label = if is_test && chain.is_some() {
                display_sanitized(cmd, 110)
            } else if is_test {
                format!(
                    "{}{}",
                    display_sanitized(first_segment, 110),
                    if has_compound_shell_ops(cmd) {
                        " [compound]"
                    } else {
                        ""
                    }
                )
            } else {
                // Without the command an entry says that something failed, not what.
                format!("{tool_name}: {}", display_sanitized(first_segment, 60))
            };

            if is_test {
                let change = if self.replaying {
                    None
                } else {
                    self.observe(cwd)
                };
                let at_root = relative == Some(Path::new(""));
                if !at_root {
                    let shown = moved_to.unwrap_or(scope);
                    label.push_str(&format!(" [cwd {}]", display_sanitized(shown, 42)));
                }
                let (validity, reason) = if relative.is_none() {
                    (
                        Validity::Unknown,
                        Some("cwd outside observed scope or unavailable".into()),
                    )
                } else if let Some(reason) = change {
                    (Validity::Unknown, Some(format!("during check: {reason}")))
                } else if auto_baseline == Some(false) && !self.replaying {
                    (
                        Validity::Unknown,
                        Some("missing or incomplete pre-verification baseline".into()),
                    )
                } else if self.background {
                    (
                        Validity::Unknown,
                        Some("ran in background; files may have changed meanwhile".into()),
                    )
                } else {
                    (Validity::Current, None)
                };
                let steps = match &chain {
                    Some(steps) => steps.clone(),
                    None if has_compound_shell_ops(cmd) => Vec::new(),
                    None => vec![cmd],
                };
                let targets = steps
                    .iter()
                    .flat_map(|step| unwrap_check(step).1.split_whitespace().skip(1))
                    .filter(|arg| !arg.starts_with('-'))
                    .filter_map(|arg| {
                        let path = dir.join(arg.trim_matches(['\'', '"']));
                        let rel = path.strip_prefix(root.as_deref().unwrap_or(cwd)).ok()?;
                        (self.replaying || self.workspace.as_ref()?.contains(rel))
                            .then(|| rel.to_owned())
                    })
                    .collect();
                let record = TestRunRecord {
                    targets,
                    seq: self.seq,
                    cmd: label.clone(),
                    passed: match outcome {
                        Outcome::Unknown => None,
                        Outcome::Passed => Some(true),
                        Outcome::Failed => Some(false),
                    },
                    summary: extract_counts(content),
                    validity,
                    reason,
                    scripts: if at_root && (chain.is_none() || outcome == Outcome::Passed) {
                        extract_scripts_run_from_command(cmd)
                    } else {
                        Vec::new()
                    },
                };
                if outcome == Outcome::Passed {
                    self.last_passed_test_seq = self.seq;
                }
                self.checks.insert(key.clone(), record);
                self.changed = true;
            }

            if is_error {
                self.unresolved_failures.insert(
                    key,
                    FailureRecord {
                        seq: self.seq,
                        cmd: label,
                        detail: "tool error".into(),
                        is_test,
                        check_keys,
                    },
                );
            } else if outcome == Outcome::Passed || has_compound_shell_ops(cmd) {
                // Same command, same directory, no error this time. For a compound
                // command that is no verdict on the check inside it (the record
                // above stays "unknown"), but the earlier error is settled.
                self.unresolved_failures.remove(&key);
                // A chain that went through has repeated each of its steps.
                for step in chain
                    .iter()
                    .flatten()
                    .filter(|_| outcome == Outcome::Passed)
                {
                    self.unresolved_failures.remove(&key_of(step));
                }
            }
        }
    }

    /// A finished job is a check like any other, except that nobody watched the
    /// workspace while it ran. Repeated queries of one job count once.
    fn record_finished_job(&mut self, is_error: bool, content: &str, cwd: &Path) {
        // Evidence updates may follow the JSON record.
        let Some(Ok(record)) = serde_json::Deserializer::from_str(content)
            .into_iter::<Value>()
            .next()
        else {
            return;
        };
        let field = |name: &str| record.get(name).and_then(Value::as_str);
        let (Some(id), Some(command), Some(status)) =
            (field("id"), field("command"), field("status"))
        else {
            return;
        };
        let failed = match status {
            "completed" => false,
            "failed" | "timed_out" | "interrupted" => true,
            _ => return,
        };
        if is_error || !self.seen_jobs.insert(id.to_owned()) {
            return;
        }
        let tail = field("tail").unwrap_or_default();
        let output = match status {
            "failed" => format!("Command exited with code {}\n{tail}", record["exit_code"]),
            "completed" => tail.to_owned(),
            _ => format!("Command aborted\n{tail}"),
        };
        self.background = true;
        let input = serde_json::json!({"command": command, "cwd": field("cwd").unwrap_or(".")});
        self.record_tool_result("bash", &input, failed, &output, cwd);
        self.background = false;
    }

    pub fn snapshot(
        &mut self,
        cwd: &Path,
        git_override: Option<GitSnapshot>,
        scripts_override: Option<Vec<String>>,
    ) -> EvidenceSnapshot {
        if !self.checks.is_empty() {
            self.observe(cwd);
        }
        self.changed = false;
        let checks = self.sorted_checks();
        let git = git_override.unwrap_or_else(|| probe_git(cwd));
        let declared_names = scripts_override.unwrap_or_else(|| read_declared_check_scripts(cwd));
        let declared_scripts = declared_names
            .into_iter()
            .map(|name| {
                let status = checks
                    .iter()
                    .find(|run| run.scripts.contains(&name))
                    .map(|run| {
                        let outcome = match run.passed {
                            Some(true) => Outcome::Passed,
                            Some(false) => Outcome::Failed,
                            None => Outcome::Unknown,
                        };
                        (outcome, run.validity)
                    });
                ScriptStatus { name, status }
            })
            .collect();

        let mut stale_set = BTreeSet::new();
        if let Some(min_seq) = checks
            .iter()
            .filter(|r| r.passed == Some(true) && r.validity != Validity::Current)
            .map(|r| r.seq)
            .min()
        {
            for (p, &s) in &self.modified_via_tools {
                if s > min_seq {
                    stale_set.insert(p.clone());
                }
            }
            for (p, &s) in &self.observed_changes {
                if s > min_seq {
                    stale_set.insert(p.clone());
                }
            }
        }
        let stale_after_test: Vec<String> = stale_set.into_iter().collect();

        let mut unresolved_failures: Vec<FailureRecord> =
            self.unresolved_failures.values().cloned().collect();
        unresolved_failures.sort_by_key(|f| std::cmp::Reverse(f.seq));

        EvidenceSnapshot {
            git,
            modified_via_tools: self.modified_via_tools.keys().cloned().collect(),
            outside_cwd_writes: self.outside_cwd_writes.iter().cloned().collect(),
            last_test_run: checks.first().cloned(),
            last_passed_test_seq: self.last_passed_test_seq,
            stale_after_test,
            checks,
            unresolved_failures,
            declared_scripts,
            boundary_events: self.boundary_events.clone(),
            escalations: self.escalations.clone(),
        }
    }
}

/// Inspect a completed tool call for machine-observable boundary crossings
/// (observe-only: never blocks execution or modifies tool output).
pub fn detect_boundary_event(
    tool_name: &str,
    args: &Value,
    is_error: bool,
    cwd: &Path,
) -> Option<BoundaryEvent> {
    if tool_name == "edit"
        && args
            .get("dryRun")
            .filter(|v| !v.is_null())
            .or_else(|| args.get("dry_run").filter(|v| !v.is_null()))
            .and_then(Value::as_bool)
            .unwrap_or(false)
    {
        return None;
    }

    if matches!(tool_name, "write" | "edit") {
        if is_error {
            return None;
        }
        let raw_path = args
            .get("path")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())?;
        if is_outside_cwd(raw_path, cwd) {
            return Some(BoundaryEvent {
                kind: "outside_cwd_write".into(),
                tool: tool_name.into(),
                target: rel_path(raw_path, cwd),
                detail: String::new(),
                time_ms: 0,
            });
        }
        return None;
    }

    if matches!(tool_name, "bash" | "powershell") {
        let raw_cwd = args
            .get("cwd")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())?;
        if is_outside_cwd(raw_cwd, cwd) {
            let cmd = args
                .get("command")
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or_default();
            return Some(BoundaryEvent {
                kind: "outside_cwd_shell".into(),
                tool: tool_name.into(),
                target: rel_path(raw_cwd, cwd),
                detail: display_sanitized(cmd, 120),
                time_ms: 0,
            });
        }
    }

    None
}

fn first_shell_segment(cmd: &str) -> &str {
    // Stop at chain/pipe/subshell boundaries without breaking `2>&1` or `&>`.
    let bytes = cmd.as_bytes();
    let mut end = bytes.len();
    for (i, &b) in bytes.iter().enumerate() {
        if matches!(b, b';' | b'|' | b'`' | b'\r' | b'\n') {
            end = i;
            break;
        }
        if b == b'&' && !(i > 0 && bytes[i - 1] == b'>') && bytes.get(i + 1) != Some(&b'>') {
            end = i;
            break;
        }
    }
    let cleaned = strip_benign_redirections(&cmd[..end]);
    cleaned.split(['<', '>']).next().unwrap_or(cleaned).trim()
}

fn is_outside_cwd(raw: &str, cwd: &Path) -> bool {
    let resolved = crate::agent::tools::resolve_path(cwd, raw);
    let root = cwd.canonicalize().unwrap_or_else(|_| cwd.to_path_buf());
    let target = resolved.canonicalize().unwrap_or_else(|_| {
        if let Some(parent) = resolved.parent()
            && let Ok(canon_parent) = parent.canonicalize()
            && let Some(name) = resolved.file_name()
        {
            return canon_parent.join(name);
        }
        resolved
    });
    target.strip_prefix(&root).is_err()
}

#[cfg(test)]
#[path = "evidence_tests.rs"]
mod tests;

#[cfg(test)]
mod auto_verify_tests {
    use super::*;
    use crate::agent::session::{SessionEntry, SessionPayload};

    #[test]
    fn auto_verify_requires_an_unchanged_complete_fresh_baseline() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path();
        let mut tracker = EvidenceTracker::default();
        tracker.before_auto_verify(cwd);
        std::fs::write(cwd.join("changed.rs"), "new").unwrap();
        tracker.record_auto_verify("cargo test", ".", false, "", cwd);
        let run = tracker.sorted_checks().pop().unwrap();
        assert_eq!(run.validity, Validity::Unknown);
        assert!(run.reason.unwrap().contains("during check"));

        tracker.record_auto_verify("cargo test", ".", false, "", cwd);
        assert_eq!(tracker.sorted_checks()[0].validity, Validity::Unknown);
        tracker.before_auto_verify(cwd);
        tracker.workspace.as_mut().unwrap().partial = true;
        tracker.record_auto_verify("cargo test", ".", false, "", cwd);
        assert_eq!(tracker.sorted_checks()[0].validity, Validity::Unknown);
    }

    #[test]
    fn replay_restores_worker_edits_and_auto_verify_without_claiming_continuity() {
        let dir = tempfile::tempdir().unwrap();
        let mut tracker = EvidenceTracker::default();
        let entry = |payload| SessionEntry {
            id: String::new(),
            timestamp: String::new(),
            payload,
        };
        let verify = |is_error| {
            entry(SessionPayload::AutoVerify {
                command: "cargo test".into(),
                cwd: ".".into(),
                is_error,
                output: "".into(),
            })
        };
        tracker.restore_records(
            &[
                entry(SessionPayload::WorkerChanges {
                    paths: vec!["lib.rs".into()],
                }),
                verify(true),
                verify(false),
            ],
            dir.path(),
        );
        assert_eq!(tracker.modified_paths(), ["lib.rs"]);
        assert!(!tracker.has_unresolved_failures());
        let run = tracker.sorted_checks().pop().unwrap();
        assert_eq!(run.passed, Some(true));
        assert_eq!(run.validity, Validity::Unknown);
        assert!(tracker.workspace.is_none());
        assert!(
            tracker
                .delivery_snapshot_line()
                .unwrap()
                .contains("0 current passing")
        );
    }

    #[test]
    fn current_pass_does_not_establish_file_coverage_or_delivery_readiness() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path();
        let mut tracker = EvidenceTracker::default();
        tracker.record_external_modifications(&["lib.rs".into()], cwd);
        tracker.before_auto_verify(cwd);
        tracker.record_auto_verify("cargo test", ".", false, "", cwd);
        let live = tracker.live_status_line().unwrap();
        assert!(live.contains("PASSED (current)"));
        assert!(!live.contains("all modified files verified"));
        let delivery = tracker.delivery_snapshot_line().unwrap();
        assert!(delivery.contains("1 current passing"));
        assert!(!delivery.contains("ready for"));
        assert!(!delivery.contains("0 unverified"));
    }
}
