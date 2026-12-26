use super::*;
use crate::agent::channels::AsyncWorkerOutcome;
use crate::agent::subagent::{self, ParentSubagentCtx};
use crate::agent::tools::{
    ExclusiveToolContext, SharedToolEnv, execute_concurrent_tool, execute_exclusive_tool,
    finalize_tool_result, resolve_path,
};
use futures::stream::{FuturesUnordered, StreamExt};
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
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

fn timed<T>(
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

fn emit_tool_end(events: &mpsc::UnboundedSender<AgentEvent>, call: &ToolCall, out: &ToolOutput) {
    let _ = events.send(AgentEvent::ToolCallEnd {
        id: call.id.clone(),
        name: call.name.clone(),
        is_error: out.is_error,
        output: out.content.clone(),
        output_preview: compact_preview(&out.content, 120),
    });
}

pub(super) enum EarlyTaskOutput {
    Tool(ToolOutput),
    Subagent(anyhow::Result<Vec<AsyncWorkerOutcome>>),
}

pub(super) struct EarlyTask {
    pub name: String,
    pub arguments: String,
    pub cancel_tx: Arc<watch::Sender<bool>>,
    pub handle: tokio::task::JoinHandle<EarlyTaskOutput>,
}

/// Resolve the explicit bash shortcut before persistence so callbacks, recovery,
/// and evidence all see the same job, with the original call id.
pub(super) fn canonical_call(mut call: ToolCall) -> ToolCall {
    if call.name == "bash"
        && let Ok(Value::Object(mut args)) = serde_json::from_str(&call.arguments)
        && args.get("background") == Some(&Value::Bool(true))
        && !args.contains_key("action")
    {
        args.remove("background");
        args.insert("action".into(), Value::String("start".into()));
        call.name = "bg_task".into();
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
    /// File mutations (`write`, `edit`) targeting distinct paths.
    Write,
    /// Independent shell / background job starts / subagents (`bash`, `bg_task` start, `subagent`).
    Exec,
    /// Session-mutating or barrier calls (`gap_review`, `schedule`, `undo` revert).
    Exclusive,
}

struct PreparedCall {
    orig_idx: usize,
    tc: ToolCall,
    preview: String,
    parsed: std::result::Result<Value, String>,
    write_target: Option<PathBuf>,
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
/// can safely share `WaveKind::Read` with `read`/`glob`/`grep` and run
/// speculatively during SSE streaming. Any shell metacharacter that could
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
        | "tail" | "wc" | "stat" | "file" | "tree" | "du" | "df" | "realpath" | "readlink"
        | "basename" | "dirname" | "rg" | "grep" | "egrep" | "fgrep" | "ag" | "fd" | "cut"
        | "tr" | "uniq" | "nl" => true,
        "sort" => !rest.iter().any(|t| {
            *t == "-o" || t.starts_with("-o") || *t == "--output" || t.starts_with("--output=")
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

fn classify_call(name: &str, args: &Value, cwd: &Path) -> (WaveKind, Option<PathBuf>) {
    match name {
        "update_plan" => (WaveKind::Control, None),
        "read" | "glob" | "grep" | "history_ref" => (WaveKind::Read, None),
        "bash" if is_readonly_bash(args) => (WaveKind::Read, None),
        "bg_task" if args.get("action").and_then(Value::as_str) != Some("start") => {
            (WaveKind::Read, None)
        }
        "undo" if args.get("action").and_then(Value::as_str) == Some("list") => {
            (WaveKind::Read, None)
        }
        "write" | "edit" => {
            let target = args
                .get("path")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(|raw| {
                    let resolved = resolve_path(cwd, raw);
                    std::fs::canonicalize(&resolved).unwrap_or(resolved)
                });
            (WaveKind::Write, target)
        }
        "subagent" if subagent_needs_exclusive(args) => (WaveKind::Exclusive, None),
        "bash" | "bg_task" | "subagent" => (WaveKind::Exec, None),
        _ => (WaveKind::Exclusive, None),
    }
}

/// Partition an ordered tool batch into:
/// 1) Sideband `Control` calls (`update_plan`) executed inline without fragmenting data waves, and
/// 2) Ordered non-conflicting parallel data/barrier waves (`Read` / `Write` / `Exec` / `Exclusive`).
fn partition_waves(
    calls: Vec<ToolCall>,
    cwd: &Path,
) -> (Vec<PreparedCall>, Vec<(WaveKind, Vec<PreparedCall>)>) {
    let mut control_calls: Vec<PreparedCall> = Vec::new();
    let mut waves: Vec<(WaveKind, Vec<PreparedCall>)> = Vec::new();
    let mut current_kind: Option<WaveKind> = None;
    let mut current_wave: Vec<PreparedCall> = Vec::new();
    let mut seen_write_paths: HashSet<PathBuf> = HashSet::new();

    for (orig_idx, tc) in calls.into_iter().enumerate() {
        let preview = compact_preview(&tc.arguments, 80);
        let parsed = serde_json::from_str::<Value>(&tc.arguments).map_err(|err| {
            format!(
                "Error: Invalid JSON arguments for tool '{}': {err}",
                tc.name
            )
        });
        let (kind, write_target) = match &parsed {
            Ok(args) => classify_call(&tc.name, args, cwd),
            Err(_) => (WaveKind::Exclusive, None),
        };
        let item = PreparedCall {
            orig_idx,
            tc,
            preview,
            parsed,
            write_target,
        };

        if kind == WaveKind::Control {
            control_calls.push(item);
            continue;
        }

        let same_wave = current_kind == Some(kind) && kind != WaveKind::Exclusive;
        let path_conflict = kind == WaveKind::Write
            && match &item.write_target {
                Some(p) => seen_write_paths.contains(p),
                None => true,
            };

        if !same_wave || path_conflict {
            if let Some(k) = current_kind.take()
                && !current_wave.is_empty()
            {
                waves.push((k, std::mem::take(&mut current_wave)));
                seen_write_paths.clear();
            }
            current_kind = Some(kind);
        }

        if kind == WaveKind::Write
            && let Some(ref p) = item.write_target
        {
            seen_write_paths.insert(p.clone());
        }
        current_wave.push(item);

        if kind == WaveKind::Exclusive {
            waves.push((kind, std::mem::take(&mut current_wave)));
            current_kind = None;
            seen_write_paths.clear();
        }
    }
    if let Some(k) = current_kind
        && !current_wave.is_empty()
    {
        waves.push((k, current_wave));
    }
    (control_calls, waves)
}

impl AgentRuntime {
    pub(super) fn build_subagent_ctx(
        &self,
        provider: &ProviderClient,
        turn: &Turn,
        cancel: &watch::Receiver<bool>,
    ) -> ParentSubagentCtx {
        ParentSubagentCtx {
            provider: provider.clone(),
            parent_request: turn.delegation_request().into(),
            parent_model: self.model.clone(),
            parent_subagent_model: self.subagent_model.clone(),
            parent_worker_model: self.worker_model.clone(),
            parent_fast_model: self.fast_model.clone(),
            parent_context_window: self.context_window,
            parent_reasoning_effort: self.reasoning_effort.clone(),
            parent_session_path: self.session.path.clone(),
            parent_env_context: self.env_context.clone(),
            depth: self.subagent_depth,
            channels: self.channels.clone(),
            context_broker: self.context_broker.clone(),
            parent_cancel: cancel.clone(),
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
        if self.subagent_mode == SubagentMode::Root {
            let abs_paths: Vec<PathBuf> = merged_files
                .iter()
                .map(|rel| resolve_path(&self.cwd, rel))
                .collect();
            crate::agent::shadow_verify::spawn_for_paths(
                abs_paths,
                self.cwd.clone(),
                self.channels.clone(),
            );
        }
        Ok(true)
    }

    pub(super) async fn run_authorized_auto_verify(
        &mut self,
        recipe: &crate::agent::execution_graph::VerificationRecipe,
        budget: &mut TurnBudget,
        cancel_rx: &mut watch::Receiver<bool>,
    ) -> Result<(Value, bool)> {
        if self.subagent_mode != SubagentMode::Root || self.gate.reviewing || budget.spent() {
            return Ok((
                serde_json::json!({
                    "command": recipe.command,
                    "skipped": true,
                    "reason": "Auto-verification unavailable during review or exhausted budget; run bash directly if allowed",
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
        let decision = self.gate.on_tool_call("bash");
        if let GateDecision::Block { reason } = decision {
            return Ok((
                serde_json::json!({
                    "command": recipe.command,
                    "skipped": true,
                    "reason": reason,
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
            command: v.command.clone(),
            cwd: v.cwd.clone(),
            is_error: v.is_error,
            output: v.output.clone(),
        })?;
        if self.gate.armed && self.gate.enable_evidence {
            self.gate
                .tracker
                .record_auto_verify(&v.command, &v.cwd, v.is_error, &v.output, &self.cwd);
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
        let verdict = if v.is_error { "FAILED" } else { "PASSED" };
        self.channels.push_delivery_note(format!(
            "auto-verify '{}' {} in {:.1}s",
            v.command, verdict, v.elapsed_s
        ));
        let v_json = serde_json::json!({
            "command": v.command,
            "cwd": v.cwd,
            "passed": !v.is_error,
            "elapsed_s": v.elapsed_s,
            "output": v.output,
        });
        Ok((v_json, v.is_error))
    }

    pub(super) fn maybe_push_delivery_snapshot(
        &mut self,
        changed: bool,
        still_running: Option<usize>,
    ) {
        let idle = match still_running {
            Some(count) => count == 0,
            None => !self.channels.has_pending_workers(),
        };
        if self.subagent_mode == SubagentMode::Root
            && changed
            && idle
            && self.gate.armed
            && self.gate.enable_evidence
            && let Some(snap) = self.gate.tracker.delivery_snapshot_line()
        {
            self.channels.push_delivery_note(snap);
        }
    }

    fn flush_ordered_slots(
        session: &mut SessionStore,
        slots: &mut [Option<ChatMessage>],
        next_persist: &mut usize,
        events: &mpsc::UnboundedSender<AgentEvent>,
    ) -> Result<()> {
        let mut batch: Vec<SessionPayload> = Vec::new();
        let mut single_id: Option<String> = None;
        while *next_persist < slots.len() {
            let Some(msg) = slots[*next_persist].take() else {
                break;
            };
            let ChatMessage::Tool { tool_call_id, .. } = &msg else {
                unreachable!("only tool messages enter ordered slots");
            };
            if batch.is_empty() {
                single_id = Some(tool_call_id.clone());
            } else {
                single_id = None;
            }
            batch.push(SessionPayload::Message { message: msg });
            *next_persist += 1;
        }
        if !batch.is_empty() {
            timed(events, "persistence", single_id.as_deref(), || {
                session.append_all(batch)
            })?;
        }
        Ok(())
    }

    /// Runs sideband control calls (`update_plan`) inline and data/exec calls in
    /// uninterrupted parallel waves while persisting results in exact model order;
    /// claims any speculative early-dispatched tasks from `stream_step`.
    /// Returns `(aborted, had_error)` so the caller can escalate reasoning depth on errors.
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
    ) -> Result<(bool, bool)> {
        // Scheduling wait measures time from batch entry to admission (including any
        // preceding waves), not time spent inside the tool or waiting for ordered writes.
        let queued_at = Instant::now();
        let total = tool_calls.len();
        let (control_calls, waves) = partition_waves(tool_calls, &self.cwd);
        let mut slots: Vec<Option<ChatMessage>> = vec![None; total];
        let mut next_persist = 0usize;
        let mut had_error = false;

        // 1. Execute sideband control plane (`update_plan`) in 0ms without breaking data waves.
        for item in control_calls {
            if *cancel_rx.borrow() {
                abort_early_tasks(early_tasks);
                return Ok((true, had_error));
            }
            if steered() {
                let msg = skipped_tool_message(&item, event_tx, queued_at);
                slots[item.orig_idx] = Some(msg);
                Self::flush_ordered_slots(
                    &mut self.session,
                    &mut slots,
                    &mut next_persist,
                    event_tx,
                )?;
                continue;
            }
            let orig_idx = item.orig_idx;
            let (msg, verify_failed) = self
                .run_exclusive_item(
                    provider,
                    item,
                    (turn, budget),
                    event_tx,
                    cancel_rx,
                    queued_at,
                )
                .await?;
            if verify_failed || matches!(&msg, ChatMessage::Tool { is_error: true, .. }) {
                had_error = true;
            }
            slots[orig_idx] = Some(msg);
            Self::flush_ordered_slots(&mut self.session, &mut slots, &mut next_persist, event_tx)?;
        }

        // 2. Execute data & barrier waves.
        for (wave_kind, wave) in waves {
            if *cancel_rx.borrow() {
                abort_early_tasks(early_tasks);
                return Ok((true, had_error));
            }
            if steered() {
                for item in wave {
                    if let Some(early) = early_tasks.remove(&item.tc.id) {
                        early.handle.abort();
                    }
                    let orig_idx = item.orig_idx;
                    slots[orig_idx] = Some(skipped_tool_message(&item, event_tx, queued_at));
                }
                Self::flush_ordered_slots(
                    &mut self.session,
                    &mut slots,
                    &mut next_persist,
                    event_tx,
                )?;
                continue;
            }

            if wave_kind == WaveKind::Exclusive {
                for item in wave {
                    if *cancel_rx.borrow() {
                        abort_early_tasks(early_tasks);
                        return Ok((true, had_error));
                    }
                    if steered() {
                        if let Some(early) = early_tasks.remove(&item.tc.id) {
                            early.handle.abort();
                        }
                        let orig_idx = item.orig_idx;
                        slots[orig_idx] = Some(skipped_tool_message(&item, event_tx, queued_at));
                        Self::flush_ordered_slots(
                            &mut self.session,
                            &mut slots,
                            &mut next_persist,
                            event_tx,
                        )?;
                        continue;
                    }
                    let orig_idx = item.orig_idx;
                    let (msg, verify_failed) = self
                        .run_exclusive_item(
                            provider,
                            item,
                            (turn, budget),
                            event_tx,
                            cancel_rx,
                            queued_at,
                        )
                        .await?;
                    if verify_failed || matches!(&msg, ChatMessage::Tool { is_error: true, .. }) {
                        had_error = true;
                    }
                    slots[orig_idx] = Some(msg);
                    Self::flush_ordered_slots(
                        &mut self.session,
                        &mut slots,
                        &mut next_persist,
                        event_tx,
                    )?;
                }
                continue;
            }

            // Concurrent wave: emit starts, charge budget once for the wave,
            // claim any matching early-dispatched tasks or run concurrently, then record in order.
            let reviewing_before = self.gate.reviewing;
            let mut decisions: Vec<Option<GateDecision>> = Vec::with_capacity(wave.len());
            let mut claimed: Vec<Option<EarlyTask>> = Vec::with_capacity(wave.len());
            let mut charged_any = false;

            for item in &wave {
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
                let decision = if !self.is_tool_allowed(&item.tc.name) {
                    GateDecision::Block {
                        reason: format!(
                            "Tool '{}' is disabled in this subagent mode",
                            item.tc.name
                        ),
                    }
                } else if budget.spent() {
                    GateDecision::Block {
                        reason: "Blocked: turn resource limit reached; not executed".into(),
                    }
                } else {
                    let d = self.gate.on_tool_call(&item.tc.name);
                    if d == GateDecision::Allow {
                        budget.calls = budget.calls.saturating_add(1);
                        charged_any = true;
                    }
                    d
                };
                if decision != GateDecision::Allow {
                    if let Some(e) = early {
                        e.handle.abort();
                    }
                    claimed.push(None);
                } else {
                    claimed.push(early);
                }
                decisions.push(Some(decision));
                emit_timing(event_tx, "schedule_wait", Some(&item.tc.id), queued_at);
            }

            if charged_any {
                timed(event_tx, "persistence", None, || {
                    budget.save(&mut self.session)
                })?;
            }
            if reviewing_before {
                timed(event_tx, "persistence", None, || self.persist_review())?;
            }

            // Snapshot evidence baseline once before any bash calls in this wave.
            if self.gate.armed && self.gate.enable_evidence {
                for (item, decision) in wave.iter().zip(&decisions) {
                    if item.tc.name == "bash"
                        && *decision == Some(GateDecision::Allow)
                        && let Ok(ref args) = item.parsed
                    {
                        timed(event_tx, "evidence", Some(&item.tc.id), || {
                            self.gate.tracker.before_shell(args, &self.cwd);
                        });
                    }
                }
            }

            let channels_ref = &self.channels;
            let outputs = {
                let subagent_ctx = provider
                    .filter(|_| wave.iter().any(|item| item.tc.name == "subagent"))
                    .map(|prov| self.build_subagent_ctx(prov, turn, cancel_rx));
                let env = SharedToolEnv {
                    cwd: &self.cwd,
                    views: &self.views,
                    undo: &self.undo,
                    session: &self.session,
                    events: Some(event_tx),
                    subagent_ctx,
                    context_broker: (self.subagent_mode == SubagentMode::Root)
                        .then_some(&self.context_broker),
                };
                let mut pending: FuturesUnordered<_> = wave
                    .iter()
                    .zip(&decisions)
                    .zip(claimed)
                    .enumerate()
                    .map(|(idx, ((item, decision), maybe_early))| {
                        let cancel = cancel_rx.clone();
                        let env_ref = &env;
                        async move {
                            let out = match (&item.parsed, decision, maybe_early) {
                                (Err(msg), _, _) => ToolOutput {
                                    content: msg.clone(),
                                    images: Vec::new(),
                                    is_error: true,
                                },
                                (Ok(_), Some(GateDecision::Allow), Some(early)) => {
                                    let mut cancel = cancel;
                                    let EarlyTask {
                                        cancel_tx,
                                        mut handle,
                                        ..
                                    } = early;
                                    // The speculative body may have completed before batch entry.
                                    // Report only the join wait here, never label it as body time.
                                    let started = Instant::now();
                                    let joined = tokio::select! {
                                        biased;
                                        _ = crate::agent::shell::cancelled(&mut cancel) => {
                                            let _ = cancel_tx.send(true);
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
                                        Some(Ok(EarlyTaskOutput::Tool(out))) => out,
                                        Some(Ok(EarlyTaskOutput::Subagent(Ok(outcomes)))) => {
                                            match subagent::finalize_outcomes(
                                                outcomes,
                                                channels_ref,
                                                &cancel,
                                            ) {
                                                Ok(content) => ToolOutput {
                                                    content,
                                                    images: Vec::new(),
                                                    is_error: false,
                                                },
                                                Err(e) => ToolOutput {
                                                    content: format!("Error: {e:#}"),
                                                    images: Vec::new(),
                                                    is_error: true,
                                                },
                                            }
                                        }
                                        Some(Ok(EarlyTaskOutput::Subagent(Err(e)))) => ToolOutput {
                                            content: format!("Error: {e:#}"),
                                            images: Vec::new(),
                                            is_error: true,
                                        },
                                        Some(Err(e)) => ToolOutput {
                                            content: format!("Error: early task failed: {e}"),
                                            images: Vec::new(),
                                            is_error: true,
                                        },
                                        None => ToolOutput {
                                            content: "Error: Command aborted".into(),
                                            images: Vec::new(),
                                            is_error: true,
                                        },
                                    }
                                }
                                (Ok(args), Some(GateDecision::Allow), None) => {
                                    let started = Instant::now();
                                    let out = execute_concurrent_tool(
                                        &item.tc.id,
                                        &item.tc.name,
                                        args,
                                        env_ref,
                                        cancel,
                                    )
                                    .await;
                                    emit_timing(event_tx, "tool_body", Some(&item.tc.id), started);
                                    out
                                }
                                (_, Some(GateDecision::Block { reason }), _) => {
                                    blocked_tool_output(reason)
                                }
                                (_, None, _) => unreachable!(),
                            };
                            (idx, out)
                        }
                    })
                    .collect();
                let mut outputs: Vec<Option<ToolOutput>> = (0..wave.len()).map(|_| None).collect();
                while let Some((idx, out)) = pending.next().await {
                    // Completion is a live notification of the raw body output. Ordered
                    // finalization below still owns the evidence and review/budget suffixes
                    // on the model/journal result; never send a second completion event.
                    emit_tool_end(event_tx, &wave[idx].tc, &out);
                    outputs[idx] = Some(out);
                }
                outputs
            };

            if !reviewing_before && self.gate.reviewing {
                timed(event_tx, "persistence", None, || self.persist_review())?;
            }

            // Feed any auto-merged worker files directly into SessionStore, GAP's EvidenceTracker,
            // and trigger non-blocking background read-only shadow syntax probes.
            let had_merged = self.ingest_merged_files_with_timing(Some((event_tx, None)))?;
            self.maybe_push_delivery_snapshot(had_merged, None);

            let mut written_paths: Vec<PathBuf> = Vec::new();
            for (item, out) in wave.into_iter().zip(outputs) {
                let mut out = out.expect("all wave futures completed");
                if wave_kind == WaveKind::Write
                    && !out.is_error
                    && let Some(ref target) = item.write_target
                {
                    written_paths.push(target.clone());
                }
                if let Ok(ref args) = item.parsed {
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
                let _ = event_tx.send(AgentEvent::GapStatus(self.gap_status_label().into()));
                if out.is_error {
                    had_error = true;
                }
                slots[item.orig_idx] = Some(ChatMessage::Tool {
                    tool_call_id: item.tc.id,
                    tool_name: item.tc.name,
                    content: out.content,
                    is_error: out.is_error,
                    images: out.images,
                });
            }
            if !written_paths.is_empty() && self.subagent_mode == SubagentMode::Root {
                crate::agent::shadow_verify::spawn_for_paths(
                    written_paths,
                    self.cwd.clone(),
                    self.channels.clone(),
                );
            }
            Self::flush_ordered_slots(&mut self.session, &mut slots, &mut next_persist, event_tx)?;
        }

        abort_early_tasks(early_tasks);
        Self::flush_ordered_slots(&mut self.session, &mut slots, &mut next_persist, event_tx)?;
        Ok((*cancel_rx.borrow(), had_error))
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
        let args = match item.parsed {
            Ok(v) => v,
            Err(msg) => {
                let _ = event_tx.send(AgentEvent::ToolCallStart {
                    id: item.tc.id.clone(),
                    name: item.tc.name.clone(),
                    args: Value::Null,
                    args_preview: preview,
                });
                emit_timing(event_tx, "schedule_wait", Some(&item.tc.id), queued_at);
                let _ = event_tx.send(AgentEvent::ToolCallEnd {
                    id: item.tc.id.clone(),
                    name: item.tc.name.clone(),
                    is_error: true,
                    output: msg.clone(),
                    output_preview: compact_preview(&msg, 120),
                });
                return Ok((
                    ChatMessage::Tool {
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

        let reviewing = self.gate.reviewing;
        let decision = if !self.is_tool_allowed(&item.tc.name) {
            GateDecision::Block {
                reason: format!("Tool '{}' is disabled in this subagent mode", item.tc.name),
            }
        } else if budget.spent() {
            GateDecision::Block {
                reason: "Blocked: turn resource limit reached; not executed".into(),
            }
        } else {
            self.gate.on_tool_call(&item.tc.name)
        };
        emit_timing(event_tx, "schedule_wait", Some(&item.tc.id), queued_at);
        if decision == GateDecision::Allow {
            budget.calls = budget.calls.saturating_add(1);
            timed(event_tx, "persistence", Some(&item.tc.id), || {
                budget.save(&mut self.session)
            })?;
        }
        if reviewing {
            timed(event_tx, "persistence", Some(&item.tc.id), || {
                self.persist_review()
            })?;
        }

        let mut verify_failed = false;
        let (mut out, undone_paths) = match decision {
            GateDecision::Allow if item.tc.name == "subagent" => match provider {
                Some(prov) => {
                    let parent_ctx = self.build_subagent_ctx(prov, turn, cancel_rx);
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
                            let had_merged = self.ingest_merged_files_with_timing(Some((
                                event_tx,
                                Some(&item.tc.id),
                            )))?;
                            let mut had_verify = false;
                            let mut results = Vec::with_capacity(outcomes.len());
                            for outcome in &mut outcomes {
                                if let Some(recipe) = outcome.pending_verify.take() {
                                    let (v_json, v_err) = self
                                        .run_authorized_auto_verify(&recipe, budget, cancel_rx)
                                        .await?;
                                    outcome.result["verification"] = v_json;
                                    had_verify = true;
                                    verify_failed |= v_err;
                                }
                                results.push(outcome.result.clone());
                            }
                            self.maybe_push_delivery_snapshot(
                                had_merged || had_verify,
                                Some(still_running),
                            );
                            let content = serde_json::to_string_pretty(&serde_json::json!({
                                "collected": results.len(),
                                "still_running": still_running,
                                "results": results,
                            }))?;
                            (
                                ToolOutput {
                                    content,
                                    images: Vec::new(),
                                    is_error: false,
                                },
                                Vec::new(),
                            )
                        }
                        Ok(subagent::ParentSubagentActionResult::Run {
                            outcomes,
                            mut verification,
                            pending_verify,
                        }) => {
                            let had_merged = self.ingest_merged_files_with_timing(Some((
                                event_tx,
                                Some(&item.tc.id),
                            )))?;
                            let mut had_verify = false;
                            if let Some(recipe) = pending_verify {
                                let (v_json, v_err) = self
                                    .run_authorized_auto_verify(&recipe, budget, cancel_rx)
                                    .await?;
                                verification = Some(v_json);
                                had_verify = true;
                                verify_failed |= v_err;
                            }
                            self.maybe_push_delivery_snapshot(had_merged || had_verify, None);
                            let results: Vec<Value> =
                                outcomes.into_iter().map(|o| o.result).collect();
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
                                    content,
                                    images: Vec::new(),
                                    is_error: false,
                                },
                                Vec::new(),
                            )
                        }
                        Err(e) => (
                            ToolOutput {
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
                        content:
                            "Error: subagent tool is unavailable without an active provider context"
                                .into(),
                        images: Vec::new(),
                        is_error: true,
                    },
                    Vec::new(),
                ),
            },
            GateDecision::Allow => {
                let mut ctx = ExclusiveToolContext {
                    call_id: &item.tc.id,
                    cwd: &self.cwd,
                    views: &self.views,
                    undo: &self.undo,
                    gate: &mut self.gate,
                    session: &mut self.session,
                    cancel_rx,
                    events: Some(event_tx),
                };
                let started = Instant::now();
                let result = execute_exclusive_tool(&item.tc.name, &args, &mut ctx).await;
                emit_timing(event_tx, "tool_body", Some(&item.tc.id), started);
                result
            }
            GateDecision::Block { reason } => (blocked_tool_output(&reason), Vec::new()),
        };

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
        if !reviewing && self.gate.reviewing {
            timed(event_tx, "persistence", Some(&item.tc.id), || {
                self.persist_review()
            })?;
        }
        let _ = event_tx.send(AgentEvent::GapStatus(self.gap_status_label().into()));
        emit_tool_end(event_tx, &item.tc, &out);
        if item.tc.name == "schedule" && !out.is_error {
            let _ = event_tx.send(AgentEvent::Alarms(self.alarms()));
        }
        if item.tc.name == "update_plan" && !out.is_error {
            let _ = event_tx.send(AgentEvent::Plan(self.session.latest_plan()));
        }
        Ok((
            ChatMessage::Tool {
                tool_call_id: item.tc.id,
                tool_name: item.tc.name,
                content: out.content,
                is_error: out.is_error,
                images: out.images,
            },
            verify_failed,
        ))
    }
}

pub(super) fn abort_early_tasks(tasks: HashMap<String, EarlyTask>) {
    for (_, task) in tasks {
        let _ = task.cancel_tx.send(true);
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
        id: item.tc.id.clone(),
        name: item.tc.name.clone(),
        is_error: true,
        output: skip_msg.clone(),
        output_preview: skip_msg.clone(),
    });
    ChatMessage::Tool {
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
            tc("4", "write", r#"{"path":"a.rs","content":"x"}"#),
            tc("5", "edit", r#"{"path":"b.rs","edits":[]}"#),
            tc("6", "edit", r#"{"path":"a.rs","edits":[]}"#), // conflicts with #4 -> new wave
            tc("7", "bash", r#"{"command":"echo 1"}"#),
            tc("8", "bash", r#"{"command":"echo 2"}"#),
            tc("9", "gap_review", r#"{}"#),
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
        let (aborted, _) = rt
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
        assert!(!aborted);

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
        assert_eq!(result.unwrap(), (false, false));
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
        let cwd = Path::new("/tmp");
        assert_eq!(
            classify_call("subagent", &serde_json::json!({"action": "wait"}), cwd).0,
            WaveKind::Exclusive
        );
        assert_eq!(
            classify_call(
                "subagent",
                &serde_json::json!({"verify": {"command": "cargo test"}}),
                cwd
            )
            .0,
            WaveKind::Exclusive
        );
        assert_eq!(
            classify_call(
                "subagent",
                &serde_json::json!({"action": "run", "tasks": []}),
                cwd
            )
            .0,
            WaveKind::Exec
        );
        assert_eq!(
            classify_call(
                "subagent",
                &serde_json::json!({"action": "start", "verify": {"command": "cargo test"}}),
                cwd
            )
            .0,
            WaveKind::Exec
        );
    }

    #[tokio::test]
    async fn auto_verify_enforces_live_review_and_budget_before_execution() {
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

        // 1. Blocked during review before running shell.
        rt.gate.reviewing = true;
        let mut budget = TurnBudget::load(&rt.session, None)
            .unwrap()
            .with_max_calls(Some(1));
        let (v_review, err_review) = rt
            .run_authorized_auto_verify(&recipe, &mut budget, &mut cancel_rx)
            .await
            .unwrap();
        assert!(!err_review);
        assert_eq!(v_review["skipped"], true);
        assert!(!sentinel.exists(), "auto-verify must not run during review");
        assert_eq!(budget.calls, 0);

        // 2. Blocked when budget already exhausted before running shell.
        rt.gate.reviewing = false;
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

        // 3. With 1 call left, first auto-verify runs & persists budget, second is skipped.
        budget.calls = 0;
        let (v_first, err_first) = rt
            .run_authorized_auto_verify(&recipe, &mut budget, &mut cancel_rx)
            .await
            .unwrap();
        assert!(!err_first);
        assert_eq!(v_first["passed"], true);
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
        let live_snap = rt.gate.tracker.snapshot(&ws, None, None);
        assert!(
            live_snap
                .modified_via_tools
                .iter()
                .any(|p| p.ends_with("core.py"))
        );
        assert!(
            live_snap.checks.iter().any(|c| c.cmd == recipe.command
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
        let restored_snap = restored.snapshot(&ws, None, None);
        assert!(
            restored_snap
                .modified_via_tools
                .iter()
                .any(|p| p.ends_with("core.py"))
        );
        assert!(
            restored_snap.checks.iter().any(|c| c.cmd == recipe.command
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

        let snap = rt.gate.tracker.snapshot(&ws, None, None);
        assert!(
            snap.checks.iter().any(|c| c.cmd == recipe.command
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

        // Two writes to the same file split into sequential waves; steering after the
        // first call must skip the second and persist both tool results in order.
        let calls = vec![
            ToolCall {
                id: "call_1".into(),
                name: "write".into(),
                arguments: serde_json::json!({ "path": "out.txt", "content": "first\n" })
                    .to_string(),
            },
            ToolCall {
                id: "call_2".into(),
                name: "write".into(),
                arguments: serde_json::json!({ "path": "out.txt", "content": "second\n" })
                    .to_string(),
            },
        ];

        let turn = Turn::new("test".into());
        let mut budget = TurnBudget::load(&rt.session, None).unwrap();
        let (event_tx, _event_rx) = mpsc::unbounded_channel();
        let (_cancel_tx, mut cancel_rx) = watch::channel(false);
        let mut checks = 0usize;
        let (aborted, _had_error) = rt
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

        assert!(!aborted);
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
}
