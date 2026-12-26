#[path = "runner_commands.rs"]
mod commands;
#[path = "runner_recovery.rs"]
mod recovery;

#[cfg(test)]
use recovery::dangling_tool_calls;
pub use recovery::{Recovery, UserMessage, classify_user_message};
use recovery::{close_dangling_tool_calls, compact_preview, settle_interrupted_calls};

use crate::agent::channels::ChannelHub;
use crate::agent::context::{
    ContextPruner, MAX_REDUCTION_LEVEL, auto_compact_enabled, auto_compact_override_tokens,
    calibrate_context_tokens, compute_auto_compact_threshold, estimate_messages_tokens,
    estimate_request_tokens, is_context_error, recovery_context_at_level, recovery_user_char_limit,
};
use crate::agent::context_broker::ContextBroker;
use crate::agent::edit::FileViewTracker;
use crate::agent::jobs;
use crate::agent::plan::PlanState;
use crate::agent::schedule::{self, Alarm, UserCancels, Wake};
use crate::agent::session::{RunStatus, SessionPayload, SessionStore};
use crate::agent::shell::{cancelled, truncate_middle};
use crate::agent::telemetry::TelemetryHub;
use crate::agent::tools::{ToolOutput, builtin_tool_specs};
use crate::agent::undo::FileUndoStack;
use crate::gap::gate::{GapGate, GateDecision};
use crate::gap::prompt::{
    GapState, build_system_prompt, load_user_preferences, refresh_environment,
};
use crate::provider::ProviderClient;
use crate::provider::types::{
    ChatMessage, ChatRequest, ImageAttachment, ProviderKind, StreamEvent, ToolCall, ToolChoice,
    ToolSpec, Usage,
};
use anyhow::Result;
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;
use tokio::sync::{mpsc, watch};

const COMPACT_SYSTEM_PROMPT: &str = "You are a precise session compactor. Produce a concise, factual continuation summary in Markdown (target under 4,000 characters) with these sections:\n## Key Decisions\n## Critical Context\n## Progress & Next Steps\nKeep only enduring constraints and architectural decisions in Key Decisions; keep only current active file paths, exact identifiers, and unresolved errors in Critical Context; drop superseded state, completed transient steps, and long file dumps (verbatim outputs stay recoverable via history_ref). Consolidate and deduplicate any prior summaries into a single concise set. Never invent facts. Close all Markdown code fences.";
const RECOVERY_NOTICE: &str = "[Harness recovery] Continue the interrupted request above from the saved state. Do not repeat completed actions. Verify unknown side effects first. Check bg_task list for existing work.";
const OUTCOME_UNKNOWN: &str = "Interrupted: outcome unknown. Inspect state before any retry.";
const CUT_BY_USER: &str = "[Reply stopped here by the user]";
/// Marks session messages that are context, not something the user asked.
const USER_SHELL: &str = "[The user ran a shell command]";
pub(super) const ORIGINAL_REQUEST: &str = "\nOriginal request: ";
const KEEP_RECENT_MESSAGES: usize = 6;
/// Minimum new messages required after a compaction before auto-compaction may
/// fire again; prevents back-to-back compaction thrashing when a large recent
/// tool output stays inside `KEEP_RECENT_MESSAGES`.
const AUTO_COMPACT_COOLDOWN_MESSAGES: usize = 6;
// A low trigger can be smaller than the fixed prompt plus the retained tail.
// Require fresh content before paying for another summary while there is room.
const AUTO_COMPACT_MIN_GROWTH: usize = 1024;
const MAX_EARLIER_REQUESTS: usize = 5;
/// A pasted request larger than this is re-sent with its middle removed.
const MAX_PINNED_REQUEST_CHARS: usize = 24_000;

#[cfg(windows)]
const HOST_OS: &str = "Windows";
#[cfg(target_os = "macos")]
const HOST_OS: &str = "macOS";
#[cfg(not(any(windows, target_os = "macos")))]
const HOST_OS: &str = "Linux";

const BATCH_EDIT_GUIDANCE: &str = "Batch independent reads, searches, and read-only shell checks in the same turn—the runtime executes them concurrently. Batch known changes to each file in one `edit` call, and batch independent multi-file edits/writes in the same turn. For >=2 large independent modules or tests with clear interfaces, prefer concurrent `subagent` workers (`worktree=true, auto_merge=true`).";

const BASE_SYSTEM_PROMPT: &str = concat!(
    "Prefer native `glob`, `grep`, and `read` (including `mode='outline'`) for file inspection. ",
    "Check `<environment>` for workspace layout, local skills (read a matching skill's `SKILL.md` before using it), ",
    "and host CLIs. `<channels>` contains live workspace and task status."
);

const EXPLORE_SUBAGENT_PROMPT: &str = "You are a read-only exploration subagent inside gap-harness. Report findings concisely with relevant paths and line numbers.";

const WORKER_SUBAGENT_PROMPT: &str = "You are a worker subagent inside gap-harness. Use <parent_request> as requirements for your assignment only. Preserve exact interfaces and examples. If requirements are missing or conflict, flag the gap instead of guessing.";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SubagentMode {
    #[default]
    Root,
    Explore,
    Worker,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum EffortAuthority {
    #[default]
    Adaptive,
    UserPinned,
}

#[derive(Debug, Clone)]
pub enum AgentEvent {
    TextDelta(String),
    ThinkingDelta(String),
    /// This step's model output is now part of the session, not a provisional stream.
    StepCommitted,
    ToolCallStart {
        id: String,
        name: String,
        args: Value,
        args_preview: String,
    },
    /// Output of a command that is still running. Replaces the previous one.
    ToolProgress {
        id: String,
        tail: String,
    },
    ToolCallEnd {
        id: String,
        name: String,
        is_error: bool,
        /// What the model received.
        output: String,
        output_preview: String,
    },
    ExecutionTiming {
        phase: &'static str,
        tool_id: Option<String>,
        elapsed_us: u64,
    },
    Usage {
        usage: Usage,
        est_context_tokens: usize,
        pruned_count: usize,
    },
    /// Spent on a summary, successful or not. Says nothing about the context.
    CompactionUsage(Usage),
    /// What is still to ring, after a change.
    Alarms(Vec<Alarm>),
    /// Latest working plan after an `update_plan` call or rollback.
    Plan(Option<PlanState>),
    GapStatus(String),
    Steered(String),
    Retry(String),
    Telemetry(Value),
    TurnDone {
        status: RunStatus,
    },
    Error(String),
}

/// Ends at provider completion or when the request is dropped (e.g. on
/// cancellation or steering). Buffered events may still need to be drained.
struct ModelWait<'a> {
    started: Instant,
    first_event_us: Option<u64>,
    events: &'a mpsc::UnboundedSender<AgentEvent>,
}

impl ModelWait<'_> {
    fn mark_first_event(&mut self) {
        if self.first_event_us.is_none() {
            let ttft_us = self.started.elapsed().as_micros().min(u64::MAX as u128) as u64;
            self.first_event_us = Some(ttft_us);
            let _ = self.events.send(AgentEvent::ExecutionTiming {
                phase: "model_ttft",
                tool_id: None,
                elapsed_us: ttft_us,
            });
        }
    }
}

impl Drop for ModelWait<'_> {
    fn drop(&mut self) {
        let total_us = self.started.elapsed().as_micros().min(u64::MAX as u128) as u64;
        if let Some(ttft_us) = self.first_event_us {
            let _ = self.events.send(AgentEvent::ExecutionTiming {
                phase: "model_stream",
                tool_id: None,
                elapsed_us: total_us.saturating_sub(ttft_us),
            });
        }
        let _ = self.events.send(AgentEvent::ExecutionTiming {
            phase: "model_wait",
            tool_id: None,
            elapsed_us: total_us,
        });
    }
}

pub struct AgentRuntime {
    pub cwd: PathBuf,
    pub model: String,
    pub context_window: usize,
    pub compaction_model: Option<String>,
    pub subagent_model: Option<String>,
    pub worker_model: Option<String>,
    pub fast_model: Option<String>,
    pub reasoning_effort: Option<String>,
    pub(crate) escalation_effort: Option<String>,
    pub(crate) effort_authority: EffortAuthority,
    pub(crate) subagent_mode: SubagentMode,
    pub(crate) subagent_depth: u8,
    max_tool_calls_override: Option<u64>,
    pub goal: Option<GapState>,
    pub env_context: String,
    child_prompt: Option<String>,
    pub user_prefs: Option<String>,
    pub gate: GapGate,
    pub session: SessionStore,
    pub pruner: ContextPruner,
    pub views: Arc<Mutex<FileViewTracker>>,
    pub undo: Arc<Mutex<FileUndoStack>>,
    pub channels: ChannelHub,
    pub context_broker: ContextBroker,
    pub telemetry: TelemetryHub,
    pub(crate) actor_name: String,
    /// Set before cancelling to mean "the process must stop", not "the user
    /// changed their mind". Such a run stays recoverable.
    pub shutdown: Arc<AtomicBool>,
    pub alarm_cancels: UserCancels,
    /// Handed out by `take_alarm`, recorded once its turn begins.
    ringing: Option<Wake>,
    last_observed_ctx: Option<(usize, usize)>,
    /// Images for the next user request.
    pub attachments: Vec<ImageAttachment>,
    /// Of the latest compaction, until it is reported.
    pub(super) compaction_usage: Usage,
    resume_entry: Option<usize>,
    compact_backoff: Backoff,
    log_was_torn: bool,
}

/// Skips a doubling number of steps after each consecutive failure, so a broken
/// summarizer does not cost a full round of retries before every model call.
#[derive(Debug, Default)]
struct Backoff {
    failures: u32,
    skip: u32,
}

impl Backoff {
    fn ready(&mut self) -> bool {
        let ready = self.skip == 0;
        self.skip = self.skip.saturating_sub(1);
        ready
    }

    fn failed(&mut self) {
        self.skip = 4 << self.failures.min(3);
        self.failures += 1;
    }
}

/// What the model needs to be told on the way, none of which is a user message.
struct Turn {
    request: String,
    /// What the user asked before interrupting with `request`. It is the same
    /// piece of work, so it must not be lost to a summary either.
    earlier: Vec<String>,
    recovery: Option<String>,
    correction: Option<String>,
    context_note: Option<String>,
    corrections: u64,
    reduction_level: u8,
}

impl Turn {
    // Snapshot only this run's user text. Keep the original task and latest
    // steering visible even when intervening requests exceed the budget.
    fn delegation_request(&self) -> String {
        let requests = self
            .earlier
            .iter()
            .chain([&self.request])
            .map(String::as_str)
            .collect::<Vec<_>>()
            .join("\n\n[Later user instruction]\n");
        truncate_middle(&requests, MAX_PINNED_REQUEST_CHARS)
    }

    fn new(request: String) -> Self {
        Self {
            request,
            earlier: Vec::new(),
            recovery: None,
            correction: None,
            context_note: None,
            corrections: 0,
            reduction_level: 0,
        }
    }
}

enum StepEnd {
    Finished,
    Aborted,
    Steered(String),
    Failed(anyhow::Error),
}

#[derive(Default)]
struct StepOutput {
    text: String,
    thinking: String,
    tool_calls: Vec<ToolCall>,
    stop_reason: Option<String>,
}

type SteerRx = Option<mpsc::UnboundedReceiver<String>>;

impl AgentRuntime {
    pub fn new(cwd: PathBuf, model: String, goal: Option<GapState>) -> Result<Self> {
        let cwd = super::canonical_cwd(&cwd)?;
        let session = SessionStore::create_new(&cwd)?;
        Self::assemble(cwd, model, session, goal)
    }

    pub fn resume_latest(
        cwd: PathBuf,
        model: String,
        goal_override: Option<GapState>,
    ) -> Result<(Self, bool)> {
        let cwd = super::canonical_cwd(&cwd)?;
        let Some(session) = SessionStore::latest_for_cwd(&cwd)? else {
            return Ok((Self::new(cwd, model, goal_override)?, false));
        };
        Ok((Self::assemble(cwd, model, session, goal_override)?, true))
    }

    pub fn open_session(
        cwd: PathBuf,
        model: String,
        session_id: &str,
        goal_override: Option<GapState>,
    ) -> Result<Self> {
        let session = SessionStore::open_by_id(&cwd, session_id)?;
        let cwd = super::canonical_cwd(&session.workspace(&cwd)?)?;
        Self::assemble(cwd, model, session, goal_override)
    }

    pub fn open_session_at(
        cwd: PathBuf,
        model: String,
        path: PathBuf,
        goal_override: Option<GapState>,
    ) -> Result<Self> {
        let session = SessionStore::open_at(path)?;
        let cwd = super::canonical_cwd(&session.workspace(&cwd)?)?;
        Self::assemble(cwd, model, session, goal_override)
    }

    /// The only place a runtime is built. A given goal is recorded, otherwise
    /// the one saved in the session applies.
    fn assemble(
        cwd: PathBuf,
        model: String,
        session: SessionStore,
        goal_override: Option<GapState>,
    ) -> Result<Self> {
        Self::build(cwd, model, session, goal_override)
    }

    #[cfg(test)]
    pub(super) fn assemble_isolated(
        cwd: PathBuf,
        model: String,
        session: SessionStore,
    ) -> Result<Self> {
        Self::build(cwd, model, session, None)
    }

    /// Construct a lightweight in-process child runtime (zero env re-probing,
    /// zero login-shell overhead, isolated session & file views).
    pub(crate) fn new_subagent(
        cwd: PathBuf,
        model: String,
        session: SessionStore,
        mode: SubagentMode,
        depth: u8,
        env_context: String,
        max_calls: u64,
    ) -> Result<Self> {
        let channels = ChannelHub::new();
        let telemetry = channels.telemetry().clone();
        let instructions = match mode {
            SubagentMode::Explore => EXPLORE_SUBAGENT_PROMPT,
            SubagentMode::Worker => &format!("{WORKER_SUBAGENT_PROMPT} {BATCH_EDIT_GUIDANCE}"),
            SubagentMode::Root => anyhow::bail!("Root cannot be a subagent"),
        };
        // Freeze the initial workspace description before the child can edit it.
        let mut prompt = format!("{instructions}\n\nWorking directory: {}", cwd.display());
        if let Some(ws) = crate::gap::prompt::list_workspace_snapshot(&cwd) {
            prompt.push('\n');
            prompt.push_str(&ws);
        }
        let mut rt = Self {
            child_prompt: Some(prompt),
            goal: None,
            env_context,
            user_prefs: None,
            cwd,
            model,
            context_window: ProviderKind::CodeBuddy.default_context_window(),
            compaction_model: None,
            subagent_model: None,
            worker_model: None,
            fast_model: None,
            reasoning_effort: None,
            escalation_effort: None,
            effort_authority: EffortAuthority::Adaptive,
            subagent_mode: mode,
            subagent_depth: depth,
            max_tool_calls_override: Some(max_calls),
            gate: GapGate::from_env(),
            session,
            pruner: ContextPruner::default(),
            views: Arc::new(Mutex::new(FileViewTracker::default())),
            undo: Arc::new(Mutex::new(FileUndoStack::default())),
            channels,
            context_broker: ContextBroker::new(),
            telemetry,
            actor_name: "subagent".into(),
            shutdown: Arc::default(),
            alarm_cancels: UserCancels::default(),
            ringing: None,
            last_observed_ctx: None,
            attachments: Vec::new(),
            compaction_usage: Usage::default(),
            resume_entry: None,
            compact_backoff: Backoff::default(),
            log_was_torn: false,
        };
        if mode == SubagentMode::Explore {
            rt.gate.armed = false;
            rt.gate.enable_evidence = false;
        }
        Ok(rt)
    }

    pub(crate) fn active_tool_specs(&self) -> Vec<ToolSpec> {
        let mut specs = builtin_tool_specs();
        match self.subagent_mode {
            SubagentMode::Root => specs,
            SubagentMode::Explore => {
                specs.retain(|t| {
                    matches!(t.name.as_str(), "read" | "glob" | "grep" | "history_ref")
                });
                specs
            }
            SubagentMode::Worker => {
                specs.retain(|t| {
                    !matches!(
                        t.name.as_str(),
                        "subagent" | "schedule" | "update_plan" | "gap_review"
                    )
                });
                specs
            }
        }
    }

    pub(crate) fn is_tool_allowed(&self, name: &str) -> bool {
        match self.subagent_mode {
            SubagentMode::Root => true,
            SubagentMode::Explore => matches!(name, "read" | "glob" | "grep" | "history_ref"),
            SubagentMode::Worker => {
                !matches!(name, "subagent" | "schedule" | "update_plan" | "gap_review")
            }
        }
    }

    fn build(
        cwd: PathBuf,
        model: String,
        mut session: SessionStore,
        goal_override: Option<GapState>,
    ) -> Result<Self> {
        if goal_override.is_some() {
            session.append(SessionPayload::GapState {
                state: goal_override.clone(),
            })?;
        }
        let channels = ChannelHub::new();
        let telemetry = channels.telemetry().clone();
        Ok(Self {
            goal: goal_override.or_else(|| session.latest_gap_state()),
            // Both fresh and resumed turns probe immediately before the first request.
            env_context: String::new(),
            child_prompt: None,
            user_prefs: load_user_preferences(),
            cwd,
            model,
            context_window: ProviderKind::CodeBuddy.default_context_window(),
            compaction_model: None,
            subagent_model: None,
            worker_model: None,
            fast_model: None,
            reasoning_effort: None,
            escalation_effort: None,
            effort_authority: EffortAuthority::Adaptive,
            subagent_mode: SubagentMode::Root,
            subagent_depth: 0,
            max_tool_calls_override: None,
            gate: GapGate::from_env(),
            session,
            pruner: ContextPruner::default(),
            views: Arc::new(Mutex::new(FileViewTracker::default())),
            undo: Arc::new(Mutex::new(FileUndoStack::default())),
            channels,
            context_broker: ContextBroker::new(),
            telemetry,
            actor_name: "root".into(),
            shutdown: Arc::default(),
            alarm_cancels: UserCancels::default(),
            ringing: None,
            last_observed_ctx: None,
            attachments: Vec::new(),
            compaction_usage: Usage::default(),
            resume_entry: None,
            compact_backoff: Backoff::default(),
            log_was_torn: false,
        })
    }

    fn system_prompt(&self) -> String {
        if let Some(prompt) = &self.child_prompt {
            return prompt.clone();
        }
        let mut base = format!(
            "You are a concise, high-agency assistant running inside gap-harness on the user's local {HOST_OS} machine. You have direct local filesystem, shell, background-job, and in-process subagent capabilities. {BATCH_EDIT_GUIDANCE} {BASE_SYSTEM_PROMPT}\n\n{}",
            self.env_context
        );
        if let Some(ref prefs) = self.user_prefs {
            base.push_str("\n\n");
            base.push_str(prefs);
        }
        build_system_prompt(&base, self.goal.as_ref())
    }

    pub async fn run_turn(
        &mut self,
        provider: &ProviderClient,
        user_input: String,
        event_tx: mpsc::UnboundedSender<AgentEvent>,
        cancel_rx: watch::Receiver<bool>,
    ) -> Result<RunStatus> {
        self.run_turn_with_steer(provider, user_input, event_tx, cancel_rx, None)
            .await
    }

    pub async fn run_turn_with_steer(
        &mut self,
        provider: &ProviderClient,
        user_input: String,
        event_tx: mpsc::UnboundedSender<AgentEvent>,
        cancel_rx: watch::Receiver<bool>,
        steer_rx: Option<mpsc::UnboundedReceiver<String>>,
    ) -> Result<RunStatus> {
        if self.resume_entry.is_none() {
            self.session.turn_id = uuid::Uuid::new_v4();
        }
        if self.subagent_mode == SubagentMode::Root {
            self.telemetry.reset_turn();
        }
        let result = self
            .drive_turn(provider, user_input, event_tx.clone(), cancel_rx, steer_rx)
            .await;
        let status = match &result {
            Ok(status) => *status,
            Err(e) if crate::provider::retryable(e) => RunStatus::Interrupted,
            Err(_) => RunStatus::Failed,
        };
        if status == RunStatus::Cancelled {
            self.channels.cancel_all_workers();
            if let Err(err) = std::fs::write(super::cancel_chain::scope(&self.session), []) {
                let _ = event_tx.send(AgentEvent::Error(format!(
                    "Could not cancel linked jobs: {err}"
                )));
            }
        } else {
            self.channels.clear_idle_workers();
        }
        self.gate.settle(status != RunStatus::Completed);
        let _ = event_tx.send(AgentEvent::GapStatus(self.gap_status_label().into()));
        match self.alarm_cancels.apply(&mut self.session) {
            Ok(true) => {
                let _ = event_tx.send(AgentEvent::Alarms(self.alarms()));
            }
            Ok(false) => {}
            Err(err) => {
                let _ = event_tx.send(AgentEvent::Error(format!(
                    "Could not save alarm cancellation: {err}"
                )));
            }
        }
        let run_error = matches!(status, RunStatus::Interrupted | RunStatus::Failed)
            .then(|| result.as_ref().err().map(ToString::to_string))
            .flatten();
        let saved = self.record_run_with_error(provider.kind(), status, run_error);
        if let Some(err) = result.as_ref().err().or(saved.as_ref().err()) {
            let _ = event_tx.send(AgentEvent::Error(err.to_string()));
        }
        if self.subagent_mode == SubagentMode::Root
            && let Some(summary) = self.telemetry.summary_json()
        {
            let _ = event_tx.send(AgentEvent::Telemetry(summary));
        }
        let _ = event_tx.send(AgentEvent::TurnDone {
            status: if saved.is_err() {
                RunStatus::Failed
            } else {
                status
            },
        });
        saved?;
        result
    }

    async fn drive_turn(
        &mut self,
        provider: &ProviderClient,
        user_input: String,
        event_tx: mpsc::UnboundedSender<AgentEvent>,
        mut cancel_rx: watch::Receiver<bool>,
        mut steer_rx: SteerRx,
    ) -> Result<RunStatus> {
        settle_interrupted_calls(
            &mut self.session,
            "Previous turn interrupted; tool outcome unknown.",
        )?;
        let mut budget = self.reload_turn_budget(self.resume_entry)?;
        let mut turn = if let Some(index) = self.resume_entry.take() {
            if self.subagent_mode == SubagentMode::Root {
                refresh_environment(&mut self.env_context, &self.cwd);
            }
            let mut turn = Turn::new(user_input);
            turn.earlier = self.earlier_requests(index);
            turn.recovery = Some(self.resume_request(index));
            let _ = event_tx.send(AgentEvent::GapStatus(self.gap_status_label().into()));
            turn
        } else {
            self.begin_user_request(user_input, &event_tx, false)?
        };

        self.record_run(provider.kind(), RunStatus::Running)?;
        let tools = self.active_tool_specs();
        let mut aborted = false;
        // Whether the last answer was a forced report rather than a free choice.
        let mut cut_short = false;
        let mut step_index: usize = 0;
        let mut last_wave_had_error = false;
        let mut just_reviewed = false;
        let adaptive_effort = !matches!(
            std::env::var("GAP_ADAPTIVE_EFFORT").ok().as_deref(),
            Some("0" | "false" | "off" | "no")
        );

        'turn: loop {
            if *cancel_rx.borrow() {
                aborted = true;
                break;
            }

            if budget.requests_exhausted() {
                let _ = event_tx.send(AgentEvent::Error("Turn request limit reached".into()));
                return Ok(RunStatus::BudgetExhausted);
            }
            // Only between complete tool batches: never break assistant/tool pairing.
            if let Ok(records) = jobs::list(&jobs::root(&self.session))
                && let Some(content) = jobs::pending(&self.session, &records)
            {
                self.session.append(SessionPayload::Message {
                    message: ChatMessage::user(content),
                })?;
            }
            if self.alarm_cancels.apply(&mut self.session)? {
                let _ = event_tx.send(AgentEvent::Alarms(self.alarms()));
            }
            // With the tool budget spent it could only be read, not acted on.
            // It then rings as a turn of its own.
            if !self.gate.warned
                && !budget.spent()
                && let Some(wake) = schedule::wake(&self.session.entries, chrono::Utc::now())
            {
                let mut records = wake.receipts;
                records.push(SessionPayload::Message {
                    message: ChatMessage::user(wake.note),
                });
                self.session.append_all(records)?;
                let _ = event_tx.send(AgentEvent::Alarms(self.alarms()));
            }
            crate::gap::prompt::refresh_date(&mut self.env_context);
            let system_prompt = self.system_prompt();
            let Some((mut messages, est_ctx)) = self
                .prepare_context(
                    provider,
                    &system_prompt,
                    &tools,
                    &mut turn,
                    &event_tx,
                    &mut cancel_rx,
                )
                .await
            else {
                aborted = true;
                break;
            };
            let turn_cap_hit = budget.spent();
            let review_exhausted = self.gate.reviewing && self.gate.warned;
            let final_only = review_exhausted || turn_cap_hit;
            cut_short = final_only;
            // Keep system_prompt and tools unchanged so prompt caches stay warm
            // and tool-call parsers stay active; forbid tool use via tool_choice
            // and a transient tail instruction.
            if review_exhausted {
                messages.push(ChatMessage::user(
                    "[Harness] Review tool budget exhausted. No more tools are available. Give a final report with remaining uncertainty without calling any tools.",
                ));
            } else if turn_cap_hit {
                messages.push(ChatMessage::user(
                    "[Harness] Turn tool or time limit reached. No more tools are available. Give a final report with remaining uncertainty without calling any tools.",
                ));
            }
            // Commit the exact frame with the reply, not while preparing a retry.
            let ingress = if self.subagent_mode == SubagentMode::Root {
                let evidence_line =
                    if self.gate.armed && self.gate.enable_evidence && !self.gate.reviewing {
                        self.gate.tracker.live_status_line()
                    } else {
                        None
                    };
                let runtime_line = active_runtime_line(&self.session);
                let runtime_status = match &runtime_line {
                    Some(Some(line)) => {
                        crate::agent::channels::RuntimeStatus::Active(line.as_str())
                    }
                    Some(None) => crate::agent::channels::RuntimeStatus::Empty,
                    None => crate::agent::channels::RuntimeStatus::Unknown,
                };
                self.channels
                    .build_ingress_frame(evidence_line.as_deref(), runtime_status)
                    .map(|content| ChatMessage::Harness { content })
            } else {
                None
            };
            let mut est_ctx = est_ctx;
            if let Some(frame) = &ingress {
                est_ctx += estimate_messages_tokens(std::slice::from_ref(frame));
                messages.push(frame.clone());
            }

            // Two-Tier Adaptive Reasoning Effort (Reflex vs Deep) across Root & Worker:
            // - Explicit `/effort off` (`Some("off"|"none")`) is strictly preserved on all steps.
            // - Root: Turn 1, error escalation, and post-`gap_review` keep the user's configured
            //   effort (or unset `None` = server default depth); clean intermediate steps drop to
            //   `low` whenever `(provider, model)` supports default adaptive `low`.
            // - Worker (Adaptive): clean steps run at `low` whenever supported, escalating to
            //   `escalation_effort` (explicit parent effort or `None` = server default) on error;
            //   `UserPinned` (`GAP_SUBAGENT_EFFORT`) stays fixed across all steps.
            let explicitly_off = self
                .reasoning_effort
                .as_deref()
                .is_some_and(|e| matches!(e.trim().to_ascii_lowercase().as_str(), "off" | "none"));
            let can_drop_to_low = !explicitly_off
                && crate::model_default::supports_default_adaptive_low(
                    provider.kind(),
                    &self.model,
                );
            let has_error = last_wave_had_error || self.gate.tracker.has_unresolved_failures();
            let deep_tier = step_index == 0 || has_error || just_reviewed;
            just_reviewed = false;
            let step_effort = match self.subagent_mode {
                SubagentMode::Root => {
                    if adaptive_effort && !deep_tier && can_drop_to_low {
                        match self.reasoning_effort.as_deref().map(str::trim) {
                            None | Some("") => Some("low".into()),
                            Some(eff) if !matches!(eff, "low" | "minimal") => Some("low".into()),
                            _ => self.reasoning_effort.clone(),
                        }
                    } else {
                        self.reasoning_effort.clone()
                    }
                }
                SubagentMode::Worker => {
                    if !adaptive_effort || self.effort_authority == EffortAuthority::UserPinned {
                        self.reasoning_effort.clone()
                    } else if has_error {
                        self.escalation_effort.clone()
                    } else if step_index > 0 && can_drop_to_low {
                        match self.reasoning_effort.as_deref().map(str::trim) {
                            None | Some("") => Some("low".into()),
                            Some(eff) if !matches!(eff, "low" | "minimal") => Some("low".into()),
                            _ => self.reasoning_effort.clone(),
                        }
                    } else {
                        self.reasoning_effort.clone()
                    }
                }
                SubagentMode::Explore => self.reasoning_effort.clone(),
            };
            step_index = step_index.saturating_add(1);

            let req = ChatRequest {
                session_id: self.session.session_id.clone(),
                model: self.model.clone(),
                system_prompt,
                messages,
                tools: tools.clone(),
                tool_choice: if final_only {
                    ToolChoice::None
                } else {
                    ToolChoice::Auto
                },
                max_tokens: None,
                reasoning_effort: step_effort,
            };

            budget.final_only = final_only;
            budget.requests = budget.requests.saturating_add(1);
            let budget_started = Instant::now();
            let budget_saved = budget.save(&mut self.session);
            let _ = event_tx.send(AgentEvent::ExecutionTiming {
                phase: "persistence",
                tool_id: None,
                elapsed_us: budget_started.elapsed().as_micros() as u64,
            });
            budget_saved?;
            let allow_early = !final_only && !self.gate.reviewing && !budget.spent();
            let (output, end, early_tasks) = self
                .stream_step(
                    provider,
                    &turn,
                    req,
                    est_ctx,
                    allow_early,
                    &event_tx,
                    &mut cancel_rx,
                    &mut steer_rx,
                )
                .await;
            match end {
                StepEnd::Finished => {}
                StepEnd::Aborted => {
                    dispatch::abort_early_tasks(early_tasks);
                    // Keep the partial answer on explicit stop. A shutdown is
                    // different: the recovered run starts the step over.
                    if !output.text.trim().is_empty() && !self.shutdown.load(Ordering::Relaxed) {
                        self.session.append(SessionPayload::Message {
                            message: ChatMessage::Assistant {
                                content: format!("{}\n\n{CUT_BY_USER}", output.text.trim_end()),
                                thinking: String::new(),
                                tool_calls: Vec::new(),
                            },
                        })?;
                        let _ = event_tx.send(AgentEvent::StepCommitted);
                    }
                    aborted = true;
                    break;
                }
                StepEnd::Steered(next_msg) => {
                    dispatch::abort_early_tasks(early_tasks);
                    if !output.text.is_empty() || !output.thinking.is_empty() {
                        self.session.append(SessionPayload::Message {
                            message: ChatMessage::Assistant {
                                content: output.text,
                                thinking: output.thinking,
                                tool_calls: Vec::new(),
                            },
                        })?;
                    }
                    budget = self.reload_turn_budget(None)?;
                    turn = self.begin_user_request(next_msg, &event_tx, true)?;
                    step_index = 0;
                    last_wave_had_error = false;
                    continue;
                }
                StepEnd::Failed(err) => {
                    dispatch::abort_early_tasks(early_tasks);
                    let note = next_attempt(&err, &mut turn).ok_or(err)?;
                    let _ = event_tx.send(AgentEvent::Retry(note));
                    continue;
                }
            }

            turn.reduction_level = 0;
            turn.recovery = None;
            turn.correction = None;
            turn.context_note = None;
            turn.corrections = 0;
            if final_only
                && (!output.tool_calls.is_empty() || looks_like_raw_tool_call(&output.text))
            {
                dispatch::abort_early_tasks(early_tasks);
                let spent = if review_exhausted {
                    "Review budget exhausted"
                } else {
                    "Turn tool or time limit reached"
                };
                let _ = event_tx.send(AgentEvent::Error(format!("{spent}. The model attempted another tool call instead of returning a final answer.")));
                return Ok(RunStatus::BudgetExhausted);
            }
            if output.stop_reason.is_none() {
                dispatch::abort_early_tasks(early_tasks);
                anyhow::bail!("Missing response completion");
            }
            self.gate.last_stop = output.stop_reason;

            let mut batch = Vec::with_capacity(2);
            let has_ingress = ingress.is_some();
            if let Some(message) = ingress {
                batch.push(SessionPayload::Message { message });
            }
            batch.push(SessionPayload::Message {
                message: ChatMessage::Assistant {
                    content: output.text,
                    thinking: output.thinking,
                    tool_calls: output.tool_calls.clone(),
                },
            });
            let started = Instant::now();
            let saved = self.session.append_all(batch);
            let _ = event_tx.send(AgentEvent::ExecutionTiming {
                phase: "persistence",
                tool_id: None,
                elapsed_us: started.elapsed().as_micros() as u64,
            });
            saved?;
            if has_ingress {
                self.channels.commit_ingress_frame();
            }
            let _ = event_tx.send(AgentEvent::StepCommitted);

            if output.tool_calls.is_empty() {
                dispatch::abort_early_tasks(early_tasks);
                if let Some(next_msg) = try_recv_steer(&mut steer_rx) {
                    budget = self.reload_turn_budget(None)?;
                    turn = self.begin_user_request(next_msg, &event_tx, true)?;
                    step_index = 0;
                    last_wave_had_error = false;
                    continue;
                }
                // Reactive 0-Token Event Wakeup: if async workers are still running or
                // finished-but-uncollected, sleep with 0 LLM tokens until the next worker
                // completes (auto-merging and waking the loop) or the user steers/cancels.
                if self.subagent_mode == SubagentMode::Root
                    && !final_only
                    && self.channels.has_pending_workers()
                {
                    if budget.requests_exhausted() || budget.spent() {
                        cut_short = true;
                        break 'turn;
                    }
                    loop {
                        let Some(wait_secs) = budget.wait_timeout_secs(300) else {
                            cut_short = true;
                            break 'turn;
                        };
                        let running = self.channels.running_worker_count();
                        let _ = event_tx.send(AgentEvent::GapStatus(format!(
                            "{} | waiting for {} async worker(s)...",
                            self.gap_status_label(),
                            running.max(1)
                        )));
                        let wake_res = {
                            let channels = self.channels.clone();
                            let mut wait_cancel = cancel_rx.clone();
                            let wait_fut = async move {
                                channels
                                    .wait_workers(None, false, wait_secs, &mut wait_cancel)
                                    .await
                            };
                            tokio::pin!(wait_fut);
                            tokio::select! {
                                biased;
                                _ = cancelled(&mut cancel_rx) => {
                                    aborted = true;
                                    break 'turn;
                                }
                                maybe_steer = recv_steer(&mut steer_rx) => match maybe_steer {
                                    Some(next_msg) => {
                                        budget = self.reload_turn_budget(None)?;
                                        turn = self.begin_user_request(next_msg, &event_tx, true)?;
                                        step_index = 0;
                                        last_wave_had_error = false;
                                        continue 'turn;
                                    }
                                    None => {
                                        steer_rx = None;
                                        wait_fut.await
                                    }
                                },
                                res = &mut wait_fut => res,
                            }
                        };
                        let _ =
                            event_tx.send(AgentEvent::GapStatus(self.gap_status_label().into()));
                        match wake_res {
                            Ok((mut outcomes, still_running)) if !outcomes.is_empty() => {
                                for outcome in &mut outcomes {
                                    if let Some(pending) = outcome.pending_merge.take() {
                                        crate::agent::subagent::apply_pending_merge(
                                            &mut outcome.result,
                                            pending,
                                            &self.channels,
                                            &cancel_rx,
                                        );
                                    }
                                }
                                let had_merged = self.ingest_merged_files()?;
                                let mut verify_failed = false;
                                let mut had_verify = false;
                                let mut results = Vec::with_capacity(outcomes.len());
                                for outcome in &mut outcomes {
                                    if let Some(recipe) = outcome.pending_verify.take() {
                                        let (v_json, v_err) = self
                                            .run_authorized_auto_verify(
                                                &recipe,
                                                &mut budget,
                                                &mut cancel_rx,
                                            )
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
                                let payload = serde_json::json!({
                                    "collected": results.len(),
                                    "still_running": still_running,
                                    "results": results,
                                });
                                let pretty = serde_json::to_string_pretty(&payload)
                                    .unwrap_or_else(|_| payload.to_string());
                                self.session.append(SessionPayload::Message {
                                    message: ChatMessage::user(format!(
                                        "{} Async worker completion received (0-token wait):\n{pretty}",
                                        recovery::CHANNEL_WAKEUP_NOTICE
                                    )),
                                })?;
                                last_wave_had_error = verify_failed
                                    || results.iter().any(|r| {
                                        r.get("status").and_then(Value::as_str) != Some("completed")
                                    });
                                continue 'turn;
                            }
                            Ok((_, still_running)) if still_running > 0 => {
                                if *cancel_rx.borrow() {
                                    aborted = true;
                                    break 'turn;
                                }
                                if budget.requests_exhausted() || budget.spent() {
                                    cut_short = true;
                                    break 'turn;
                                }
                                // Keep waiting with 0 tokens instead of falsely completing while workers run.
                                continue;
                            }
                            Ok(_) => break,
                            Err(_) => {
                                if *cancel_rx.borrow() {
                                    aborted = true;
                                    break 'turn;
                                }
                                break;
                            }
                        }
                    }
                }
                break;
            }

            let called_gap_review = output.tool_calls.iter().any(|tc| tc.name == "gap_review");
            let mut steer = None;
            let (batch_aborted, batch_had_error) = self
                .run_tool_batch(
                    Some(provider),
                    output.tool_calls,
                    (&turn, &mut budget),
                    &event_tx,
                    &mut cancel_rx,
                    early_tasks,
                    || {
                        if steer.is_none() {
                            steer = try_recv_steer(&mut steer_rx);
                        }
                        steer.is_some()
                    },
                )
                .await?;
            aborted = batch_aborted;
            last_wave_had_error = batch_had_error;
            just_reviewed = called_gap_review;
            if aborted {
                break;
            }
            if let Some(next_msg) = steer.or_else(|| try_recv_steer(&mut steer_rx)) {
                budget = self.reload_turn_budget(None)?;
                turn = self.begin_user_request(next_msg, &event_tx, true)?;
                step_index = 0;
                last_wave_had_error = false;
            }
        }

        if aborted {
            let shutdown = self.shutdown.load(Ordering::Relaxed);
            let placeholder = if shutdown {
                "(not run: process shutting down)"
            } else {
                "(not run: turn aborted by user)"
            };
            close_dangling_tool_calls(&mut self.session, placeholder)?;
            return Ok(if shutdown {
                RunStatus::Interrupted
            } else {
                RunStatus::Cancelled
            });
        }
        // Judged by the request that produced the answer: one that merely used up
        // the last of the budget while answering freely is complete, and one
        // written under a tool-call cap is not.
        Ok(if cut_short {
            RunStatus::BudgetExhausted
        } else {
            RunStatus::Completed
        })
    }

    /// Builds the outgoing history, compacting first when the window demands it.
    /// `None` means cancelled. Nothing added here is written to the session.
    async fn prepare_context(
        &mut self,
        provider: &ProviderClient,
        system_prompt: &str,
        tools: &[ToolSpec],
        turn: &mut Turn,
        event_tx: &mpsc::UnboundedSender<AgentEvent>,
        cancel_rx: &mut watch::Receiver<bool>,
    ) -> Option<(Vec<ChatMessage>, usize)> {
        let mut raw_items = self.session.active_messages_with_ids();
        let pruned_before = self.pruner.pruned_count();
        let mut messages = self.pruner.prepare_messages(&raw_items);
        let mut est_ctx = estimate_request_tokens(system_prompt, &messages, tools);
        let mut effective_ctx = calibrate_context_tokens(est_ctx, self.last_observed_ctx);
        let override_tokens = auto_compact_override_tokens();
        let threshold = compute_auto_compact_threshold(self.context_window, override_tokens);
        // Stubs that were held back for the cache come before a summary does.
        // Require hysteresis in normal mode so hovering near `threshold` does not
        // invalidate the upstream KV cache one tool result at a time.
        let mut deferred_for_hysteresis = false;
        if effective_ctx >= threshold {
            let hysteresis = if override_tokens.is_some() {
                0
            } else {
                (crate::agent::context::PRUNE_BATCH_TOKENS / 2).min(threshold / 4)
            };
            let overshoot = effective_ctx.saturating_sub(threshold);
            let reclaimable = self.pruner.preview_reclaimable_tokens(&raw_items);
            if reclaimable == 0
                || reclaimable >= overshoot.saturating_add(hysteresis)
                || effective_ctx >= threshold.saturating_add(hysteresis)
            {
                if reclaimable > 0 {
                    messages = self.pruner.prune_all(&raw_items);
                    est_ctx = estimate_request_tokens(system_prompt, &messages, tools);
                    effective_ctx = calibrate_context_tokens(est_ctx, self.last_observed_ctx);
                }
            } else {
                deferred_for_hysteresis = true;
            }
        }
        if self.pruner.pruned_count() > pruned_before {
            self.views.lock().unwrap_or_else(|e| e.into_inner()).clear();
        }
        if turn.reduction_level == 0
            && !self.gate.warned
            && !deferred_for_hysteresis
            && auto_compact_enabled()
            && effective_ctx >= threshold
            && raw_items.len() > KEEP_RECENT_MESSAGES + 2
        {
            // An early auto-compaction trigger is not a context-window error.
            // Keep recent tool results intact unless normal window pressure or
            // a provider rejection calls for emergency reduction.
            let pressure = threshold.max(compute_auto_compact_threshold(self.context_window, None));
            let in_cooldown = self
                .session
                .messages_since_last_compaction()
                .is_some_and(|n| {
                    let fresh = &messages[messages.len().saturating_sub(n)..];
                    n < AUTO_COMPACT_COOLDOWN_MESSAGES
                        || (effective_ctx < pressure
                            && estimate_messages_tokens(fresh) < AUTO_COMPACT_MIN_GROWTH)
                });
            if in_cooldown || !self.compact_backoff.ready() {
                if effective_ctx >= pressure {
                    turn.reduction_level = 1;
                }
            } else {
                let result = tokio::select! {
                    biased;
                    _ = cancelled(cancel_rx) => return None,
                    result = self.compact(provider, None) => result,
                };
                let spent = std::mem::take(&mut self.compaction_usage);
                if spent != Usage::default() {
                    let _ = event_tx.send(AgentEvent::CompactionUsage(spent));
                }
                match result {
                    Ok(note) => {
                        self.compact_backoff = Backoff::default();
                        let _ = event_tx.send(AgentEvent::GapStatus(format!(
                            "{} | {note}",
                            self.gap_status_label()
                        )));
                        raw_items = self.session.active_messages_with_ids();
                        messages = self.pruner.prepare_messages(&raw_items);
                        let post_est = estimate_request_tokens(system_prompt, &messages, tools);
                        if post_est >= pressure {
                            turn.reduction_level = 1;
                        }
                        let _ = event_tx.send(AgentEvent::Usage {
                            usage: Usage::default(),
                            est_context_tokens: post_est,
                            pruned_count: self.pruner.pruned_count(),
                        });
                    }
                    Err(err) => {
                        self.compact_backoff.failed();
                        let preview = compact_preview(&err.to_string(), 120);
                        turn.context_note = Some(format!(
                            "compaction failed ({preview}); older history was temporarily omitted"
                        ));
                        let _ = event_tx.send(AgentEvent::GapStatus(format!(
                            "Compaction failed; using temporary context: {preview}"
                        )));
                        turn.reduction_level = turn.reduction_level.max(1);
                    }
                }
            }
        }

        if turn.reduction_level > 0 {
            self.views.lock().unwrap_or_else(|e| e.into_inner()).clear();
            messages = recovery_context_at_level(&raw_items, turn.reduction_level);
        }
        // A summary, steering message or rollback note may have displaced the
        // task. The model must work from the user's words, not a paraphrase.
        let pinned_limit = if turn.reduction_level > 0 {
            recovery_user_char_limit(turn.reduction_level)
        } else {
            MAX_PINNED_REQUEST_CHARS
        };
        let missing: Vec<ChatMessage> = turn
            .earlier
            .iter()
            .chain([&turn.request])
            .map(|request| (request, truncate_middle(request, pinned_limit)))
            .filter(|(request, pinned)| {
                !messages.iter().any(|m| {
                    matches!(m, ChatMessage::User { content, .. }
                        if carries_request(content, request) || carries_request(content, pinned))
                })
            })
            .map(|(_, content)| ChatMessage::user(content))
            .collect();
        let missing_len = missing.len();
        messages.splice(0..0, missing);
        if let Some(plan) = self.session.latest_plan().filter(PlanState::has_incomplete) {
            let visible = messages.iter().any(|m| {
                matches!(
                    m,
                    ChatMessage::Tool {
                        tool_call_id,
                        content,
                        is_error: false,
                        ..
                    } if tool_call_id == &plan.tool_call_id && !content.contains("… [")
                )
            });
            if !visible {
                let insert_at = if matches!(
                    messages.get(missing_len),
                    Some(ChatMessage::User { content, .. })
                        if content.starts_with("[Compacted Session Summary]\n")
                ) {
                    missing_len + 1
                } else {
                    missing_len
                };
                messages.insert(insert_at, ChatMessage::user(plan.restored_context_note()));
            }
        }
        for note in [&turn.recovery, &turn.correction].into_iter().flatten() {
            messages.push(ChatMessage::user(note.clone()));
        }
        if turn.reduction_level > 0 {
            let reason = turn
                .context_note
                .as_deref()
                .unwrap_or("context exceeded the window or compaction was skipped");
            messages.push(ChatMessage::user(format!(
                "[Harness] Context was temporarily reduced (level {}/{MAX_REDUCTION_LEVEL}): {reason}. Some older history was omitted from this request; use history_ref if you need earlier verbatim output.",
                turn.reduction_level
            )));
        }
        let est_ctx = estimate_request_tokens(system_prompt, &messages, tools);
        Some((messages, est_ctx))
    }

    /// One model response. Deltas are forwarded as they arrive and are
    /// provisional until the step reports `Finished`.
    ///
    /// When `allow_early` is true, side-effect-free read calls (`read`/`glob`/`grep`)
    /// and isolated `subagent` calls whose JSON arguments close mid-stream are launched
    /// speculatively so execution overlaps with remaining LLM token generation.
    #[allow(clippy::too_many_arguments)]
    async fn stream_step(
        &mut self,
        provider: &ProviderClient,
        turn: &Turn,
        req: ChatRequest,
        est_ctx: usize,
        allow_early: bool,
        event_tx: &mpsc::UnboundedSender<AgentEvent>,
        cancel_rx: &mut watch::Receiver<bool>,
        steer_rx: &mut SteerRx,
    ) -> (
        StepOutput,
        StepEnd,
        std::collections::HashMap<String, dispatch::EarlyTask>,
    ) {
        use std::collections::HashMap;
        const MAX_EARLY_TASKS: usize = 16;

        let mut span = self.telemetry.begin_span(
            self.actor_name.clone(),
            req.model.clone(),
            req.reasoning_effort.clone(),
        );
        let mut step_usage = Usage::default();
        let (stream_tx, mut stream_rx) = mpsc::unbounded_channel();
        let mut model_wait = Some(ModelWait {
            started: Instant::now(),
            first_event_us: None,
            events: event_tx,
        });
        let stream_fut = provider.stream_chat(req, stream_tx);
        tokio::pin!(stream_fut);
        let mut out = StepOutput::default();
        let mut stream_finished = false;
        let mut end = StepEnd::Finished;
        let mut early_tasks: HashMap<String, dispatch::EarlyTask> = HashMap::new();
        let mut saw_mutating_call = false;
        let (early_cancel_tx, early_cancel_rx) = watch::channel(false);
        let early_cancel_tx = Arc::new(early_cancel_tx);

        loop {
            tokio::select! {
                biased;
                _ = cancelled(cancel_rx) => {
                    let _ = early_cancel_tx.send(true);
                    return (out, StepEnd::Aborted, early_tasks);
                }
                maybe_steer = recv_steer(steer_rx) => match maybe_steer {
                    Some(msg) => {
                        let _ = early_cancel_tx.send(true);
                        return (out, StepEnd::Steered(msg), early_tasks);
                    }
                    None => *steer_rx = None,
                },
                res = &mut stream_fut, if !stream_finished => {
                    drop(model_wait.take());
                    stream_finished = true;
                    if let Err(e) = res {
                        let _ = early_cancel_tx.send(true);
                        end = StepEnd::Failed(e);
                    }
                }
                maybe_ev = stream_rx.recv() => match maybe_ev {
                    Some(StreamEvent::TextDelta(t)) => {
                        span.mark_first_event();
                        if let Some(mw) = model_wait.as_mut() {
                            mw.mark_first_event();
                        }
                        out.text.push_str(&t);
                        let _ = event_tx.send(AgentEvent::TextDelta(t));
                    }
                    Some(StreamEvent::ThinkingDelta(t)) => {
                        span.mark_first_event();
                        if let Some(mw) = model_wait.as_mut() {
                            mw.mark_first_event();
                        }
                        out.thinking.push_str(&t);
                        let _ = event_tx.send(AgentEvent::ThinkingDelta(t));
                    }
                    Some(StreamEvent::ToolCallReady(raw_tc)) => {
                        span.mark_first_event();
                        if let Some(mw) = model_wait.as_mut() {
                            mw.mark_first_event();
                        }
                        let tc = dispatch::canonical_call(raw_tc);
                        if allow_early
                            && !saw_mutating_call
                            && early_tasks.len() < MAX_EARLY_TASKS
                            && !early_tasks.contains_key(&tc.id)
                            && self.is_tool_allowed(&tc.name)
                            && let Ok(args) = serde_json::from_str::<Value>(&tc.arguments)
                        {
                            if matches!(tc.name.as_str(), "read" | "glob" | "grep") {
                                let name = tc.name.clone();
                                let cwd = self.cwd.clone();
                                let views = Arc::clone(&self.views);
                                let broker = (self.subagent_mode == SubagentMode::Root)
                                    .then(|| self.context_broker.clone());
                                let events = event_tx.clone();
                                let tool_id = tc.id.clone();
                                let handle = tokio::spawn(async move {
                                    let started = Instant::now();
                                    let output = crate::agent::tools::execute_early_readonly_tool(
                                        name, args, cwd, views, broker,
                                    )
                                    .await;
                                    let _ = events.send(AgentEvent::ExecutionTiming {
                                        phase: "early_tool_body",
                                        tool_id: Some(tool_id),
                                        elapsed_us: started.elapsed().as_micros() as u64,
                                    });
                                    dispatch::EarlyTaskOutput::Tool(output)
                                });
                                early_tasks.insert(
                                    tc.id,
                                    dispatch::EarlyTask {
                                        name: tc.name,
                                        arguments: tc.arguments,
                                        cancel_tx: Arc::clone(&early_cancel_tx),
                                        handle,
                                    },
                                );
                            } else if tc.name == "bash" && dispatch::is_readonly_bash(&args) {
                                let call_id = tc.id.clone();
                                let cwd = self.cwd.clone();
                                let session_path = self.session.path.clone();
                                let turn_id = self.session.turn_id;
                                let task_cancel = early_cancel_rx.clone();
                                let events = event_tx.clone();
                                let tool_id = tc.id.clone();
                                let handle = tokio::spawn(async move {
                                    let started = Instant::now();
                                    let output = crate::agent::tools::execute_early_readonly_bash(
                                        call_id,
                                        args,
                                        cwd,
                                        session_path,
                                        turn_id,
                                        task_cancel,
                                    )
                                    .await;
                                    let _ = events.send(AgentEvent::ExecutionTiming {
                                        phase: "early_tool_body",
                                        tool_id: Some(tool_id),
                                        elapsed_us: started.elapsed().as_micros() as u64,
                                    });
                                    dispatch::EarlyTaskOutput::Tool(output)
                                });
                                early_tasks.insert(
                                    tc.id,
                                    dispatch::EarlyTask {
                                        name: tc.name,
                                        arguments: tc.arguments,
                                        cancel_tx: Arc::clone(&early_cancel_tx),
                                        handle,
                                    },
                                );
                            } else if tc.name == "subagent"
                                && self.subagent_mode == SubagentMode::Root
                                && crate::agent::subagent::is_early_dispatch_safe(&args)
                            {
                                let cwd = self.cwd.clone();
                                let parent_ctx = self.build_subagent_ctx(provider, turn, cancel_rx);
                                let task_cancel = early_cancel_rx.clone();
                                let events = event_tx.clone();
                                let tool_id = tc.id.clone();
                                let handle = tokio::spawn(async move {
                                    let started = Instant::now();
                                    let res = crate::agent::subagent::execute_deferred_merge(
                                        args,
                                        cwd,
                                        parent_ctx,
                                        task_cancel,
                                    )
                                    .await;
                                    let _ = events.send(AgentEvent::ExecutionTiming {
                                        phase: "early_tool_body",
                                        tool_id: Some(tool_id),
                                        elapsed_us: started.elapsed().as_micros() as u64,
                                    });
                                    dispatch::EarlyTaskOutput::Subagent(res)
                                });
                                early_tasks.insert(
                                    tc.id,
                                    dispatch::EarlyTask {
                                        name: tc.name,
                                        arguments: tc.arguments,
                                        cancel_tx: Arc::clone(&early_cancel_tx),
                                        handle,
                                    },
                                );
                            } else if tc.name != "update_plan" {
                                saw_mutating_call = true;
                            }
                        } else if tc.name != "update_plan" {
                            saw_mutating_call = true;
                        }
                    }
                    Some(StreamEvent::ToolCallDone(tc)) => {
                        span.mark_first_event();
                        out.tool_calls.push(dispatch::canonical_call(tc));
                    }
                    Some(StreamEvent::Usage(u)) => {
                        step_usage.add(&u);
                        if u.input_tokens > 0 {
                            self.last_observed_ctx = Some((u.input_tokens as usize, est_ctx));
                        }
                        if self.gate.reviewing {
                            self.gate.record_review_output_tokens(u.output_tokens);
                        }
                        let _ = event_tx.send(AgentEvent::Usage {
                            usage: u,
                            est_context_tokens: est_ctx,
                            pruned_count: self.pruner.pruned_count(),
                        });
                    }
                    Some(StreamEvent::Done { stop_reason }) => out.stop_reason = Some(stop_reason),
                    Some(StreamEvent::Retry(note)) => {
                        let _ = early_cancel_tx.send(true);
                        dispatch::abort_early_tasks(std::mem::take(&mut early_tasks));
                        out = StepOutput::default();
                        step_usage = Usage::default();
                        let _ = event_tx.send(AgentEvent::Retry(note));
                    }
                    None => {
                        span.finish(
                            step_usage.input_tokens,
                            step_usage.cached_tokens,
                            step_usage.output_tokens,
                            out.tool_calls.len(),
                        );
                        return (out, end, early_tasks);
                    }
                }
            }
        }
    }

    fn begin_user_request(
        &mut self,
        user_input: String,
        event_tx: &mpsc::UnboundedSender<AgentEvent>,
        emit_steered: bool,
    ) -> Result<Turn> {
        if emit_steered {
            self.gate.begin_interjection();
        } else {
            self.gate.begin_request();
        }
        if self.subagent_mode == SubagentMode::Root {
            refresh_environment(&mut self.env_context, &self.cwd);
        }
        let _ = event_tx.send(AgentEvent::GapStatus(self.gap_status_label().into()));
        let mut records = self
            .ringing
            .take()
            .filter(|wake| wake.note == user_input)
            .map(|wake| wake.receipts)
            .unwrap_or_default();
        let rang = !records.is_empty();
        records.push(SessionPayload::Message {
            message: ChatMessage::User {
                content: user_input.clone(),
                images: std::mem::take(&mut self.attachments),
            },
        });
        self.session.append_all(records)?;
        let idx = self.session.entries.len() - 1;
        if rang {
            let _ = event_tx.send(AgentEvent::Alarms(self.alarms()));
        }
        if emit_steered {
            let _ = event_tx.send(AgentEvent::Steered(user_input.clone()));
        }
        let mut turn = Turn::new(user_input);
        if emit_steered {
            turn.earlier = self.earlier_requests(idx);
        }
        Ok(turn)
    }

    /// Where the uninterrupted run that contains the request at `index` began.
    fn run_start(&self, index: usize) -> usize {
        self.session.entries[..index]
            .iter()
            .rposition(|e| {
                matches!(
                    e.payload,
                    SessionPayload::Run { status, .. }
                        if !matches!(status, RunStatus::Running | RunStatus::Interrupted)
                )
            })
            .map_or(0, |i| i + 1)
    }

    fn first_request_index(&self, index: usize) -> usize {
        (self.run_start(index)..index)
            .find(|&i| recovery::starts_turn(&self.session.entries, i))
            .unwrap_or(index)
    }

    /// Requests that belong to the same uninterrupted run as the one at
    /// `index`, oldest first: the task and what was interjected since.
    fn reload_turn_budget(&self, resume: Option<usize>) -> Result<TurnBudget> {
        Ok(TurnBudget::load(&self.session, resume)?.with_max_calls(self.max_tool_calls_override))
    }

    fn earlier_requests(&self, index: usize) -> Vec<String> {
        let mut requests: Vec<String> = Vec::new();
        let push_unique = |list: &mut Vec<String>, text: &str| {
            if list.last().map(String::as_str) != Some(text) {
                list.push(text.to_owned());
            }
        };
        let end = index.min(self.session.entries.len().saturating_sub(1));
        for i in self.run_start(index)..=end {
            let SessionPayload::Message {
                message: ChatMessage::User { content, .. },
            } = &self.session.entries[i].payload
            else {
                continue;
            };
            let carried = recovery::rolled_back_requests(content);
            if !carried.is_empty() {
                let take = if i == index {
                    carried.len().saturating_sub(1)
                } else {
                    carried.len()
                };
                for req in carried.into_iter().take(take) {
                    push_unique(&mut requests, req);
                }
            } else if i < index && recovery::starts_turn(&self.session.entries, i) {
                push_unique(&mut requests, content);
            }
        }
        // The task itself, then the latest additions.
        let recent = requests.len().saturating_sub(MAX_EARLIER_REQUESTS).max(1);
        requests
            .iter()
            .take(1)
            .chain(requests.iter().skip(recent))
            .cloned()
            .collect()
    }
}

/// Build a compact `[runtime]` channel line when background `bg_task` jobs are active.
/// Returns `None` if enumeration failed (caller preserves prior runtime state),
/// `Some(None)` if zero active jobs exist, or `Some(Some(line))` with the full active count.
fn active_runtime_line(session: &SessionStore) -> Option<Option<String>> {
    let records = jobs::list(&jobs::root(session)).ok()?;
    let active_records: Vec<&Value> = records.iter().filter(|j| jobs::active(j)).collect();
    if active_records.is_empty() {
        return Some(None);
    }
    let total = active_records.len();
    let shown: Vec<String> = active_records
        .iter()
        .take(4)
        .map(|j| {
            let id = j.get("id").and_then(Value::as_str).unwrap_or("?");
            let short = &id[..id.len().min(8)];
            let cmd = j.get("command").and_then(Value::as_str).unwrap_or("");
            let preview = compact_preview(cmd, 36);
            format!("{short}({preview})")
        })
        .collect();
    let extra = if total > 4 {
        let extra_ids: Vec<&str> = active_records
            .iter()
            .skip(4)
            .take(16)
            .map(|j| {
                let id = j.get("id").and_then(Value::as_str).unwrap_or("?");
                &id[..id.len().min(8)]
            })
            .collect();
        format!(" (+{} more: {})", total - 4, extra_ids.join(", "))
    } else {
        String::new()
    };
    Some(Some(format!(
        "{total} active bg_task(s): {}{extra}",
        shown.join(", ")
    )))
}

/// Whether a message contains the request as such. A short one like "go on"
/// may well occur somewhere inside a summary, which is not the same thing.
fn carries_request(content: &str, request: &str) -> bool {
    content.match_indices(request).any(|(at, _)| {
        let (before, after) = (&content[..at], &content[at + request.len()..]);
        (before.is_empty() || before.ends_with('\n') || before.ends_with(ORIGINAL_REQUEST))
            && (after.is_empty() || after.starts_with('\n'))
    })
}

/// Decide whether a failed step can be asked again differently. Transport
/// retries have already happened inside the provider.
fn next_attempt(err: &anyhow::Error, turn: &mut Turn) -> Option<String> {
    if turn.reduction_level < MAX_REDUCTION_LEVEL && is_context_error(&err.to_string()) {
        turn.reduction_level += 1;
        return Some(format!(
            "Context rejected; retrying with reduced history (level {}/{})",
            turn.reduction_level, MAX_REDUCTION_LEVEL
        ));
    }
    let reason = crate::provider::rejected_output(err)?;
    if turn.corrections >= crate::provider::correction_limit() {
        return None;
    }
    turn.corrections += 1;
    turn.correction = Some(format!(
        "[Harness] Your previous response was discarded and none of its tool calls ran: {reason}. Send it again as a complete response with valid JSON arguments. If it was cut off by the output limit, work in smaller steps, e.g. several write/edit calls instead of one large one."
    ));
    Some(format!(
        "Response rejected ({reason}); asking the model to correct it"
    ))
}

/// Some OpenAI-compatible backends emit raw model tool-call markup as plain
/// text when tools are disallowed. Treat a response whose body is raw tool
/// markup as an attempted tool call instead of saving it as a final answer.
fn looks_like_raw_tool_call(text: &str) -> bool {
    let trimmed = text.trim_start();
    trimmed.starts_with("<tool_calls:")
        || trimmed.starts_with("<tool_call:")
        || trimmed.starts_with("<tool_call>")
        || trimmed.starts_with("<|tool_calls_section_begin|>")
        || trimmed.starts_with("<|tool_call_begin|>")
}

async fn recv_steer(rx: &mut Option<mpsc::UnboundedReceiver<String>>) -> Option<String> {
    match rx {
        Some(r) => r.recv().await,
        None => std::future::pending().await,
    }
}

fn try_recv_steer(rx: &mut Option<mpsc::UnboundedReceiver<String>>) -> Option<String> {
    let r = rx.as_mut()?;
    match r.try_recv() {
        Ok(msg) => Some(msg),
        Err(mpsc::error::TryRecvError::Empty) => None,
        Err(mpsc::error::TryRecvError::Disconnected) => {
            *rx = None;
            None
        }
    }
}

#[cfg(test)]
#[path = "runner_tests.rs"]
mod tests;

#[path = "runner_budget.rs"]
mod budget;
#[path = "runner_dispatch.rs"]
mod dispatch;
pub(crate) use budget::TurnBudget;
