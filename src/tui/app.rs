#[path = "editor.rs"]
mod editor;

use crate::agent::plan::PlanState;
use crate::agent::runner::{AgentRuntime, SubagentActivity, SubagentStatus};
use crate::agent::schedule::{Alarm, UserCancels};
use crate::agent::session::SessionSummary;
use crate::provider::types::{ModelInfo, ProviderKind, Usage};
use crate::tui::hud::VcsInfo;
pub use crate::tui::selection::{
    EditorRow, LineBreak, RowWrap, SelectionTarget, TextSelection,
    extract_transcript_selection_with_wraps,
};
#[cfg(test)]
pub use crate::tui::selection::{extract_editor_selection, extract_transcript_selection};
pub use crate::tui::slash::{CompletionItem, SLASH_COMMANDS};
use crate::tui::text::one_line;
use crate::tui::theme::ThemeId;
use chrono::{DateTime, Local};
use std::collections::{HashSet, VecDeque};
use std::path::PathBuf;
use std::time::Instant;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AgentUiState {
    Ready,
    Working,
    Thinking,
    ToolUse(String),
    Compacting,
    Error,
}

#[derive(Debug, Clone)]
pub enum UiBlock {
    User(String),
    Assistant {
        text: String,
        thinking: String,
    },
    Tool {
        id: String,
        name: String,
        args: serde_json::Value,
        /// The result, or the latest output while still running.
        output: String,
        done: bool,
        is_error: bool,
        started_at: Option<Instant>,
        elapsed_ms: Option<u64>,
    },
    System {
        text: String,
        /// Set when this notice is a classified error; drives the error
        /// frame and recovery hint in the transcript.
        error: Option<crate::agent::runner::ErrorKind>,
    },
}

#[derive(Debug, Clone)]
pub struct SubagentRow {
    pub id: String,
    pub name: String,
    pub mode: String,
    pub model: String,
    pub status: SubagentStatus,
    pub action: String,
    pub tool_calls: u64,
    pub started_at: Instant,
    pub elapsed_ms: Option<u64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ModelPickerTarget {
    Main,
    Compaction,
    Subagent,
    Worker,
    Fast,
}

impl ModelPickerTarget {
    pub fn is_subagent(self) -> bool {
        matches!(self, Self::Subagent | Self::Worker | Self::Fast)
    }

    pub fn next_subagent(self) -> Self {
        match self {
            Self::Subagent => Self::Worker,
            Self::Worker => Self::Fast,
            Self::Fast => Self::Subagent,
            other => other,
        }
    }

    pub fn prev_subagent(self) -> Self {
        match self {
            Self::Subagent => Self::Fast,
            Self::Worker => Self::Subagent,
            Self::Fast => Self::Worker,
            other => other,
        }
    }

    pub fn subagent_role(self) -> Option<crate::model_default::SubagentRole> {
        use crate::model_default::SubagentRole;
        match self {
            Self::Subagent => Some(SubagentRole::Subagent),
            Self::Worker => Some(SubagentRole::Worker),
            Self::Fast => Some(SubagentRole::Fast),
            Self::Main | Self::Compaction => None,
        }
    }
}

#[derive(Debug, Clone)]
pub enum PluginDialogState {
    Confirm {
        plugin_id: String,
        title: String,
        message: String,
        selected_yes: bool,
        deadline: Option<Instant>,
    },
    Select {
        plugin_id: String,
        title: String,
        items: Vec<String>,
        selected: usize,
        filter: String,
        deadline: Option<Instant>,
    },
    Input {
        plugin_id: String,
        title: String,
        placeholder: String,
        value: String,
        deadline: Option<Instant>,
    },
}

impl PluginDialogState {
    pub fn deadline(&self) -> Option<Instant> {
        match self {
            Self::Confirm { deadline, .. }
            | Self::Select { deadline, .. }
            | Self::Input { deadline, .. } => *deadline,
        }
    }

    pub fn title(&self) -> &str {
        match self {
            Self::Confirm { title, .. }
            | Self::Select { title, .. }
            | Self::Input { title, .. } => title,
        }
    }

    pub fn kind_name(&self) -> &'static str {
        match self {
            Self::Confirm { .. } => "confirm",
            Self::Select { .. } => "select",
            Self::Input { .. } => "input",
        }
    }
}

pub fn filter_dialog_items<'a>(items: &'a [String], filter: &str) -> Vec<(usize, &'a String)> {
    let q = filter.trim().to_ascii_lowercase();
    items
        .iter()
        .enumerate()
        .filter(|(_, item)| q.is_empty() || item.to_ascii_lowercase().contains(&q))
        .collect()
}

#[derive(Debug, Clone)]
pub enum Overlay {
    Jobs,
    Subagents,
    ModelPicker {
        models: Vec<ModelInfo>,
        selected: usize,
        filter: String,
        target: ModelPickerTarget,
    },
    AccountPicker {
        accounts: Vec<crate::provider::auth_store::AccountSummary>,
        selected: usize,
        filter: String,
        confirm_remove: Option<String>,
    },
    SessionPicker {
        sessions: Vec<SessionSummary>,
        selected: usize,
        filter: String,
        all_workspaces: bool,
        confirm_delete: Option<SessionSummary>,
        notice: Option<String>,
    },
    ThemePicker {
        selected: usize,
        original: ThemeId,
    },
    Help,
    Hotkeys,
    List(ListPicker),
    PluginDialog(PluginDialogState),
    Pager {
        title: String,
        lines: Vec<String>,
        scroll: usize,
        hscroll: usize,
    },
}

#[derive(Debug, Clone)]
pub(super) struct CompletionCache {
    pub files_version: u64,
    pub start: usize,
    pub query: String,
    pub items: Vec<crate::tui::slash::CompletionItem>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ListKind {
    Plugins,
    History,
    Restore,
}

#[derive(Debug, Clone)]
pub struct ListEntry {
    pub label: String,
    pub detail: String,
    /// Prompt text, or the id of a checkpoint.
    pub value: String,
}

/// A filterable list to choose one entry from.
#[derive(Debug, Clone)]
pub struct ListPicker {
    pub kind: ListKind,
    pub entries: Vec<ListEntry>,
    pub selected: usize,
    pub filter: String,
}

impl ListPicker {
    pub fn visible(&self) -> Vec<&ListEntry> {
        let query = self.filter.trim().to_lowercase();
        self.entries
            .iter()
            .filter(|e| {
                query.is_empty()
                    || e.label.to_lowercase().contains(&query)
                    || e.detail.to_lowercase().contains(&query)
            })
            .collect()
    }
}

pub fn filter_models<'a>(models: &'a [ModelInfo], filter: &str) -> Vec<&'a ModelInfo> {
    let q = filter.trim().to_ascii_lowercase();
    if q.is_empty() {
        return models.iter().collect();
    }
    models
        .iter()
        .filter(|m| {
            m.id.to_ascii_lowercase().contains(&q) || m.name.to_ascii_lowercase().contains(&q)
        })
        .collect()
}

pub fn filter_accounts<'a>(
    accounts: &'a [crate::provider::auth_store::AccountSummary],
    filter: &str,
) -> Vec<&'a crate::provider::auth_store::AccountSummary> {
    let q = filter.trim().to_ascii_lowercase();
    if q.is_empty() {
        return accounts.iter().collect();
    }
    accounts
        .iter()
        .filter(|a| {
            a.name.to_ascii_lowercase().contains(&q)
                || a.email
                    .as_deref()
                    .is_some_and(|e| e.to_ascii_lowercase().contains(&q))
                || a.plan_type
                    .as_deref()
                    .is_some_and(|p| p.to_ascii_lowercase().contains(&q))
                || a.account_id
                    .as_deref()
                    .is_some_and(|id| id.to_ascii_lowercase().contains(&q))
        })
        .collect()
}

impl AppState {
    /// The settings on display, for the next session opened here.
    pub fn settings(&self) -> crate::model_default::ModelSettings {
        crate::model_default::ModelSettings {
            model: self.model.clone(),
            context_window: self.context_window,
            effort: self.effort.clone(),
            subagents: self.subagent_models.clone(),
        }
    }

    pub fn show_settings(&mut self, models: crate::model_default::ModelSettings) {
        self.model = models.model;
        self.context_window = models.context_window;
        self.effort = models.effort;
        self.subagent_models = models.subagents;
    }

    /// Opens the picker for the first models of a request. Later ones join it
    /// under an unmoved cursor, and never reopen a picker that was closed.
    pub fn show_models(&mut self, request: u64, models: Vec<ModelInfo>, target: ModelPickerTarget) {
        if request != self.model_list {
            return;
        }
        if self.model_list_shown != request {
            self.model_list_shown = request;
            self.models_pending = true;
            self.overlay = Some(Overlay::ModelPicker {
                models,
                selected: 0,
                filter: String::new(),
                target,
            });
            return;
        }
        if let Some(Overlay::ModelPicker {
            models: shown,
            selected,
            filter,
            ..
        }) = &mut self.overlay
        {
            let under_cursor = filter_models(shown, filter)
                .get(*selected)
                .map(|m| (m.provider, m.id.clone()));
            *shown = models;
            *selected = filter_models(shown, filter)
                .iter()
                .position(|m| {
                    under_cursor
                        .as_ref()
                        .is_some_and(|(provider, id)| (m.provider, &m.id) == (*provider, id))
                })
                .unwrap_or(0);
        }
    }
}

pub fn filter_sessions<'a>(
    sessions: &'a [SessionSummary],
    filter: &str,
) -> Vec<&'a SessionSummary> {
    let q = filter.trim().to_ascii_lowercase();
    if q.is_empty() {
        return sessions.iter().collect();
    }
    sessions
        .iter()
        .filter(|s| {
            s.session_id.to_ascii_lowercase().contains(&q)
                || s.first_prompt.to_ascii_lowercase().contains(&q)
                || s.workspace_label.to_ascii_lowercase().contains(&q)
        })
        .collect()
}

pub struct AppState {
    pub cwd: PathBuf,
    pub vcs: VcsInfo,
    pub session_id: String,
    /// Changes on every session attachment, including reopening the same session.
    pub(super) session_generation: u64,
    pub session_path: PathBuf,
    pub jobs_dir: PathBuf,
    pub(super) monitor: super::monitor::Monitor,
    /// As of the last change; readable while a turn owns the session.
    pub alarms: Vec<Alarm>,
    pub goal_updates: crate::agent::runner::GoalUpdates,
    pub alarm_cancels: UserCancels,
    /// Latest working plan from `update_plan` (widget is shown only while incomplete).
    pub plan: Option<PlanState>,
    /// Activity rows for the current subagent batch, including finished rows.
    pub subagents: Vec<SubagentRow>,
    pub(super) subagent_monitor: super::subagent_monitor::SubagentMonitor,
    pub provider: ProviderKind,
    pub active_account: Option<String>,
    pub hud_quota: Option<String>,
    pub hud_quota_req: u64,
    pub account_quota_req: u64,
    pub account_quotas_pending: bool,
    pub account_quotas: std::collections::HashMap<String, crate::provider::codex::AccountQuota>,
    pub model: String,
    pub compaction_model: Option<String>,
    pub subagent_models: crate::model_default::ProviderSubagentModels,
    pub saved_subagent_models: crate::model_default::ProviderSubagentModels,
    pub saved_model: Option<crate::model_default::ModelDefault>,
    pub theme: ThemeId,
    pub context_window: usize,
    pub gap_status: String,
    pub ui_state: AgentUiState,
    pub blocks: Vec<UiBlock>,
    pub last_request: String,
    pub last_request_at: Option<DateTime<Local>>,
    pub input: String,
    pub cursor_chars: usize,
    pub input_history: Vec<String>,
    pub history_index: Option<usize>,
    history_draft: (String, Vec<editor::FoldedPaste>),
    pub slash_selected: usize,
    pub slash_dismissed: bool,
    pub scroll: usize,
    pub max_scroll: usize,
    pub auto_scroll: bool,
    pub back_to_bottom_rect: Option<ratatui::layout::Rect>,
    /// Inner selectable rect of the transcript viewport (excludes borders and scrollbar column).
    pub transcript_rect: ratatui::layout::Rect,
    /// Full pre-wrapped visual lines of the transcript (1:1 with rendered rows).
    pub transcript_visual_lines: Vec<String>,
    /// Inner selectable rect of the input editor.
    pub input_rect: ratatui::layout::Rect,
    /// First visible wrapped row index inside the input editor.
    pub input_scroll: usize,
    /// Pre-wrapped visual rows of the input editor (1:1 with rendered rows).
    pub input_rows: Vec<EditorRow>,
    pub selection: Option<TextSelection>,
    pub drag_mouse_pos: Option<(u16, u16)>,
    pub copied_toast: Option<(String, Instant)>,
    pub busy: bool,
    pub compacting: bool,
    pub turn_started_at: Option<Instant>,
    pub last_turn_elapsed_ms: Option<u64>,
    pub spinner_tick: usize,
    pub ctrl_c_armed_until: Option<Instant>,
    pub should_quit: bool,
    pub show_thinking: bool,
    pub show_tool_details: bool,
    /// Block indices whose thinking visibility is toggled independently of `show_thinking`.
    pub toggled_thinking: HashSet<usize>,
    /// Block indices whose tool detail visibility is toggled independently of `show_tool_details`.
    pub toggled_tools: HashSet<usize>,
    pub follow_up_queue: VecDeque<String>,
    pub queue_paused: bool,
    pub usage: Usage,
    pub total_output_tokens: u64,
    pub est_context_tokens: usize,
    pub overlay: Option<Overlay>,
    /// The latest request for a model list, and the one whose picker opened.
    pub model_list: u64,
    pub model_list_shown: u64,
    /// Some providers have not answered yet.
    pub models_pending: bool,
    pub session_list_req: u64,
    pub sessions_pending: bool,
    pub resume_when_loaded: bool,
    pub pager_rows: usize,
    pub pager_cols: usize,
    pub help_scroll: usize,
    pub hotkeys_scroll: usize,
    pub transcript: TranscriptCache,
    /// Reasoning effort, where the provider supports it.
    pub effort: Option<String>,
    /// Why the current step is taking longer than usual.
    pub status_note: Option<String>,
    /// Text removed by the last kill command, for Ctrl+Y.
    pub killed: String,
    /// Large pastes stand in the editor as a short marker.
    pub(super) pastes: Vec<editor::FoldedPaste>,
    pub files: Option<std::sync::Arc<Vec<String>>>,
    pub files_version: u64,
    pub(super) completion_cache: std::cell::RefCell<Option<CompletionCache>>,
    /// Prompts from earlier sessions in this workspace.
    pub saved_history: Vec<String>,
    pub esc_armed_until: Option<Instant>,
    pub focused: bool,
    pub last_key_at: Instant,
    pub tool_stats: std::collections::HashMap<String, ToolRunStats>,
    pub mounted_tools: std::collections::BTreeSet<String>,
    pub plugin_statuses: std::collections::BTreeMap<String, String>,
    pub plugin_widgets: std::collections::BTreeMap<String, Vec<String>>,
    pub plugin_commands: Vec<crate::agent::plugins::PluginCommandDef>,
}

#[derive(Debug, Clone, Default)]
pub struct ToolRunStats {
    pub calls: u64,
    pub fails: u64,
    pub last_used: Option<Instant>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClickTarget {
    Thinking(usize),
    Tool(usize),
}

/// Rendered rows of the conversation, kept until the block they belong to
/// changes. Rows are parallel to `AppState::transcript_visual_lines`.
#[derive(Default)]
pub struct TranscriptCache {
    pub view: u64,
    pub dirty_from: usize,
    pub live_from: Option<usize>,
    pub keys: Vec<u64>,
    pub starts: Vec<usize>,
    pub rows: Vec<ratatui::text::Line<'static>>,
    pub row_targets: Vec<Option<ClickTarget>>,
    pub row_wraps: Vec<RowWrap>,
}

impl AppState {
    pub fn new(cwd: PathBuf, provider: ProviderKind, model: String, gap_status: String) -> Self {
        Self {
            cwd,
            vcs: VcsInfo::default(),
            session_id: String::new(),
            session_generation: 0,
            session_path: PathBuf::new(),
            jobs_dir: PathBuf::new(),
            monitor: Default::default(),
            alarms: Vec::new(),
            goal_updates: Default::default(),
            alarm_cancels: UserCancels::default(),
            plan: None,
            subagents: Vec::new(),
            subagent_monitor: Default::default(),
            provider,
            active_account: None,
            hud_quota: None,
            hud_quota_req: 0,
            account_quota_req: 0,
            account_quotas_pending: false,
            account_quotas: std::collections::HashMap::new(),
            model,
            compaction_model: None,
            subagent_models: Default::default(),
            saved_subagent_models: Default::default(),
            saved_model: None,
            model_list: 0,
            model_list_shown: 0,
            models_pending: false,
            session_list_req: 0,
            sessions_pending: false,
            resume_when_loaded: false,
            pager_rows: 0,
            pager_cols: 0,
            help_scroll: 0,
            theme: ThemeId::default(),
            context_window: provider.default_context_window(),
            gap_status,
            ui_state: AgentUiState::Ready,
            blocks: Vec::new(),
            last_request: String::new(),
            last_request_at: None,
            input: String::new(),
            cursor_chars: 0,
            input_history: Vec::new(),
            history_index: None,
            history_draft: Default::default(),
            slash_selected: 0,
            slash_dismissed: false,
            scroll: 0,
            max_scroll: 0,
            auto_scroll: true,
            back_to_bottom_rect: None,
            transcript_rect: ratatui::layout::Rect::default(),
            transcript_visual_lines: Vec::new(),
            input_rect: ratatui::layout::Rect::default(),
            input_scroll: 0,
            input_rows: Vec::new(),
            selection: None,
            drag_mouse_pos: None,
            copied_toast: None,
            busy: false,
            compacting: false,
            turn_started_at: None,
            last_turn_elapsed_ms: None,
            spinner_tick: 0,
            ctrl_c_armed_until: None,
            should_quit: false,
            show_thinking: false,
            show_tool_details: false,
            toggled_thinking: HashSet::new(),
            toggled_tools: HashSet::new(),
            follow_up_queue: VecDeque::new(),
            queue_paused: false,
            usage: Usage::default(),
            total_output_tokens: 0,
            est_context_tokens: 0,
            overlay: None,
            hotkeys_scroll: 0,
            transcript: TranscriptCache::default(),
            effort: None,
            status_note: None,
            killed: String::new(),
            pastes: Vec::new(),
            files: None,
            files_version: 0,
            completion_cache: std::cell::RefCell::new(None),
            saved_history: Vec::new(),
            esc_armed_until: None,
            focused: true,
            last_key_at: Instant::now(),
            tool_stats: std::collections::HashMap::new(),
            mounted_tools: std::collections::BTreeSet::new(),
            plugin_statuses: std::collections::BTreeMap::new(),
            plugin_widgets: std::collections::BTreeMap::new(),
            plugin_commands: Vec::new(),
        }
    }

    pub fn mark_transcript_dirty(&mut self, block_idx: usize) {
        self.transcript.dirty_from = self.transcript.dirty_from.min(block_idx);
    }

    pub fn clear_blocks(&mut self) {
        self.blocks.clear();
        self.toggled_thinking.clear();
        self.toggled_tools.clear();
        self.tool_stats.clear();
        self.mounted_tools.clear();
        self.clear_subagent_rows();
        self.mark_transcript_dirty(0);
    }

    pub fn is_thinking_expanded(&self, block_idx: usize) -> bool {
        self.show_thinking ^ self.toggled_thinking.contains(&block_idx)
    }

    pub fn is_tool_expanded(&self, block_idx: usize) -> bool {
        self.show_tool_details ^ self.toggled_tools.contains(&block_idx)
    }

    pub fn toggle_thinking_block(&mut self, block_idx: usize) {
        if !self.toggled_thinking.remove(&block_idx) {
            self.toggled_thinking.insert(block_idx);
        }
        self.mark_transcript_dirty(block_idx);
    }

    pub fn toggle_tool_block(&mut self, block_idx: usize) {
        if !self.toggled_tools.remove(&block_idx) {
            self.toggled_tools.insert(block_idx);
        }
        self.mark_transcript_dirty(block_idx);
    }

    /// What outlives turns but belongs to one session.
    pub fn attach(&mut self, rt: &AgentRuntime) {
        self.session_generation = self.session_generation.wrapping_add(1);
        self.compaction_model = rt.compaction_model.clone();
        self.session_path = rt.session.path.clone();
        self.jobs_dir = crate::agent::jobs::root(&rt.session);
        self.monitor = Default::default();
        self.alarms = rt.alarms();
        self.goal_updates = rt.goal_updates.clone();
        self.alarm_cancels = rt.alarm_cancels.clone();
        self.plan = rt.session.latest_plan();
        self.subagent_monitor = Default::default();
        self.clear_subagent_rows();
    }

    pub(super) fn clear_subagent_rows(&mut self) {
        self.subagents.clear();
    }

    pub fn has_running_subagents(&self) -> bool {
        self.subagents.iter().any(|s| s.status.is_active())
    }

    pub fn running_subagent_count(&self) -> usize {
        self.subagents
            .iter()
            .filter(|s| s.status.is_active())
            .count()
    }

    pub fn apply_subagent_update(&mut self, update: SubagentActivity) {
        let browsing = matches!(self.overlay, Some(Overlay::Subagents));
        self.subagent_monitor.apply_update(&update, browsing);
        if update.status.is_active()
            && !self.subagents.is_empty()
            && self.subagents.iter().all(|s| !s.status.is_active())
            && !self.subagents.iter().any(|s| s.id == update.id)
        {
            self.clear_subagent_rows();
        }
        if let Some(existing) = self.subagents.iter_mut().find(|s| s.id == update.id) {
            let became_running = existing.status == SubagentStatus::Queued
                && update.status == SubagentStatus::Running;
            if became_running {
                existing.started_at = Instant::now();
            }
            existing.name = update.name;
            existing.mode = update.mode;
            existing.model = update.model;
            existing.status = update.status;
            existing.action = update.action;
            existing.tool_calls = update.tool_calls;
            existing.elapsed_ms = update.elapsed_ms;
        } else {
            self.subagents.push(SubagentRow {
                id: update.id,
                name: update.name,
                mode: update.mode,
                model: update.model,
                status: update.status,
                action: update.action,
                tool_calls: update.tool_calls,
                started_at: Instant::now(),
                elapsed_ms: update.elapsed_ms,
            });
        }
    }

    pub fn ctrl_c_armed(&self) -> bool {
        self.ctrl_c_armed_until
            .map(|deadline| Instant::now() < deadline)
            .unwrap_or(false)
    }

    pub fn esc_armed(&self) -> bool {
        self.esc_armed_until
            .is_some_and(|deadline| Instant::now() < deadline)
    }

    pub fn has_activity(&self) -> bool {
        self.runtime_busy() || self.monitor.counts.running > 0 || self.has_running_subagents()
    }

    pub fn runtime_busy(&self) -> bool {
        self.busy || self.compacting
    }

    pub fn is_scrolled_up(&self) -> bool {
        !self.auto_scroll && self.max_scroll > 0 && self.scroll < self.max_scroll
    }

    pub fn jump_to_bottom(&mut self) {
        self.scroll = self.max_scroll;
        self.auto_scroll = true;
    }

    pub fn active_copied_toast(&self) -> Option<&str> {
        self.copied_toast.as_ref().and_then(|(msg, deadline)| {
            if Instant::now() < *deadline {
                Some(msg.as_str())
            } else {
                None
            }
        })
    }

    /// Map a terminal screen position `(col, row)` into document-space `(doc_col, doc_line)`
    /// clamped to the transcript viewport and line count.
    pub fn screen_to_doc(&self, col: u16, row: u16) -> Option<(u16, usize)> {
        let r = self.transcript_rect;
        if r.width == 0 || r.height == 0 || self.transcript_visual_lines.is_empty() {
            return None;
        }
        let max_line = self.transcript_visual_lines.len().saturating_sub(1);
        let rel_x = col.saturating_sub(r.x).min(r.width.saturating_sub(1));
        let rel_y = row.saturating_sub(r.y).min(r.height.saturating_sub(1)) as usize;
        let doc_y = (self.scroll + rel_y).min(max_line);
        Some((rel_x, doc_y))
    }

    /// Map a terminal screen position `(col, row)` into editor-space `(col, visual_row)`
    /// clamped to the input editor viewport and row count.
    pub fn screen_to_input(&self, col: u16, row: u16) -> Option<(u16, usize)> {
        let r = self.input_rect;
        if r.width == 0 || r.height == 0 || self.input.is_empty() || self.input_rows.is_empty() {
            return None;
        }
        let max_line = self.input_rows.len().saturating_sub(1);
        let rel_x = col.saturating_sub(r.x).min(r.width.saturating_sub(1));
        let rel_y = row.saturating_sub(r.y).min(r.height.saturating_sub(1)) as usize;
        let doc_y = (self.input_scroll + rel_y).min(max_line);
        Some((rel_x, doc_y))
    }

    pub fn is_edge_dragging(&self) -> bool {
        let Some(sel) = self.selection else {
            return false;
        };
        if !sel.dragging || sel.target != SelectionTarget::Transcript {
            return false;
        }
        let Some((_, my)) = self.drag_mouse_pos else {
            return false;
        };
        let r = self.transcript_rect;
        if r.height == 0 {
            return false;
        }
        (my < r.y && self.scroll > 0) || (my >= r.bottom() && self.scroll < self.max_scroll)
    }

    pub fn update_drag_selection(&mut self, col: u16, row: u16, scroll_step: usize) {
        let Some(target) = self.selection.map(|s| s.target) else {
            return;
        };
        if target == SelectionTarget::Input {
            let r = self.input_rect;
            if r.width == 0 || r.height == 0 || self.input_rows.is_empty() {
                return;
            }
            let max_line = self.input_rows.len().saturating_sub(1);
            let pos = if row < r.y {
                (0, self.input_scroll.min(max_line))
            } else if row >= r.bottom() {
                let bottom_row =
                    (self.input_scroll + r.height.saturating_sub(1) as usize).min(max_line);
                (r.width.saturating_sub(1), bottom_row)
            } else if let Some(pos) = self.screen_to_input(col, row) {
                pos
            } else {
                return;
            };
            if let Some(sel) = &mut self.selection {
                sel.cursor = pos;
            }
            return;
        }
        let r = self.transcript_rect;
        if r.width == 0 || r.height == 0 || self.transcript_visual_lines.is_empty() {
            return;
        }
        let max_line = self.transcript_visual_lines.len().saturating_sub(1);
        if row < r.y {
            if scroll_step > 0 && self.scroll > 0 {
                self.auto_scroll = false;
                self.scroll = self.scroll.saturating_sub(scroll_step);
            }
            let doc_y = self.scroll.min(max_line);
            if let Some(sel) = &mut self.selection {
                sel.cursor = (0, doc_y);
            }
        } else if row >= r.bottom() {
            if scroll_step > 0 && self.scroll < self.max_scroll {
                self.scroll = self.scroll.saturating_add(scroll_step).min(self.max_scroll);
                if self.scroll >= self.max_scroll {
                    self.auto_scroll = true;
                }
            }
            let doc_y = (self.scroll + r.height.saturating_sub(1) as usize).min(max_line);
            if let Some(sel) = &mut self.selection {
                sel.cursor = (r.width.saturating_sub(1), doc_y);
            }
        } else if let Some(pos) = self.screen_to_doc(col, row) {
            if let Some(sel) = &mut self.selection {
                sel.cursor = pos;
            }
        }
    }

    pub fn set_last_request(&mut self, text: &str) {
        self.set_last_request_at(text, Some(Local::now()));
    }

    pub fn set_last_request_at(&mut self, text: &str, at: Option<DateTime<Local>>) {
        self.last_request = one_line(text);
        self.last_request_at = if self.last_request.is_empty() {
            None
        } else {
            at
        };
    }

    pub fn format_last_request_time(&self, narrow: bool) -> Option<String> {
        let ts = self.last_request_at?;
        if narrow {
            Some(ts.format("%H:%M").to_string())
        } else if ts.date_naive() == Local::now().date_naive() {
            Some(ts.format("%H:%M:%S").to_string())
        } else {
            Some(ts.format("%m-%d %H:%M").to_string())
        }
    }

    pub fn push_system(&mut self, msg: impl Into<String>) {
        self.blocks.push(UiBlock::System {
            text: msg.into(),
            error: None,
        });
    }

    pub fn push_error(&mut self, kind: crate::agent::runner::ErrorKind, msg: impl Into<String>) {
        self.blocks.push(UiBlock::System {
            text: msg.into(),
            error: Some(kind),
        });
    }

    pub fn last_answer(&self) -> Option<&str> {
        self.blocks.iter().rev().find_map(|b| match b {
            UiBlock::Assistant { text, .. } if !text.trim().is_empty() => Some(text.trim()),
            _ => None,
        })
    }

    pub fn push_waiting(&mut self) {
        self.blocks.push(UiBlock::Assistant {
            text: String::new(),
            thinking: String::new(),
        });
    }
}

#[cfg(test)]
#[path = "app_tests.rs"]
mod tests;
