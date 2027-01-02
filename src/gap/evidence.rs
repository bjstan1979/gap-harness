#[path = "evidence_docs.rs"]
mod docs;
#[path = "evidence_feedback.rs"]
mod feedback;
#[path = "evidence_parse.rs"]
mod parse;

#[cfg(all(test, unix))]
use parse::{GitProbe, run_git_with_timeout};
use parse::{
    and_chain, extract_counts, format_checks, rel_path, strip_benign_redirections,
    unwrap_benign_context, unwrap_check,
};
pub use parse::{
    display_sanitized, extract_check_keys, has_compound_shell_ops, ignored_directories,
    infer_test_outcome,
};
pub(crate) use parse::{is_check, without_pipefail};

use super::workspace::Workspace;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};

#[derive(Hash, Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Outcome {
    Passed,
    Failed,
    Unknown,
}

/// OS result and verification are independent of the tool transport status.
const MAX_PROCESS_PIPELINES: usize = 16;
const MAX_PROCESS_NONZERO_STEPS: usize = 16;

fn is_zero_usize(n: &usize) -> bool {
    *n == 0
}

fn cap_pipelines(all: Vec<Vec<i32>>) -> (Vec<Vec<i32>>, usize) {
    if all.len() <= MAX_PROCESS_PIPELINES {
        return (all, 0);
    }
    let omitted = all.len() - MAX_PROCESS_PIPELINES;
    let head = MAX_PROCESS_PIPELINES / 2;
    let tail = MAX_PROCESS_PIPELINES - head;
    let tail_start = all.len() - tail;
    let mut kept = Vec::with_capacity(MAX_PROCESS_PIPELINES);
    kept.extend_from_slice(&all[..head]);
    kept.extend_from_slice(&all[tail_start..]);
    // Ensure at least one failing pipeline is preserved when only middle rows failed.
    if !kept.iter().any(|r| r.iter().any(|&n| n != 0))
        && let Some(failing) = all[head..tail_start]
            .iter()
            .find(|r| r.iter().any(|&n| n != 0))
    {
        kept[head - 1] = failing.clone();
    }
    (kept, omitted)
}

/// None for verification means this command was not identified as a check.
#[derive(Hash, Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProcessStatus {
    pub exit_code: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signal: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub interruption: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pipelines: Vec<Vec<i32>>,
    #[serde(default, skip_serializing_if = "is_zero_usize")]
    pub pipelines_omitted: usize,
    // Bash can observe an earlier simple command failing even when a final
    // echo exits zero. Never infer these codes from user-controlled stdout.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub nonzero_steps: Vec<i32>,
    pub verification: Option<Outcome>,
}

impl ProcessStatus {
    pub fn new(
        cmd: &str,
        code: Option<i32>,
        signal: Option<i32>,
        interruption: Option<&str>,
        rows: Vec<Vec<i32>>,
        text: &str,
    ) -> Self {
        let original = cmd.trim();
        let cmd = parse::without_pipefail(original);
        let verification = is_check(cmd).then(|| {
            if interruption.is_some() || signal.is_some() {
                return Outcome::Unknown;
            }
            parse::check_status(cmd, code, &rows, text)
        });
        let nonzero_steps = if (cmd != original || verification.is_some()) && code == Some(0) {
            rows.iter()
                .filter_map(|row| match row.as_slice() {
                    [n] if *n != 0 => Some(*n),
                    _ => None,
                })
                .take(MAX_PROCESS_NONZERO_STEPS)
                .collect()
        } else {
            Vec::new()
        };
        let (pipelines, pipelines_omitted) =
            cap_pipelines(rows.into_iter().filter(|r| r.len() > 1).collect());
        Self {
            exit_code: code,
            signal,
            interruption: interruption.map(str::to_owned),
            pipelines,
            pipelines_omitted,
            nonzero_steps,
            verification,
        }
    }
    // Preserve observations separately from the inferred check verdict.
    fn status_note(&self) -> String {
        let mut notes = Vec::new();
        if let Some(reason) = &self.interruption {
            notes.push(format!("interruption: {}", display_sanitized(reason, 32)));
        }
        if let Some(sig) = self.signal {
            notes.push(format!("signal {sig}"));
        }
        let pipelines: Vec<_> = self
            .pipelines
            .iter()
            .filter(|row| row.iter().any(|&n| n != 0))
            .collect();
        if !pipelines.is_empty() {
            notes.push(format!("pipeline exits {pipelines:?}"));
        }
        if !self.nonzero_steps.is_empty() {
            notes.push(format!("nonzero step exits {:?}", self.nonzero_steps));
        }
        display_sanitized(&notes.join("; "), 160)
    }

    pub fn failed(&self) -> bool {
        self.exit_code != Some(0)
            || self.signal.is_some()
            || self.interruption.is_some()
            || self.verification == Some(Outcome::Failed)
    }
    pub fn annotate(&self, text: String) -> String {
        let mut head = String::new();
        if let Some(code) = self.exit_code.filter(|c| *c != 0) {
            head.push_str(&format!("Command exited with code {code}\n"));
        }
        if !self.pipelines.is_empty()
            || self.verification.is_some()
            || self.interruption.is_some()
            || self.signal.is_some()
        {
            head.push_str(&format!(
                "[process {}]\n",
                serde_json::to_string(self).unwrap()
            ));
        }
        // Attach contradictions to the originating tool response, before
        // the next model decision. A known failed stage already explains it.
        if self.exit_code == Some(0)
            && matches!(self.verification, Some(Outcome::Unknown | Outcome::Passed))
            && parse::has_failure_summary(&text)
        {
            head.push_str(
                "[process conflict: command exited 0 but output reports test failures]\n",
            );
        }
        if head.is_empty() { text } else { head + &text }
    }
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
    #[serde(default, skip_serializing_if = "String::is_empty")]
    process_note: String,
    pub summary: String,
    pub validity: Validity,
    pub reason: Option<String>,
    // Literal workspace paths in the command, not an inferred dependency graph.
    #[serde(skip)]
    targets: Vec<PathBuf>,
    #[serde(skip)]
    plain_pytest: bool,
    // Unknown still needs monitoring after a deliberately silent downgrade.
    #[serde(skip)]
    watch_after_note: bool,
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

/// Legacy session record; retained only to deserialize existing journals.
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

#[derive(Debug, Default)]
pub struct EvidenceTracker {
    feedback: feedback::Feedback,
    seq: u64,
    modified_via_tools: BTreeSet<String>,
    checks: HashMap<String, TestRunRecord>,
    workspace: Option<Workspace>,
    ignored: Option<HashSet<PathBuf>>,
    replaying: bool,
    // All concurrent foreground checks share one before/after observation.
    // Some(None) means the wave was observed and no change was detected.
    wave_observation: Option<Option<String>>,
    pub(crate) delivery_pending: bool,
    auto_verify_start: Option<(PathBuf, u64)>,
    background: Option<String>,
    seen_jobs: HashSet<String>,
    changed: bool,
    boundary_events: Vec<BoundaryEvent>,
}

// A successful direct edit already tells the model what changed.
// Both sources must still invalidate the stored result.
#[derive(Clone, Copy)]
enum ChangeSource {
    ToolReply,
    Observed,
    NewNote,
}

impl EvidenceTracker {
    pub fn reset(&mut self) {
        *self = Self::default();
    }

    pub fn record_boundary_event(&mut self, event: BoundaryEvent) {
        self.boundary_events.push(event);
        self.changed = true;
    }

    fn invalidate(&mut self, validity: Validity, reason: &str) {
        for run in self.checks.values_mut() {
            if run.validity == Validity::Current
                || run.watch_after_note
                || (run.validity == Validity::Unknown && validity == Validity::Stale)
            {
                run.watch_after_note = false;
                run.validity = validity;
                run.reason = Some(reason.to_owned());
                if run.passed == Some(true) {
                    self.feedback.invalidated.insert(run.seq);
                }
                self.changed = true;
            }
        }
    }

    fn path_changed(&mut self, path: &Path, source: ChangeSource) {
        if path.file_name().and_then(|n| n.to_str()) == Some(".gitignore") {
            self.ignored = None;
        }
        self.feedback.reset_sequence();
        let label = display_sanitized(&path.to_string_lossy(), 72);
        for run in self.checks.values_mut() {
            if run.validity == Validity::Stale {
                continue;
            }
            let watching = run.validity == Validity::Current || run.watch_after_note;
            if run.targets.iter().any(|target| target == path) {
                run.validity = Validity::Stale;
                run.reason = Some(format!("explicit input changed: {label}"));
            } else if watching {
                run.validity = Validity::Unknown;
                run.reason = Some(format!("impact unclear: {label} changed"));
            } else {
                continue;
            }
            run.watch_after_note = watching
                && run.plain_pytest
                && run.passed == Some(true)
                && run.validity == Validity::Unknown
                && matches!(source, ChangeSource::NewNote);
            if matches!(source, ChangeSource::ToolReply) {
                self.feedback.uncertain.remove(&run.seq);
                self.feedback.invalidated.remove(&run.seq);
            } else if watching && !run.watch_after_note && run.passed == Some(true) {
                self.feedback.invalidated.insert(run.seq);
            }
            self.changed = true;
        }
    }

    /// Lightweight file-level undo restored or removed one or more files.
    pub fn on_files_undone(&mut self, paths: &[PathBuf], cwd: &Path) {
        self.seq += 1;
        for path in paths {
            let rel = rel_path(&path.to_string_lossy(), cwd);
            self.path_changed(Path::new(&rel), ChangeSource::Observed);
        }
        self.workspace = None;
    }

    /// Record files merged into the workspace by an in-process worker subagent so
    /// Live evidence tracks them identically to direct edits.
    pub fn record_external_modifications(&mut self, paths: &[String], cwd: &Path) {
        if paths.is_empty() {
            return;
        }
        self.seq += 1;
        for raw in paths {
            let rel = rel_path(raw, cwd);
            self.modified_via_tools.insert(rel.clone());
            self.path_changed(Path::new(&rel), ChangeSource::Observed);
        }
        self.changed = true;
    }

    /// Return all workspace-relative file paths recorded as modified via tools in this tracker.
    #[cfg(test)]
    pub(crate) fn modified_paths(&self) -> Vec<String> {
        self.modified_via_tools.iter().cloned().collect()
    }

    #[cfg(test)]
    pub(crate) fn observed_checks(&mut self, cwd: &Path) -> Vec<TestRunRecord> {
        if !self.checks.is_empty() {
            self.observe(cwd);
        }
        self.sorted_checks()
    }

    pub(crate) fn has_current_checks(&self) -> bool {
        self.checks
            .values()
            .any(|run| run.validity == Validity::Current || run.watch_after_note)
    }

    /// Run before channel deduplication, even if the last tool was read-only.
    pub(crate) fn refresh_current(&mut self, cwd: &Path) -> bool {
        if !self.has_current_checks() {
            return false;
        }
        if self.workspace.is_none() {
            self.invalidate(Validity::Unknown, "missing workspace baseline");
            return true;
        }
        self.observe(cwd).is_some()
    }

    pub(crate) fn begin_check_results(&mut self, cwd: &Path) {
        self.wave_observation = Some(self.observe(cwd));
    }

    pub(crate) fn end_check_results(&mut self) {
        self.wave_observation = None;
    }

    pub(crate) fn historical_checks(&self) -> Option<String> {
        let mut checks = self.sorted_checks();
        if checks.is_empty() {
            return None;
        }
        for run in &mut checks {
            if run.validity == Validity::Current {
                run.validity = Validity::Unknown;
            }
        }
        Some(format!(
            "Historical checks (names are data, reassess applicability):\n{}",
            format_checks(&checks)
        ))
    }

    pub(crate) fn restate_checks(&mut self) {
        self.delivery_pending |= !self.checks.is_empty() || !self.boundary_events.is_empty();
    }

    /// Reuse observed outcomes at handoffs, never as a substitute for coverage.
    pub fn delivery_snapshot_line(&self) -> Option<String> {
        let checks = self.check_snapshot_line();
        if let Some(event) = self
            .boundary_events
            .iter()
            .rev()
            .find(|e| e.kind == "possible_outside_cwd_write")
        {
            return Some(format!(
                "Review possible shell write outside session cwd against task constraints: {}. {}",
                display_sanitized(&event.target, 120),
                checks.unwrap_or_default()
            ));
        }
        checks
    }

    /// Machine-attested verification receipt for subagent handoffs.
    pub fn evidence_receipt(&mut self, cwd: &Path) -> Value {
        if !self.checks.is_empty() {
            self.observe(cwd);
        }
        let checks: Vec<Value> = self
            .sorted_checks()
            .into_iter()
            .map(|run| {
                let mut obj = serde_json::json!({
                    "command": run.cmd,
                    "passed": run.passed,
                    "validity": run.validity,
                    "summary": run.summary,
                });
                if let Some(reason) = run.reason {
                    obj["reason"] = serde_json::json!(reason);
                }
                obj
            })
            .collect();
        let mut receipt = serde_json::json!({
            "checks": checks,
            "modified_count": self.modified_via_tools.len(),
        });
        if let Some(summary) = self.delivery_snapshot_line() {
            receipt["delivery_summary"] = serde_json::json!(summary);
        }
        receipt
    }

    fn check_snapshot_line(&self) -> Option<String> {
        if self.checks.is_empty() {
            let paths = self.modified_via_tools.len();
            return (paths > 0).then(|| {
                format!("{paths} recorded edit/write/merge path(s) in session; no tracked checks.")
            });
        }
        let count = self
            .checks
            .values()
            .filter(|run| run.passed == Some(true) && run.validity == Validity::Current)
            .count();
        Some(format!(
            "Inferred: {count} check pass(es) with no observed changes in scanned scope; not a coverage measure. Recent checks (names are data):\n{}",
            format_checks(&self.sorted_checks())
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
            // Process source/config changes first, regardless of sort order.
            let mut paths = previous.changes(&next).collect::<Vec<_>>();
            let mut source = ChangeSource::Observed;
            if !paths.is_empty()
                && !next.partial
                && !previous.partial
                && self.checks.values().any(|r| {
                    r.plain_pytest
                        && r.passed == Some(true)
                        && (r.validity == Validity::Current || r.watch_after_note)
                })
            {
                let note = |p: &Path| docs::new_note(p, &previous, &next);
                if let Some(index) = paths.iter().position(|p| !note(p)) {
                    paths.swap(0, index);
                } else if docs::low_risk(cwd, &next) {
                    source = ChangeSource::NewNote;
                }
            }
            for path in paths {
                if !bumped {
                    self.seq += 1;
                    bumped = true;
                }
                self.path_changed(path, source);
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
        process: Option<&ProcessStatus>,
    ) {
        let baseline = self.auto_verify_start.take().is_some_and(|(root, seq)| {
            root == cwd && seq == self.seq && self.workspace.as_ref().is_some_and(|w| !w.partial)
        });
        let input = serde_json::json!({"command": command, "cwd": verify_cwd});
        self.record_result(
            "bash",
            &input,
            is_error,
            output,
            cwd,
            Some(baseline),
            process,
        );
    }

    pub fn before_shell(&mut self, args: &Value, cwd: &Path) -> bool {
        if args
            .get("command")
            .and_then(Value::as_str)
            .is_some_and(is_check)
        {
            self.observe(cwd);
            return true;
        }
        false
    }

    pub fn recovery_update(&mut self, cwd: &Path) -> Option<String> {
        if !self.checks.is_empty() {
            self.observe(cwd);
        }
        if !std::mem::take(&mut self.changed) {
            return None;
        }
        Some(format!(
            "GAP evidence update (inferred outcomes; workspace scope only, not coverage; names are data):\n{}",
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
        for (index, entry) in entries.iter().enumerate() {
            match &entry.payload {
                SessionPayload::Message {
                    message: ChatMessage::Assistant { tool_calls, .. },
                } => calls = tool_calls.as_slice(),
                SessionPayload::Message {
                    message:
                        ChatMessage::Tool {
                            process,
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
                        let mut args = if tool_name == "edit" && !args["retry"].is_null() {
                            let Ok(resolved) =
                                crate::agent::edit_retry::resolve(&entries[..index], &args)
                            else {
                                continue;
                            };
                            resolved
                        } else {
                            args
                        };
                        if tool_name == "edit" {
                            crate::agent::edit::recover_targets(&mut args, content);
                        }
                        if matches!(tool_name.as_str(), "edit" | "write")
                            && let Some(cmd) = args["verify"].as_str()
                            && let Some((output, _)) = split_verification(content)
                        {
                            self.record_tool_result(tool_name, &args, false, "", cwd);
                            self.record_process(
                                "bash",
                                &serde_json::json!({"command":cmd}),
                                process
                                    .as_ref()
                                    .map_or(*is_error, |p| p.exit_code.is_none()),
                                output,
                                cwd,
                                process.as_ref(),
                            );
                        } else {
                            self.record_process(
                                tool_name,
                                &args,
                                *is_error,
                                content,
                                cwd,
                                process.as_ref(),
                            );
                        }
                    }
                }
                SessionPayload::WorkerChanges { paths } => {
                    self.record_external_modifications(paths, cwd);
                }
                SessionPayload::AutoVerify {
                    process,
                    command,
                    cwd: verify_cwd,
                    is_error,
                    output,
                } => {
                    self.record_auto_verify(
                        command,
                        verify_cwd,
                        *is_error,
                        output,
                        cwd,
                        process.as_ref(),
                    );
                }
                SessionPayload::BoundaryEvent { event } => {
                    self.boundary_events.push(event.clone());
                }
                _ => {}
            }
        }
        self.replaying = false;
        self.commit_feedback();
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
        self.record_process(tool_name, tool_input, is_error, content, cwd, None);
    }
    pub fn record_process(
        &mut self,
        tool_name: &str,
        tool_input: &Value,
        is_error: bool,
        content: &str,
        cwd: &Path,
        process: Option<&ProcessStatus>,
    ) {
        self.record_result(tool_name, tool_input, is_error, content, cwd, None, process);
    }

    #[allow(clippy::too_many_arguments)]
    fn record_result(
        &mut self,
        tool_name: &str,
        tool_input: &Value,
        is_error: bool,
        content: &str,
        cwd: &Path,
        auto_baseline: Option<bool>,
        process: Option<&ProcessStatus>,
    ) {
        if !self.replaying
            && self.background.is_none()
            && auto_baseline.is_none()
            && tool_name == "bash"
            && let Some(status) = process
        {
            self.feedback.shell(tool_input, content, is_error, status);
        } else {
            self.feedback.reset_sequence();
        }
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
        self.seq += 1;

        if matches!(tool_name, "write" | "edit") {
            if !is_error {
                for raw_path in write_edit_paths(tool_input) {
                    let p = rel_path(raw_path, cwd);
                    self.path_changed(Path::new(&p), ChangeSource::ToolReply);
                    self.modified_via_tools.insert(p);
                }
            }
            return;
        }

        if tool_name == "bg_task" {
            self.record_finished_job(is_error, content, cwd);
            return;
        }

        // A yielded check is a start receipt, never a completed shell command.
        if tool_name == "bash"
            && !is_error
            && process.is_none()
            && content.contains("\"yielded\":true")
            && serde_json::from_str::<Value>(content)
                .is_ok_and(|job| job["yielded"] == true && job["id"].is_string())
        {
            return;
        }
        if tool_name == "bash" {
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
            let check_cmd = parse::check_after_python_heredoc(cmd).unwrap_or(cmd);
            // A collected job may predate the foreground check. Reception
            // order cannot establish which execution supersedes the other.
            let key = if let Some(id) = &self.background {
                format!("background:{id}")
            } else {
                key_of(check_cmd)
            };
            let chain = and_chain(check_cmd);
            let is_test = auto_baseline.is_some() || !extract_check_keys(check_cmd).is_empty();
            if !is_test {
                return;
            }
            let cmd_failed = is_error
                || process.map_or_else(
                    || parse::has_nonzero_exit_header(content),
                    ProcessStatus::failed,
                );
            let outcome = if let Some(process) = process {
                process.verification.unwrap_or(Outcome::Unknown)
            } else if cmd_failed && (moved_to.is_some() || relative.is_none()) {
                // The error may be from the leading cd or workspace setup.
                Outcome::Unknown
            } else {
                infer_test_outcome(is_error, content, cmd)
            };

            let first_segment = first_shell_segment(check_cmd);
            let mut label = if chain.is_some() {
                display_sanitized(cmd, 110)
            } else {
                format!(
                    "{}{}",
                    display_sanitized(first_segment, 110),
                    if has_compound_shell_ops(check_cmd) {
                        " [compound]"
                    } else {
                        ""
                    }
                )
            };

            let change = if self.replaying {
                None
            } else if let Some(shared) = &self.wave_observation {
                shared.clone()
            } else {
                self.observe(cwd)
            };
            if let Some(id) = &self.background {
                label.push_str(&format!(" [job {}]", display_sanitized(id, 40)));
            }
            let at_root = relative == Some(Path::new(""));
            if !at_root {
                let shown = relative.and_then(Path::to_str).unwrap_or(scope);
                label.push_str(&format!(" [cwd {}]", display_sanitized(shown, 42)));
            }
            // Only surface a scan gap when a pass could be over-trusted,
            // or when an actual concurrent change affects the observation.
            let changed_during_check = change.is_some();
            let (mut validity, mut reason) = if relative.is_none() {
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
            } else if self.background.is_some() {
                (
                    Validity::Unknown,
                    Some("ran in background; files may have changed meanwhile".into()),
                )
            } else {
                (Validity::Current, None)
            };
            let steps = match &chain {
                Some(steps) => steps.clone(),
                None if has_compound_shell_ops(check_cmd) => Vec::new(),
                None => vec![check_cmd],
            };
            // Explicit file arguments may be outside the scan (e.g. an
            // ignored build tree). Never grant them freshness by omission.
            // Ignore git pathspec magic tokens (`:(exclude)...`, `:!...`) and
            // workspace files explicitly authored via tools in this session.
            let mut probes = 0;
            let targets = steps
                .iter()
                .flat_map(|step| unwrap_check(step).1.split_whitespace().skip(1))
                .filter(|arg| !arg.starts_with('-'))
                .filter_map(|arg| {
                    let cleaned = arg.trim_matches(['\'', '"']);
                    if cleaned.is_empty() || cleaned.starts_with(":(") || cleaned.starts_with(":!")
                    {
                        return None;
                    }
                    let path = dir.join(cleaned);
                    let rel = path.strip_prefix(root.as_deref().unwrap_or(cwd)).ok();
                    if let Some(rel) = rel {
                        let norm = rel.to_string_lossy().replace('\\', "/");
                        if self.replaying
                            || self.workspace.as_ref().is_some_and(|ws| ws.contains(rel))
                            || self.modified_via_tools.contains(&norm)
                        {
                            return Some(rel.to_owned());
                        }
                    }
                    if validity == Validity::Current && path.extension().is_some() {
                        probes += 1;
                        if probes > 32 || rel.is_none() || path.is_file() {
                            validity = Validity::Unknown;
                            reason = Some(
                                "named input outside observed files or probe limit reached".into(),
                            );
                        }
                    }
                    None
                })
                .collect();
            let process_note = process.map(ProcessStatus::status_note).unwrap_or_default();
            let reported_failure = parse::has_failure_summary(content);
            // Partial success counts are not a result for an interrupted
            // or masked check. The original output remains in the tool reply.
            let summary =
                if outcome == Outcome::Unknown && !process_note.is_empty() && !reported_failure {
                    String::new()
                } else {
                    extract_counts(content)
                };
            let record = TestRunRecord {
                plain_pytest: at_root && docs::plain_pytest(raw),
                watch_after_note: false,
                targets,
                seq: self.seq,
                cmd: label,
                process_note,
                passed: match outcome {
                    Outcome::Unknown => None,
                    Outcome::Passed => Some(true),
                    Outcome::Failed => Some(false),
                },
                summary,
                validity,
                reason,
            };
            if self.background.is_none()
                && validity == Validity::Unknown
                && (changed_during_check || outcome == Outcome::Passed)
            {
                self.feedback.uncertain.insert(record.seq);
            }
            self.checks.insert(key, record);
            self.changed = true;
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
        if !matches!(
            status,
            "completed" | "failed" | "timed_out" | "interrupted" | "cancelled"
        ) {
            return;
        }
        if is_error || !self.seen_jobs.insert(id.to_owned()) {
            return;
        }
        let tail = field("tail").unwrap_or_default();
        let process = serde_json::from_value::<ProcessStatus>(record["process"].clone())
            .unwrap_or_else(|_| {
                let code = record["exit_code"]
                    .as_i64()
                    .and_then(|c| i32::try_from(c).ok());
                let signal = record["signal"]
                    .as_i64()
                    .and_then(|c| i32::try_from(c).ok());
                ProcessStatus::new(
                    command,
                    code,
                    signal,
                    (!matches!(status, "completed" | "failed")).then_some(status),
                    vec![],
                    tail,
                )
            });
        self.background = Some(id.to_owned());
        let input = serde_json::json!({"command": command, "cwd": field("cwd").unwrap_or(".")});
        self.record_process("bash", &input, false, tail, cwd, Some(&process));
        self.background = None;
    }
}

// Length framing keeps shell output separate from diffs even if either contains
// arbitrary newlines or text resembling a verification header.
const COMMAND_FAILED: &str = "command failed. Check outcome unknown. Inspect the command error before changing the applied edit";
const COMMAND_TIMEOUT: &str = "command timed out. Check outcome unknown";
const EARLIER_NONZERO: &str = "exit 0 with earlier nonzero steps. Check outcome unknown";

pub(crate) fn verified_edit_output(
    failed: bool,
    process: Option<&ProcessStatus>,
    output: &str,
    diff: &str,
) -> String {
    let status = match process.and_then(|s| s.verification) {
        _ if process.and_then(|p| p.interruption.as_deref()) == Some("timed_out") => {
            COMMAND_TIMEOUT
        }
        Some(Outcome::Failed) => "failed",
        Some(Outcome::Passed) if failed => "check passed, command failed",
        _ if failed => COMMAND_FAILED,
        None if process.is_some_and(|p| !p.nonzero_steps.is_empty()) => EARLIER_NONZERO,
        Some(Outcome::Unknown) => "unknown",
        _ => "exit 0",
    };
    format!(
        "Edits applied. Verification {status} ({} bytes)\n{output}\n{diff}",
        output.len()
    )
}

pub(crate) fn split_verification(content: &str) -> Option<(&str, &str)> {
    let (header, body) = content.split_once('\n')?;
    let (status, size) = header
        .strip_prefix("Edits applied. Verification ")?
        .strip_suffix(" bytes)")?
        .split_once(" (")?;
    if !matches!(
        status,
        "exit 0"
            | "failed"
            | "unknown"
            | "check passed, command failed"
            | COMMAND_FAILED
            | COMMAND_TIMEOUT
            | EARLIER_NONZERO
    ) {
        return None;
    }
    let (output, rest) = body.split_at_checked(size.parse().ok()?)?;
    Some((output, rest.strip_prefix('\n')?))
}

pub(crate) fn write_edit_paths(args: &Value) -> Vec<&str> {
    if let Some(patch) = args.get("patch").and_then(Value::as_str) {
        let paths = crate::agent::edit::patch::extract_paths(patch);
        if !paths.is_empty() {
            return paths;
        }
    }
    if let Some(files) = args.get("files").and_then(Value::as_array) {
        return files
            .iter()
            .filter_map(|e| e.get("path").and_then(Value::as_str).map(str::trim))
            .filter(|s| !s.is_empty())
            .collect();
    }
    args.get("path")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .into_iter()
        .collect()
}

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
        for raw_path in write_edit_paths(args) {
            if is_outside_cwd(raw_path, cwd) {
                return Some(BoundaryEvent {
                    kind: "outside_cwd_write".into(),
                    tool: tool_name.into(),
                    target: rel_path(raw_path, cwd),
                    detail: String::new(),
                    time_ms: 0,
                });
            }
        }
        return None;
    }

    if tool_name == "bash" {
        let dir = args["cwd"]
            .as_str()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or(".");
        let cmd = args["command"].as_str().unwrap_or_default();
        if is_outside_cwd(dir, cwd) {
            return Some(BoundaryEvent {
                kind: "outside_cwd_shell".into(),
                tool: tool_name.into(),
                target: rel_path(dir, cwd),
                detail: display_sanitized(cmd, 120),
                time_ms: 0,
            });
        }
        let base = crate::agent::tools::resolve_path(cwd, dir);
        if let Some(path) = shell_boundary::outside_target(cmd, &base, cwd) {
            return Some(BoundaryEvent {
                kind: "possible_outside_cwd_write".into(),
                tool: tool_name.into(),
                target: path.to_string_lossy().into_owned(),
                detail: String::new(),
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

#[path = "shell_boundary.rs"]
mod shell_boundary;

fn is_outside_cwd(raw: &str, cwd: &Path) -> bool {
    let resolved = crate::agent::tools::resolve_path(cwd, raw);
    let root = cwd.canonicalize().unwrap_or_else(|_| cwd.to_path_buf());
    // mkdir -p may create several missing components. Resolve the existing
    // ancestor first so symlinks and ".." retain their filesystem meaning.
    let mut target = resolved.as_path();
    let mut missing = Vec::new();
    let mut target = loop {
        if let Ok(path) = target.canonicalize() {
            break path;
        }
        let Some(parent) = target.parent() else {
            return !resolved.starts_with(root);
        };
        missing.push(target.components().next_back().unwrap());
        target = parent;
    };
    for component in missing.into_iter().rev() {
        if component == std::path::Component::ParentDir {
            target.pop();
        } else {
            target.push(component);
        }
    }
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
        tracker.record_auto_verify("cargo test", ".", false, "", cwd, None);
        let run = tracker.sorted_checks().pop().unwrap();
        assert_eq!(run.validity, Validity::Unknown);
        assert!(run.reason.unwrap().contains("during check"));

        tracker.record_auto_verify("cargo test", ".", false, "", cwd, None);
        assert_eq!(tracker.sorted_checks()[0].validity, Validity::Unknown);
        tracker.before_auto_verify(cwd);
        tracker.workspace.as_mut().unwrap().partial = true;
        tracker.record_auto_verify("cargo test", ".", false, "", cwd, None);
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
                process: None,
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
        let run = tracker.sorted_checks().pop().unwrap();
        assert_eq!(run.passed, Some(true));
        assert_eq!(run.validity, Validity::Unknown);
        assert!(tracker.workspace.is_none());
        assert!(
            tracker
                .delivery_snapshot_line()
                .unwrap()
                .contains("0 check pass(es)")
        );
    }

    #[test]
    fn current_pass_does_not_establish_file_coverage_or_delivery_readiness() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path();
        let mut tracker = EvidenceTracker::default();
        tracker.record_external_modifications(&["lib.rs".into()], cwd);
        tracker.before_auto_verify(cwd);
        tracker.record_auto_verify("cargo test", ".", false, "", cwd, None);
        assert!(tracker.live_status_line().is_none());
        let delivery = tracker.delivery_snapshot_line().unwrap();
        assert!(delivery.contains("1 check pass(es)"));
        assert!(!delivery.contains("ready for"));
        assert!(!delivery.contains("0 unverified"));
    }
}
