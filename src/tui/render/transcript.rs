//! The conversation, its selection highlight and the way back to its end.
use super::*;
use crate::tui::text::{clean, one_line};

/// Rows are rebuilt from the first block that changed; unchanged prefixes are
/// skipped without re-hashing the whole history on every draw.
fn update_rows(app: &mut AppState, width: usize) {
    use std::hash::{DefaultHasher, Hash, Hasher};
    let t = app.theme.palette();
    let mut view_h = DefaultHasher::new();
    (
        width,
        app.theme.index(),
        app.show_thinking,
        app.show_tool_details,
    )
        .hash(&mut view_h);
    let banner = app
        .blocks
        .iter()
        .all(|b| matches!(b, UiBlock::System { .. }));
    if banner {
        (app.model.as_str(), app.provider.as_str(), &app.cwd).hash(&mut view_h);
    }
    let view = view_h.finish();
    let banner_key = view ^ u64::from(banner);

    let count = app.blocks.len();
    let consistent = app.transcript.rows.len() == app.transcript_visual_lines.len()
        && app.transcript.rows.len() == app.transcript.row_targets.len()
        && app.transcript.rows.len() == app.transcript.row_wraps.len()
        && app.transcript.keys.first().copied() == Some(banner_key)
        && app.transcript.view == view;

    if !consistent {
        app.transcript.starts.clear();
        app.transcript.rows.clear();
        app.transcript.row_targets.clear();
        app.transcript.row_wraps.clear();
        app.transcript_visual_lines.clear();
        app.transcript.keys.clear();
        app.transcript.view = view;
        app.transcript.dirty_from = 0;
        app.transcript.live_from = None;
    }

    let cached_blocks = app.transcript.keys.len().saturating_sub(1);
    let mut check_from = app.transcript.dirty_from;
    if let Some(live) = app.transcript.live_from {
        check_from = check_from.min(live);
    }
    if count != cached_blocks {
        check_from = check_from.min(cached_blocks.min(count).saturating_sub(1));
    }
    if app.busy && count > 0 {
        check_from = check_from.min(count - 1);
    }

    if consistent && check_from >= count && count == cached_blocks {
        return;
    }

    let from = if consistent {
        check_from.min(cached_blocks).min(count)
    } else {
        0
    };

    let mut new_keys = Vec::with_capacity(count.saturating_sub(from));
    let mut next_live: Option<usize> = None;
    for (idx, block) in app.blocks.iter().enumerate().skip(from) {
        let mut h = DefaultHasher::new();
        view.hash(&mut h);
        // Spacing depends on what follows.
        app.blocks
            .get(idx + 1)
            .map(std::mem::discriminant)
            .hash(&mut h);
        match block {
            UiBlock::User(text) => {
                let has_prior_turn = app.blocks[..idx]
                    .iter()
                    .any(|b| !matches!(b, UiBlock::System { .. }));
                (0, text, has_prior_turn).hash(&mut h);
            }
            UiBlock::System { text, error } => (1, text, error.map(|k| k as u8)).hash(&mut h),
            UiBlock::Assistant { text, thinking } => {
                let active = app.busy && idx + 1 == count;
                let expanded = app.is_thinking_expanded(idx);
                (2, text, thinking, active, expanded).hash(&mut h);
                if active && text.is_empty() {
                    (app.spinner_tick, &app.status_note).hash(&mut h);
                    next_live.get_or_insert(idx);
                }
            }
            UiBlock::Tool {
                name,
                output,
                done,
                is_error,
                elapsed_ms,
                ..
            } => {
                let expanded = app.is_tool_expanded(idx);
                (3, name, output, done, is_error, elapsed_ms, expanded).hash(&mut h);
                if !done {
                    app.spinner_tick.hash(&mut h);
                    next_live.get_or_insert(idx);
                }
            }
        }
        new_keys.push(h.finish());
    }

    let same = if !consistent {
        0
    } else {
        let matched = app
            .transcript
            .keys
            .iter()
            .skip(1 + from)
            .zip(&new_keys)
            .take_while(|(old, new)| old == new)
            .count();
        1 + from + matched
    };

    let keep = app
        .transcript
        .starts
        .get(same)
        .copied()
        .unwrap_or(app.transcript.rows.len());
    app.transcript.starts.truncate(same);
    app.transcript.rows.truncate(keep);
    app.transcript.row_targets.truncate(keep);
    app.transcript.row_wraps.truncate(keep);
    app.transcript_visual_lines.truncate(keep);
    app.transcript.keys.truncate(same);
    if same == 0 {
        app.transcript.keys.push(banner_key);
        app.transcript.keys.extend(new_keys);
    } else {
        let skip = same.saturating_sub(1 + from);
        app.transcript.keys.extend(new_keys.into_iter().skip(skip));
    }

    let start_idx = app.transcript.starts.len();
    for idx in start_idx..app.transcript.keys.len() {
        app.transcript.starts.push(app.transcript.rows.len());
        let tagged = match idx.checked_sub(1) {
            None if banner => {
                let mut lines = Vec::new();
                render_welcome_banner(&mut lines, app, &t, width);
                lines
                    .into_iter()
                    .map(|l| (l, None, RowWrap::default()))
                    .collect()
            }
            None => Vec::new(),
            Some(i) => block_lines(app, i, width.saturating_sub(2).max(1), &t),
        };
        let (rows, plain, targets, wraps) = wrap_tagged_lines_1to1(tagged, width);
        app.transcript.rows.extend(rows);
        app.transcript.row_targets.extend(targets);
        app.transcript.row_wraps.extend(wraps);
        app.transcript_visual_lines.extend(plain);
    }

    app.transcript.dirty_from = usize::MAX;
    app.transcript.live_from = next_live;
}

fn block_lines(
    app: &AppState,
    idx: usize,
    width: usize,
    t: &ThemePalette,
) -> Vec<(Line<'static>, Option<crate::tui::app::ClickTarget>, RowWrap)> {
    use crate::tui::app::ClickTarget;
    let mut lines: Vec<(Line<'static>, Option<ClickTarget>, RowWrap)> = Vec::new();
    let is_active_last = app.busy && idx + 1 == app.blocks.len();
    let spin = SPINNER_FRAMES[app.spinner_tick % SPINNER_FRAMES.len()];
    let faint = Style::default().fg(t.muted).add_modifier(Modifier::ITALIC);
    match &app.blocks[idx] {
        UiBlock::User(text) => {
            if app.blocks[..idx]
                .iter()
                .any(|b| !matches!(b, UiBlock::System { .. }))
            {
                let rule_w = width.saturating_sub(4).min(36);
                if rule_w >= 8 {
                    lines.push((
                        Line::from(Span::styled(
                            format!("  {}", "─".repeat(rule_w)),
                            Style::default().fg(t.input_border),
                        )),
                        None,
                        RowWrap::default(),
                    ));
                }
            }
            lines.push((
                Line::from(vec![
                    Span::styled("  ▎ ", Style::default().fg(t.success)),
                    Span::styled(
                        "You",
                        Style::default().fg(t.success).add_modifier(Modifier::BOLD),
                    ),
                ]),
                None,
                RowWrap::default(),
            ));
            for (line, wrap) in
                wrap_plain_lines_with(&clean(text), Span::raw("  "), width.min(94), |l| {
                    style_at_mentions(
                        l,
                        Style::default().fg(t.text_bright),
                        Style::default().fg(t.info),
                    )
                })
            {
                lines.push((line, None, wrap));
            }
            lines.push((Line::raw(""), None, RowWrap::default()));
        }
        UiBlock::Assistant { text, thinking } => {
            if !thinking.trim().is_empty() {
                let thinking = clean(thinking.trim());
                let count = thinking.lines().count();
                let unit = if count == 1 { "line" } else { "lines" };
                let verb = if is_active_last && text.is_empty() {
                    "thinking"
                } else {
                    "thought"
                };
                let expanded = app.is_thinking_expanded(idx);
                let target = Some(ClickTarget::Thinking(idx));
                lines.push((
                    Line::from(Span::styled(format!("  ◇ {verb} ({count} {unit})"), faint)),
                    target,
                    RowWrap::default(),
                ));
                if expanded {
                    for (line, wrap) in wrap_plain_lines(
                        &thinking,
                        Span::styled("  ┊ ", Style::default().fg(t.border)),
                        faint,
                        width.min(94),
                    ) {
                        lines.push((line, target, wrap));
                    }
                }
                lines.push((Line::raw(""), None, RowWrap::default()));
            }
            if !text.is_empty() {
                lines.push((
                    Line::from(Span::styled(
                        "  Assistant",
                        Style::default().fg(t.accent).add_modifier(Modifier::BOLD),
                    )),
                    None,
                    RowWrap::default(),
                ));
                for (line, wrap) in
                    render_markdown_with_palette(&clean(text), width, is_active_last, t)
                {
                    lines.push((line, None, wrap));
                }
                lines.push((Line::raw(""), None, RowWrap::default()));
            } else if is_active_last {
                let mut row = vec![
                    Span::raw("  "),
                    Span::styled(format!("{spin} "), Style::default().fg(t.warning)),
                    Span::styled("Working · Esc to stop", Style::default().fg(t.muted)),
                ];
                if let Some(note) = &app.status_note {
                    row.push(Span::styled(
                        format!(" · {}", one_line(note)),
                        Style::default().fg(t.warning),
                    ));
                }
                lines.push((Line::from(row), None, RowWrap::default()));
                lines.push((Line::raw(""), None, RowWrap::default()));
            }
        }
        UiBlock::Tool {
            name,
            args,
            output,
            done,
            is_error,
            started_at,
            elapsed_ms,
            ..
        } => {
            let view = tool::ToolView {
                name,
                args,
                output,
                done: *done,
                is_error: *is_error,
                elapsed_ms: if *done {
                    *elapsed_ms
                } else {
                    started_at.map(|s| s.elapsed().as_millis() as u64)
                },
            };
            let target = Some(ClickTarget::Tool(idx));
            for line in tool::draw(&view, app.is_tool_expanded(idx), spin, width, t) {
                lines.push((line, target, RowWrap::default()));
            }
            // Separate a group of calls from the text that follows it.
            if !matches!(app.blocks.get(idx + 1), None | Some(UiBlock::Tool { .. })) {
                lines.push((Line::raw(""), None, RowWrap::default()));
            }
        }
        UiBlock::System { text: msg, error } => {
            if let Some(kind) = error {
                // Classified error: left bar frame + recovery hint, so it
                // stands out from the notice stream and says what to do next.
                let bar = Span::styled("  ┃ ", Style::default().fg(t.error));
                for (line, wrap) in wrap_plain_lines(
                    &clean(msg),
                    bar.clone(),
                    Style::default().fg(t.error).add_modifier(Modifier::BOLD),
                    width,
                ) {
                    lines.push((line, None, wrap));
                }
                if let Some(hint) = kind.hint() {
                    for (line, wrap) in wrap_plain_lines(
                        hint,
                        bar,
                        Style::default()
                            .fg(t.text_secondary)
                            .add_modifier(Modifier::ITALIC),
                        width,
                    ) {
                        lines.push((line, None, wrap));
                    }
                }
                if !matches!(app.blocks.get(idx + 1), None | Some(UiBlock::System { .. })) {
                    lines.push((Line::raw(""), None, RowWrap::default()));
                }
                return lines;
            }
            let color =
                if msg.starts_with("Error:") || msg.contains("failed:") || msg.contains("Failed") {
                    t.error
                } else if [
                    "Compacted ",
                    "Rolled back ",
                    "Checkpoint saved",
                    "Switched ",
                    "Compaction model set",
                    "Theme set to ",
                ]
                .iter()
                .any(|p| msg.starts_with(p))
                {
                    t.success
                } else {
                    t.muted
                };
            for (line, wrap) in wrap_plain_lines(
                &clean(msg),
                Span::raw("  "),
                Style::default().fg(color),
                width,
            ) {
                lines.push((line, None, wrap));
            }
            if !matches!(app.blocks.get(idx + 1), None | Some(UiBlock::System { .. })) {
                lines.push((Line::raw(""), None, RowWrap::default()));
            }
        }
    }
    lines
}

pub(super) fn draw_transcript(frame: &mut Frame, area: Rect, app: &mut AppState) {
    let t = app.theme.palette();
    // One column on the right belongs to the scrollbar.
    let text_width = area.width.saturating_sub(1).max(1) as usize;
    update_rows(app, text_width);
    let visible = area.height.saturating_sub(2) as usize;
    let max_scroll = app.transcript.rows.len().saturating_sub(visible);
    app.max_scroll = max_scroll;
    if app.auto_scroll || app.scroll > max_scroll {
        app.scroll = max_scroll;
    }

    app.transcript_rect = Rect::new(
        area.x,
        area.y.saturating_add(1),
        area.width.saturating_sub(1),
        area.height.saturating_sub(2),
    );

    let widget = Paragraph::new(
        app.transcript
            .rows
            .iter()
            .skip(app.scroll)
            .take(visible)
            .cloned()
            .collect::<Vec<_>>(),
    )
    .block(
        Block::default()
            .borders(Borders::TOP | Borders::BOTTOM)
            .border_style(Style::default().fg(t.border)),
    );
    frame.render_widget(widget, area);

    if max_scroll > 0 && area.height >= 4 {
        let mut sb_state = ScrollbarState::new(max_scroll + 1)
            .position(app.scroll)
            .viewport_content_length(visible);
        let scrollbar = Scrollbar::new(ScrollbarOrientation::VerticalRight)
            .begin_symbol(None)
            .end_symbol(None)
            .track_symbol(Some("│"))
            .thumb_symbol("┃")
            .track_style(Style::default().fg(t.input_border))
            .thumb_style(Style::default().fg(t.muted));
        frame.render_stateful_widget(
            scrollbar,
            area.inner(Margin {
                vertical: 1,
                horizontal: 0,
            }),
            &mut sb_state,
        );
    }
}

fn wrap_tagged_lines_1to1(
    lines: Vec<(Line<'static>, Option<crate::tui::app::ClickTarget>, RowWrap)>,
    max_width: usize,
) -> (
    Vec<Line<'static>>,
    Vec<String>,
    Vec<Option<crate::tui::app::ClickTarget>>,
    Vec<RowWrap>,
) {
    let mut styled_out = Vec::with_capacity(lines.len());
    let mut plain_out = Vec::with_capacity(lines.len());
    let mut targets_out = Vec::with_capacity(lines.len());
    let mut wraps_out = Vec::with_capacity(lines.len());
    for (line, target, wrap) in lines {
        let (rows, plain) = wrap_styled_lines_1to1(vec![line], max_width);
        let n = rows.len();
        styled_out.extend(rows);
        plain_out.extend(plain);
        targets_out.extend(std::iter::repeat_n(target, n));
        for i in 0..n {
            wraps_out.push(RowWrap {
                break_after: if i + 1 < n {
                    LineBreak::SoftDirect
                } else {
                    wrap.break_after
                },
                cont_indent: if i == 0 { wrap.cont_indent } else { 0 },
            });
        }
    }
    (styled_out, plain_out, targets_out, wraps_out)
}

/// Ensures every `Line` fits within `max_width` display columns and returns the exact
/// 1:1 plain-text string for each resulting visual row.
pub(super) fn wrap_styled_lines_1to1(
    lines: Vec<Line<'static>>,
    max_width: usize,
) -> (Vec<Line<'static>>, Vec<String>) {
    let max_w = max_width.max(1);
    let mut styled_out = Vec::with_capacity(lines.len());
    let mut plain_out = Vec::with_capacity(lines.len());

    for line in lines {
        if line.width() <= max_w {
            let mut plain = String::new();
            for s in &line.spans {
                plain.push_str(&s.content);
            }
            styled_out.push(line);
            plain_out.push(plain);
            continue;
        }
        let mut cur_spans: Vec<Span<'static>> = Vec::new();
        let mut cur_plain = String::new();
        let mut cur_w = 0usize;
        for span in line.spans {
            let style = span.style;
            let mut buf = String::new();
            for ch in span.content.chars() {
                let cw = unicode_width::UnicodeWidthChar::width(ch).unwrap_or(0);
                if cur_w + cw > max_w && cur_w > 0 {
                    if !buf.is_empty() {
                        cur_spans.push(Span::styled(std::mem::take(&mut buf), style));
                    }
                    styled_out.push(Line::from(std::mem::take(&mut cur_spans)));
                    plain_out.push(std::mem::take(&mut cur_plain));
                    cur_w = 0;
                }
                buf.push(ch);
                cur_plain.push(ch);
                cur_w += cw;
            }
            if !buf.is_empty() {
                cur_spans.push(Span::styled(buf, style));
            }
        }
        styled_out.push(Line::from(cur_spans));
        plain_out.push(cur_plain);
    }

    (styled_out, plain_out)
}

fn render_welcome_banner(
    lines: &mut Vec<Line<'static>>,
    app: &AppState,
    t: &ThemePalette,
    width: usize,
) {
    lines.push(Line::raw(""));
    // Logo: two Greek columns in braille dots, one cracked, one broken, the
    // fallen capital and rubble between them. The gap is what collapsed.
    let logo: Vec<Vec<Span<'static>>> = vec![
        vec![
            Span::raw("⠀⠀⠀"),
            Span::styled("⣤⣤⣤⣤⣤⣤", Style::default().fg(t.accent)),
        ],
        vec![
            Span::raw("⠀⠀⠀⠀"),
            Span::styled("⣿⢻⡟⢿⣿", Style::default().fg(t.accent)),
        ],
        vec![
            Span::raw("⠀⠀⠀⠀"),
            Span::styled("⣿⢼⡗⣇⢸", Style::default().fg(t.accent)),
        ],
        vec![
            Span::raw("⠀⠀⠀⠀"),
            Span::styled("⣿⢹⡯⣯⢸", Style::default().fg(t.accent)),
            Span::raw("⠀⠀⠀⠀"),
            Span::styled("⣤⣤⡄⣤⡠", Style::default().fg(t.accent_alt)),
        ],
        vec![
            Span::raw("⠀⠀⠀⠀"),
            Span::styled("⣿⣸⡇⢋⢲", Style::default().fg(t.accent)),
            Span::raw("⠀⠀⠀⠀⠀⠀"),
            Span::styled("⣿⢺⡧⠋", Style::default().fg(t.accent_alt)),
        ],
        vec![
            Span::raw("⠀⠀⠀⠀"),
            Span::styled("⣿⢺⡃⢼⢽", Style::default().fg(t.accent)),
            Span::raw("⠀⠀⠀⠀⠀⠀"),
            Span::styled("⣿⢨⡄⣤⢠", Style::default().fg(t.accent_alt)),
        ],
        vec![
            Span::raw("⠀⠀⠀⠀"),
            Span::styled("⢟⢈⠁⣾⢼", Style::default().fg(t.accent)),
            Span::raw("⠀⠀⠀⠀⠀⠀"),
            Span::styled("⣿⢸⣿⣿⢹", Style::default().fg(t.accent_alt)),
        ],
        vec![
            Span::raw("⠀⠀⠀⠀"),
            Span::styled("⣿⢺⠂⣽⢻", Style::default().fg(t.accent)),
            Span::raw("⠀⠀"),
            Span::styled("⡀", Style::default().fg(t.muted)),
            Span::raw("⠀⠀⠀"),
            Span::styled("⣿⢸⡏⣿⣸", Style::default().fg(t.accent_alt)),
        ],
        vec![
            Span::raw("⠀⠀⠀"),
            Span::styled("⢠⣿⣼⣧⣿⣼⡄", Style::default().fg(t.accent)),
            Span::styled("⣆⠶⣿⠖⣤", Style::default().fg(t.muted)),
            Span::styled("⣿⣼⣧⣿⣿⡄", Style::default().fg(t.accent_alt)),
        ],
        vec![
            Span::raw("⠀"),
            Span::styled("⠤⠤", Style::default().fg(t.muted)),
            Span::styled("⠭⠍⠭⠍⠭⠭", Style::default().fg(t.accent)),
            Span::styled("⠽⠬⠷⠾⠦⠿⠯", Style::default().fg(t.muted)),
            Span::styled("⠩⠭⠭⠭⠭", Style::default().fg(t.accent_alt)),
            Span::styled("⠤⠤", Style::default().fg(t.muted)),
        ],
    ];
    let mut info = vec![
        Line::raw(""),
        Line::styled(
            "gap-harness",
            Style::default()
                .fg(t.text_bright)
                .add_modifier(Modifier::BOLD),
        ),
        Line::styled("ready to work", Style::default().fg(t.text_secondary)),
        Line::raw(""),
    ];
    info.push(Line::from(vec![
        Span::styled("model     ", Style::default().fg(t.muted)),
        Span::styled(
            format!("{}/{}", app.provider.as_str(), app.model),
            Style::default().fg(t.accent_alt),
        ),
    ]));
    info.push(Line::from(vec![
        Span::styled("theme     ", Style::default().fg(t.muted)),
        Span::styled(app.theme.name(), Style::default().fg(t.accent)),
        Span::styled(
            format!(" ({})", app.theme.mode_label()),
            Style::default().fg(t.muted),
        ),
    ]));
    info.push(Line::from(vec![
        Span::styled("workspace ", Style::default().fg(t.muted)),
        Span::styled(app.cwd.display().to_string(), Style::default().fg(t.info)),
    ]));
    info.push(Line::from(vec![
        Span::styled("commands  ", Style::default().fg(t.muted)),
        Span::styled(
            "/",
            Style::default().fg(t.accent).add_modifier(Modifier::BOLD),
        ),
        Span::styled(" commands   ", Style::default().fg(t.text_secondary)),
        Span::styled(
            "/theme",
            Style::default().fg(t.accent).add_modifier(Modifier::BOLD),
        ),
        Span::styled(" theme   ", Style::default().fg(t.text_secondary)),
        Span::styled(
            "/hotkeys",
            Style::default().fg(t.accent).add_modifier(Modifier::BOLD),
        ),
        Span::styled(" shortcuts   ", Style::default().fg(t.text_secondary)),
    ]));
    info.push(Line::from(vec![
        Span::styled("prompt    ", Style::default().fg(t.muted)),
        Span::styled(
            "@",
            Style::default().fg(t.accent).add_modifier(Modifier::BOLD),
        ),
        Span::styled(" files   ", Style::default().fg(t.text_secondary)),
        Span::styled(
            "!",
            Style::default().fg(t.accent).add_modifier(Modifier::BOLD),
        ),
        Span::styled(" shell   ", Style::default().fg(t.text_secondary)),
        Span::styled(
            "Ctrl+R",
            Style::default().fg(t.accent).add_modifier(Modifier::BOLD),
        ),
        Span::styled(" history   ", Style::default().fg(t.text_secondary)),
        Span::styled(
            "Esc Esc",
            Style::default().fg(t.accent).add_modifier(Modifier::BOLD),
        ),
        Span::styled(" go back", Style::default().fg(t.text_secondary)),
    ]));
    info.push(Line::from(vec![
        Span::styled("goal      ", Style::default().fg(t.muted)),
        Span::styled("/gap <goal>", Style::default().fg(t.accent)),
        Span::styled(
            "  set long-term goal",
            Style::default().fg(t.text_secondary),
        ),
    ]));
    let mut pillars: Vec<_> = logo.into_iter().map(Line::from).collect();
    let column = pillars.iter().map(Line::width).max().unwrap_or(0) + 4;
    if width < column + 40 {
        // Small terminals use the full width for the welcome text.
        lines.extend(info.into_iter().skip(1));
    } else {
        let (rows, _) = wrap_styled_lines_1to1(info, width - column);
        pillars.resize_with(rows.len().max(pillars.len()), Line::default);
        for (left, right) in pillars.iter_mut().zip(rows) {
            left.spans
                .push(Span::raw(" ".repeat(column - left.width())));
            left.spans.extend(right.spans);
        }
        lines.extend(pillars);
    }
    lines.push(Line::raw(""));
}

pub(super) fn apply_selection_highlight(
    frame: &mut Frame,
    sel: TextSelection,
    transcript_rect: Rect,
    scroll: usize,
    t: &ThemePalette,
) {
    if transcript_rect.width == 0 || transcript_rect.height == 0 {
        return;
    }
    let buf = frame.buffer_mut();
    let area = buf.area;
    let ((sx, sy), (ex, ey)) = sel.normalized();
    let max_x = transcript_rect
        .right()
        .saturating_sub(1)
        .min(area.right().saturating_sub(1));

    for row in transcript_rect.y..transcript_rect.bottom().min(area.bottom()) {
        let doc_y = scroll + (row - transcript_rect.y) as usize;
        if doc_y < sy || doc_y > ey {
            continue;
        }
        let x_start = if doc_y == sy {
            transcript_rect.x.saturating_add(sx).min(max_x)
        } else {
            transcript_rect.x
        };
        let x_end = if doc_y == ey {
            transcript_rect.x.saturating_add(ex).min(max_x)
        } else {
            max_x
        };
        for x in x_start..=x_end {
            if let Some(cell) = buf.cell_mut((x, row)) {
                cell.set_bg(t.selection_bg).set_fg(t.selection_fg);
            }
        }
    }
}

pub(super) fn draw_back_to_bottom_pill(
    frame: &mut Frame,
    transcript_area: Rect,
    app: &mut AppState,
) {
    if transcript_area.width < 22 || transcript_area.height < 2 {
        return;
    }
    let t = app.theme.palette();
    let bg = t.pill_bg;
    let (mut spans, mut pill_w): (Vec<Span>, u16) = if app.busy {
        (
            vec![Span::styled(
                " ↓ Back to bottom ",
                Style::default()
                    .fg(t.pill_fg)
                    .bg(bg)
                    .add_modifier(Modifier::BOLD),
            )],
            18,
        )
    } else {
        (
            vec![
                Span::styled(
                    " ↓ Back to bottom",
                    Style::default()
                        .fg(t.pill_fg)
                        .bg(bg)
                        .add_modifier(Modifier::BOLD),
                ),
                Span::styled(" · esc ", Style::default().fg(t.pill_muted).bg(bg)),
            ],
            24,
        )
    };
    if !app.last_request.is_empty() && transcript_area.width >= pill_w + 6 {
        let pct = ((app.scroll as f64) / (app.max_scroll.max(1) as f64) * 100.0).round() as u16;
        spans.push(Span::styled(
            format!(" {pct:>3}% "),
            Style::default().fg(t.pill_muted).bg(bg),
        ));
        pill_w += 6;
    }
    let w = pill_w.min(transcript_area.width);
    let x = transcript_area.x + transcript_area.width.saturating_sub(w) / 2;
    let y = transcript_area.bottom().saturating_sub(2);
    let rect = Rect::new(x, y, w, 1);
    frame.render_widget(Clear, rect);
    frame.render_widget(
        Paragraph::new(Line::from(spans)).style(Style::default().bg(bg)),
        rect,
    );
    app.back_to_bottom_rect = Some(rect);
}
