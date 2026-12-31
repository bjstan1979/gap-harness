//! Slash commands, one method each.
use super::app::{
    AgentUiState, AppState, ListEntry, ListKind, ListPicker, ModelPickerTarget, Overlay, UiBlock,
};
use super::mouse::copy_to_clipboard;
use super::text::{clean, one_line, wrap};
use super::theme::ThemeId;
use super::{Frontend, UiAsyncMsg, hud};
use crate::agent::context::effective_context_limit_with;
use crate::agent::runner::{
    AgentEvent, AgentRuntime, Recovery, UserMessage, classify_user_message,
};
use crate::agent::schedule;
use crate::agent::session::SessionStore;
use crate::model_default::{ModelDefault, SubagentModelDefaults, SubagentRole};
use crate::provider::ProviderClient;
use crate::provider::auth_store::AuthStore;
use crate::provider::types::ProviderKind;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use tokio::sync::{Mutex, mpsc};

#[derive(Clone, Copy)]
enum RoleModel {
    Worker,
    Fast,
}

impl Frontend {
    pub(super) async fn run_command(&mut self, raw: &str) {
        let mut parts = raw.trim().splitn(2, char::is_whitespace);
        let cmd = parts.next().unwrap_or("");
        let arg = parts.next().unwrap_or("").trim();
        // A turn owns the runtime until it ends. Waiting for it here would
        // freeze the whole interface, including the key that stops the turn.
        let independent = matches!(
            cmd,
            "/quit"
                | "/exit"
                | "/help"
                | "/hotkeys"
                | "/tools"
                | "/plugin"
                | "/jobs"
                | "/schedule"
                | "/theme"
                | "/diff"
                | "/copy"
                | "/login"
                | "/account"
                | "/model"
                | "/effort"
                | "/session"
                | "/status"
                | "/gap"
                | "/compact-model"
                | "/subagent-model"
                | "/provider"
        );
        if self.app.runtime_busy() && !independent && super::slash::is_known(cmd) {
            let msg = if self.app.compacting {
                format!("{cmd} is available once compaction finishes. Esc cancels it.")
            } else {
                format!("{cmd} is available when this turn ends. Esc stops it.")
            };
            self.app.push_system(msg);
            return;
        }
        match cmd {
            "/quit" | "/exit" => {
                self.app.should_quit = true;
            }
            "/help" => {
                self.app.help_scroll = 0;
                self.app.overlay = Some(Overlay::Help);
            }
            "/hotkeys" => {
                self.app.hotkeys_scroll = 0;
                self.app.overlay = Some(Overlay::Hotkeys);
            }
            "/tools" => self.tools(),
            "/plugin" => self.plugin(arg),
            "/undo" if arg.is_empty() => self.choose_restore_point().await,
            "/undo" => self.undo(arg).await,
            "/continue" => self.continue_turn().await,
            "/jobs" if arg.is_empty() => self.open_jobs_window(false),
            "/jobs" => self.jobs(arg),
            "/schedule" => self.schedule(arg),
            "/diff" => self.diff(),
            "/copy" => self.copy(),
            "/effort" => self.effort(arg).await,
            "/compact" => self.compact(arg).await,
            "/compact-model" => self.compact_model(arg).await,
            "/subagent-model" => self.subagent_model(arg).await,
            "/clear" | "/new" => self.new_session().await,
            "/resume" => self.resume(arg).await,
            "/status" | "/session" => self.session(),
            "/gap" => self.gap(arg).await,
            "/provider" => {
                self.provider(arg).await;
                // Its models are only known by asking the endpoints.
                if self.app.provider == ProviderKind::Custom && self.app.model.is_empty() {
                    self.model("").await;
                }
            }
            "/theme" => self.theme(arg),
            "/model" => self.model(arg).await,
            "/account" => self.account(arg).await,
            "/login" => self.login(arg),
            _ => self
                .app
                .push_system(format!("Unknown command: {cmd}. Type /help for commands.")),
        }
    }

    async fn undo(&mut self, arg: &str) {
        let Self { app, runtime, .. } = self;
        if app.runtime_busy() {
            app.push_system("Cannot undo while streaming or compacting; press Esc first.");
            return;
        }
        let mut rt = runtime.lock().await;
        app.push_system(rt.handle_undo_command(arg));
    }

    async fn compact(&mut self, arg: &str) {
        if self.app.runtime_busy() {
            self.app
                .push_system("Cannot compact while streaming or compacting; press Esc first.");
            return;
        }
        let (eff_model, _) = self.runtime.lock().await.effective_compaction_model();
        self.app
            .push_system(format!("Compacting session history with {eff_model}…"));
        let mut cancel_rx = self.begin_compact();
        let rt = Arc::clone(&self.runtime);
        let prov = Arc::clone(&self.provider);
        let tx = self.ui_tx.clone();
        let agent_tx = self.agent_tx.clone();
        let custom_instructions = if arg.is_empty() {
            None
        } else {
            Some(arg.to_string())
        };
        tokio::spawn(async move {
            let mut guard = rt.lock().await;
            let outcome = tokio::select! {
                res = guard.compact(&prov, custom_instructions.as_deref()) => Some(res),
                _ = crate::agent::shell::cancelled(&mut cancel_rx) => None,
            };
            if let Err(err) = guard.apply_goal_updates() {
                let _ = agent_tx.send(AgentEvent::Error {
                    kind: crate::agent::runner::ErrorKind::Persistence,
                    message: format!("Cannot save goal: {err}"),
                });
            }
            let msg = match outcome {
                Some(Ok(notice)) => UiAsyncMsg::Compacted {
                    result: Ok((notice, guard.estimate_current_context_tokens())),
                    cancelled: false,
                },
                Some(Err(e)) => UiAsyncMsg::Compacted {
                    result: Err(format!("Compact skipped: {e}")),
                    cancelled: false,
                },
                None => UiAsyncMsg::Compacted {
                    result: Err("Compaction cancelled.".into()),
                    cancelled: true,
                },
            };
            let _ = tx.send(msg);
        });
    }

    pub(super) async fn compact_model(&mut self, arg: &str) {
        if arg.is_empty() {
            self.app.push_system("Fetching model list for compaction…");
            self.app.model_list += 1;
            spawn_model_list(
                self.app.model_list,
                Arc::clone(&self.provider),
                Some(self.auth_store.clone()),
                ModelPickerTarget::Compaction,
                self.ui_tx.clone(),
            );
            return;
        }
        let result = crate::model_default::CompactionModel::command(
            &mut self.app.compaction_model,
            self.app.provider,
            &self.app.model,
            arg,
        );
        match result {
            Ok(msg) => {
                if arg.trim() != "status" {
                    let saved = self.app.compaction_model.clone();
                    self.configure(move |rt| rt.compaction_model = saved).await;
                }
                self.app.push_system(msg);
            }
            Err(e) => self.app.push_system(format!("{e:#}")),
        }
    }

    fn open_subagent_model_picker(&mut self, target: ModelPickerTarget) {
        let label = target
            .subagent_role()
            .map(|r| r.label())
            .unwrap_or("Subagent");
        self.app
            .push_system(format!("Fetching model list for {label}…"));
        self.app.model_list += 1;
        spawn_model_list(
            self.app.model_list,
            Arc::clone(&self.provider),
            None,
            target,
            self.ui_tx.clone(),
        );
    }

    async fn subagent_model(&mut self, arg: &str) {
        let arg = arg.trim();
        if arg.is_empty() {
            self.open_subagent_model_picker(ModelPickerTarget::Subagent);
            return;
        }
        let (head, rest) = arg
            .split_once(char::is_whitespace)
            .map(|(h, r)| (h, r.trim()))
            .unwrap_or((arg, ""));
        if head.eq_ignore_ascii_case("worker") {
            self.role_model(rest, RoleModel::Worker).await;
            return;
        }
        if head.eq_ignore_ascii_case("explore") || head.eq_ignore_ascii_case("fast") {
            self.role_model(rest, RoleModel::Fast).await;
            return;
        }
        if matches!(arg, "clear all" | "reset all") {
            if let Ok(saved) =
                crate::model_default::SubagentModelDefaults::clear_all(self.app.provider)
            {
                self.app.saved_subagent_models = saved;
            }
            self.app.subagent_model = None;
            self.app.worker_model = None;
            self.app.fast_model = None;
        } else if matches!(arg, "clear" | "reset" | "default" | "off") {
            if let Ok(saved) = crate::model_default::SubagentModelDefaults::clear(
                self.app.provider,
                crate::model_default::SubagentRole::Subagent,
            ) {
                self.app.saved_subagent_models = saved;
            }
            self.app.subagent_model = None;
        } else if arg != "status" {
            self.app.subagent_model = Some(arg.to_string());
        }
        if let Ok(mut rt) = self.runtime.try_lock() {
            let msg = rt.handle_subagent_model_command(arg);
            self.app.push_system(msg);
        } else if arg == "status" {
            self.app.push_system(format!(
                "Subagent models:\n  All (fallback): {}\n  Worker:         {}\n  Explore (fast): {}",
                self.app.subagent_model.as_deref().unwrap_or("(inherit)"),
                self.app.worker_model.as_deref().unwrap_or("(inherit)"),
                self.app.fast_model.as_deref().unwrap_or("(inherit)"),
            ));
        } else if matches!(arg, "clear all" | "reset all") {
            self.configure(|rt| {
                rt.subagent_model = None;
                rt.worker_model = None;
                rt.fast_model = None;
            })
            .await;
            self.app.push_system("Cleared all custom subagent models.");
        } else if matches!(arg, "clear" | "reset" | "default" | "off") {
            self.configure(|rt| rt.subagent_model = None).await;
            self.app.push_system("Cleared global subagent model.");
        } else {
            let next = arg.to_string();
            let shown = next.clone();
            self.configure(move |rt| rt.subagent_model = Some(next))
                .await;
            self.app
                .push_system(format!("Global subagent model set to {shown}"));
        }
    }

    async fn role_model(&mut self, arg: &str, role: RoleModel) {
        let arg = arg.trim();
        let (picker, persisted_role, label, clear_message, model) = match role {
            RoleModel::Worker => (
                ModelPickerTarget::Worker,
                SubagentRole::Worker,
                "Worker subagent model",
                "Cleared custom worker subagent model.",
                &mut self.app.worker_model,
            ),
            RoleModel::Fast => (
                ModelPickerTarget::Fast,
                SubagentRole::Fast,
                "Fast explore subagent model",
                "Cleared custom fast explore subagent model.",
                &mut self.app.fast_model,
            ),
        };
        if arg.is_empty() {
            self.open_subagent_model_picker(picker);
            return;
        }
        let clear = matches!(arg, "clear" | "reset" | "default" | "off");
        if clear {
            if let Ok(saved) = SubagentModelDefaults::clear(self.app.provider, persisted_role) {
                self.app.saved_subagent_models = saved;
            }
            *model = None;
        } else if arg != "status" {
            *model = Some(arg.to_string());
        }
        if let Ok(mut rt) = self.runtime.try_lock() {
            let msg = match role {
                RoleModel::Worker => rt.handle_worker_model_command(arg),
                RoleModel::Fast => rt.handle_fast_model_command(arg),
            };
            self.app.push_system(msg);
        } else if arg == "status" {
            let shown = model.as_deref().unwrap_or("(inherit)");
            let msg = format!("{label}: {shown}");
            self.app.push_system(msg);
        } else {
            let next = (!clear).then(|| arg.to_string());
            self.configure(move |rt| match role {
                RoleModel::Worker => rt.worker_model = next,
                RoleModel::Fast => rt.fast_model = next,
            })
            .await;
            if clear {
                self.app.push_system(clear_message);
            } else {
                self.app.push_system(format!("{label} set to {arg}"));
            }
        }
    }

    async fn new_session(&mut self) {
        let Self { app, runtime, .. } = self;
        if app.runtime_busy() {
            app.push_system(
                "Cannot switch session while streaming or compacting; press Esc first.",
            );
            return;
        }
        let cwd = app.cwd.clone();
        let model = app.model.clone();
        let saved_compact = app.compaction_model.clone();
        let saved_subagent = app.subagent_model.clone();
        let saved_worker = app.worker_model.clone();
        let saved_fast = app.fast_model.clone();
        match AgentRuntime::new(cwd, model, None) {
            Err(e) => app.push_system(format!("Cannot start a new session: {e}")),
            Ok(mut fresh) => {
                let sid = fresh.session.session_id.clone();
                fresh.compaction_model = saved_compact;
                fresh.subagent_model = saved_subagent;
                fresh.worker_model = saved_worker;
                fresh.fast_model = saved_fast;
                fresh.context_window = app.context_window;
                fresh.reasoning_effort = app.effort.clone();
                let left_behind = app.alarms.len();
                app.attach(&fresh);
                {
                    let mut old = runtime.lock().await;
                    let cancels = old.alarm_cancels.clone();
                    let _ = cancels.apply(&mut old.session);
                    *old = fresh;
                }
                app.session_id = sid;
                reset_session_view(app);
                reset_history(app);
                app.gap_status = "gap: auto".into();
                app.push_system("Started a fresh session.");
                if left_behind > 0 {
                    app.push_system(format!(
                        "{left_behind} alarm(s) of the previous session ring only once it is open again."
                    ));
                }
            }
        }
    }

    async fn resume(&mut self, arg: &str) {
        if self.app.runtime_busy() {
            self.app.push_system(
                "Cannot switch session while streaming or compacting; press Esc first.",
            );
            return;
        }
        if !arg.is_empty() {
            match SessionStore::find_by_id_or_prefix(&self.app.cwd, arg) {
                Ok(Some(path)) => self.open_session(path).await,
                Ok(None) => self
                    .app
                    .push_system(format!("No session matching '{arg}' found.")),
                Err(e) => self.app.push_system(format!("Resume lookup failed: {e}")),
            }
        } else {
            self.app.overlay = Some(Overlay::SessionPicker {
                sessions: Vec::new(),
                selected: 0,
                filter: String::new(),
                all_workspaces: false,
                confirm_delete: None,
                notice: None,
            });
            self.spawn_session_list(false);
        }
    }

    /// Opens a saved session and goes on with the model it used last.
    pub(super) async fn open_session(&mut self, path: PathBuf) {
        if !switch_to_session_path(path, &mut self.app, &self.runtime).await {
            return;
        }
        let last = self
            .runtime
            .lock()
            .await
            .session
            .last_model()
            .map(|(kind, model)| (kind, model.to_owned()));
        let Some((kind, model)) = last else { return };
        if (kind, &model) == (self.app.provider, &self.app.model) {
            return;
        }
        let name = format!("{}/{model}", kind.as_str());
        if !crate::provider::is_available(kind, &model, &self.auth_store) {
            self.app.push_system(format!(
                "This session last used {name}, which is not available. The current model stays."
            ));
            return;
        }
        let window = ModelDefault::context_window_for(self.app.saved_model.as_ref(), kind, &model);
        match self.use_model(kind, &model, window).await {
            Ok(()) => self.app.push_system(format!(
                "Switched to {name}, the model this session used last."
            )),
            Err(e) => self
                .app
                .push_system(format!("Failed to switch provider: {e}")),
        }
    }

    fn session(&mut self) {
        let (
            sid,
            file_path,
            (active_msgs, total_entries, cps, compactions),
            eff_compact,
            compact_src,
        ) = if let Ok(rt) = self.runtime.try_lock() {
            let (eff, src) = rt.effective_compaction_model();
            (
                rt.session.session_id.clone(),
                rt.session.path.display().to_string(),
                rt.session.stats(),
                eff,
                src,
            )
        } else {
            let stats = SessionStore::open_at(self.app.session_path.clone())
                .map(|s| s.stats())
                .unwrap_or((0, 0, 0, 0));
            let (eff, src) = crate::model_default::CompactionModel::resolve(
                self.app.compaction_model.as_deref(),
                &self.app.model,
            );
            (
                self.app.session_id.clone(),
                self.app.session_path.display().to_string(),
                stats,
                eff,
                src,
            )
        };
        let app = &mut self.app;
        let branch_disp = app
            .vcs
            .branch
            .as_deref()
            .map(|b| format!(" ({b}{})", if app.vcs.dirty { "*" } else { "" }))
            .unwrap_or_default();
        let config = crate::config::ContextConfig::from_env();
        let ctx_limit = effective_context_limit_with(
            app.context_window,
            config.enabled,
            config.override_tokens,
        );
        let ctx_desc = if config.enabled {
            format!(
                "compact at {}, window {}",
                hud::fmt_tokens(ctx_limit as u64),
                hud::fmt_tokens(app.context_window as u64)
            )
        } else {
            format!(
                "auto-compact off, window {}",
                hud::fmt_tokens(app.context_window as u64)
            )
        };
        let account_line = app
            .active_account
            .as_deref()
            .map(|a| format!("\n  Account:    {a}"))
            .unwrap_or_default();
        let subagents_line = format!(
            "\n  Subagents:  all={} · worker={} · explore={}",
            app.subagent_model.as_deref().unwrap_or("inherit"),
            app.worker_model.as_deref().unwrap_or("inherit"),
            app.fast_model.as_deref().unwrap_or("inherit"),
        );
        app.push_system(format!(
            "Session Info:\n  ID:         {sid}\n  File:       {file_path}\n  Workspace:  {}{branch_disp}\n  Model:      {}/{} (compact: {eff_compact} via {compact_src}){account_line}{subagents_line}\n  History:    {active_msgs} active msgs · {total_entries} entries · {cps} checkpoints · {compactions} compactions\n  Tokens:     in={} out={} cache={} (est ctx ~{} · {ctx_desc})\n  Resume cmd: gap-harness --session {sid}",
            app.cwd.display(),
            app.provider.as_str(),
            app.model,
            hud::fmt_tokens(app.usage.input_tokens),
            hud::fmt_tokens(app.total_output_tokens),
            hud::fmt_tokens(app.usage.cached_tokens),
            hud::fmt_tokens(app.est_context_tokens as u64),
        ));
    }

    async fn gap(&mut self, arg: &str) {
        let arg = arg.trim();
        if arg.is_empty() || arg == "status" || arg == "clear" {
            if let Ok(mut rt) = self.runtime.try_lock() {
                let msg = rt.handle_gap_command(arg);
                self.app.gap_status = rt.gap_status_label().into();
                self.app.push_system(msg);
                return;
            }
            if arg.is_empty() || arg == "status" {
                let goal_desc = SessionStore::open_at(self.app.session_path.clone())
                    .ok()
                    .and_then(|s| s.latest_gap_state())
                    .map(|g| {
                        let s: String = g.goal.chars().take(100).collect();
                        format!("{s} ({})", g.source)
                    })
                    .unwrap_or_else(|| "none".into());
                self.app.push_system(format!(
                    "{} | goal: {goal_desc} (turn/compaction active)",
                    self.app.gap_status
                ));
            } else {
                self.app.gap_status = "gap: auto".into();
                self.app.goal_updates.push(None);
                self.app.push_system(
                    "Long-term goal clear queued (applies when current step finishes).",
                );
            }
            return;
        }

        let state = match crate::gap::prompt::load_goal_text(arg, &self.app.cwd) {
            Ok(state) => state,
            Err(e) => {
                self.app.push_system(format!("Error: {e}"));
                return;
            }
        };
        let goal_text = state.goal.clone();
        let mut pending_state = Some(state);
        let idle_result = if let Ok(mut rt) = self.runtime.try_lock() {
            let res = rt.set_goal(pending_state.take());
            if res.is_ok() {
                self.app.gap_status = rt.gap_status_label().into();
            }
            Some(res)
        } else {
            None
        };
        if let Some(res) = idle_result {
            if let Err(e) = res {
                self.app.push_system(format!("Error: {e}"));
                return;
            }
            self.app.push_system("Long-term goal updated.");
            self.start_turn(goal_text);
            return;
        }

        self.app.gap_status = "gap: goal".into();
        self.app.goal_updates.push(pending_state);
        if !self.app.compacting
            && self
                .steer_tx
                .as_ref()
                .is_some_and(|tx| tx.send(goal_text.clone()).is_ok())
        {
            self.app
                .push_system("Long-term goal updated and sent immediately.");
        } else {
            self.app.follow_up_queue.push_front(goal_text);
            self.app.queue_paused = false;
            self.app
                .push_system("Long-term goal updated (will send as soon as compaction finishes).");
        }
    }

    async fn provider(&mut self, arg: &str) {
        if let Some(kind) = ProviderKind::parse(arg) {
            match ProviderClient::new(kind, self.auth_store.clone()) {
                Ok(client) => {
                    let default_model =
                        ModelDefault::for_provider(self.app.saved_model.as_ref(), kind);
                    self.provider = Arc::new(client);
                    self.app.provider = kind;
                    self.refresh_active_account();
                    self.app.model = default_model.clone();
                    let next_window = ModelDefault::context_window_for(
                        self.app.saved_model.as_ref(),
                        kind,
                        &default_model,
                    );
                    self.app.context_window = next_window;
                    let next_effort =
                        crate::model_default::ModelThinkingLevels::resolve(kind, &default_model);
                    self.app.effort = next_effort.clone();
                    let next_subagents =
                        crate::model_default::SubagentModelDefaults::load_for(kind);
                    self.app.subagent_model = next_subagents.subagent.clone();
                    self.app.worker_model = next_subagents.worker.clone();
                    self.app.fast_model = next_subagents.fast.clone();
                    self.app.saved_subagent_models = next_subagents.clone();
                    let model_for_rt = default_model.clone();
                    self.configure(move |rt| {
                        rt.model = model_for_rt;
                        rt.context_window = next_window;
                        rt.reasoning_effort = next_effort;
                        rt.subagent_model = next_subagents.subagent;
                        rt.worker_model = next_subagents.worker;
                        rt.fast_model = next_subagents.fast;
                    })
                    .await;
                    self.app.push_system(format!(
                        "Switched provider to {} (model={})",
                        kind.as_str(),
                        default_model
                    ));
                }
                Err(e) => self
                    .app
                    .push_system(format!("Failed to switch provider: {e}")),
            }
        } else {
            self.app
                .push_system("Usage: /provider codebuddy | codex | custom");
        }
    }

    fn theme(&mut self, arg: &str) {
        let Self { app, .. } = self;
        if arg.is_empty() {
            app.overlay = Some(Overlay::ThemePicker {
                selected: app.theme.index(),
                original: app.theme,
            });
        } else if let Some(theme) = ThemeId::parse(arg) {
            app.theme = theme;
            match theme.save() {
                Ok(()) => {
                    app.push_system(format!("Theme set to {} ({})", theme.name(), theme.slug()))
                }
                Err(e) => app.push_system(format!(
                    "Switched theme to {} (not saved: {e:#})",
                    theme.name()
                )),
            }
        } else {
            let names: Vec<&str> = ThemeId::ALL.iter().map(|t| t.slug()).collect();
            app.push_system(format!(
                "Unknown theme '{arg}'. Available: {}",
                names.join(", ")
            ));
        }
    }

    async fn model(&mut self, arg: &str) {
        if !arg.is_empty() {
            let (kind, model) =
                ProviderKind::split_qualified(arg).unwrap_or((self.app.provider, arg));
            let window =
                ModelDefault::context_window_for(self.app.saved_model.as_ref(), kind, model);
            if let Err(e) = self.use_model(kind, model, window).await {
                self.app
                    .push_system(format!("Failed to switch provider: {e}"));
                return;
            }
            let effort_note = self
                .app
                .effort
                .as_deref()
                .map(|e| format!(" (thinking: {e})"))
                .unwrap_or_default();
            self.app
                .push_system(format!("Model set to {arg}{effort_note}"));
        } else {
            let Self {
                app,
                provider,
                auth_store,
                ui_tx,
                ..
            } = self;
            app.push_system("Fetching model list…");
            app.model_list += 1;
            let store = Some(auth_store.clone());
            spawn_model_list(
                app.model_list,
                Arc::clone(provider),
                store,
                ModelPickerTarget::Main,
                ui_tx.clone(),
            );
        }
    }

    /// Make this the active model, changing the provider when it is served by
    /// another one. A running turn keeps the client it started with.
    pub(super) async fn use_model(
        &mut self,
        kind: ProviderKind,
        model: &str,
        window: usize,
    ) -> anyhow::Result<()> {
        let switched = kind != self.app.provider;
        let next_subagents = if switched {
            let defaults = crate::model_default::SubagentModelDefaults::load_for(kind);
            self.provider = Arc::new(ProviderClient::new(kind, self.auth_store.clone())?);
            self.app.provider = kind;
            self.refresh_active_account();
            self.app.subagent_model = defaults.subagent.clone();
            self.app.worker_model = defaults.worker.clone();
            self.app.fast_model = defaults.fast.clone();
            self.app.saved_subagent_models = defaults.clone();
            Some(defaults)
        } else {
            None
        };
        self.app.model = model.to_owned();
        self.app.context_window = window;
        let effort = crate::model_default::ModelThinkingLevels::resolve(kind, model);
        self.app.effort = effort.clone();
        let model = model.to_owned();
        self.configure(move |rt| {
            rt.model = model;
            rt.context_window = window;
            rt.reasoning_effort = effort;
            if let Some(sub) = next_subagents {
                rt.subagent_model = sub.subagent;
                rt.worker_model = sub.worker;
                rt.fast_model = sub.fast;
            }
        })
        .await;
        Ok(())
    }

    async fn account(&mut self, arg: &str) {
        let Some(key) = crate::provider::auth_store::provider_auth_key(self.app.provider) else {
            self.app.push_system(
                "Custom endpoints use providers.json API keys rather than saved OAuth accounts.",
            );
            return;
        };
        let arg = arg.trim();
        if arg.is_empty() {
            match self.auth_store.list_accounts(key) {
                Ok(accounts) if accounts.is_empty() => {
                    self.app.push_system(format!(
                        "No saved {} accounts. Run /login {} [name] to sign in.",
                        self.app.provider.as_str(),
                        self.app.provider.as_str()
                    ));
                }
                Ok(accounts) => {
                    let selected = accounts.iter().position(|a| a.active).unwrap_or(0);
                    self.app.overlay = Some(Overlay::AccountPicker {
                        accounts,
                        selected,
                        filter: String::new(),
                        confirm_remove: None,
                    });
                    if self.app.provider == ProviderKind::Codex {
                        self.app.account_quota_req += 1;
                        self.app.account_quotas_pending = true;
                        let request = self.app.account_quota_req;
                        let store = self.auth_store.clone();
                        let tx = self.ui_tx.clone();
                        tokio::spawn(async move {
                            let quotas =
                                crate::provider::codex::CodexProvider::fetch_all_account_quotas(
                                    store,
                                )
                                .await;
                            let _ = tx.send(UiAsyncMsg::AccountQuotas { request, quotas });
                        });
                    } else {
                        self.app.account_quotas_pending = false;
                    }
                }
                Err(e) => self.app.push_system(format!("{e:#}")),
            }
            return;
        }
        let mut parts = arg.split_whitespace();
        let sub = parts.next().unwrap_or("");
        match sub {
            "list" | "status" => match self.auth_store.list_accounts(key) {
                Ok(accounts) if accounts.is_empty() => {
                    self.app.push_system(format!(
                        "No saved {} accounts. Run /login {} [name] to sign in.",
                        self.app.provider.as_str(),
                        self.app.provider.as_str()
                    ));
                }
                Ok(accounts) => {
                    let quotas = if self.app.provider == ProviderKind::Codex {
                        crate::provider::codex::CodexProvider::fetch_all_account_quotas(
                            self.auth_store.clone(),
                        )
                        .await
                    } else {
                        std::collections::HashMap::new()
                    };
                    let mut lines = vec![format!("Saved {} accounts:", self.app.provider.as_str())];
                    for acc in accounts {
                        let mark = if acc.active { "●" } else { " " };
                        let mut meta = Vec::new();
                        if let Some(email) = acc.email.as_deref()
                            && email != acc.name
                        {
                            meta.push(email.to_owned());
                        }
                        if let Some(plan) = acc
                            .plan_type
                            .as_deref()
                            .or_else(|| quotas.get(&acc.name).and_then(|q| q.plan_type.as_deref()))
                        {
                            meta.push(plan.to_owned());
                        }
                        let quota_suffix = quotas
                            .get(&acc.name)
                            .map(|q| format!(" — {}", q.format_summary()))
                            .unwrap_or_default();
                        if meta.is_empty() {
                            lines.push(format!("  {mark} {}{quota_suffix}", acc.name));
                        } else {
                            lines.push(format!(
                                "  {mark} {} ({}){quota_suffix}",
                                acc.name,
                                meta.join(" · ")
                            ));
                        }
                    }
                    self.app.push_system(lines.join("\n"));
                }
                Err(e) => self.app.push_system(format!("{e:#}")),
            },
            "use" | "switch" => {
                let target = arg[sub.len()..].trim();
                if target.is_empty() {
                    self.app.push_system("Usage: /account use <name>");
                } else {
                    self.select_account(target).await;
                }
            }
            "rename" => {
                let Some(old_name) = parts.next() else {
                    self.app.push_system("Usage: /account rename <old> <new>");
                    return;
                };
                let Some(new_name) = parts.next() else {
                    self.app.push_system("Usage: /account rename <old> <new>");
                    return;
                };
                match self
                    .auth_store
                    .rename_account(key, old_name, new_name)
                    .await
                {
                    Ok(acc) => {
                        self.refresh_active_account();
                        self.app.push_system(format!(
                            "Renamed account '{old_name}' to '{}'.",
                            acc.name
                        ));
                    }
                    Err(e) => self.app.push_system(format!("{e:#}")),
                }
            }
            "remove" | "rm" | "delete" => {
                let target = arg[sub.len()..].trim();
                if target.is_empty() {
                    self.app.push_system("Usage: /account remove <name>");
                } else {
                    self.remove_account(target).await;
                }
            }
            _ => {
                self.select_account(arg).await;
            }
        }
    }

    fn login(&mut self, arg: &str) {
        let Self {
            app,
            auth_store,
            ui_tx,
            ..
        } = self;
        let trimmed = arg.trim();
        let (target_raw, account_name) = if trimmed.is_empty() {
            (app.provider.as_str(), None)
        } else {
            let mut parts = trimmed.splitn(2, char::is_whitespace);
            let first = parts.next().unwrap_or("");
            let rest = parts.next().map(str::trim).filter(|s| !s.is_empty());
            if matches!(first, "codebuddy" | "codex" | "codex-device" | "custom") {
                (first, rest)
            } else if app.provider != ProviderKind::Custom {
                // Allow `/login work` shorthand when already on codex or codebuddy.
                (app.provider.as_str(), Some(trimmed))
            } else {
                (first, rest)
            }
        };
        let target = match target_raw {
            "codebuddy" => "codebuddy",
            "codex" => "codex",
            "codex-device" => "codex-device",
            "custom" => {
                let path = crate::provider::custom::config_path()
                    .map(|p| p.display().to_string())
                    .unwrap_or_default();
                app.push_system(format!(
                    "Custom endpoints use API keys. Set api_key_env or api_key in {path}"
                ));
                return;
            }
            _ => {
                app.push_system("Usage: /login [codebuddy|codex|codex-device] [account_name]");
                return;
            }
        };
        let store = auth_store.clone();
        let tx = ui_tx.clone();
        let label = account_name
            .map(|n| format!(" as '{n}'"))
            .unwrap_or_default();
        app.push_system(format!("Starting {target} OAuth login{label}…"));
        let target_owned = target.to_string();
        let account_owned = account_name.map(str::to_owned);
        tokio::spawn(async move {
            let tx2 = tx.clone();
            match crate::provider::login_target(
                &target_owned,
                account_owned.as_deref(),
                store,
                move |notice| {
                    let _ = tx2.send(UiAsyncMsg::Notice(notice));
                },
            )
            .await
            {
                Ok(done) => {
                    let _ = tx.send(UiAsyncMsg::LoginCompleted(done));
                }
                Err(e) => {
                    let _ = tx.send(UiAsyncMsg::Notice(format!(
                        "{target_owned} login failed: {e}"
                    )));
                }
            }
        });
    }

    /// Change a runtime setting. During a turn it is queued deterministically
    /// and applied right before the next turn starts (no detached lock race).
    pub(super) async fn configure(&self, change: impl FnOnce(&mut AgentRuntime) + Send + 'static) {
        if self.app.runtime_busy() {
            if let Ok(mut q) = self.pending_config.lock() {
                q.push(Box::new(change));
            }
        } else {
            let mut rt = self.runtime.lock().await;
            if let Ok(mut q) = self.pending_config.lock() {
                for pending in q.drain(..) {
                    pending(&mut rt);
                }
            }
            change(&mut rt);
        }
    }

    /// Esc Esc or a bare `/undo`: pick a recent `write`/`edit` snapshot to revert.
    pub(super) async fn choose_restore_point(&mut self) {
        if self.app.runtime_busy() {
            self.app
                .push_system("Cannot undo while streaming or compacting; press Esc first.");
            return;
        }
        let rt = self.runtime.lock().await;
        let cwd = rt.cwd.clone();
        let items = rt.undo_entries();
        drop(rt);
        let entries: Vec<ListEntry> = items
            .into_iter()
            .map(|u| {
                let rel = u.path.strip_prefix(&cwd).unwrap_or(&u.path);
                let kind = if u.created { "created" } else { u.tool };
                ListEntry {
                    label: format!("↶ {}", one_line(&rel.to_string_lossy())),
                    detail: format!("#{} · {kind} · {}", u.id, u.timestamp),
                    value: format!("#{}", u.id),
                }
            })
            .collect();
        if entries.is_empty() {
            self.app
                .push_system("Nothing to undo yet (only write/edit file changes are tracked).");
            return;
        }
        self.app.overlay = Some(Overlay::List(ListPicker {
            kind: ListKind::Restore,
            entries,
            selected: 0,
            filter: String::new(),
        }));
    }

    /// Undo the selected file edit from the picker.
    pub(super) async fn restore(&mut self, value: &str) {
        self.undo(value).await;
    }

    pub(super) fn search_history(&mut self) {
        let mut seen = std::collections::HashSet::new();
        let entries: Vec<ListEntry> = self
            .app
            .input_history
            .iter()
            .rev()
            .filter(|text| seen.insert(text.as_str()))
            .map(|text| ListEntry {
                label: one_line(text),
                detail: String::new(),
                value: text.clone(),
            })
            .collect();
        if entries.is_empty() {
            self.app.push_system("No prompts in this workspace yet.");
            return;
        }
        self.app.overlay = Some(Overlay::List(ListPicker {
            kind: ListKind::History,
            entries,
            selected: 0,
            filter: String::new(),
        }));
    }

    async fn continue_turn(&mut self) {
        if self.app.runtime_busy() {
            self.app
                .push_system("A turn or compaction is already running.");
            return;
        }
        let work = self
            .runtime
            .lock()
            .await
            .recovery_prompt(self.provider.kind());
        match work {
            Ok(Recovery::Continue(request)) => self.launch(request, false),
            Ok(Recovery::AlreadyAnswered(answer, _)) => self.app.blocks.push(UiBlock::Assistant {
                text: answer,
                thinking: String::new(),
            }),
            Ok(Recovery::Uncertain(message)) => self.app.push_system(message),
            Err(e) => self.app.push_system(format!("Nothing to continue: {e}")),
        }
    }

    fn copy(&mut self) {
        match self.app.last_answer().map(str::to_owned) {
            Some(text) => match copy_to_clipboard(&text) {
                Ok(()) => self.app.push_system(format!(
                    "Copied the last reply ({} chars).",
                    text.chars().count()
                )),
                Err(e) => self.app.push_system(format!("Copy failed: {e}")),
            },
            None => self.app.push_system("No reply to copy yet."),
        }
    }

    /// Works during a turn, when the session itself is out of reach.
    fn schedule(&mut self, arg: &str) {
        let mut words = arg.split_whitespace();
        match (words.next(), words.next(), words.next()) {
            (None | Some("list"), None, _) if self.app.alarms.is_empty() => {
                self.app.push_system(
                    "No alarms set. Ask the agent to do something later or regularly.",
                );
            }
            (None | Some("list"), None, _) => {
                // The popup takes 92% of the screen and has a border.
                let width =
                    (usize::from(self.app.transcript_rect.width) * 9 / 10).saturating_sub(2);
                let lines = schedule::overview(&self.app.alarms, chrono::Utc::now());
                self.app.overlay = Some(Overlay::Pager {
                    title: format!("Alarms ({})", self.app.alarms.len()),
                    lines: lines.iter().flat_map(|l| wrap(&clean(l), width)).collect(),
                    scroll: 0,
                    hscroll: 0,
                });
            }
            (Some("cancel"), Some(id), None) => match schedule::find(&self.app.alarms, id) {
                Ok(ids) => {
                    for id in &ids {
                        self.app.alarm_cancels.push(id);
                    }
                    self.app.alarms.retain(|a| !ids.contains(&a.id));
                    self.app
                        .push_system(format!("Cancelled alarm {}.", ids.join(", ")));
                    self.check_alarms();
                }
                Err(e) => self.app.push_system(e.to_string()),
            },
            _ => self
                .app
                .push_system("Usage: /schedule [list] | /schedule cancel <id | all>"),
        }
    }

    pub(super) fn open_jobs_window(&mut self, raw: bool) {
        self.app.overlay = Some(Overlay::Jobs);
        self.app.monitor.set_raw(raw);
        self.app.monitor.follow();
        self.probe_jobs();
    }

    pub(super) fn cancel_job_by_id(&self, id: String) {
        use crate::agent::jobs;
        use serde_json::json;
        let root = self.app.jobs_dir.clone();
        let tx = self.ui_tx.clone();
        tokio::spawn(async move {
            let short: String = id.chars().take(8).collect();
            let (_tx, mut rx) = tokio::sync::watch::channel(false);
            let res = jobs::inspect(&root, &json!({"action": "cancel", "id": id}), &mut rx).await;
            let records = jobs::monitor(&root).unwrap_or_default();
            let notice = match res {
                Ok(_) => format!("Cancelled background job #{short}."),
                Err(e) => format!("Failed to cancel #{short}: {e:#}"),
            };
            let _ = tx.send(UiAsyncMsg::JobActionDone {
                root,
                records,
                notice,
            });
        });
    }

    pub(super) fn clear_job_by_id(&self, id: String) {
        use crate::agent::jobs;
        let root = self.app.jobs_dir.clone();
        let tx = self.ui_tx.clone();
        tokio::task::spawn_blocking(move || {
            let short: String = id.chars().take(8).collect();
            let notice = match jobs::clear(&root, &id) {
                Ok(()) => format!("Cleared background job #{short}."),
                Err(e) => format!("Cannot clear #{short}: {e:#}"),
            };
            let records = jobs::monitor(&root).unwrap_or_default();
            let _ = tx.send(UiAsyncMsg::JobActionDone {
                root,
                records,
                notice,
            });
        });
    }

    pub(super) fn clear_done_jobs(&self) {
        use crate::agent::jobs;
        let root = self.app.jobs_dir.clone();
        let tx = self.ui_tx.clone();
        tokio::task::spawn_blocking(move || {
            let mut cleared = 0usize;
            if let Ok(existing) = jobs::list(&root) {
                for job in existing {
                    if !jobs::active(&job)
                        && let Some(id) = job["id"].as_str()
                        && jobs::clear(&root, id).is_ok()
                    {
                        cleared += 1;
                    }
                }
            }
            let records = jobs::monitor(&root).unwrap_or_default();
            let notice = if cleared == 0 {
                "No finished background jobs to clear.".into()
            } else if cleared == 1 {
                "Cleared 1 finished background job.".into()
            } else {
                format!("Cleared {cleared} finished background jobs.")
            };
            let _ = tx.send(UiAsyncMsg::JobActionDone {
                root,
                records,
                notice,
            });
        });
    }

    fn jobs(&mut self, arg: &str) {
        use crate::agent::jobs;
        use serde_json::json;
        let mut parts = arg.split_whitespace();
        let first = parts.next().unwrap_or("");
        let second = parts.next();
        let extra = parts.next();

        if matches!(first, "" | "list") && second.is_none() {
            self.open_jobs_window(false);
            return;
        }
        if first == "status" && second.is_none() {
            self.open_jobs_window(false);
            return;
        }
        if first == "clear" && matches!(second, None | Some("done" | "all")) && extra.is_none() {
            self.clear_done_jobs();
            return;
        }

        let (action, prefix, raw_mode) = match (first, second, extra) {
            ("status", Some(p), None) => ("focus", p.to_owned(), false),
            ("raw", Some(p), None) => ("focus", p.to_owned(), true),
            ("cancel", Some(p), None) => ("cancel", p.to_owned(), false),
            ("clear", Some(p), None) => ("clear", p.to_owned(), false),
            (p, None, None) if !matches!(p, "cancel" | "clear" | "raw") => {
                ("focus", p.to_owned(), false)
            }
            _ => {
                self.app.push_system(
                    "Usage: /jobs [<id> | status <id> | raw <id> | cancel <id> | clear [id|done]]",
                );
                return;
            }
        };

        let root = self.app.jobs_dir.clone();
        let tx = self.ui_tx.clone();
        tokio::spawn(async move {
            let records = match jobs::monitor(&root) {
                Ok(r) => r,
                Err(e) => {
                    let _ = tx.send(UiAsyncMsg::Notice(format!(
                        "Cannot read background jobs: {e:#}"
                    )));
                    return;
                }
            };
            let matches: Vec<String> = records
                .iter()
                .filter_map(|r| r["id"].as_str())
                .filter(|id| id.starts_with(&prefix))
                .map(str::to_owned)
                .collect();
            if matches.is_empty() {
                let _ = tx.send(UiAsyncMsg::Notice(format!(
                    "No background job matching '{prefix}'."
                )));
                return;
            }
            if matches.len() > 1 {
                let _ = tx.send(UiAsyncMsg::Notice(format!(
                    "Ambiguous job prefix '{prefix}' ({} matches); use more characters.",
                    matches.len()
                )));
                return;
            }
            let id = matches[0].clone();
            let short: String = id.chars().take(8).collect();
            match action {
                "focus" => {
                    let _ = tx.send(UiAsyncMsg::JobFocus {
                        root,
                        records,
                        id,
                        raw: raw_mode,
                    });
                }
                "clear" => {
                    let notice = match jobs::clear(&root, &id) {
                        Ok(()) => format!("Cleared background job #{short}."),
                        Err(e) => format!("Cannot clear #{short}: {e:#}"),
                    };
                    let updated = jobs::monitor(&root).unwrap_or_default();
                    let _ = tx.send(UiAsyncMsg::JobActionDone {
                        root,
                        records: updated,
                        notice,
                    });
                }
                "cancel" => {
                    let (_tx, mut rx) = tokio::sync::watch::channel(false);
                    let notice =
                        match jobs::inspect(&root, &json!({"action": "cancel", "id": id}), &mut rx)
                            .await
                        {
                            Ok(_) => format!("Cancelled background job #{short}."),
                            Err(e) => format!("Failed to cancel #{short}: {e:#}"),
                        };
                    let updated = jobs::monitor(&root).unwrap_or_default();
                    let _ = tx.send(UiAsyncMsg::JobActionDone {
                        root,
                        records: updated,
                        notice,
                    });
                }
                _ => {}
            }
        });
    }

    pub(super) fn plugin(&mut self, arg: &str) {
        if let Err(err) = self.manage_plugins(arg) {
            self.app.push_system(format!("Plugin: {err:#}"));
        }
    }

    fn manage_plugins(&mut self, arg: &str) -> anyhow::Result<()> {
        use crate::agent::plugins;
        let root = plugins::root()?;
        match arg.split_whitespace().collect::<Vec<_>>().as_slice() {
            [] | ["list"] => {}
            [op @ ("enable" | "disable"), id] => {
                plugins::set_enabled(&root, id, *op == "enable")?;
                self.app
                    .push_system(format!("Plugin {id} {op}d · effective next turn"));
                return Ok(());
            }
            _ => anyhow::bail!("Usage: /plugin [list|enable <id>|disable <id>]"),
        }
        let entries: Vec<_> = plugins::installed(&root)?
            .into_iter()
            .map(|(id, on)| {
                let action = if on { "disable" } else { "enable" };
                ListEntry {
                    detail: if on { "Enabled" } else { "Disabled" }.into(),
                    value: format!("{action} {id}"),
                    label: id,
                }
            })
            .collect();
        if entries.is_empty() {
            self.app.push_system(format!(
                "No plugins installed in {}",
                root.join("plugins").display()
            ));
        } else {
            self.app.overlay = Some(Overlay::List(ListPicker {
                kind: ListKind::Plugins,
                entries,
                selected: 0,
                filter: String::new(),
            }));
        }
        Ok(())
    }

    fn tools(&mut self) {
        let mut mounted = self.app.mounted_tools.clone();
        if let Ok(rt) = self.runtime.try_lock() {
            for name in rt.tool_face.mounted() {
                mounted.insert(name.clone());
            }
        }
        let now = std::time::Instant::now();
        let stats: HashMap<String, crate::agent::tool_face::ToolCallStats> = self
            .app
            .tool_stats
            .iter()
            .map(|(k, v)| {
                (
                    k.clone(),
                    crate::agent::tool_face::ToolCallStats {
                        calls: v.calls,
                        fails: v.fails,
                        last_used_secs_ago: v
                            .last_used
                            .map(|t| now.saturating_duration_since(t).as_secs()),
                    },
                )
            })
            .collect();
        let mcp_servers = crate::agent::mcp_hub::configured_server_names(&Default::default());
        let script_tools = crate::agent::script_tools::registered_script_names();
        let local_skills = crate::agent::skill_tools::discovered_skill_names(&self.app.cwd);
        let lines = crate::agent::tool_face::render_tools_panel(
            &mounted,
            &stats,
            &mcp_servers,
            &script_tools,
            &local_skills,
        );
        self.app.overlay = Some(Overlay::Pager {
            title: "Tools".into(),
            lines,
            scroll: 0,
            hscroll: 0,
        });
    }

    fn diff(&mut self) {
        let cwd = self.app.cwd.clone();
        let tx = self.ui_tx.clone();
        tokio::task::spawn_blocking(move || {
            let git = |args: &[&str]| {
                let mut cmd = std::process::Command::new("git");
                cmd.args(args).current_dir(&cwd);
                #[cfg(windows)]
                {
                    use std::os::windows::process::CommandExt as _;
                    cmd.creation_flags(0x08000000); // CREATE_NO_WINDOW
                }
                let out = cmd.output().ok()?;
                out.status
                    .success()
                    .then(|| String::from_utf8_lossy(&out.stdout).into_owned())
            };
            let base = ["diff", "--no-color", "--no-ext-diff"];
            // A repository without commits has no HEAD to compare with.
            let changed = git(&[&base[..], &["HEAD"]].concat()).or_else(|| git(&base));
            let _ = tx.send(match changed {
                None => UiAsyncMsg::Notice("Not a Git repository.".into()),
                Some(mut text) => {
                    let new = git(&["ls-files", "-o", "--exclude-standard"]).unwrap_or_default();
                    if !new.is_empty() {
                        text = format!("Untracked files:\n{new}\n{text}");
                    }
                    if text.trim().is_empty() {
                        UiAsyncMsg::Notice("No uncommitted changes.".into())
                    } else {
                        let lines = clean(&text).lines().map(str::to_owned).collect();
                        UiAsyncMsg::Pager("Uncommitted changes".into(), lines)
                    }
                }
            });
        });
    }

    async fn effort(&mut self, arg: &str) {
        let outcome = crate::model_default::apply_effort_command(
            self.app.provider,
            &self.app.model,
            self.app.effort.as_deref(),
            arg,
            true,
        );
        if let Some(next) = outcome.current_effort {
            self.app.effort = next.clone();
            self.configure(move |rt| rt.reasoning_effort = next).await;
        }
        self.app.push_system(outcome.message);
    }
}

/// `store` asks the other providers as well.
fn spawn_model_list(
    request: u64,
    provider: Arc<ProviderClient>,
    store: Option<AuthStore>,
    target: ModelPickerTarget,
    tx: mpsc::UnboundedSender<UiAsyncMsg>,
) {
    tokio::spawn(async move {
        let mut found = false;
        let mut failed = false;
        provider
            .list_models(store.as_ref(), |models, notes| {
                failed |= !notes.is_empty();
                for note in notes {
                    let _ = tx.send(UiAsyncMsg::Notice(format!("Failed to list models: {note}")));
                }
                if !models.is_empty() {
                    found = true;
                    let _ = tx.send(UiAsyncMsg::Models {
                        request,
                        models,
                        target,
                    });
                }
            })
            .await;
        if !found && !failed {
            let _ = tx.send(UiAsyncMsg::Notice("No models returned.".into()));
        }
        let _ = tx.send(UiAsyncMsg::ModelsComplete(request));
    });
}

/// Returns whether the session was opened.
async fn switch_to_session_path(
    path: PathBuf,
    app: &mut AppState,
    runtime: &Arc<Mutex<AgentRuntime>>,
) -> bool {
    let cwd = app.cwd.clone();
    let model = app.model.clone();
    let saved_compact = app.compaction_model.clone();
    let saved_subagent = app.subagent_model.clone();
    let saved_worker = app.worker_model.clone();
    let saved_fast = app.fast_model.clone();
    match AgentRuntime::open_session_at(cwd, model, path, None) {
        Ok(mut next_rt) => {
            next_rt.compaction_model = saved_compact;
            next_rt.subagent_model = saved_subagent;
            next_rt.worker_model = saved_worker;
            next_rt.fast_model = saved_fast;
            next_rt.context_window = app.context_window;
            next_rt.reasoning_effort = app.effort.clone();
            app.cwd = next_rt.cwd.clone();
            app.vcs = hud::probe_vcs(&app.cwd);
            app.saved_history = super::history::load(&app.cwd);
            app.files = None;
            app.files_version = app.files_version.wrapping_add(1);
            let sid = next_rt.session.session_id.clone();
            let gap_label = next_rt.gap_status_label().to_string();
            let file_disp = next_rt.session.path.display().to_string();

            app.attach(&next_rt);
            app.session_id = sid;
            app.gap_status = gap_label;
            reset_session_view(app);
            app.push_system(format!("Resumed session: {file_disp}"));
            hydrate_blocks_from_session(app, &next_rt.session);
            if let Some(text) = next_rt.session.torn_notice() {
                app.push_system(text);
            }
            let mut old = runtime.lock().await;
            let cancels = old.alarm_cancels.clone();
            let _ = cancels.apply(&mut old.session);
            *old = next_rt;
            true
        }
        Err(e) => {
            app.push_system(format!("Failed to resume session: {e}"));
            false
        }
    }
}

fn reset_session_view(app: &mut AppState) {
    app.clear_blocks();
    app.follow_up_queue.clear();
    app.queue_paused = false;
    app.usage = Default::default();
    app.total_output_tokens = 0;
    app.est_context_tokens = 0;
    app.ui_state = AgentUiState::Ready;
}

fn reset_history(app: &mut AppState) {
    app.last_request.clear();
    app.last_request_at = None;
    app.last_turn_elapsed_ms = None;
    app.input_history = app.saved_history.clone();
    app.reset_history_navigation();
    app.selection = None;
    app.drag_mouse_pos = None;
    app.jump_to_bottom();
}

pub(super) fn hydrate_blocks_from_session(app: &mut AppState, session: &SessionStore) {
    use crate::agent::session::SessionPayload;
    use crate::provider::types::ChatMessage;

    reset_history(app);
    // Compaction can leave only assistant/tool messages in the active transcript.
    for entry in session.entries.iter().rev() {
        if let SessionPayload::Message {
            message: ChatMessage::User { content, .. },
        } = &entry.payload
        {
            let sent_at = chrono::DateTime::parse_from_rfc3339(&entry.timestamp)
                .ok()
                .map(|dt| dt.with_timezone(&chrono::Local));
            if content.starts_with("[checkpoint rollback completed] ") {
                if let Some((_, request)) = content.rsplit_once("\nOriginal request: ") {
                    app.set_last_request_at(request, sent_at);
                    if !app.last_request.is_empty() {
                        break;
                    }
                }
                continue;
            }
            if !matches!(classify_user_message(content), UserMessage::Request(_)) {
                continue;
            }
            app.set_last_request_at(content, sent_at);
            if !app.last_request.is_empty() {
                break;
            }
        }
    }
    if let Some(summary) = session.latest_compaction_summary() {
        app.push_system(format!("Compacted session summary\n{summary}"));
    }
    // Results are stored apart from the calls they answer.
    let mut calls: HashMap<String, serde_json::Value> = HashMap::new();
    for msg in session.transcript_messages() {
        match msg {
            ChatMessage::Harness { .. } => continue,
            ChatMessage::User { content, .. } => match classify_user_message(&content) {
                UserMessage::Request(text) => {
                    if !app.input_history.iter().any(|h| h == text.trim()) {
                        app.record_history(text);
                    }
                    app.blocks.push(UiBlock::User(content));
                }
                UserMessage::Note(text) => app.push_system(text),
                UserMessage::Shell { command, output } => app.blocks.push(UiBlock::Tool {
                    id: String::new(),
                    name: "shell".into(),
                    args: serde_json::json!({ "command": command }),
                    output: output.to_owned(),
                    done: true,
                    is_error: false,
                    started_at: None,
                    elapsed_ms: None,
                }),
            },
            ChatMessage::Assistant {
                content,
                thinking,
                tool_calls,
                ..
            } => {
                if !content.is_empty() || !thinking.is_empty() {
                    app.blocks.push(UiBlock::Assistant {
                        text: content,
                        thinking,
                    });
                }
                calls.extend(tool_calls.into_iter().map(|call| {
                    let args = serde_json::from_str(&call.arguments).unwrap_or_default();
                    (call.id, args)
                }));
            }
            ChatMessage::Tool {
                tool_call_id,
                tool_name,
                content,
                is_error,
                ..
            } => {
                app.blocks.push(UiBlock::Tool {
                    args: calls.remove(&tool_call_id).unwrap_or_default(),
                    id: tool_call_id,
                    name: tool_name,
                    output: content,
                    done: true,
                    is_error,
                    started_at: None,
                    elapsed_ms: None,
                });
            }
        }
    }
}
