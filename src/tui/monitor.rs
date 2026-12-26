//! A session-local view of worker snapshots. Rendering never touches the job files.
use super::{text, theme::ThemePalette};
use crate::agent::jobs;
use chrono::{DateTime, Local};
use ratatui::{
    Frame,
    layout::{Constraint, Direction, Layout, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block, Borders, Paragraph},
};
use serde_json::Value;
use std::path::Path;
use std::time::{Duration, Instant};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

#[derive(Default)]
pub(super) struct Counts {
    pub running: usize,
    pub quiet: usize,
    pub failed: usize,
    pub timed_out: usize,
    pub interrupted: usize,
    pub unreadable: usize,
}

impl Counts {
    fn from_records(records: &[Value]) -> Self {
        let mut counts = Self::default();
        for job in records {
            if jobs::active(job) {
                counts.running += 1;
                counts.quiet += usize::from(job["stalled"] == true);
            }
            match job["status"].as_str() {
                Some("failed") => counts.failed += 1,
                Some("timed_out") => counts.timed_out += 1,
                Some("interrupted") => counts.interrupted += 1,
                _ if job["needs_attention"] == true => counts.unreadable += 1,
                _ => {}
            }
        }
        counts
    }
}

#[derive(Default)]
pub(super) struct Monitor {
    pub counts: Counts,
    records: Vec<Value>,
    selected: usize,
    // None follows new output. A manual scroll anchors the first visible row.
    offset: Option<usize>,
    paused_tail: Option<String>,
    max: usize,
    rows: usize,
    raw_mode: bool,
    confirm_cancel: Option<(String, Instant)>,
    notice: Option<(String, Instant)>,
}

impl Monitor {
    pub fn is_empty(&self) -> bool {
        self.records.is_empty()
    }

    pub fn selected_job(&self) -> Option<&Value> {
        self.records.get(self.selected)
    }

    pub fn selected_id(&self) -> Option<&str> {
        self.selected_job().and_then(|j| j["id"].as_str())
    }

    pub fn selected_is_active(&self) -> bool {
        self.selected_job().is_some_and(jobs::active)
    }

    pub fn has_finished(&self) -> bool {
        self.records.iter().any(|j| !jobs::active(j))
    }

    pub fn update(&mut self, records: Vec<Value>, browsing: bool) -> bool {
        if self.records == records {
            return false;
        }
        // When a new batch starts, leave the previous batch's result behind.
        let new_batch = !browsing
            && !self.records.iter().any(jobs::active)
            && records.last().map(|j| &j["id"]) != self.records.last().map(|j| &j["id"]);
        let previous = self.records.get(self.selected).filter(|_| !new_batch);
        self.selected = previous
            .and_then(|old| records.iter().position(|j| j["id"] == old["id"]))
            .unwrap_or_else(|| {
                self.follow();
                records
                    .iter()
                    .rposition(jobs::active)
                    .unwrap_or(records.len().saturating_sub(1))
            });
        self.counts = Counts::from_records(&records);
        self.records = records;
        if let Some((ref armed_id, _)) = self.confirm_cancel
            && self.selected_id() != Some(armed_id.as_str())
        {
            self.confirm_cancel = None;
        }
        true
    }

    pub fn select_by_id(&mut self, id: &str) -> bool {
        if let Some(pos) = self
            .records
            .iter()
            .position(|j| j["id"].as_str() == Some(id))
        {
            self.selected = pos;
            self.follow();
            self.confirm_cancel = None;
            return true;
        }
        false
    }

    pub fn step(&mut self, forward: bool) {
        let n = self.records.len();
        if n > 1 {
            self.selected = (self.selected + if forward { 1 } else { n - 1 }) % n;
            self.follow();
            self.confirm_cancel = None;
        }
    }

    pub fn follow(&mut self) {
        self.offset = None;
        self.paused_tail = None;
    }

    pub fn toggle_follow(&mut self) {
        if self.offset.is_some() {
            self.follow();
        } else {
            self.pause(self.max);
        }
    }

    pub fn toggle_raw(&mut self) {
        self.set_raw(!self.raw_mode);
    }

    pub fn set_raw(&mut self, raw: bool) {
        if self.raw_mode != raw {
            self.raw_mode = raw;
            if raw {
                self.top();
            } else {
                self.follow();
            }
        }
    }

    pub fn clear_confirm(&mut self) {
        self.confirm_cancel = None;
    }

    pub fn set_notice(&mut self, msg: String) {
        self.notice = Some((msg, Instant::now() + Duration::from_secs(4)));
    }

    /// Two-step cancel confirmation inside the monitor window.
    /// First press arms confirmation for 3s; second press returns the job ID to cancel.
    pub fn arm_or_confirm_cancel(&mut self) -> Option<String> {
        let job = self.selected_job()?;
        if !jobs::active(job) {
            self.confirm_cancel = None;
            self.set_notice("Job already finished — press d to clear it.".into());
            return None;
        }
        let id = job["id"].as_str()?.to_owned();
        let now = Instant::now();
        if let Some((ref armed_id, deadline)) = self.confirm_cancel
            && armed_id == &id
            && now <= deadline
        {
            self.confirm_cancel = None;
            return Some(id);
        }
        self.confirm_cancel = Some((id, now + Duration::from_secs(3)));
        None
    }

    fn pause(&mut self, row: usize) {
        if self.offset.is_none() {
            self.paused_tail = self
                .records
                .get(self.selected)
                .map(|job| job["tail"].as_str().unwrap_or_default().to_owned());
        }
        self.offset = Some(row);
    }

    pub fn top(&mut self) {
        self.pause(0);
    }

    pub fn page(&mut self, direction: isize) {
        self.scroll(direction * self.rows.max(1) as isize);
    }

    pub fn scroll(&mut self, delta: isize) {
        let next = self.offset.unwrap_or(self.max).saturating_add_signed(delta);
        if next < self.max {
            self.pause(next);
        } else {
            self.follow();
        }
    }

    /// Passive bottom glanceable strip shown above the editor when jobs exist.
    pub fn strip(&self, frame: &mut Frame, area: Rect, t: &ThemePalette) {
        if area.is_empty() {
            return;
        }
        let Some(job) = self.records.get(self.selected) else {
            return;
        };
        let now = Local::now();
        let (icon, label, color) = status_badge(job, t);
        let mut title = vec![
            Span::styled(" F6 Jobs ", Style::default().fg(t.accent)),
            Span::styled(format!("{icon} {label}"), Style::default().fg(color)),
        ];
        if self.records.len() > 1 {
            title.push(Span::styled(
                format!(" [{}/{}]", self.selected + 1, self.records.len()),
                Style::default().fg(t.muted),
            ));
        }
        if let Some(elapsed) = short_elapsed(job, now) {
            title.push(Span::styled(
                format!(" · {elapsed}"),
                Style::default().fg(t.muted),
            ));
        }
        let cmd = text::one_line(job["command"].as_str().unwrap_or(""));
        title.push(Span::raw(format!("  {cmd}")));

        let mut lines = vec![Line::from(title)];
        if lines.len() < area.height as usize {
            let tail = text::clean(job["tail"].as_str().unwrap_or(""));
            let mut preview: Vec<_> = tail
                .lines()
                .rev()
                .take(area.height as usize - lines.len())
                .map(|s| Line::styled(format!("  {s}"), Style::default().fg(t.text_secondary)))
                .collect();
            if preview.is_empty() && area.height > 1 {
                preview.push(Line::styled(
                    "  No output yet",
                    Style::default().fg(t.muted),
                ));
            }
            lines.extend(preview.drain(..).rev());
        }
        frame.render_widget(
            Paragraph::new(lines).style(Style::default().bg(t.active_bg).fg(t.text)),
            area,
        );
    }

    /// Unified live background jobs window (`F6` or `/jobs`).
    pub fn detail(&mut self, frame: &mut Frame, area: Rect, workspace: &Path, t: &ThemePalette) {
        if area.is_empty() {
            return;
        }
        if self.records.is_empty() {
            let empty = vec![
                Line::default(),
                Line::styled(
                    "  No background jobs in this session.",
                    Style::default().fg(t.muted),
                ),
                Line::default(),
                Line::styled("  Esc / F6 close", Style::default().fg(t.text_secondary)),
            ];
            frame.render_widget(Paragraph::new(empty), area);
            return;
        }

        // Reserve 1 bottom row for the context-sensitive footer/action bar.
        let main_split = Layout::default()
            .direction(Direction::Vertical)
            .constraints([Constraint::Min(1), Constraint::Length(1)])
            .split(area);
        let content_area = main_split[0];
        let footer_area = main_split[1];

        let now = Local::now();
        let multi = self.records.len() > 1;
        let detail_area = if multi && content_area.width >= 88 {
            let panes = Layout::default()
                .direction(Direction::Horizontal)
                .constraints([Constraint::Length(32), Constraint::Min(30)])
                .split(content_area);
            self.render_list_pane(frame, panes[0], true, now, t);
            panes[1]
        } else if multi && content_area.height >= 12 {
            let list_h = (self.records.len().min(3) as u16) + 2;
            let panes = Layout::default()
                .direction(Direction::Vertical)
                .constraints([Constraint::Length(list_h), Constraint::Min(6)])
                .split(content_area);
            self.render_list_pane(frame, panes[0], false, now, t);
            panes[1]
        } else {
            content_area
        };

        self.render_detail_pane(frame, detail_area, workspace, now, t);
        self.render_footer(frame, footer_area, t);
    }

    fn render_list_pane(
        &self,
        frame: &mut Frame,
        area: Rect,
        side_pane: bool,
        now: DateTime<Local>,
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

        let header = if self.counts.running > 0 {
            format!(
                " Jobs ({} running / {})",
                self.counts.running,
                self.records.len()
            )
        } else {
            format!(" Jobs ({})", self.records.len())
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

        for (idx, job) in self
            .records
            .iter()
            .enumerate()
            .skip(start)
            .take(visible_rows)
        {
            let is_sel = idx == self.selected;
            let (icon, _, color) = status_badge(job, t);
            let right = short_list_meta(job, now);
            let right_w = right.width();
            // prefix: "▸ ● " or "  ● " (4 cols) + 1 trailing space
            let cmd_budget = width.saturating_sub(5 + right_w + usize::from(right_w > 0));
            let cmd = clip_display(
                &text::one_line(job["command"].as_str().unwrap_or("")),
                cmd_budget,
            );
            let pad = width.saturating_sub(4 + cmd.width() + right_w + 1);
            let cursor = if is_sel { "▸ " } else { "  " };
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
                Span::styled(cmd, row_style),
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
        workspace: &Path,
        now: DateTime<Local>,
        t: &ThemePalette,
    ) {
        let Some(job) = self.records.get(self.selected) else {
            return;
        };
        let width = area.width as usize;
        let (icon, status_label, status_color) = status_badge(job, t);
        let id8: String = job["id"].as_str().unwrap_or("?").chars().take(8).collect();
        let time_info = format_time_info(job, now);
        let cwd_raw = job["cwd"].as_str().unwrap_or("-");
        let cwd_disp = format_cwd(cwd_raw, workspace);

        // Line 1: Status + time + cwd + short ID (ID de-emphasized at the end)
        let mut header_spans = vec![Span::styled(
            format!(" {icon} {status_label}"),
            Style::default()
                .fg(status_color)
                .add_modifier(Modifier::BOLD),
        )];
        if job["lifecycle"] == "linked" {
            header_spans.push(Span::styled("  ·  linked", Style::default().fg(t.accent)));
        }
        if !time_info.is_empty() {
            header_spans.push(Span::styled(
                format!("  ·  {time_info}"),
                Style::default().fg(t.text_secondary),
            ));
        }
        if cwd_disp != "." && cwd_disp != "-" {
            header_spans.push(Span::styled(
                format!("  ·  {cwd_disp}"),
                Style::default().fg(t.text_secondary),
            ));
        }
        header_spans.push(Span::styled(
            format!("  ·  #{id8}"),
            Style::default().fg(t.muted),
        ));
        let mut lines = vec![Line::from(header_spans)];

        // Command line(s): wrap up to 2 lines so long shell commands stay readable
        let cmd_clean = text::one_line(job["command"].as_str().unwrap_or(""));
        let cmd_wrapped = text::wrap(&format!(" $ {cmd_clean}"), width.max(1));
        for (i, line) in cmd_wrapped.into_iter().take(2).enumerate() {
            let content = if i == 0 { line } else { format!("   {line}") };
            lines.push(Line::styled(
                content,
                Style::default()
                    .fg(t.text_bright)
                    .add_modifier(Modifier::BOLD),
            ));
        }

        // Prominent error / warning banners separated from raw stdout
        for (key, label, color) in [
            ("error", "Error", t.error),
            ("worker_error", "Worker error", t.error),
            ("log_stop_reason", "Log notice", t.warning),
        ] {
            if let Some(msg) = job[key].as_str().filter(|s| !s.trim().is_empty()) {
                let text_line = format!(" ! {label}: {}", text::one_line(msg));
                for wrapped in text::wrap(&text_line, width.max(1)).into_iter().take(2) {
                    lines.push(Line::styled(
                        wrapped,
                        Style::default().fg(color).add_modifier(Modifier::BOLD),
                    ));
                }
            }
        }

        // Output section divider
        let bytes = job["output_bytes"].as_u64().unwrap_or_default();
        let mode_label = if self.offset.is_none() {
            "following"
        } else {
            "paused · End to follow"
        };
        let divider_text = if self.raw_mode {
            format!(
                " Raw JSON · {} · {mode_label} (j normal)",
                format_bytes(bytes)
            )
        } else {
            format!(" Output · {} · {mode_label}", format_bytes(bytes))
        };
        lines.push(Line::styled(divider_text, Style::default().fg(t.accent)));

        // Build scrollable output body
        let tail = self
            .paused_tail
            .as_deref()
            .or_else(|| job["tail"].as_str())
            .unwrap_or_default();
        let mut output: Vec<(String, Style)> = Vec::new();
        let body_w = width.saturating_sub(1).max(1);

        if self.raw_mode {
            let mut meta = job.clone();
            if let Some(obj) = meta.as_object_mut() {
                obj.remove("tail");
            }
            if let Ok(pretty) = serde_json::to_string_pretty(&meta) {
                for l in pretty.lines() {
                    for w in text::wrap(l, body_w) {
                        output.push((format!(" {w}"), Style::default().fg(t.text_secondary)));
                    }
                }
                output.push((String::new(), Style::default()));
            }
        }

        if bytes > job["tail"].as_str().unwrap_or_default().len() as u64 {
            let notice = format!(
                "Earlier output omitted · full log: {}",
                text::one_line(job["log"].as_str().unwrap_or("unavailable"))
            );
            for w in text::wrap(&notice, body_w) {
                output.push((format!(" {w}"), Style::default().fg(t.muted)));
            }
        }

        for line in text::clean(tail).lines() {
            for w in text::wrap(line, body_w) {
                output.push((format!(" {w}"), Style::default().fg(t.text)));
            }
        }
        if output.is_empty() {
            output.push((" No output yet".into(), Style::default().fg(t.muted)));
        }

        let header_rows = lines.len();
        self.rows = (area.height as usize).saturating_sub(header_rows);
        self.max = output.len().saturating_sub(self.rows);
        let first = self.offset.unwrap_or(self.max).min(self.max);

        lines.extend(
            output
                .into_iter()
                .skip(first)
                .take(self.rows)
                .map(|(s, style)| Line::styled(s, style)),
        );
        frame.render_widget(Paragraph::new(lines), area);
    }

    fn render_footer(&mut self, frame: &mut Frame, area: Rect, t: &ThemePalette) {
        let now = Instant::now();
        if let Some((_, deadline)) = self.confirm_cancel
            && now > deadline
        {
            self.confirm_cancel = None;
        }
        if let Some((_, deadline)) = self.notice
            && now > deadline
        {
            self.notice = None;
        }

        let line = if let Some((ref id, _)) = self.confirm_cancel {
            let short: String = id.chars().take(8).collect();
            Line::styled(
                format!(
                    " ⚠ Cancel job #{short}? Press x again to confirm · any other key to abort"
                ),
                Style::default().fg(t.warning).add_modifier(Modifier::BOLD),
            )
        } else if let Some((ref msg, _)) = self.notice {
            Line::styled(format!(" {msg}"), Style::default().fg(t.info))
        } else {
            let mut hints = Vec::new();
            if self.records.len() > 1 {
                hints.push("←→/Tab switch");
            }
            hints.push("↑↓/PgUp/PgDn scroll");
            hints.push("f follow");
            if self.selected_is_active() {
                hints.push("x cancel");
            } else {
                hints.push("d clear");
            }
            if self.has_finished() && self.records.len() > 1 {
                hints.push("D clear done");
            }
            hints.push("j raw");
            hints.push("Esc close");
            Line::styled(
                format!(" {}", hints.join(" · ")),
                Style::default().fg(t.text_secondary),
            )
        };
        frame.render_widget(Paragraph::new(line), area);
    }
}

fn status_badge(job: &Value, t: &ThemePalette) -> (&'static str, String, Color) {
    let state = job["status"].as_str().unwrap_or("unknown");
    match state {
        "starting" => ("◌", "starting".into(), t.accent),
        "running" if job["stalled"] == true => {
            let quiet = job["quiet_seconds"]
                .as_u64()
                .map(format_duration_short)
                .unwrap_or_else(|| "5m+".into());
            ("⚠", format!("stalled ({quiet} quiet)"), t.warning)
        }
        "running" => ("●", "running".into(), t.accent),
        "draining" => ("◌", "draining (cleaning up)".into(), t.warning),
        "completed" => ("✔", "done".into(), t.success),
        "failed" => {
            let label = job["exit_code"]
                .as_i64()
                .map(|c| format!("failed (exit {c})"))
                .unwrap_or_else(|| "failed".into());
            ("✖", label, t.error)
        }
        "timed_out" => ("⏱", "timed out".into(), t.error),
        "cancelled" => ("⊘", "cancelled".into(), t.warning),
        "interrupted" => ("✖", "interrupted".into(), t.error),
        "unreadable" => ("!", "unreadable".into(), t.error),
        _ if job["needs_attention"] == true => ("!", text::one_line(state), t.error),
        _ => ("•", text::one_line(state), t.text_secondary),
    }
}

fn format_bytes(bytes: u64) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = 1024.0 * 1024.0;
    if bytes < 1024 {
        format!("{bytes} B")
    } else if (bytes as f64) < MB {
        format!("{:.1} KB", (bytes as f64) / KB)
    } else {
        format!("{:.1} MB", (bytes as f64) / MB)
    }
}

fn format_duration_short(secs: u64) -> String {
    if secs < 60 {
        format!("{secs}s")
    } else if secs < 3600 {
        let m = secs / 60;
        let s = secs % 60;
        if s == 0 {
            format!("{m}m")
        } else {
            format!("{m}m {s}s")
        }
    } else {
        let h = secs / 3600;
        let m = (secs % 3600) / 60;
        format!("{h}h {m:02}m")
    }
}

fn short_elapsed(job: &Value, now: DateTime<Local>) -> Option<String> {
    if !jobs::active(job) {
        return None;
    }
    let started = job["started_at"].as_str()?;
    let dt = DateTime::parse_from_rfc3339(started)
        .ok()?
        .with_timezone(&Local);
    let secs = now.signed_duration_since(dt).num_seconds().max(0) as u64;
    Some(format_duration_short(secs))
}

fn short_list_meta(job: &Value, now: DateTime<Local>) -> String {
    if let Some(elapsed) = short_elapsed(job, now) {
        return elapsed;
    }
    match job["status"].as_str() {
        Some("completed") => "done".into(),
        Some("failed") => job["exit_code"]
            .as_i64()
            .map(|c| format!("exit {c}"))
            .unwrap_or_else(|| "fail".into()),
        Some("timed_out") => "timeout".into(),
        Some("cancelled") => "cancel".into(),
        Some("interrupted") => "int".into(),
        Some("unreadable") => "err".into(),
        _ => String::new(),
    }
}

fn format_time_info(job: &Value, now: DateTime<Local>) -> String {
    let Some(started_str) = job["started_at"].as_str() else {
        return String::new();
    };
    let Ok(dt) = DateTime::parse_from_rfc3339(started_str) else {
        return text::one_line(started_str);
    };
    let local = dt.with_timezone(&Local);
    let stamp = if local.date_naive() == now.date_naive() {
        local.format("%H:%M:%S").to_string()
    } else {
        local.format("%m-%d %H:%M").to_string()
    };
    if jobs::active(job) {
        let secs = now.signed_duration_since(local).num_seconds().max(0) as u64;
        format!("{} · started {stamp}", format_duration_short(secs))
    } else {
        format!("started {stamp}")
    }
}

fn format_cwd(cwd: &str, workspace: &Path) -> String {
    if cwd.is_empty() || cwd == "-" {
        return "-".into();
    }
    let p = Path::new(cwd);
    if p == workspace {
        return ".".into();
    }
    if let Ok(rel) = p.strip_prefix(workspace) {
        return format!("./{}", rel.display());
    }
    if let Some(home) = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE"))
        && let Ok(rel) = p.strip_prefix(Path::new(&home))
    {
        return if rel.as_os_str().is_empty() {
            "~".into()
        } else {
            format!("~/{}", rel.display())
        };
    }
    text::one_line(cwd)
}

fn clip_display(s: &str, max_width: usize) -> String {
    if max_width == 0 {
        return String::new();
    }
    if s.width() <= max_width {
        return s.to_owned();
    }
    let target = max_width.saturating_sub(1);
    let mut out = String::new();
    let mut used = 0;
    for ch in s.chars() {
        let w = ch.width().unwrap_or(0);
        if used + w > target {
            break;
        }
        out.push(ch);
        used += w;
    }
    out.push('…');
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tui::theme::ThemeId;
    use serde_json::json;

    #[test]
    fn human_formatters_are_compact_and_clear() {
        assert_eq!(format_bytes(0), "0 B");
        assert_eq!(format_bytes(512), "512 B");
        assert_eq!(format_bytes(1536), "1.5 KB");
        assert_eq!(format_bytes(2 * 1024 * 1024 + 512 * 1024), "2.5 MB");

        assert_eq!(format_duration_short(9), "9s");
        assert_eq!(format_duration_short(60), "1m");
        assert_eq!(format_duration_short(135), "2m 15s");
        assert_eq!(format_duration_short(3720), "1h 02m");

        assert_eq!(format_cwd("/work/repo", Path::new("/work/repo")), ".");
        assert_eq!(
            format_cwd("/work/repo/sub", Path::new("/work/repo")),
            "./sub"
        );
        assert_eq!(clip_display("abcdef", 4), "abc…");
        assert_eq!(clip_display("abc", 4), "abc");
    }

    #[test]
    fn status_badge_uses_human_labels() {
        let t = ThemeId::TokyoNight.palette();
        let (_, label, _) = status_badge(
            &json!({"status": "running", "stalled": true, "quiet_seconds": 360}),
            &t,
        );
        assert_eq!(label, "stalled (6m quiet)");

        let (icon, label, _) = status_badge(&json!({"status": "failed", "exit_code": 3}), &t);
        assert_eq!(icon, "✖");
        assert_eq!(label, "failed (exit 3)");

        let (icon, label, _) = status_badge(&json!({"status": "completed"}), &t);
        assert_eq!(icon, "✔");
        assert_eq!(label, "done");
    }

    #[test]
    fn cancel_requires_two_presses_on_active_job() {
        let mut m = Monitor::default();
        m.update(
            vec![json!({"id": "11111111-1111-1111-1111-111111111111", "status": "running", "command": "sleep 9"})],
            true,
        );
        assert_eq!(m.arm_or_confirm_cancel(), None);
        assert_eq!(
            m.arm_or_confirm_cancel().as_deref(),
            Some("11111111-1111-1111-1111-111111111111")
        );
        // After firing, it disarms cleanly.
        assert_eq!(m.arm_or_confirm_cancel(), None);
    }
}
