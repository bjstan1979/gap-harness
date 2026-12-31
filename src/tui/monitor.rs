//! A session-local view of worker snapshots. Rendering never touches the job files.
use super::{hud::SPINNER_FRAMES, text, theme::ThemePalette};
use crate::agent::jobs;
use chrono::{DateTime, Local};
use ratatui::{
    Frame,
    layout::{Constraint, Direction, Layout, Margin, Rect},
    style::{Color, Modifier, Style, Stylize},
    text::{Line, Span},
    widgets::{Block, BorderType, Borders, List, ListItem, Paragraph, Wrap},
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
                counts.quiet += usize::from(job["quiet"] == true);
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
enum StripMode {
    #[default]
    Auto, // Initially visible; F2 still opens details directly.
    HiddenBeforePreview,
    Preview,
    HiddenBeforeDetail,
}
#[derive(Default)]
pub(super) struct Monitor {
    pub counts: Counts,
    records: Vec<Value>,
    strip_mode: StripMode,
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

    pub fn show_strip(&self) -> bool {
        !self.is_empty() && matches!(self.strip_mode, StripMode::Auto | StripMode::Preview)
    }

    /// Advance the F2 cycle outside the detail overlay. True opens the detail overlay.
    pub fn cycle_strip(&mut self) -> bool {
        if self.is_empty() {
            return true; // Skip the preview step if there is nothing to show.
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
    pub fn len(&self) -> usize {
        self.records.len()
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

    /// Glanceable rounded jobs panel docked above the editor — one aligned row per job.
    pub fn strip(&self, frame: &mut Frame, area: Rect, spinner_tick: usize, t: &ThemePalette) {
        if area.is_empty() || self.records.is_empty() {
            return;
        }
        let now = Local::now();
        let spin = SPINNER_FRAMES[spinner_tick % SPINNER_FRAMES.len()];
        let total = self.records.len();
        let running = self.counts.running;
        let failed = self.counts.failed + self.counts.timed_out + self.counts.interrupted;
        let done = total.saturating_sub(running + failed);
        let hint = match self.strip_mode {
            StripMode::Preview => "F2 hide",
            _ if area.width >= 58 => "F2 details",
            _ => "F2",
        };

        let inner_rows = area.height.saturating_sub(2) as usize;
        if inner_rows == 0 {
            // Ultra-short terminal: single borderless summary line matching theme canvas.
            let mut parts = Vec::new();
            for job in self
                .records
                .iter()
                .filter(|j| jobs::active(j))
                .chain(self.records.iter().filter(|j| !jobs::active(j)))
                .take(2)
            {
                let icon = live_icon(job, spin, t).0;
                let cmd = clip_display(&text::one_line(job["command"].as_str().unwrap_or("")), 24);
                parts.push(format!("{icon} {cmd}"));
            }
            let count_part = if running > 0 {
                format!("{running}/{total} running")
            } else if failed > 0 {
                format!("{failed} failed")
            } else {
                format!("{done}/{total} done")
            };
            let summary = format!("❯ Jobs ({count_part} · {hint}): {}", parts.join(" · "));
            let clipped = clip_display(&summary, area.width.saturating_sub(2) as usize);
            frame.render_widget(
                Paragraph::new(Line::from(Span::styled(
                    format!(" {clipped}"),
                    Style::default().fg(t.accent),
                )))
                .style(Style::default().bg(t.bg)),
                area,
            );
            return;
        }

        // Keep natural order when all jobs fit; when truncated, prioritize Running -> Failed -> Done.
        let visible: Vec<&Value> = if total <= inner_rows {
            self.records.iter().collect()
        } else {
            let mut picked = Vec::with_capacity(inner_rows);
            for pred in [
                (|j: &&Value| jobs::active(j)) as fn(&&Value) -> bool,
                |j: &&Value| {
                    matches!(
                        j["status"].as_str(),
                        Some("failed" | "timed_out" | "interrupted" | "unreadable")
                    ) || j["needs_attention"] == true
                },
                |j: &&Value| {
                    !jobs::active(j)
                        && !matches!(
                            j["status"].as_str(),
                            Some("failed" | "timed_out" | "interrupted" | "unreadable")
                        )
                        && j["needs_attention"] != true
                },
            ] {
                for job in self.records.iter().filter(pred) {
                    if picked.len() >= inner_rows {
                        break;
                    }
                    picked.push(job);
                }
            }
            picked
        };

        let hidden = total.saturating_sub(visible.len());
        let mut status_bits = Vec::new();
        if running > 0 {
            status_bits.push(format!("{running}/{total} running"));
        }
        if failed > 0 {
            status_bits.push(format!("{failed} failed"));
        }
        if status_bits.is_empty() {
            status_bits.push(format!("{done}/{total} done"));
        }
        if hidden > 0 {
            status_bits.push(format!("+{hidden} more"));
        }
        let title = format!(" ❯ Jobs ({} · {hint}) ", status_bits.join(" · "));

        let inner_w = area.width.saturating_sub(2) as usize;
        let show_meta = inner_w >= 48;
        let cmd_cap = if inner_w < 54 {
            18
        } else if inner_w < 84 {
            28
        } else {
            36
        };
        let cmd_col = visible
            .iter()
            .map(|j| text::one_line(j["command"].as_str().unwrap_or("")).width())
            .max()
            .unwrap_or(6)
            .clamp(6, cmd_cap);

        let items: Vec<ListItem> = visible
            .into_iter()
            .map(|job| {
                let active = jobs::active(job);
                let (icon, icon_color) = live_icon(job, spin, t);
                let (_, status_label, _) = status_badge(job, t);
                let is_err = matches!(
                    job["status"].as_str(),
                    Some("failed" | "timed_out" | "interrupted" | "unreadable")
                ) || job["needs_attention"] == true;

                let cmd_raw = text::one_line(job["command"].as_str().unwrap_or(""));
                let cmd_clipped = clip_display(&cmd_raw, cmd_col);
                let cmd_pad = " ".repeat(cmd_col.saturating_sub(cmd_clipped.width()));

                let last_out = last_nonempty_tail_line(job);
                let activity = if active {
                    if job["quiet"] == true {
                        match last_out {
                            Some(line) => format!("{status_label} · {line}"),
                            None => status_label,
                        }
                    } else {
                        last_out.unwrap_or_else(|| {
                            if job["status"] == "starting" {
                                "starting…".to_owned()
                            } else {
                                "running…".to_owned()
                            }
                        })
                    }
                } else {
                    match last_out {
                        Some(line) => format!("{status_label} · {line}"),
                        None => status_label,
                    }
                };

                let meta = if !show_meta {
                    String::new()
                } else {
                    let bytes = job["output_bytes"].as_u64().unwrap_or_default();
                    let size_s = (bytes > 0).then(|| format_bytes(bytes));
                    let time_s = short_elapsed(job, now);
                    match (size_s, time_s) {
                        (Some(sz), Some(tm)) => format!("{sz} · {tm}"),
                        (None, Some(tm)) => tm,
                        (Some(sz), None) => sz,
                        (None, None) => short_list_meta(job, now),
                    }
                };

                let (cmd_style, act_style) = if active {
                    (
                        Style::default()
                            .fg(t.text_bright)
                            .add_modifier(Modifier::BOLD),
                        Style::default().fg(if job["quiet"] == true {
                            t.warning
                        } else {
                            t.text_secondary
                        }),
                    )
                } else if is_err {
                    (Style::default().fg(t.error), Style::default().fg(t.error))
                } else {
                    (
                        Style::default().fg(t.text_secondary),
                        Style::default().fg(t.muted),
                    )
                };

                let meta_w = if meta.is_empty() { 0 } else { meta.width() + 2 };
                // " " + icon + " " + cmd(cmd_col) + "  " + activity + ["  " + meta] + " "
                let fixed_w = 1 + icon.width() + 1 + cmd_col + 2 + meta_w + 1;
                let act_room = inner_w.saturating_sub(fixed_w);
                let act_clipped = clip_display(&activity, act_room);
                let act_pad = if meta.is_empty() {
                    String::new()
                } else {
                    " ".repeat(act_room.saturating_sub(act_clipped.width()))
                };

                let mut spans = vec![
                    Span::raw(" "),
                    Span::styled(icon.to_owned(), Style::default().fg(icon_color)),
                    Span::raw(" "),
                    Span::styled(format!("{cmd_clipped}{cmd_pad}"), cmd_style),
                    Span::raw("  "),
                    Span::styled(act_clipped, act_style),
                ];
                if !meta.is_empty() {
                    spans.push(Span::raw(format!("{act_pad}  ")));
                    spans.push(Span::styled(meta, Style::default().fg(t.muted)));
                }
                ListItem::new(Line::from(spans))
            })
            .collect();

        let block = Block::default()
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .border_style(Style::default().fg(t.input_border))
            .style(Style::default().bg(t.bg).fg(t.text))
            .title(Span::styled(title, Style::default().fg(t.input_hint)));
        frame.render_widget(List::new(items).block(block), area);
    }

    /// Unified live background jobs window (`F2` or `/jobs`).
    pub fn detail(
        &mut self,
        frame: &mut Frame,
        area: Rect,
        workspace: &Path,
        spinner_tick: usize,
        t: &ThemePalette,
    ) {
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
                Line::styled(
                    "  Esc close · F2 hide all",
                    Style::default().fg(t.text_secondary),
                ),
            ];
            frame.render_widget(Paragraph::new(empty), area);
            return;
        }

        // Give navigation and job actions separate rows when there is room.
        let footer_h = if area.height >= 16 { 3 } else { 1 };
        let main_split = Layout::default()
            .direction(Direction::Vertical)
            .constraints([Constraint::Min(1), Constraint::Length(footer_h)])
            .split(area);
        let content_area = main_split[0];
        let footer_area = main_split[1];

        let now = Local::now();
        let spin = SPINNER_FRAMES[spinner_tick % SPINNER_FRAMES.len()];
        let multi = self.records.len() > 1;
        let detail_area = if multi && content_area.width >= 88 {
            let panes = Layout::default()
                .direction(Direction::Horizontal)
                .constraints([Constraint::Length(34), Constraint::Min(30)])
                .split(content_area);
            self.render_list_pane(frame, panes[0], true, now, spin, t);
            panes[1]
        } else if multi && content_area.height >= 16 {
            let list_h = (self.records.len().min(3) as u16) + 2;
            let panes = Layout::default()
                .direction(Direction::Vertical)
                .constraints([Constraint::Length(list_h), Constraint::Min(6)])
                .split(content_area);
            self.render_list_pane(frame, panes[0], false, now, spin, t);
            panes[1]
        } else {
            content_area
        };

        self.render_detail_pane(frame, detail_area, workspace, now, spin, t);
        self.render_footer(frame, footer_area, t);
    }

    fn render_list_pane(
        &self,
        frame: &mut Frame,
        area: Rect,
        side_pane: bool,
        now: DateTime<Local>,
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

        let header = if self.counts.running > 0 {
            format!(
                " ❯ Jobs ({}/{} running)",
                self.counts.running,
                self.records.len()
            )
        } else {
            format!(" ❯ Jobs ({})", self.records.len())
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
            let (icon, color) = live_icon(job, spin, t);
            let right = short_list_meta(job, now);
            let right_w = right.width();
            // prefix: " ▸ ⠸ " or "   ⠸ " (5 cols) + 1 trailing space
            let cmd_budget = width.saturating_sub(6 + right_w + usize::from(right_w > 0));
            let cmd = clip_display(
                &text::one_line(job["command"].as_str().unwrap_or("")),
                cmd_budget,
            );
            let pad = width.saturating_sub(5 + cmd.width() + right_w + 1);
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
        spin: &'static str,
        t: &ThemePalette,
    ) {
        if area.is_empty() {
            return;
        }
        let Some(job) = self.records.get(self.selected) else {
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
        // Keep logs visible even if the command and all diagnostics are long.
        let min_log_rows = (height / 2).clamp(2, 8).min(height.saturating_sub(1));
        let header_budget = height.saturating_sub(min_log_rows + 1);
        let muted = Style::default().fg(t.text_secondary);
        let label_style = Style::default().fg(t.muted);
        let mut lines = Vec::new();
        if header_budget > 0 {
            let (_, status, color) = status_badge(job, t);
            let (icon, _) = live_icon(job, spin, t);
            let status = format!("{icon} {status}");
            let id: String = job["id"].as_str().unwrap_or("?").chars().take(8).collect();
            let position = if self.records.len() > 1 {
                format!("   {}/{}", self.selected + 1, self.records.len())
            } else {
                String::new()
            };
            let linked = if job["lifecycle"] == "linked" {
                "   linked"
            } else {
                ""
            };
            let summary = format!("   #{id}{position}{linked}");
            lines.push(Line::from(vec![
                Span::styled(
                    clip_display(&status, width),
                    Style::default().fg(color).bold(),
                ),
                Span::styled(
                    clip_display(&summary, width.saturating_sub(status.width())),
                    muted,
                ),
            ]));

            let notices: Vec<_> = [
                ("error", "Error", t.error),
                ("worker_error", "Worker", t.error),
                ("log_stop_reason", "Logging", t.warning),
            ]
            .into_iter()
            .filter_map(|(key, label, color)| {
                let msg = job[key].as_str().filter(|s| !s.trim().is_empty())?;
                Some((label, text::clean(msg), Style::default().fg(color)))
            })
            .collect();

            let remaining = header_budget - lines.len();
            let cmd = text::clean(job["command"].as_str().unwrap_or("—"));
            // Leave at least one row for each notice, as space allows.
            let cmd_rows = remaining.min(remaining.saturating_sub(notices.len()).clamp(1, 3));
            lines.extend(detail_field(
                "Command",
                &cmd,
                width,
                cmd_rows,
                label_style,
                Style::default().fg(t.text_bright),
            ));

            let time = format_time_info(job, now);
            let folder = format_cwd(job["cwd"].as_str().unwrap_or("-"), workspace);
            for (label, value) in [("Time", time.as_str()), ("Folder", folder.as_str())] {
                if !value.is_empty() && value != "-" && lines.len() + notices.len() < header_budget
                {
                    lines.extend(detail_field(label, value, width, 1, label_style, muted));
                }
            }
            if !notices.is_empty() && lines.len() + notices.len() < header_budget {
                lines.push(Line::default());
            }
            let notice_count = notices.len();
            for (i, (label, message, style)) in notices.into_iter().enumerate() {
                let remaining = header_budget - lines.len();
                let rows =
                    remaining.min(remaining.saturating_sub(notice_count - i - 1).clamp(1, 2));
                lines.extend(detail_field(
                    label,
                    &message,
                    width,
                    rows,
                    style.bold(),
                    style,
                ));
            }
            if lines.len() < header_budget {
                lines.push(Line::default());
            }
        }

        let bytes = job["output_bytes"].as_u64().unwrap_or_default();
        let mode = if self.offset.is_none() {
            "Following"
        } else {
            "Paused"
        };
        let title = if self.raw_mode { "Raw JSON" } else { "Output" };
        if height > 1 {
            let mut right = format!("{} · {mode}", format_bytes(bytes));
            if title.width() + right.width() + 5 > width {
                right = mode.into();
            }
            let rule = if title.width() + right.width() + 5 <= width {
                format!(
                    " {} ",
                    "─".repeat(width - title.width() - right.width() - 2)
                )
            } else {
                right.clear();
                String::new()
            };
            lines.push(Line::from(vec![
                Span::styled(title, Style::default().fg(t.accent).bold()),
                Span::styled(rule, Style::default().fg(t.border)),
                Span::styled(right, muted),
            ]));
        }

        // Build scrollable output body
        let tail = self
            .paused_tail
            .as_deref()
            .or_else(|| job["tail"].as_str())
            .unwrap_or_default();
        let mut output: Vec<(String, Style)> = Vec::new();
        let indent = if width >= 24 { "  " } else { "" };
        let body_w = width.saturating_sub(indent.len()).max(1);

        if self.raw_mode {
            let mut meta = job.clone();
            if let Some(obj) = meta.as_object_mut() {
                obj.remove("tail");
            }
            if let Ok(pretty) = serde_json::to_string_pretty(&meta) {
                for l in pretty.lines() {
                    for w in text::wrap(l, body_w) {
                        output.push((format!("{indent}{w}"), muted));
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
                output.push((format!("{indent}{w}"), label_style));
            }
        }

        for line in text::clean(tail).lines() {
            for w in text::wrap(line, body_w) {
                output.push((format!("{indent}{w}"), Style::default().fg(t.text)));
            }
        }
        if output.is_empty() {
            output.push((format!("{indent}No output yet"), label_style));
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

        let lines = if let Some((ref id, _)) = self.confirm_cancel {
            let short: String = id.chars().take(8).collect();
            vec![Line::styled(
                format!(" x again: cancel #{short} · any other key: keep running"),
                Style::default().fg(t.warning).bold(),
            )]
        } else if let Some((ref msg, _)) = self.notice {
            vec![Line::styled(format!(" {msg}"), Style::default().fg(t.info))]
        } else {
            let compact = area.width < 70 || area.height < 3;
            let mut browse = vec![("Esc", "close"), ("F2", "hide all")];
            if self.records.len() > 1 {
                browse.push(("←→/Tab", "switch"));
            }
            browse.push((
                if compact {
                    "↑↓"
                } else {
                    "↑↓/PgUp/PgDn"
                },
                "scroll",
            ));
            let mut actions = vec![
                (if compact { "End" } else { "End/f" }, "follow"),
                ("j", if self.raw_mode { "logs" } else { "JSON" }),
            ];
            if self.selected_is_active() {
                actions.push(("x", "cancel"));
            } else {
                actions.push(("d", "clear"));
            }
            if self.has_finished() && self.records.len() > 1 {
                actions.push(("D", "clear done"));
            }
            if area.height >= 3 {
                vec![hint_line(&browse, t), hint_line(&actions, t)]
            } else if area.width < 50 {
                let mut essentials = vec![("Esc", "close"), ("F2", "hide"), ("↑↓", "scroll")];
                if self.records.len() > 1 {
                    essentials.push(("Tab", "switch"));
                }
                vec![hint_line(&essentials, t)]
            } else {
                browse.extend(actions);
                vec![hint_line(&browse, t)]
            }
        };
        let block = if area.height >= 3 {
            Block::default()
                .borders(Borders::TOP)
                .border_style(Style::default().fg(t.border))
        } else {
            Block::default()
        };
        frame.render_widget(
            Paragraph::new(lines).block(block).wrap(Wrap { trim: true }),
            area.inner(Margin {
                horizontal: if area.width >= 40 {
                    2
                } else {
                    u16::from(area.width >= 12)
                },
                vertical: 0,
            }),
        );
    }
}

fn detail_field(
    label: &str,
    value: &str,
    width: usize,
    max_rows: usize,
    label_style: Style,
    value_style: Style,
) -> Vec<Line<'static>> {
    if max_rows == 0 {
        return Vec::new();
    }
    let label = if width >= 20 {
        format!("{label:<9}")
    } else {
        String::new()
    };
    let value_width = width.saturating_sub(label.len());
    let mut rows = value
        .lines()
        .flat_map(|line| text::wrap(line, value_width))
        .peekable();
    let mut lines = Vec::new();
    for idx in 0..max_rows {
        let Some(mut row) = rows.next() else {
            break;
        };
        if idx == max_rows - 1 && rows.peek().is_some() {
            row = clip_display(&format!("{row}…"), value_width);
        }
        lines.push(Line::from(vec![
            Span::styled(
                if idx == 0 {
                    label.clone()
                } else {
                    " ".repeat(label.len())
                },
                label_style,
            ),
            Span::styled(row, value_style),
        ]));
    }
    lines
}

fn hint_line(hints: &[(&str, &str)], t: &ThemePalette) -> Line<'static> {
    let mut spans = vec![Span::raw(" ")];
    for (idx, (key, label)) in hints.iter().enumerate() {
        if idx > 0 {
            spans.push(Span::styled("  ·  ", Style::default().fg(t.border)));
        }
        spans.push(Span::styled(
            (*key).to_owned(),
            Style::default().fg(t.accent).bold(),
        ));
        spans.push(Span::styled(
            format!(" {label}"),
            Style::default().fg(t.text_secondary),
        ));
    }
    Line::from(spans)
}

fn live_icon(job: &Value, spin: &'static str, t: &ThemePalette) -> (&'static str, Color) {
    let state = job["status"].as_str().unwrap_or("unknown");
    match state {
        "running" if job["quiet"] == true => ("⚠", t.warning),
        "running" | "starting" => (spin, t.accent),
        "draining" => (spin, t.warning),
        "completed" => ("✓", t.success),
        "failed" | "interrupted" => ("✗", t.error),
        "timed_out" => ("⏱", t.error),
        "cancelled" => ("⊘", t.warning),
        "unreadable" => ("!", t.error),
        _ if job["needs_attention"] == true => ("!", t.error),
        _ => ("•", t.text_secondary),
    }
}

fn last_nonempty_tail_line(job: &Value) -> Option<String> {
    let tail = text::clean(job["tail"].as_str().unwrap_or(""));
    tail.lines()
        .rev()
        .map(text::one_line)
        .find(|line| !line.is_empty())
}

fn status_badge(job: &Value, t: &ThemePalette) -> (&'static str, String, Color) {
    let state = job["status"].as_str().unwrap_or("unknown");
    match state {
        "starting" => ("◌", "starting".into(), t.accent),
        "running" if job["quiet"] == true => {
            let quiet = job["quiet_seconds"]
                .as_u64()
                .map(format_duration_short)
                .unwrap_or_else(|| "5m+".into());
            ("⚠", format!("running ({quiet} quiet)"), t.warning)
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
            &json!({"status": "running", "quiet": true, "quiet_seconds": 360}),
            &t,
        );
        assert_eq!(label, "running (6m quiet)");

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
