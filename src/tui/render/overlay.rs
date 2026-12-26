//! Popups: command completion, pickers and the key reference.
use super::*;

pub(super) fn draw_slash_popup(
    frame: &mut Frame,
    input_area: Rect,
    min_y: u16,
    completions: &[CompletionItem],
    selected: usize,
    t: &ThemePalette,
) {
    let available_h = input_area.y.saturating_sub(min_y);
    if available_h < 3 || input_area.width < 20 {
        return;
    }

    let max_visible = (available_h.saturating_sub(2) as usize).clamp(1, 10);
    let visible_count = completions.len().min(max_visible);
    let sel = selected.min(completions.len().saturating_sub(1));
    let start = if sel >= visible_count {
        sel + 1 - visible_count
    } else {
        0
    };
    let end = (start + visible_count).min(completions.len());

    let popup_h = (visible_count as u16) + 2;
    let popup_y = input_area.y.saturating_sub(popup_h).max(min_y);
    let popup = Rect::new(input_area.x, popup_y, input_area.width, popup_h);

    frame.render_widget(Clear, popup);

    let is_files = matches!(completions.first(), Some(c) if c.replaces_from.is_some());
    let kind = if is_files {
        "Files"
    } else if matches!(completions.first(), Some(c) if c.is_argument) {
        "Arguments"
    } else {
        "Commands"
    };
    let title = if completions.len() > visible_count {
        format!(
            " {} ({}/{}) · ↑/↓ · Tab · Enter · Esc ",
            kind,
            sel + 1,
            completions.len()
        )
    } else {
        format!(" {} (↑/↓ · Tab · Enter · Esc) ", kind)
    };

    let path_room = popup.width.saturating_sub(4) as usize;
    let dir_style = muted_dir_style(t);
    let file_style = Style::default().fg(t.text_bright);

    let items: Vec<ListItem> = completions[start..end]
        .iter()
        .enumerate()
        .map(|(offset, item)| {
            let idx = start + offset;
            let active = idx == sel;
            let prefix = if active { "▸ " } else { "  " };

            if is_files {
                if active {
                    let row = format!("{prefix}{}", clip_path(&item.label, path_room));
                    return ListItem::new(Line::from(Span::styled(
                        row,
                        Style::default()
                            .fg(t.active_fg)
                            .bg(t.active_bg)
                            .add_modifier(Modifier::BOLD),
                    )));
                }
                let mut spans = vec![Span::raw(prefix)];
                spans.extend(styled_path_spans(
                    &item.label,
                    path_room,
                    dir_style,
                    file_style,
                ));
                return ListItem::new(Line::from(spans));
            }

            let label_col = format!("{:<16}", item.label);
            let usage_col = if popup.width < 100 {
                String::new()
            } else {
                format!("{:<30} ", item.usage)
            };

            if active {
                let row = format!("{prefix}{label_col} {usage_col}{}", item.description);
                ListItem::new(Line::from(Span::styled(
                    row,
                    Style::default()
                        .fg(t.active_fg)
                        .bg(t.active_bg)
                        .add_modifier(Modifier::BOLD),
                )))
            } else {
                let mut spans = vec![
                    Span::raw(prefix),
                    Span::styled(
                        label_col,
                        Style::default().fg(t.accent).add_modifier(Modifier::BOLD),
                    ),
                    Span::raw(" "),
                ];
                if !usage_col.is_empty() {
                    spans.push(Span::styled(usage_col, Style::default().fg(t.warning)));
                }
                spans.push(Span::styled(
                    item.description.clone(),
                    Style::default().fg(t.text_secondary),
                ));
                ListItem::new(Line::from(spans))
            }
        })
        .collect();

    let list = List::new(items)
        .style(Style::default().bg(t.overlay_bg).fg(t.text))
        .block(
            Block::default()
                .borders(Borders::ALL)
                .border_type(BorderType::Rounded)
                .title(Span::styled(title, Style::default().fg(t.accent)))
                .border_style(Style::default().fg(t.accent))
                .style(Style::default().bg(t.overlay_bg).fg(t.text)),
        );
    frame.render_widget(list, popup);
}

pub(super) fn draw_overlay(frame: &mut Frame, area: Rect, app: &AppState, overlay: &Overlay) {
    let t = app.theme.palette();
    match overlay {
        Overlay::ModelPicker {
            models,
            selected,
            filter,
            target,
        } => {
            let popup = centered_rect(90, 82, area);
            frame.render_widget(Clear, popup);

            let title = match target {
                ModelPickerTarget::Main if popup.width < 58 => {
                    " Ctrl+S default · Enter select ".to_owned()
                }
                ModelPickerTarget::Main => match app.active_account.as_deref() {
                    Some(acc) => {
                        let short: String = acc.chars().take(24).collect();
                        format!(" Select model ({short}) · ↑/↓ · Enter · Ctrl+S default · Esc ")
                    }
                    None => " Select model · ↑/↓ · Enter · Ctrl+S default · Esc ".to_owned(),
                },
                ModelPickerTarget::Compaction => {
                    " Compaction model · ↑/↓ · Enter · Esc ".to_owned()
                }
                t_sub if t_sub.is_subagent() && popup.width < 72 => {
                    " Subagent · Tab role · Enter · Ctrl+S save · Ctrl+R clear ".to_owned()
                }
                t_sub if t_sub.is_subagent() => {
                    " Subagent models · Tab role · ↑/↓ · Enter · Ctrl+S save · Ctrl+R clear · Esc "
                        .to_owned()
                }
                _ => " Select model ".to_owned(),
            };
            let inner = picker_frame(frame, popup, title, &t);

            let search_area = if target.is_subagent() && inner.height > 4 {
                let rows =
                    Layout::vertical([Constraint::Length(1), Constraint::Min(1)]).split(inner);
                let tabs = [
                    (
                        ModelPickerTarget::Subagent,
                        "All",
                        app.subagent_model.as_deref(),
                    ),
                    (
                        ModelPickerTarget::Worker,
                        "Worker",
                        app.worker_model.as_deref(),
                    ),
                    (
                        ModelPickerTarget::Fast,
                        "Explore",
                        app.fast_model.as_deref(),
                    ),
                ];
                let mut spans = vec![Span::raw(" ")];
                for (idx, (role_target, label, current)) in tabs.into_iter().enumerate() {
                    if idx > 0 {
                        spans.push(Span::styled("  ", Style::default().fg(t.muted)));
                    }
                    let val = current
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .unwrap_or("inherit");
                    let short_val: String = val.chars().take(20).collect();
                    let text = format!(" {label}: {short_val} ");
                    let style = if *target == role_target {
                        Style::default()
                            .fg(t.active_fg)
                            .bg(t.active_bg)
                            .add_modifier(Modifier::BOLD)
                    } else {
                        Style::default().fg(t.text_secondary)
                    };
                    spans.push(Span::styled(text, style));
                }
                frame.render_widget(
                    Paragraph::new(Line::from(spans)).style(Style::default().bg(t.overlay_bg)),
                    rows[0],
                );
                rows[1]
            } else {
                inner
            };

            let list = draw_search(
                frame,
                search_area,
                filter,
                "Model name or ID…",
                app.models_pending,
                &t,
            );
            let filtered = filter_models(models, filter);
            let active_id = match target {
                ModelPickerTarget::Main => Some(app.model.as_str()),
                ModelPickerTarget::Compaction => app.compaction_model.as_deref(),
                ModelPickerTarget::Subagent => app.subagent_model.as_deref(),
                ModelPickerTarget::Worker => app.worker_model.as_deref(),
                ModelPickerTarget::Fast => app.fast_model.as_deref(),
            };
            // Name the provider once the list spans more than one.
            let mixed = models.iter().any(|m| m.provider != models[0].provider);
            let (sel, start, end) = picker_window(*selected, filtered.len(), list.height);

            let items: Vec<ListItem> = if filtered.is_empty() {
                vec![ListItem::new(Span::styled(
                    "  No matching models.",
                    Style::default().fg(t.muted),
                ))]
            } else {
                filtered[start..end]
                    .iter()
                    .enumerate()
                    .map(|(offset, m)| {
                        let idx = start + offset;
                        let is_sel = idx == sel;
                        let is_cur = active_id.is_some_and(|cur| {
                            let (cur_provider, cur_id) =
                                crate::provider::types::ProviderKind::split_qualified(cur)
                                    .unwrap_or((app.provider, cur));
                            cur_provider == m.provider && cur_id == m.id
                        });
                        let id = if mixed {
                            format!("{}/{}", m.provider.as_str(), m.id)
                        } else {
                            m.id.clone()
                        };
                        let cursor = if is_sel { "▸" } else { " " };
                        let active = if is_cur { "●" } else { " " };
                        let is_default = if *target == ModelPickerTarget::Main {
                            app.saved_model.as_ref().is_some_and(|saved| {
                                saved.provider == m.provider && saved.id == m.id
                            })
                        } else if let Some(role) = target.subagent_role() {
                            m.provider == app.provider
                                && app.saved_subagent_models.get(role) == Some(m.id.as_str())
                        } else {
                            false
                        };
                        let badge = if is_default { "default " } else { "" };
                        let prefix = format!("{cursor}{active} {badge}");
                        let text = if list.width >= 78 {
                            format!(
                                "{prefix}{:<34} {:<24} ctx {}k",
                                id,
                                m.name.chars().take(24).collect::<String>(),
                                m.context_window / 1000
                            )
                        } else {
                            format!("{prefix}{id} · {}k", m.context_window / 1000)
                        };
                        let style = if is_sel {
                            Style::default()
                                .fg(t.active_fg)
                                .bg(t.active_bg)
                                .add_modifier(Modifier::BOLD)
                        } else if is_cur {
                            Style::default().fg(t.success)
                        } else {
                            Style::default().fg(t.text)
                        };
                        ListItem::new(text).style(style)
                    })
                    .collect()
            };
            frame.render_widget(
                List::new(items).style(Style::default().bg(t.overlay_bg)),
                list,
            );
        }
        Overlay::AccountPicker {
            accounts,
            selected,
            filter,
        } => {
            let popup = centered_rect(86, 70, area);
            frame.render_widget(Clear, popup);
            let title = if popup.width < 60 {
                format!(" Accounts ({}) · Enter · Ctrl+X rm ", app.provider.as_str())
            } else {
                format!(
                    " Accounts ({}) · ↑/↓ · Enter switch · Ctrl+X remove · Esc ",
                    app.provider.as_str()
                )
            };
            let inner = picker_frame(frame, popup, title, &t);
            let show_quota = app.provider == crate::provider::types::ProviderKind::Codex;
            let list = draw_search(
                frame,
                inner,
                filter,
                "Account name or email…",
                show_quota && app.account_quotas_pending,
                &t,
            );
            let filtered = crate::tui::app::filter_accounts(accounts, filter);
            let rows_per_item = if show_quota { 2 } else { 1 };
            let visible_slots = (list.height / rows_per_item).max(1);
            let (sel, start, end) = picker_window(*selected, filtered.len(), visible_slots);
            let items: Vec<ListItem> = if filtered.is_empty() {
                vec![ListItem::new(Span::styled(
                    "  No matching accounts. Use /login to add one.",
                    Style::default().fg(t.muted),
                ))]
            } else {
                filtered[start..end]
                    .iter()
                    .enumerate()
                    .map(|(offset, acc)| {
                        let idx = start + offset;
                        let is_sel = idx == sel;
                        let cursor = if is_sel { "▸" } else { " " };
                        let active = if acc.active { "●" } else { " " };
                        let mut detail = Vec::new();
                        if let Some(email) = acc.email.as_deref()
                            && email != acc.name
                        {
                            detail.push(email.to_owned());
                        }
                        let quota = app.account_quotas.get(&acc.name);
                        if let Some(plan) = acc
                            .plan_type
                            .as_deref()
                            .or_else(|| quota.and_then(|q| q.plan_type.as_deref()))
                        {
                            detail.push(plan.to_owned());
                        }
                        if detail.is_empty()
                            && let Some(id) = acc.account_id.as_deref()
                            && id != acc.name
                        {
                            detail.push(id.chars().take(18).collect());
                        }
                        let header = if detail.is_empty() {
                            format!("{cursor}{active} {}", acc.name)
                        } else {
                            format!("{cursor}{active} {}  ({})", acc.name, detail.join(" · "))
                        };
                        let header_style = if is_sel {
                            Style::default()
                                .fg(t.active_fg)
                                .bg(t.active_bg)
                                .add_modifier(Modifier::BOLD)
                        } else if acc.active {
                            Style::default().fg(t.success)
                        } else {
                            Style::default().fg(t.text)
                        };
                        if !show_quota {
                            return ListItem::new(header).style(header_style);
                        }
                        let row_bg = if is_sel { t.active_bg } else { t.overlay_bg };
                        let quota_line = if let Some(q) = quota {
                            let mut spans = vec![Span::styled("   ", Style::default().bg(row_bg))];
                            let window_color = |w: &crate::provider::codex::QuotaWindow| {
                                let rem = w.remaining_percent();
                                if rem == 0 {
                                    t.error
                                } else if rem <= 20 {
                                    t.warning
                                } else if is_sel {
                                    t.active_fg
                                } else {
                                    t.text_secondary
                                }
                            };
                            if let Some(primary) = &q.primary {
                                spans.push(Span::styled(
                                    primary.format_compact(),
                                    Style::default().fg(window_color(primary)).bg(row_bg),
                                ));
                            }
                            if let Some(secondary) = &q.secondary {
                                if q.primary.is_some() {
                                    spans.push(Span::styled(
                                        " · ",
                                        Style::default()
                                            .fg(if is_sel { t.active_fg } else { t.muted })
                                            .bg(row_bg),
                                    ));
                                }
                                spans.push(Span::styled(
                                    secondary.format_compact(),
                                    Style::default().fg(window_color(secondary)).bg(row_bg),
                                ));
                            }
                            if q.primary.is_none() && q.secondary.is_none() {
                                let fg = if q.limit_reached {
                                    t.error
                                } else if is_sel {
                                    t.active_fg
                                } else {
                                    t.muted
                                };
                                spans.push(Span::styled(
                                    q.format_summary(),
                                    Style::default().fg(fg).bg(row_bg),
                                ));
                            }
                            Line::from(spans)
                        } else if app.account_quotas_pending {
                            Line::from(Span::styled(
                                "   Loading 5h / 7d quota…",
                                Style::default()
                                    .fg(if is_sel { t.active_fg } else { t.muted })
                                    .bg(row_bg),
                            ))
                        } else {
                            Line::from(Span::styled(
                                "   Quota unavailable",
                                Style::default()
                                    .fg(if is_sel { t.active_fg } else { t.muted })
                                    .bg(row_bg),
                            ))
                        };
                        ListItem::new(vec![
                            Line::from(Span::styled(header, header_style)),
                            quota_line,
                        ])
                        .style(Style::default().bg(row_bg))
                    })
                    .collect()
            };
            frame.render_widget(
                List::new(items).style(Style::default().bg(t.overlay_bg)),
                list,
            );
        }
        Overlay::SessionPicker {
            sessions,
            selected,
            filter,
            all_workspaces,
        } => {
            draw_session_picker(
                frame,
                area,
                app,
                sessions,
                *selected,
                filter,
                *all_workspaces,
                &t,
            );
        }
        Overlay::ThemePicker { selected, original } => {
            draw_theme_picker(frame, area, *selected, *original, &t);
        }
        Overlay::Jobs | Overlay::Hotkeys => {}
        Overlay::List(list) => draw_list(frame, area, list, &t),
        Overlay::Pager { .. } => {}
    }
}

pub(super) fn popup_frame(frame: &mut Frame, area: Rect, title: String, t: &ThemePalette) -> Rect {
    let popup = centered_rect(92, 86, area);
    frame.render_widget(Clear, popup);
    let outer = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .title(Span::styled(
            title,
            Style::default().fg(t.accent).add_modifier(Modifier::BOLD),
        ))
        .border_style(Style::default().fg(t.accent))
        .style(Style::default().bg(t.overlay_bg).fg(t.text));
    let inner = outer.inner(popup);
    frame.render_widget(outer, popup);
    inner
}

fn draw_list(frame: &mut Frame, area: Rect, list: &ListPicker, t: &ThemePalette) {
    let title = match list.kind {
        ListKind::History => " Prompt history · type to search · Enter insert · Esc ",
        ListKind::Restore => " Undo file edit · write/edit history · Enter revert · Esc ",
    };
    let inner = popup_frame(frame, area, title.into(), t);
    if inner.height < 2 || inner.width < 8 {
        return;
    }
    let search = if list.filter.is_empty() {
        Span::styled(" Search…", Style::default().fg(t.muted))
    } else {
        Span::styled(
            format!(" {}", list.filter),
            Style::default().fg(t.text_bright),
        )
    };
    frame.render_widget(Paragraph::new(search), Rect { height: 1, ..inner });
    let body = Rect {
        y: inner.y + 1,
        height: inner.height - 1,
        ..inner
    };
    let entries = list.visible();
    if entries.is_empty() {
        let empty = Span::styled("  Nothing matches.", Style::default().fg(t.muted));
        frame.render_widget(Paragraph::new(empty), body);
        return;
    }
    let height = body.height as usize;
    let selected = list.selected.min(entries.len() - 1);
    let start = (selected + 1).saturating_sub(height);
    let width = body.width as usize;
    let rows: Vec<Line> = entries
        .iter()
        .enumerate()
        .skip(start)
        .take(height)
        .map(|(i, entry)| {
            let detail = clip_text(&entry.detail, width / 2);
            let label = clip_text(&entry.label, width.saturating_sub(detail.width() + 5));
            let gap = width.saturating_sub(3 + label.width() + detail.width() + 1);
            let (main, side) = if i == selected {
                let on = Style::default().fg(t.active_fg).bg(t.active_bg);
                (on.add_modifier(Modifier::BOLD), on)
            } else {
                (Style::default().fg(t.text), Style::default().fg(t.muted))
            };
            Line::from(vec![
                Span::styled(if i == selected { " ▸ " } else { "   " }, main),
                Span::styled(label, main),
                Span::styled(" ".repeat(gap), main),
                Span::styled(detail, side),
            ])
        })
        .collect();
    frame.render_widget(Paragraph::new(rows), body);
}

#[allow(clippy::too_many_arguments)]
pub(super) fn draw_pager(
    frame: &mut Frame,
    area: Rect,
    title: &str,
    lines: &[String],
    scroll: &mut usize,
    hscroll: &mut usize,
    pager_rows: &mut usize,
    pager_cols: &mut usize,
    t: &ThemePalette,
) {
    let inner = popup_frame(
        frame,
        area,
        format!(" {title} · ↑/↓ ←/→ PgUp/PgDn · Esc "),
        t,
    );
    let height = inner.height as usize;
    let width = inner.width as usize;
    *pager_rows = height;
    *pager_cols = width;
    let max_scroll = lines.len().saturating_sub(height.max(1));
    *scroll = (*scroll).min(max_scroll);
    let max_line_w = lines.iter().map(|l| l.width()).max().unwrap_or(0);
    *hscroll = (*hscroll).min(max_line_w.saturating_sub(width));
    let start = *scroll;
    let col_start = (*hscroll).min(u16::MAX as usize) as u16;
    let col_end = (*hscroll + width).min(u16::MAX as usize) as u16;
    let rows: Vec<Line> = lines[start..]
        .iter()
        .take(height)
        .map(|line| {
            let style = Style::default();
            let style = if line.starts_with("diff ")
                || line.starts_with("+++")
                || line.starts_with("---")
            {
                style.fg(t.warning).add_modifier(Modifier::BOLD)
            } else if line.starts_with("@@") {
                style.fg(t.accent)
            } else if line.starts_with('+') {
                style.fg(t.success)
            } else if line.starts_with('-') {
                style.fg(t.error)
            } else {
                style.fg(t.text)
            };
            let visible = if *hscroll == 0 {
                clip_text(line, width)
            } else {
                crate::tui::selection::slice_by_display_cols(line, col_start, col_end)
            };
            Line::from(Span::styled(visible, style))
        })
        .collect();
    frame.render_widget(Paragraph::new(rows), inner);
}

fn draw_theme_picker(
    frame: &mut Frame,
    area: Rect,
    selected: usize,
    original: ThemeId,
    t: &ThemePalette,
) {
    let w = area.width.min(84).max(area.width.min(34));
    let h = area.height.min(9).max(area.height.min(6));
    let x = area.x + area.width.saturating_sub(w) / 2;
    let y = area.y + area.height.saturating_sub(h) / 2;
    let popup = Rect::new(x, y, w, h);
    frame.render_widget(Clear, popup);

    let title = if popup.width < 52 {
        " Theme · ↑/↓ · Enter · Esc "
    } else {
        " Theme · ↑/↓ live preview · Enter save · Esc cancel "
    };
    let inner = picker_frame(frame, popup, title, t);

    let sel = selected.min(ThemeId::ALL.len().saturating_sub(1));
    let items: Vec<ListItem> = ThemeId::ALL
        .iter()
        .enumerate()
        .map(|(idx, &theme_id)| {
            let is_sel = idx == sel;
            let is_saved = theme_id == original;
            let cursor = if is_sel { "▸" } else { " " };
            let saved = if is_saved { "●" } else { " " };
            let row_bg = if is_sel { t.active_bg } else { t.overlay_bg };
            let name_style = if is_sel {
                Style::default()
                    .fg(t.active_fg)
                    .bg(row_bg)
                    .add_modifier(Modifier::BOLD)
            } else if is_saved {
                Style::default()
                    .fg(t.success)
                    .bg(row_bg)
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::default().fg(t.text).bg(row_bg)
            };
            let meta_style = if is_sel {
                Style::default().fg(t.active_fg).bg(row_bg)
            } else {
                Style::default().fg(t.text_secondary).bg(row_bg)
            };

            let mut spans = vec![
                Span::styled(
                    format!(" {cursor}{saved} {:<17}", theme_id.name()),
                    name_style,
                ),
                Span::styled(format!(" [{:<5}] ", theme_id.mode_label()), meta_style),
            ];
            for sw in theme_id.swatches() {
                spans.push(Span::styled("██", Style::default().fg(sw).bg(row_bg)));
            }
            if inner.width >= 60 {
                spans.push(Span::styled(
                    format!(
                        "  {}",
                        clip_text(
                            theme_id.description(),
                            (inner.width as usize).saturating_sub(43)
                        )
                    ),
                    meta_style,
                ));
            }
            ListItem::new(Line::from(spans)).style(Style::default().bg(row_bg))
        })
        .collect();

    let rows = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(1),
            Constraint::Length(4),
            Constraint::Min(0),
            Constraint::Length(1),
        ])
        .split(inner);
    let inner_w = inner.width as usize;
    frame.render_widget(
        Paragraph::new(Span::styled(
            clip_text("  Select a theme (live preview, 1-4 quick jump):", inner_w),
            Style::default().fg(t.muted).bg(t.overlay_bg),
        )),
        rows[0],
    );
    frame.render_widget(
        List::new(items).style(Style::default().bg(t.overlay_bg)),
        rows[1],
    );
    if rows[3].height > 0 {
        let preview = ThemeId::ALL[sel];
        let footer = format!("  /theme {} · {}", preview.slug(), preview.description());
        frame.render_widget(
            Paragraph::new(Span::styled(
                clip_text(&footer, inner_w),
                Style::default().fg(t.muted).bg(t.overlay_bg),
            )),
            rows[3],
        );
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_session_picker(
    frame: &mut Frame,
    area: Rect,
    app: &AppState,
    sessions: &[crate::agent::session::SessionSummary],
    selected: usize,
    filter: &str,
    all_workspaces: bool,
    t: &ThemePalette,
) {
    let popup = centered_rect(94, 85, area);
    frame.render_widget(Clear, popup);

    let scope = if all_workspaces {
        "All Workspaces"
    } else {
        "Current Workspace"
    };
    let title = format!(" Resume · {scope} · Tab scope ");
    let inner = picker_frame(frame, popup, title, t);

    let list = draw_search(frame, inner, filter, "Prompt, ID, workspace…", false, t);
    let filtered = filter_sessions(sessions, filter);
    let (sel, start, end) = picker_window(selected, filtered.len(), list.height);

    let items: Vec<ListItem> = if filtered.is_empty() {
        vec![ListItem::new(Span::styled(
            if app.sessions_pending && sessions.is_empty() {
                "  Loading sessions…"
            } else if !all_workspaces && sessions.is_empty() {
                "  No sessions here. Tab: all workspaces"
            } else {
                "  No matching sessions found."
            },
            Style::default().fg(t.muted),
        ))]
    } else {
        filtered[start..end]
            .iter()
            .enumerate()
            .map(|(offset, s)| {
                let idx = start + offset;
                let is_sel = idx == sel;
                let is_cur = s.path == app.session_path;
                let prefix = if is_sel { "▸ " } else { "  " };
                let sid_short: String = s.session_id.chars().take(8).collect();
                let cur_mark = if is_cur { " ●" } else { "" };
                let meta = format!("{}m {}cp", s.message_count, s.checkpoint_count);
                let prompt = s
                    .first_prompt
                    .split_whitespace()
                    .collect::<Vec<_>>()
                    .join(" ");
                let date = s.updated_at.chars().take(10).collect::<String>();
                let text = if all_workspaces {
                    let width = list.width as usize;
                    let path = &s.workspace_label;
                    let budget = width.saturating_sub(16).min(width / 2);
                    let source = if path.width() <= budget {
                        path.clone()
                    } else {
                        let reversed: String = path.chars().rev().collect();
                        clip_text(&reversed, budget).chars().rev().collect()
                    };
                    format!("{prefix}{cur_mark}{sid_short}  {source}  {prompt}")
                } else if list.width >= 90 {
                    format!("{prefix}{cur_mark}{date}  {sid_short}  {meta:<9}  {prompt}")
                } else {
                    format!(
                        "{prefix}{cur_mark}{}  · {sid_short}",
                        clip_text(
                            &prompt,
                            (list.width as usize)
                                .saturating_sub(prefix.width() + cur_mark.width() + 12)
                        )
                    )
                };
                let style = if is_sel {
                    Style::default()
                        .fg(t.active_fg)
                        .bg(t.active_bg)
                        .add_modifier(Modifier::BOLD)
                } else if is_cur {
                    Style::default().fg(t.success)
                } else {
                    Style::default().fg(t.text_secondary)
                };
                ListItem::new(text).style(style)
            })
            .collect()
    };
    frame.render_widget(
        List::new(items).style(Style::default().bg(t.overlay_bg)),
        list,
    );
}

pub(super) fn draw_hotkeys_overlay(
    frame: &mut Frame,
    area: Rect,
    scroll: &mut usize,
    t: &ThemePalette,
) {
    let popup = centered_rect(94, 94, area);
    frame.render_widget(Clear, popup);

    let rows = vec![
        hotkey_section("Input & history", t),
        hotkey_row("Enter", "Send / run command", t),
        hotkey_row(
            "Alt/Shift+Enter Ctrl+J",
            "Insert newline (or \\ then Enter)",
            t,
        ),
        hotkey_row("Up / Down", "Move between lines, then input history", t),
        hotkey_row("Ctrl+R", "Search input history", t),
        hotkey_row("@ / !", "Complete a file / run a shell command", t),
        hotkey_row("Ctrl+G", "Edit the message in $EDITOR", t),
        hotkey_row("←/→ Home/End Ctrl+A/E", "Move cursor", t),
        hotkey_row("Alt/Ctrl+←/→ Alt+B/F", "Move by word", t),
        hotkey_row(
            "Ctrl+W Alt+D / Ctrl+K U",
            "Delete word / to line end, start",
            t,
        ),
        hotkey_row("Ctrl+Y", "Paste what was deleted", t),
        hotkey_row("Ctrl+↑ / ↓", "Move between input lines", t),
        hotkey_row("Esc Esc", "Go back to an earlier message", t),
        hotkey_row("F5 / Ctrl+Z", "Redraw / suspend", t),
        hotkey_row("Ctrl+D", "Quit immediately", t),
        hotkey_row("Ctrl+C", "Clear / twice to quit", t),
        hotkey_row(
            "F6 / ← (empty input)",
            "Background jobs · ↑↓ switch · Enter details",
            t,
        ),
        hotkey_section("Follow-up queue", t),
        hotkey_row("Enter (while busy)", "Queue follow-up", t),
        hotkey_row("Alt+M", "Send queued message immediately", t),
        hotkey_row("Alt+Up", "Edit last queued message", t),
        hotkey_row("Alt+X", "Clear queue", t),
        hotkey_row("Esc (while busy)", "Stop turn / pause queue", t),
        hotkey_section("Commands", t),
        hotkey_row("/", "Open command menu", t),
        hotkey_row("/theme", "Switch display theme (4 themes)", t),
        hotkey_row("Ctrl+L", "Open model picker (/model)", t),
        hotkey_row("F6", "Open background jobs monitor (/jobs)", t),
        hotkey_row("Ctrl+S in /model", "Select and save default model", t),
        hotkey_row("↑/↓ Tab Enter", "Select / complete / run", t),
        hotkey_row("Esc", "Close menu", t),
        hotkey_section("Transcript", t),
        hotkey_row("Mouse Drag", "Select and copy", t),
        hotkey_row("Wheel / click", "Scroll / jump to bottom", t),
        hotkey_row("Esc (scrolled up)", "Jump to bottom", t),
        hotkey_row("PgUp / PgDn", "Scroll one page", t),
        hotkey_row("Ctrl+U / Ctrl+F", "Scroll half page (empty input)", t),
        hotkey_row("Shift+↑ / ↓", "Scroll 3 lines", t),
        hotkey_row("End (empty input)", "Jump to bottom", t),
        hotkey_row("Ctrl+T / O", "Toggle thinking / tools", t),
        hotkey_row("Shift+Tab", "Cycle model thinking effort", t),
    ];

    *scroll = (*scroll).min(
        rows.len()
            .saturating_sub(popup.height.saturating_sub(2) as usize),
    );
    let table = Table::new(
        rows.into_iter().skip(*scroll),
        [Constraint::Percentage(43), Constraint::Percentage(57)],
    )
    .style(Style::default().bg(t.overlay_bg).fg(t.text))
    .block(
        Block::default()
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .title(Span::styled(
                " Shortcuts · ↑/↓ scroll · Esc close ",
                Style::default().fg(t.accent).add_modifier(Modifier::BOLD),
            ))
            .title_alignment(Alignment::Center)
            .border_style(Style::default().fg(t.accent))
            .style(Style::default().bg(t.overlay_bg).fg(t.text)),
    )
    .column_spacing(2);

    frame.render_widget(table, popup);
}

fn hotkey_section(title: &'static str, t: &ThemePalette) -> Row<'static> {
    Row::new(vec![
        Cell::from(Span::styled(
            format!("▸ {title}"),
            Style::default().fg(t.warning).add_modifier(Modifier::BOLD),
        )),
        Cell::from(""),
    ])
}

fn hotkey_row(key: &'static str, desc: &'static str, t: &ThemePalette) -> Row<'static> {
    Row::new(vec![
        Cell::from(Span::styled(
            format!("  {key}"),
            Style::default().fg(t.accent).add_modifier(Modifier::BOLD),
        )),
        Cell::from(Span::styled(desc, Style::default().fg(t.text_secondary))),
    ])
}

fn centered_rect(percent_x: u16, percent_y: u16, r: Rect) -> Rect {
    if r.width < 76 || r.height < 25 {
        return r;
    }
    let popup_layout = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Percentage((100 - percent_y) / 2),
            Constraint::Percentage(percent_y),
            Constraint::Percentage((100 - percent_y) / 2),
        ])
        .split(r);
    Layout::default()
        .direction(Direction::Horizontal)
        .constraints([
            Constraint::Percentage((100 - percent_x) / 2),
            Constraint::Percentage(percent_x),
            Constraint::Percentage((100 - percent_x) / 2),
        ])
        .split(popup_layout[1])[1]
}

fn picker_frame(
    frame: &mut Frame,
    popup: Rect,
    title: impl Into<std::borrow::Cow<'static, str>>,
    t: &ThemePalette,
) -> Rect {
    let outer = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .title(Span::styled(
            title,
            Style::default().fg(t.accent).add_modifier(Modifier::BOLD),
        ))
        .border_style(Style::default().fg(t.accent))
        .style(Style::default().bg(t.overlay_bg).fg(t.text));
    let inner = outer.inner(popup);
    frame.render_widget(outer, popup);
    inner
}

fn draw_search(
    frame: &mut Frame,
    inner: Rect,
    filter: &str,
    placeholder: &str,
    pending: bool,
    t: &ThemePalette,
) -> Rect {
    let parts = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Length(2), Constraint::Min(1)])
        .split(inner);

    let mut filter_line = if filter.is_empty() {
        Line::from(vec![
            Span::styled("  Search: ", Style::default().fg(t.muted)),
            Span::styled(
                placeholder,
                Style::default().fg(t.muted).add_modifier(Modifier::ITALIC),
            ),
        ])
    } else {
        Line::from(vec![
            Span::styled("  Search: ", Style::default().fg(t.accent)),
            Span::styled(
                filter,
                Style::default()
                    .fg(t.text_bright)
                    .add_modifier(Modifier::BOLD),
            ),
        ])
    };
    if pending {
        filter_line.push_span(Span::styled(
            "  · loading more…",
            Style::default().fg(t.muted),
        ));
    }
    frame.render_widget(
        Paragraph::new(filter_line)
            .style(Style::default().bg(t.overlay_bg))
            .block(
                Block::default()
                    .borders(Borders::BOTTOM)
                    .border_style(Style::default().fg(t.border))
                    .style(Style::default().bg(t.overlay_bg)),
            ),
        parts[0],
    );
    parts[1]
}

fn picker_window(selected: usize, len: usize, height: u16) -> (usize, usize, usize) {
    let height = usize::from(height);
    let sel = selected.min(len.saturating_sub(1));
    let start = if height > 0 {
        (sel + 1).saturating_sub(height)
    } else {
        0
    };
    (sel, start, (start + height.max(1)).min(len))
}
