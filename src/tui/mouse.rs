//! Mouse selection, scrolling and the clipboard.
use super::app::{
    AppState, ClickTarget, Overlay, SelectionTarget, TextSelection,
    extract_transcript_selection_with_wraps, filter_accounts, filter_models, filter_sessions,
};
use super::theme::ThemeId;
use crossterm::event::{MouseButton, MouseEvent, MouseEventKind};
use std::io;
use std::time::{Duration, Instant};

pub(super) fn handle_mouse(app: &mut AppState, mouse: MouseEvent) {
    const SCROLL_LINES: usize = 3;
    if matches!(
        mouse.kind,
        MouseEventKind::ScrollUp | MouseEventKind::ScrollDown
    ) {
        if let Some(Overlay::SessionPicker { confirm_delete, .. }) = &mut app.overlay {
            *confirm_delete = None;
        } else if let Some(Overlay::AccountPicker { confirm_remove, .. }) = &mut app.overlay {
            *confirm_remove = None;
        }
    }
    match mouse.kind {
        MouseEventKind::ScrollUp => match &mut app.overlay {
            Some(Overlay::Jobs) => app.monitor.scroll(-3),
            Some(Overlay::Subagents) => app.subagent_monitor.scroll(-3),
            Some(Overlay::SessionPicker {
                sessions,
                selected,
                filter,
                ..
            }) => {
                if !filter_sessions(sessions, filter).is_empty() {
                    *selected = selected.saturating_sub(1);
                }
            }
            Some(Overlay::ModelPicker {
                models,
                selected,
                filter,
                ..
            }) => {
                if !filter_models(models, filter).is_empty() {
                    *selected = selected.saturating_sub(1);
                }
            }
            Some(Overlay::AccountPicker {
                accounts,
                selected,
                filter,
                ..
            }) => {
                if !filter_accounts(accounts, filter).is_empty() {
                    *selected = selected.saturating_sub(1);
                }
            }
            Some(Overlay::ThemePicker { selected, .. }) => {
                *selected = selected.saturating_sub(1);
                app.theme = ThemeId::ALL[*selected];
            }
            Some(Overlay::Help) => {
                app.help_scroll = app.help_scroll.saturating_sub(1);
            }
            Some(Overlay::Hotkeys) => {
                app.hotkeys_scroll = app.hotkeys_scroll.saturating_sub(1);
            }
            Some(Overlay::List(list)) => list.selected = list.selected.saturating_sub(1),
            Some(Overlay::PluginDialog(crate::tui::app::PluginDialogState::Select {
                selected,
                ..
            })) => {
                *selected = selected.saturating_sub(1);
            }
            Some(Overlay::PluginDialog(_)) => {}
            Some(Overlay::Pager { scroll, .. }) => *scroll = scroll.saturating_sub(SCROLL_LINES),
            None => {
                app.auto_scroll = false;
                app.scroll = app.scroll.saturating_sub(SCROLL_LINES);
                if app
                    .selection
                    .is_some_and(|s| s.dragging && s.target == SelectionTarget::Transcript)
                {
                    if let Some((mx, my)) = app.drag_mouse_pos {
                        app.update_drag_selection(mx, my, 0);
                    }
                }
            }
        },
        MouseEventKind::ScrollDown => match &mut app.overlay {
            Some(Overlay::Jobs) => app.monitor.scroll(3),
            Some(Overlay::Subagents) => app.subagent_monitor.scroll(3),
            Some(Overlay::SessionPicker {
                sessions,
                selected,
                filter,
                ..
            }) => {
                let len = filter_sessions(sessions, filter).len();
                if len > 0 {
                    *selected = (*selected + 1).min(len - 1);
                }
            }
            Some(Overlay::ModelPicker {
                models,
                selected,
                filter,
                ..
            }) => {
                let len = filter_models(models, filter).len();
                if len > 0 {
                    *selected = (*selected + 1).min(len - 1);
                }
            }
            Some(Overlay::AccountPicker {
                accounts,
                selected,
                filter,
                ..
            }) => {
                let len = filter_accounts(accounts, filter).len();
                if len > 0 {
                    *selected = (*selected + 1).min(len - 1);
                }
            }
            Some(Overlay::ThemePicker { selected, .. }) => {
                *selected = (*selected + 1).min(ThemeId::ALL.len() - 1);
                app.theme = ThemeId::ALL[*selected];
            }
            Some(Overlay::Help) => {
                app.help_scroll = app.help_scroll.saturating_add(1);
            }
            Some(Overlay::Hotkeys) => {
                app.hotkeys_scroll = app.hotkeys_scroll.saturating_add(1);
            }
            Some(Overlay::List(list)) => {
                list.selected = (list.selected + 1).min(list.visible().len().saturating_sub(1));
            }
            Some(Overlay::PluginDialog(crate::tui::app::PluginDialogState::Select {
                items,
                selected,
                filter,
                ..
            })) => {
                let len = crate::tui::app::filter_dialog_items(items, filter).len();
                if len > 0 {
                    *selected = (*selected + 1).min(len - 1);
                }
            }
            Some(Overlay::PluginDialog(_)) => {}
            Some(Overlay::Pager { scroll, lines, .. }) => {
                let max_scroll = lines.len().saturating_sub(app.pager_rows.max(1));
                *scroll = (*scroll + SCROLL_LINES).min(max_scroll);
            }
            None => {
                app.scroll = app.scroll.saturating_add(SCROLL_LINES);
                if app.scroll >= app.max_scroll {
                    app.scroll = app.max_scroll;
                    app.auto_scroll = true;
                }
                if app
                    .selection
                    .is_some_and(|s| s.dragging && s.target == SelectionTarget::Transcript)
                {
                    if let Some((mx, my)) = app.drag_mouse_pos {
                        app.update_drag_selection(mx, my, 0);
                    }
                }
            }
        },
        MouseEventKind::Down(MouseButton::Left) if app.overlay.is_none() => {
            app.drag_mouse_pos = None;
            if let Some(rect) = app.back_to_bottom_rect {
                let in_x =
                    mouse.column >= rect.x && mouse.column < rect.x.saturating_add(rect.width);
                let in_y = mouse.row >= rect.y && mouse.row < rect.y.saturating_add(rect.height);
                if in_x && in_y {
                    app.selection = None;
                    app.jump_to_bottom();
                    return;
                }
            }
            if mouse.row >= app.transcript_rect.y && mouse.row < app.transcript_rect.bottom() {
                if let Some(pos) = app.screen_to_doc(mouse.column, mouse.row) {
                    app.selection = Some(TextSelection {
                        target: SelectionTarget::Transcript,
                        anchor: pos,
                        cursor: pos,
                        dragging: true,
                    });
                    app.drag_mouse_pos = Some((mouse.column, mouse.row));
                }
            } else if mouse.row >= app.input_rect.y
                && mouse.row < app.input_rect.bottom()
                && mouse.column >= app.input_rect.x.saturating_sub(1)
                && mouse.column <= app.input_rect.right()
            {
                if let Some(pos) = app.screen_to_input(mouse.column, mouse.row) {
                    app.selection = Some(TextSelection {
                        target: SelectionTarget::Input,
                        anchor: pos,
                        cursor: pos,
                        dragging: true,
                    });
                    app.drag_mouse_pos = Some((mouse.column, mouse.row));
                } else {
                    app.selection = None;
                }
            } else {
                app.selection = None;
            }
        }
        MouseEventKind::Drag(MouseButton::Left) if app.overlay.is_none() => {
            if app.selection.map(|s| s.dragging).unwrap_or(false) {
                app.drag_mouse_pos = Some((mouse.column, mouse.row));
                app.update_drag_selection(mouse.column, mouse.row, 2);
            }
        }
        MouseEventKind::Up(MouseButton::Left) => {
            app.drag_mouse_pos = None;
            if let Some(sel) = app.selection.take() {
                if sel.dragging && sel.is_non_empty() {
                    let text = match sel.target {
                        SelectionTarget::Transcript => extract_transcript_selection_with_wraps(
                            &app.transcript_visual_lines,
                            &app.transcript.row_wraps,
                            &sel,
                        ),
                        SelectionTarget::Input => app.copy_input_selection(&sel),
                    };
                    if !text.trim().is_empty() {
                        let chars = text.chars().count();
                        let message = match copy_to_clipboard(&text) {
                            Ok(()) => format!("Copied {chars} chars"),
                            Err(_) => "Copy failed · try again".into(),
                        };
                        app.copied_toast =
                            Some((message, Instant::now() + Duration::from_millis(1500)));
                    }
                } else if sel.dragging && sel.target == SelectionTarget::Transcript {
                    if let Some(target) = app
                        .transcript
                        .row_targets
                        .get(sel.anchor.1)
                        .copied()
                        .flatten()
                    {
                        match target {
                            ClickTarget::Thinking(idx) => app.toggle_thinking_block(idx),
                            ClickTarget::Tool(idx) => app.toggle_tool_block(idx),
                        }
                    }
                }
            }
        }
        _ => {}
    }
}

#[cfg(test)]
pub(super) fn copy_to_clipboard(_: &str) -> io::Result<()> {
    Ok(())
}

#[cfg(all(windows, not(test)))]
pub(super) fn copy_to_clipboard(text: &str) -> io::Result<()> {
    super::windows_clipboard::write(text)
}

#[cfg(all(not(windows), not(test)))]
pub(super) fn copy_to_clipboard(text: &str) -> io::Result<()> {
    use base64::Engine;
    use std::io::Write;

    // OSC 52 reaches the host terminal even over SSH.
    let b64 = base64::engine::general_purpose::STANDARD.encode(text.as_bytes());
    let osc = if std::env::var_os("TMUX").is_some() {
        format!("\x1bPtmux;\x1b\x1b]52;c;{b64}\x07\x1b\\")
    } else {
        format!("\x1b]52;c;{b64}\x07")
    };
    let mut stdout = io::stdout();
    let _ = stdout.write_all(osc.as_bytes());
    let _ = stdout.flush();

    // 2. Best-effort OS clipboard fallback in background (macOS / Wayland / X11).
    let payload = text.to_string();
    std::thread::spawn(move || {
        let candidates: &[(&str, &[&str])] = &[
            ("pbcopy", &[]),
            ("wl-copy", &[]),
            ("xclip", &["-selection", "clipboard"]),
            ("xsel", &["--clipboard", "--input"]),
        ];
        for (cmd, args) in candidates {
            if let Ok(mut child) = std::process::Command::new(cmd)
                .args(*args)
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn()
            {
                if let Some(mut stdin) = child.stdin.take() {
                    let _ = stdin.write_all(payload.as_bytes());
                }
                let _ = child.wait();
                break;
            }
        }
    });
    Ok(())
}
