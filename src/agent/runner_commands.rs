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
            format!(
                "{} | goal: {goal_desc} | review tools {}/{} | limit {}s",
                self.gap_status_label(),
                self.gate.review_calls,
                self.gate.tool_limit,
                self.gate.limit_ms / 1000
            )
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

    pub fn handle_compact_model_command(&mut self, arg: &str) -> String {
        let arg = arg.trim();
        if arg.is_empty() || arg == "status" {
            let (eff_model, source) = self.effective_compaction_model();
            format!("Compaction model: {eff_model} ({source})")
        } else if matches!(arg, "clear" | "reset" | "default" | "off") {
            self.compaction_model = None;
            let (eff_model, source) = self.effective_compaction_model();
            format!("Cleared custom compaction model; now using {eff_model} ({source}).")
        } else {
            self.compaction_model = Some(arg.to_string());
            format!("Compaction model set to {arg}")
        }
    }

    pub fn effective_subagent_model(&self) -> (String, &'static str) {
        if let Some(m) = self
            .subagent_model
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return (m.to_owned(), "custom (/subagent-model)");
        }
        if let Some(m) = crate::agent::subagent::resolve_subagent_model(None) {
            return (m, "env (GAP_SUBAGENT_MODEL)");
        }
        (self.model.clone(), "active model")
    }

    pub fn effective_worker_model(&self) -> (String, &'static str) {
        if let Some(m) = self
            .worker_model
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            if m.eq_ignore_ascii_case("parent") {
                return (self.model.clone(), "parent (/worker-model)");
            }
            return (m.to_owned(), "custom (/worker-model)");
        }
        if let Some(m) = crate::agent::subagent::resolve_worker_model(None) {
            if m.eq_ignore_ascii_case("parent") {
                return (self.model.clone(), "env (GAP_WORKER_MODEL=parent)");
            }
            return (m, "env (GAP_WORKER_MODEL)");
        }
        let (eff, src) = self.effective_subagent_model();
        let inherited = match src {
            "custom (/subagent-model)" => "global (/subagent-model)",
            "env (GAP_SUBAGENT_MODEL)" => "env (GAP_SUBAGENT_MODEL)",
            _ => "active model",
        };
        (eff, inherited)
    }

    pub fn effective_fast_model(&self) -> (String, &'static str) {
        if let Some(m) = self
            .fast_model
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return (m.to_owned(), "custom (/fast-model)");
        }
        if let Some(m) = crate::agent::subagent::resolve_fast_model(None) {
            return (m, "env (GAP_FAST_MODEL)");
        }
        let (eff, src) = self.effective_subagent_model();
        let inherited = match src {
            "custom (/subagent-model)" => "global (/subagent-model)",
            "env (GAP_SUBAGENT_MODEL)" => "env (GAP_SUBAGENT_MODEL)",
            _ => "active model",
        };
        (eff, inherited)
    }

    pub fn format_subagent_models_status(&self) -> String {
        let (all_m, all_src) = self.effective_subagent_model();
        let (worker_m, worker_src) = self.effective_worker_model();
        let (fast_m, fast_src) = self.effective_fast_model();
        format!(
            "Subagent models:\n  All (fallback): {all_m} ({all_src})\n  Worker:         {worker_m} ({worker_src})\n  Explore (fast): {fast_m} ({fast_src})"
        )
    }

    pub fn handle_subagent_model_command(&mut self, arg: &str) -> String {
        let arg = arg.trim();
        if arg.is_empty() || arg == "status" {
            self.format_subagent_models_status()
        } else if matches!(arg, "clear all" | "reset all") {
            self.subagent_model = None;
            self.worker_model = None;
            self.fast_model = None;
            format!(
                "Cleared all custom subagent models.\n{}",
                self.format_subagent_models_status()
            )
        } else if matches!(arg, "clear" | "reset" | "default" | "off") {
            self.subagent_model = None;
            let (eff, src) = self.effective_subagent_model();
            format!("Cleared global subagent model; fallback now uses {eff} ({src}).")
        } else {
            self.subagent_model = Some(arg.to_string());
            format!("Global subagent model set to {arg}")
        }
    }

    pub fn handle_worker_model_command(&mut self, arg: &str) -> String {
        let arg = arg.trim();
        if arg.is_empty() || arg == "status" {
            let (eff, src) = self.effective_worker_model();
            format!("Worker subagent model: {eff} ({src})")
        } else if matches!(arg, "clear" | "reset" | "default" | "off") {
            self.worker_model = None;
            let (eff, src) = self.effective_worker_model();
            format!("Cleared custom worker model; worker subagents now use {eff} ({src}).")
        } else if arg.eq_ignore_ascii_case("parent") {
            self.worker_model = Some("parent".into());
            format!(
                "Worker subagent model pinned to active parent model ({}).",
                self.model
            )
        } else {
            self.worker_model = Some(arg.to_string());
            format!("Worker subagent model set to {arg}")
        }
    }

    pub fn handle_fast_model_command(&mut self, arg: &str) -> String {
        let arg = arg.trim();
        if arg.is_empty() || arg == "status" {
            let (eff, src) = self.effective_fast_model();
            format!("Fast explore subagent model: {eff} ({src})")
        } else if matches!(arg, "clear" | "reset" | "default" | "off") {
            self.fast_model = None;
            let (eff, src) = self.effective_fast_model();
            format!("Cleared custom fast model; explore subagents now use {eff} ({src}).")
        } else {
            self.fast_model = Some(arg.to_string());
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
        let (output, is_error) = match result {
            Ok(text) => (text, false),
            Err(e) => (format!("{e:#}"), true),
        };
        let _ = event_tx.send(AgentEvent::ToolCallEnd {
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
