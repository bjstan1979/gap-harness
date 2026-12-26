use super::{
    AgentRuntime, COMPACT_SYSTEM_PROMPT, KEEP_RECENT_MESSAGES, OUTCOME_UNKNOWN, RECOVERY_NOTICE,
    USER_SHELL,
};

/// Legacy rollback note prefix preserved for reading older sessions cleanly.
pub(crate) const ROLLED_BACK: &str = "[checkpoint rollback completed] ";
/// Prefix for reactive 0-token async channel wakeups so they are never mistaken for user requests.
pub(crate) const CHANNEL_WAKEUP_NOTICE: &str = "[Channel wakeup]";
use crate::agent::context::{
    build_compaction_transcript, estimate_request_tokens, has_unclosed_fence, merge_compaction,
    safe_split,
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
        if let Some(m) = self
            .compaction_model
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return (m.to_string(), "session (/compact-model)");
        }
        if let Ok(v) = std::env::var("GAP_COMPACTION_MODEL") {
            let trimmed = v.trim();
            if !trimmed.is_empty() {
                return (trimmed.to_string(), "env (GAP_COMPACTION_MODEL)");
            }
        }
        (self.model.clone(), "active model")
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

        let crate::agent::context::CompactionTranscript {
            text: transcript,
            history_refs,
            requests,
        } = build_compaction_transcript(to_summarize, previous_id);
        let (raw_model, _) = self.effective_compaction_model();
        let (override_provider, model) =
            match crate::provider::types::ProviderKind::split_qualified(&raw_model) {
                Some((kind, id)) if kind != provider.kind() => {
                    (Some(provider.for_kind(kind)?), id.to_owned())
                }
                Some((_, id)) => (None, id.to_owned()),
                None => (None, raw_model),
            };
        let active_provider = override_provider.as_ref().unwrap_or(provider);
        let focus_block = custom_instructions
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| format!("\n\nAdditional focus instructions from user:\n{s}"))
            .unwrap_or_default();

        let req = ChatRequest {
            session_id: format!("{}-compact", self.session.session_id),
            model: model.clone(),
            system_prompt: COMPACT_SYSTEM_PROMPT.into(),
            messages: vec![ChatMessage::user(format!(
                "Summarize the following coding session segment ({} messages) for seamless continuation:{focus_block}\n\n{transcript}",
                to_summarize.len()
            ))],
            tools: Vec::new(),
            tool_choice: ToolChoice::Auto,
            // Reasoning models spend thinking tokens out of max_tokens; 4k often
            // cuts off compaction mid-summary before the visible text finishes.
            max_tokens: Some(16_384),
            reasoning_effort: None,
        };

        self.compaction_usage = Default::default();
        let (tx, mut rx) = mpsc::unbounded_channel();
        let stream_res = active_provider.stream_chat(req, tx).await;
        let mut draft = String::new();
        while let Some(ev) = rx.recv().await {
            match ev {
                StreamEvent::TextDelta(t) => draft.push_str(&t),
                StreamEvent::Retry(_) => draft.clear(),
                StreamEvent::Usage(u) => self.compaction_usage.add(&u),
                StreamEvent::ToolCallReady(_) => {}
                StreamEvent::ToolCallDone(_) => bail!("Compactor returned a tool call"),
                _ => {}
            }
        }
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
        let mut source_map = format!(
            "## Source Map\n- Summarized span: {first_id}..{last_id} ({} messages, {} pruned tool stubs)",
            span_len,
            self.pruner.pruned_count()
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
            let kept: Vec<&String> = history_refs.iter().rev().take(40).rev().collect();
            let lines: Vec<String> = kept.into_iter().cloned().collect();
            format!(
                "\n\n## History References\nUse `history_ref` to recover verbatim outputs:\n{}",
                lines.join("\n")
            )
        };
        let final_summary = format!("{merged}\n\n{source_map}{refs_block}");

        // Find entry index in full session.entries corresponding to first kept message
        let first_kept_id = active[split_at].0.as_str();
        let kept_from_index = self
            .session
            .entries
            .iter()
            .position(|e| e.id == first_kept_id)
            .unwrap_or(self.session.entries.len());

        self.session.append(SessionPayload::Compaction {
            summary: final_summary,
            kept_from_index,
            source_map: format!("{first_id}..{last_id}"),
        })?;
        // Invalidate file views and token calibration after compaction (matching pi-agent-edit stale-read contract)
        self.views.lock().unwrap_or_else(|e| e.into_inner()).clear();
        self.last_observed_ctx = None;

        Ok(format!(
            "Compacted {} messages ({first_id}..{last_id}) with {model}; kept {} recent messages.",
            span_len,
            active.len() - split_at
        ))
    }

    pub fn estimate_current_context_tokens(&mut self) -> usize {
        let system_prompt = self.system_prompt();
        let raw_items = self.session.active_messages_with_ids();
        let mut messages = self.pruner.prepare_messages(&raw_items);
        if let Some(content) = self.constraints.render(self.subagent_mode) {
            messages.insert(0, ChatMessage::Harness { content });
        }
        let tools = self.active_tool_specs();
        estimate_request_tokens(&system_prompt, &messages, &tools)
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
        let active = self.session.active_messages_with_ids();
        if let Some((
            _,
            ChatMessage::Assistant {
                content,
                tool_calls,
                ..
            },
        )) = active.last()
            && tool_calls.is_empty()
        {
            let answer = content.clone();
            let spent = self
                .session
                .entries
                .iter()
                .rev()
                .find_map(|e| match &e.payload {
                    SessionPayload::TurnBudget { budget } => Some(budget.final_only),
                    SessionPayload::Review { progress } => Some(progress.final_only),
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
        let start = self.run_start(self.session.entries.len());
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

    pub(super) fn persist_review(&mut self) -> Result<()> {
        if let Some(progress) = self.gate.review_progress() {
            self.session.append(SessionPayload::Review { progress })?;
        }
        Ok(())
    }

    pub(super) fn resume_request(&mut self, index: usize) -> String {
        self.gate.begin_request();
        // Evidence reaches back to the start of the work, the review budget only
        // to the latest request: both as if nothing had been interrupted.
        let since = self.first_request_index(index);
        let entries = &self.session.entries[index + 1..];
        let progress = entries.iter().rev().find_map(|e| match &e.payload {
            SessionPayload::Review { progress } => Some(progress.clone()),
            _ => None,
        });
        if let Some(state) = progress {
            self.gate.restore_review(state);
        } else if entries.iter().any(|e| {
            matches!(&e.payload, SessionPayload::Message {
            message: ChatMessage::Tool { tool_name, .. }
        } if tool_name == "gap_review")
        }) {
            // Old logs do not prove how much budget remains.
            self.gate.restore_review(crate::gap::gate::ReviewProgress {
                calls: 0,
                limit: 0,
                deadline_ms: 0,
                final_only: true,
                output_tokens: 0,
                output_token_limit: 0,
            });
        }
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
            if let Some(update) = self.gate.tracker.review_update(&self.cwd) {
                notice.push('\n');
                notice.push_str(&update);
            }
        }
        notice
    }

    pub(super) fn record_run(&mut self, provider: ProviderKind, status: RunStatus) -> Result<()> {
        self.record_run_with_error(provider, status, None)
    }

    pub(super) fn record_run_with_error(
        &mut self,
        provider: ProviderKind,
        status: RunStatus,
        error: Option<String>,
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
        })?;
        Ok(())
    }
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

pub fn classify_user_message(content: &str) -> UserMessage<'_> {
    if let Some(rest) = content.strip_prefix(USER_SHELL) {
        let rest = rest.trim_start().strip_prefix("$ ").unwrap_or(rest);
        let (command, output) = rest.split_once('\n').unwrap_or((rest, ""));
        return UserMessage::Shell { command, output };
    }
    if content.starts_with(jobs::NOTICE)
        || content.starts_with(schedule::NOTICE)
        || content.starts_with(ROLLED_BACK)
        || content.starts_with(CHANNEL_WAKEUP_NOTICE)
        || content == RECOVERY_NOTICE
    {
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
}
