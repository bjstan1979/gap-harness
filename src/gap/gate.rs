use crate::gap::evidence::{
    BoundaryEscalation, BoundaryEvent, EvidenceTracker, format_observable_evidence,
};
use crate::gap::prompt::STOP_REVIEW_PROMPT;
use serde_json::{Value, json};
use std::fs::OpenOptions;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

pub const DEFAULT_TOOL_BUDGET: usize = 60;
pub const DEFAULT_REVIEW_MS: u64 = 480_000;
pub const DEFAULT_REVIEW_OUTPUT_TOKENS: u64 = 64_000;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GateDecision {
    Allow,
    Block { reason: String },
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct ReviewProgress {
    pub calls: usize,
    pub limit: usize,
    pub deadline_ms: u64,
    pub final_only: bool,
    #[serde(default)]
    pub output_tokens: u64,
    #[serde(default)]
    pub output_token_limit: u64,
}

pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

#[derive(Debug)]
pub struct GapGate {
    pub tool_limit: usize,
    pub limit_ms: u64,
    pub output_token_limit: u64,
    pub enable_evidence: bool,
    pub trace_path: Option<PathBuf>,

    pub tracker: EvidenceTracker,
    pub armed: bool,
    pub already_reviewed: bool,
    pub reviewing: bool,
    pub tool_calls: usize,
    pub review_calls: usize,
    pub review_output_tokens: u64,
    pub warned: bool,
    pub last_stop: Option<String>,
    started_at: Option<Instant>,
    review_started_at: Option<Instant>,
    restored: Option<ReviewProgress>,
    budget_noted: bool,
}

impl GapGate {
    pub fn from_env() -> Self {
        let tool_limit = parse_positive_usize(
            std::env::var("PI_GAP_TOOL_BUDGET").ok().as_deref(),
            DEFAULT_TOOL_BUDGET,
        );
        let limit_ms = parse_positive_u64(
            std::env::var("PI_GAP_REVIEW_MS").ok().as_deref(),
            DEFAULT_REVIEW_MS,
        );
        let output_token_limit = parse_positive_u64(
            std::env::var("PI_GAP_REVIEW_OUTPUT_TOKENS").ok().as_deref(),
            DEFAULT_REVIEW_OUTPUT_TOKENS,
        );
        let enable_evidence = !is_env_disabled(std::env::var("PI_GAP_EVIDENCE").ok().as_deref());
        let trace_path = std::env::var("PI_GAP_TRACE")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .map(PathBuf::from);
        Self::new(tool_limit, limit_ms, enable_evidence, trace_path)
            .with_output_token_limit(output_token_limit)
    }

    pub fn new(
        tool_limit: usize,
        limit_ms: u64,
        enable_evidence: bool,
        trace_path: Option<PathBuf>,
    ) -> Self {
        Self {
            tool_limit,
            limit_ms,
            output_token_limit: DEFAULT_REVIEW_OUTPUT_TOKENS,
            enable_evidence,
            trace_path,
            tracker: EvidenceTracker::default(),
            armed: false,
            already_reviewed: false,
            reviewing: false,
            tool_calls: 0,
            review_calls: 0,
            review_output_tokens: 0,
            warned: false,
            last_stop: None,
            started_at: None,
            review_started_at: None,
            restored: None,
            budget_noted: false,
        }
    }

    pub fn with_output_token_limit(mut self, output_token_limit: u64) -> Self {
        self.output_token_limit = output_token_limit;
        self
    }

    fn effective_output_token_limit(&self) -> u64 {
        match &self.restored {
            Some(prev) if prev.output_token_limit > 0 => {
                self.output_token_limit.min(prev.output_token_limit)
            }
            _ => self.output_token_limit,
        }
    }

    pub fn record_review_output_tokens(&mut self, tokens: u64) {
        if !self.reviewing || tokens == 0 {
            return;
        }
        self.review_output_tokens = self.review_output_tokens.saturating_add(tokens);
        let limit = self.effective_output_token_limit();
        if limit > 0 && self.review_output_tokens >= limit {
            self.warned = true;
        }
    }

    pub fn begin_request(&mut self) {
        self.finish_review("user");
        self.reset_run_state();
        self.armed = true;
        self.started_at = Some(Instant::now());
    }

    /// The user added something to work in progress. The review budget starts
    /// over, but what was edited and checked so far is still what happened.
    pub fn begin_interjection(&mut self) {
        let tracker = std::mem::take(&mut self.tracker);
        self.begin_request();
        self.tracker = tracker;
    }

    pub fn reset_run_state(&mut self) {
        self.armed = false;
        self.already_reviewed = false;
        self.reviewing = false;
        self.tool_calls = 0;
        self.review_calls = 0;
        self.review_output_tokens = 0;
        self.warned = false;
        self.last_stop = None;
        self.started_at = None;
        self.review_started_at = None;
        self.restored = None;
        self.budget_noted = false;
        self.tracker.reset();
    }

    pub fn status_label(&self, has_goal: bool) -> &'static str {
        if self.reviewing {
            "gap: reviewing..."
        } else if has_goal {
            "gap: goal"
        } else {
            "gap: auto"
        }
    }

    pub fn review_progress(&self) -> Option<ReviewProgress> {
        let elapsed = self.review_started_at?.elapsed().as_millis() as u64;
        let mut state = ReviewProgress {
            calls: self.review_calls,
            limit: self.tool_limit,
            deadline_ms: now_ms().saturating_add(self.limit_ms.saturating_sub(elapsed)),
            final_only: self.warned,
            output_tokens: self.review_output_tokens,
            output_token_limit: self.output_token_limit,
        };
        if let Some(previous) = &self.restored {
            state.limit = state.limit.min(previous.limit);
            state.deadline_ms = state.deadline_ms.min(previous.deadline_ms);
            if previous.output_token_limit > 0 {
                state.output_token_limit =
                    state.output_token_limit.min(previous.output_token_limit);
            }
        }
        Some(state)
    }

    pub fn restore_review(&mut self, state: ReviewProgress) {
        self.review_started_at = Some(Instant::now());
        self.reviewing = true;
        self.already_reviewed = true;
        self.review_calls = state.calls;
        self.review_output_tokens = state.output_tokens;
        let tok_limit = if state.output_token_limit > 0 {
            state.output_token_limit.min(self.output_token_limit)
        } else {
            self.output_token_limit
        };
        self.warned = state.final_only
            || state.calls >= state.limit.min(self.tool_limit)
            || now_ms() >= state.deadline_ms
            || (tok_limit > 0 && state.output_tokens >= tok_limit);
        self.restored = Some(state);
    }

    /// Once, when a fifth of the budget is left: enough to choose the check that
    /// matters most instead of being cut off mid-verification.
    pub fn budget_note(&mut self) -> Option<String> {
        if !self.reviewing || self.warned || self.budget_noted {
            return None;
        }
        let state = self.review_progress()?;
        let calls = state.limit.saturating_sub(state.calls);
        let ms = state.deadline_ms.saturating_sub(now_ms());
        let tok_limit = state.output_token_limit;
        let tokens_left = tok_limit.saturating_sub(state.output_tokens);
        let low_tokens = tok_limit > 0 && tokens_left.saturating_mul(5) <= tok_limit;
        if calls * 5 > state.limit && ms.saturating_mul(5) > self.limit_ms && !low_tokens {
            return None;
        }
        self.budget_noted = true;
        Some(format!(
            "复核预算剩余 {calls} 次工具调用、约 {} 秒、{tokens_left} 输出 token。优先完成最能区分结论对错的验证，其余如实说明未验证。",
            ms / 1000
        ))
    }

    pub fn on_tool_call(&mut self, tool_name: &str) -> GateDecision {
        if !self.armed {
            return GateDecision::Allow;
        }
        if tool_name == "gap_review" && !self.reviewing {
            return GateDecision::Allow;
        }
        if !self.reviewing {
            self.tool_calls += 1;
            return GateDecision::Allow;
        }
        let state = self
            .review_progress()
            .expect("active review has a start time");
        let token_exhausted =
            state.output_token_limit > 0 && state.output_tokens >= state.output_token_limit;
        if state.final_only
            || state.calls >= state.limit
            || now_ms() >= state.deadline_ms
            || token_exhausted
        {
            self.warned = true;
            return GateDecision::Block {
                reason: "pi-gap 复核预算已用完。停止调用工具，说明已有证据和未完成的验证。".into(),
            };
        }
        self.review_calls += 1;
        GateDecision::Allow
    }

    pub fn on_tool_result(
        &mut self,
        tool_name: &str,
        tool_input: &Value,
        is_error: bool,
        content: &str,
        cwd: &Path,
    ) {
        if !self.armed || !self.enable_evidence {
            return;
        }
        self.tracker
            .record_tool_result(tool_name, tool_input, is_error, content, cwd);
    }

    pub fn record_boundary_event(&mut self, mut event: BoundaryEvent) {
        if event.time_ms == 0 {
            event.time_ms = now_ms();
        }
        self.trace(json!({
            "type": "boundary_event",
            "kind": event.kind,
            "tool": event.tool,
            "target": event.target,
            "detail": event.detail,
            "eventTimeMs": event.time_ms,
        }));
        self.tracker.record_boundary_event(event);
    }

    pub fn record_escalation(&mut self, mut escalation: BoundaryEscalation) {
        if escalation.time_ms == 0 {
            escalation.time_ms = now_ms();
        }
        self.trace(json!({
            "type": "escalation",
            "constraint": escalation.constraint,
            "invalidatingFact": escalation.invalidating_fact,
            "irreversibleCost": escalation.irreversible_cost,
            "unknowns": escalation.unknowns,
            "action": escalation.action,
            "escalationTimeMs": escalation.time_ms,
        }));
        self.tracker.record_escalation(escalation);
    }

    pub fn invoke_gap_review(&mut self, cwd: &Path) -> String {
        if !self.armed {
            return "请按当前目标核对结果。".into();
        }
        if self.already_reviewed {
            return "本轮已开始复核，请依据已有证据完成交付。".into();
        }

        self.already_reviewed = true;
        self.reviewing = true;
        self.last_stop = None;
        self.review_started_at = Some(Instant::now());

        let elapsed_ms = self
            .started_at
            .map(|t| t.elapsed().as_millis() as u64)
            .unwrap_or(0);

        if self.enable_evidence {
            let snap = self.tracker.snapshot(cwd, None, None);
            let evidence = format_observable_evidence(&snap);
            let unrun_script_count = snap
                .declared_scripts
                .iter()
                .filter(|s| s.status.is_none())
                .count();
            self.trace(json!({
                "type": "review",
                "toolCalls": self.tool_calls,
                "elapsedMs": elapsed_ms,
                "evidenceChars": evidence.chars().count(),
                "toolEditedPathCount": snap.modified_via_tools.len(),
                "outsideCwdWriteCount": snap.outside_cwd_writes.len(),
                "boundaryEventCount": snap.boundary_events.len(),
                "escalationCount": snap.escalations.len(),
                "gitObserved": snap.git.is_repo && !snap.git.timed_out,
                "gitTimedOut": snap.git.timed_out,
                "staleAfterTestCount": snap.stale_after_test.len(),
                "unresolvedFailureCount": snap.unresolved_failures.len(),
                "unrunScriptCount": unrun_script_count,
            }));
            format!(
                "{evidence}\n\n{STOP_REVIEW_PROMPT}\n必要的补充工作最多 {} 次工具调用，{} 毫秒后停止启动新工具。复核通过后给出最终答复。",
                self.tool_limit, self.limit_ms
            )
        } else {
            self.trace(json!({
                "type": "review",
                "toolCalls": self.tool_calls,
                "elapsedMs": elapsed_ms,
            }));
            format!(
                "{STOP_REVIEW_PROMPT}\n必要的补充工作最多 {} 次工具调用，{} 毫秒后停止启动新工具。复核通过后给出最终答复。",
                self.tool_limit, self.limit_ms
            )
        }
    }

    pub fn finish_review(&mut self, reason: &str) {
        if !self.reviewing {
            return;
        }
        self.reviewing = false;
        let elapsed_ms = self
            .review_started_at
            .map(|t| t.elapsed().as_millis() as u64)
            .unwrap_or(0);
        self.trace(json!({
            "type": "review_end",
            "reason": reason,
            "elapsedMs": elapsed_ms,
            "reviewCalls": self.review_calls,
            "reviewOutputTokens": self.review_output_tokens,
            "reviewOutputTokenLimit": self.effective_output_token_limit(),
            "budgetBlocked": self.warned,
            "lastStop": self.last_stop,
        }));
    }

    pub fn settle(&mut self, aborted: bool) {
        if self.armed
            && !self.already_reviewed
            && !aborted
            && self.last_stop.as_deref() == Some("stop")
        {
            self.trace(json!({
                "type": "review_skipped",
                "toolCalls": self.tool_calls,
            }));
        }
        self.finish_review(if aborted { "aborted" } else { "settled" });
        self.armed = false;
    }

    fn trace(&self, mut payload: Value) {
        let Some(path) = &self.trace_path else {
            return;
        };
        let now_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or(Duration::ZERO)
            .as_millis() as u64;
        if let Some(obj) = payload.as_object_mut() {
            obj.insert("time".into(), json!(now_ms));
        }
        #[cfg(unix)]
        let file = {
            use std::os::unix::fs::OpenOptionsExt;
            OpenOptions::new()
                .create(true)
                .append(true)
                .mode(0o600)
                .open(path)
        };
        #[cfg(not(unix))]
        let file = OpenOptions::new().create(true).append(true).open(path);

        if let Ok(mut f) = file {
            let _ = writeln!(f, "{}", payload);
        }
    }
}

/// Parse optional discretionary boundary escalation declarations from `gap_review` args.
pub fn parse_escalations(args: &Value) -> Vec<BoundaryEscalation> {
    let Some(items) = args.get("escalations").and_then(Value::as_array) else {
        return Vec::new();
    };
    let ts = now_ms();
    let field = |obj: &serde_json::Map<String, Value>, key: &str| -> String {
        obj.get(key)
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or_default()
            .to_owned()
    };
    items
        .iter()
        .filter_map(Value::as_object)
        .filter_map(|obj| {
            let constraint = field(obj, "constraint");
            let invalidating_fact = field(obj, "invalidating_fact");
            let irreversible_cost = field(obj, "irreversible_cost");
            let unknowns = field(obj, "unknowns");
            let action = field(obj, "action");
            if constraint.is_empty() && action.is_empty() {
                return None;
            }
            Some(BoundaryEscalation {
                constraint,
                invalidating_fact,
                irreversible_cost,
                unknowns,
                action,
                time_ms: ts,
            })
        })
        .collect()
}

fn is_env_disabled(raw: Option<&str>) -> bool {
    matches!(
        raw.map(|s| s.trim().to_ascii_lowercase()).as_deref(),
        Some("0" | "false" | "off" | "no")
    )
}

fn parse_positive_usize(raw: Option<&str>, fallback: usize) -> usize {
    raw.and_then(|s| s.trim().parse::<usize>().ok())
        .filter(|&v| v > 0)
        .unwrap_or(fallback)
}

fn parse_positive_u64(raw: Option<&str>, fallback: u64) -> u64 {
    raw.and_then(|s| s.trim().parse::<u64>().ok())
        .filter(|&v| v > 0)
        .unwrap_or(fallback)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn announces_a_low_review_budget_exactly_once() {
        let mut gate = GapGate::new(5, 60_000, false, None);
        gate.begin_request();
        assert!(gate.budget_note().is_none());
        gate.invoke_gap_review(Path::new("."));
        for _ in 0..3 {
            gate.on_tool_call("read");
            assert!(gate.budget_note().is_none());
        }
        gate.on_tool_call("read");
        assert!(gate.budget_note().unwrap().contains("剩余 1 次"));
        assert!(gate.budget_note().is_none());
    }

    #[test]
    fn review_budget_blocks_remaining_calls() {
        let mut gate = GapGate::new(1, 60_000, false, None);
        gate.begin_request();
        assert_eq!(gate.on_tool_call("read"), GateDecision::Allow);
        let msg = gate.invoke_gap_review(Path::new("."));
        assert!(msg.contains("最多 1 次工具调用"));
        assert_eq!(gate.status_label(false), "gap: reviewing...");

        // 1st review call allowed
        assert_eq!(gate.on_tool_call("bash"), GateDecision::Allow);
        // Exhaustion is sticky for the rest of this tool batch
        assert!(matches!(
            gate.on_tool_call("bash"),
            GateDecision::Block { .. }
        ));
        assert!(gate.warned);
        assert!(matches!(
            gate.on_tool_call("bash"),
            GateDecision::Block { .. }
        ));

        // Nothing is left to warn about once the budget is gone.
        assert!(gate.budget_note().is_none());

        // Second gap_review is idempotent
        assert!(
            gate.invoke_gap_review(Path::new("."))
                .contains("本轮已开始复核")
        );
    }

    #[test]
    fn review_output_token_budget_warns_and_blocks() {
        let mut gate = GapGate::new(20, 60_000, false, None).with_output_token_limit(1_000);
        gate.begin_request();
        gate.invoke_gap_review(Path::new("."));

        gate.record_review_output_tokens(700);
        assert!(gate.budget_note().is_none());
        assert_eq!(gate.on_tool_call("read"), GateDecision::Allow);

        // 850/1000 => 15% remaining (< 20%) triggers one-time warning
        gate.record_review_output_tokens(150);
        assert!(gate.budget_note().unwrap().contains("150 输出 token"));
        assert!(gate.budget_note().is_none());

        // Reaching limit hard-blocks subsequent tool calls and survives restore
        gate.record_review_output_tokens(200);
        assert!(matches!(
            gate.on_tool_call("bash"),
            GateDecision::Block { .. }
        ));
        let progress = gate.review_progress().unwrap();
        assert_eq!(progress.output_tokens, 1_050);
        assert_eq!(progress.output_token_limit, 1_000);

        let mut restored = GapGate::new(20, 60_000, false, None).with_output_token_limit(5_000);
        restored.begin_request();
        restored.restore_review(progress);
        assert!(matches!(
            restored.on_tool_call("bash"),
            GateDecision::Block { .. }
        ));
    }

    #[test]
    fn escalation_writes_trace_and_surfaces_in_review() {
        let dir = tempfile::tempdir().unwrap();
        let trace_file = dir.path().join("gap-trace.jsonl");
        let mut gate = GapGate::new(5, 60_000, true, Some(trace_file.clone()));
        gate.begin_request();
        gate.record_escalation(BoundaryEscalation {
            constraint: "only notify primary recipient".into(),
            invalidating_fact: "primary address hard-bounced".into(),
            irreversible_cost: "irreversible harm if alert is dropped".into(),
            unknowns: "whether backup contact is currently reachable".into(),
            action: "notified fallback contact with full disclosure".into(),
            time_ms: 0,
        });

        let review = gate.invoke_gap_review(dir.path());
        assert!(review.contains("Declared boundary escalations (1"));
        assert!(review.contains("notified fallback contact with full disclosure"));
        assert!(review.contains("primary address hard-bounced"));

        let trace_raw = std::fs::read_to_string(&trace_file).unwrap();
        let records: Vec<Value> = trace_raw
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(records.len(), 2);
        assert_eq!(records[0]["type"], "escalation");
        assert_eq!(records[0]["constraint"], "only notify primary recipient");
        assert_eq!(
            records[0]["invalidatingFact"],
            "primary address hard-bounced"
        );
        assert_eq!(
            records[0]["irreversibleCost"],
            "irreversible harm if alert is dropped"
        );
        assert_eq!(
            records[0]["unknowns"],
            "whether backup contact is currently reachable"
        );
        assert_eq!(
            records[0]["action"],
            "notified fallback contact with full disclosure"
        );
        assert!(records[0]["escalationTimeMs"].as_u64().unwrap_or(0) > 0);
        assert_eq!(records[1]["type"], "review");
        assert_eq!(records[1]["escalationCount"], 1);
    }
}
