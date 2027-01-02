//! Popups: command completion, pickers, help, hotkeys, and pagers.
use super::*;
use crate::tui::slash::{CommandCategory, SLASH_COMMANDS};

fn category_color(cat: CommandCategory, t: &ThemePalette) -> ratatui::style::Color {
    // Category labels already name their role; reserve status colors for feedback.
    if t.bg != ratatui::style::Color::Reset {
        return t.text_secondary;
    }
    match cat {
        CommandCategory::Session => t.info,
        CommandCategory::Model => t.accent_alt,
        CommandCategory::Workspace => t.success,
        CommandCategory::Interface => t.warning,
        CommandCategory::System => t.muted,
    }
}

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

    let show_footer = available_h >= 5;
    let chrome_h: u16 = if show_footer { 3 } else { 2 };
    let max_visible = (available_h.saturating_sub(chrome_h) as usize).clamp(1, 12);
    let visible_count = completions.len().min(max_visible);
    let sel = selected.min(completions.len().saturating_sub(1));
    let start = if sel >= visible_count {
        sel + 1 - visible_count
    } else {
        0
    };
    let end = (start + visible_count).min(completions.len());

    let popup_h = (visible_count as u16) + chrome_h;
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
        format!(" {kind} ({}/{}) ", sel + 1, completions.len())
    } else {
        format!(" {kind} ({}) ", completions.len())
    };

    let outer = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .title(Span::styled(
            title,
            Style::default().fg(t.accent).add_modifier(Modifier::BOLD),
        ))
        .border_style(Style::default().fg(t.border))
        .style(Style::default().bg(t.overlay_bg).fg(t.text));
    let inner = outer.inner(popup);
    frame.render_widget(outer, popup);

    let (list_area, footer_area) = if show_footer && inner.height >= 2 {
        let split = Layout::vertical([Constraint::Min(1), Constraint::Length(1)]).split(inner);
        (split[0], Some(split[1]))
    } else {
        (inner, None)
    };

    let has_scroll = completions.len() > visible_count && list_area.width >= 14;
    let row_w = list_area.width.saturating_sub(u16::from(has_scroll)) as usize;
    let path_room = row_w.saturating_sub(3);
    let dir_style = muted_dir_style(t);
    let file_style = Style::default().fg(t.text_bright);

    // Dynamic label width based on visible items so we don't waste horizontal space.
    let label_w = completions[start..end]
        .iter()
        .map(|c| c.label.width())
        .max()
        .unwrap_or(8)
        .clamp(8, 18);

    let items: Vec<ListItem> = completions[start..end]
        .iter()
        .enumerate()
        .map(|(offset, item)| {
            let idx = start + offset;
            let active = idx == sel;
            let row_bg = if active { t.active_bg } else { t.overlay_bg };
            let prefix = if active { " ▸ " } else { "   " };

            if is_files {
                if active {
                    let text = format!("{prefix}{}", clip_path(&item.label, path_room));
                    let pad = " ".repeat(row_w.saturating_sub(text.width()));
                    return ListItem::new(Line::from(Span::styled(
                        format!("{text}{pad}"),
                        Style::default()
                            .fg(t.active_fg)
                            .bg(row_bg)
                            .add_modifier(Modifier::BOLD),
                    )))
                    .style(Style::default().bg(row_bg));
                }
                let mut spans = vec![Span::styled(prefix, Style::default().bg(row_bg))];
                spans.extend(styled_path_spans(
                    &item.label,
                    path_room,
                    dir_style.bg(row_bg),
                    file_style.bg(row_bg),
                ));
                return ListItem::new(Line::from(spans)).style(Style::default().bg(row_bg));
            }

            let tag_str = item
                .category
                .map(|c| format!(" {}", c.short_tag()))
                .unwrap_or_default();
            let show_tag = !tag_str.is_empty() && row_w >= 48;
            let tag_w = if show_tag { tag_str.width() + 2 } else { 0 };

            let clipped_label = clip_text(&item.label, label_w);
            let label_pad = " ".repeat(label_w.saturating_sub(clipped_label.width()));

            // Reserve space for: prefix (3) + label_w + gap (2) + right tag + trailing pad (1)
            let body_budget = row_w.saturating_sub(3 + label_w + 2 + tag_w + 1);
            let show_usage = !item.usage.is_empty() && row_w >= 86 && body_budget >= 30;
            let usage_str = if show_usage {
                let u = clip_text(&item.usage, (body_budget / 3).min(24));
                format!("{u}  ")
            } else {
                String::new()
            };
            let desc_budget = body_budget.saturating_sub(usage_str.width());
            let desc_str = clip_text(&item.description, desc_budget);

            let used_w = 3 + label_w + 2 + usage_str.width() + desc_str.width();
            let right_gap = row_w.saturating_sub(used_w + tag_w);

            let prefix_style = if active {
                Style::default()
                    .fg(t.accent)
                    .bg(row_bg)
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::default().fg(t.muted).bg(row_bg)
            };
            let label_style = if active {
                Style::default()
                    .fg(t.active_fg)
                    .bg(row_bg)
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::default()
                    .fg(t.accent)
                    .bg(row_bg)
                    .add_modifier(Modifier::BOLD)
            };
            let usage_color = if t.bg == ratatui::style::Color::Reset {
                t.warning
            } else if active {
                t.active_fg
            } else {
                t.text_secondary
            };
            let usage_style = Style::default().fg(usage_color).bg(row_bg);
            let desc_style = if active {
                Style::default().fg(t.active_fg).bg(row_bg)
            } else {
                Style::default().fg(t.text_secondary).bg(row_bg)
            };

            let mut spans = vec![
                Span::styled(prefix, prefix_style),
                Span::styled(format!("{clipped_label}{label_pad}"), label_style),
                Span::styled("  ", Style::default().bg(row_bg)),
            ];
            if !usage_str.is_empty() {
                spans.push(Span::styled(usage_str, usage_style));
            }
            spans.push(Span::styled(desc_str, desc_style));
            if show_tag {
                let tag_color = item
                    .category
                    .map(|c| {
                        if active {
                            t.active_fg
                        } else {
                            category_color(c, t)
                        }
                    })
                    .unwrap_or(t.muted);
                spans.push(Span::styled(
                    " ".repeat(right_gap.max(1)),
                    Style::default().bg(row_bg),
                ));
                spans.push(Span::styled(
                    format!("{tag_str} "),
                    Style::default().fg(tag_color).bg(row_bg),
                ));
            } else if right_gap > 0 {
                spans.push(Span::styled(
                    " ".repeat(right_gap),
                    Style::default().bg(row_bg),
                ));
            }
            ListItem::new(Line::from(spans)).style(Style::default().bg(row_bg))
        })
        .collect();

    frame.render_widget(
        List::new(items).style(Style::default().bg(t.overlay_bg)),
        list_area,
    );
    if has_scroll {
        draw_scrollbar(frame, list_area, completions.len(), visible_count, start, t);
    }

    if let Some(f_area) = footer_area {
        let mut left_spans: Vec<Span<'static>> = Vec::new();
        if let Some(cur) = completions.get(sel)
            && !is_files
            && !cur.usage.is_empty()
            && f_area.width >= 56
        {
            let sig = format!(" {} {}", cur.label, cur.usage);
            let max_sig = (f_area.width as usize).saturating_sub(34);
            if max_sig >= 10 {
                left_spans.push(Span::styled(
                    clip_text(&sig, max_sig),
                    Style::default().fg(t.muted).bg(t.overlay_bg),
                ));
            }
        }
        let hints: &[(&str, &str)] = if is_files {
            &[("↑↓", "Move"), ("Tab/Enter", "Insert"), ("Esc", "Close")]
        } else {
            &[
                ("↑↓", "Move"),
                ("Tab", "Fill"),
                ("Enter", "Run"),
                ("Esc", "Close"),
            ]
        };
        let hint_spans = format_footer_hints(hints, t);
        let left_w: usize = left_spans.iter().map(|s| s.content.width()).sum();
        let right_w: usize = hint_spans.iter().map(|s| s.content.width()).sum();
        let total_w = f_area.width as usize;
        let mut line_spans = Vec::new();
        if left_w > 0 && left_w + right_w + 2 <= total_w {
            line_spans.extend(left_spans);
            line_spans.push(Span::styled(
                " ".repeat(total_w.saturating_sub(left_w + right_w + 1)),
                Style::default().bg(t.overlay_bg),
            ));
            line_spans.extend(hint_spans);
        } else {
            line_spans.push(Span::styled(" ", Style::default().bg(t.overlay_bg)));
            line_spans.extend(hint_spans);
        }
        frame.render_widget(
            Paragraph::new(Line::from(line_spans)).style(Style::default().bg(t.overlay_bg)),
            f_area,
        );
    }
}

pub(super) fn draw_overlay(frame: &mut Frame, area: Rect, app: &AppState, overlay: &Overlay) {
    let t = app.theme.palette();
    match overlay {
        Overlay::ModelPicker {
            models,
            selected,
            filter,
            target,
        } => draw_model_picker(frame, area, app, models, *selected, filter, *target, &t),
        Overlay::AccountPicker {
            accounts,
            selected,
            filter,
            confirm_remove,
        } => draw_account_picker(
            frame,
            area,
            app,
            accounts,
            *selected,
            filter,
            confirm_remove.as_deref(),
            &t,
        ),
        Overlay::SessionPicker {
            sessions,
            selected,
            filter,
            all_workspaces,
            confirm_delete,
            notice,
        } => draw_session_picker(
            frame,
            area,
            app,
            sessions,
            *selected,
            filter,
            *all_workspaces,
            confirm_delete.as_ref(),
            notice.as_deref(),
            &t,
        ),
        Overlay::ThemePicker { selected, original } => {
            draw_theme_picker(frame, area, *selected, *original, &t);
        }
        Overlay::Jobs | Overlay::Subagents | Overlay::Help | Overlay::Hotkeys => {}
        Overlay::List(list) => draw_list(frame, area, list, &t),
        Overlay::PluginDialog(dialog) => draw_plugin_dialog(frame, area, dialog, &t),
        Overlay::Pager { .. } => {}
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_model_picker(
    frame: &mut Frame,
    area: Rect,
    app: &AppState,
    models: &[crate::provider::types::ModelInfo],
    selected: usize,
    filter: &str,
    target: ModelPickerTarget,
    t: &ThemePalette,
) {
    let filtered = filter_models(models, filter);
    let mixed = models
        .first()
        .is_some_and(|first| models.iter().any(|m| m.provider != first.provider));

    // Count visual rows (models + provider group headers when mixed).
    let group_headers = if mixed {
        let mut providers = Vec::new();
        for m in &filtered {
            if !providers.contains(&m.provider) {
                providers.push(m.provider);
            }
        }
        providers.len()
    } else {
        0
    };
    let desired_h =
        (filtered.len() + group_headers) as u16 + 6 + if target.is_subagent() { 2 } else { 0 };
    let popup = adaptive_rect(104, desired_h, 12, area);

    let title = match target {
        ModelPickerTarget::Main => match app.active_account.as_deref() {
            Some(acc) => {
                let short: String = acc.chars().take(24).collect();
                format!(" Select Model · {short} ")
            }
            None => " Select Model ".to_owned(),
        },
        ModelPickerTarget::Compaction => {
            format!(" Compaction model · {} ", filtered.len())
        }
        t_sub if t_sub.is_subagent() => " Subagent Models ".to_owned(),
        _ => " Select Model ".to_owned(),
    };
    let footer: &[(&str, &str)] = match target {
        ModelPickerTarget::Main => &[
            ("↑↓", "Move"),
            ("Enter", "Select"),
            ("Ctrl+S", "default"),
            ("Esc", "Close"),
        ],
        ModelPickerTarget::Compaction => &[("↑↓", "Move"), ("Enter", "Save"), ("Esc", "Close")],
        t_sub if t_sub.is_subagent() => &[
            ("Tab", "Role"),
            ("Ctrl+T", "Thinking"),
            ("Enter", "Apply"),
            ("Ctrl+S", "Save"),
            ("Ctrl+R", "Clear"),
            ("Esc", "Close"),
        ],
        _ => &[("↑↓", "Move"), ("Enter", "Select"), ("Esc", "Close")],
    };
    let inner = modal_frame(frame, popup, title, footer, t);

    let search_area = if target.is_subagent() && inner.height > 4 {
        let rows = Layout::vertical([Constraint::Length(2), Constraint::Min(1)]).split(inner);
        let tabs = [
            (
                ModelPickerTarget::Subagent,
                "All",
                app.subagent_models.subagent.as_deref(),
                app.subagent_models.subagent_effort.as_deref(),
            ),
            (
                ModelPickerTarget::Worker,
                "Worker",
                app.subagent_models.worker.as_deref(),
                app.subagent_models.worker_effort.as_deref(),
            ),
            (
                ModelPickerTarget::Fast,
                "Explore",
                app.subagent_models.fast.as_deref(),
                app.subagent_models.fast_effort.as_deref(),
            ),
        ];
        let mut spans = vec![Span::styled(" ", Style::default().bg(t.overlay_bg))];
        for (idx, (role_target, label, current, effort)) in tabs.into_iter().enumerate() {
            if idx > 0 {
                spans.push(Span::styled("  ", Style::default().bg(t.overlay_bg)));
            }
            let val = current
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or("inherit");
            let short_val: String = val.chars().take(16).collect();
            let active_tab = target == role_target;
            let effort_tag = match effort.map(str::trim).filter(|s| !s.is_empty()) {
                Some(e) => format!(" [{e}]"),
                None if active_tab => " [inherit]".to_owned(),
                None => String::new(),
            };
            let text = if active_tab {
                format!(" ● {label}: {short_val}{effort_tag} ")
            } else {
                format!(" {label}: {short_val}{effort_tag} ")
            };
            let style = if active_tab {
                Style::default()
                    .fg(t.active_fg)
                    .bg(t.active_bg)
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::default().fg(t.text_secondary).bg(t.pill_bg)
            };
            spans.push(Span::styled(text, style));
        }
        frame.render_widget(
            Paragraph::new(Line::from(spans))
                .style(Style::default().bg(t.overlay_bg))
                .block(
                    Block::default()
                        .borders(Borders::BOTTOM)
                        .border_style(Style::default().fg(t.border))
                        .style(Style::default().bg(t.overlay_bg)),
                ),
            rows[0],
        );
        rows[1]
    } else {
        inner
    };

    let count_label = if filter.is_empty() {
        Some(format!("{} models", models.len()))
    } else {
        Some(format!("{}/{}", filtered.len(), models.len()))
    };
    let list_area = draw_search(
        frame,
        search_area,
        filter,
        "Filter by model name or ID…",
        count_label,
        app.models_pending,
        t,
    );

    if filtered.is_empty() {
        frame.render_widget(
            Paragraph::new(Span::styled(
                "  No matching models.",
                Style::default().fg(t.muted),
            ))
            .style(Style::default().bg(t.overlay_bg)),
            list_area,
        );
        return;
    }

    let active_id = match target {
        ModelPickerTarget::Main => Some(app.model.as_str()),
        ModelPickerTarget::Compaction => app.compaction_model.as_deref(),
        ModelPickerTarget::Subagent => app.subagent_models.subagent.as_deref(),
        ModelPickerTarget::Worker => app.subagent_models.worker.as_deref(),
        ModelPickerTarget::Fast => app.subagent_models.fast.as_deref(),
    };

    enum ModelRow<'a> {
        Header(&'static str),
        Item {
            idx: usize,
            model: &'a crate::provider::types::ModelInfo,
        },
    }

    let mut visual_rows: Vec<ModelRow<'_>> = Vec::with_capacity(filtered.len() + group_headers);
    let sel_idx = selected.min(filtered.len().saturating_sub(1));
    let mut sel_visual_row = 0usize;

    if mixed {
        let mut last_provider = None;
        for (idx, m) in filtered.iter().enumerate() {
            if last_provider != Some(m.provider) {
                visual_rows.push(ModelRow::Header(m.provider.as_str()));
                last_provider = Some(m.provider);
            }
            if idx == sel_idx {
                sel_visual_row = visual_rows.len();
            }
            visual_rows.push(ModelRow::Item { idx, model: m });
        }
    } else {
        for (idx, m) in filtered.iter().enumerate() {
            if idx == sel_idx {
                sel_visual_row = visual_rows.len();
            }
            visual_rows.push(ModelRow::Item { idx, model: m });
        }
    }

    let visible_h = list_area.height as usize;
    let start = if visible_h > 0 {
        let mut s = (sel_visual_row + 1).saturating_sub(visible_h);
        // If the selected item is immediately preceded by its group header, include the header.
        if s > 0
            && sel_visual_row == s
            && matches!(visual_rows.get(s - 1), Some(ModelRow::Header(_)))
        {
            s -= 1;
        }
        s
    } else {
        0
    };
    let end = (start + visible_h.max(1)).min(visual_rows.len());
    let has_scroll = visual_rows.len() > visible_h && list_area.width >= 16;
    let row_w = list_area.width.saturating_sub(u16::from(has_scroll)) as usize;

    let items: Vec<ListItem> = visual_rows[start..end]
        .iter()
        .map(|row| match row {
            ModelRow::Header(provider) => ListItem::new(Line::from(vec![
                Span::styled(
                    format!("  ── {provider} "),
                    Style::default()
                        .fg(t.accent_alt)
                        .bg(t.overlay_bg)
                        .add_modifier(Modifier::BOLD),
                ),
                Span::styled(
                    "─".repeat(row_w.saturating_sub(provider.len() + 7)),
                    Style::default().fg(t.border).bg(t.overlay_bg),
                ),
            ]))
            .style(Style::default().bg(t.overlay_bg)),
            ModelRow::Item { idx, model: m } => {
                let is_sel = *idx == sel_idx;
                let is_cur = active_id.is_some_and(|cur| {
                    let (cur_provider, cur_id) =
                        crate::provider::types::ProviderKind::split_qualified(cur)
                            .unwrap_or((app.provider, cur));
                    cur_provider == m.provider && cur_id == m.id
                });
                let is_default = if target == ModelPickerTarget::Main {
                    app.saved_model
                        .as_ref()
                        .is_some_and(|saved| saved.provider == m.provider && saved.id == m.id)
                } else if let Some(role) = target.subagent_role() {
                    m.provider == app.provider
                        && app.saved_subagent_models.get(role) == Some(m.id.as_str())
                } else {
                    false
                };

                let row_bg = if is_sel { t.active_bg } else { t.overlay_bg };
                let cursor = if is_sel { "▸" } else { " " };
                let active_dot = if is_cur { "●" } else { " " };

                let id_str = if mixed {
                    format!("{}/{}", m.provider.as_str(), m.id)
                } else {
                    m.id.clone()
                };
                let ctx_str = format!("{}k", m.context_window / 1000);
                let default_tag = if is_default { "default" } else { "" };

                let right_w = ctx_str.width()
                    + if is_default {
                        default_tag.width() + 4
                    } else {
                        1
                    };

                let cursor_style = if is_sel {
                    Style::default()
                        .fg(t.accent)
                        .bg(row_bg)
                        .add_modifier(Modifier::BOLD)
                } else {
                    Style::default().fg(t.muted).bg(row_bg)
                };
                let dot_style = if is_cur {
                    Style::default().fg(t.success).bg(row_bg)
                } else {
                    Style::default().fg(t.muted).bg(row_bg)
                };
                let id_style = if is_sel {
                    Style::default()
                        .fg(t.active_fg)
                        .bg(row_bg)
                        .add_modifier(Modifier::BOLD)
                } else if is_cur {
                    Style::default()
                        .fg(t.success)
                        .bg(row_bg)
                        .add_modifier(Modifier::BOLD)
                } else {
                    Style::default().fg(t.text_bright).bg(row_bg)
                };
                let name_style = if is_sel {
                    Style::default().fg(t.active_fg).bg(row_bg)
                } else {
                    Style::default().fg(t.text_secondary).bg(row_bg)
                };
                let ctx_style = if is_sel {
                    Style::default().fg(t.active_fg).bg(row_bg)
                } else {
                    Style::default().fg(t.muted).bg(row_bg)
                };
                let badge_style = if is_sel {
                    Style::default()
                        .fg(t.warning)
                        .bg(row_bg)
                        .add_modifier(Modifier::BOLD)
                } else {
                    Style::default().fg(t.warning).bg(t.pill_bg)
                };

                // Prefix is always 4 cols: " ▸● "
                let mut spans = vec![
                    Span::styled(format!(" {cursor}"), cursor_style),
                    Span::styled(format!("{active_dot} "), dot_style),
                ];

                let body_w = row_w.saturating_sub(4 + right_w + 1);
                let show_name = row_w >= 66 && m.name != m.id;
                let used_body_w = if show_name {
                    let id_col_w = (body_w * 55 / 100).clamp(20, 38);
                    let id_disp = clip_text(&id_str, id_col_w);
                    let id_pad = " ".repeat(id_col_w.saturating_sub(id_disp.width()));
                    let name_budget = body_w.saturating_sub(id_col_w + 2);
                    let name_disp = clip_text(&m.name, name_budget);
                    let w = id_col_w + 2 + name_disp.width();
                    spans.push(Span::styled(format!("{id_disp}{id_pad}"), id_style));
                    spans.push(Span::styled("  ", Style::default().bg(row_bg)));
                    spans.push(Span::styled(name_disp, name_style));
                    w
                } else {
                    let id_disp = clip_text(&id_str, body_w);
                    let w = id_disp.width();
                    spans.push(Span::styled(id_disp, id_style));
                    w
                };

                let gap = row_w.saturating_sub(4 + used_body_w + right_w);
                spans.push(Span::styled(
                    " ".repeat(gap.max(1)),
                    Style::default().bg(row_bg),
                ));
                if is_default {
                    spans.push(Span::styled(format!(" {default_tag} "), badge_style));
                    spans.push(Span::styled("  ", Style::default().bg(row_bg)));
                }
                spans.push(Span::styled(format!("{ctx_str} "), ctx_style));

                ListItem::new(Line::from(spans)).style(Style::default().bg(row_bg))
            }
        })
        .collect();

    frame.render_widget(
        List::new(items).style(Style::default().bg(t.overlay_bg)),
        list_area,
    );
    if has_scroll {
        draw_scrollbar(frame, list_area, visual_rows.len(), visible_h, start, t);
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_account_picker(
    frame: &mut Frame,
    area: Rect,
    app: &AppState,
    accounts: &[crate::provider::auth_store::AccountSummary],
    selected: usize,
    filter: &str,
    confirm_remove: Option<&str>,
    t: &ThemePalette,
) {
    let show_quota = app.provider == crate::provider::types::ProviderKind::Codex;
    let rows_per_item: u16 = if show_quota { 2 } else { 1 };
    let filtered = crate::tui::app::filter_accounts(accounts, filter);
    let desired_h = (filtered.len() as u16) * rows_per_item + 7;
    let popup = adaptive_rect(96, desired_h, 10, area);

    let title = format!(" Accounts · {} ", app.provider.as_str());
    let footer: &[(&str, &str)] = &[
        ("↑↓", "Move"),
        ("Enter", "Switch"),
        ("Ctrl+X", "Remove"),
        ("Esc", "Close"),
    ];
    let inner = modal_frame(frame, popup, title, footer, t);

    let count_label = Some(format!("{}/{}", filtered.len(), accounts.len()));
    let mut list_area = draw_search(
        frame,
        inner,
        filter,
        "Account name, email, or plan…",
        count_label,
        show_quota && app.account_quotas_pending,
        t,
    );

    if let Some(name) = confirm_remove.filter(|_| list_area.height > 1) {
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(
                format!(" ⚠ Press Ctrl+X again to remove account '{name}' · Esc cancel"),
                Style::default()
                    .fg(t.warning)
                    .bg(t.overlay_bg)
                    .add_modifier(Modifier::BOLD),
            )))
            .style(Style::default().bg(t.overlay_bg)),
            Rect {
                height: 1,
                ..list_area
            },
        );
        list_area.y += 1;
        list_area.height -= 1;
    }

    let visible_slots = (list_area.height / rows_per_item).max(1);
    let (sel, start, end) = picker_window(selected, filtered.len(), visible_slots);
    let has_scroll = filtered.len() > visible_slots as usize && list_area.width >= 16;
    let row_w = list_area.width.saturating_sub(u16::from(has_scroll)) as usize;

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
                let row_bg = if is_sel { t.active_bg } else { t.overlay_bg };
                let cursor = if is_sel { "▸" } else { " " };
                let active_dot = if acc.active { "●" } else { " " };

                let quota = app.account_quotas.get(&acc.name);
                let email = acc
                    .email
                    .as_deref()
                    .filter(|e| *e != acc.name)
                    .or_else(|| acc.account_id.as_deref().filter(|id| *id != acc.name));
                let plan = acc
                    .plan_type
                    .as_deref()
                    .or_else(|| quota.and_then(|q| q.plan_type.as_deref()));

                let mut header_spans = vec![
                    Span::styled(
                        format!(" {cursor}"),
                        Style::default()
                            .fg(if is_sel { t.accent } else { t.muted })
                            .bg(row_bg)
                            .add_modifier(Modifier::BOLD),
                    ),
                    Span::styled(
                        format!("{active_dot} "),
                        Style::default()
                            .fg(if acc.active { t.success } else { t.muted })
                            .bg(row_bg),
                    ),
                    Span::styled(
                        acc.name.clone(),
                        if is_sel {
                            Style::default()
                                .fg(t.active_fg)
                                .bg(row_bg)
                                .add_modifier(Modifier::BOLD)
                        } else if acc.active {
                            Style::default()
                                .fg(t.success)
                                .bg(row_bg)
                                .add_modifier(Modifier::BOLD)
                        } else {
                            Style::default()
                                .fg(t.text_bright)
                                .bg(row_bg)
                                .add_modifier(Modifier::BOLD)
                        },
                    ),
                ];

                if acc.active {
                    header_spans.push(Span::styled("  ", Style::default().bg(row_bg)));
                    header_spans.push(Span::styled(
                        " active ",
                        Style::default()
                            .fg(t.success)
                            .bg(if is_sel { row_bg } else { t.pill_bg }),
                    ));
                }
                if let Some(p) = plan {
                    header_spans.push(Span::styled(" ", Style::default().bg(row_bg)));
                    header_spans.push(Span::styled(
                        format!(" {p} "),
                        Style::default().fg(t.accent_alt).bg(if is_sel {
                            row_bg
                        } else {
                            t.pill_bg
                        }),
                    ));
                }
                if let Some(em) = email {
                    let used: usize = header_spans.iter().map(|s| s.content.width()).sum();
                    let avail = row_w.saturating_sub(used + 3);
                    if avail >= 6 {
                        header_spans.push(Span::styled("  ", Style::default().bg(row_bg)));
                        header_spans.push(Span::styled(
                            clip_text(em, avail),
                            Style::default()
                                .fg(if is_sel {
                                    t.active_fg
                                } else {
                                    t.text_secondary
                                })
                                .bg(row_bg),
                        ));
                    }
                }
                let header_line = Line::from(header_spans);

                if !show_quota {
                    return ListItem::new(header_line).style(Style::default().bg(row_bg));
                }

                let quota_line = if let Some(q) = quota {
                    let mut spans = vec![Span::styled("    ", Style::default().bg(row_bg))];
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
                        let col = window_color(primary);
                        spans.push(Span::styled(
                            format!("{} ", mini_bar(primary.remaining_percent())),
                            Style::default().fg(col).bg(row_bg),
                        ));
                        spans.push(Span::styled(
                            primary.format_compact(),
                            Style::default().fg(col).bg(row_bg),
                        ));
                    }
                    if let Some(secondary) = &q.secondary {
                        if q.primary.is_some() {
                            spans.push(Span::styled(
                                "  ·  ",
                                Style::default()
                                    .fg(if is_sel { t.active_fg } else { t.muted })
                                    .bg(row_bg),
                            ));
                        }
                        let col = window_color(secondary);
                        spans.push(Span::styled(
                            format!("{} ", mini_bar(secondary.remaining_percent())),
                            Style::default().fg(col).bg(row_bg),
                        ));
                        spans.push(Span::styled(
                            secondary.format_compact(),
                            Style::default().fg(col).bg(row_bg),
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
                        "    Loading 5h / 7d quota…",
                        Style::default()
                            .fg(if is_sel { t.active_fg } else { t.muted })
                            .bg(row_bg),
                    ))
                } else {
                    Line::from(Span::styled(
                        "    Quota unavailable",
                        Style::default()
                            .fg(if is_sel { t.active_fg } else { t.muted })
                            .bg(row_bg),
                    ))
                };
                ListItem::new(vec![header_line, quota_line]).style(Style::default().bg(row_bg))
            })
            .collect()
    };
    frame.render_widget(
        List::new(items).style(Style::default().bg(t.overlay_bg)),
        list_area,
    );
    if has_scroll {
        draw_scrollbar(
            frame,
            list_area,
            filtered.len(),
            visible_slots as usize,
            start,
            t,
        );
    }
}

fn mini_bar(percent: u8) -> &'static str {
    match percent {
        0 => "░░░░░",
        1..=20 => "▓░░░░",
        21..=40 => "▓▓░░░",
        41..=60 => "▓▓▓░░",
        61..=80 => "▓▓▓▓░",
        _ => "▓▓▓▓▓",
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
        .border_style(Style::default().fg(t.border))
        .style(Style::default().bg(t.overlay_bg).fg(t.text));
    let inner = outer.inner(popup);
    frame.render_widget(outer, popup);
    inner
}

fn draw_plugin_dialog(
    frame: &mut Frame,
    area: Rect,
    dialog: &crate::tui::app::PluginDialogState,
    t: &ThemePalette,
) {
    use crate::tui::app::{PluginDialogState, filter_dialog_items};

    let countdown = dialog.deadline().map(|d| {
        let secs = d
            .saturating_duration_since(std::time::Instant::now())
            .as_secs();
        format!(" ({secs}s)")
    });
    let suffix = countdown.as_deref().unwrap_or("");

    match dialog {
        PluginDialogState::Confirm {
            plugin_id,
            title,
            message,
            selected_yes,
            ..
        } => {
            let header = format!(" [{plugin_id}] {title}{suffix} ");
            let msg_lines: Vec<&str> = if message.is_empty() {
                vec!["Confirm action?"]
            } else {
                message.lines().collect()
            };
            let desired_h = (msg_lines.len() as u16 + 7).clamp(8, 18);
            let popup = adaptive_rect(76, desired_h, 8, area);
            let inner = modal_frame(
                frame,
                popup,
                header,
                &[
                    ("←→/Tab", "Switch"),
                    ("y/n", "Quick"),
                    ("Enter", "Confirm"),
                    ("Esc", "Cancel"),
                ],
                t,
            );
            if inner.height < 3 || inner.width < 10 {
                return;
            }
            let split = Layout::vertical([Constraint::Min(1), Constraint::Length(2)]).split(inner);
            let body: Vec<Line> = msg_lines
                .into_iter()
                .map(|l| Line::from(Span::styled(format!("  {l}"), Style::default().fg(t.text))))
                .collect();
            frame.render_widget(
                Paragraph::new(body)
                    .wrap(ratatui::widgets::Wrap { trim: false })
                    .style(Style::default().bg(t.overlay_bg)),
                split[0],
            );
            let yes_style = if *selected_yes {
                Style::default()
                    .fg(t.active_fg)
                    .bg(t.active_bg)
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::default().fg(t.text_secondary).bg(t.overlay_bg)
            };
            let no_style = if !*selected_yes {
                Style::default()
                    .fg(t.active_fg)
                    .bg(t.active_bg)
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::default().fg(t.text_secondary).bg(t.overlay_bg)
            };
            let buttons = Line::from(vec![
                Span::raw("  "),
                Span::styled(" [ Yes ] ", yes_style),
                Span::raw("   "),
                Span::styled(" [ No ] ", no_style),
            ]);
            frame.render_widget(
                Paragraph::new(buttons).style(Style::default().bg(t.overlay_bg)),
                split[1],
            );
        }
        PluginDialogState::Select {
            plugin_id,
            title,
            items,
            selected,
            filter,
            ..
        } => {
            let header = format!(" [{plugin_id}] {title}{suffix} ");
            let visible = filter_dialog_items(items, filter);
            let desired_h = (visible.len() as u16 + 7).clamp(9, 20);
            let popup = adaptive_rect(86, desired_h, 9, area);
            let inner = modal_frame(
                frame,
                popup,
                header,
                &[("↑↓", "Move"), ("Enter", "Select"), ("Esc", "Cancel")],
                t,
            );
            if inner.height < 2 || inner.width < 8 {
                return;
            }
            let count_label = Some(format!("{}/{}", visible.len(), items.len()));
            let body = draw_search(
                frame,
                inner,
                filter,
                "Filter options…",
                count_label,
                false,
                t,
            );
            if visible.is_empty() {
                frame.render_widget(
                    Paragraph::new(Span::styled(
                        "  Nothing matches.",
                        Style::default().fg(t.muted),
                    ))
                    .style(Style::default().bg(t.overlay_bg)),
                    body,
                );
                return;
            }
            let height = body.height as usize;
            let sel = (*selected).min(visible.len() - 1);
            let start = (sel + 1).saturating_sub(height);
            let width = body.width.saturating_sub(3) as usize;
            let rows: Vec<Line> = visible
                .iter()
                .enumerate()
                .skip(start)
                .take(height)
                .map(|(i, (_, item))| {
                    let active = i == sel;
                    let row_bg = if active { t.active_bg } else { t.overlay_bg };
                    let marker = if active { "▸ " } else { "  " };
                    Line::from(vec![
                        Span::styled(
                            format!(" {marker}"),
                            Style::default()
                                .fg(if active { t.accent } else { t.muted })
                                .bg(row_bg)
                                .add_modifier(Modifier::BOLD),
                        ),
                        Span::styled(
                            clip_text(item, width),
                            Style::default()
                                .fg(if active { t.active_fg } else { t.text_bright })
                                .bg(row_bg),
                        ),
                    ])
                })
                .collect();
            frame.render_widget(
                Paragraph::new(rows).style(Style::default().bg(t.overlay_bg)),
                body,
            );
        }
        PluginDialogState::Input {
            plugin_id,
            title,
            placeholder,
            value,
            ..
        } => {
            let header = format!(" [{plugin_id}] {title}{suffix} ");
            let popup = adaptive_rect(76, 8, 8, area);
            let inner = modal_frame(
                frame,
                popup,
                header,
                &[("Enter", "Submit"), ("Esc", "Cancel")],
                t,
            );
            if inner.height < 2 || inner.width < 8 {
                return;
            }
            let display = if value.is_empty() {
                Span::styled(
                    format!(
                        "  {}",
                        if placeholder.is_empty() {
                            "Type response…"
                        } else {
                            placeholder
                        }
                    ),
                    Style::default().fg(t.muted),
                )
            } else {
                Span::styled(format!("  {value}▏"), Style::default().fg(t.text_bright))
            };
            frame.render_widget(
                Paragraph::new(Line::from(display)).style(Style::default().bg(t.overlay_bg)),
                inner,
            );
        }
    }
}

fn draw_list(frame: &mut Frame, area: Rect, list: &ListPicker, t: &ThemePalette) {
    let entries = list.visible();
    let desired_h = (entries.len() as u16) + 7;
    let popup = adaptive_rect(98, desired_h, 11, area);

    let (title, placeholder, footer): (&str, &str, &[(&str, &str)]) = match list.kind {
        ListKind::Plugins => (
            " Plugins · only enable trusted code ",
            "Filter plugins…",
            &[("↑↓", "Move"), ("Enter", "Toggle"), ("Esc", "Close")],
        ),
        ListKind::History => (
            " Prompt History ",
            "Filter prompts…",
            &[
                ("↑↓", "Move"),
                ("Ctrl+R", "Next"),
                ("Enter", "Insert"),
                ("Esc", "Close"),
            ],
        ),
        ListKind::Restore => (
            " Undo File Edit ",
            "Filter by file path or #id…",
            &[("↑↓", "Move"), ("Enter", "Revert"), ("Esc", "Close")],
        ),
    };
    let inner = modal_frame(frame, popup, title, footer, t);
    if inner.height < 2 || inner.width < 8 {
        return;
    }

    let count_label = Some(format!("{}/{}", entries.len(), list.entries.len()));
    let body = draw_search(
        frame,
        inner,
        &list.filter,
        placeholder,
        count_label,
        false,
        t,
    );

    if entries.is_empty() {
        let empty = Span::styled("  Nothing matches.", Style::default().fg(t.muted));
        frame.render_widget(
            Paragraph::new(empty).style(Style::default().bg(t.overlay_bg)),
            body,
        );
        return;
    }

    let height = body.height as usize;
    let selected = list.selected.min(entries.len() - 1);
    let start = (selected + 1).saturating_sub(height);
    let has_scroll = entries.len() > height && body.width >= 16;
    let width = body.width.saturating_sub(u16::from(has_scroll)) as usize;
    let dir_style = muted_dir_style(t);

    let rows: Vec<Line> = entries
        .iter()
        .enumerate()
        .skip(start)
        .take(height)
        .map(|(i, entry)| {
            let active = i == selected;
            let row_bg = if active { t.active_bg } else { t.overlay_bg };
            let detail_budget = width / 2;
            let detail = clip_text(&entry.detail, detail_budget);
            let label_budget = width.saturating_sub(detail.width() + 5);

            let prefix_style = if active {
                Style::default()
                    .fg(t.accent)
                    .bg(row_bg)
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::default().fg(t.muted).bg(row_bg)
            };
            let main_style = if active {
                Style::default()
                    .fg(t.active_fg)
                    .bg(row_bg)
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::default().fg(t.text_bright).bg(row_bg)
            };

            let mut spans = vec![Span::styled(
                if active { " ▸ " } else { "   " },
                prefix_style,
            )];

            let label_used_w = if list.kind == ListKind::Restore
                && let Some(path_str) = entry.label.strip_prefix("↶ ")
            {
                spans.push(Span::styled(
                    "↶ ",
                    Style::default()
                        .fg(if active { t.active_fg } else { t.warning })
                        .bg(row_bg),
                ));
                let p_budget = label_budget.saturating_sub(2);
                if active {
                    let clipped = clip_path(path_str, p_budget);
                    let w = 2 + clipped.width();
                    spans.push(Span::styled(clipped, main_style));
                    w
                } else {
                    let path_spans = styled_path_spans(
                        path_str,
                        p_budget,
                        dir_style.bg(row_bg),
                        Style::default().fg(t.text_bright).bg(row_bg),
                    );
                    let w = 2 + path_spans.iter().map(|s| s.content.width()).sum::<usize>();
                    spans.extend(path_spans);
                    w
                }
            } else {
                let label = clip_text(&entry.label, label_budget);
                let w = label.width();
                spans.push(Span::styled(label, main_style));
                w
            };

            let gap = width.saturating_sub(3 + label_used_w + detail.width() + 1);
            spans.push(Span::styled(
                " ".repeat(gap.max(1)),
                Style::default().bg(row_bg),
            ));

            if list.kind == ListKind::Restore && !active {
                spans.extend(style_restore_detail(&detail, row_bg, t));
            } else {
                spans.push(Span::styled(
                    detail,
                    Style::default()
                        .fg(if active { t.active_fg } else { t.muted })
                        .bg(row_bg),
                ));
            }
            Line::from(spans)
        })
        .collect();
    frame.render_widget(
        Paragraph::new(rows).style(Style::default().bg(t.overlay_bg)),
        body,
    );
    if has_scroll {
        draw_scrollbar(frame, body, entries.len(), height, start, t);
    }
}

fn style_restore_detail(
    detail: &str,
    bg: ratatui::style::Color,
    t: &ThemePalette,
) -> Vec<Span<'static>> {
    let mut spans = Vec::new();
    for (idx, part) in detail.split(" · ").enumerate() {
        if idx > 0 {
            spans.push(Span::styled(" · ", Style::default().fg(t.border).bg(bg)));
        }
        let color = match part.trim() {
            "created" => t.success,
            "edit" => t.warning,
            "write" => t.info,
            _ => t.muted,
        };
        spans.push(Span::styled(
            part.to_owned(),
            Style::default().fg(color).bg(bg),
        ));
    }
    spans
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
    let desired_h = (lines.len() as u16).saturating_add(4);
    let popup = adaptive_rect(116, desired_h, 14, area);

    let total = lines.len();
    let est_inner_h = popup.height.saturating_sub(3).max(1) as usize;
    let clamped_scroll = (*scroll).min(total.saturating_sub(est_inner_h));
    let header_title = if total > est_inner_h {
        let first = clamped_scroll + 1;
        let last = (clamped_scroll + est_inner_h).min(total);
        let pct = (last * 100) / total.max(1);
        format!(" {title} · {first}–{last}/{total} ({pct}%) ")
    } else {
        format!(" {title} · {total} lines ")
    };

    let footer: &[(&str, &str)] = &[
        ("↑↓", "Scroll"),
        ("PgUp/Dn", "Page"),
        ("←→", "Pan"),
        ("0", "Reset"),
        ("Esc", "Close"),
    ];
    let inner = modal_frame(frame, popup, header_title, footer, t);
    let height = inner.height as usize;
    let has_scroll = total > height && inner.width >= 16;
    let width = inner.width.saturating_sub(u16::from(has_scroll)) as usize;
    *pager_rows = height;
    *pager_cols = width;
    let max_scroll = lines.len().saturating_sub(height.max(1));
    *scroll = (*scroll).min(max_scroll);
    let max_line_w = lines.iter().map(|l| l.width()).max().unwrap_or(0);
    *hscroll = (*hscroll).min(max_line_w.saturating_sub(width));
    let start = *scroll;
    let col_start = (*hscroll).min(u16::MAX as usize) as u16;
    let col_end = (*hscroll + width.saturating_sub(1)).min(u16::MAX as usize) as u16;
    let is_tools = title == "Tools";

    let rows: Vec<Line> = lines[start..]
        .iter()
        .take(height)
        .map(|line| {
            let visible = if *hscroll == 0 {
                clip_text(line, width)
            } else {
                crate::tui::selection::slice_by_display_cols(line, col_start, col_end)
            };
            if is_tools {
                return style_tools_line(&visible, t);
            }
            let style = if line.starts_with("diff ")
                || line.starts_with("+++")
                || line.starts_with("---")
            {
                Style::default().fg(t.warning).add_modifier(Modifier::BOLD)
            } else if line.starts_with("@@") || line.starts_with("● tool face") {
                Style::default().fg(t.accent).add_modifier(Modifier::BOLD)
            } else if line.starts_with("│ TOOL ") {
                Style::default()
                    .fg(t.text_bright)
                    .add_modifier(Modifier::BOLD)
            } else if line.starts_with('+') {
                Style::default().fg(t.success)
            } else if line.starts_with('-') {
                Style::default().fg(t.error)
            } else {
                Style::default().fg(t.text)
            };
            Line::from(Span::styled(visible, style))
        })
        .collect();
    frame.render_widget(
        Paragraph::new(rows).style(Style::default().bg(t.overlay_bg)),
        inner,
    );
    if has_scroll {
        draw_scrollbar(frame, inner, total, height, start, t);
    }
}

fn style_tools_line(line: &str, t: &ThemePalette) -> Line<'static> {
    if line.starts_with("● tool face") {
        return Line::from(Span::styled(
            line.to_owned(),
            Style::default().fg(t.accent).add_modifier(Modifier::BOLD),
        ));
    }
    if line.starts_with('┌') || line.starts_with('├') || line.starts_with('└') {
        return Line::from(Span::styled(line.to_owned(), Style::default().fg(t.border)));
    }
    if line.starts_with("│ TOOL ") {
        return Line::from(Span::styled(
            line.to_owned(),
            Style::default()
                .fg(t.text_bright)
                .add_modifier(Modifier::BOLD),
        ));
    }
    if (line.starts_with("MCP servers")
        || line.starts_with("Script tools")
        || line.starts_with("Local skills"))
        && let Some((head, rest)) = line.split_once(':')
    {
        return Line::from(vec![
            Span::styled(
                format!("{head}:"),
                Style::default().fg(t.accent).add_modifier(Modifier::BOLD),
            ),
            Span::styled(rest.to_owned(), Style::default().fg(t.text_secondary)),
        ]);
    }
    if line.starts_with('│') {
        let mut spans = Vec::new();
        let parts: Vec<&str> = line.split('│').collect();
        for (i, part) in parts.iter().enumerate() {
            if i > 0 {
                spans.push(Span::styled("│", Style::default().fg(t.border)));
            }
            if part.is_empty() {
                continue;
            }
            let trimmed = part.trim();
            let style = match i {
                // Column 1: TOOL name
                1 => Style::default()
                    .fg(t.text_bright)
                    .add_modifier(Modifier::BOLD),
                // Column 2: SOURCE
                2 => Style::default().fg(t.muted),
                // Column 3: MODE
                3 => match trimmed {
                    "resident" => Style::default().fg(t.info),
                    _ => Style::default().fg(t.text_secondary),
                },
                // Column 4: STATE
                4 => match trimmed {
                    "live" => Style::default().fg(t.success).add_modifier(Modifier::BOLD),
                    _ => Style::default().fg(t.muted),
                },
                // Column 5: CALLS
                5 => {
                    if trimmed == "-" {
                        Style::default().fg(t.muted)
                    } else {
                        Style::default().fg(t.text_bright)
                    }
                }
                // Column 6: FAIL
                6 => {
                    if trimmed != "-" && trimmed != "0" {
                        Style::default().fg(t.error).add_modifier(Modifier::BOLD)
                    } else {
                        Style::default().fg(t.muted)
                    }
                }
                _ => Style::default().fg(t.text_secondary),
            };
            spans.push(Span::styled((*part).to_owned(), style));
        }
        return Line::from(spans);
    }
    Line::from(Span::styled(line.to_owned(), Style::default().fg(t.text)))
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
    confirm_delete: Option<&crate::agent::session::SessionSummary>,
    notice: Option<&str>,
    t: &ThemePalette,
) {
    let filtered = filter_sessions(sessions, filter);
    let desired_h = (filtered.len() as u16) + 9;
    let popup = adaptive_rect(108, desired_h, 12, area);

    let footer: &[(&str, &str)] = &[
        ("↑↓", "Move"),
        ("Tab", "Scope"),
        ("Enter", "Resume"),
        ("Del", "Delete"),
        ("Esc", "Close"),
    ];
    let inner = modal_frame(frame, popup, " Resume Session ", footer, t);

    // Scope switcher bar (keeps "Current Workspace" and "All Workspaces" visible).
    let content_area = if inner.height >= 4 {
        let split = Layout::vertical([Constraint::Length(2), Constraint::Min(1)]).split(inner);
        let cur_style = if !all_workspaces {
            Style::default()
                .fg(t.active_fg)
                .bg(t.active_bg)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(t.text_secondary).bg(t.pill_bg)
        };
        let all_style = if all_workspaces {
            Style::default()
                .fg(t.active_fg)
                .bg(t.active_bg)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(t.text_secondary).bg(t.pill_bg)
        };
        let cur_lbl = if !all_workspaces {
            " ● Current Workspace "
        } else {
            " Current Workspace "
        };
        let all_lbl = if all_workspaces {
            " ● All Workspaces "
        } else {
            " All Workspaces "
        };
        let scope_line = Line::from(vec![
            Span::styled(" ", Style::default().bg(t.overlay_bg)),
            Span::styled(cur_lbl, cur_style),
            Span::styled("  ", Style::default().bg(t.overlay_bg)),
            Span::styled(all_lbl, all_style),
        ]);
        frame.render_widget(
            Paragraph::new(scope_line)
                .style(Style::default().bg(t.overlay_bg))
                .block(
                    Block::default()
                        .borders(Borders::BOTTOM)
                        .border_style(Style::default().fg(t.border))
                        .style(Style::default().bg(t.overlay_bg)),
                ),
            split[0],
        );
        split[1]
    } else {
        inner
    };

    let count_label = if sessions.is_empty() && app.sessions_pending {
        None
    } else if filter.is_empty() {
        Some(format!("{} sessions", sessions.len()))
    } else {
        Some(format!("{}/{}", filtered.len(), sessions.len()))
    };
    let mut list = draw_search(
        frame,
        content_area,
        filter,
        "Search prompt, ID, or workspace…",
        count_label,
        app.sessions_pending,
        t,
    );

    let confirmation = confirm_delete.map(|session| {
        format!(
            "⚠ Del again: permanently delete {} · Esc: cancel",
            session.session_id
        )
    });
    if let Some((banner, banner_style)) = confirmation
        .as_deref()
        .map(|s| {
            (
                s,
                Style::default()
                    .fg(t.warning)
                    .bg(t.overlay_bg)
                    .add_modifier(Modifier::BOLD),
            )
        })
        .or_else(|| {
            notice.map(|s| {
                let col = if s.starts_with("Cannot") || s.contains("failed") {
                    t.error
                } else {
                    t.info
                };
                (s, Style::default().fg(col).bg(t.overlay_bg))
            })
        })
        .filter(|_| list.height > 0)
    {
        frame.render_widget(
            Paragraph::new(Span::styled(format!(" {banner}"), banner_style))
                .style(Style::default().bg(t.overlay_bg)),
            Rect { height: 1, ..list },
        );
        list.y += 1;
        list.height -= 1;
    }

    let (sel, start, end) = picker_window(selected, filtered.len(), list.height);
    let has_scroll = filtered.len() > list.height as usize && list.width >= 16;
    let row_w = list.width.saturating_sub(u16::from(has_scroll)) as usize;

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
                let row_bg = if is_sel { t.active_bg } else { t.overlay_bg };
                let cursor = if is_sel { " ▸ " } else { "   " };
                // A random suffix alone is not a valid --session prefix. Show the full
                // generated ID so it can be copied directly into --recover.
                let sid_short: String = s.session_id.chars().take(20).collect();
                let sid_token = if is_cur {
                    format!("●{sid_short}")
                } else {
                    format!(" {sid_short}")
                };
                let meta = format!("{} msgs, {} ckts", s.message_count, s.checkpoint_count);
                let prompt = s
                    .first_prompt
                    .split_whitespace()
                    .collect::<Vec<_>>()
                    .join(" ");
                let date: String = s.updated_at.chars().take(10).collect();

                let cursor_style = if is_sel {
                    Style::default()
                        .fg(t.accent)
                        .bg(row_bg)
                        .add_modifier(Modifier::BOLD)
                } else {
                    Style::default().fg(t.muted).bg(row_bg)
                };
                let sid_style = if is_cur {
                    Style::default()
                        .fg(t.success)
                        .bg(row_bg)
                        .add_modifier(Modifier::BOLD)
                } else if is_sel {
                    Style::default().fg(t.active_fg).bg(row_bg)
                } else {
                    Style::default().fg(t.muted).bg(row_bg)
                };
                let prompt_style = if is_sel {
                    Style::default()
                        .fg(t.active_fg)
                        .bg(row_bg)
                        .add_modifier(Modifier::BOLD)
                } else if is_cur {
                    Style::default().fg(t.text_bright).bg(row_bg)
                } else {
                    Style::default().fg(t.text).bg(row_bg)
                };
                let meta_style = if is_sel {
                    Style::default().fg(t.active_fg).bg(row_bg)
                } else {
                    Style::default().fg(t.text_secondary).bg(row_bg)
                };
                let muted_style = if is_sel {
                    Style::default().fg(t.active_fg).bg(row_bg)
                } else {
                    Style::default().fg(t.muted).bg(row_bg)
                };

                let mut spans = vec![Span::styled(cursor, cursor_style)];
                if all_workspaces {
                    let path = &s.workspace_label;
                    let path_budget = row_w.saturating_sub(24).min(row_w * 42 / 100);
                    let source = if path.width() <= path_budget {
                        path.clone()
                    } else {
                        let reversed: String = path.chars().rev().collect();
                        clip_text(&reversed, path_budget).chars().rev().collect()
                    };
                    let prompt_budget =
                        row_w.saturating_sub(3 + sid_token.width() + 2 + source.width() + 2 + 1);
                    let prompt_disp = clip_text(&prompt, prompt_budget);
                    spans.push(Span::styled(sid_token, sid_style));
                    spans.push(Span::styled("  ", Style::default().bg(row_bg)));
                    spans.push(Span::styled(source, meta_style));
                    spans.push(Span::styled("  ", Style::default().bg(row_bg)));
                    spans.push(Span::styled(prompt_disp, prompt_style));
                } else if row_w >= 82 {
                    // Prompt first (most salient), right-aligned metadata (meta · date · sid).
                    let right_meta = format!("{meta:<16}  {date}  {sid_token} ");
                    let prompt_budget = row_w.saturating_sub(3 + right_meta.width() + 2);
                    let prompt_disp = clip_text(&prompt, prompt_budget);
                    let gap = row_w.saturating_sub(3 + prompt_disp.width() + right_meta.width());
                    spans.push(Span::styled(prompt_disp, prompt_style));
                    spans.push(Span::styled(
                        " ".repeat(gap.max(1)),
                        Style::default().bg(row_bg),
                    ));
                    spans.push(Span::styled(format!("{meta:<16}  "), meta_style));
                    spans.push(Span::styled(format!("{date}  "), muted_style));
                    spans.push(Span::styled(format!("{sid_token} "), sid_style));
                } else {
                    let prompt_budget = row_w.saturating_sub(3 + sid_token.width() + 4);
                    let prompt_disp = clip_text(&prompt, prompt_budget);
                    spans.push(Span::styled(prompt_disp, prompt_style));
                    spans.push(Span::styled(" · ", muted_style));
                    spans.push(Span::styled(sid_token, sid_style));
                }

                ListItem::new(Line::from(spans)).style(Style::default().bg(row_bg))
            })
            .collect()
    };
    frame.render_widget(
        List::new(items).style(Style::default().bg(t.overlay_bg)),
        list,
    );
    if has_scroll {
        draw_scrollbar(frame, list, filtered.len(), list.height as usize, start, t);
    }
}

pub(super) fn draw_help_overlay(
    frame: &mut Frame,
    area: Rect,
    scroll: &mut usize,
    t: &ThemePalette,
) {
    let wide = area.width >= 100;
    let desired_h: u16 = if wide { 22 } else { 32 };
    let popup = adaptive_rect(116, desired_h, 14, area);
    let footer: &[(&str, &str)] = &[
        ("↑↓", "Scroll"),
        ("/", "Autocomplete"),
        ("!cmd", "Shell"),
        ("@file", "File"),
        ("Esc", "Close"),
    ];
    let inner = modal_frame(frame, popup, " Slash Commands · /help ", footer, t);
    if inner.height == 0 || inner.width < 12 {
        return;
    }

    let build_category_lines = |cats: &[CommandCategory], col_w: usize| -> Vec<Line<'static>> {
        let mut lines = Vec::new();
        for (c_idx, &cat) in cats.iter().enumerate() {
            if c_idx > 0 {
                lines.push(Line::default());
            }
            let cat_color = category_color(cat, t);
            lines.push(Line::from(vec![
                Span::styled(
                    format!(" ▸ {} ", cat.title()),
                    Style::default()
                        .fg(cat_color)
                        .bg(t.overlay_bg)
                        .add_modifier(Modifier::BOLD),
                ),
                Span::styled(
                    "─".repeat(col_w.saturating_sub(cat.title().width() + 5)),
                    Style::default().fg(t.border).bg(t.overlay_bg),
                ),
            ]));
            let cmds: Vec<_> = SLASH_COMMANDS
                .iter()
                .filter(|c| c.category == cat && c.name != "/exit")
                .collect();
            let name_w = cmds
                .iter()
                .map(|c| c.name.width())
                .max()
                .unwrap_or(10)
                .clamp(10, 16);
            for cmd in cmds {
                let pad = " ".repeat(name_w.saturating_sub(cmd.name.width()));
                let mut spans = vec![
                    Span::styled("   ", Style::default().bg(t.overlay_bg)),
                    Span::styled(
                        format!("{}{pad}", cmd.name),
                        Style::default()
                            .fg(t.accent)
                            .bg(t.overlay_bg)
                            .add_modifier(Modifier::BOLD),
                    ),
                    Span::styled(" ", Style::default().bg(t.overlay_bg)),
                ];
                let used = 3 + name_w + 1;
                let rem = col_w.saturating_sub(used);
                if !cmd.usage.is_empty() && rem >= 32 {
                    let u = clip_text(cmd.usage, (rem * 38 / 100).min(20));
                    let desc_rem = rem.saturating_sub(u.width() + 2);
                    spans.push(Span::styled(
                        u,
                        Style::default().fg(t.warning).bg(t.overlay_bg),
                    ));
                    spans.push(Span::styled("  ", Style::default().bg(t.overlay_bg)));
                    spans.push(Span::styled(
                        clip_text(cmd.description, desc_rem),
                        Style::default().fg(t.text_secondary).bg(t.overlay_bg),
                    ));
                } else {
                    spans.push(Span::styled(
                        clip_text(cmd.description, rem),
                        Style::default().fg(t.text_secondary).bg(t.overlay_bg),
                    ));
                }
                lines.push(Line::from(spans));
            }
        }
        lines
    };

    if wide && inner.width >= 92 {
        let cols = Layout::horizontal([
            Constraint::Percentage(50),
            Constraint::Length(1),
            Constraint::Percentage(50),
        ])
        .split(inner);
        let left_lines = build_category_lines(
            &[CommandCategory::Session, CommandCategory::Model],
            cols[0].width as usize,
        );
        let right_lines = build_category_lines(
            &[
                CommandCategory::Workspace,
                CommandCategory::Interface,
                CommandCategory::System,
            ],
            cols[2].width as usize,
        );
        let max_len = left_lines.len().max(right_lines.len());
        let height = inner.height as usize;
        *scroll = (*scroll).min(max_len.saturating_sub(height));
        frame.render_widget(
            Paragraph::new(
                left_lines
                    .into_iter()
                    .skip(*scroll)
                    .take(height)
                    .collect::<Vec<_>>(),
            )
            .style(Style::default().bg(t.overlay_bg)),
            cols[0],
        );
        let sep_lines: Vec<Line> = (0..inner.height)
            .map(|_| Line::from(Span::styled("│", Style::default().fg(t.border))))
            .collect();
        frame.render_widget(
            Paragraph::new(sep_lines).style(Style::default().bg(t.overlay_bg)),
            cols[1],
        );
        frame.render_widget(
            Paragraph::new(
                right_lines
                    .into_iter()
                    .skip(*scroll)
                    .take(height)
                    .collect::<Vec<_>>(),
            )
            .style(Style::default().bg(t.overlay_bg)),
            cols[2],
        );
        if max_len > height {
            draw_scrollbar(frame, inner, max_len, height, *scroll, t);
        }
    } else {
        let height = inner.height as usize;
        let all_lines = build_category_lines(
            &CommandCategory::ALL,
            inner.width.saturating_sub(1) as usize,
        );
        let total = all_lines.len();
        *scroll = (*scroll).min(total.saturating_sub(height));
        frame.render_widget(
            Paragraph::new(
                all_lines
                    .into_iter()
                    .skip(*scroll)
                    .take(height)
                    .collect::<Vec<_>>(),
            )
            .style(Style::default().bg(t.overlay_bg)),
            inner,
        );
        if total > height {
            draw_scrollbar(frame, inner, total, height, *scroll, t);
        }
    }
}

pub(super) fn draw_hotkeys_overlay(
    frame: &mut Frame,
    area: Rect,
    scroll: &mut usize,
    t: &ThemePalette,
) {
    let wide = area.width >= 96 && area.height >= 24;
    let desired_h: u16 = if wide { 27 } else { 38 };
    let popup = adaptive_rect(116, desired_h, 14, area);
    let footer: &[(&str, &str)] = &[("↑↓", "Scroll"), ("PgUp/Dn", "Page"), ("Esc", "Close")];
    let inner = modal_frame(frame, popup, " Keyboard Shortcuts · /hotkeys ", footer, t);
    if inner.height == 0 || inner.width < 12 {
        return;
    }

    let left_sections: &[(&str, &[(&str, &str)])] = &[
        (
            "Editing & Navigation",
            &[
                ("Enter", "Send / run command"),
                (
                    "Alt/Shift+Enter Ctrl+J",
                    "Insert newline (or \\ then Enter)",
                ),
                ("←/→ Home/End Ctrl+A/E", "Move cursor"),
                ("Alt/Ctrl+←/→ Alt+B/F", "Move by word"),
                (
                    "Ctrl+W Alt+D / Ctrl+K U",
                    "Delete word / to line end, start",
                ),
                ("Ctrl+Y", "Paste what was deleted"),
                ("Ctrl+↑ / ↓", "Move between input lines"),
                ("Ctrl+G", "Edit the message in $EDITOR"),
                ("@ / !", "Complete a file / run a shell command"),
            ],
        ),
        (
            "History & System",
            &[
                ("Up / Down", "Move between lines, then input history"),
                ("Ctrl+R", "Search input history"),
                ("Esc Esc", "Go back to an earlier message"),
                ("F2", "Cycle job details / preview / hidden"),
                ("F3", "Cycle subagent details / preview / hidden"),
                ("F5 / Ctrl+Z", "Redraw / suspend"),
                ("Ctrl+C", "Clear / twice to quit"),
                ("Ctrl+D", "Quit immediately"),
            ],
        ),
    ];

    let right_sections: &[(&str, &[(&str, &str)])] = &[
        (
            "Follow-up queue",
            &[
                ("Enter (while busy)", "Queue follow-up"),
                ("Alt+M", "Send queued message immediately"),
                ("Alt+Up", "Edit last queued message"),
                ("Alt+X", "Clear queue"),
                ("Esc (while busy)", "Stop turn / pause queue"),
            ],
        ),
        (
            "Commands",
            &[
                ("/", "Open command menu"),
                ("/plugin", "Manage installed plugins"),
                ("/theme", "Switch display theme (4 themes)"),
                ("Ctrl+L", "Open model picker (/model)"),
                ("/jobs / ← (empty input)", "Open background job details"),
                ("/subagents / F3", "Open subagent details"),
                ("Ctrl+S in /model", "Select and save default model"),
                ("↑/↓ Tab Enter", "Select / complete / run"),
                ("Esc", "Close menu"),
            ],
        ),
        (
            "Transcript",
            &[
                ("Mouse Drag", "Select and copy"),
                ("Wheel / click", "Scroll / jump to bottom"),
                ("Esc (scrolled up)", "Jump to bottom"),
                ("PgUp / PgDn", "Scroll one page"),
                ("Ctrl+U / Ctrl+F", "Scroll half page (empty input)"),
                ("Shift+↑ / ↓", "Scroll 3 lines"),
                ("End (empty input)", "Jump to bottom"),
                ("Ctrl+T / O", "Toggle thinking / tools"),
                ("Shift+Tab", "Cycle model thinking effort"),
            ],
        ),
    ];

    let build_section_lines =
        |sections: &[(&str, &[(&str, &str)])], col_w: usize| -> Vec<Line<'static>> {
            let mut lines = Vec::new();
            let key_w = (col_w * 42 / 100).clamp(16, 25);
            for (s_idx, (title, entries)) in sections.iter().enumerate() {
                if s_idx > 0 {
                    lines.push(Line::default());
                }
                lines.push(Line::from(vec![
                    Span::styled(
                        format!(" ▸ {title} "),
                        Style::default()
                            .fg(t.warning)
                            .bg(t.overlay_bg)
                            .add_modifier(Modifier::BOLD),
                    ),
                    Span::styled(
                        "─".repeat(col_w.saturating_sub(title.width() + 5)),
                        Style::default().fg(t.border).bg(t.overlay_bg),
                    ),
                ]));
                for &(key, desc) in *entries {
                    let k = clip_text(key, key_w);
                    let pad = " ".repeat(key_w.saturating_sub(k.width()));
                    let desc_budget = col_w.saturating_sub(3 + key_w + 2);
                    lines.push(Line::from(vec![
                        Span::styled("   ", Style::default().bg(t.overlay_bg)),
                        Span::styled(
                            format!("{k}{pad}"),
                            Style::default()
                                .fg(t.accent)
                                .bg(t.overlay_bg)
                                .add_modifier(Modifier::BOLD),
                        ),
                        Span::styled("  ", Style::default().bg(t.overlay_bg)),
                        Span::styled(
                            clip_text(desc, desc_budget),
                            Style::default().fg(t.text_secondary).bg(t.overlay_bg),
                        ),
                    ]));
                }
            }
            lines
        };

    if wide && inner.width >= 90 {
        let cols = Layout::horizontal([
            Constraint::Percentage(50),
            Constraint::Length(1),
            Constraint::Percentage(50),
        ])
        .split(inner);
        let left_lines = build_section_lines(left_sections, cols[0].width as usize);
        let right_lines = build_section_lines(right_sections, cols[2].width as usize);
        let max_len = left_lines.len().max(right_lines.len());
        let height = inner.height as usize;
        *scroll = (*scroll).min(max_len.saturating_sub(height));
        frame.render_widget(
            Paragraph::new(
                left_lines
                    .into_iter()
                    .skip(*scroll)
                    .take(height)
                    .collect::<Vec<_>>(),
            )
            .style(Style::default().bg(t.overlay_bg)),
            cols[0],
        );
        let sep_lines: Vec<Line> = (0..inner.height)
            .map(|_| Line::from(Span::styled("│", Style::default().fg(t.border))))
            .collect();
        frame.render_widget(
            Paragraph::new(sep_lines).style(Style::default().bg(t.overlay_bg)),
            cols[1],
        );
        frame.render_widget(
            Paragraph::new(
                right_lines
                    .into_iter()
                    .skip(*scroll)
                    .take(height)
                    .collect::<Vec<_>>(),
            )
            .style(Style::default().bg(t.overlay_bg)),
            cols[2],
        );
        if max_len > height {
            draw_scrollbar(frame, inner, max_len, height, *scroll, t);
        }
    } else {
        let mut all_sections = Vec::with_capacity(left_sections.len() + right_sections.len());
        all_sections.extend_from_slice(left_sections);
        all_sections.extend_from_slice(right_sections);
        let lines = build_section_lines(&all_sections, inner.width.saturating_sub(1) as usize);
        let total = lines.len();
        let height = inner.height as usize;
        *scroll = (*scroll).min(total.saturating_sub(height));
        frame.render_widget(
            Paragraph::new(
                lines
                    .into_iter()
                    .skip(*scroll)
                    .take(height)
                    .collect::<Vec<_>>(),
            )
            .style(Style::default().bg(t.overlay_bg)),
            inner,
        );
        if total > height {
            draw_scrollbar(frame, inner, total, height, *scroll, t);
        }
    }
}

fn adaptive_rect(max_w: u16, desired_h: u16, min_h: u16, area: Rect) -> Rect {
    if area.width < 72 || area.height < 22 {
        return area;
    }
    let w = area
        .width
        .saturating_sub(4)
        .min(max_w)
        .max(area.width.min(56));
    let max_h = area.height.saturating_sub(2).max(1);
    let h = desired_h.clamp(min_h.min(max_h), max_h);
    let x = area.x + area.width.saturating_sub(w) / 2;
    let y = area.y + area.height.saturating_sub(h) / 2;
    Rect::new(x, y, w, h)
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

fn modal_frame(
    frame: &mut Frame,
    popup: Rect,
    title: impl Into<std::borrow::Cow<'static, str>>,
    footer_hints: &[(&str, &str)],
    t: &ThemePalette,
) -> Rect {
    frame.render_widget(Clear, popup);
    let outer = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .title(Span::styled(
            title,
            Style::default().fg(t.accent).add_modifier(Modifier::BOLD),
        ))
        .border_style(Style::default().fg(t.border))
        .style(Style::default().bg(t.overlay_bg).fg(t.text));
    let inner = outer.inner(popup);
    frame.render_widget(outer, popup);

    if footer_hints.is_empty() || inner.height < 3 {
        return inner;
    }
    let split = Layout::vertical([Constraint::Min(1), Constraint::Length(1)]).split(inner);
    let mut footer_spans = vec![Span::styled(" ", Style::default().bg(t.overlay_bg))];
    footer_spans.extend(format_footer_hints(footer_hints, t));
    frame.render_widget(
        Paragraph::new(Line::from(footer_spans)).style(Style::default().bg(t.overlay_bg)),
        split[1],
    );
    split[0]
}

fn format_footer_hints(hints: &[(&str, &str)], t: &ThemePalette) -> Vec<Span<'static>> {
    let mut spans = Vec::with_capacity(hints.len() * 4);
    for (idx, &(key, desc)) in hints.iter().enumerate() {
        if idx > 0 {
            spans.push(Span::styled(
                " · ",
                Style::default().fg(t.border).bg(t.overlay_bg),
            ));
        }
        spans.push(Span::styled(
            key.to_owned(),
            Style::default()
                .fg(t.accent)
                .bg(t.overlay_bg)
                .add_modifier(Modifier::BOLD),
        ));
        if !desc.is_empty() {
            spans.push(Span::styled(
                format!(" {desc}"),
                Style::default().fg(t.text_secondary).bg(t.overlay_bg),
            ));
        }
    }
    spans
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
        .border_style(Style::default().fg(t.border))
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
    count_label: Option<String>,
    pending: bool,
    t: &ThemePalette,
) -> Rect {
    let parts = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Length(2), Constraint::Min(1)])
        .split(inner);

    let mut left_spans = if filter.is_empty() {
        vec![
            Span::styled(" ⌕ ", Style::default().fg(t.muted).bg(t.overlay_bg)),
            Span::styled(
                placeholder.to_owned(),
                Style::default()
                    .fg(t.muted)
                    .bg(t.overlay_bg)
                    .add_modifier(Modifier::ITALIC),
            ),
        ]
    } else {
        vec![
            Span::styled(
                " ⌕ ",
                Style::default()
                    .fg(t.accent)
                    .bg(t.overlay_bg)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                filter.to_owned(),
                Style::default()
                    .fg(t.text_bright)
                    .bg(t.overlay_bg)
                    .add_modifier(Modifier::BOLD),
            ),
        ]
    };

    let right_text = match (count_label, pending) {
        (Some(c), true) => format!("{c} · loading… "),
        (Some(c), false) => format!("{c} "),
        (None, true) => "loading… ".to_owned(),
        (None, false) => String::new(),
    };
    if !right_text.is_empty() {
        let left_w: usize = left_spans.iter().map(|s| s.content.width()).sum();
        let right_w = right_text.width();
        let avail = parts[0].width as usize;
        if left_w + right_w < avail {
            left_spans.push(Span::styled(
                " ".repeat(avail.saturating_sub(left_w + right_w)),
                Style::default().bg(t.overlay_bg),
            ));
            left_spans.push(Span::styled(
                right_text,
                Style::default().fg(t.muted).bg(t.overlay_bg),
            ));
        }
    }

    frame.render_widget(
        Paragraph::new(Line::from(left_spans))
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

fn draw_scrollbar(
    frame: &mut Frame,
    area: Rect,
    total: usize,
    visible: usize,
    offset: usize,
    t: &ThemePalette,
) {
    if total <= visible || area.height < 2 || area.width < 4 {
        return;
    }
    let mut state = ScrollbarState::new(total.saturating_sub(visible)).position(offset);
    let bar = Scrollbar::new(ScrollbarOrientation::VerticalRight)
        .begin_symbol(None)
        .end_symbol(None)
        .track_symbol(Some("│"))
        .thumb_symbol("┃")
        .track_style(Style::default().fg(t.border).bg(t.overlay_bg))
        .thumb_style(Style::default().fg(t.accent).bg(t.overlay_bg));
    frame.render_stateful_widget(bar, area, &mut state);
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
