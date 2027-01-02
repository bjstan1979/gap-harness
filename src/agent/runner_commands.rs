use super::recovery::compact_preview;
use super::{AgentEvent, AgentRuntime, USER_SHELL};
use crate::agent::schedule::{self, Alarm};
use crate::agent::session::{RunStatus, SessionPayload};
use crate::agent::shell::{call_marker, run as run_shell};
use crate::agent::tools::resolve_path;
use crate::agent::undo::{UndoOutcome, UndoSummary};
use crate::gap::prompt::GapState;
use crate::provider::types::ChatMessage;
use anyhow::Result;
use tokio::sync::{mpsc, watch};

impl AgentRuntime {
    pub fn set_goal(&mut self, next: Option<GapState>) -> Result<()> {
        self.session.append(SessionPayload::GapState {
            state: next.clone(),
        })?;
        self.goal = next;
        Ok(())
    }

    pub fn handle_gap_command(&mut self, arg: &str) -> String {
        let arg = arg.trim();
        if arg.is_empty() || arg == "status" {
            let goal_desc = self
                .goal
                .as_ref()
                .map(|g| {
                    let s: String = g.goal.chars().take(100).collect();
                    format!("{s} ({})", g.source)
                })
                .unwrap_or_else(|| "none".into());
            format!("{} | goal: {goal_desc}", self.gap_status_label())
        } else if arg == "clear" {
            match self.set_goal(None) {
                Ok(()) => "Cleared long-term goal.".into(),
                Err(e) => format!("Cannot save goal: {e}"),
            }
        } else {
            match crate::gap::prompt::load_goal_text(arg, &self.cwd) {
                Ok(state) => match self.set_goal(Some(state)) {
                    Ok(()) => "Long-term goal updated (applies from the next request).".into(),
                    Err(e) => format!("Cannot save goal: {e}"),
                },
                Err(e) => format!("Error: {e}"),
            }
        }
    }

    pub fn undo_entries(&self) -> Vec<UndoSummary> {
        self.undo.lock().unwrap_or_else(|e| e.into_inner()).list()
    }

    /// `/undo [list|N|<path>|--force]` — file-level undo for recent `write`/`edit` calls.
    pub fn handle_undo_command(&mut self, arg: &str) -> String {
        let arg = arg.trim();
        if arg == "list" || arg == "status" {
            return self
                .undo
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .format_list(&self.cwd);
        }
        let mut force = false;
        let mut tokens: Vec<&str> = Vec::new();
        for tok in arg.split_whitespace() {
            if matches!(tok, "--force" | "-f") {
                force = true;
            } else {
                tokens.push(tok);
            }
        }
        let outcome = if tokens.is_empty() {
            self.undo
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .undo(None, 1, force)
        } else if tokens.len() == 1
            && let Ok(n) = tokens[0].parse::<usize>()
        {
            self.undo
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .undo(None, n.clamp(1, 20), force)
        } else if tokens.len() == 1
            && let Some(id_str) = tokens[0].strip_prefix('#')
            && let Ok(id) = id_str.parse::<u64>()
        {
            self.undo
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .undo_by_id(id, force)
        } else {
            let target = resolve_path(&self.cwd, &tokens.join(" "));
            self.undo
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .undo(Some(&target), 1, force)
        };
        if let Some(out) = UndoOutcome::completed(&outcome) {
            self.views.lock().unwrap_or_else(|e| e.into_inner()).clear();
            let touched: Vec<_> = out.touched_paths().map(|p| p.to_path_buf()).collect();
            self.gate.tracker.on_files_undone(&touched, &self.cwd);
        }
        match outcome {
            Ok(out) => out.format_summary(),
            Err(e) => format!("Undo failed: {e:#}"),
        }
    }

    fn model_overrides(&self) -> crate::agent::subagent::ModelOverrides<'_> {
        crate::agent::subagent::ModelOverrides {
            global: self.subagent_models.subagent.as_deref(),
            worker: self.subagent_models.worker.as_deref(),
            fast: self.subagent_models.fast.as_deref(),
        }
    }
    pub fn effective_subagent_model(&self) -> (String, &'static str) {
        self.model_overrides()
            .resolve(super::SubagentMode::Root, &self.model)
    }

    pub fn effective_worker_model(&self) -> (String, &'static str) {
        self.model_overrides()
            .resolve(super::SubagentMode::Worker, &self.model)
    }

    pub fn effective_fast_model(&self) -> (String, &'static str) {
        self.model_overrides()
            .resolve(super::SubagentMode::Explore, &self.model)
    }

    pub fn format_subagent_models_status(&self) -> String {
        let (all_m, all_src) = self.effective_subagent_model();
        let (worker_m, worker_src) = self.effective_worker_model();
        let (fast_m, fast_src) = self.effective_fast_model();
        let all_e = self
            .subagent_models
            .effective_effort(super::SubagentMode::Root)
            .unwrap_or("inherit");
        let worker_e = self
            .subagent_models
            .effective_effort(super::SubagentMode::Worker)
            .unwrap_or("inherit");
        let fast_e = self
            .subagent_models
            .effective_effort(super::SubagentMode::Explore)
            .unwrap_or("inherit");
        format!(
            "Subagent models:\n  All (fallback): {all_m} ({all_src}) · thinking: {all_e}\n  Worker:         {worker_m} ({worker_src}) · thinking: {worker_e}\n  Explore (fast): {fast_m} ({fast_src}) · thinking: {fast_e}"
        )
    }

    pub fn handle_subagent_model_command(&mut self, arg: &str) -> String {
        let arg = arg.trim();
        if arg.is_empty() || arg == "status" {
            self.format_subagent_models_status()
        } else if matches!(arg, "clear all" | "reset all") {
            self.subagent_models = Default::default();
            format!(
                "Cleared all custom subagent models.\n{}",
                self.format_subagent_models_status()
            )
        } else if matches!(arg, "clear" | "reset" | "default" | "off") {
            self.subagent_models.subagent = None;
            let (eff, src) = self.effective_subagent_model();
            format!("Cleared global subagent model; fallback now uses {eff} ({src}).")
        } else {
            self.subagent_models.subagent = Some(arg.to_string());
            format!("Global subagent model set to {arg}")
        }
    }

    pub fn handle_worker_model_command(&mut self, arg: &str) -> String {
        let arg = arg.trim();
        if arg.is_empty() || arg == "status" {
            let (eff, src) = self.effective_worker_model();
            format!("Worker subagent model: {eff} ({src})")
        } else if matches!(arg, "clear" | "reset" | "default" | "off") {
            self.subagent_models.worker = None;
            let (eff, src) = self.effective_worker_model();
            format!("Cleared custom worker model; worker subagents now use {eff} ({src}).")
        } else if arg.eq_ignore_ascii_case("parent") {
            self.subagent_models.worker = Some("parent".into());
            format!(
                "Worker subagent model pinned to active parent model ({}).",
                self.model
            )
        } else {
            self.subagent_models.worker = Some(arg.to_string());
            format!("Worker subagent model set to {arg}")
        }
    }

    pub fn handle_fast_model_command(&mut self, arg: &str) -> String {
        let arg = arg.trim();
        if arg.is_empty() || arg == "status" {
            let (eff, src) = self.effective_fast_model();
            format!("Fast explore subagent model: {eff} ({src})")
        } else if matches!(arg, "clear" | "reset" | "default" | "off") {
            self.subagent_models.fast = None;
            let (eff, src) = self.effective_fast_model();
            format!("Cleared custom fast model; explore subagents now use {eff} ({src}).")
        } else {
            self.subagent_models.fast = Some(arg.to_string());
            format!("Fast explore subagent model set to {arg}")
        }
    }

    /// `!command` from the prompt: runs as the user, not as the agent, and tells
    /// the model afterwards.
    pub async fn run_user_shell(
        &mut self,
        command: &str,
        id: &str,
        event_tx: &mpsc::UnboundedSender<AgentEvent>,
        mut cancel_rx: watch::Receiver<bool>,
    ) -> Result<()> {
        let progress = |tail| {
            let _ = event_tx.send(AgentEvent::ToolProgress {
                id: id.to_owned(),
                tail,
            });
        };
        let marker = call_marker(&self.session.path, id);
        let result = run_shell(
            command,
            &self.cwd,
            600,
            &marker,
            &self.session,
            &mut cancel_rx,
            Some(&progress),
        )
        .await;
        let (output, is_error, process) = match result {
            Ok(out) => (out.text, out.process.exit_code.is_none(), Some(out.process)),
            Err(e) => (format!("{e:#}"), true, None),
        };
        let _ = event_tx.send(AgentEvent::ToolCallEnd {
            process,
            id: id.to_owned(),
            name: "shell".into(),
            is_error,
            output_preview: compact_preview(&output, 120),
            output: output.clone(),
        });
        self.session.append(SessionPayload::Message {
            message: ChatMessage::user(format!("{USER_SHELL}\n$ {command}\n{output}")),
        })?;
        Ok(())
    }

    pub fn alarms(&self) -> Vec<Alarm> {
        schedule::active(&self.session.entries)
    }

    pub fn last_run(&self) -> Option<RunStatus> {
        self.session
            .entries
            .iter()
            .rev()
            .find_map(|e| match e.payload {
                SessionPayload::Run { status, .. } => Some(status),
                _ => None,
            })
    }

    /// The message to start a turn with if an alarm is due. It counts as rung
    /// when that turn is on record, so nothing is lost in between. Only the
    /// process that may write the session gets to ring.
    pub fn take_alarm(&mut self) -> Option<String> {
        self.alarm_cancels.apply(&mut self.session).ok()?;
        let wake = schedule::wake(&self.session.entries, chrono::Utc::now())?;
        self.session.begin_write().ok()?;
        let note = wake.note.clone();
        self.ringing = Some(wake);
        Some(note)
    }

    pub fn gap_status_label(&self) -> &'static str {
        self.gate.status_label(self.goal.is_some())
    }
}
