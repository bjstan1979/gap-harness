use crate::agent::runner::AgentEvent;
use crate::agent::session::RunStatus;
use crate::agent::tool::Tool;
use crate::tui::app::{AgentUiState, AppState, UiBlock};
use std::time::Instant;

impl AppState {
    fn interrupt_tools(&mut self, update: impl Fn(&mut String)) {
        let mut earliest = usize::MAX;
        for (idx, block) in self.blocks.iter_mut().enumerate().rev() {
            match block {
                UiBlock::Tool {
                    done,
                    is_error,
                    output,
                    started_at,
                    elapsed_ms,
                    ..
                } if !*done => {
                    *done = true;
                    *is_error = true;
                    update(output);
                    if let Some(st) = started_at.take() {
                        *elapsed_ms = Some(st.elapsed().as_millis() as u64);
                    }
                    earliest = earliest.min(idx);
                }
                UiBlock::User(_) => break,
                _ => {}
            }
        }
        if earliest != usize::MAX {
            self.mark_transcript_dirty(earliest);
        }
    }

    pub fn apply_agent_event(&mut self, ev: AgentEvent) {
        if !matches!(
            ev,
            AgentEvent::Retry(_)
                | AgentEvent::Alarms(_)
                | AgentEvent::Plan(_)
                | AgentEvent::SubagentUpdate(_)
                | AgentEvent::GapStatus(_)
                | AgentEvent::Usage { .. }
                | AgentEvent::CompactionUsage(_)
        ) {
            self.status_note = None;
        }
        match ev {
            AgentEvent::CompactionUsage(_) | AgentEvent::StepCommitted => {}
            AgentEvent::SubagentUpdate(activity) => {
                self.apply_subagent_update(activity);
            }
            AgentEvent::ToolProgress { id, tail } => {
                if let Some((
                    idx,
                    UiBlock::Tool {
                        output,
                        done: false,
                        ..
                    },
                )) = self
                    .blocks
                    .iter_mut()
                    .enumerate()
                    .rev()
                    .find(|(_, b)| matches!(b, UiBlock::Tool { id: tid, .. } if tid == &id))
                {
                    *output = tail;
                    self.mark_transcript_dirty(idx);
                }
            }
            AgentEvent::TextDelta(t) => {
                self.ui_state = AgentUiState::Working;
                if let Some(UiBlock::Assistant { text, .. }) = self.blocks.last_mut() {
                    text.push_str(&t);
                    self.mark_transcript_dirty(self.blocks.len() - 1);
                } else {
                    self.blocks.push(UiBlock::Assistant {
                        text: t,
                        thinking: String::new(),
                    });
                }
            }
            AgentEvent::ThinkingDelta(t) => {
                self.ui_state = AgentUiState::Thinking;
                if let Some(UiBlock::Assistant { thinking, .. }) = self.blocks.last_mut() {
                    thinking.push_str(&t);
                    self.mark_transcript_dirty(self.blocks.len() - 1);
                } else {
                    self.blocks.push(UiBlock::Assistant {
                        text: String::new(),
                        thinking: t,
                    });
                }
            }
            AgentEvent::ToolCallStart { id, name, args, .. } => {
                self.mounted_tools.insert(name.clone());
                self.ui_state = AgentUiState::ToolUse(name.clone());
                // The empty reply that announced this call has served its purpose.
                if matches!(
                    self.blocks.last(),
                    Some(UiBlock::Assistant { text, thinking })
                        if text.is_empty() && thinking.is_empty()
                ) {
                    self.blocks.pop();
                    self.mark_transcript_dirty(self.blocks.len().saturating_sub(1));
                }
                self.blocks.push(UiBlock::Tool {
                    id,
                    name,
                    args,
                    output: String::new(),
                    done: false,
                    is_error: false,
                    started_at: Some(Instant::now()),
                    elapsed_ms: None,
                });
            }
            AgentEvent::ToolCallEnd {
                id,
                name,
                is_error,
                output,
                ..
            } => {
                let entry = self.tool_stats.entry(name.clone()).or_default();
                entry.calls = entry.calls.saturating_add(1);
                if is_error {
                    entry.fails = entry.fails.saturating_add(1);
                }
                entry.last_used = Some(Instant::now());
                if name == Tool::ToolSearch.name() && !is_error {
                    for tool in Tool::ALL {
                        let needle = format!("`{}`", tool.name());
                        if output.contains(&needle) {
                            self.mounted_tools.insert(tool.name().to_owned());
                        }
                    }
                }
                if let Some((
                    idx,
                    UiBlock::Tool {
                        done,
                        is_error: err,
                        output: shown,
                        started_at,
                        elapsed_ms,
                        ..
                    },
                )) = self
                    .blocks
                    .iter_mut()
                    .enumerate()
                    .rev()
                    .find(|(_, b)| matches!(b, UiBlock::Tool { id: tid, .. } if tid == &id))
                {
                    *done = true;
                    *err = is_error;
                    *shown = output;
                    *elapsed_ms = started_at.map(|s| s.elapsed().as_millis() as u64);
                    self.mark_transcript_dirty(idx);
                } else {
                    self.blocks.push(UiBlock::Tool {
                        id,
                        name,
                        args: serde_json::Value::Null,
                        output,
                        done: true,
                        is_error,
                        started_at: None,
                        elapsed_ms: None,
                    });
                }
                // Completion order can differ from start order. Keep showing an
                // unfinished tool until the last in-flight call has reported.
                let pending = self.blocks.iter().rev().find_map(|block| match block {
                    UiBlock::Tool {
                        name, done: false, ..
                    } => Some(name.clone()),
                    _ => None,
                });
                self.ui_state = match pending.as_deref() {
                    Some(name) => AgentUiState::ToolUse(name.to_owned()),
                    None => {
                        self.blocks.push(UiBlock::Assistant {
                            text: String::new(),
                            thinking: String::new(),
                        });
                        AgentUiState::Working
                    }
                };
            }
            AgentEvent::Usage {
                usage,
                est_context_tokens,
            } => {
                self.total_output_tokens =
                    self.total_output_tokens.saturating_add(usage.output_tokens);
                self.usage = usage;
                self.est_context_tokens = est_context_tokens;
            }
            AgentEvent::Alarms(alarms) => self.alarms = alarms,
            AgentEvent::Plan(plan) => self.plan = plan,
            AgentEvent::GapStatus(s) => {
                self.gap_status = s;
            }
            AgentEvent::Steered(text) => {
                self.interrupt_tools(|output| {
                    *output = "Interrupted by immediate user message.".into()
                });
                self.set_last_request(&text);
                self.blocks.push(UiBlock::User(text));
                self.blocks.push(UiBlock::Assistant {
                    text: String::new(),
                    thinking: String::new(),
                });
                self.ui_state = AgentUiState::Working;
                self.turn_started_at = Some(Instant::now());
                self.auto_scroll = true;
            }
            AgentEvent::Retry(note) => {
                // What arrived so far belongs to a discarded response.
                if let Some(UiBlock::Assistant { text, thinking }) = self.blocks.last_mut() {
                    text.clear();
                    thinking.clear();
                    self.mark_transcript_dirty(self.blocks.len() - 1);
                } else {
                    self.push_waiting();
                }
                self.status_note = Some(note);
            }
            AgentEvent::TurnDone { status } => {
                let aborted = status != RunStatus::Completed;
                self.busy = false;
                let took = self
                    .turn_started_at
                    .take()
                    .map(|at| at.elapsed().as_millis() as u64);
                if let Some(ms) = took {
                    self.last_turn_elapsed_ms = Some(ms);
                }
                if matches!(
                    self.blocks.last(),
                    Some(UiBlock::Assistant { text, thinking })
                        if text.is_empty() && thinking.is_empty()
                ) {
                    self.blocks.pop();
                }
                if !self.blocks.is_empty() {
                    self.mark_transcript_dirty(self.blocks.len() - 1);
                }
                if let Some(ms) = took.filter(|ms| *ms >= 5_000 && !aborted) {
                    self.push_system(format!("Worked for {}", crate::tui::text::duration(ms)));
                }
                if aborted {
                    self.interrupt_tools(|output| output.push_str("\nAborted."));
                }
                if !self.has_running_subagents() {
                    self.clear_subagent_rows();
                }
                if !matches!(self.ui_state, AgentUiState::Error) {
                    self.ui_state = AgentUiState::Ready;
                }
                if aborted {
                    use crate::agent::runner::ErrorKind;
                    match status {
                        RunStatus::BudgetExhausted => {
                            self.push_error(ErrorKind::Budget, "Turn budget exhausted.")
                        }
                        RunStatus::Interrupted => self.push_error(
                            ErrorKind::Connection,
                            "Connection interrupted. The unfinished reply was not kept.",
                        ),
                        RunStatus::Failed => self.push_error(ErrorKind::Other, "Turn failed."),
                        _ => self.push_system("Turn stopped."),
                    }
                }
            }
            AgentEvent::Telemetry(_) | AgentEvent::ExecutionTiming { .. } => {}
            AgentEvent::Error { kind, message } => {
                self.ui_state = AgentUiState::Error;
                self.push_error(kind, format!("Error: {message}"));
            }
        }
    }
}
