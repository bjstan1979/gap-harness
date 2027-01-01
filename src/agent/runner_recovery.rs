use super::{
    AgentRuntime, COMPACT_SYSTEM_PROMPT, KEEP_RECENT_MESSAGES, OUTCOME_UNKNOWN, RECOVERY_NOTICE,
    USER_SHELL,
};

/// Legacy rollback note prefix preserved for reading older sessions cleanly.
pub(crate) const ROLLED_BACK: &str = "[checkpoint rollback completed] ";
/// Prefix for reactive 0-token async channel wakeups so they are never mistaken for user requests.
pub(crate) const CHANNEL_WAKEUP_NOTICE: &str = "[Channel wakeup]";
use crate::agent::context::{
    build_budgeted_transcript, estimate_request_tokens, estimate_tokens, has_unclosed_fence,
    merge_compaction, safe_split,
};
use crate::agent::jobs;
use crate::agent::schedule;
use crate::agent::session::{RunStatus, SessionEntry, SessionPayload, SessionStore};
use crate::agent::shell::{call_marker, stop_orphans};
use crate::provider::ProviderClient;
use crate::provider::types::{ChatMessage, ChatRequest, ProviderKind, StreamEvent, ToolChoice};
use anyhow::{Result, bail};
use tokio::sync::mpsc;

// A previous summary is prepended to active messages, but its journal ID can
// be newer than the entire retained tail. Link it separately from the span.
fn compaction_sources(
    items: &[(String, ChatMessage)],
    has_summary: bool,
) -> (&str, &str, usize, Option<&str>) {
    let previous = has_summary.then(|| items[0].0.as_str());
    let first = usize::from(has_summary && items.len() > 1);
    (
        &items[first].0,
        &items[items.len() - 1].0,
        items.len() - first,
        previous,
    )
}

pub enum Recovery {
    /// Continue this original request.
    Continue(String),
    /// The answer was saved before the crash; only the final marker was missing.
    AlreadyAnswered(String, RunStatus),
    /// The journal cannot account for an in-process worker's outcome.
    Uncertain(String),
}

/// How a stored "user" message should be presented.
pub enum UserMessage<'a> {
    Request(&'a str),
    Shell {
        command: &'a str,
        output: &'a str,
    },
    /// Written by the harness for the model.
    Note(&'a str),
}

impl AgentRuntime {
    pub fn effective_compaction_model(&self) -> (String, &'static str) {
        crate::model_default::CompactionModel::resolve(
            self.compaction_model.as_deref(),
            &self.model,
        )
    }

    pub async fn compact(
        &mut self,
        provider: &ProviderClient,
        custom_instructions: Option<&str>,
    ) -> Result<String> {
        let active = self.session.active_messages_with_ids();
        if active.len() <= KEEP_RECENT_MESSAGES {
            bail!(
                "Session is too short to compact ({} messages).",
                active.len()
            );
        }
        let split_at = safe_split(&active, KEEP_RECENT_MESSAGES);
        anyhow::ensure!(
            split_at > 0,
            "No complete message group available to compact"
        );
        let to_summarize = &active[..split_at];
        let (first_id, last_id, span_len, previous_id) = compaction_sources(
            to_summarize,
            self.session.latest_compaction_summary().is_some(),
        );
        // Find entry index in full session.entries corresponding to first kept message
        let first_kept_id = active[split_at].0.as_str();
        let kept_from_index = self
            .session
            .entries
            .iter()
            .position(|e| e.id == first_kept_id)
            .unwrap_or(self.session.entries.len());

        let reason = if custom_instructions.is_some() {
            "manual"
        } else {
            "auto"
        };
        if self.subagent_mode == super::SubagentMode::Root && self.plugins.has_before_compact_hook()
        {
            match self
                .plugins
                .on_session_before_compact(
                    reason,
                    to_summarize.len(),
                    active.len(),
                    custom_instructions,
                    first_id,
                    last_id,
                )
                .await
            {
                crate::agent::plugins::CompactBeforeOutcome::Cancel { reason } => {
                    bail!("Compaction cancelled by plugin: {reason}");
                }
                crate::agent::plugins::CompactBeforeOutcome::CustomSummary {
                    plugin_id,
                    summary,
                } => {
                    let kept_paths =
                        kept_tail_file_paths(&self.cwd, &self.session.entries, kept_from_index);
                    let _ = self.flush_plugin_entries();
                    self.session.append(SessionPayload::Compaction {
                        summary: summary.clone(),
                        kept_from_index,
                        source_map: format!("{first_id}..{last_id}"),
                    })?;
                    provider.on_session_compacted(&self.session.session_id);
                    if let Some(trace) = &mut self.cache_trace {
                        trace.compacted = true;
                    }
                    self.views
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .retain_after_compaction(&kept_paths);
                    self.last_observed_ctx = None;
                    self.plugins
                        .on_session_compacted(reason, &summary, kept_from_index, true)
                        .await;
                    return Ok(format!(
                        "Compacted {} messages ({first_id}..{last_id}) with plugin {plugin_id}; kept {} recent messages.",
                        span_len,
                        active.len() - split_at
                    ));
                }
                crate::agent::plugins::CompactBeforeOutcome::Default => {}
            }
        }

        let focus_block = custom_instructions
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| format!("\n\nAdditional focus instructions from user:\n{s}"))
            .unwrap_or_default();

        let header = format!(
            "Summarize the following coding session segment ({} messages) for seamless continuation:{focus_block}\n\n",
            to_summarize.len()
        );
        let (raw, _) = self.effective_compaction_model();
        let active_model = self.model.clone();
        let main = (provider.kind(), active_model.as_str());
        let target = ProviderKind::split_qualified(&raw).unwrap_or((provider.kind(), &raw));
        self.compaction_usage = Default::default();
        let first = self
            .summarize(provider, target, &header, to_summarize, previous_id)
            .await;
        let (merged, history_refs, model) = match first {
            Ok((summary, refs)) => (summary, refs, raw),
            Err(err) if target != main => {
                // Rebuild the transcript for the main model's own window. Only a
                // validated result reaches the single journal append below.
                let (summary, refs) = self
                    .summarize(provider, main, &header, to_summarize, previous_id)
                    .await
                    .map_err(|fallback| {
                        anyhow::anyhow!(
                            "{raw} failed ({err}); fallback to {} failed ({fallback})",
                            main.1
                        )
                    })?;
                (summary, refs, format!("{} (fallback from {raw})", main.1))
            }
            Err(err) => return Err(err),
        };
        let mut source_map = format!(
            "## Source Map\n- Summarized span: {first_id}..{last_id} ({span_len} messages)"
        );
        // References listed there are not repeated here. Keep the way back to them.
        if let Some(previous_id) = previous_id {
            source_map.push_str(&format!(
                "\n- Previous summary, with its own references: history_ref({{\"entryId\": \"{previous_id}\"}})"
            ));
        }
        let refs_block = if history_refs.is_empty() {
            String::new()
        } else {
            format!(
                "\n\n## History References\nUse `history_ref` to recover verbatim outputs:\n{}",
                history_refs.join("\n")
            )
        };
        let kept_paths = kept_tail_file_paths(&self.cwd, &self.session.entries, kept_from_index);
        let invalidated = self
            .views
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .invalidated_after_compaction(&kept_paths);
        if !invalidated.is_empty() {
            let mut names: Vec<String> = invalidated
                .iter()
                .map(|p| p.strip_prefix(&self.cwd).unwrap_or(p).display().to_string())
                .collect();
            names.sort();
            let extra = names.len().saturating_sub(12);
            names.truncate(12);
            let suffix = if extra > 0 {
                format!(" (+{extra} more)")
            } else {
                String::new()
            };
            source_map.push_str(&format!(
                "\n- Re-read before editing (compacted out of live view): {}{suffix}",
                names.join(", ")
            ));
        }

        let mut final_summary = format!("{merged}\n\n{source_map}{refs_block}");
        // An idle /compact has no live evidence channel on the next turn.
        if !self.gate.armed
            && self.gate.enable_evidence
            && let Some(history) = self.gate.tracker.historical_checks()
        {
            final_summary.push_str("\n\n");
            final_summary.push_str(&history);
        }

        let _ = self.flush_plugin_entries();
        self.session.append(SessionPayload::Compaction {
            summary: final_summary.clone(),
            kept_from_index,
            source_map: format!("{first_id}..{last_id}"),
        })?;
        provider.on_session_compacted(&self.session.session_id);
        if let Some(trace) = &mut self.cache_trace {
            trace.compacted = true;
        }
        // Retain file views whose receipts remain verbatim in the kept tail, while
        // invalidating summarized-away views (preserving line_stamps for fast re-reads).
        self.views
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .retain_after_compaction(&kept_paths);
        self.last_observed_ctx = None;
        if self.subagent_mode == super::SubagentMode::Root {
            self.plugins
                .on_session_compacted(reason, &final_summary, kept_from_index, false)
                .await;
        }

        Ok(format!(
            "Compacted {} messages ({first_id}..{last_id}) with {model}; kept {} recent messages.",
            span_len,
            active.len() - split_at
        ))
    }

    async fn summarize(
        &mut self,
        provider: &ProviderClient,
        (kind, model): (ProviderKind, &str),
        header: &str,
        to_summarize: &[(String, ChatMessage)],
        previous_id: Option<&str>,
    ) -> Result<(String, Vec<String>)> {
        let window = if kind == provider.kind() && model == self.model {
            self.context_window
        } else {
            crate::model_default::ModelDefault::context_window_for(None, kind, model)
        };
        // Leave room for output, framing and local tokenizer error even when
        // the user selects a smaller summarizer than the active model.
        let output_tokens = (window / 4).clamp(1, 16_384);
        let budget = window.saturating_sub(
            output_tokens
                + window / 10
                + estimate_tokens(COMPACT_SYSTEM_PROMPT)
                + estimate_tokens(header)
                + 128,
        );
        anyhow::ensure!(
            budget > 0,
            "No input space in compaction model window; original context kept."
        );
        let crate::agent::context::CompactionTranscript {
            text: transcript,
            history_refs,
            requests,
        } = build_budgeted_transcript(to_summarize, previous_id, budget)?;
        let effort = crate::model_default::compaction_reasoning_effort(kind, model);
        let mut req = ChatRequest {
            session_id: format!("{}-compact", self.session.session_id),
            prompt_cache_key: None,
            model: model.to_owned(),
            system_prompt: COMPACT_SYSTEM_PROMPT.into(),
            messages: vec![ChatMessage::user(format!("{header}{transcript}"))],
            tools: Vec::new(),
            tool_choice: ToolChoice::Auto,
            // Reasoning models spend thinking tokens out of max_tokens; 4k often
            // cuts off compaction mid-summary before the visible text finishes.
            max_tokens: Some(output_tokens as u32),
            reasoning_effort: effort.clone(),
        };

        let active_provider = provider.for_kind(kind)?;
        let (draft, stream_res) = self
            .run_summary_request(&active_provider, kind, req.clone())
            .await;
        let (draft, stream_res) = match stream_res {
            Err(err) if effort.is_some() && is_reasoning_effort_unsupported(&err) => {
                // Backward compatibility: retry without reasoning_effort if an uncached
                // model/endpoint rejects the parameter.
                req.reasoning_effort = None;
                self.run_summary_request(&active_provider, kind, req).await
            }
            other => (draft, other),
        };
        stream_res?;

        let draft = draft.trim();
        if draft.is_empty() {
            bail!("Compaction model returned an empty summary; original context kept.");
        }
        if has_unclosed_fence(draft) {
            bail!(
                "Compaction summary had an unclosed Markdown code fence; cancelled and original context kept."
            );
        }

        let merged = merge_compaction(self.session.latest_compaction_summary(), draft, &requests)?;
        Ok((merged, history_refs))
    }

    async fn run_summary_request(
        &mut self,
        active_provider: &crate::provider::ProviderClient,
        kind: ProviderKind,
        req: ChatRequest,
    ) -> (String, Result<()>) {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let probe = self
            .cache_trace
            .as_ref()
            .map(|_| super::Probe::new(&req, kind, super::TraceKind::Summary));
        let mut retries = 0;
        let stream_res = active_provider
            .stream_chat(req, tx, probe.as_ref(), false)
            .await;
        let mut draft = String::new();
        let mut tool_err: Option<anyhow::Error> = None;
        while let Some(ev) = rx.recv().await {
            match ev {
                StreamEvent::TextDelta(t) => draft.push_str(&t),
                StreamEvent::Retry(_) => {
                    retries += 1;
                    draft.clear();
                }
                StreamEvent::Usage(u) => self.compaction_usage.add(&u),
                StreamEvent::ToolCallReady(_)
                | StreamEvent::AnthropicReplay(_)
                | StreamEvent::ResponsesReplay(_) => {}
                StreamEvent::ToolCallDone(_) => {
                    tool_err = Some(anyhow::anyhow!("Compactor returned a tool call"));
                }
                _ => {}
            }
        }
        let final_res = match (stream_res, tool_err) {
            (Ok(()), Some(e)) => Err(e),
            (res, _) => res,
        };
        if let (Some(trace), Some(probe)) = (&mut self.cache_trace, &probe) {
            self.telemetry.trace_summary(trace.record(
                probe,
                &self.actor_name,
                &self.compaction_usage,
                final_res.is_ok(),
                None,
                retries,
            ));
        }
        (draft, final_res)
    }

    pub fn estimate_current_context_tokens(&mut self) -> usize {
        let system_prompt = self.system_prompt();
        let raw_items = self.session.model_messages_with_ids();
        let mut messages: Vec<_> = raw_items.into_iter().map(|(_, message)| message).collect();
        if let Some(content) = self.constraints.render(self.subagent_mode) {
            messages.insert(0, ChatMessage::Harness { content });
        }
        let tools = self.active_tool_specs();
        estimate_request_tokens(&system_prompt, &messages, &tools)
    }

    /// Save a transition alongside the result that established it. Finishing
    /// a worker is not enough: collection, merge and verification must reach
    /// the journal before clearing this flag. Carry live workers across turns,
    /// but only consult snapshots within the current run.
    pub(super) fn snapshot_worker_collection(
        &self,
        records: &mut Vec<SessionPayload>,
        new_turn: bool,
    ) {
        let pending = self.channels.has_pending_workers();
        if new_turn && pending {
            records.push(SessionPayload::AsyncWorkers { pending });
            return;
        }
        let start = self.run_start(self.session.entries.len());
        let recorded = self.session.entries[start..]
            .iter()
            .rev()
            .find_map(|entry| match entry.payload {
                SessionPayload::AsyncWorkers { pending } => Some(pending),
                _ => None,
            })
            .unwrap_or(false);
        if pending != recorded {
            records.push(SessionPayload::AsyncWorkers { pending });
        }
    }

    pub fn recovery_prompt(&mut self, provider: ProviderKind) -> Result<Recovery> {
        self.log_was_torn = self.session.is_torn();
        self.session.begin_write()?;
        let run = self
            .session
            .entries
            .iter()
            .rev()
            .find_map(|e| match &e.payload {
                SessionPayload::Run {
                    status,
                    provider,
                    model,
                    turn_id,
                    ..
                } => Some((*status, *provider, model, turn_id)),
                _ => None,
            })
            .ok_or_else(|| anyhow::anyhow!("Session has no recoverable run"))?;
        anyhow::ensure!(
            matches!(run.0, RunStatus::Running | RunStatus::Interrupted),
            "Refusing to recover a {:?} turn",
            run.0
        );
        anyhow::ensure!(
            run.1 == provider && run.2 == &self.model,
            "Resume with -P {} -m {}",
            run.1.as_str(),
            run.2
        );
        if let Some(id) = run.3 {
            self.session.turn_id = uuid::Uuid::parse_str(id)?;
        }
        let start = self.run_start(self.session.entries.len());
        if uncertain_async_work(&self.session.entries[start..]) {
            // No worker state survives a restart, and a merge or verification
            // may already have run. Don't settle/replay calls or deliver the
            // provisional assistant text as an answer.
            let message = "Interrupted with uncollected async subagent work. Its outcome is unknown; inspect the workspace and start a new turn instead of replaying it.";
            self.record_run_with_details(
                provider,
                RunStatus::Interrupted,
                Some(message.into()),
                None,
            )?;
            return Ok(Recovery::Uncertain(message.into()));
        }
        let active = self.session.active_messages_with_ids();
        if let Some((
            id,
            ChatMessage::Assistant {
                content,
                tool_calls,
                ..
            },
        )) = active.last()
            && tool_calls.is_empty()
            && self.session.entries[start..].iter().any(|e| &e.id == id)
        {
            let answer = content.clone();
            let spent = self
                .session
                .entries
                .iter()
                .rev()
                .find_map(|e| match &e.payload {
                    SessionPayload::TurnBudget { budget } => Some(budget.final_only),
                    SessionPayload::Message {
                        message: ChatMessage::User { .. },
                    } => Some(false),
                    _ => None,
                });
            let status = if spent == Some(true) {
                RunStatus::BudgetExhausted
            } else {
                RunStatus::Completed
            };
            self.record_run(provider, status)?;
            return Ok(Recovery::AlreadyAnswered(answer, status));
        }
        settle_interrupted_calls(&mut self.session, OUTCOME_UNKNOWN)?;
        // Older builds wrote this notice as an actual user request. Ignore
        // those entries when locating the task, including across compactions.
        // Never cross backward into an already-finished previous turn.
        let (index, request) = self
            .session
            .entries
            .iter()
            .enumerate()
            .skip(start)
            .rev()
            .find_map(|(i, entry)| match &entry.payload {
                SessionPayload::Message {
                    message: ChatMessage::User { content, .. },
                } => {
                    if let Some(&last_req) = rolled_back_requests(content).last() {
                        Some((i, last_req.to_owned()))
                    } else if matches!(classify_user_message(content), UserMessage::Request(_))
                        || starts_turn(&self.session.entries, i)
                    {
                        Some((i, content.clone()))
                    } else {
                        None
                    }
                }
                _ => None,
            })
            .ok_or_else(|| anyhow::anyhow!("Missing original user request"))?;
        self.resume_entry = Some(index);
        Ok(Recovery::Continue(request))
    }

    pub(super) fn resume_request(&mut self, index: usize) -> String {
        self.gate.begin_request();
        let since = self.first_request_index(index);
        let mut notice = RECOVERY_NOTICE.to_owned();
        if let Some((status @ (RunStatus::Interrupted | RunStatus::Failed), Some(error))) = self
            .session
            .entries
            .iter()
            .rev()
            .find_map(|e| match &e.payload {
                SessionPayload::Run { status, error, .. } => Some((*status, error.as_deref())),
                _ => None,
            })
        {
            notice.push_str(&format!(
                "\nLast run ended as {status:?}: {}",
                compact_preview(error, 400)
            ));
        }
        if self.log_was_torn {
            notice.push_str("\nThe last log record was cut off by the crash and set aside. What it described may have happened.");
        }
        if self.gate.enable_evidence {
            self.gate
                .tracker
                .restore_records(&self.session.entries[since..], &self.cwd);
            if let Some(update) = self.gate.tracker.recovery_update(&self.cwd) {
                notice.push('\n');
                notice.push_str(&update);
            }
        }
        notice
    }

    pub(super) fn record_run(&mut self, provider: ProviderKind, status: RunStatus) -> Result<()> {
        self.record_run_with_details(provider, status, None, None)
    }

    #[cfg(test)]
    pub(super) fn record_run_with_error(
        &mut self,
        provider: ProviderKind,
        status: RunStatus,
        error: Option<String>,
    ) -> Result<()> {
        self.record_run_with_details(provider, status, error, None)
    }

    pub(super) fn record_run_with_details(
        &mut self,
        provider: ProviderKind,
        status: RunStatus,
        error: Option<String>,
        telemetry: Option<serde_json::Value>,
    ) -> Result<()> {
        let error = error
            .map(|raw| {
                let trimmed = raw.trim();
                let max_chars = 2_000;
                if trimmed.chars().count() > max_chars {
                    let mut out: String = trimmed.chars().take(max_chars).collect();
                    out.push('…');
                    out
                } else {
                    trimmed.to_string()
                }
            })
            .filter(|s| !s.is_empty());
        self.session.append(SessionPayload::Run {
            turn_id: Some(self.session.turn_id.to_string()),
            status,
            provider,
            model: self.model.clone(),
            error,
            telemetry,
            line_stamps: if status == RunStatus::Completed
                && self.subagent_mode == super::SubagentMode::Root
            {
                self.views
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .line_stamps()
            } else {
                Vec::new()
            },
        })?;
        Ok(())
    }
}

fn uncertain_async_work(entries: &[SessionEntry]) -> bool {
    // Cover a torn start batch: the call may have executed with no receipt.
    // For older journals that lack bookkeeping, a harness-generated start
    // receipt is evidence of a launch but not proof of durable collection.
    let mut starts = std::collections::HashSet::new();
    // A second start in the same tool batch can be dispatched after the
    // last snapshot even though both calls were journaled before it.
    let mut pending = false;
    for entry in entries {
        if let SessionPayload::AsyncWorkers { pending: snapshot } = entry.payload {
            pending = snapshot;
        }
        let SessionPayload::Message { message } = &entry.payload else {
            continue;
        };
        match message {
            ChatMessage::Assistant { tool_calls, .. } => {
                for call in tool_calls.iter().filter(|c| c.name == "subagent") {
                    if serde_json::from_str::<serde_json::Value>(&call.arguments).is_ok_and(
                        |args| {
                            args["action"]
                                .as_str()
                                .is_some_and(|s| s.trim().eq_ignore_ascii_case("start"))
                        },
                    ) {
                        starts.insert(&call.id);
                    }
                }
            }
            ChatMessage::Tool {
                tool_call_id,
                tool_name,
                content,
                ..
            } if tool_name == "subagent"
                && starts.remove(tool_call_id)
                && serde_json::from_str::<serde_json::Value>(content)
                    .is_ok_and(|receipt| receipt["status"] == "started") =>
            {
                pending = true;
            }
            _ => {}
        }
    }
    pending || !starts.is_empty()
}

/// A user request, steered interjection, or a job/alarm wake that starts a turn
/// (as opposed to joining an already-running turn).
pub(super) fn starts_turn(entries: &[SessionEntry], index: usize) -> bool {
    let Some(SessionPayload::Message {
        message: ChatMessage::User { content, .. },
    }) = entries.get(index).map(|e| &e.payload)
    else {
        return false;
    };
    let is_direct_request = matches!(classify_user_message(content), UserMessage::Request(_));
    let followed_by_run = entries.get(index + 1).is_some_and(|e| {
        matches!(
            e.payload,
            SessionPayload::Run {
                status: RunStatus::Running,
                ..
            }
        )
    });
    let legacy_auto_cp = index.checked_sub(1).is_some_and(|i| {
        matches!(
            entries[i].payload,
            SessionPayload::Checkpoint { auto: true, .. }
        )
    });
    is_direct_request || followed_by_run || legacy_auto_cp
}

pub(crate) fn rolled_back_requests(content: &str) -> Vec<&str> {
    if !content.starts_with(ROLLED_BACK) {
        return Vec::new();
    }
    content
        .split(super::ORIGINAL_REQUEST)
        .skip(1)
        .filter(|s| !s.is_empty())
        .collect()
}

pub(crate) fn is_async_notice(content: &str) -> bool {
    content.starts_with(jobs::NOTICE)
        || content.starts_with(schedule::NOTICE)
        || content.starts_with(CHANNEL_WAKEUP_NOTICE)
}

pub fn classify_user_message(content: &str) -> UserMessage<'_> {
    if let Some(rest) = content.strip_prefix(USER_SHELL) {
        let rest = rest.trim_start().strip_prefix("$ ").unwrap_or(rest);
        let (command, output) = rest.split_once('\n').unwrap_or((rest, ""));
        return UserMessage::Shell { command, output };
    }
    if is_async_notice(content) || content.starts_with(ROLLED_BACK) || content == RECOVERY_NOTICE {
        return UserMessage::Note(content);
    }
    UserMessage::Request(content)
}

/// For calls whose harness died. Stop whatever they left running first, so the
/// state inspected next is the state that stays.
pub(super) fn settle_interrupted_calls(
    session: &mut SessionStore,
    placeholder: &str,
) -> Result<()> {
    // A missing tool result can belong to a live writer. Claim the session and
    // verify its on-disk revision before touching any of its processes.
    session.begin_write()?;
    let stopped: usize = dangling_tool_calls(session)
        .iter()
        .filter(|(_, name)| name == "bash")
        .map(|(id, _)| stop_orphans(&call_marker(&session.path, id)))
        .sum();
    if stopped == 0 {
        return close_dangling_tool_calls(session, placeholder);
    }
    close_dangling_tool_calls(
        session,
        &format!(
            "{placeholder} {stopped} leftover process(es) of the interrupted command were stopped."
        ),
    )
}

pub(super) fn dangling_tool_calls(session: &SessionStore) -> Vec<(String, String)> {
    let active = session.active_messages_with_ids();
    let mut answered = std::collections::HashSet::new();
    let mut dangling: Vec<(String, String)> = Vec::new();
    for (_, msg) in active.iter().rev() {
        match msg {
            ChatMessage::Tool { tool_call_id, .. } => {
                answered.insert(tool_call_id.clone());
            }
            ChatMessage::Assistant { tool_calls, .. } => {
                for tc in tool_calls {
                    if !answered.contains(&tc.id) {
                        dangling.push((tc.id.clone(), tc.name.clone()));
                    }
                }
                break;
            }
            ChatMessage::Harness { .. } => continue,
            ChatMessage::User { .. } => break,
        }
    }
    dangling
}

pub(super) fn close_dangling_tool_calls(
    session: &mut SessionStore,
    placeholder: &str,
) -> Result<()> {
    for (tool_call_id, tool_name) in dangling_tool_calls(session) {
        session.append(SessionPayload::Message {
            message: ChatMessage::Tool {
                process: None,
                tool_call_id,
                tool_name,
                content: placeholder.into(),
                is_error: true,
                images: Vec::new(),
            },
        })?;
    }
    Ok(())
}

pub(super) fn compact_preview(s: &str, max_chars: usize) -> String {
    if max_chars == 0 {
        return String::new();
    }
    let one_line: String = s
        .chars()
        .map(|c| {
            if c == '\n' || c == '\r' || c == '\t' {
                ' '
            } else {
                c
            }
        })
        .collect();
    let chars: Vec<char> = one_line.chars().collect();
    if chars.len() > max_chars {
        let mut out: String = chars[..max_chars - 1].iter().collect();
        out.push('…');
        out
    } else {
        one_line
    }
}

fn is_reasoning_effort_unsupported(err: &anyhow::Error) -> bool {
    let msg = format!("{err:#}").to_ascii_lowercase();
    let mentions_effort = msg.contains("reasoning_effort")
        || msg.contains("reasoning effort")
        || msg.contains("thinking")
        || msg.contains("effort");
    let is_param_rejection = msg.contains("400")
        || msg.contains("422")
        || msg.contains("unsupported")
        || msg.contains("invalid")
        || msg.contains("unknown parameter")
        || msg.contains("unrecognized");
    mentions_effort && is_param_rejection
}

/// Collect canonical paths whose `read` or `edit` receipts remain verbatim in
/// `entries[kept_from_index..]` after compaction.
fn kept_tail_file_paths(
    cwd: &std::path::Path,
    entries: &[SessionEntry],
    kept_from_index: usize,
) -> std::collections::HashSet<std::path::PathBuf> {
    let mut paths = std::collections::HashSet::new();
    for (offset, entry) in entries[kept_from_index..].iter().enumerate() {
        let SessionPayload::Message {
            message:
                ChatMessage::Tool {
                    tool_name,
                    tool_call_id,
                    content,
                    is_error: false,
                    ..
                },
        } = &entry.payload
        else {
            continue;
        };
        let entry_idx = kept_from_index + offset;
        match tool_name.as_str() {
            "read" => {
                if let Some(first_line) = content.lines().next()
                    && let Some(rest) = first_line.strip_prefix("File: ")
                    && let Some((raw, _)) = rest.rsplit_once(" (")
                {
                    paths.insert(crate::agent::tools::resolve_path(cwd, raw));
                }
            }
            "edit" | "write" => {
                if let Some(args) = crate::agent::session::receipt_args(
                    &entries[..entry_idx],
                    tool_name,
                    tool_call_id,
                ) {
                    if let Some(raw) = args.get("path").and_then(|v| v.as_str()) {
                        paths.insert(crate::agent::tools::resolve_path(cwd, raw));
                    }
                    if let Some(files) = args.get("files").and_then(|v| v.as_array()) {
                        for item in files {
                            if let Some(raw) = item.get("path").and_then(|v| v.as_str()) {
                                paths.insert(crate::agent::tools::resolve_path(cwd, raw));
                            }
                        }
                    }
                }
            }
            _ => {}
        }
    }
    paths
}

#[cfg(test)]
mod source_tests {
    use super::*;

    #[test]
    fn previous_summary_is_a_separate_link_not_the_start_of_the_message_range() {
        let items = ["e_35", "e_28", "e_34"].map(|id| (id.to_owned(), ChatMessage::user("text")));
        assert_eq!(
            compaction_sources(&items, true),
            ("e_28", "e_34", 2, Some("e_35"))
        );
        assert_eq!(
            compaction_sources(&items[1..], false),
            ("e_28", "e_34", 2, None)
        );
        assert_eq!(
            compaction_sources(&items[..1], true),
            ("e_35", "e_35", 1, Some("e_35"))
        );
    }

    #[test]
    fn detects_unsupported_reasoning_effort_errors_only() {
        assert!(is_reasoning_effort_unsupported(&anyhow::anyhow!(
            "HTTP 400: unsupported parameter reasoning_effort"
        )));
        assert!(is_reasoning_effort_unsupported(&anyhow::anyhow!(
            "422 Unprocessable Entity: invalid thinking effort value"
        )));
        assert!(!is_reasoning_effort_unsupported(&anyhow::anyhow!(
            "HTTP 429: rate limit exceeded"
        )));
        assert!(!is_reasoning_effort_unsupported(&anyhow::anyhow!(
            "HTTP 500: internal server error"
        )));
    }
}
