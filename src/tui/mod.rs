//! Terminal front end. `Frontend` owns everything a user action can touch;
//! `input` and `mouse` turn events into state changes or a `KeyAction`,
//! `commands` runs slash commands and `render` draws.
pub mod app;
mod backend;
mod commands;
mod events;
mod files;
mod history;
pub mod hud;
mod input;
pub mod markdown;
mod monitor;
mod mouse;
#[cfg(any(windows, test))]
mod paste_burst;
#[cfg(test)]
mod plugin_command_tests;
pub mod render;
mod selection;
pub(crate) mod slash;
mod subagent_monitor;
mod terminal;
#[cfg(test)]
mod tests;
pub mod text;
pub mod theme;
#[cfg(windows)]
mod windows_clipboard;

use crate::agent::jobs;
use crate::agent::runner::{AgentEvent, AgentRuntime};
use crate::agent::session::{RunStatus, SessionListCache, SessionStore};
use crate::gap::prompt::GapState;
use crate::model_default::{ModelDefault, ModelSettings};
use crate::provider::ProviderClient;
use crate::provider::auth_store::AuthStore;
use crate::provider::types::{ModelInfo, ProviderKind};
use anyhow::Result;
use app::{AgentUiState, AppState, ListKind, ModelPickerTarget, Overlay, UiBlock};
use backend::EmojiSafe;
use commands::hydrate_blocks_from_session;
use crossterm::event::{Event, EventStream};
use futures::StreamExt;
use ratatui::Terminal;
use std::io;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};
use theme::ThemeId;
use tokio::sync::{Mutex, mpsc, watch};

/// How often the HUD re-reads the active account's remaining points/quota.
const QUOTA_PROBE_EVERY: Duration = Duration::from_secs(30);

enum UiAsyncMsg {
    Notice(String),
    PluginStatus {
        key: String,
        text: Option<String>,
    },
    PluginWidget {
        key: String,
        lines: Option<Vec<String>>,
    },
    PluginDialog(crate::agent::plugins::PluginDialogRequest),
    PluginCommands(Vec<crate::agent::plugins::PluginCommandDef>),
    PluginCommandFinished {
        generation: u64,
        cmd: String,
        result: Option<anyhow::Result<crate::agent::plugins::CommandOutcome>>,
    },
    PluginMessage(crate::agent::plugins::PluginSendMessage),
    Compacted {
        result: Result<(String, usize), String>,
        cancelled: bool,
    },
    VcsUpdated(PathBuf, hud::VcsInfo),
    Jobs(PathBuf, Vec<serde_json::Value>),
    JobsProbeFailed,
    JobFocus {
        root: PathBuf,
        records: Vec<serde_json::Value>,
        id: String,
        raw: bool,
    },
    JobActionDone {
        root: PathBuf,
        records: Vec<serde_json::Value>,
        notice: String,
    },
    /// All models known so far, for one opening of the picker.
    Models {
        request: u64,
        models: Vec<ModelInfo>,
        target: ModelPickerTarget,
    },
    ModelsComplete(u64),
    SessionsLoaded {
        request: u64,
        all_workspaces: bool,
        result: Result<Vec<crate::agent::session::SessionSummary>, String>,
    },
    FilesListed(PathBuf, Vec<String>),
    Pager(String, Vec<String>),
    LoginCompleted(String),
    HudQuota(u64, Option<String>),
    AccountQuotas {
        request: u64,
        quotas: std::collections::HashMap<String, crate::provider::codex::AccountQuota>,
    },
}

enum KeyAction {
    QuitNow,
    Quit,
    Abort,
    Submit(String),
    OpenJobs,
    OpenSubagents,
    CancelJob(String),
    ClearJob(String),
    ClearDoneJobs,
    OpenModelPicker,
    SelectModel {
        model: ModelInfo,
        target: ModelPickerTarget,
        persist: bool,
    },
    ClearSubagentModel(ModelPickerTarget),
    CycleSubagentEffort(ModelPickerTarget),
    SelectAccount(String),
    RemoveAccount(String),
    SelectSession(PathBuf),
    DeleteSession(crate::agent::session::SessionSummary),
    SelectTheme(ThemeId),
    CycleThinkingEffort,
    SendQueuedNow,
    ToggleSessionScope,
    GoBack,
    SearchHistory,
    Choose(ListKind, String),
    ResolvePluginDialog(crate::agent::plugins::PluginDialogResponse),
    OpenEditor,
    Suspend,
    Redraw,
    #[cfg(windows)]
    PasteClipboard,
}

/// Whether the event loop goes on.
#[derive(PartialEq, Eq)]
enum Flow {
    Continue,
    Quit,
    /// Leave without waiting for a running turn.
    QuitNow,
    /// These need the terminal back for a moment.
    OpenEditor,
    Suspend,
    Redraw,
}

type RuntimeConfigUpdate = Box<dyn FnOnce(&mut AgentRuntime) + Send>;

struct Frontend {
    app: AppState,
    runtime: Arc<Mutex<AgentRuntime>>,
    plugins: Arc<crate::agent::plugins::PluginHost>,
    ui_prompt_active: bool,
    active_dialog: Option<crate::agent::plugins::PluginDialogRequest>,
    dialog_queue: std::collections::VecDeque<crate::agent::plugins::PluginDialogRequest>,
    pending_config: Arc<std::sync::Mutex<Vec<RuntimeConfigUpdate>>>,
    provider: Arc<ProviderClient>,
    auth_store: AuthStore,
    agent_tx: mpsc::UnboundedSender<AgentEvent>,
    ui_tx: mpsc::UnboundedSender<UiAsyncMsg>,
    cancel_tx: watch::Sender<bool>,
    steer_tx: Option<mpsc::UnboundedSender<String>>,
    probing: bool,
    probing_jobs: bool,
    jobs_delivery_pending: bool,
    listing_files: bool,
    files_at: Option<Instant>,
    session_lists: Arc<std::sync::Mutex<SessionListCache>>,
    #[cfg(windows)]
    paste_burst: paste_burst::PasteBurst,
}

pub async fn run_tui(
    cwd: PathBuf,
    auth_store: AuthStore,
    (initial_provider, initial_model, initial_effort): (ProviderKind, String, Option<String>),
    initial_goal: Option<GapState>,
    (continue_session, session_id, startup_session): (bool, Option<String>, Option<SessionStore>),
    saved: Option<ModelDefault>,
    (first_prompt, notice, plugin_options): (
        Option<String>,
        Option<String>,
        crate::agent::plugins::PluginOptions,
    ),
) -> Result<()> {
    let guard = terminal::Guard::new()?;
    let frame_writer = FrameWriter::new(io::stdout());
    let mut screen = Terminal::new(EmojiSafe::new(frame_writer.clone()))?;

    let models = ModelSettings::load(
        initial_provider,
        &initial_model,
        saved.as_ref(),
        initial_effort.as_deref(),
    );
    let (mut rt_instance, resumed) = AgentRuntime::start(
        cwd,
        models.clone(),
        initial_goal,
        continue_session,
        session_id.as_deref(),
        startup_session,
    )?;
    let cwd = rt_instance.cwd.clone();
    let gap_label = rt_instance.gap_status_label().to_string();
    let session_file_disp = rt_instance.session.path.display().to_string();
    let session_id_full = rt_instance.session.session_id.clone();

    let provider = Arc::new(ProviderClient::new(initial_provider, auth_store.clone())?);

    if let ProviderClient::Codex(client) = provider.as_ref() {
        client.refresh_efforts_if_stale();
    }
    let mut app = AppState::new(cwd.clone(), provider.kind(), initial_model, gap_label);
    app.active_account = crate::provider::auth_store::provider_auth_key(app.provider)
        .and_then(|k| auth_store.active_account(k))
        .map(|a| a.name);
    app.saved_subagent_models = models.subagents.clone();
    app.show_settings(models);
    app.saved_model = saved;
    app.session_id = session_id_full;
    app.attach(&rt_instance);
    crate::agent::schedule::process_will_wake();
    match ThemeId::load() {
        Ok(theme) => app.theme = theme,
        Err(e) => app.push_system(format!("Ignoring saved theme: {e:#}")),
    }
    app.saved_history = history::load(&cwd);
    app.input_history = app.saved_history.clone();
    if resumed {
        app.push_system(format!("Resumed session: {session_file_disp}"));
        hydrate_blocks_from_session(&mut app, &rt_instance.session);
        if let Some(text) = rt_instance.session.torn_notice() {
            app.push_system(text);
        }
    }

    if let Some(text) = notice {
        app.push_system(text);
    }

    let (agent_tx, mut agent_rx) = mpsc::unbounded_channel::<AgentEvent>();
    let (ui_tx, mut ui_rx) = mpsc::unbounded_channel::<UiAsyncMsg>();
    let plugin_ui_tx = ui_tx.clone();
    let plugin_sink = crate::agent::plugins::PluginUiSink::from_fn(move |ev| match ev {
        crate::agent::plugins::PluginUiEvent::Notify {
            plugin_id,
            level,
            message,
        } => {
            let prefix = match level {
                crate::agent::plugins::UiNotifyLevel::Info => "",
                crate::agent::plugins::UiNotifyLevel::Warning => "Warning · ",
                crate::agent::plugins::UiNotifyLevel::Error => "Error · ",
            };
            let text = if plugin_id == "plugins" {
                format!("{prefix}{message}")
            } else {
                format!("[{plugin_id}] {prefix}{message}")
            };
            let _ = plugin_ui_tx.send(UiAsyncMsg::Notice(text));
        }
        crate::agent::plugins::PluginUiEvent::Status { key, text } => {
            let _ = plugin_ui_tx.send(UiAsyncMsg::PluginStatus { key, text });
        }
        crate::agent::plugins::PluginUiEvent::Widget { key, lines } => {
            let _ = plugin_ui_tx.send(UiAsyncMsg::PluginWidget { key, lines });
        }
        crate::agent::plugins::PluginUiEvent::Dialog(req) => {
            let _ = plugin_ui_tx.send(UiAsyncMsg::PluginDialog(req));
        }
        crate::agent::plugins::PluginUiEvent::CommandsChanged(cmds) => {
            let _ = plugin_ui_tx.send(UiAsyncMsg::PluginCommands(cmds));
        }
        crate::agent::plugins::PluginUiEvent::SendMessage(msg) => {
            let _ = plugin_ui_tx.send(UiAsyncMsg::PluginMessage(msg));
        }
    });
    let plugins = Arc::new(crate::agent::plugins::PluginHost::new(
        crate::agent::plugins::PluginMode::Tui,
        plugin_options,
        plugin_sink,
    ));
    plugins.hydrate_session_entries(&rt_instance.session.entries);
    let pctx = rt_instance.plugin_session_context(provider.kind().as_str());
    plugins
        .start_session(if resumed { "resume" } else { "startup" }, &pctx)
        .await;
    app.plugin_commands = plugins.commands();
    rt_instance.plugins = Arc::clone(&plugins);
    let mut ui = Frontend {
        app,
        runtime: Arc::new(Mutex::new(rt_instance)),
        plugins,
        ui_prompt_active: false,
        active_dialog: None,
        dialog_queue: std::collections::VecDeque::new(),
        pending_config: Arc::new(std::sync::Mutex::new(Vec::new())),
        provider,
        auth_store,
        agent_tx,
        ui_tx,
        cancel_tx: watch::channel(false).0,
        steer_tx: None,
        probing: false,
        probing_jobs: false,
        jobs_delivery_pending: false,
        listing_files: false,
        files_at: None,
        session_lists: Arc::default(),
        #[cfg(windows)]
        paste_burst: paste_burst::PasteBurst::default(),
    };
    let mut quota_timer = tokio::time::interval(QUOTA_PROBE_EVERY);
    let mut vcs_timer = tokio::time::interval(Duration::from_secs(3));
    vcs_timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    vcs_timer.reset();
    ui.probe_vcs();
    let mut jobs_timer = tokio::time::interval(Duration::from_secs(1));
    jobs_timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut clock = tokio::time::interval(Duration::from_secs(1));
    clock.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut events = EventStream::new();
    let mut flow = Flow::Continue;
    let mut dirty = true;
    // Keep animation on a fixed cadence even when streaming events arrive faster.
    let mut animation = tokio::time::interval(Duration::from_millis(100));
    animation.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut last_title = String::new();
    let mut title_dirty = true;
    let stop_signal = crate::headless::terminated();
    tokio::pin!(stop_signal);
    if let Some(prompt) = first_prompt.filter(|p| !p.trim().is_empty()) {
        flow = ui.submit(prompt).await;
    }

    let loop_result: Result<()> = async {
    while flow == Flow::Continue {
        if dirty || title_dirty {
            let title = ui.title();
            if title != last_title {
                terminal::set_title(&title);
                last_title = title;
            }
            title_dirty = false;
        }
        if dirty {
            draw_frame(&mut screen, &frame_writer, &mut ui.app)?;
            dirty = false;
        }
        let notice_expires = ui.next_expiry();
        let paste_deadline = ui.paste_deadline();
        tokio::select! {
            _ = &mut stop_signal => flow = Flow::QuitNow,
            _ = async {
                if let Some(at) = paste_deadline {
                    tokio::time::sleep_until(tokio::time::Instant::from_std(at)).await;
                }
            }, if paste_deadline.is_some() => {
                flow = ui.flush_paste_due().await;
                dirty = true;
            }
            _ = clock.tick(), if !ui.app.alarms.is_empty() && !ui.app.runtime_busy() => {
                dirty |= ui.check_alarms();
            }
            _ = quota_timer.tick() => {
                quota_timer.reset();
                if ui.app.focused {
                    ui.probe_quota();
                }
            }
            _ = vcs_timer.tick(), if !ui.probing && ui.app.focused => ui.probe_vcs(),
            _ = jobs_timer.tick(), if !ui.probing_jobs && (ui.app.monitor.counts.running > 0 || matches!(ui.app.overlay, Some(Overlay::Jobs)) || (ui.jobs_delivery_pending && !ui.app.runtime_busy() && ui.app.overlay.is_none() && !ui.app.queue_paused)) => ui.probe_jobs(),
            _ = animation.tick(), if cfg!(windows) || ui.app.has_activity() => {
                #[cfg(windows)]
                {
                    terminal::repair_input_mode();
                    if !ui.app.has_activity() {
                        continue;
                    }
                }
                ui.app.spinner_tick = ui.app.spinner_tick.wrapping_add(1);
                // Background-only ticks change the tab and any live subagent / job rows.
                title_dirty = true;
                dirty |= ui.app.runtime_busy()
                    || ui.app.has_running_subagents()
                    || ui.app.monitor.counts.running > 0;
            }
            _ = tokio::time::sleep(Duration::from_millis(60)), if ui.app.is_edge_dragging() => {
                if let Some((mx, my)) = ui.app.drag_mouse_pos {
                    ui.app.update_drag_selection(mx, my, 1);
                    dirty = true;
                }
            }
            _ = async {
                if let Some(d) = notice_expires {
                    tokio::time::sleep(d + Duration::from_millis(20)).await;
                }
            }, if notice_expires.is_some() => {
                ui.expire_notices();
                dirty = true;
            }
            event = events.next() => {
                let gained_focus = matches!(event, Some(Ok(Event::FocusGained)));
                flow = match event {
                    Some(Ok(event)) => ui.on_event(event).await,
                    _ => Flow::QuitNow,
                };
                if gained_focus {
                    vcs_timer.reset_immediately();
                }
                if !ui.is_buffering_paste() {
                    dirty = true;
                }
            }
            Some(event) = agent_rx.recv() => {
                let mut ended = ui.on_agent_event(event);
                // A burst of deltas is one change on screen, not hundreds.
                for _ in 0..512 {
                    let Ok(event) = agent_rx.try_recv() else { break };
                    ended |= ui.on_agent_event(event);
                }
                if ended {
                    vcs_timer.reset_immediately();
                    if !ui.probing_jobs {
                        ui.probe_jobs();
                    }
                }
                dirty = true;
            }
            Some(msg) = ui_rx.recv() => {
                dirty |= ui.on_message(msg).await;
            }
        }
        ui.want_files();
        ui.sync_ui_prompt_state();
        if matches!(flow, Flow::OpenEditor | Flow::Suspend | Flow::Redraw) {
            if flow != Flow::Redraw {
                // The event reader would compete with the editor for keys.
                drop(events);
                terminal::leave();
                if flow == Flow::OpenEditor {
                    ui.edit_draft();
                } else {
                    terminal::suspend();
                }
                terminal::enter()?;
                last_title.clear();
                events = EventStream::new();
            }
            // Not `clear()`: it asks the terminal for the cursor position, and the
            // event reader takes the answer, which ends the session in an error.
            let area = screen.size()?.into();
            screen.resize(area)?;
            dirty = true;
            flow = Flow::Continue;
        }
    }

    Ok(())
    }.await;

    // Cancel any open or queued plugin dialogs before shutdown so plugins do not block.
    ui.cancel_all_dialogs();
    // A running turn holds the runtime, possibly for hours. Stop it, give it a
    // moment to record that, and leave regardless.
    let _ = ui.cancel_tx.send(true);
    let plugin_drain = Duration::from_millis(if flow == Flow::QuitNow { 300 } else { 1500 });
    ui.plugins.shutdown_session("quit", plugin_drain).await;
    let patience = Duration::from_millis(if flow == Flow::QuitNow { 0 } else { 3000 });
    let (exit_has_entries, flush_result) =
        match tokio::time::timeout(patience, ui.runtime.lock()).await {
            Ok(mut rt) => {
                let result = rt
                    .flush_plugin_entries()
                    .map_err(|e| e.context("Failed to save plugin entries on shutdown"));
                let cancels = rt.alarm_cancels.clone();
                let _ = cancels.apply(&mut rt.session);
                (!rt.session.entries.is_empty(), result)
            }
            Err(_) if !ui.plugins.has_pending_entries() => (true, Ok(())),
            Err(_) => (
                true,
                Err(anyhow::anyhow!(
                    "Could not save plugin entries on shutdown: runtime is still busy"
                )),
            ),
        };
    let alarms_left = ui.app.alarms.len();
    let exit_sid = ui.app.session_id;
    drop(screen);
    drop(guard);

    if exit_has_entries {
        if std::io::IsTerminal::is_terminal(&io::stdout()) {
            println!("\x1b[2mTo resume this session:\x1b[0m\ngap-harness --session {exit_sid}");
        } else {
            println!("To resume this session:\ngap-harness --session {exit_sid}");
        }
        if alarms_left > 0 {
            println!(
                "{alarms_left} alarm(s) are set and ring only while the session is open. To keep it waiting without a terminal:\ngap-harness --stay --session {exit_sid}"
            );
        }
    }

    match (loop_result, flush_result) {
        (Err(loop_err), Err(flush_err)) => Err(loop_err.context(format!("{flush_err:#}"))),
        (Err(err), _) | (_, Err(err)) => Err(err),
        (Ok(()), Ok(())) => Ok(()),
    }
}

impl Frontend {
    /// Time until the next temporary notice or dialog timeout should fire.
    fn next_expiry(&self) -> Option<Duration> {
        let now = Instant::now();
        let dialog_deadline = match &self.app.overlay {
            Some(Overlay::PluginDialog(d)) => d.deadline(),
            _ => None,
        };
        [
            self.app.ctrl_c_armed_until,
            self.app.copied_toast.as_ref().map(|(_, d)| *d),
            self.app.esc_armed_until,
            dialog_deadline,
        ]
        .into_iter()
        .flatten()
        .min()
        .map(|d| d.saturating_duration_since(now))
    }

    fn title(&self) -> String {
        let place = self
            .app
            .cwd
            .file_name()
            .unwrap_or_default()
            .to_string_lossy();
        let mut title = String::new();
        if self.app.has_activity() {
            title.push_str(hud::SPINNER_FRAMES[self.app.spinner_tick % hud::SPINNER_FRAMES.len()]);
            title.push(' ');
        }
        if matches!(self.app.ui_state, AgentUiState::Error) {
            title.push_str("✖ ");
        }
        let running = self.app.monitor.counts.running;
        let active_subagents = self.app.running_subagent_count();
        if !self.app.runtime_busy() {
            if active_subagents > 0 {
                title.push_str(&format!("SUB {active_subagents} · "));
            }
            if running > 0 {
                title.push_str(&format!("BG {running} · "));
            }
        }
        format!("{title}{place} · gap-harness")
    }

    /// Load the file list when `@` completion first needs it, and now and then
    /// afterwards: files come and go while the agent works.
    fn want_files(&mut self) {
        let fresh = self
            .files_at
            .is_some_and(|at| at.elapsed() < Duration::from_secs(10));
        if self.listing_files
            || self.app.file_query().is_none()
            || (fresh && self.app.files.is_some())
        {
            return;
        }
        self.listing_files = true;
        let cwd = self.app.cwd.clone();
        let tx = self.ui_tx.clone();
        tokio::task::spawn_blocking(move || {
            let files = files::list(&cwd);
            let _ = tx.send(UiAsyncMsg::FilesListed(cwd, files));
        });
    }

    fn edit_draft(&mut self) {
        let draft = self.app.take_input();
        match terminal::edit_externally(&draft) {
            Ok(text) => self.app.set_input(text),
            Err(e) => {
                self.app.set_input(draft);
                self.app.push_system(format!("Editor failed: {e:#}"));
            }
        }
    }

    fn expire_notices(&mut self) {
        if !self.app.esc_armed() {
            self.app.esc_armed_until = None;
        }
        if !self.app.ctrl_c_armed() {
            self.app.ctrl_c_armed_until = None;
        }
        if self.app.active_copied_toast().is_none() {
            self.app.copied_toast = None;
        }
        if let Some(Overlay::PluginDialog(d)) = &self.app.overlay
            && d.deadline().is_some_and(|at| Instant::now() >= at)
        {
            self.resolve_active_dialog(crate::agent::plugins::PluginDialogResponse::Cancelled);
        }
    }

    fn present_next_dialog(&mut self) {
        if self.active_dialog.is_some() {
            return;
        }
        let Some(req) = self.dialog_queue.pop_front() else {
            return;
        };
        let deadline = req
            .timeout_ms
            .map(|ms| Instant::now() + Duration::from_millis(ms));
        let state = match &req.kind {
            crate::agent::plugins::PluginDialogKind::Confirm { message } => {
                app::PluginDialogState::Confirm {
                    plugin_id: req.plugin_id.clone(),
                    title: req.title.clone(),
                    message: message.clone(),
                    selected_yes: true,
                    deadline,
                }
            }
            crate::agent::plugins::PluginDialogKind::Select { items } => {
                app::PluginDialogState::Select {
                    plugin_id: req.plugin_id.clone(),
                    title: req.title.clone(),
                    items: items.clone(),
                    selected: 0,
                    filter: String::new(),
                    deadline,
                }
            }
            crate::agent::plugins::PluginDialogKind::Input {
                placeholder,
                initial,
            } => app::PluginDialogState::Input {
                plugin_id: req.plugin_id.clone(),
                title: req.title.clone(),
                placeholder: placeholder.clone(),
                value: initial.clone(),
                deadline,
            },
        };
        self.active_dialog = Some(req);
        self.app.overlay = Some(Overlay::PluginDialog(state));
    }

    fn resolve_active_dialog(&mut self, response: crate::agent::plugins::PluginDialogResponse) {
        if matches!(self.app.overlay, Some(Overlay::PluginDialog(_))) {
            self.app.overlay = None;
        }
        if let Some(req) = self.active_dialog.take() {
            req.respond(response);
        }
        self.present_next_dialog();
    }

    fn cancel_all_dialogs(&mut self) {
        if matches!(self.app.overlay, Some(Overlay::PluginDialog(_))) {
            self.app.overlay = None;
        }
        if let Some(req) = self.active_dialog.take() {
            req.respond(crate::agent::plugins::PluginDialogResponse::Cancelled);
        }
        while let Some(req) = self.dialog_queue.pop_front() {
            req.respond(crate::agent::plugins::PluginDialogResponse::Cancelled);
        }
    }

    /// Between turns only; a running turn looks for itself.
    fn check_alarms(&mut self) -> bool {
        if self.app.runtime_busy() {
            return false;
        }
        let runtime = Arc::clone(&self.runtime);
        let Ok(mut rt) = runtime.try_lock() else {
            return false;
        };
        let ringing = rt.take_alarm();
        let next_alarms = rt.alarms();
        let changed = next_alarms.len() != self.app.alarms.len();
        self.app.alarms = next_alarms;
        drop(rt);
        if let Some(note) = ringing {
            self.app.push_system(&note);
            self.launch(note, false);
            return true;
        }
        changed
    }

    fn probe_jobs(&mut self) {
        self.probing_jobs = true;
        let root = self.app.jobs_dir.clone();
        let tx = self.ui_tx.clone();
        tokio::task::spawn_blocking(move || match jobs::monitor(&root) {
            Ok(records) => {
                let _ = tx.send(UiAsyncMsg::Jobs(root, records));
            }
            Err(_) => {
                let _ = tx.send(UiAsyncMsg::JobsProbeFailed);
            }
        });
    }

    fn probe_vcs(&mut self) {
        self.probing = true;
        let root = self.app.jobs_dir.clone();
        let cwd = self.app.cwd.clone();
        let tx = self.ui_tx.clone();
        tokio::task::spawn_blocking(move || {
            if let Ok(records) = jobs::monitor(&root) {
                let _ = tx.send(UiAsyncMsg::Jobs(root, records));
            }
            let vcs = hud::probe_vcs(&cwd);
            let _ = tx.send(UiAsyncMsg::VcsUpdated(cwd, vcs));
        });
    }

    fn paste_deadline(&self) -> Option<Instant> {
        #[cfg(windows)]
        {
            self.paste_burst.deadline()
        }
        #[cfg(not(windows))]
        {
            None
        }
    }

    fn is_buffering_paste(&self) -> bool {
        #[cfg(windows)]
        {
            self.paste_burst.is_buffering()
        }
        #[cfg(not(windows))]
        {
            false
        }
    }

    #[cfg(windows)]
    fn allow_paste_burst(&self) -> bool {
        matches!(
            self.app.overlay,
            None | Some(
                Overlay::ModelPicker { .. }
                    | Overlay::AccountPicker { .. }
                    | Overlay::SessionPicker { .. }
                    | Overlay::List(_)
                    | Overlay::PluginDialog(
                        app::PluginDialogState::Select { .. }
                            | app::PluginDialogState::Input { .. }
                    )
            )
        )
    }

    #[cfg(windows)]
    async fn apply_flushed(&mut self, flushed: paste_burst::Flushed) -> Flow {
        match flushed {
            paste_burst::Flushed::Key(key) => {
                if let Some(action) = input::handle_key(&mut self.app, key) {
                    return self.on_action(action).await;
                }
            }
            paste_burst::Flushed::Keys(keys) => {
                for key in keys {
                    if let Some(action) = input::handle_key(&mut self.app, key) {
                        let flow = self.on_action(action).await;
                        if flow != Flow::Continue {
                            return flow;
                        }
                    }
                }
            }
            paste_burst::Flushed::Paste(text) => self.on_paste(text),
        }
        Flow::Continue
    }

    async fn flush_paste_due(&mut self) -> Flow {
        #[cfg(windows)]
        if let Some(flushed) = self.paste_burst.flush_due(Instant::now()) {
            return self.apply_flushed(flushed).await;
        }
        Flow::Continue
    }

    async fn on_event(&mut self, event: Event) -> Flow {
        #[cfg(windows)]
        if let Event::Key(key) = event {
            let allow = self.allow_paste_burst();
            return match self.paste_burst.on_key(key, Instant::now(), allow) {
                paste_burst::PasteAction::Consumed => Flow::Continue,
                paste_burst::PasteAction::PassThrough(key) => {
                    if let Some(action) = input::handle_key(&mut self.app, key) {
                        return self.on_action(action).await;
                    }
                    Flow::Continue
                }
                paste_burst::PasteAction::FlushAndPassThrough { flushed, next } => {
                    let flow = self.apply_flushed(flushed).await;
                    if flow != Flow::Continue {
                        return flow;
                    }
                    if let Some(action) = input::handle_key(&mut self.app, next) {
                        return self.on_action(action).await;
                    }
                    Flow::Continue
                }
            };
        }
        #[cfg(windows)]
        if let Some(flushed) = self.paste_burst.flush_now() {
            let flow = self.apply_flushed(flushed).await;
            if flow != Flow::Continue {
                return flow;
            }
        }
        match event {
            Event::Key(key) => {
                if let Some(action) = input::handle_key(&mut self.app, key) {
                    return self.on_action(action).await;
                }
            }
            Event::Mouse(mouse) => mouse::handle_mouse(&mut self.app, mouse),
            Event::Paste(text) => self.on_paste(text),
            Event::Resize(_, _) => {
                self.app.selection = None;
                self.app.drag_mouse_pos = None;
                return Flow::Redraw;
            }
            Event::FocusGained => self.app.focused = true,
            Event::FocusLost => self.app.focused = false,
        }
        Flow::Continue
    }

    async fn on_action(&mut self, action: KeyAction) -> Flow {
        match action {
            KeyAction::QuitNow => {
                let _ = self.cancel_tx.send(true);
                return Flow::QuitNow;
            }
            KeyAction::Quit => return Flow::Quit,
            KeyAction::Abort => {
                if !*self.cancel_tx.borrow() {
                    let _ = self.cancel_tx.send(true);
                    let msg = if self.app.compacting {
                        "Cancelling compaction…"
                    } else {
                        "Cancelling current turn…"
                    };
                    self.app.push_system(msg);
                }
            }
            KeyAction::Submit(text) => return self.submit(text).await,
            KeyAction::OpenJobs => self.open_jobs_window(false),
            KeyAction::OpenSubagents => {
                self.app.overlay = Some(Overlay::Subagents);
            }
            KeyAction::CancelJob(id) => self.cancel_job_by_id(id),
            KeyAction::ClearJob(id) => self.clear_job_by_id(id),
            KeyAction::ClearDoneJobs => self.clear_done_jobs(),
            KeyAction::OpenModelPicker => return self.submit("/model".into()).await,
            KeyAction::SelectModel {
                model,
                target,
                persist,
            } => {
                self.select_model(model, target, persist).await;
            }
            KeyAction::ClearSubagentModel(target) => {
                self.clear_subagent_model(target).await;
            }
            KeyAction::CycleSubagentEffort(target) => {
                self.cycle_subagent_effort(target).await;
            }
            KeyAction::SelectAccount(name) => {
                self.select_account(&name).await;
            }
            KeyAction::RemoveAccount(name) => {
                self.remove_account(&name).await;
            }
            KeyAction::SelectSession(path) => {
                self.app.overlay = None;
                if self.app.runtime_busy() {
                    self.app.push_system(
                        "Cannot switch session while streaming or compacting; press Esc first.",
                    );
                } else {
                    self.open_session(path).await;
                }
            }
            KeyAction::DeleteSession(session) => {
                let current = self.app.session_path.clone();
                let path = session.path.clone();
                let cache = Arc::clone(&self.session_lists);
                let result = tokio::task::spawn_blocking(move || {
                    SessionStore::delete_history(&session, &current)?;
                    cache
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .forget(&session.path);
                    Ok::<_, anyhow::Error>(())
                })
                .await
                .map_err(anyhow::Error::from)
                .and_then(|result| result);
                if let Some(Overlay::SessionPicker {
                    sessions,
                    selected,
                    filter,
                    notice,
                    ..
                }) = &mut self.app.overlay
                {
                    *notice = Some(match result {
                        Ok(()) => {
                            sessions.retain(|item| item.path != path);
                            *selected = (*selected).min(
                                app::filter_sessions(sessions, filter)
                                    .len()
                                    .saturating_sub(1),
                            );
                            "Session history deleted.".into()
                        }
                        Err(error) => format!("Delete failed: {error:#}"),
                    });
                }
            }
            KeyAction::SelectTheme(theme) => self.select_theme(theme),
            KeyAction::CycleThinkingEffort => self.cycle_thinking_effort().await,
            KeyAction::SendQueuedNow => self.send_queued_now(),
            KeyAction::ToggleSessionScope => self.toggle_session_scope(),
            KeyAction::GoBack => self.choose_restore_point().await,
            KeyAction::SearchHistory => self.search_history(),
            KeyAction::Choose(kind, value) => {
                self.app.overlay = None;
                match kind {
                    ListKind::Plugins => self.plugin(&value).await,
                    ListKind::History => self.app.set_input(value),
                    ListKind::Restore => self.restore(&value).await,
                }
            }
            KeyAction::ResolvePluginDialog(resp) => {
                self.resolve_active_dialog(resp);
            }
            KeyAction::OpenEditor => return Flow::OpenEditor,
            KeyAction::Suspend => return Flow::Suspend,
            KeyAction::Redraw => return Flow::Redraw,
            #[cfg(windows)]
            KeyAction::PasteClipboard => {
                if let Ok(Some(text)) = windows_clipboard::read()
                    && !text.is_empty()
                {
                    self.on_paste(text);
                }
            }
        }
        Flow::Continue
    }

    async fn submit(&mut self, text: String) -> Flow {
        // Absolute paths and pasted text also begin with a slash.
        let first_token = text.split_whitespace().next().unwrap_or("");
        if slash::is_command(&text) || self.plugins.find_command(first_token).is_some() {
            self.app.jump_to_bottom();
            self.run_command(&text).await;
            if self.app.should_quit {
                return Flow::Quit;
            }
            return Flow::Continue;
        }
        self.app.record_history(&text);
        history::append(&self.app.cwd, text.trim());
        let text = match self.plugins.on_input(&text, "tui").await {
            crate::agent::plugins::InputOutcome::Handled => return Flow::Continue,
            crate::agent::plugins::InputOutcome::Continue(next) => next,
        };
        if let Some(command) = text
            .strip_prefix('!')
            .map(str::trim)
            .filter(|c| !c.is_empty())
        {
            self.run_shell(command.to_owned());
            return Flow::Continue;
        }
        self.app.queue_paused = false;
        if self.app.runtime_busy() {
            self.app.follow_up_queue.push_back(text);
        } else {
            self.start_turn(text);
        }
        Flow::Continue
    }

    fn start_turn(&mut self, text: String) {
        self.launch(text, true);
    }

    /// `asked` is false when continuing a request that is already on screen.
    fn launch(&mut self, text: String, asked: bool) {
        if asked {
            self.app.set_last_request(&text);
            self.app.blocks.push(UiBlock::User(text.clone()));
        }
        // A background catalog refresh or account change may have narrowed the
        // choices since the last keypress. Keep the HUD and this turn in sync.
        let mut adjusted = None;
        if self.app.provider == ProviderKind::Codex
            && let Some(level) = self.app.effort.as_deref()
        {
            let chosen = crate::model_default::clamp_thinking_level(
                self.app.provider,
                &self.app.model,
                level,
            );
            if chosen != level {
                self.app.push_system(format!(
                    "Thinking level {level} unavailable for {}. Using {chosen}.",
                    self.app.model
                ));
                self.app.effort = Some(chosen.clone());
                adjusted = Some(chosen);
            }
        }
        self.app.push_waiting();
        let cancel_rx = self.begin(AgentUiState::Working);
        let (steer_tx, steer_rx) = mpsc::unbounded_channel();
        self.steer_tx = Some(steer_tx);

        let rt = Arc::clone(&self.runtime);
        let pending = Arc::clone(&self.pending_config);
        let prov = Arc::clone(&self.provider);
        let ev_tx = self.agent_tx.clone();
        tokio::spawn(async move {
            let mut guard = rt.lock().await;
            let updates: Vec<_> = pending
                .lock()
                .map(|mut q| std::mem::take(&mut *q))
                .unwrap_or_default();
            for apply in updates {
                apply(&mut guard);
            }
            if let Some(level) = adjusted {
                guard.reasoning_effort = Some(level);
            }
            let _ = guard
                .run_turn_with_steer(&prov, text, ev_tx, cancel_rx, Some(steer_rx))
                .await;
        });
    }

    /// Mark the interface busy; returns what Esc will signal.
    fn begin(&mut self, state: AgentUiState) -> watch::Receiver<bool> {
        self.app.busy = true;
        self.app.ui_state = state;
        self.app.turn_started_at = Some(Instant::now());
        self.app.jump_to_bottom();
        let (tx, rx) = watch::channel(false);
        self.cancel_tx = tx;
        rx
    }

    /// Mark compaction running; returns what Esc will signal.
    pub(super) fn begin_compact(&mut self) -> watch::Receiver<bool> {
        self.app.compacting = true;
        self.app.ui_state = AgentUiState::Compacting;
        self.app.jump_to_bottom();
        let (tx, rx) = watch::channel(false);
        self.cancel_tx = tx;
        rx
    }

    fn run_shell(&mut self, command: String) {
        if self.app.runtime_busy() {
            self.app.push_system(
                "A shell command can run when this turn or compaction ends. Esc stops it.",
            );
            return;
        }
        let id = format!("shell-{}", uuid::Uuid::new_v4());
        self.app.blocks.push(UiBlock::Tool {
            id: id.clone(),
            name: "shell".into(),
            args: serde_json::json!({ "command": command }),
            output: String::new(),
            done: false,
            is_error: false,
            started_at: Some(Instant::now()),
            elapsed_ms: None,
        });
        let cancel_rx = self.begin(AgentUiState::ToolUse("shell".into()));
        let rt = Arc::clone(&self.runtime);
        let tx = self.agent_tx.clone();
        tokio::spawn(async move {
            let result = rt
                .lock()
                .await
                .run_user_shell(&command, &id, &tx, cancel_rx)
                .await;
            if let Err(e) = result {
                let _ = tx.send(AgentEvent::Error {
                    kind: crate::agent::runner::ErrorKind::Other,
                    message: e.to_string(),
                });
            }
            let _ = tx.send(AgentEvent::TurnDone {
                status: RunStatus::Completed,
            });
        });
    }

    async fn select_model(&mut self, model: ModelInfo, target: ModelPickerTarget, persist: bool) {
        if !target.is_subagent() || model.provider != self.app.provider {
            self.app.overlay = None;
        }
        if target.is_subagent() && model.provider != self.app.provider {
            self.app
                .push_system("Provider changed. Reopen the model picker.");
            return;
        }
        if persist && target == ModelPickerTarget::Main {
            match ModelDefault::save(&model) {
                Ok(default) => self.app.saved_model = Some(default),
                Err(e) => {
                    self.app.push_system(format!("{e:#}"));
                    return;
                }
            }
        }
        match target {
            ModelPickerTarget::Main => {
                let window = match model.context_window {
                    0 if model.provider == self.app.provider => self.app.context_window,
                    0 => model.provider.default_context_window(),
                    known => known,
                };
                if let Err(e) = self.use_model(model.provider, &model.id, window).await {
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
                self.app.push_system(format!(
                    "{} {}/{}{effort_note}",
                    if persist {
                        "Default model set to"
                    } else {
                        "Switched model to"
                    },
                    model.provider.as_str(),
                    model.id
                ));
            }
            ModelPickerTarget::Compaction => {
                let qualified = format!("{}/{}", model.provider.as_str(), model.id);
                self.compact_model(&qualified).await;
            }
            ModelPickerTarget::Subagent | ModelPickerTarget::Worker | ModelPickerTarget::Fast => {
                let role = target.subagent_role().expect("subagent target has role");
                if persist {
                    match crate::model_default::SubagentModelDefaults::set(
                        self.app.provider,
                        role,
                        &model.id,
                    ) {
                        Ok(saved) => self.app.saved_subagent_models = saved,
                        Err(e) => {
                            self.app.push_system(format!("{e:#}"));
                            return;
                        }
                    }
                }
                let id = model.id.clone();
                self.set_role_model(role, Some(id)).await;
                let verb = if persist {
                    "default saved"
                } else {
                    "set for session"
                };
                self.app.push_system(format!(
                    "{} model {verb}: {}/{}",
                    role.label(),
                    model.provider.as_str(),
                    model.id
                ));
            }
        }
    }

    async fn clear_subagent_model(&mut self, target: ModelPickerTarget) {
        let Some(role) = target.subagent_role() else {
            return;
        };
        if let Ok(saved) =
            crate::model_default::SubagentModelDefaults::clear(self.app.provider, role)
        {
            self.app.saved_subagent_models = saved;
        }
        if let Ok(saved) =
            crate::model_default::SubagentModelDefaults::clear_effort(self.app.provider, role)
        {
            self.app.saved_subagent_models = saved;
        }
        self.set_role_model(role, None).await;
        self.set_role_effort(role, None).await;
        self.app.push_system(format!(
            "Cleared {} model & thinking (now inheriting).",
            role.label()
        ));
    }

    async fn cycle_subagent_effort(&mut self, target: ModelPickerTarget) {
        let Some(role) = target.subagent_role() else {
            return;
        };
        let effective_model = self
            .app
            .subagent_models
            .get(role)
            .or(self.app.subagent_models.subagent.as_deref())
            .unwrap_or(self.app.model.as_str())
            .to_owned();
        let next = crate::model_default::cycle_subagent_thinking_level(
            self.app.provider,
            &effective_model,
            self.app.subagent_models.effort(role),
        );
        let save_res = match next.as_deref() {
            Some(level) => crate::model_default::SubagentModelDefaults::set_effort(
                self.app.provider,
                role,
                level,
            ),
            None => {
                crate::model_default::SubagentModelDefaults::clear_effort(self.app.provider, role)
            }
        };
        match save_res {
            Ok(saved) => self.app.saved_subagent_models = saved,
            Err(e) => {
                self.app.push_system(format!("{e:#}"));
                return;
            }
        }
        self.set_role_effort(role, next.clone()).await;
        match next {
            Some(level) => self
                .app
                .push_system(format!("{} thinking saved: {level}", role.label())),
            None => self.app.push_system(format!(
                "Cleared {} thinking (now inheriting).",
                role.label()
            )),
        }
    }

    fn probe_quota(&mut self) {
        self.app.hud_quota_req += 1;
        let request = self.app.hud_quota_req;
        let Some(name) = self.app.active_account.clone() else {
            return;
        };
        let provider = self.provider.clone();
        let tx = self.ui_tx.clone();
        tokio::spawn(async move {
            let label = match provider.as_ref() {
                ProviderClient::CodeBuddy(p) => p
                    .remaining_credits(&name)
                    .await
                    .map(|v| format!("{v:.2} pts left")),
                ProviderClient::Codex(p) => p
                    .quota_for(&name)
                    .await
                    .as_ref()
                    .and_then(hud::codex_quota_label),
                ProviderClient::Custom(_) => None,
            };
            let _ = tx.send(UiAsyncMsg::HudQuota(request, label));
        });
    }

    pub(super) fn refresh_active_account(&mut self) {
        if let ProviderClient::Codex(client) = self.provider.as_ref() {
            client.refresh_efforts_if_stale();
        }
        self.app.active_account = crate::provider::auth_store::provider_auth_key(self.app.provider)
            .and_then(|k| self.auth_store.active_account(k))
            .map(|a| a.name);
        self.app.hud_quota = None;
        self.probe_quota();
    }

    pub(super) async fn select_account(&mut self, name: &str) {
        self.app.overlay = None;
        let Some(key) = crate::provider::auth_store::provider_auth_key(self.app.provider) else {
            self.app.push_system(
                "Custom endpoints use providers.json API keys rather than OAuth accounts.",
            );
            return;
        };
        match self.auth_store.switch_account(key, name).await {
            Ok(acc) => {
                // Rebuild provider client so any per-account model cache is dropped immediately.
                if let Ok(client) = ProviderClient::new(self.app.provider, self.auth_store.clone())
                {
                    self.provider = Arc::new(client);
                }
                self.refresh_active_account();
                let meta = [acc.email.as_deref(), acc.plan_type.as_deref()]
                    .into_iter()
                    .flatten()
                    .filter(|s| *s != acc.name)
                    .collect::<Vec<_>>()
                    .join(" · ");
                let suffix = if meta.is_empty() {
                    String::new()
                } else {
                    format!(" ({meta})")
                };
                self.app.push_system(format!(
                    "Switched {} account to '{}'{suffix}. Run /model to refresh this account's models.",
                    self.app.provider.as_str(),
                    acc.name
                ));
            }
            Err(e) => self.app.push_system(format!("{e:#}")),
        }
    }

    pub(super) async fn remove_account(&mut self, name: &str) {
        let Some(key) = crate::provider::auth_store::provider_auth_key(self.app.provider) else {
            return;
        };
        match self.auth_store.remove_account(key, name).await {
            Ok(next_active) => {
                if let Ok(client) = ProviderClient::new(self.app.provider, self.auth_store.clone())
                {
                    self.provider = Arc::new(client);
                }
                self.refresh_active_account();
                if let Some(Overlay::AccountPicker {
                    accounts, selected, ..
                }) = &mut self.app.overlay
                {
                    *accounts = self.auth_store.list_accounts(key).unwrap_or_default();
                    if accounts.is_empty() {
                        self.app.overlay = None;
                    } else {
                        *selected = (*selected).min(accounts.len().saturating_sub(1));
                    }
                }
                let next_note = next_active
                    .map(|a| format!("; active account is now '{}'", a.name))
                    .unwrap_or_else(|| "; no remaining accounts".into());
                self.app
                    .push_system(format!("Removed account '{name}'{next_note}."));
            }
            Err(e) => self.app.push_system(format!("{e:#}")),
        }
    }

    fn select_theme(&mut self, theme: ThemeId) {
        self.app.overlay = None;
        self.app.theme = theme;
        match theme.save() {
            Ok(()) => {
                self.app
                    .push_system(format!("Theme set to {} ({})", theme.name(), theme.slug()))
            }
            Err(e) => self.app.push_system(format!(
                "Switched theme to {} (not saved: {e:#})",
                theme.name()
            )),
        }
    }

    async fn cycle_thinking_effort(&mut self) {
        let provider = self.app.provider;
        let model = self.app.model.clone();
        let Some(next) = crate::model_default::cycle_thinking_level(
            provider,
            &model,
            self.app.effort.as_deref(),
        ) else {
            let levels = crate::model_default::supported_thinking_levels(provider, &model);
            let fixed = levels.first().map(String::as_str).unwrap_or("off");
            self.app.copied_toast = Some((
                format!("Thinking fixed: {fixed}"),
                Instant::now() + Duration::from_millis(1800),
            ));
            return;
        };
        let saved = match crate::model_default::ModelThinkingLevels::set(provider, &model, &next) {
            Ok(clamped) => clamped,
            Err(_) => next,
        };
        self.app.effort = Some(saved.clone());
        let effort_for_rt = Some(saved.clone());
        self.configure(move |rt| rt.reasoning_effort = effort_for_rt)
            .await;
        self.app.copied_toast = Some((
            format!("Thinking level: {saved}"),
            Instant::now() + Duration::from_millis(1800),
        ));
    }

    fn send_queued_now(&mut self) {
        if self.app.compacting {
            self.app.queue_paused = false;
            return;
        }
        let Some(msg) = self.app.follow_up_queue.pop_front() else {
            return;
        };
        self.app.queue_paused = false;
        if !self.app.busy {
            self.start_turn(msg);
            return;
        }
        let delivered = self
            .steer_tx
            .as_ref()
            .is_some_and(|tx| tx.send(msg.clone()).is_ok());
        if !delivered {
            // Background turn just finished; let TurnDone launch it next.
            self.app.follow_up_queue.push_front(msg);
        }
    }

    pub(super) fn spawn_session_list(&mut self, all_workspaces: bool) {
        self.app.session_list_req = self.app.session_list_req.wrapping_add(1);
        let request = self.app.session_list_req;
        self.app.sessions_pending = true;
        self.app.resume_when_loaded = false;
        let cwd = self.app.cwd.clone();
        let tx = self.ui_tx.clone();
        let cache = Arc::clone(&self.session_lists);
        tokio::task::spawn_blocking(move || {
            let mut cache = cache.lock().unwrap_or_else(|e| e.into_inner());
            let res = if all_workspaces {
                cache.list_all()
            } else {
                cache.list_for_cwd(&cwd)
            };
            let _ = tx.send(UiAsyncMsg::SessionsLoaded {
                request,
                all_workspaces,
                result: res.map_err(|e| e.to_string()),
            });
        });
    }

    fn toggle_session_scope(&mut self) {
        let next_all = if let Some(Overlay::SessionPicker {
            sessions,
            selected,
            all_workspaces,
            ..
        }) = &mut self.app.overlay
        {
            *all_workspaces = !*all_workspaces;
            sessions.clear();
            *selected = 0;
            Some(*all_workspaces)
        } else {
            None
        };
        if let Some(all) = next_all {
            self.spawn_session_list(all);
        }
    }

    fn on_paste(&mut self, text: String) {
        self.app.resume_when_loaded = false;
        let text = text.replace("\r\n", "\n").replace('\r', "\n");
        let text: String = text
            .chars()
            .filter(|c| !c.is_control() || matches!(c, '\n' | '\t'))
            .collect();
        match &mut self.app.overlay {
            Some(Overlay::ModelPicker {
                filter, selected, ..
            })
            | Some(Overlay::AccountPicker {
                filter, selected, ..
            }) => {
                filter.push_str(&text.split_whitespace().collect::<Vec<_>>().join(" "));
                *selected = 0;
            }
            Some(Overlay::SessionPicker {
                filter,
                selected,
                confirm_delete,
                notice,
                ..
            }) => {
                *confirm_delete = None;
                *notice = None;
                filter.push_str(&text.split_whitespace().collect::<Vec<_>>().join(" "));
                *selected = 0;
            }
            Some(Overlay::ThemePicker { .. }) | Some(Overlay::Help) | Some(Overlay::Hotkeys) => {}
            Some(Overlay::List(list)) => {
                list.filter.push_str(&text::one_line(&text));
                list.selected = 0;
            }
            Some(Overlay::PluginDialog(app::PluginDialogState::Select {
                filter,
                selected,
                ..
            })) => {
                filter.push_str(&text::one_line(&text));
                *selected = 0;
            }
            Some(Overlay::PluginDialog(app::PluginDialogState::Input { value, .. })) => {
                value.push_str(&text::one_line(&text));
            }
            Some(Overlay::PluginDialog(app::PluginDialogState::Confirm { .. })) => {}
            Some(Overlay::Jobs | Overlay::Subagents | Overlay::Pager { .. }) => {}
            None => self.app.paste(&text),
        }
    }

    /// Returns whether a turn just ended.
    fn on_agent_event(&mut self, event: AgentEvent) -> bool {
        let was_busy = self.app.busy;
        let took = self
            .app
            .turn_started_at
            .map(|at| at.elapsed())
            .unwrap_or_default();
        let was_aborted =
            matches!(event, AgentEvent::TurnDone { status } if status != RunStatus::Completed);
        if matches!(&event, AgentEvent::ToolCallEnd { name, .. } if name == "bg_task") {
            self.probe_jobs();
        }
        self.app.apply_agent_event(event);
        if !was_busy || self.app.busy {
            return false;
        }
        self.steer_tx = None;
        // Someone who just typed is watching; someone who looked away is not.
        let idle = self.app.last_key_at.elapsed();
        if !self.app.focused || (took > Duration::from_secs(30) && idle > Duration::from_secs(30)) {
            let place = self
                .app
                .cwd
                .file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .into_owned();
            terminal::notify(&format!(
                "gap-harness · {place}: {}",
                if was_aborted { "stopped" } else { "finished" }
            ));
        }
        if was_aborted {
            if !self.app.follow_up_queue.is_empty() {
                self.app.queue_paused = true;
            }
        } else if !self.app.queue_paused
            && let Some(next) = self.app.follow_up_queue.pop_front()
        {
            self.start_turn(next);
        }
        true
    }

    fn sync_ui_prompt_state(&mut self) {
        let prompt = match &self.app.overlay {
            Some(Overlay::ModelPicker { .. }) => Some(("picker", "Select model".to_owned())),
            Some(Overlay::AccountPicker { .. }) => Some(("picker", "Select account".to_owned())),
            Some(Overlay::SessionPicker { .. }) => Some(("picker", "Select session".to_owned())),
            Some(Overlay::ThemePicker { .. }) => Some(("picker", "Select theme".to_owned())),
            Some(Overlay::List(list)) => {
                let title = match list.kind {
                    ListKind::Plugins => "Select plugin",
                    ListKind::History => "Search history",
                    ListKind::Restore => "Restore checkpoint",
                };
                Some(("picker", title.to_owned()))
            }
            Some(Overlay::PluginDialog(d)) => Some((d.kind_name(), d.title().to_owned())),
            _ => None,
        };
        match (self.ui_prompt_active, prompt) {
            (false, Some((kind, title))) => {
                self.ui_prompt_active = true;
                self.plugins.notify_ui_prompt_start(kind, &title);
            }
            (true, None) => {
                self.ui_prompt_active = false;
                self.plugins.notify_ui_prompt_end();
            }
            _ => {}
        }
    }

    async fn on_message(&mut self, msg: UiAsyncMsg) -> bool {
        match msg {
            UiAsyncMsg::Notice(s) => {
                self.app.push_system(s);
                true
            }
            UiAsyncMsg::PluginStatus { key, text } => {
                match text {
                    Some(v) => {
                        self.app.plugin_statuses.insert(key, v);
                    }
                    None => {
                        self.app.plugin_statuses.remove(&key);
                    }
                }
                true
            }
            UiAsyncMsg::PluginWidget { key, lines } => {
                match lines {
                    Some(v) => {
                        self.app.plugin_widgets.insert(key, v);
                    }
                    None => {
                        self.app.plugin_widgets.remove(&key);
                    }
                }
                true
            }
            UiAsyncMsg::PluginDialog(req) => {
                self.dialog_queue.push_back(req);
                self.present_next_dialog();
                true
            }
            UiAsyncMsg::PluginCommands(cmds) => {
                self.app.plugin_commands = cmds;
                true
            }
            UiAsyncMsg::PluginCommandFinished {
                generation,
                cmd,
                result,
            } => self.finish_plugin_command(generation, cmd, result),
            UiAsyncMsg::PluginMessage(msg) => {
                if self.app.runtime_busy() {
                    match msg.deliver_as {
                        crate::agent::plugins::DeliveryMode::Steer => {
                            let delivered = self
                                .steer_tx
                                .as_ref()
                                .is_some_and(|tx| tx.send(msg.content.clone()).is_ok());
                            if !delivered {
                                self.app.follow_up_queue.push_back(msg.content);
                            }
                        }
                        crate::agent::plugins::DeliveryMode::FollowUp => {
                            self.app.follow_up_queue.push_back(msg.content);
                        }
                        crate::agent::plugins::DeliveryMode::NextTurn => {
                            self.plugins.enqueue_next_turn(msg.content);
                        }
                    }
                } else if msg.trigger_turn {
                    self.app
                        .push_system(format!("[{}] triggered turn", msg.plugin_id));
                    self.launch(msg.content, true);
                } else {
                    self.plugins.enqueue_next_turn(msg.content);
                }
                true
            }
            UiAsyncMsg::LoginCompleted(s) => {
                if let Ok(client) = ProviderClient::new(self.app.provider, self.auth_store.clone())
                {
                    self.provider = Arc::new(client);
                }
                self.refresh_active_account();
                self.app.push_system(s);
                true
            }
            UiAsyncMsg::HudQuota(request, label) => {
                if request != self.app.hud_quota_req {
                    return false;
                }
                self.app.hud_quota = label;
                true
            }
            UiAsyncMsg::AccountQuotas { request, quotas } => {
                if request != self.app.account_quota_req {
                    return false;
                }
                self.app.account_quotas_pending = false;
                if let Some(Overlay::AccountPicker { accounts, .. }) = &mut self.app.overlay {
                    for acc in accounts.iter_mut() {
                        if acc.plan_type.is_none()
                            && let Some(plan) =
                                quotas.get(&acc.name).and_then(|q| q.plan_type.as_deref())
                        {
                            acc.plan_type = Some(plan.to_owned());
                        }
                    }
                }
                self.app.account_quotas = quotas;
                true
            }
            UiAsyncMsg::Compacted { result, cancelled } => {
                self.app.compacting = false;
                if !self.app.busy {
                    self.app.ui_state = AgentUiState::Ready;
                }
                match result {
                    Ok((notice, est_context_tokens)) => {
                        self.app.usage = Default::default();
                        self.app.est_context_tokens = est_context_tokens;
                        self.app.push_system(notice);
                    }
                    Err(notice) => self.app.push_system(notice),
                }
                if cancelled {
                    if !self.app.follow_up_queue.is_empty() {
                        self.app.queue_paused = true;
                    }
                } else if !self.app.busy
                    && !self.app.queue_paused
                    && let Some(next) = self.app.follow_up_queue.pop_front()
                {
                    self.start_turn(next);
                }
                true
            }
            UiAsyncMsg::JobsProbeFailed => {
                self.probing_jobs = false;
                false
            }
            UiAsyncMsg::Jobs(root, records) => {
                self.probing_jobs = false;
                if root != self.app.jobs_dir {
                    return false;
                }
                let mut changed = false;
                let runtime = Arc::clone(&self.runtime);
                if !self.app.runtime_busy() && self.app.overlay.is_none() && !self.app.queue_paused
                {
                    if let Ok(mut rt) = runtime.try_lock() {
                        if let Some(note) = jobs::pending(&rt.session, &records)
                            && rt.last_run() == Some(RunStatus::Completed)
                            && rt.session.begin_write().is_ok()
                        {
                            drop(rt);
                            self.jobs_delivery_pending = false;
                            self.app.push_system(&note);
                            self.launch(note, false);
                            changed = true;
                        } else {
                            self.jobs_delivery_pending = false;
                        }
                    } else if records.iter().any(|j| !jobs::active(j)) {
                        self.jobs_delivery_pending = true;
                    }
                } else if records.iter().any(|j| !jobs::active(j)) {
                    self.jobs_delivery_pending = true;
                }
                let browsing = matches!(self.app.overlay, Some(Overlay::Jobs));
                self.app.monitor.update(records, browsing) || changed
            }
            UiAsyncMsg::JobFocus {
                root,
                records,
                id,
                raw,
            } => {
                if root == self.app.jobs_dir {
                    self.app.monitor.update(records, true);
                    self.app.monitor.select_by_id(&id);
                    self.app.monitor.set_raw(raw);
                    self.app.overlay = Some(Overlay::Jobs);
                    return true;
                }
                false
            }
            UiAsyncMsg::JobActionDone {
                root,
                records,
                notice,
            } => {
                if root == self.app.jobs_dir {
                    let browsing = matches!(self.app.overlay, Some(Overlay::Jobs));
                    self.app.monitor.update(records, browsing);
                    if browsing {
                        self.app.monitor.set_notice(notice);
                    } else {
                        self.app.push_system(notice);
                    }
                    return true;
                }
                false
            }
            UiAsyncMsg::VcsUpdated(cwd, vcs) => {
                self.probing = false;
                if cwd == self.app.cwd && self.app.vcs != vcs {
                    self.app.vcs = vcs;
                    return true;
                }
                false
            }
            UiAsyncMsg::FilesListed(cwd, files) => {
                self.listing_files = false;
                self.files_at = Some(Instant::now());
                if cwd == self.app.cwd {
                    self.app.files = Some(Arc::new(files));
                    self.app.files_version = self.app.files_version.wrapping_add(1);
                    return true;
                }
                false
            }
            UiAsyncMsg::Pager(title, lines) => {
                self.app.overlay = Some(Overlay::Pager {
                    title,
                    lines,
                    scroll: 0,
                    hscroll: 0,
                });
                true
            }
            UiAsyncMsg::SessionsLoaded {
                request,
                all_workspaces,
                result,
            } => {
                if request != self.app.session_list_req {
                    return false;
                }
                self.app.sessions_pending = false;
                match result {
                    Ok(items) => {
                        if let Some(Overlay::SessionPicker {
                            sessions,
                            selected,
                            all_workspaces: cur_all,
                            filter,
                            ..
                        }) = &mut self.app.overlay
                        {
                            *cur_all = all_workspaces;
                            *sessions = items;
                            let filtered = app::filter_sessions(sessions, filter);
                            *selected = (*selected).min(filtered.len().saturating_sub(1));
                            if std::mem::take(&mut self.app.resume_when_loaded)
                                && let Some(item) = filtered.get(*selected)
                            {
                                let path = item.path.clone();
                                self.on_action(KeyAction::SelectSession(path)).await;
                            }
                        }
                    }
                    Err(e) => {
                        if matches!(self.app.overlay, Some(Overlay::SessionPicker { .. })) {
                            self.app.overlay = None;
                            self.app
                                .push_system(format!("Failed to list sessions: {e}"));
                        }
                    }
                }
                true
            }
            UiAsyncMsg::Models {
                request,
                models,
                target,
            } => {
                if let Some(active) = models.iter().find(|m| {
                    m.provider == self.app.provider
                        && m.id == self.app.model
                        && m.context_window > 0
                }) && self.app.context_window != active.context_window
                {
                    let window = active.context_window;
                    self.app.context_window = window;
                    self.configure(move |rt| rt.context_window = window).await;
                }
                self.app.show_models(request, models, target);
                true
            }
            UiAsyncMsg::ModelsComplete(request) => {
                if request == self.app.model_list {
                    self.app.models_pending = false;
                    return true;
                }
                false
            }
        }
    }
}

struct FrameBuffer<W: io::Write> {
    inner: W,
    pending: Vec<u8>,
    buffering: bool,
}

struct FrameWriter<W: io::Write>(Arc<std::sync::Mutex<FrameBuffer<W>>>);

impl<W: io::Write> Clone for FrameWriter<W> {
    fn clone(&self) -> Self {
        Self(Arc::clone(&self.0))
    }
}

impl<W: io::Write> FrameWriter<W> {
    fn new(inner: W) -> Self {
        Self(Arc::new(std::sync::Mutex::new(FrameBuffer {
            inner,
            pending: Vec::with_capacity(8192),
            buffering: false,
        })))
    }

    fn begin_frame(&self) {
        let mut buf = self.0.lock().unwrap_or_else(|e| e.into_inner());
        buf.pending.clear();
        buf.buffering = true;
    }

    fn commit_frame(&self) -> io::Result<()> {
        let mut buf = self.0.lock().unwrap_or_else(|e| e.into_inner());
        buf.buffering = false;
        let res = if !buf.pending.is_empty() {
            let FrameBuffer { inner, pending, .. } = &mut *buf;
            inner.write_all(pending).and_then(|()| inner.flush())
        } else {
            Ok(())
        };
        buf.pending.clear();
        res
    }
}

impl<W: io::Write> io::Write for FrameWriter<W> {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        let mut buf = self.0.lock().unwrap_or_else(|e| e.into_inner());
        if buf.buffering {
            buf.pending.extend_from_slice(data);
            Ok(data.len())
        } else {
            buf.inner.write(data)
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        let mut buf = self.0.lock().unwrap_or_else(|e| e.into_inner());
        if buf.buffering {
            Ok(())
        } else {
            buf.inner.flush()
        }
    }
}

fn sync_update_supported() -> bool {
    #[cfg(windows)]
    {
        crossterm::ansi_support::supports_ansi()
    }
    #[cfg(not(windows))]
    {
        true
    }
}

fn draw_frame<W: io::Write>(
    screen: &mut Terminal<EmojiSafe<FrameWriter<W>>>,
    writer: &FrameWriter<W>,
    app: &mut AppState,
) -> io::Result<()> {
    draw_frame_with_sync(screen, writer, app, sync_update_supported())
}

fn draw_frame_with_sync<W: io::Write>(
    screen: &mut Terminal<EmojiSafe<FrameWriter<W>>>,
    writer: &FrameWriter<W>,
    app: &mut AppState,
    sync: bool,
) -> io::Result<()> {
    use crossterm::terminal::{BeginSynchronizedUpdate, EndSynchronizedUpdate};

    // Ratatui shows the cursor at the last changed cell before moving it.
    // Hide it through the diff and, when synchronized output is available,
    // flush the entire frame in one write so Windows ConHost alt-screen cannot
    // expose the cursor mid-update.
    if sync {
        writer.begin_frame();
    }
    let draw = (|| -> io::Result<()> {
        if sync {
            crossterm::queue!(
                screen.backend_mut(),
                BeginSynchronizedUpdate,
                crossterm::cursor::Hide
            )?;
        } else {
            crossterm::queue!(screen.backend_mut(), crossterm::cursor::Hide)?;
        }
        let mut cursor = None;
        screen.draw(|frame| cursor = render::draw_content(frame, app))?;
        if let Some(position) = cursor {
            screen.set_cursor_position(position)?;
            screen.show_cursor()?;
        }
        Ok(())
    })();
    let end = if sync {
        let end_sync = crossterm::queue!(screen.backend_mut(), EndSynchronizedUpdate);
        let commit = writer.commit_frame();
        end_sync.and(commit)
    } else {
        io::Write::flush(screen.backend_mut())
    };
    draw.and(end)
}
