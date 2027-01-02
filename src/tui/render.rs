mod overlay;
mod tool;
mod transcript;

use overlay::{draw_help_overlay, draw_hotkeys_overlay, draw_overlay, draw_slash_popup};
use transcript::{
    apply_selection_highlight, draw_back_to_bottom_pill, draw_transcript, wrap_styled_lines_1to1,
};

use crate::agent::plan::{PlanState, PlanStatus};
use crate::agent::runner::SubagentStatus;
use crate::tui::app::{
    AppState, CompletionItem, EditorRow, LineBreak, ListKind, ListPicker, ModelPickerTarget,
    Overlay, RowWrap, SelectionTarget, SubagentRow, TextSelection, UiBlock, filter_models,
    filter_sessions,
};
use crate::tui::hud::{self, SPINNER_FRAMES};
use crate::tui::markdown::{render_markdown_with_palette, wrap_plain_lines, wrap_plain_lines_with};
use crate::tui::theme::{ThemeId, ThemePalette};
use ratatui::Frame;
use ratatui::layout::{Constraint, Direction, Layout, Margin, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{
    Block, BorderType, Borders, Clear, List, ListItem, Paragraph, Scrollbar, ScrollbarOrientation,
    ScrollbarState,
};
use unicode_width::UnicodeWidthStr;

#[cfg(test)]
pub fn draw(frame: &mut Frame, app: &mut AppState) {
    if let Some(position) = draw_content(frame, app) {
        frame.set_cursor_position(position);
    }
}

pub(super) fn draw_content(frame: &mut Frame, app: &mut AppState) -> Option<(u16, u16)> {
    let area = frame.area();
    let t = app.theme.palette();
    frame.render_widget(
        Block::default().style(Style::default().bg(t.bg).fg(t.text)),
        area,
    );
    let editor = editor_layout(
        &app.input,
        app.cursor_chars,
        area.width.saturating_sub(4).max(1),
    );
    let input_lines = (editor.0.len() + 2)
        .min(10)
        .min((area.height / 3).max(3) as usize) as u16;

    let (status, workspace, metrics) = hud::build_hud_lines(app, area.width);
    let mut hud_lines = vec![status];
    if let Some(workspace) = workspace
        && area.height > 14
    {
        let (rows, _) = wrap_styled_lines_1to1(vec![workspace], area.width.into());
        hud_lines.extend(rows);
    }
    hud_lines.push(metrics);

    let min_transcript = (area.height / 3).max(3);
    // On extremely short terminals, trim wrapped HUD rows first so input and
    // transcript never lose their minimum readable height.
    while hud_lines.len() > 2
        && 1 + min_transcript + input_lines + (hud_lines.len() as u16) > area.height
    {
        hud_lines.remove(1);
    }
    if hud_lines.len() > 1 && 1 + 3 + input_lines + (hud_lines.len() as u16) > area.height {
        hud_lines.pop();
    }

    let extras_budget = area
        .height
        .saturating_sub(1 + min_transcript + input_lines + hud_lines.len() as u16);
    let job_lines = if !app.monitor.show_strip()
        || matches!(app.overlay, Some(Overlay::Jobs))
        || extras_budget == 0
    {
        0
    } else if extras_budget < 3 {
        1
    } else {
        let max_rows = if app.monitor.counts.running > 0 || app.monitor.counts.failed > 0 {
            4
        } else {
            2
        };
        let cap = (extras_budget.saturating_sub(2) as usize).clamp(1, max_rows);
        (app.monitor.len().min(cap) as u16) + 2
    };
    let extras_budget = extras_budget - job_lines;
    let has_subagents = !matches!(app.overlay, Some(Overlay::Subagents))
        && app.subagent_monitor.show_strip(!app.subagents.is_empty());
    let has_plan = app.plan.as_ref().is_some_and(|p| p.has_incomplete());
    let has_queue = !app.follow_up_queue.is_empty();

    let subagent_lines = if !has_subagents || extras_budget == 0 {
        0
    } else if extras_budget < 3 {
        1
    } else {
        let reserve = u16::from(has_queue) * 3 + u16::from(has_plan) * 3;
        let max_box = if extras_budget > reserve + 3 {
            extras_budget - reserve
        } else {
            extras_budget
        };
        let max_rows = (max_box.saturating_sub(2) as usize).clamp(1, 6);
        (app.subagents.len().min(max_rows) as u16) + 2
    };
    let extras_budget = extras_budget.saturating_sub(subagent_lines);

    let queue_lines = if !has_queue || extras_budget == 0 {
        0
    } else {
        let want = (app.follow_up_queue.len().min(3) as u16) + 2;
        if extras_budget < 3 {
            1
        } else if has_plan && extras_budget < want + 4 {
            want.min(extras_budget.saturating_sub(3).max(3)).min(4)
        } else {
            want.min(extras_budget)
        }
    };
    let plan_budget = extras_budget.saturating_sub(queue_lines);
    let plan_lines = match app.plan.as_ref().filter(|p| p.has_incomplete()) {
        Some(plan) if plan_budget >= 3 => {
            let max_rows = (plan_budget.saturating_sub(2) as usize).min(5);
            (plan.steps.len().min(max_rows) as u16) + 2
        }
        _ => 0,
    };
    let widget_budget = plan_budget.saturating_sub(plan_lines);
    let total_widget_rows: usize = app.plugin_widgets.values().map(Vec::len).sum();
    let widget_lines = if total_widget_rows > 0 && widget_budget >= 3 {
        let max_rows = (widget_budget.saturating_sub(2) as usize).min(6);
        (total_widget_rows.min(max_rows) as u16) + 2
    } else {
        0
    };

    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(1),                      // 0: slim top strip
            Constraint::Min(3),                         // 1: transcript + scrollbar
            Constraint::Length(subagent_lines),         // 2: live subagent activity rows
            Constraint::Length(plan_lines),             // 3: active working plan
            Constraint::Length(widget_lines),           // 4: plugin widgets strip
            Constraint::Length(queue_lines),            // 5: live follow-up queue strip
            Constraint::Length(job_lines),              // 6: background jobs strip
            Constraint::Length(input_lines),            // 7: rounded input editor
            Constraint::Length(hud_lines.len() as u16), // 8: HUD
        ])
        .split(area);

    draw_transcript(frame, chunks[1], app);
    app.back_to_bottom_rect = None;
    draw_top_bar(frame, chunks[0], app);
    if subagent_lines > 0 {
        draw_subagents_strip(frame, chunks[2], app, &t);
    }
    if plan_lines > 0
        && let Some(plan) = app.plan.as_ref().filter(|p| p.has_incomplete())
    {
        draw_plan_strip(frame, chunks[3], plan, &t);
    }
    if widget_lines > 0 {
        draw_plugin_widgets_strip(frame, chunks[4], app, &t);
    }
    if queue_lines > 0 {
        draw_queue_strip(frame, chunks[5], app);
    }
    app.monitor.strip(frame, chunks[6], app.spinner_tick, &t);
    let cursor = draw_input(frame, chunks[7], app, editor);
    frame.render_widget(Paragraph::new(hud_lines), chunks[8]);

    // Apply document-space visual selection highlight inside the active viewport.
    if let Some(sel) = app.selection {
        if sel.is_non_empty() {
            match sel.target {
                SelectionTarget::Transcript => {
                    apply_selection_highlight(frame, sel, app.transcript_rect, app.scroll, &t);
                }
                SelectionTarget::Input => {
                    apply_selection_highlight(frame, sel, app.input_rect, app.input_scroll, &t);
                }
            }
        }
    }

    if matches!(app.overlay, Some(Overlay::Jobs)) {
        let inner = overlay::popup_frame(frame, area, " ❯ Background jobs ".into(), &t);
        app.monitor
            .detail(frame, inner, &app.cwd, app.spinner_tick, &t);
    } else if matches!(app.overlay, Some(Overlay::Subagents)) {
        let inner = overlay::popup_frame(frame, area, " ⑂ Subagents ".into(), &t);
        app.subagent_monitor
            .detail(frame, inner, app.spinner_tick, &t);
    } else if matches!(app.overlay, Some(Overlay::Help)) {
        draw_help_overlay(frame, area, &mut app.help_scroll, &t);
    } else if matches!(app.overlay, Some(Overlay::Hotkeys)) {
        draw_hotkeys_overlay(frame, area, &mut app.hotkeys_scroll, &t);
    } else if let Some(Overlay::Pager {
        title,
        lines,
        scroll,
        hscroll,
    }) = &mut app.overlay
    {
        overlay::draw_pager(
            frame,
            area,
            title,
            lines,
            scroll,
            hscroll,
            &mut app.pager_rows,
            &mut app.pager_cols,
            &t,
        );
    } else if let Some(overlay) = &app.overlay {
        draw_overlay(frame, area, app, overlay);
    } else {
        let completions = app.completions();
        if !completions.is_empty() {
            let anchor = if queue_lines > 0 {
                chunks[5]
            } else if job_lines > 0 {
                chunks[6]
            } else {
                chunks[7]
            };
            draw_slash_popup(
                frame,
                anchor,
                chunks[0].bottom(),
                &completions,
                app.slash_selected,
                &t,
            );
        } else if app.is_scrolled_up() {
            draw_back_to_bottom_pill(frame, chunks[1], app);
        }
    }
    cursor
}

fn input_block(title: impl Into<String>, t: &ThemePalette) -> Block<'static> {
    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(t.input_border))
        .style(Style::default().bg(t.bg).fg(t.text));
    let title = title.into();
    if title.is_empty() {
        block
    } else {
        block.title(Span::styled(title, Style::default().fg(t.input_hint)))
    }
}

fn draw_plugin_widgets_strip(frame: &mut Frame, area: Rect, app: &AppState, t: &ThemePalette) {
    if area.is_empty() || app.plugin_widgets.is_empty() {
        return;
    }
    let max_rows = area.height.saturating_sub(2) as usize;
    let inner_w = area.width.saturating_sub(3) as usize;
    let mut rows: Vec<ListItem> = Vec::new();
    for (key, lines) in &app.plugin_widgets {
        let prefix = key.split(':').next().unwrap_or(key);
        for (i, line) in lines.iter().enumerate() {
            if rows.len() >= max_rows {
                break;
            }
            let text = if i == 0 && app.plugin_widgets.len() > 1 {
                format!("[{prefix}] {line}")
            } else {
                line.clone()
            };
            rows.push(ListItem::new(Line::from(Span::styled(
                format!(" {}", clip_text(&text, inner_w)),
                Style::default().fg(t.text_secondary),
            ))));
        }
    }
    let title = if app.plugin_widgets.len() == 1 {
        let key = app
            .plugin_widgets
            .keys()
            .next()
            .map(String::as_str)
            .unwrap_or("plugin");
        format!(" ◆ {key} ")
    } else {
        format!(" ◆ Plugins ({}) ", app.plugin_widgets.len())
    };
    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .title(Span::styled(title, Style::default().fg(t.accent)))
        .border_style(Style::default().fg(t.border))
        .style(Style::default().bg(t.bg).fg(t.text));
    frame.render_widget(List::new(rows).block(block), area);
}

fn draw_subagents_strip(frame: &mut Frame, area: Rect, app: &AppState, t: &ThemePalette) {
    if area.is_empty() || app.subagents.is_empty() {
        return;
    }
    let total = app.subagents.len();
    let running = app
        .subagents
        .iter()
        .filter(|s| s.status == SubagentStatus::Running)
        .count();
    let queued = app
        .subagents
        .iter()
        .filter(|s| s.status == SubagentStatus::Queued)
        .count();
    let done = total.saturating_sub(running + queued);
    let spin = SPINNER_FRAMES[app.spinner_tick % SPINNER_FRAMES.len()];

    let inner_rows = area.height.saturating_sub(2) as usize;
    if inner_rows == 0 {
        let mut parts = Vec::new();
        for row in app
            .subagents
            .iter()
            .filter(|s| s.status.is_active())
            .take(2)
        {
            let icon = if row.status == SubagentStatus::Running {
                spin
            } else {
                "◷"
            };
            parts.push(format!("{icon} {} {}", row.name, row.action));
        }
        let hint = app.subagent_monitor.strip_hint();
        let summary = if parts.is_empty() {
            format!("⑂ Subagents ({done}/{total} done) · {hint}")
        } else {
            format!(
                "⑂ Subagents ({running}/{total}) · {hint}: {}",
                parts.join(" · ")
            )
        };
        let clipped = clip_text(&summary, area.width.saturating_sub(2) as usize);
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(
                format!(" {clipped}"),
                Style::default().fg(t.accent),
            ))),
            area,
        );
        return;
    }

    // Keep creation order when all rows fit; when truncated, prioritize Running -> Queued -> Done.
    let visible: Vec<&SubagentRow> = if total <= inner_rows {
        app.subagents.iter().collect()
    } else {
        let mut picked = Vec::with_capacity(inner_rows);
        for pred in [
            (|s: &&SubagentRow| s.status == SubagentStatus::Running) as fn(&&SubagentRow) -> bool,
            |s: &&SubagentRow| s.status == SubagentStatus::Queued,
            |s: &&SubagentRow| !s.status.is_active(),
        ] {
            for row in app.subagents.iter().filter(pred) {
                if picked.len() >= inner_rows {
                    break;
                }
                picked.push(row);
            }
        }
        picked
    };
    let hidden = total.saturating_sub(visible.len());
    let status_part = if running > 0 && queued > 0 {
        format!("{running} running · {queued} queued · {done}/{total} done")
    } else if running > 0 {
        format!("{running}/{total} running")
    } else if queued > 0 {
        format!("{queued}/{total} queued")
    } else {
        format!("{done}/{total} done")
    };
    let hint = app.subagent_monitor.strip_hint();
    let title = if hidden > 0 {
        format!(" ⑂ Subagents ({status_part} · +{hidden} more) · {hint} ")
    } else {
        format!(" ⑂ Subagents ({status_part}) · {hint} ")
    };

    let inner_w = area.width.saturating_sub(2) as usize;
    let show_mode = inner_w >= 64;
    let show_meta = inner_w >= 46;
    let name_col = visible
        .iter()
        .map(|s| s.name.width())
        .max()
        .unwrap_or(4)
        .clamp(4, if inner_w < 50 { 12 } else { 18 });

    let items: Vec<ListItem> = visible
        .into_iter()
        .map(|row| {
            let is_tool_action = row.status == SubagentStatus::Running
                && !row.action.starts_with("thinking")
                && !row.action.starts_with("starting")
                && !row.action.starts_with("writing");
            let (icon, icon_color, name_style, action_style) = match row.status {
                SubagentStatus::Running => (
                    spin,
                    if is_tool_action { t.warning } else { t.accent },
                    Style::default()
                        .fg(t.text_bright)
                        .add_modifier(Modifier::BOLD),
                    Style::default().fg(t.text),
                ),
                SubagentStatus::Queued => (
                    "◷",
                    t.muted,
                    Style::default().fg(t.text_secondary),
                    Style::default().fg(t.muted),
                ),
                SubagentStatus::Completed => (
                    "✓",
                    t.success,
                    Style::default().fg(t.text_secondary),
                    Style::default().fg(t.muted),
                ),
                SubagentStatus::Failed => (
                    "✗",
                    t.error,
                    Style::default().fg(t.error),
                    Style::default().fg(t.error),
                ),
                SubagentStatus::Cancelled | SubagentStatus::Skipped => (
                    "⊘",
                    t.muted,
                    Style::default().fg(t.muted),
                    Style::default().fg(t.muted),
                ),
            };

            let name_clipped = clip_text(&row.name, name_col);
            let name_pad = " ".repeat(name_col.saturating_sub(name_clipped.width()));

            let meta = if !show_meta {
                String::new()
            } else if row.status == SubagentStatus::Queued {
                "queued".to_owned()
            } else {
                let elapsed_ms = row
                    .elapsed_ms
                    .unwrap_or_else(|| row.started_at.elapsed().as_millis() as u64);
                let dur = crate::tui::text::turn_duration(elapsed_ms);
                if row.tool_calls == 0 {
                    dur
                } else if row.tool_calls == 1 {
                    format!("1 call · {dur}")
                } else {
                    format!("{} calls · {dur}", row.tool_calls)
                }
            };

            // Layout: " " + icon(1) + " " + name(name_col) + "  " + [mode(7) + "  "] + action + ["  " + meta] + " "
            let mode_w = if show_mode { 9 } else { 0 };
            let meta_w = if meta.is_empty() { 0 } else { meta.width() + 2 };
            let fixed_w = 1 + icon.width() + 1 + name_col + 2 + mode_w + meta_w + 1;
            let action_room = inner_w.saturating_sub(fixed_w);
            let action_clean = crate::tui::text::one_line(&row.action);
            let action_clipped = clip_text(&action_clean, action_room);
            let action_pad = if meta.is_empty() {
                String::new()
            } else {
                " ".repeat(action_room.saturating_sub(action_clipped.width()))
            };

            let mut spans = vec![
                Span::raw(" "),
                Span::styled(icon.to_owned(), Style::default().fg(icon_color)),
                Span::raw(" "),
                Span::styled(format!("{name_clipped}{name_pad}"), name_style),
                Span::raw("  "),
            ];
            if show_mode {
                let mode_tag = clip_text(&row.mode, 7);
                let mode_pad = " ".repeat(7usize.saturating_sub(mode_tag.width()));
                spans.push(Span::styled(
                    format!("{mode_tag}{mode_pad}  "),
                    Style::default().fg(t.muted),
                ));
            }
            spans.push(Span::styled(action_clipped, action_style));
            if !meta.is_empty() {
                spans.push(Span::raw(format!("{action_pad}  ")));
                spans.push(Span::styled(meta, Style::default().fg(t.muted)));
            }
            ListItem::new(Line::from(spans))
        })
        .collect();

    let list = List::new(items).block(input_block(title, t));
    frame.render_widget(list, area);
}

fn draw_plan_strip(frame: &mut Frame, area: Rect, plan: &PlanState, t: &ThemePalette) {
    let inner_rows = area.height.saturating_sub(2) as usize;
    if inner_rows == 0 {
        return;
    }
    let total = plan.steps.len();
    let done = plan.completed_count();
    let focus = plan
        .steps
        .iter()
        .position(|s| s.status == PlanStatus::InProgress)
        .or_else(|| {
            plan.steps
                .iter()
                .position(|s| s.status == PlanStatus::Pending)
        })
        .unwrap_or(0);
    let start = if total <= inner_rows {
        0
    } else {
        focus.saturating_sub(inner_rows / 2).min(total - inner_rows)
    };
    let end = (start + inner_rows).min(total);
    let hidden = total.saturating_sub(end - start);
    let title = if hidden > 0 {
        format!(" Plan ({done}/{total} completed · +{hidden} more) ")
    } else {
        format!(" Plan ({done}/{total} completed) ")
    };
    let max_text = area.width.saturating_sub(9) as usize;
    let items: Vec<ListItem> = plan.steps[start..end]
        .iter()
        .map(|step| {
            let (icon_style, text_style) = match step.status {
                PlanStatus::Completed => {
                    (Style::default().fg(t.success), Style::default().fg(t.muted))
                }
                PlanStatus::InProgress => (
                    Style::default().fg(t.warning).add_modifier(Modifier::BOLD),
                    Style::default().fg(t.text_bright),
                ),
                PlanStatus::Pending => (
                    Style::default().fg(t.muted),
                    Style::default().fg(t.text_secondary),
                ),
            };
            let label = crate::tui::text::one_line(&format!("{}: {}", step.id, step.goal));
            ListItem::new(Line::from(vec![
                Span::raw(" "),
                Span::styled(step.status.icon(), icon_style),
                Span::raw(" "),
                Span::styled(clip_text(&label, max_text), text_style),
            ]))
        })
        .collect();
    let list = List::new(items).block(input_block(title, t));
    frame.render_widget(list, area);
}

fn draw_queue_strip(frame: &mut Frame, area: Rect, app: &AppState) {
    let t = app.theme.palette();
    let count = app.follow_up_queue.len();
    let title = if app.compacting {
        if area.width < 66 {
            format!(" Queue ({count}) · after compact · Alt+Up edit ")
        } else {
            format!(" Queue ({count}) · after compact · Alt+Up edit · Alt+X clear ")
        }
    } else if app.queue_paused {
        format!(" Queue ({count}) · paused · Alt+M send · Alt+Up edit ")
    } else if area.width < 66 {
        format!(" Queue ({count}) · Alt+M send · Alt+Up edit ")
    } else {
        format!(" Queue ({count}) · Alt+M send now · Alt+Up edit · Alt+X clear ")
    };
    let inner_rows = area.height.saturating_sub(2) as usize;
    if inner_rows == 0 {
        let summary = clip_text(title.trim(), area.width.saturating_sub(2) as usize);
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(
                format!(" {summary}"),
                Style::default().fg(t.input_hint),
            ))),
            area,
        );
        return;
    }
    let items: Vec<ListItem> = app
        .follow_up_queue
        .iter()
        .take(inner_rows.min(3))
        .enumerate()
        .map(|(i, msg)| {
            let preview = clip_text(
                &crate::tui::text::one_line(msg),
                area.width.saturating_sub(7) as usize,
            );
            ListItem::new(Line::from(vec![
                Span::styled(format!(" {}. ", i + 1), Style::default().fg(t.input_hint)),
                Span::styled(preview, Style::default().fg(t.text_secondary)),
            ]))
        })
        .collect();
    let list = List::new(items).block(input_block(title, &t));
    frame.render_widget(list, area);
}

fn draw_top_bar(frame: &mut Frame, area: Rect, app: &AppState) {
    let t = app.theme.palette();
    let mut left: Vec<Span<'static>> = Vec::new();
    let mut badges: Vec<Span<'static>> = Vec::new();
    if app.show_thinking {
        badges.push(Span::styled("  [think:on]", Style::default().fg(t.warning)));
    }
    if app.show_tool_details {
        badges.push(Span::styled(
            "  [tools:full]",
            Style::default().fg(t.accent),
        ));
    }
    let badges_w: usize = badges.iter().map(|s| s.content.width()).sum();

    let toast_right = app.active_copied_toast().map(|toast| {
        if toast.starts_with("Copy failed") {
            (
                format!(" ✗ {toast} "),
                Style::default()
                    .fg(t.error)
                    .bg(t.overlay_bg)
                    .add_modifier(Modifier::BOLD),
            )
        } else {
            (
                format!(" ✓ {toast} "),
                Style::default()
                    .fg(t.toast_fg)
                    .bg(t.toast_bg)
                    .add_modifier(Modifier::BOLD),
            )
        }
    });

    let (right_text, right_style, reserve_right) = if let Some(toast) = toast_right {
        (toast.0, toast.1, true)
    } else if app.last_request.is_empty() && !app.auto_scroll && app.max_scroll > 0 {
        let pct = ((app.scroll as f64) / (app.max_scroll as f64) * 100.0).round() as u16;
        (
            format!("↑ {pct}% · End to bottom "),
            Style::default()
                .fg(t.scroll_badge_fg)
                .bg(t.scroll_badge_bg)
                .add_modifier(Modifier::BOLD),
            false,
        )
    } else if let Some(started) = app.turn_started_at {
        let spin = SPINNER_FRAMES[app.spinner_tick % SPINNER_FRAMES.len()];
        let elapsed = crate::tui::text::turn_duration(started.elapsed().as_millis() as u64);
        (
            format!("{spin} {elapsed} "),
            Style::default().fg(t.accent).add_modifier(Modifier::BOLD),
            true,
        )
    } else if let Some(elapsed_ms) = app.last_turn_elapsed_ms {
        let elapsed = crate::tui::text::turn_duration(elapsed_ms);
        (
            format!(" {elapsed} "),
            Style::default().fg(t.text_secondary),
            true,
        )
    } else {
        (
            " / commands · /hotkeys ".to_string(),
            Style::default().fg(t.muted),
            false,
        )
    };

    let width = usize::from(area.width);
    if !app.last_request.is_empty() {
        // Allocate timestamp + request before scroll-dependent indicators so scrolling never shifts them.
        if let Some(ts) = app.format_last_request_time(width < 30) {
            left.push(Span::styled(
                format!(" {ts} "),
                Style::default().fg(t.muted),
            ));
        } else {
            left.push(Span::raw(" "));
        }
        let prefix_w: usize = left.iter().map(|s| s.content.width()).sum();
        let right_reserve = if reserve_right {
            right_text.width() + 2
        } else {
            0
        };
        let room = width.saturating_sub(prefix_w + badges_w + right_reserve + 1);
        if room > 0 {
            left.push(Span::styled(
                clip_text(&app.last_request, room),
                Style::default().fg(t.text_secondary),
            ));
        }
    }
    left.extend(badges);

    let left_w: usize = left.iter().map(|s| s.content.width()).sum();
    let right_w = right_text.width();
    let avail = area.width as usize;
    if !right_text.is_empty() && avail > left_w + right_w + 1 {
        let gap = avail - left_w - right_w;
        left.push(Span::raw(" ".repeat(gap)));
        left.push(Span::styled(right_text, right_style));
    }

    frame.render_widget(Paragraph::new(Line::from(left)), area);
}

pub(crate) fn clip_text(text: &str, width: usize) -> String {
    if text.width() <= width {
        return text.to_string();
    }
    if width == 0 {
        return String::new();
    }
    let mut remaining = width - 1;
    let mut result = String::new();
    for ch in text.chars() {
        let w = unicode_width::UnicodeWidthChar::width(ch).unwrap_or(0);
        if w > remaining {
            break;
        }
        result.push(ch);
        remaining -= w;
    }
    result.push('…');
    result
}

/// Muted style that still dims cleanly on the `System` theme where `t.muted` is `Color::Reset`.
pub(super) fn muted_dir_style(t: &ThemePalette) -> Style {
    let style = Style::default().fg(t.muted);
    if t.muted == ratatui::style::Color::Reset {
        style.add_modifier(Modifier::DIM)
    } else {
        style
    }
}

/// Shorten a file path from the left so the basename (and nearest parent dirs) remain visible.
pub(crate) fn clip_path(path: &str, width: usize) -> String {
    if path.width() <= width {
        return path.to_string();
    }
    if width == 0 {
        return String::new();
    }
    if width == 1 {
        return "…".into();
    }
    let budget = width - 1;
    let mut kept_w = 0usize;
    let mut start_byte = path.len();
    for (idx, ch) in path.char_indices().rev() {
        let w = unicode_width::UnicodeWidthChar::width(ch).unwrap_or(0);
        if kept_w + w > budget {
            break;
        }
        kept_w += w;
        start_byte = idx;
    }
    let mut tail = &path[start_byte..];
    // Prefer starting cleanly on a directory separator when the basename still fits.
    if !tail.starts_with('/')
        && !tail.starts_with('\\')
        && let Some(sep) = tail.find(['/', '\\'])
        && sep + 1 < tail.len()
    {
        tail = &tail[sep..];
    }
    format!("…{tail}")
}

/// Render a file path with a subdued directory prefix and a clear basename.
pub(super) fn styled_path_spans(
    path: &str,
    max_width: usize,
    dir_style: Style,
    file_style: Style,
) -> Vec<Span<'static>> {
    let shown = clip_path(path, max_width);
    if shown.is_empty() {
        return Vec::new();
    }
    let search_end = shown.trim_end_matches(['/', '\\']).len();
    if let Some(sep) = shown[..search_end].rfind(['/', '\\']) {
        vec![
            Span::styled(shown[..=sep].to_owned(), dir_style),
            Span::styled(shown[sep + 1..].to_owned(), file_style),
        ]
    } else {
        vec![Span::styled(shown, file_style)]
    }
}

/// Lightly highlight `@path` file references (e.g. `@src/main.rs`, `@Cargo.toml`) without
/// touching email addresses (`a@b.com`) or plain handles (`@user`).
pub(super) fn style_at_mentions(text: &str, base: Style, mention: Style) -> Vec<Span<'static>> {
    let mut spans = Vec::new();
    let mut plain_start = 0usize;
    let mut i = 0usize;
    let bytes = text.as_bytes();

    while i < bytes.len() {
        if bytes[i] == b'@' {
            let prev_ch = text[..i].chars().next_back();
            let valid_boundary = prev_ch
                .is_none_or(|c| !c.is_ascii_alphanumeric() && !matches!(c, '.' | '_' | '-' | '/'));
            if valid_boundary {
                let mut end = i + 1;
                while end < text.len() {
                    let ch = text[end..].chars().next().unwrap();
                    if ch.is_whitespace()
                        || matches!(
                            ch,
                            '，' | '。'
                                | '、'
                                | '；'
                                | '：'
                                | '（'
                                | '）'
                                | '【'
                                | '】'
                                | '《'
                                | '》'
                                | '！'
                                | '？'
                                | '「'
                                | '」'
                                | '『'
                                | '』'
                        )
                    {
                        break;
                    }
                    end += ch.len_utf8();
                }
                let mut token_end = end;
                while token_end > i + 1 {
                    let ch = text[..token_end].chars().next_back().unwrap();
                    if matches!(
                        ch,
                        ',' | ';'
                            | ':'
                            | ')'
                            | ']'
                            | '}'
                            | '!'
                            | '?'
                            | '，'
                            | '。'
                            | '、'
                            | '；'
                            | '：'
                            | '）'
                            | '】'
                            | '》'
                            | '！'
                            | '？'
                    ) {
                        token_end -= ch.len_utf8();
                    } else {
                        break;
                    }
                }
                let body = &text[i + 1..token_end];
                let looks_like_path = !body.is_empty()
                    && (body.contains('/') || body.contains('\\') || body.contains('.'))
                    && body.chars().any(|c| c.is_alphanumeric());
                if looks_like_path {
                    if plain_start < i {
                        spans.push(Span::styled(text[plain_start..i].to_owned(), base));
                    }
                    spans.push(Span::styled(text[i..token_end].to_owned(), mention));
                    plain_start = token_end;
                    i = token_end;
                    continue;
                }
            }
        }
        let ch = text[i..].chars().next().unwrap();
        i += ch.len_utf8();
    }

    if plain_start < text.len() {
        spans.push(Span::styled(text[plain_start..].to_owned(), base));
    }
    if spans.is_empty() {
        spans.push(Span::styled(String::new(), base));
    }
    spans
}

/// Use the same display rows for painting, selection, and the hardware cursor.
fn editor_layout(input: &str, cursor: usize, width: u16) -> (Vec<EditorRow>, (usize, u16)) {
    let width = width.max(1);
    let mut rows = vec![EditorRow {
        text: String::new(),
        has_newline: false,
    }];
    let mut col = 0u16;
    let mut position = (0, 0);
    for (index, ch) in input.chars().enumerate() {
        let display = if ch == '\t' { '⇥' } else { ch };
        let w = unicode_width::UnicodeWidthChar::width(display).unwrap_or(0) as u16;
        if ch != '\n' && col > 0 && col.saturating_add(w) > width {
            rows.push(EditorRow {
                text: String::new(),
                has_newline: false,
            });
            col = 0;
        }
        if index == cursor {
            position = (rows.len() - 1, col.min(width - 1));
        }
        if ch == '\n' {
            rows.last_mut().unwrap().has_newline = true;
            rows.push(EditorRow {
                text: String::new(),
                has_newline: false,
            });
            col = 0;
        } else {
            rows.last_mut().unwrap().text.push(ch);
            col += w;
        }
    }
    if cursor >= input.chars().count() {
        if col >= width {
            rows.push(EditorRow {
                text: String::new(),
                has_newline: false,
            });
            col = 0;
        }
        position = (rows.len() - 1, col);
    }
    (rows, position)
}

fn draw_input(
    frame: &mut Frame,
    area: Rect,
    app: &mut AppState,
    editor: (Vec<EditorRow>, (usize, u16)),
) -> Option<(u16, u16)> {
    let t = app.theme.palette();
    let block = input_block("", &t);
    let inner = block.inner(area).inner(Margin {
        horizontal: 1,
        vertical: 0,
    });
    let (rows, (row, col)) = editor;
    let offset = row.saturating_sub(inner.height.saturating_sub(1) as usize);
    app.input_rect = inner;
    app.input_scroll = offset;
    app.input_rows = rows;
    frame.render_widget(block, area);
    // Keep the editable cursor row blank when empty so terminal IME composition
    // (which renders inline before sending bytes to the PTY) never collides
    // with placeholder text.
    if !app.input.is_empty() {
        let visible: Vec<Line> = app
            .input_rows
            .iter()
            .skip(offset)
            .take(inner.height as usize)
            .map(|row| {
                let rendered = if row.text.contains('\t') {
                    row.text.replace('\t', "⇥")
                } else {
                    row.text.clone()
                };
                Line::from(style_at_mentions(
                    &rendered,
                    Style::default().fg(t.text),
                    Style::default().fg(t.info),
                ))
            })
            .collect();
        frame.render_widget(Paragraph::new(visible), inner);
    }
    if app.overlay.is_none() && inner.width > 0 && inner.height > 0 {
        Some((
            inner.x + col.min(inner.width - 1),
            inner.y + (row - offset) as u16,
        ))
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn input_and_queue_hints_stay_muted_without_dimming_messages() {
        use crate::provider::types::ProviderKind;
        use ratatui::{Terminal, backend::TestBackend};

        for theme in ThemeId::ALL {
            let p = theme.palette();
            let mut app = AppState::new(
                ".".into(),
                ProviderKind::Codex,
                "test".into(),
                "gap: auto".into(),
            );
            app.theme = theme;
            let mut terminal = Terminal::new(TestBackend::new(64, 6)).unwrap();
            for (busy, paused, input) in [
                (false, false, ""),
                (true, false, ""),
                (false, true, "draft"),
            ] {
                app.busy = busy;
                app.queue_paused = paused;
                app.set_input(input.into());
                app.follow_up_queue = ["queued".to_string()].into();
                terminal
                    .draw(|frame| {
                        draw_queue_strip(frame, Rect::new(0, 0, 64, 3), &app);
                        draw_input(
                            frame,
                            Rect::new(0, 3, 64, 3),
                            &mut app,
                            editor_layout(input, 0, 60),
                        );
                    })
                    .unwrap();
                let buf = terminal.backend().buffer();
                for pos in [(3, 0), (2, 1)] {
                    assert_eq!(buf[pos].fg, p.input_hint);
                    assert!(buf[pos].modifier.is_empty());
                }
                assert_eq!(buf[(0, 3)].fg, p.input_border);
                assert_eq!(buf[(3, 3)].symbol(), "─");
                assert_eq!(buf[(3, 3)].fg, p.input_border);
                assert_eq!(buf[(5, 1)].symbol(), "q");
                assert_eq!(buf[(5, 1)].fg, p.text_secondary);
                if input.is_empty() {
                    let row: String = (2..62).map(|x| buf[(x, 4)].symbol()).collect();
                    assert!(
                        row.trim().is_empty(),
                        "empty input row must stay blank for IME: {row:?}"
                    );
                } else {
                    assert_eq!(buf[(2, 4)].symbol(), "d");
                    assert_eq!(buf[(2, 4)].fg, p.text);
                }
            }
        }
    }

    #[test]
    fn every_view_draws_at_every_size_and_cached_rows_match_fresh_ones() {
        use crate::provider::types::ProviderKind;
        use ratatui::{Terminal, backend::TestBackend};
        let mut app = AppState::new(
            ".".into(),
            ProviderKind::Codex,
            "m".into(),
            "gap: auto".into(),
        );
        app.follow_up_queue = ["排队".to_string()].into();
        app.set_input("宽字符 input\nsecond".into());
        let tool = |done| UiBlock::Tool {
            id: "1".into(),
            name: "bash".into(),
            args: serde_json::json!({"command": "echo 一\necho 二"}),
            output: "行\t1\n".repeat(30),
            done,
            is_error: false,
            started_at: None,
            elapsed_ms: Some(1),
        };
        let mut overlays = vec![None, Some(Overlay::Hotkeys)];
        overlays.push(Some(Overlay::Pager {
            title: "t".into(),
            lines: vec!["+宽".into(); 50],
            scroll: 99,
            hscroll: 0,
        }));
        overlays.push(Some(Overlay::List(ListPicker {
            kind: ListKind::Restore,
            entries: vec![
                crate::tui::app::ListEntry {
                    label: "长".repeat(80),
                    detail: "d".into(),
                    value: String::new()
                };
                40
            ],
            selected: 39,
            filter: String::new(),
        })));
        for step in 0..4 {
            match step {
                0 => app.blocks.push(UiBlock::User("你好\nhi".into())),
                1 => app.blocks.push(tool(false)),
                2 => app.blocks[1] = tool(true),
                _ => app.blocks.push(UiBlock::Assistant {
                    text: "| 表 | b |\n|--|--|\n| 1 | 2 |".into(),
                    thinking: "想".into(),
                }),
            }
            for overlay in &overlays {
                app.overlay = overlay.clone();
                for (w, h) in [(1, 1), (3, 2), (12, 4), (22, 7), (40, 12), (120, 40)] {
                    Terminal::new(TestBackend::new(w, h))
                        .unwrap()
                        .draw(|f| draw(f, &mut app))
                        .unwrap();
                }
            }
            let cached = app.transcript_visual_lines.clone();
            app.transcript = Default::default();
            app.transcript_visual_lines.clear();
            Terminal::new(TestBackend::new(120, 40))
                .unwrap()
                .draw(|f| draw(f, &mut app))
                .unwrap();
            assert_eq!(cached, app.transcript_visual_lines);
        }
    }

    #[test]
    fn top_bar_pins_last_request_across_scroll_and_preserves_copy_toast() {
        use crate::provider::types::ProviderKind;
        use ratatui::{Terminal, backend::TestBackend};
        use std::time::{Duration, Instant};

        let mut app = AppState::new(
            "/home/user/projects/gap-harness".into(),
            ProviderKind::Codex,
            "gpt-6.2-sol".into(),
            "gap: auto".into(),
        );
        app.set_last_request(
            "第一行请求\n第二行补充说明，用来验证顶部栏固定显示并且不会随着页面滚动而改变内容",
        );
        app.blocks.push(UiBlock::User("first".into()));
        app.blocks.push(UiBlock::Assistant {
            text: "line\n".repeat(60),
            thinking: String::new(),
        });

        let mut terminal = Terminal::new(TestBackend::new(80, 16)).unwrap();
        let top_row = |term: &Terminal<TestBackend>| -> String {
            let buf = term.backend().buffer();
            let mut out = String::new();
            let mut x = 0;
            while x < buf.area.width {
                let sym = buf[(x, 0)].symbol();
                out.push_str(sym);
                x += sym.width().max(1) as u16;
            }
            out
        };

        terminal.draw(|frame| draw(frame, &mut app)).unwrap();
        let bottom_top = top_row(&terminal);
        assert!(!bottom_top.contains("gap-harness"));
        let ts = app.format_last_request_time(false).unwrap();
        assert!(bottom_top.contains(&ts));
        assert!(bottom_top.contains("第一行请求 第二行补充说明"));

        app.auto_scroll = false;
        app.scroll = 5;
        terminal.draw(|frame| draw(frame, &mut app)).unwrap();
        let scrolled_top = top_row(&terminal);
        assert_eq!(scrolled_top, bottom_top);

        app.copied_toast = Some((
            "Copied 12 chars".into(),
            Instant::now() + Duration::from_secs(2),
        ));
        terminal.draw(|frame| draw(frame, &mut app)).unwrap();
        let toast_top = top_row(&terminal);
        assert!(toast_top.contains("✓ Copied 12 chars"));
        assert!(toast_top.contains("第一行请求"));
    }

    #[test]
    fn top_bar_retains_last_turn_duration_with_adaptive_units() {
        use crate::provider::types::ProviderKind;
        use ratatui::{Terminal, backend::TestBackend};

        let mut app = AppState::new(
            "/home/user/projects/gap-harness".into(),
            ProviderKind::Codex,
            "gpt-6.2-sol".into(),
            "gap: auto".into(),
        );
        app.set_last_request(
            "一个很长的用户请求文本用来确保右上角的耗时不会被长请求挤掉并且保持可见",
        );

        let mut terminal = Terminal::new(TestBackend::new(80, 12)).unwrap();
        let top_row = |term: &Terminal<TestBackend>| -> String {
            let buf = term.backend().buffer();
            let mut out = String::new();
            let mut x = 0;
            while x < buf.area.width {
                let sym = buf[(x, 0)].symbol();
                out.push_str(sym);
                x += sym.width().max(1) as u16;
            }
            out
        };

        for (ms, expected) in [
            (12_400, "12.4s"),
            (125_000, "2m 05s"),
            (3_720_000, "1h 02m"),
            (97_200_000, "1d 03h"),
        ] {
            app.last_turn_elapsed_ms = Some(ms);
            terminal.draw(|frame| draw(frame, &mut app)).unwrap();
            let row = top_row(&terminal);
            assert!(row.contains(expected), "expected {expected} in {row:?}");
            assert!(
                !row.contains("/ commands"),
                "unexpected fallback in {row:?}"
            );
        }
    }

    #[test]
    fn editor_wraps_wide_text_and_preserves_trailing_newlines() {
        let (rows, cursor) = editor_layout("abc中\n下一行\n", 10, 4);
        let texts: Vec<&str> = rows.iter().map(|r| r.text.as_str()).collect();
        let breaks: Vec<bool> = rows.iter().map(|r| r.has_newline).collect();
        assert_eq!(texts, ["abc", "中", "下一", "行", ""]);
        assert_eq!(breaks, [false, true, false, true, false]);
        assert_eq!(cursor, (4, 0));
        let (rows, cursor) = editor_layout("你好ab", 4, 6);
        let texts: Vec<&str> = rows.iter().map(|r| r.text.as_str()).collect();
        assert_eq!(texts, ["你好ab", ""]);
        assert_eq!(cursor, (1, 0));
    }

    #[test]
    fn long_editor_cursor_is_visible_in_small_terminal() {
        use crate::provider::types::ProviderKind;
        use ratatui::{Terminal, backend::TestBackend};
        let mut app = AppState::new(
            ".".into(),
            ProviderKind::CodeBuddy,
            "test".into(),
            "gap: auto".into(),
        );
        app.set_input("第一行\n".repeat(20) + "最后一行");
        let mut terminal = Terminal::new(TestBackend::new(52, 18)).unwrap();
        terminal.draw(|frame| draw(frame, &mut app)).unwrap();
        let buf = terminal.backend().buffer();
        let text: String = buf.content().iter().map(|cell| cell.symbol()).collect();
        assert!(text.contains("最 后 一 行") || text.contains("最后一行"));
        let pos = terminal.get_cursor_position().unwrap();
        assert!(pos.y < 16 && pos.y > 8);
    }

    #[test]
    fn theme_picker_renders_all_four_themes_and_paints_theme_canvas() {
        use crate::provider::types::ProviderKind;
        use ratatui::{Terminal, backend::TestBackend};

        for theme in ThemeId::ALL {
            let mut app = AppState::new(
                "/tmp".into(),
                ProviderKind::Codex,
                "gpt-6.2-sol".into(),
                "gap: auto".into(),
            );
            app.theme = theme;
            app.overlay = Some(Overlay::ThemePicker {
                selected: theme.index(),
                original: ThemeId::TokyoNight,
            });
            let mut terminal = Terminal::new(TestBackend::new(80, 20)).unwrap();
            terminal.draw(|frame| draw(frame, &mut app)).unwrap();
            let buf = terminal.backend().buffer();
            assert_eq!(buf[(0, 0)].bg, theme.palette().bg);
            let p = theme.palette();
            let cursor = buf
                .content()
                .iter()
                .find(|cell| cell.symbol() == "▸" && cell.bg == p.active_bg)
                .expect("picker marks focus with a glyph as well as a colored row");
            assert_eq!(cursor.fg, p.active_fg);
            let text: String = buf.content().iter().map(|cell| cell.symbol()).collect();
            for candidate in ThemeId::ALL {
                assert!(
                    text.contains(candidate.name()),
                    "missing {}",
                    candidate.name()
                );
            }
        }
    }

    #[test]
    fn plan_widget_shows_incomplete_plan_and_hides_when_completed() {
        use crate::agent::plan::{PlanState, PlanStatus, PlanStep};
        use crate::provider::types::ProviderKind;
        use ratatui::{Terminal, backend::TestBackend};

        let mut app = AppState::new(
            "/tmp".into(),
            ProviderKind::CodeBuddy,
            "hy4flash-free".into(),
            "gap: auto".into(),
        );
        app.plan = Some(PlanState {
            tool_call_id: "tc1".into(),
            steps: vec![
                PlanStep {
                    id: "s1".into(),
                    goal: "Inspect code".into(),
                    status: PlanStatus::Completed,
                },
                PlanStep {
                    id: "s2".into(),
                    goal: "Port update_plan".into(),
                    status: PlanStatus::InProgress,
                },
                PlanStep {
                    id: "s3".into(),
                    goal: "Run tests".into(),
                    status: PlanStatus::Pending,
                },
            ],
            progress: None,
        });
        let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
        terminal.draw(|frame| draw(frame, &mut app)).unwrap();
        let text: String = terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|c| c.symbol())
            .collect();
        assert!(text.contains("Plan (1/3 completed)"), "{text}");
        assert!(text.contains("[/] s2: Port update_plan"), "{text}");

        // Completing every step hides the widget automatically.
        for step in &mut app.plan.as_mut().unwrap().steps {
            step.status = PlanStatus::Completed;
        }
        terminal.draw(|frame| draw(frame, &mut app)).unwrap();
        let text: String = terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|c| c.symbol())
            .collect();
        assert!(!text.contains("Plan (3/3 completed)"), "{text}");
    }

    #[test]
    fn path_clipping_and_at_mention_styling_follow_codex_claude_conventions() {
        // Left-ellipsis preserves basename and aligns on directory separator when possible.
        assert_eq!(clip_path("src/tui/render.rs", 20), "src/tui/render.rs");
        let clipped = clip_path("src/agent/subagent/runner_dispatch.rs", 24);
        assert!(clipped.starts_with('…'), "{clipped}");
        assert!(clipped.ends_with("runner_dispatch.rs"), "{clipped}");
        assert!(clipped.width() <= 24, "{clipped}");

        let p = ThemeId::TokyoNight.palette();
        let spans = styled_path_spans(
            "src/tui/render.rs",
            40,
            muted_dir_style(&p),
            Style::default().fg(p.text_bright),
        );
        assert_eq!(spans.len(), 2);
        assert_eq!(spans[0].content, "src/tui/");
        assert_eq!(spans[0].style.fg, Some(p.muted));
        assert_eq!(spans[1].content, "render.rs");
        assert_eq!(spans[1].style.fg, Some(p.text_bright));

        // `@path` mentions are highlighted while emails & plain handles stay untouched.
        let base = Style::default().fg(p.text);
        let mention = Style::default().fg(p.info);
        let spans = style_at_mentions(
            "帮我看看@src/tui/render.rs，顺便问 @alice 和 foo@bar.com",
            base,
            mention,
        );
        let highlighted: Vec<&str> = spans
            .iter()
            .filter(|s| s.style == mention)
            .map(|s| s.content.as_ref())
            .collect();
        assert_eq!(highlighted, vec!["@src/tui/render.rs"]);

        // Markdown inline code has no background pill block.
        for theme in ThemeId::ALL {
            let pal = theme.palette();
            let lines =
                render_markdown_with_palette("查看 `src/tui/render.rs` 即可", 80, false, &pal);
            let code_span = lines
                .iter()
                .flat_map(|(l, _)| l.spans.iter())
                .find(|s| s.content == "src/tui/render.rs")
                .expect("inline code span");
            assert_eq!(code_span.style.fg, Some(pal.md_code_fg));
            assert_eq!(
                code_span.style.bg, None,
                "inline code must not paint a bg pill"
            );
        }
    }
}
