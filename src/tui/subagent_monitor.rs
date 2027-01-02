//! Session-local subagent activity monitor and detail overlay (`F3` or `/subagents`).
use super::{hud::SPINNER_FRAMES, text, theme::ThemePalette};
use crate::agent::runner::{SubagentActivity, SubagentStatus};
use chrono::Local;
use ratatui::{
    Frame,
    layout::{Constraint, Direction, Layout, Margin, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block, Borders, Paragraph},
};
use std::time::{Duration, Instant};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

const MAX_LOG_LINES: usize = 500;

#[derive(Default, Clone, Copy, PartialEq, Eq)]
enum StripMode {
    #[default]
    Auto, // Initially visible; F3 opens details directly.
    HiddenBeforePreview,
    Preview,
    HiddenBeforeDetail,
}

#[derive(Debug, Clone)]
pub(super) struct SubagentDetailRecord {
    pub id: String,
    pub name: String,
    pub mode: String,
    pub model: String,
    pub status: SubagentStatus,
    pub action: String,
    pub prompt: Option<String>,
    pub tool_calls: u64,
    pub started_at: Instant,
    pub elapsed_ms: Option<u64>,
    pub log_lines: Vec<String>,
    pub modified_files: Vec<String>,
    pub result: Option<String>,
    pub error: Option<String>,
    pub tokens: Option<(u64, u64, u64)>,
}

impl SubagentDetailRecord {
    fn elapsed_secs(&self) -> f64 {
        match self.elapsed_ms {
            Some(ms) => ms as f64 / 1000.0,
            None => self.started_at.elapsed().as_secs_f64(),
        }
    }
}

#[derive(Default)]
pub(super) struct SubagentMonitor {
    records: Vec<SubagentDetailRecord>,
    strip_mode: StripMode,
    selected: usize,
    // None follows new output. A manual scroll anchors the first visible row.
    offset: Option<usize>,
    max: usize,
    rows: usize,
    notice: Option<(String, Instant)>,
}

impl SubagentMonitor {
    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.records.len()
    }

    pub fn show_strip(&self, has_strip_rows: bool) -> bool {
        has_strip_rows && matches!(self.strip_mode, StripMode::Auto | StripMode::Preview)
    }

    pub fn strip_hint(&self) -> &'static str {
        match self.strip_mode {
            StripMode::Preview => "F3 hide",
            StripMode::Auto | StripMode::HiddenBeforePreview | StripMode::HiddenBeforeDetail => {
                "F3 details"
            }
        }
    }

    /// Advance the F3 cycle outside the detail overlay. True opens the detail overlay.
    pub fn cycle_strip(&mut self, has_strip_rows: bool) -> bool {
        if !has_strip_rows {
            return true; // Skip the inline preview step when no strip is shown.
        }
        self.strip_mode = match self.strip_mode {
            StripMode::HiddenBeforePreview => StripMode::Preview,
            StripMode::Preview => StripMode::HiddenBeforeDetail,
            StripMode::Auto | StripMode::HiddenBeforeDetail => return true,
        };
        false
    }

    pub fn hide_strip_after_detail(&mut self) {
        self.strip_mode = StripMode::HiddenBeforePreview;
    }

    pub fn apply_update(&mut self, update: &SubagentActivity, browsing: bool) {
        let stamp = Local::now().format("%H:%M:%S").to_string();
        if let Some(pos) = self.records.iter().position(|r| r.id == update.id) {
            let rec = &mut self.records[pos];
            if rec.status == SubagentStatus::Queued && update.status == SubagentStatus::Running {
                rec.started_at = Instant::now();
            }
            rec.name = update.name.clone();
            rec.mode = update.mode.clone();
            rec.model = update.model.clone();
            rec.status = update.status;
            rec.action = update.action.clone();
            rec.tool_calls = update.tool_calls;
            if update.elapsed_ms.is_some() {
                rec.elapsed_ms = update.elapsed_ms;
            }
            if let Some(ref prompt) = update.prompt
                && !prompt.trim().is_empty()
            {
                rec.prompt = Some(prompt.clone());
            }
            if let Some(ref line) = update.detail_line
                && !line.trim().is_empty()
            {
                push_log_line(&mut rec.log_lines, format!("{stamp}  {line}"));
            }
            if !update.modified_files.is_empty() {
                rec.modified_files = update.modified_files.clone();
            }
            if let Some(ref result) = update.result
                && !result.trim().is_empty()
            {
                rec.result = Some(result.clone());
            }
            if let Some(ref err) = update.error
                && !err.trim().is_empty()
            {
                rec.error = Some(err.clone());
            }
            if update.tokens.is_some() {
                rec.tokens = update.tokens;
            }
        } else {
            let mut log_lines = Vec::new();
            if let Some(ref line) = update.detail_line
                && !line.trim().is_empty()
            {
                push_log_line(&mut log_lines, format!("{stamp}  {line}"));
            } else if !update.action.trim().is_empty() {
                push_log_line(&mut log_lines, format!("{stamp}  {}", update.action));
            }
            self.records.push(SubagentDetailRecord {
                id: update.id.clone(),
                name: update.name.clone(),
                mode: update.mode.clone(),
                model: update.model.clone(),
                status: update.status,
                action: update.action.clone(),
                prompt: update.prompt.clone().filter(|p| !p.trim().is_empty()),
                tool_calls: update.tool_calls,
                started_at: Instant::now(),
                elapsed_ms: update.elapsed_ms,
                log_lines,
                modified_files: update.modified_files.clone(),
                result: update.result.clone().filter(|r| !r.trim().is_empty()),
                error: update.error.clone().filter(|e| !e.trim().is_empty()),
                tokens: update.tokens,
            });
            if !browsing {
                self.selected = self.records.len() - 1;
                self.follow();
            }
        }
        if self.selected >= self.records.len() {
            self.selected = self.records.len().saturating_sub(1);
        }
    }

    pub fn select_by_query(&mut self, query: &str) -> bool {
        let q = query.trim().to_ascii_lowercase();
        if q.is_empty() {
            return false;
        }
        let pos = self
            .records
            .iter()
            .position(|r| r.id.eq_ignore_ascii_case(&q) || r.name.eq_ignore_ascii_case(&q))
            .or_else(|| {
                self.records.iter().position(|r| {
                    r.id.to_ascii_lowercase().starts_with(&q)
                        || r.name.to_ascii_lowercase().contains(&q)
                })
            });
        if let Some(idx) = pos {
            self.selected = idx;
            self.follow();
            true
        } else {
            false
        }
    }

    pub fn step(&mut self, forward: bool) {
        let n = self.records.len();
        if n > 1 {
            self.selected = if forward {
                (self.selected + 1) % n
            } else {
                (self.selected + n - 1) % n
            };
            self.follow();
        }
    }

    pub fn scroll(&mut self, delta: isize) {
        let base = self.offset.unwrap_or(self.max);
        let next = base.saturating_add_signed(delta).min(self.max);
        if next >= self.max && delta > 0 {
            self.follow();
        } else {
            self.offset = Some(next);
        }
    }

    pub fn page(&mut self, direction: isize) {
        let step = self.rows.saturating_sub(2).max(1) as isize;
        self.scroll(direction * step);
    }

    pub fn top(&mut self) {
        self.offset = Some(0);
    }

    pub fn follow(&mut self) {
        self.offset = None;
    }

    pub fn toggle_follow(&mut self) {
        if self.offset.is_some() {
            self.follow();
        } else {
            self.offset = Some(self.max);
        }
    }

    pub fn clear_selected_done(&mut self) {
        let Some(rec) = self.records.get(self.selected) else {
            return;
        };
        if rec.status.is_active() {
            self.set_notice("Subagent is still running.".into());
            return;
        }
        self.records.remove(self.selected);
        if self.selected >= self.records.len() {
            self.selected = self.records.len().saturating_sub(1);
        }
        self.follow();
    }

    pub fn clear_all_done(&mut self) {
        let before = self.records.len();
        let selected_id = self.records.get(self.selected).map(|r| r.id.clone());
        self.records.retain(|r| r.status.is_active());
        let removed = before.saturating_sub(self.records.len());
        if removed == 0 {
            self.set_notice("No finished subagents to clear.".into());
            return;
        }
        self.selected = selected_id
            .and_then(|id| self.records.iter().position(|r| r.id == id))
            .unwrap_or_else(|| self.records.len().saturating_sub(1));
        self.follow();
        self.set_notice(format!("Cleared {removed} finished subagent(s)."));
    }

    pub fn set_notice(&mut self, msg: String) {
        self.notice = Some((msg, Instant::now() + Duration::from_secs(3)));
    }

    /// Unified subagents detail window (`F3` or `/subagents`).
    pub fn detail(&mut self, frame: &mut Frame, area: Rect, spinner_tick: usize, t: &ThemePalette) {
        if area.is_empty() {
            return;
        }
        if self.records.is_empty() {
            let empty = vec![
                Line::default(),
                Line::styled(
                    "  No subagents in this session.",
                    Style::default().fg(t.muted),
                ),
                Line::default(),
                Line::styled(
                    "  Esc close · F3 hide all",
                    Style::default().fg(t.text_secondary),
                ),
            ];
            frame.render_widget(Paragraph::new(empty), area);
            return;
        }

        let footer_h = if area.height >= 16 { 3 } else { 1 };
        let main_split = Layout::default()
            .direction(Direction::Vertical)
            .constraints([Constraint::Min(1), Constraint::Length(footer_h)])
            .split(area);
        let content_area = main_split[0];
        let footer_area = main_split[1];

        let spin = SPINNER_FRAMES[spinner_tick % SPINNER_FRAMES.len()];
        let multi = self.records.len() > 1;
        let detail_area = if multi && content_area.width >= 88 {
            let panes = Layout::default()
                .direction(Direction::Horizontal)
                .constraints([Constraint::Length(34), Constraint::Min(30)])
                .split(content_area);
            self.render_list_pane(frame, panes[0], true, spin, t);
            panes[1]
        } else if multi && content_area.height >= 16 {
            let list_h = (self.records.len().min(3) as u16) + 2;
            let panes = Layout::default()
                .direction(Direction::Vertical)
                .constraints([Constraint::Length(list_h), Constraint::Min(6)])
                .split(content_area);
            self.render_list_pane(frame, panes[0], false, spin, t);
            panes[1]
        } else {
            content_area
        };

        self.render_detail_pane(frame, detail_area, spin, t);
        self.render_footer(frame, footer_area, t);
    }

    fn render_list_pane(
        &self,
        frame: &mut Frame,
        area: Rect,
        side_pane: bool,
        spin: &'static str,
        t: &ThemePalette,
    ) {
        let border = if side_pane {
            Borders::RIGHT
        } else {
            Borders::BOTTOM
        };
        let block = Block::default()
            .borders(border)
            .border_style(Style::default().fg(t.border));
        let inner = block.inner(area);
        frame.render_widget(block, area);
        if inner.is_empty() {
            return;
        }

        let running = self.records.iter().filter(|r| r.status.is_active()).count();
        let header = if running > 0 {
            format!(" ⑂ Subagents ({running}/{} active)", self.records.len())
        } else {
            format!(" ⑂ Subagents ({})", self.records.len())
        };
        let mut lines = vec![Line::styled(
            header,
            Style::default().fg(t.accent).add_modifier(Modifier::BOLD),
        )];
        let visible_rows = inner.height.saturating_sub(1) as usize;
        if visible_rows == 0 {
            frame.render_widget(Paragraph::new(lines), inner);
            return;
        }
        let start = if self.selected >= visible_rows {
            self.selected + 1 - visible_rows
        } else {
            0
        };
        let width = inner.width as usize;

        for (idx, rec) in self
            .records
            .iter()
            .enumerate()
            .skip(start)
            .take(visible_rows)
        {
            let is_sel = idx == self.selected;
            let (icon, color) = status_icon(rec.status, spin, t);
            let right = format!("{:.0}s", rec.elapsed_secs());
            let right_w = right.width();
            let name_budget = width.saturating_sub(6 + right_w + usize::from(right_w > 0));
            let name = clip_display(&text::one_line(&rec.name), name_budget);
            let pad = width.saturating_sub(5 + name.width() + right_w + 1);
            let cursor = if is_sel { " ▸ " } else { "   " };
            let (row_style, icon_style, meta_style) = if is_sel {
                let on = Style::default().fg(t.active_fg).bg(t.active_bg);
                (
                    on.add_modifier(Modifier::BOLD),
                    Style::default().fg(color).bg(t.active_bg),
                    on,
                )
            } else {
                (
                    Style::default().fg(t.text),
                    Style::default().fg(color),
                    Style::default().fg(t.muted),
                )
            };
            let mut spans = vec![
                Span::styled(cursor, row_style),
                Span::styled(format!("{icon} "), icon_style),
                Span::styled(name, row_style),
            ];
            if !right.is_empty() {
                spans.push(Span::styled(" ".repeat(pad.max(1)), row_style));
                spans.push(Span::styled(right, meta_style));
            }
            lines.push(Line::from(spans));
        }

        frame.render_widget(Paragraph::new(lines), inner);
    }

    fn render_detail_pane(
        &mut self,
        frame: &mut Frame,
        area: Rect,
        spin: &'static str,
        t: &ThemePalette,
    ) {
        if area.is_empty() {
            return;
        }
        let Some(rec) = self.records.get(self.selected) else {
            return;
        };
        let area = area.inner(Margin {
            horizontal: if area.width >= 40 {
                2
            } else {
                u16::from(area.width >= 12)
            },
            vertical: 0,
        });
        let width = area.width as usize;
        let height = area.height as usize;
        let min_body_rows = (height / 2).clamp(2, 8).min(height.saturating_sub(1));
        let header_budget = height.saturating_sub(min_body_rows + 1);
        let muted = Style::default().fg(t.text_secondary);
        let label_style = Style::default().fg(t.muted);
        let mut header_lines = Vec::new();

        if header_budget > 0 {
            let (icon, color) = status_icon(rec.status, spin, t);
            let status_str = format!("{icon} {}", rec.status.as_str());
            let position = if self.records.len() > 1 {
                format!("   {}/{}", self.selected + 1, self.records.len())
            } else {
                String::new()
            };
            let title_tail = format!("   {}{position}", rec.name);
            header_lines.push(Line::from(vec![
                Span::styled(
                    clip_display(&status_str, width),
                    Style::default().fg(color).bold(),
                ),
                Span::styled(
                    clip_display(&title_tail, width.saturating_sub(status_str.width())),
                    Style::default().fg(t.text_bright).bold(),
                ),
            ]));

            if header_lines.len() < header_budget {
                let calls = if rec.tool_calls == 1 {
                    "1 call".to_owned()
                } else {
                    format!("{} calls", rec.tool_calls)
                };
                let mut meta = format!(
                    "{} · {} · {calls} · {:.1}s",
                    rec.mode,
                    rec.model,
                    rec.elapsed_secs()
                );
                if let Some((inp, out, cached)) = rec.tokens {
                    meta.push_str(&format!(
                        " · {} in / {} out ({} cached)",
                        fmt_tokens(inp),
                        fmt_tokens(out),
                        fmt_tokens(cached)
                    ));
                }
                header_lines.push(Line::styled(clip_display(&meta, width), muted));
            }

            if header_lines.len() < header_budget && !rec.action.trim().is_empty() {
                header_lines.push(Line::from(vec![
                    Span::styled("Now     ", label_style),
                    Span::styled(
                        clip_display(&text::one_line(&rec.action), width.saturating_sub(8)),
                        Style::default().fg(t.text),
                    ),
                ]));
            }

            if header_lines.len() < header_budget
                && let Some(ref err) = rec.error
            {
                header_lines.push(Line::from(vec![
                    Span::styled("Error   ", Style::default().fg(t.error).bold()),
                    Span::styled(
                        clip_display(&text::one_line(err), width.saturating_sub(8)),
                        Style::default().fg(t.error),
                    ),
                ]));
            }
        }

        // Build scrollable body lines: Task, Activity, Modified files, Result.
        let mut body_lines: Vec<Line<'static>> = Vec::new();
        let body_w = width.saturating_sub(2).max(1);

        if let Some(ref prompt) = rec.prompt {
            body_lines.push(section_header("Task", width, t));
            for wrapped in wrap_plain_lines(prompt, body_w) {
                body_lines.push(Line::styled(
                    format!("  {wrapped}"),
                    Style::default().fg(t.text),
                ));
            }
            body_lines.push(Line::default());
        }

        body_lines.push(section_header(
            &format!("Activity ({})", rec.log_lines.len()),
            width,
            t,
        ));
        if rec.log_lines.is_empty() {
            body_lines.push(Line::styled("  (no activity recorded yet)", muted));
        } else {
            for entry in &rec.log_lines {
                let style =
                    if entry.contains("✗") || entry.contains("error:") || entry.contains("failed:")
                    {
                        Style::default().fg(t.error)
                    } else if entry.contains("✓") {
                        Style::default().fg(t.success)
                    } else if entry.contains("▶") {
                        Style::default().fg(t.warning)
                    } else {
                        Style::default().fg(t.text)
                    };
                for wrapped in wrap_plain_lines(entry, body_w) {
                    body_lines.push(Line::styled(format!("  {wrapped}"), style));
                }
            }
        }

        if !rec.modified_files.is_empty() {
            body_lines.push(Line::default());
            body_lines.push(section_header(
                &format!("Modified files ({})", rec.modified_files.len()),
                width,
                t,
            ));
            for file in &rec.modified_files {
                body_lines.push(Line::styled(
                    format!("  {}", clip_display(file, body_w)),
                    Style::default().fg(t.accent),
                ));
            }
        }

        if let Some(ref result) = rec.result {
            body_lines.push(Line::default());
            body_lines.push(section_header("Result", width, t));
            for wrapped in wrap_plain_lines(result, body_w) {
                body_lines.push(Line::styled(
                    format!("  {wrapped}"),
                    Style::default().fg(t.text),
                ));
            }
        }

        let header_h = header_lines.len();
        let divider_h = usize::from(header_h > 0 && height > header_h + 1);
        let body_rows = height.saturating_sub(header_h + divider_h).max(1);
        self.rows = body_rows;
        self.max = body_lines.len().saturating_sub(body_rows);
        let top = self.offset.unwrap_or(self.max).min(self.max);
        if self.offset.is_some() {
            self.offset = Some(top);
        }

        let mut final_lines = header_lines;
        if divider_h > 0 {
            let follow_tag = if self.offset.is_some() {
                " paused "
            } else {
                " following "
            };
            let pos_tag = if body_lines.len() > body_rows {
                format!(
                    " {}-{}/{} ",
                    top + 1,
                    (top + body_rows).min(body_lines.len()),
                    body_lines.len()
                )
            } else {
                String::new()
            };
            let right = format!("{follow_tag}{pos_tag}");
            let rule_len = width.saturating_sub(right.width());
            final_lines.push(Line::from(vec![
                Span::styled("─".repeat(rule_len), Style::default().fg(t.border)),
                Span::styled(
                    right,
                    Style::default().fg(if self.offset.is_some() {
                        t.warning
                    } else {
                        t.muted
                    }),
                ),
            ]));
        }
        final_lines.extend(body_lines.into_iter().skip(top).take(body_rows));
        frame.render_widget(Paragraph::new(final_lines), area);
    }

    fn render_footer(&mut self, frame: &mut Frame, area: Rect, t: &ThemePalette) {
        if area.is_empty() {
            return;
        }
        let active_notice = self
            .notice
            .as_ref()
            .filter(|(_, until)| Instant::now() < *until)
            .map(|(msg, _)| msg.clone());
        if active_notice.is_none() {
            self.notice = None;
        }

        let muted = Style::default().fg(t.text_secondary);
        let width = area.width as usize;
        if area.height >= 3 {
            let mut lines = vec![Line::styled(
                "─".repeat(width),
                Style::default().fg(t.border),
            )];
            if let Some(msg) = active_notice {
                lines.push(Line::styled(
                    format!("  {}", clip_display(&msg, width.saturating_sub(2))),
                    Style::default().fg(t.warning),
                ));
            } else {
                lines.push(Line::styled(
                    clip_display(
                        "  ↑/↓ PgUp/PgDn Home/End scroll · f follow/pause · ←/→ Tab switch",
                        width,
                    ),
                    muted,
                ));
            }
            lines.push(Line::styled(
                clip_display(
                    "  d clear done · D clear all done · Esc close · F3 hide all",
                    width,
                ),
                muted,
            ));
            frame.render_widget(Paragraph::new(lines), area);
        } else {
            let line = active_notice.unwrap_or_else(|| {
                "  ↑/↓ scroll · f follow · Tab switch · d/D clear · Esc close · F3 hide all"
                    .to_owned()
            });
            frame.render_widget(
                Paragraph::new(Line::styled(clip_display(&line, width), muted)),
                area,
            );
        }
    }
}

fn push_log_line(lines: &mut Vec<String>, line: String) {
    if lines.len() >= MAX_LOG_LINES {
        lines.remove(0);
    }
    lines.push(line);
}

fn status_icon(
    status: SubagentStatus,
    spin: &'static str,
    t: &ThemePalette,
) -> (&'static str, Color) {
    match status {
        SubagentStatus::Running => (spin, t.accent),
        SubagentStatus::Queued => ("◷", t.muted),
        SubagentStatus::Completed => ("✓", t.success),
        SubagentStatus::Failed => ("✗", t.error),
        SubagentStatus::Cancelled => ("⊘", t.warning),
        SubagentStatus::Skipped => ("–", t.muted),
    }
}

fn section_header(title: &str, width: usize, t: &ThemePalette) -> Line<'static> {
    let label = format!(" {title} ");
    let fill = width.saturating_sub(label.width() + 2);
    Line::from(vec![
        Span::styled("──", Style::default().fg(t.border)),
        Span::styled(
            label,
            Style::default().fg(t.accent).add_modifier(Modifier::BOLD),
        ),
        Span::styled("─".repeat(fill), Style::default().fg(t.border)),
    ])
}

fn fmt_tokens(n: u64) -> String {
    if n >= 1_000_000 {
        format!("{:.1}M", n as f64 / 1_000_000.0)
    } else if n >= 1_000 {
        format!("{:.1}k", n as f64 / 1_000.0)
    } else {
        n.to_string()
    }
}

fn clip_display(s: &str, max_width: usize) -> String {
    if max_width == 0 {
        return String::new();
    }
    if s.width() <= max_width {
        return s.to_owned();
    }
    let mut out = String::new();
    let mut used = 0usize;
    for ch in s.chars() {
        let w = ch.width().unwrap_or(0);
        if used + w + 1 > max_width {
            break;
        }
        out.push(ch);
        used += w;
    }
    out.push('…');
    out
}

fn wrap_plain_lines(s: &str, max_width: usize) -> Vec<String> {
    let max_width = max_width.max(1);
    let mut out = Vec::new();
    for raw_line in s.lines() {
        if raw_line.is_empty() {
            out.push(String::new());
            continue;
        }
        let mut cur = String::new();
        let mut used = 0usize;
        for ch in raw_line.chars() {
            let w = ch.width().unwrap_or(0);
            if used > 0 && used + w > max_width {
                out.push(std::mem::take(&mut cur));
                used = 0;
            }
            cur.push(ch);
            used += w;
        }
        if !cur.is_empty() {
            out.push(cur);
        }
    }
    if out.is_empty() {
        out.push(String::new());
    }
    out
}
