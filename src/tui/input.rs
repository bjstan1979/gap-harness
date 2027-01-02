//! Keyboard handling: a key changes the view state or yields an action.
use super::KeyAction;
use super::app::{
    AppState, ModelPickerTarget, Overlay, PluginDialogState, filter_accounts, filter_dialog_items,
    filter_models, filter_sessions,
};
use super::theme::ThemeId;
use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use std::time::{Duration, Instant};

enum Handled {
    No,
    Yes(Option<KeyAction>),
}

pub(super) fn handle_key(app: &mut AppState, key: KeyEvent) -> Option<KeyAction> {
    if key.kind == KeyEventKind::Release {
        return None;
    }
    if key.code == KeyCode::Char('d') && key.modifiers == KeyModifiers::CONTROL {
        return Some(KeyAction::QuitNow);
    }
    if app.should_quit {
        return Some(KeyAction::Quit);
    }
    if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c') {
        if matches!(app.overlay, Some(Overlay::PluginDialog(_))) {
            app.ctrl_c_armed_until = None;
            return Some(KeyAction::ResolvePluginDialog(
                crate::agent::plugins::PluginDialogResponse::Cancelled,
            ));
        }
        if let Some(overlay) = app.overlay.take() {
            if let Overlay::ThemePicker { original, .. } = overlay {
                app.theme = original;
            }
            app.ctrl_c_armed_until = None;
            return None;
        }
        if !app.input.is_empty() {
            // Cleared by mistake? Up brings it back.
            let draft = app.take_input();
            app.record_history(&draft);
            app.ctrl_c_armed_until = Some(Instant::now() + Duration::from_millis(1500));
            return None;
        }
        if app.ctrl_c_armed() {
            return Some(KeyAction::Quit);
        }
        app.ctrl_c_armed_until = Some(Instant::now() + Duration::from_millis(1500));
        if app.runtime_busy() {
            return Some(KeyAction::Abort);
        }
        return None;
    }
    // Any non-Ctrl+C key disarms the double-Ctrl+C exit prompt
    app.ctrl_c_armed_until = None;

    app.last_key_at = Instant::now();
    if key.code != KeyCode::Esc {
        app.esc_armed_until = None;
    }
    if app.overlay.is_some() {
        return overlay_key(app, key);
    }
    if key.code == KeyCode::F(2) && key.modifiers.is_empty() {
        return (key.kind == KeyEventKind::Press && app.monitor.cycle_strip())
            .then_some(KeyAction::OpenJobs);
    }
    if key.code == KeyCode::F(3) && key.modifiers.is_empty() {
        return (key.kind == KeyEventKind::Press
            && app.subagent_monitor.cycle_strip(!app.subagents.is_empty()))
        .then_some(KeyAction::OpenSubagents);
    }
    if key.code == KeyCode::Left
        && key.modifiers.is_empty()
        && app.input.is_empty()
        && !app.monitor.is_empty()
    {
        return Some(KeyAction::OpenJobs);
    }
    if let Handled::Yes(action) = completion_key(app, key) {
        return action;
    }
    editor_key(app, key)
}

/// An open overlay takes every key.
fn overlay_key(app: &mut AppState, key: KeyEvent) -> Option<KeyAction> {
    let overlay = app.overlay.as_mut()?;
    match overlay {
        Overlay::Jobs => {
            if key.code != KeyCode::Char('x') {
                app.monitor.clear_confirm();
            }
            match key.code {
                KeyCode::F(2) if key.modifiers.is_empty() && key.kind == KeyEventKind::Press => {
                    app.monitor.hide_strip_after_detail();
                    app.monitor.set_raw(false);
                    app.overlay = None;
                }
                KeyCode::Esc | KeyCode::Char('q') => {
                    app.monitor.set_raw(false);
                    app.overlay = None;
                }
                KeyCode::Up => app.monitor.scroll(-1),
                KeyCode::Down => app.monitor.scroll(1),
                KeyCode::PageUp => app.monitor.page(-1),
                KeyCode::PageDown => app.monitor.page(1),
                KeyCode::Home => app.monitor.top(),
                KeyCode::End => app.monitor.follow(),
                KeyCode::Char('f') => app.monitor.toggle_follow(),
                KeyCode::Char('j') => app.monitor.toggle_raw(),
                KeyCode::Left | KeyCode::BackTab => app.monitor.step(false),
                KeyCode::Right | KeyCode::Tab => app.monitor.step(true),
                KeyCode::Char('x') => {
                    if let Some(id) = app.monitor.arm_or_confirm_cancel() {
                        return Some(KeyAction::CancelJob(id));
                    }
                }
                KeyCode::Char('d') | KeyCode::Delete => {
                    if let Some(id) = app.monitor.selected_id().map(str::to_owned) {
                        if app.monitor.selected_is_active() {
                            app.monitor.set_notice(
                                "Job is still running — press x twice to cancel it.".into(),
                            );
                        } else {
                            return Some(KeyAction::ClearJob(id));
                        }
                    }
                }
                KeyCode::Char('D') => {
                    if app.monitor.has_finished() {
                        return Some(KeyAction::ClearDoneJobs);
                    }
                    app.monitor.set_notice("No finished jobs to clear.".into());
                }
                _ => {}
            }
            None
        }
        Overlay::Subagents => {
            match key.code {
                KeyCode::F(3) if key.modifiers.is_empty() && key.kind == KeyEventKind::Press => {
                    app.subagent_monitor.hide_strip_after_detail();
                    app.overlay = None;
                }
                KeyCode::Esc | KeyCode::Char('q') => {
                    app.overlay = None;
                }
                KeyCode::Up => app.subagent_monitor.scroll(-1),
                KeyCode::Down => app.subagent_monitor.scroll(1),
                KeyCode::PageUp => app.subagent_monitor.page(-1),
                KeyCode::PageDown => app.subagent_monitor.page(1),
                KeyCode::Home => app.subagent_monitor.top(),
                KeyCode::End => app.subagent_monitor.follow(),
                KeyCode::Char('f') => app.subagent_monitor.toggle_follow(),
                KeyCode::Left | KeyCode::BackTab => app.subagent_monitor.step(false),
                KeyCode::Right | KeyCode::Tab => app.subagent_monitor.step(true),
                KeyCode::Char('d') | KeyCode::Delete => app.subagent_monitor.clear_selected_done(),
                KeyCode::Char('D') => app.subagent_monitor.clear_all_done(),
                _ => {}
            }
            None
        }
        Overlay::ThemePicker { selected, original } => {
            let len = ThemeId::ALL.len();
            match key.code {
                KeyCode::Esc | KeyCode::Char('q') => {
                    app.theme = *original;
                    app.overlay = None;
                }
                KeyCode::Up | KeyCode::Char('k') => {
                    *selected = if *selected == 0 {
                        len - 1
                    } else {
                        *selected - 1
                    };
                    app.theme = ThemeId::ALL[*selected];
                }
                KeyCode::Down | KeyCode::Char('j') => {
                    *selected = (*selected + 1) % len;
                    app.theme = ThemeId::ALL[*selected];
                }
                KeyCode::Char(c @ '1'..='4') => {
                    let idx = (c as usize) - ('1' as usize);
                    if idx < len {
                        *selected = idx;
                        app.theme = ThemeId::ALL[idx];
                    }
                }
                KeyCode::Enter => {
                    return Some(KeyAction::SelectTheme(ThemeId::ALL[*selected]));
                }
                _ => {}
            }
            None
        }
        Overlay::List(list) => {
            let count = list.visible().len();
            match key.code {
                KeyCode::Esc => app.overlay = None,
                KeyCode::Up if count > 0 => {
                    list.selected = if list.selected == 0 {
                        count - 1
                    } else {
                        list.selected - 1
                    };
                }
                KeyCode::Down if count > 0 => list.selected = (list.selected + 1) % count,
                // Repeating Ctrl+R walks back, as in a shell.
                KeyCode::Char('r') if key.modifiers == KeyModifiers::CONTROL && count > 0 => {
                    list.selected = (list.selected + 1) % count;
                }
                KeyCode::PageUp => list.selected = list.selected.saturating_sub(10),
                KeyCode::PageDown => {
                    list.selected = (list.selected + 10).min(count.saturating_sub(1))
                }
                KeyCode::Backspace => {
                    list.filter.pop();
                    list.selected = 0;
                }
                KeyCode::Enter => {
                    let choice = list.visible().get(list.selected).map(|e| e.value.clone());
                    return choice.map(|value| KeyAction::Choose(list.kind, value));
                }
                KeyCode::Char(c) if !key.modifiers.contains(KeyModifiers::CONTROL) => {
                    list.filter.push(c);
                    list.selected = 0;
                }
                _ => {}
            }
            None
        }
        Overlay::PluginDialog(dialog) => {
            use crate::agent::plugins::PluginDialogResponse;
            match dialog {
                PluginDialogState::Confirm { selected_yes, .. } => match key.code {
                    KeyCode::Esc => {
                        return Some(KeyAction::ResolvePluginDialog(
                            PluginDialogResponse::Cancelled,
                        ));
                    }
                    KeyCode::Left | KeyCode::Right | KeyCode::Tab | KeyCode::BackTab => {
                        *selected_yes = !*selected_yes;
                    }
                    KeyCode::Char('y' | 'Y') => {
                        return Some(KeyAction::ResolvePluginDialog(
                            PluginDialogResponse::Confirmed(true),
                        ));
                    }
                    KeyCode::Char('n' | 'N') => {
                        return Some(KeyAction::ResolvePluginDialog(
                            PluginDialogResponse::Confirmed(false),
                        ));
                    }
                    KeyCode::Enter => {
                        return Some(KeyAction::ResolvePluginDialog(
                            PluginDialogResponse::Confirmed(*selected_yes),
                        ));
                    }
                    _ => {}
                },
                PluginDialogState::Select {
                    items,
                    selected,
                    filter,
                    ..
                } => match key.code {
                    KeyCode::Esc => {
                        return Some(KeyAction::ResolvePluginDialog(
                            PluginDialogResponse::Cancelled,
                        ));
                    }
                    KeyCode::Enter => {
                        let visible = filter_dialog_items(items, filter);
                        if let Some(&(orig_idx, val)) = visible.get(*selected) {
                            return Some(KeyAction::ResolvePluginDialog(
                                PluginDialogResponse::Selected {
                                    index: orig_idx,
                                    value: val.clone(),
                                },
                            ));
                        }
                    }
                    _ => picker_key(key, selected, filter, |q| {
                        filter_dialog_items(items, q).len()
                    }),
                },
                PluginDialogState::Input { value, .. } => match key.code {
                    KeyCode::Esc => {
                        return Some(KeyAction::ResolvePluginDialog(
                            PluginDialogResponse::Cancelled,
                        ));
                    }
                    KeyCode::Enter => {
                        return Some(KeyAction::ResolvePluginDialog(PluginDialogResponse::Text(
                            value.clone(),
                        )));
                    }
                    KeyCode::Backspace => {
                        value.pop();
                    }
                    KeyCode::Char(c) if !key.modifiers.contains(KeyModifiers::CONTROL) => {
                        value.push(c);
                    }
                    _ => {}
                },
            }
            None
        }
        Overlay::Pager {
            lines,
            scroll,
            hscroll,
            ..
        } => {
            let rows = app.pager_rows.max(1);
            let page = rows.max(2) - 1;
            let max_scroll = lines.len().saturating_sub(rows);
            match key.code {
                KeyCode::Esc | KeyCode::Enter | KeyCode::Char('q') => app.overlay = None,
                KeyCode::Up | KeyCode::Char('k') => *scroll = scroll.saturating_sub(1),
                KeyCode::Down | KeyCode::Char('j') => *scroll = (*scroll + 1).min(max_scroll),
                KeyCode::PageUp => *scroll = scroll.saturating_sub(page),
                KeyCode::PageDown | KeyCode::Char(' ') => {
                    *scroll = (*scroll + page).min(max_scroll)
                }
                KeyCode::Home => *scroll = 0,
                KeyCode::End => *scroll = max_scroll,
                KeyCode::Left | KeyCode::Char('h') => *hscroll = hscroll.saturating_sub(4),
                KeyCode::Right | KeyCode::Char('l') => *hscroll = hscroll.saturating_add(4),
                KeyCode::Char('0') => *hscroll = 0,
                _ => {}
            }
            None
        }
        Overlay::Help => {
            match key.code {
                KeyCode::Up | KeyCode::Char('k') => {
                    app.help_scroll = app.help_scroll.saturating_sub(1);
                }
                KeyCode::Down | KeyCode::Char('j') => {
                    app.help_scroll = app.help_scroll.saturating_add(1);
                }
                KeyCode::PageUp => app.help_scroll = app.help_scroll.saturating_sub(12),
                KeyCode::PageDown => app.help_scroll = app.help_scroll.saturating_add(12),
                KeyCode::Home => app.help_scroll = 0,
                KeyCode::End => app.help_scroll = usize::MAX,
                KeyCode::Esc | KeyCode::Enter | KeyCode::Char('q') | KeyCode::Char(' ') => {
                    app.overlay = None;
                }
                _ => {}
            }
            None
        }
        Overlay::Hotkeys => {
            match key.code {
                KeyCode::Up | KeyCode::Char('k') => {
                    app.hotkeys_scroll = app.hotkeys_scroll.saturating_sub(1);
                }
                KeyCode::Down | KeyCode::Char('j') => {
                    app.hotkeys_scroll = app.hotkeys_scroll.saturating_add(1);
                }
                KeyCode::PageUp => app.hotkeys_scroll = app.hotkeys_scroll.saturating_sub(12),
                KeyCode::PageDown => app.hotkeys_scroll = app.hotkeys_scroll.saturating_add(12),
                KeyCode::Home => app.hotkeys_scroll = 0,
                KeyCode::End => app.hotkeys_scroll = usize::MAX,
                KeyCode::Esc | KeyCode::Enter | KeyCode::Char('q') | KeyCode::Char(' ') => {
                    app.overlay = None;
                }
                _ => {}
            }
            None
        }
        Overlay::SessionPicker {
            sessions,
            selected,
            filter,
            confirm_delete,
            notice,
            ..
        } => {
            if key.code == KeyCode::Delete && key.kind != KeyEventKind::Press {
                return None;
            }
            let armed = confirm_delete.take();
            if armed.is_some() && key.code == KeyCode::Esc {
                return None;
            }
            *notice = None;
            // Tab starts an asynchronous scan. Fast typing followed by Enter
            // must have the same effect as waiting for the list to appear.
            app.resume_when_loaded = app.sessions_pending && key.code == KeyCode::Enter;
            match key.code {
                KeyCode::Esc => app.overlay = None,
                KeyCode::Tab => return Some(KeyAction::ToggleSessionScope),
                KeyCode::Delete if !app.sessions_pending => {
                    if let Some(session) = filter_sessions(sessions, filter).get(*selected) {
                        if session.path == app.session_path {
                            *notice = Some("Cannot delete the current session.".into());
                        } else if let Some(armed) = armed.filter(|armed| armed.path == session.path)
                        {
                            return Some(KeyAction::DeleteSession(armed));
                        } else {
                            *confirm_delete = Some((*session).clone());
                        }
                    }
                }
                KeyCode::Enter => {
                    if let Some(s) = filter_sessions(sessions, filter).get(*selected) {
                        return Some(KeyAction::SelectSession(s.path.clone()));
                    }
                }
                _ => picker_key(key, selected, filter, |q| {
                    filter_sessions(sessions, q).len()
                }),
            }
            None
        }
        Overlay::ModelPicker {
            models,
            selected,
            filter,
            target,
        } => {
            let cur_target = *target;
            let persist = (cur_target == ModelPickerTarget::Main || cur_target.is_subagent())
                && key.code == KeyCode::Char('s')
                && key.modifiers == KeyModifiers::CONTROL;
            let reset_subagent = cur_target.is_subagent()
                && key.code == KeyCode::Char('r')
                && key.modifiers == KeyModifiers::CONTROL;
            let cycle_subagent_effort = cur_target.is_subagent()
                && key.code == KeyCode::Char('t')
                && key.modifiers == KeyModifiers::CONTROL;
            match key.code {
                KeyCode::Esc => app.overlay = None,
                KeyCode::Tab if cur_target.is_subagent() => {
                    *target = cur_target.next_subagent();
                    *selected = 0;
                }
                KeyCode::BackTab if cur_target.is_subagent() => {
                    *target = cur_target.prev_subagent();
                    *selected = 0;
                }
                _ if reset_subagent => {
                    return Some(KeyAction::ClearSubagentModel(cur_target));
                }
                _ if cycle_subagent_effort => {
                    return Some(KeyAction::CycleSubagentEffort(cur_target));
                }
                code if code == KeyCode::Enter || persist => {
                    if let Some(&model) = filter_models(models, filter).get(*selected) {
                        return Some(KeyAction::SelectModel {
                            model: model.clone(),
                            target: cur_target,
                            persist,
                        });
                    }
                }
                _ => picker_key(key, selected, filter, |q| filter_models(models, q).len()),
            }
            None
        }
        Overlay::AccountPicker {
            accounts,
            selected,
            filter,
            confirm_remove,
        } => {
            let remove = key.code == KeyCode::Char('x') && key.modifiers == KeyModifiers::CONTROL;
            if remove && key.kind != KeyEventKind::Press {
                return None;
            }
            let armed = confirm_remove.take();
            if armed.is_some() && key.code == KeyCode::Esc {
                return None;
            }
            match key.code {
                KeyCode::Esc => app.overlay = None,
                KeyCode::Enter => {
                    if let Some(acc) = filter_accounts(accounts, filter).get(*selected) {
                        return Some(KeyAction::SelectAccount(acc.name.clone()));
                    }
                }
                _ if remove => {
                    if let Some(acc) = filter_accounts(accounts, filter).get(*selected) {
                        if armed.as_deref() == Some(acc.name.as_str()) {
                            return Some(KeyAction::RemoveAccount(acc.name.clone()));
                        } else {
                            *confirm_remove = Some(acc.name.clone());
                        }
                    }
                }
                _ => picker_key(key, selected, filter, |q| {
                    filter_accounts(accounts, q).len()
                }),
            }
            None
        }
    }
}

fn picker_key(
    key: KeyEvent,
    selected: &mut usize,
    filter: &mut String,
    count: impl FnOnce(&str) -> usize,
) {
    match key.code {
        KeyCode::Up | KeyCode::Down => {
            let len = count(filter);
            if len > 0 {
                *selected = if key.code == KeyCode::Down {
                    (*selected + 1) % len
                } else {
                    selected.checked_sub(1).unwrap_or(len - 1)
                };
            }
        }
        KeyCode::Backspace => {
            filter.pop();
            *selected = 0;
        }
        KeyCode::Char(c) if !key.modifiers.contains(KeyModifiers::CONTROL) => {
            filter.push(c);
            *selected = 0;
        }
        _ => {}
    }
}

/// Navigation of the slash command popup, when it is showing.
fn completion_key(app: &mut AppState, key: KeyEvent) -> Handled {
    let completions = app.completions();
    if !completions.is_empty() {
        let count = completions.len();
        if app.slash_selected >= count {
            app.slash_selected = 0;
        }
        match (key.code, key.modifiers) {
            (KeyCode::Up, m) if m.is_empty() => {
                app.slash_selected = if app.slash_selected == 0 {
                    count - 1
                } else {
                    app.slash_selected - 1
                };
                return Handled::Yes(None);
            }
            (KeyCode::Down, m) if m.is_empty() => {
                app.slash_selected = (app.slash_selected + 1) % count;
                return Handled::Yes(None);
            }
            (KeyCode::Tab, m) if !m.contains(KeyModifiers::SHIFT) => {
                let item = &completions[app.slash_selected];
                app.accept_completion(item);
                return Handled::Yes(None);
            }
            (KeyCode::Esc, _) => {
                app.slash_dismissed = true;
                return Handled::Yes(None);
            }
            (KeyCode::Enter, m)
                if !m.contains(KeyModifiers::SHIFT) && !m.contains(KeyModifiers::ALT) =>
            {
                let item = &completions[app.slash_selected];
                if item.submit_on_enter {
                    let run_text = item.run_text.clone();
                    let _ = app.take_input();
                    if run_text == "/quit" || run_text == "/exit" {
                        return Handled::Yes(Some(KeyAction::Quit));
                    }
                    return Handled::Yes(Some(KeyAction::Submit(run_text)));
                } else {
                    app.accept_completion(item);
                    return Handled::Yes(None);
                }
            }
            _ => {}
        }
    }
    Handled::No
}

/// Scrolling, queue control and editing of the message.
fn editor_key(app: &mut AppState, key: KeyEvent) -> Option<KeyAction> {
    match (key.code, key.modifiers) {
        (KeyCode::Esc, _) if app.runtime_busy() => return Some(KeyAction::Abort),
        (KeyCode::Esc, _) if app.is_scrolled_up() => {
            app.jump_to_bottom();
        }
        (KeyCode::Esc, _) if app.input.is_empty() => {
            if app.esc_armed() {
                app.esc_armed_until = None;
                return Some(KeyAction::GoBack);
            }
            app.esc_armed_until = Some(Instant::now() + Duration::from_millis(1200));
        }
        (KeyCode::Char('j'), KeyModifiers::CONTROL) => app.insert_char('\n'),
        (KeyCode::Char('a'), KeyModifiers::CONTROL) => app.move_line_edge(true),
        (KeyCode::Char('e'), KeyModifiers::CONTROL) => app.move_line_edge(false),
        (KeyCode::Char('k'), KeyModifiers::CONTROL) => app.kill_line(false),
        (KeyCode::Char('w'), KeyModifiers::CONTROL) => app.kill_word(true),
        (KeyCode::Char('y'), KeyModifiers::CONTROL) => app.yank(),
        #[cfg(windows)]
        (KeyCode::Char('v') | KeyCode::Char('V'), KeyModifiers::CONTROL) => {
            return Some(KeyAction::PasteClipboard);
        }
        (KeyCode::Char('u'), KeyModifiers::CONTROL) if !app.input.is_empty() => app.kill_line(true),
        (KeyCode::Char('l'), KeyModifiers::CONTROL) if key.kind == KeyEventKind::Press => {
            return Some(KeyAction::OpenModelPicker);
        }
        (KeyCode::F(5), KeyModifiers::NONE) => return Some(KeyAction::Redraw),
        (KeyCode::Char('g'), KeyModifiers::CONTROL) => return Some(KeyAction::OpenEditor),
        (KeyCode::Char('z'), KeyModifiers::CONTROL) => return Some(KeyAction::Suspend),
        (KeyCode::Char('r'), KeyModifiers::CONTROL) => return Some(KeyAction::SearchHistory),
        (KeyCode::Backspace, m) if m.intersects(KeyModifiers::ALT | KeyModifiers::CONTROL) => {
            app.kill_word(true);
        }
        (KeyCode::Delete, m) if m.intersects(KeyModifiers::ALT | KeyModifiers::CONTROL) => {
            app.kill_word(false);
        }
        (KeyCode::Char('d'), KeyModifiers::ALT) => app.kill_word(false),
        (KeyCode::Char('b'), KeyModifiers::ALT) => app.move_word(true),
        (KeyCode::Char('f'), KeyModifiers::ALT) => app.move_word(false),
        (KeyCode::Left, m) if m.intersects(KeyModifiers::ALT | KeyModifiers::CONTROL) => {
            app.move_word(true);
        }
        (KeyCode::Right, m) if m.intersects(KeyModifiers::ALT | KeyModifiers::CONTROL) => {
            app.move_word(false);
        }
        (KeyCode::Char('t'), m) if m.contains(KeyModifiers::CONTROL) => {
            app.show_thinking = !app.show_thinking;
            app.toggled_thinking.clear();
        }
        (KeyCode::Char('o'), m) if m.contains(KeyModifiers::CONTROL) => {
            app.show_tool_details = !app.show_tool_details;
            app.toggled_tools.clear();
        }
        (KeyCode::BackTab, _) => return Some(KeyAction::CycleThinkingEffort),
        (KeyCode::Tab, m) if m.contains(KeyModifiers::SHIFT) => {
            return Some(KeyAction::CycleThinkingEffort);
        }
        (KeyCode::PageUp, _) => {
            app.auto_scroll = false;
            app.scroll = app.scroll.saturating_sub(usize::from(
                app.transcript_rect.height.saturating_sub(1).max(1),
            ));
        }
        (KeyCode::PageDown, _) => {
            app.scroll = app.scroll.saturating_add(usize::from(
                app.transcript_rect.height.saturating_sub(1).max(1),
            ));
            if app.scroll >= app.max_scroll {
                app.auto_scroll = true;
            }
        }
        (KeyCode::Char('u'), m) if m.contains(KeyModifiers::CONTROL) => {
            app.auto_scroll = false;
            app.scroll = app
                .scroll
                .saturating_sub(usize::from((app.transcript_rect.height / 2).max(1)));
        }
        (KeyCode::Char('f'), KeyModifiers::CONTROL) => {
            app.scroll = app
                .scroll
                .saturating_add(usize::from((app.transcript_rect.height / 2).max(1)));
            if app.scroll >= app.max_scroll {
                app.auto_scroll = true;
            }
        }
        (KeyCode::Up, m) if m.contains(KeyModifiers::ALT) => {
            app.pop_queued_for_edit();
        }
        (KeyCode::Char('m') | KeyCode::Char('M'), m) if m.contains(KeyModifiers::ALT) => {
            if !app.follow_up_queue.is_empty() {
                return Some(KeyAction::SendQueuedNow);
            }
        }
        (KeyCode::Char('x') | KeyCode::Char('X'), m) if m.contains(KeyModifiers::ALT) => {
            if !app.follow_up_queue.is_empty() {
                app.follow_up_queue.clear();
                app.queue_paused = false;
            }
        }
        (KeyCode::Up, m) if m.contains(KeyModifiers::SHIFT) => {
            app.auto_scroll = false;
            app.scroll = app.scroll.saturating_sub(3);
        }
        (KeyCode::Down, m) if m.contains(KeyModifiers::SHIFT) => {
            app.scroll = app.scroll.saturating_add(3);
            if app.scroll >= app.max_scroll {
                app.auto_scroll = true;
            }
        }
        (KeyCode::Enter, m) if m.contains(KeyModifiers::SHIFT) || m.contains(KeyModifiers::ALT) => {
            app.insert_char('\n');
        }
        // For terminals that cannot report a modified Enter.
        (KeyCode::Enter, _) if app.ends_with_backslash() => {
            app.backspace();
            app.insert_char('\n');
        }
        (KeyCode::Enter, _) => {
            let text = app.take_input();
            if !text.trim().is_empty() {
                if text.trim() == "/quit" || text.trim() == "/exit" {
                    return Some(KeyAction::Quit);
                }
                return Some(KeyAction::Submit(text));
            }
        }
        (KeyCode::Backspace, _) => app.backspace(),
        (KeyCode::Delete, _) => app.delete(),
        (KeyCode::Left, _) => app.move_left(),
        (KeyCode::Right, _) => app.move_right(),
        (KeyCode::Home, m) if m.contains(KeyModifiers::CONTROL) => app.cursor_chars = 0,
        (KeyCode::Home, _) => app.move_line_edge(true),
        (KeyCode::End, _) if app.input.is_empty() => {
            app.auto_scroll = true;
            app.scroll = app.max_scroll;
        }
        (KeyCode::End, m) if m.contains(KeyModifiers::CONTROL) => {
            app.cursor_chars = app.input.chars().count()
        }
        (KeyCode::End, _) => app.move_line_edge(false),
        (KeyCode::Up, m) if m.contains(KeyModifiers::CONTROL) => {
            app.move_input_line(true);
        }
        (KeyCode::Down, m) if m.contains(KeyModifiers::CONTROL) => {
            app.move_input_line(false);
        }
        (KeyCode::Up, _) => {
            if !app.move_input_line(true) {
                app.history_prev();
            }
        }
        (KeyCode::Down, _) => {
            if !app.move_input_line(false) {
                app.history_next();
            }
        }
        (KeyCode::Char(c), m) if !m.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) => {
            app.insert_char(c);
        }
        _ => {}
    }
    None
}
