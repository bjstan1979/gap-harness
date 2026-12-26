use super::app::*;
use super::commands::*;
use super::input::*;
use super::mouse::*;
use super::theme::ThemeId;
use super::*;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
#[test]
fn ctrl_d_quits_before_overlay_and_input_handling() {
    let mut app = AppState::new(
        PathBuf::from("/tmp"),
        ProviderKind::Codex,
        "test".into(),
        "OFF".into(),
    );
    let quit = KeyEvent::new(KeyCode::Char('d'), KeyModifiers::CONTROL);
    assert!(matches!(
        handle_key(&mut app, quit),
        Some(KeyAction::QuitNow)
    ));
    app.busy = true;
    app.set_input("/help".into());
    app.overlay = Some(Overlay::Hotkeys);
    assert!(matches!(
        handle_key(&mut app, quit),
        Some(KeyAction::QuitNow)
    ));
    app.overlay = None;
    assert!(matches!(
        handle_key(&mut app, quit),
        Some(KeyAction::QuitNow)
    ));
    app.transcript_rect.height = 12;
    app.max_scroll = 30;
    let scroll = KeyEvent::new(KeyCode::Char('f'), KeyModifiers::CONTROL);
    assert!(handle_key(&mut app, scroll).is_none());
    assert_eq!(app.scroll, 6);
}

#[test]
fn mouse_wheel_scrolls_transcript_without_touching_input_history() {
    let mut app = AppState::new(
        PathBuf::from("/tmp"),
        ProviderKind::CodeBuddy,
        "glm-5.0".into(),
        "OFF".into(),
    );
    app.record_history("first prompt");
    app.record_history("second prompt");
    app.set_input("current draft".into());
    app.max_scroll = 20;
    app.scroll = 20;
    app.auto_scroll = true;

    handle_mouse(
        &mut app,
        MouseEvent {
            kind: MouseEventKind::ScrollUp,
            column: 10,
            row: 10,
            modifiers: KeyModifiers::NONE,
        },
    );
    assert_eq!(app.scroll, 17);
    assert!(!app.auto_scroll);
    assert_eq!(app.input, "current draft");
    assert_eq!(app.history_index, None);

    handle_mouse(
        &mut app,
        MouseEvent {
            kind: MouseEventKind::ScrollDown,
            column: 10,
            row: 10,
            modifiers: KeyModifiers::NONE,
        },
    );
    assert_eq!(app.scroll, 20);
    assert!(app.auto_scroll);
    assert_eq!(app.input, "current draft");
}

#[test]
fn back_to_bottom_pill_click_and_esc_jump_to_bottom() {
    let mut app = AppState::new(
        PathBuf::from("/tmp"),
        ProviderKind::CodeBuddy,
        "glm-5.0".into(),
        "OFF".into(),
    );
    app.max_scroll = 40;
    app.scroll = 12;
    app.auto_scroll = false;
    app.back_to_bottom_rect = Some(ratatui::layout::Rect::new(40, 30, 24, 1));

    // Clicking outside pill does nothing
    handle_mouse(
        &mut app,
        MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: 10,
            row: 10,
            modifiers: KeyModifiers::NONE,
        },
    );
    assert_eq!(app.scroll, 12);
    assert!(!app.auto_scroll);

    // Clicking inside pill jumps to bottom
    handle_mouse(
        &mut app,
        MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: 48,
            row: 30,
            modifiers: KeyModifiers::NONE,
        },
    );
    assert_eq!(app.scroll, 40);
    assert!(app.auto_scroll);

    // Esc jumps to bottom when scrolled up and idle
    app.scroll = 5;
    app.auto_scroll = false;
    assert!(handle_key(&mut app, KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)).is_none());
    assert_eq!(app.scroll, 40);
    assert!(app.auto_scroll);

    // Esc still aborts when busy
    app.busy = true;
    app.scroll = 5;
    app.auto_scroll = false;
    assert!(matches!(
        handle_key(&mut app, KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)),
        Some(KeyAction::Abort)
    ));
}

#[test]
fn hydrate_restores_last_request_across_compaction_and_rollback_notes() {
    use crate::agent::session::SessionPayload;
    use crate::provider::types::ChatMessage;

    let dir = tempfile::tempdir().unwrap();
    let mut session = SessionStore::open_at(dir.path().join("s.jsonl")).unwrap();
    session
        .append(SessionPayload::Message {
            message: ChatMessage::user("first\nrequest"),
        })
        .unwrap();
    session
        .append(SessionPayload::Compaction {
            summary: "sum".into(),
            kept_from_index: 1,
            source_map: "e_1".into(),
        })
        .unwrap();
    session
        .append(SessionPayload::Message {
            message: ChatMessage::Assistant {
                content: "done".into(),
                thinking: String::new(),
                tool_calls: Vec::new(),
            },
        })
        .unwrap();

    let mut app = AppState::new(
        dir.path().to_path_buf(),
        ProviderKind::Codex,
        "gpt-6.2-sol".into(),
        "gap: auto".into(),
    );
    hydrate_blocks_from_session(&mut app, &session);
    assert_eq!(app.last_request, "first request");

    session
        .append(SessionPayload::Message {
            message: ChatMessage::user("[checkpoint rollback completed] Reason: retry\nOriginal request: fix   topbar\nnow"),
        })
        .unwrap();
    hydrate_blocks_from_session(&mut app, &session);
    assert_eq!(app.last_request, "fix topbar now");
    app.blocks.clear();
    hydrate_blocks_from_session(&mut app, &session);
    let history = app.input_history.clone();
    let block_count = app.blocks.len();
    app.blocks.clear();
    session
        .append(SessionPayload::Message {
            message: ChatMessage::Harness {
                content: "<channels>not a new request</channels>".into(),
            },
        })
        .unwrap();
    hydrate_blocks_from_session(&mut app, &session);
    assert_eq!(app.last_request, "fix topbar now");
    assert_eq!(app.input_history, history);
    assert_eq!(app.blocks.len(), block_count);
}

#[test]
fn theme_picker_live_previews_reverts_on_cancel_and_confirms_on_enter() {
    let mut app = AppState::new(
        PathBuf::from("/tmp"),
        ProviderKind::Codex,
        "gpt-6.2-sol".into(),
        "gap: auto".into(),
    );
    assert_eq!(app.theme, ThemeId::System);

    app.overlay = Some(Overlay::ThemePicker {
        selected: 0,
        original: ThemeId::System,
    });

    assert!(handle_key(&mut app, KeyEvent::new(KeyCode::Down, KeyModifiers::NONE)).is_none());
    assert_eq!(app.theme, ThemeId::TokyoNight);

    assert!(
        handle_key(
            &mut app,
            KeyEvent::new(KeyCode::Char('4'), KeyModifiers::NONE)
        )
        .is_none()
    );
    assert_eq!(app.theme, ThemeId::GruvboxDark);

    // Esc restores original theme
    assert!(handle_key(&mut app, KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)).is_none());
    assert_eq!(app.theme, ThemeId::System);
    assert!(app.overlay.is_none());

    // Ctrl+C also restores original theme
    app.overlay = Some(Overlay::ThemePicker {
        selected: 0,
        original: ThemeId::System,
    });
    assert!(handle_key(&mut app, KeyEvent::new(KeyCode::Down, KeyModifiers::NONE)).is_none());
    assert_eq!(app.theme, ThemeId::TokyoNight);
    assert!(
        handle_key(
            &mut app,
            KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL)
        )
        .is_none()
    );
    assert_eq!(app.theme, ThemeId::System);
    assert!(app.overlay.is_none());

    // Enter confirms current selection
    app.overlay = Some(Overlay::ThemePicker {
        selected: 0,
        original: ThemeId::System,
    });
    assert!(
        handle_key(
            &mut app,
            KeyEvent::new(KeyCode::Char('3'), KeyModifiers::NONE)
        )
        .is_none()
    );
    assert_eq!(app.theme, ThemeId::Vesper);
    assert!(matches!(
        handle_key(&mut app, KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
        Some(KeyAction::SelectTheme(ThemeId::Vesper))
    ));
}

#[test]
fn alt_m_triggers_immediate_send_only_when_queue_non_empty() {
    let mut app = AppState::new(
        PathBuf::from("/tmp"),
        ProviderKind::Codex,
        "gpt-6.2-sol".into(),
        "gap: auto".into(),
    );
    app.busy = true;
    // Empty queue: Alt+M must be a no-op and must NOT type 'm' into the editor.
    assert!(
        handle_key(
            &mut app,
            KeyEvent::new(KeyCode::Char('m'), KeyModifiers::ALT)
        )
        .is_none()
    );
    assert!(app.input.is_empty());

    app.follow_up_queue.push_back("urgent steer".into());
    assert!(matches!(
        handle_key(
            &mut app,
            KeyEvent::new(KeyCode::Char('m'), KeyModifiers::ALT)
        ),
        Some(KeyAction::SendQueuedNow)
    ));
    assert!(app.input.is_empty());
}

#[test]
fn shift_tab_cycles_thinking_effort() {
    let mut app = AppState::new(
        PathBuf::from("/tmp"),
        ProviderKind::Codex,
        "gpt-6.3-astra".into(),
        "gap: auto".into(),
    );
    assert!(matches!(
        handle_key(
            &mut app,
            KeyEvent::new(KeyCode::BackTab, KeyModifiers::SHIFT)
        ),
        Some(KeyAction::CycleThinkingEffort)
    ));
    assert!(matches!(
        handle_key(&mut app, KeyEvent::new(KeyCode::Tab, KeyModifiers::SHIFT)),
        Some(KeyAction::CycleThinkingEffort)
    ));
}

#[test]
fn input_box_mouse_drag_highlights_and_copies_to_clipboard() {
    use ratatui::{Terminal, backend::TestBackend};

    let mut app = AppState::new(
        PathBuf::from("/tmp"),
        ProviderKind::Codex,
        "gpt-6.2-sol".into(),
        "gap: auto".into(),
    );
    app.theme = ThemeId::TokyoNight;
    let mut terminal = Terminal::new(TestBackend::new(24, 14)).unwrap();

    // Empty input box (placeholder): dragging must not select or copy placeholder text.
    terminal.draw(|f| render::draw(f, &mut app)).unwrap();
    let r = app.input_rect;
    handle_mouse(
        &mut app,
        MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: r.x,
            row: r.y,
            modifiers: KeyModifiers::NONE,
        },
    );
    assert!(app.selection.is_none());

    // Non-empty input with soft wrap, CJK, tab, and explicit newline (all 3 rows visible).
    let mut terminal = Terminal::new(TestBackend::new(24, 18)).unwrap();
    app.set_input("hello\t世界abcdefghij123456\nline2".into());
    terminal.draw(|f| render::draw(f, &mut app)).unwrap();
    let r = app.input_rect;
    assert!(r.height >= 3 && app.input_scroll == 0 && app.input_rows.len() == 3);

    // Drag across the soft-wrapped line from col 0 row 0 to col 5 row 1.
    handle_mouse(
        &mut app,
        MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: r.x,
            row: r.y,
            modifiers: KeyModifiers::NONE,
        },
    );
    handle_mouse(
        &mut app,
        MouseEvent {
            kind: MouseEventKind::Drag(MouseButton::Left),
            column: r.x + 5,
            row: r.y + 1,
            modifiers: KeyModifiers::NONE,
        },
    );
    let sel = app.selection.expect("input selection active");
    assert_eq!(sel.target, SelectionTarget::Input);
    assert!(!app.is_edge_dragging());

    // Verify highlight is painted inside input_rect.
    terminal.draw(|f| render::draw(f, &mut app)).unwrap();
    let palette = app.theme.palette();
    let buf = terminal.backend().buffer();
    assert_eq!(buf[(r.x, r.y)].bg, palette.selection_bg);
    assert_eq!(buf[(r.x + 5, r.y + 1)].bg, palette.selection_bg);

    let expected = extract_editor_selection(&app.input_rows, &sel);
    assert_eq!(expected, "hello\t世界abcdefghij123456");

    // Releasing mouse clears selection and triggers copied toast.
    handle_mouse(
        &mut app,
        MouseEvent {
            kind: MouseEventKind::Up(MouseButton::Left),
            column: r.x + 5,
            row: r.y + 1,
            modifiers: KeyModifiers::NONE,
        },
    );
    assert!(app.selection.is_none());
    assert_eq!(
        app.active_copied_toast(),
        Some(format!("Copied {} chars", expected.chars().count()).as_str())
    );

    // Scrolled input viewport (input_scroll > 0) maps screen rows with offset.
    let mut small = Terminal::new(TestBackend::new(24, 14)).unwrap();
    small.draw(|f| render::draw(f, &mut app)).unwrap();
    let r = app.input_rect;
    assert_eq!(app.input_scroll, 1);
    handle_mouse(
        &mut app,
        MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: r.x,
            row: r.y,
            modifiers: KeyModifiers::NONE,
        },
    );
    handle_mouse(
        &mut app,
        MouseEvent {
            kind: MouseEventKind::Drag(MouseButton::Left),
            column: r.x + 4,
            row: r.y + 1,
            modifiers: KeyModifiers::NONE,
        },
    );
    let sel = app.selection.expect("scrolled input selection active");
    assert_eq!(
        extract_editor_selection(&app.input_rows, &sel),
        "123456\nline2"
    );
}

#[test]
fn click_toggles_individual_thought_and_tool_without_hotkey_hints() {
    use ratatui::{Terminal, backend::TestBackend};

    let mut app = AppState::new(
        std::path::PathBuf::from("/tmp"),
        ProviderKind::Codex,
        "gpt-6.2-sol".into(),
        "gap: auto".into(),
    );
    app.blocks.push(UiBlock::Assistant {
        text: "First answer".into(),
        thinking: "secret thought one".into(),
    });
    app.blocks.push(UiBlock::Tool {
        id: "t1".into(),
        name: "bash".into(),
        args: serde_json::json!({"command": "echo hi"}),
        output: "line one\nline two".into(),
        done: true,
        is_error: false,
        started_at: None,
        elapsed_ms: Some(12),
    });
    app.blocks.push(UiBlock::Tool {
        id: "t2".into(),
        name: "bash".into(),
        args: serde_json::json!({"command": "echo bye"}),
        output: "bye one\nbye two".into(),
        done: true,
        is_error: false,
        started_at: None,
        elapsed_ms: Some(8),
    });
    app.blocks.push(UiBlock::Assistant {
        text: "Second answer".into(),
        thinking: "secret thought two".into(),
    });

    let mut term = Terminal::new(TestBackend::new(80, 24)).unwrap();
    term.draw(|f| render::draw(f, &mut app)).unwrap();

    // Collapsed view hides both thoughts and tool bodies, with zero Ctrl+T / Ctrl+O hints.
    let joined = app.transcript_visual_lines.join("\n");
    assert!(
        !joined.contains("Ctrl+T") && !joined.contains("Ctrl+O"),
        "{joined}"
    );
    assert!(!joined.contains("secret thought one") && !joined.contains("line one"));

    let click_row = |app: &mut AppState, doc_row: usize| {
        let screen_row = app.transcript_rect.y + (doc_row - app.scroll) as u16;
        let col = app.transcript_rect.x + 3;
        handle_mouse(
            app,
            MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: col,
                row: screen_row,
                modifiers: KeyModifiers::NONE,
            },
        );
        handle_mouse(
            app,
            MouseEvent {
                kind: MouseEventKind::Up(MouseButton::Left),
                column: col,
                row: screen_row,
                modifiers: KeyModifiers::NONE,
            },
        );
    };

    // Click first thought -> expands ONLY first thought.
    let thought1_row = app
        .transcript_visual_lines
        .iter()
        .position(|l| l.contains("◇ thought (1 line)"))
        .expect("thought row");
    click_row(&mut app, thought1_row);
    term.draw(|f| render::draw(f, &mut app)).unwrap();
    let after_t1 = app.transcript_visual_lines.join("\n");
    assert!(after_t1.contains("secret thought one"));
    assert!(!after_t1.contains("secret thought two"));

    // Click Assistant reply text -> does NOT collapse first thought.
    let reply_row = app
        .transcript_visual_lines
        .iter()
        .position(|l| l.contains("First answer"))
        .expect("reply row");
    click_row(&mut app, reply_row);
    term.draw(|f| render::draw(f, &mut app)).unwrap();
    assert!(app.is_thinking_expanded(0));

    // Click first tool call -> expands ONLY first tool call.
    let tool1_row = app
        .transcript_visual_lines
        .iter()
        .position(|l| l.contains("echo hi"))
        .expect("tool1 row");
    click_row(&mut app, tool1_row);
    term.draw(|f| render::draw(f, &mut app)).unwrap();
    let after_tool1 = app.transcript_visual_lines.join("\n");
    assert!(after_tool1.contains("line one") && after_tool1.contains("line two"));
    assert!(!after_tool1.contains("bye one"));

    // Click first tool call again -> collapses it back.
    click_row(&mut app, tool1_row);
    term.draw(|f| render::draw(f, &mut app)).unwrap();
    assert!(!app.is_tool_expanded(1));
}

#[test]
fn compacting_state_allows_abort_and_renders_hud_badge() {
    let mut app = AppState::new(
        PathBuf::from("/tmp"),
        ProviderKind::Codex,
        "gpt-5".into(),
        "gap: auto".into(),
    );
    app.compacting = true;
    app.ui_state = AgentUiState::Compacting;
    assert!(app.runtime_busy());
    assert!(!app.busy);

    assert!(matches!(
        input::handle_key(&mut app, KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)),
        Some(KeyAction::Abort)
    ));
    assert!(matches!(
        input::handle_key(
            &mut app,
            KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL)
        ),
        Some(KeyAction::Abort)
    ));

    let (top, _, _) = hud::build_hud_lines(&app, 100);
    let rendered: String = top.spans.iter().map(|s| s.content.as_ref()).collect();
    assert!(
        rendered.contains("COMPACT"),
        "expected COMPACT in HUD, got: {rendered}"
    );
}

#[test]
fn pager_clamps_end_and_scrolls_horizontally() {
    let mut app = AppState::new(
        PathBuf::from("/tmp"),
        ProviderKind::Codex,
        "gpt-5".into(),
        "gap: auto".into(),
    );
    let wide = format!("+prefix_{}_TAIL_MARKER", "x".repeat(90));
    app.overlay = Some(Overlay::Pager {
        title: "Diff".into(),
        lines: (0..40)
            .map(|i| {
                if i == 0 {
                    wide.clone()
                } else {
                    format!("line {i}")
                }
            })
            .collect(),
        scroll: 0,
        hscroll: 0,
    });
    let mut term = Terminal::new(ratatui::backend::TestBackend::new(60, 16)).unwrap();
    term.draw(|f| render::draw(f, &mut app)).unwrap();
    assert!(app.pager_rows > 0 && app.pager_rows < 16);

    // End jumps to max_scroll, and a single Up moves immediately.
    input::handle_key(&mut app, KeyEvent::new(KeyCode::End, KeyModifiers::NONE));
    let at_end = match &app.overlay {
        Some(Overlay::Pager { scroll, .. }) => *scroll,
        _ => panic!("expected pager"),
    };
    assert_eq!(at_end, 40 - app.pager_rows);
    input::handle_key(&mut app, KeyEvent::new(KeyCode::Up, KeyModifiers::NONE));
    let after_up = match &app.overlay {
        Some(Overlay::Pager { scroll, .. }) => *scroll,
        _ => panic!("expected pager"),
    };
    assert_eq!(after_up, at_end - 1);

    // Home + Right reveals the tail of the wide line.
    input::handle_key(&mut app, KeyEvent::new(KeyCode::Home, KeyModifiers::NONE));
    for _ in 0..20 {
        input::handle_key(&mut app, KeyEvent::new(KeyCode::Right, KeyModifiers::NONE));
    }
    term.draw(|f| render::draw(f, &mut app)).unwrap();
    let buf = term.backend().buffer();
    let mut screen = String::new();
    for y in 0..16 {
        for x in 0..60 {
            screen.push_str(buf[(x, y)].symbol());
        }
        screen.push('\n');
    }
    assert!(
        screen.contains("TAIL_MARKER"),
        "expected horizontal scroll to show TAIL_MARKER:\n{screen}"
    );
}

#[test]
fn file_completion_cache_refreshes_when_files_version_changes() {
    let mut app = AppState::new(
        PathBuf::from("/tmp"),
        ProviderKind::Codex,
        "gpt-5".into(),
        "gap: auto".into(),
    );
    app.files = Some(std::sync::Arc::new(vec!["src/alpha.rs".into()]));
    app.files_version = 1;
    app.set_input("@al".into());
    assert_eq!(app.completions().len(), 1);
    assert_eq!(app.completions()[0].label, "src/alpha.rs");

    app.files = Some(std::sync::Arc::new(vec![
        "src/alpha.rs".into(),
        "src/all.rs".into(),
    ]));
    app.files_version = 2;
    assert_eq!(app.completions().len(), 2);
}

#[test]
fn large_pastes_expand_in_single_pass_without_corrupting_embedded_markers() {
    let mut app = AppState::new(
        PathBuf::from("/tmp"),
        ProviderKind::Codex,
        "gpt-5".into(),
        "gap: auto".into(),
    );
    let first = format!(
        "line0\n[Pasted text #2: 10 lines]\n{}",
        (2..10)
            .map(|i| format!("a{i}"))
            .collect::<Vec<_>>()
            .join("\n")
    );
    let second = (0..10)
        .map(|i| format!("b{i}"))
        .collect::<Vec<_>>()
        .join("\n");
    app.paste(&first);
    app.insert_text(" + ");
    app.paste(&second);

    let sent = app.take_input();
    assert_eq!(sent, format!("{first} + {second}"));
}

#[test]
fn out_of_order_completion_updates_one_block_and_keeps_the_other_running() {
    let mut app = AppState::new(
        PathBuf::from("/tmp"),
        ProviderKind::Codex,
        "gpt-5".into(),
        "gap: auto".into(),
    );
    for (id, name) in [("slow", "bash"), ("fast", "read")] {
        app.apply_agent_event(AgentEvent::ToolCallStart {
            id: id.into(),
            name: name.into(),
            args: serde_json::json!({}),
            args_preview: "{}".into(),
        });
    }
    app.apply_agent_event(AgentEvent::ToolCallEnd {
        id: "fast".into(),
        name: "read".into(),
        is_error: false,
        output_preview: "ready".into(),
        output: "ready".into(),
    });
    assert!(matches!(&app.ui_state, AgentUiState::ToolUse(name) if name == "bash"));
    assert!(app.blocks.iter().any(|block| matches!(block,
        UiBlock::Tool { id, done: false, .. } if id == "slow")));
    assert!(app.blocks.iter().any(|block| matches!(block,
        UiBlock::Tool { id, done: true, output, .. } if id == "fast" && output == "ready")));
}

#[test]
fn transcript_cache_matches_full_rebuild_on_same_length_tool_replace_and_turn_done() {
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;

    let mut app = AppState::new(
        PathBuf::from("/tmp"),
        ProviderKind::Codex,
        "gpt-5".into(),
        "gap: auto".into(),
    );
    app.busy = true;
    app.blocks.push(UiBlock::User("run checks".into()));
    app.blocks.push(UiBlock::Assistant {
        text: String::new(),
        thinking: String::new(),
    });
    app.apply_agent_event(AgentEvent::ToolCallStart {
        id: "t1".into(),
        name: "bash".into(),
        args_preview: "echo one".into(),
        args: serde_json::json!({"command": "echo one"}),
    });
    app.apply_agent_event(AgentEvent::ToolCallEnd {
        id: "t1".into(),
        name: "bash".into(),
        is_error: false,
        output_preview: "one".into(),
        output: "one".into(),
    });

    let mut term = Terminal::new(TestBackend::new(80, 24)).unwrap();
    term.draw(|f| render::draw(f, &mut app)).unwrap();

    // Replacing the trailing empty Assistant placeholder with a second Tool keeps
    // `blocks.len()` unchanged, so the previous Tool's trailing blank line must
    // still be invalidated.
    app.apply_agent_event(AgentEvent::ToolCallStart {
        id: "t2".into(),
        name: "bash".into(),
        args_preview: "echo two".into(),
        args: serde_json::json!({"command": "echo two"}),
    });
    if let Some(UiBlock::Tool {
        started_at,
        elapsed_ms,
        ..
    }) = app.blocks.last_mut()
    {
        *started_at = None;
        *elapsed_ms = Some(0);
    }
    term.draw(|f| render::draw(f, &mut app)).unwrap();
    let incremental_lines = app.transcript_visual_lines.clone();

    app.transcript = Default::default();
    term.draw(|f| render::draw(f, &mut app)).unwrap();
    assert_eq!(incremental_lines, app.transcript_visual_lines);

    // Finish second tool, stream an unclosed fenced block, then end the turn
    // without adding any new blocks so `busy` flips true -> false on the last block.
    app.apply_agent_event(AgentEvent::ToolCallEnd {
        id: "t2".into(),
        name: "bash".into(),
        is_error: false,
        output_preview: "two".into(),
        output: "two".into(),
    });
    app.apply_agent_event(AgentEvent::TextDelta("```rust\nlet x = 1;".into()));
    term.draw(|f| render::draw(f, &mut app)).unwrap();

    app.apply_agent_event(AgentEvent::TurnDone {
        status: RunStatus::Completed,
    });
    term.draw(|f| render::draw(f, &mut app)).unwrap();
    let incremental_after_done = app.transcript_visual_lines.clone();

    app.transcript = Default::default();
    term.draw(|f| render::draw(f, &mut app)).unwrap();
    assert_eq!(incremental_after_done, app.transcript_visual_lines);
}

#[test]
fn responsive_layout_preserves_draft_transcript_and_single_timer_across_sizes() {
    use crate::agent::plan::{PlanState, PlanStatus, PlanStep};
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;

    let make_app = || {
        let mut app = AppState::new(
            PathBuf::from("/home/user/projects/gap-harness"),
            ProviderKind::CodeBuddy,
            "hy4flash-free".into(),
            "gap: auto".into(),
        );
        app.busy = true;
        app.ui_state = AgentUiState::ToolUse("bash".into());
        app.turn_started_at = Some(Instant::now() - Duration::from_secs(12));
        app.blocks.push(UiBlock::User("检查布局".into()));
        app.blocks.push(UiBlock::Assistant {
            text: "第一行正文\n第二行正文\n第三行正文\n第四行正文".into(),
            thinking: String::new(),
        });
        app.plan = Some(PlanState {
            tool_call_id: "p1".into(),
            steps: (1..=6)
                .map(|i| PlanStep {
                    id: format!("s{i}"),
                    goal: format!("step {i}"),
                    status: if i == 1 {
                        PlanStatus::InProgress
                    } else {
                        PlanStatus::Pending
                    },
                })
                .collect(),
            progress: None,
        });
        app.follow_up_queue.push_back("排队一".into());
        app.follow_up_queue.push_back("排队二".into());
        app.follow_up_queue.push_back("排队三".into());
        app.set_input("中文草稿内容".into());
        app
    };

    let render_screen = |w: u16, h: u16| -> (AppState, String) {
        let mut app = make_app();
        let mut term = Terminal::new(TestBackend::new(w, h)).unwrap();
        term.draw(|f| render::draw(f, &mut app)).unwrap();
        let buf = term.backend().buffer();
        let mut out = String::new();
        for y in 0..h {
            let mut x = 0;
            while x < w {
                let sym = buf[(x, y)].symbol();
                out.push_str(sym);
                x += unicode_width::UnicodeWidthStr::width(sym).max(1) as u16;
            }
            out.push('\n');
        }
        (app, out)
    };

    // 110x36: top timer present once, not duplicated in bottom HUD.
    let (app_large, screen_large) = render_screen(110, 36);
    let lines_large: Vec<&str> = screen_large.lines().collect();
    assert!(
        lines_large[0].contains("12."),
        "top bar should show timer: {}",
        lines_large[0]
    );
    assert!(
        !lines_large.last().unwrap().contains("12."),
        "bottom HUD should not duplicate timer: {}",
        lines_large.last().unwrap()
    );
    assert!(app_large.transcript_rect.height >= 12);

    // 80x24: transcript keeps at least 6 inner text rows instead of being crushed to 2.
    let (app_med, screen_med) = render_screen(80, 24);
    assert!(
        app_med.transcript_rect.height >= 6,
        "expected >= 6 transcript text rows on 80x24, got {}",
        app_med.transcript_rect.height
    );
    assert!(screen_med.contains("中文草稿内容"));

    // 40x12: input keeps at least 1 inner text row so Chinese draft stays visible.
    let (app_tiny, screen_tiny) = render_screen(40, 12);
    assert!(
        app_tiny.input_rect.height >= 1,
        "input inner height must stay >= 1 on 40x12, got {}",
        app_tiny.input_rect.height
    );
    assert!(
        screen_tiny.contains("中文草稿内容"),
        "Chinese draft must be visible on 40x12:\n{screen_tiny}"
    );
    assert!(
        app_tiny.transcript_rect.height >= 2,
        "transcript must stay >= 2 text rows on 40x12, got {}",
        app_tiny.transcript_rect.height
    );
}

#[test]
fn editing_inside_a_fold_preserves_or_removes_the_whole_paste() {
    let mut app = AppState::new(
        PathBuf::from("/tmp"),
        ProviderKind::Codex,
        "gpt-5".into(),
        "gap: auto".into(),
    );
    let pasted = "中文\n".repeat(10);
    app.insert_text("前");
    app.paste(&pasted);
    let fold_end = app.cursor_chars;
    app.insert_text("后");
    app.cursor_chars = 2;
    app.insert_char('!');
    assert_eq!(app.cursor_chars, fold_end + 1);
    app.cursor_chars = 2;
    app.kill_word(true);
    app.yank();
    assert_eq!(app.take_input(), format!("前{pasted}!后"));

    app.insert_text("前");
    app.paste(&pasted);
    app.paste(&"B\n".repeat(10));
    app.cursor_chars = 2;
    app.delete();
    assert_eq!(app.cursor_chars, 1);
    assert_eq!(app.take_input(), "前".to_owned() + &"B\n".repeat(10));
}

#[test]
fn replacing_first_large_paste_keeps_send_order() {
    let mut app = AppState::new(
        PathBuf::from("/tmp"),
        ProviderKind::Codex,
        "gpt-5".into(),
        "gap: auto".into(),
    );
    app.paste(&"A\n".repeat(10));
    let first_end = app.cursor_chars;
    app.paste(&"B\n".repeat(10));
    app.cursor_chars = first_end;
    app.backspace();
    app.paste(&"C\n".repeat(10));
    assert_eq!(app.take_input(), "C\n".repeat(10) + &"B\n".repeat(10));
}

#[test]
fn selection_keeps_combining_marks_with_base_character() {
    for target in [SelectionTarget::Transcript, SelectionTarget::Input] {
        let sel = TextSelection {
            target,
            anchor: (0, 0),
            cursor: (1, 0),
            dragging: false,
        };
        let text = "ae\u{301}bc".to_owned();
        let slice = match target {
            SelectionTarget::Transcript => extract_transcript_selection(&[text], &sel),
            SelectionTarget::Input => extract_editor_selection(
                &[EditorRow {
                    text,
                    has_newline: false,
                }],
                &sel,
            ),
        };
        assert_eq!(slice, "ae\u{301}");
    }
}

#[test]
fn working_frames_flush_atomically_and_only_show_cursor_in_editor() {
    use ratatui::{TerminalOptions, Viewport, layout::Rect};

    #[derive(Clone, Default)]
    struct RecordingWriter {
        writes: Arc<std::sync::Mutex<Vec<Vec<u8>>>>,
        flushes: Arc<std::sync::Mutex<usize>>,
    }

    impl io::Write for RecordingWriter {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.writes.lock().unwrap().push(buf.to_vec());
            Ok(buf.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            *self.flushes.lock().unwrap() += 1;
            Ok(())
        }
    }

    #[cfg(windows)]
    if !crossterm::ansi_support::supports_ansi() {
        return;
    }

    let mut app = AppState::new(
        ".".into(),
        ProviderKind::Codex,
        "test".into(),
        "gap: auto".into(),
    );
    app.busy = true;
    app.ui_state = AgentUiState::Working;
    app.set_input("中文".into());

    let recorded = RecordingWriter::default();
    let writer = FrameWriter::new(recorded.clone());
    let viewport = Viewport::Fixed(Rect::new(0, 0, 100, 28));
    let mut screen = Terminal::with_options(
        CrosstermBackend::new(writer.clone()),
        TerminalOptions {
            viewport: viewport.clone(),
        },
    )
    .unwrap();
    for tick in 0..hud::SPINNER_FRAMES.len() {
        app.spinner_tick = tick;
        draw_frame_with_sync(&mut screen, &writer, &mut app, true).unwrap();
    }
    app.overlay = Some(Overlay::Hotkeys);
    draw_frame_with_sync(&mut screen, &writer, &mut app, true).unwrap();

    let writes = recorded.writes.lock().unwrap().clone();
    let flushes = *recorded.flushes.lock().unwrap();
    drop(screen);
    let expected_frames = hud::SPINNER_FRAMES.len() + 1;
    assert_eq!(
        writes.len(),
        expected_frames,
        "expected one write per frame"
    );
    assert_eq!(flushes, expected_frames, "expected one flush per frame");

    let pos = format!("\x1b[{};{}H", app.input_rect.y + 1, app.input_rect.x + 5);
    for (i, spin) in hud::SPINNER_FRAMES.iter().enumerate() {
        let frame = std::str::from_utf8(&writes[i]).unwrap();
        assert!(frame.starts_with("\x1b[?2026h\x1b[?25l"));
        assert!(frame.contains("WORKING") || i > 0);
        assert!(frame.contains(spin));
        assert!(
            !frame.contains(&format!("\x1b[?25h{pos}")),
            "cursor shown before moving back to editor"
        );
        assert_eq!(frame.matches("\x1b[?25h").count(), 1);
        assert!(frame.ends_with(&format!("{pos}\x1b[?25h\x1b[?2026l")));
    }
    let overlay = std::str::from_utf8(&writes[hud::SPINNER_FRAMES.len()]).unwrap();
    assert!(overlay.starts_with("\x1b[?2026h\x1b[?25l"));
    assert!(overlay.ends_with("\x1b[?2026l"));
    assert!(!overlay.contains("\x1b[?25h"));

    // Non-sync mode must omit ?2026h/?2026l while keeping Hide -> MoveTo -> Show order.
    let mut app_ns = AppState::new(
        ".".into(),
        ProviderKind::Codex,
        "test".into(),
        "gap: auto".into(),
    );
    app_ns.busy = true;
    app_ns.ui_state = AgentUiState::Working;
    app_ns.set_input("中文".into());
    let recorded_ns = RecordingWriter::default();
    let writer_ns = FrameWriter::new(recorded_ns.clone());
    let mut screen_ns = Terminal::with_options(
        CrosstermBackend::new(writer_ns.clone()),
        TerminalOptions { viewport },
    )
    .unwrap();
    draw_frame_with_sync(&mut screen_ns, &writer_ns, &mut app_ns, false).unwrap();
    drop(screen_ns);
    let combined_ns: Vec<u8> = recorded_ns
        .writes
        .lock()
        .unwrap()
        .iter()
        .flatten()
        .copied()
        .collect();
    let output_ns = String::from_utf8(combined_ns).unwrap();
    assert!(!output_ns.contains("\x1b[?2026h"));
    assert!(!output_ns.contains("\x1b[?2026l"));
    let pos_ns = format!(
        "\x1b[{};{}H",
        app_ns.input_rect.y + 1,
        app_ns.input_rect.x + 5
    );
    assert!(output_ns.starts_with("\x1b[?25l"));
    assert!(!output_ns.contains(&format!("\x1b[?25h{pos_ns}")));
    assert!(output_ns.ends_with(&format!("{pos_ns}\x1b[?25h")));
}

#[test]
fn interrupted_tools_replace_progress_on_steer_but_keep_it_on_abort() {
    for (event, expected) in [
        (
            AgentEvent::Steered("next".into()),
            "Interrupted by immediate user message.",
        ),
        (
            AgentEvent::TurnDone {
                status: RunStatus::Failed,
            },
            "partial\nAborted.",
        ),
    ] {
        let mut app = AppState::new(
            PathBuf::new(),
            ProviderKind::Codex,
            "test".into(),
            "OFF".into(),
        );
        for id in ["previous", "first", "second"] {
            if id == "first" {
                app.blocks.push(UiBlock::User("current".into()));
            }
            app.apply_agent_event(AgentEvent::ToolCallStart {
                id: id.into(),
                name: "bash".into(),
                args_preview: String::new(),
                args: serde_json::json!({}),
            });
            app.apply_agent_event(AgentEvent::ToolProgress {
                id: id.into(),
                tail: "partial".into(),
            });
        }
        app.apply_agent_event(event);
        let mut checked = 0;
        for block in app.blocks {
            if let UiBlock::Tool {
                id,
                done,
                is_error,
                output,
                elapsed_ms,
                ..
            } = block
            {
                let current = id != "previous";
                assert_eq!(done, current);
                assert_eq!(is_error, current);
                assert_eq!(elapsed_ms.is_some(), current);
                assert_eq!(output, if current { expected } else { "partial" });
                checked += 1;
            }
        }
        assert_eq!(checked, 3);
    }
}

#[test]
fn model_picker_wraps_and_selects_only_filtered_matches() {
    let mut app = AppState::new(
        PathBuf::new(),
        ProviderKind::Codex,
        "test".into(),
        "OFF".into(),
    );
    app.model_list = 1;
    let models = ["alpha", "beta"].map(|id| ModelInfo {
        id: id.into(),
        name: id.into(),
        provider: ProviderKind::Codex,
        context_window: 1,
        max_output_tokens: 1,
        supports_reasoning: false,
    });
    app.show_models(1, models.into(), ModelPickerTarget::Main);
    let mut key = |code| handle_key(&mut app, KeyEvent::new(code, KeyModifiers::NONE));
    key(KeyCode::Up);
    assert!(
        matches!(key(KeyCode::Enter), Some(KeyAction::SelectModel { model, .. }) if model.id == "beta")
    );
    key(KeyCode::Down);
    assert!(
        matches!(key(KeyCode::Enter), Some(KeyAction::SelectModel { model, .. }) if model.id == "alpha")
    );
    key(KeyCode::Char('b'));
    key(KeyCode::Char('z'));
    key(KeyCode::Down);
    assert!(key(KeyCode::Enter).is_none());
    key(KeyCode::Backspace);
    assert!(
        matches!(key(KeyCode::Enter), Some(KeyAction::SelectModel { model, .. }) if model.id == "beta")
    );
}

#[test]
fn subagent_model_picker_cycles_roles_and_supports_save_and_clear() {
    let mut app = AppState::new(
        PathBuf::new(),
        ProviderKind::Codex,
        "parent-m".into(),
        "OFF".into(),
    );
    app.model_list = 1;
    let models = ["mini", "worker-m", "spark"].map(|id| ModelInfo {
        id: id.into(),
        name: id.into(),
        provider: ProviderKind::Codex,
        context_window: 128_000,
        max_output_tokens: 16_000,
        supports_reasoning: false,
    });
    app.show_models(1, models.into(), ModelPickerTarget::Subagent);

    // Tab cycles Subagent -> Worker -> Fast -> Subagent.
    assert!(handle_key(&mut app, KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE)).is_none());
    assert!(matches!(
        app.overlay,
        Some(Overlay::ModelPicker {
            target: ModelPickerTarget::Worker,
            ..
        })
    ));
    // Ctrl+S persists selected model for Worker.
    assert!(matches!(
        handle_key(
            &mut app,
            KeyEvent::new(KeyCode::Char('s'), KeyModifiers::CONTROL)
        ),
        Some(KeyAction::SelectModel {
            model,
            target: ModelPickerTarget::Worker,
            persist: true
        }) if model.id == "mini"
    ));
    // Tab advances to Fast (Explore), Ctrl+R emits ClearSubagentModel(Fast).
    handle_key(&mut app, KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE));
    assert!(matches!(
        handle_key(
            &mut app,
            KeyEvent::new(KeyCode::Char('r'), KeyModifiers::CONTROL)
        ),
        Some(KeyAction::ClearSubagentModel(ModelPickerTarget::Fast))
    ));
    // BackTab returns to Worker.
    handle_key(
        &mut app,
        KeyEvent::new(KeyCode::BackTab, KeyModifiers::SHIFT),
    );
    assert!(matches!(
        app.overlay,
        Some(Overlay::ModelPicker {
            target: ModelPickerTarget::Worker,
            ..
        })
    ));
}

#[test]
fn account_picker_filters_selects_and_removes() {
    use crate::provider::auth_store::AccountSummary;

    let mut app = AppState::new(
        PathBuf::new(),
        ProviderKind::Codex,
        "gpt-6.2-sol".into(),
        "OFF".into(),
    );
    app.overlay = Some(Overlay::AccountPicker {
        accounts: vec![
            AccountSummary {
                provider_key: "openai-codex".into(),
                name: "work".into(),
                active: true,
                email: Some("alice@work.com".into()),
                account_id: Some("acct_1".into()),
                plan_type: Some("team".into()),
                expires: 0,
            },
            AccountSummary {
                provider_key: "openai-codex".into(),
                name: "personal".into(),
                active: false,
                email: Some("alice@home.com".into()),
                account_id: Some("acct_2".into()),
                plan_type: Some("plus".into()),
                expires: 0,
            },
        ],
        selected: 0,
        filter: String::new(),
    });
    // Down selects second account, Enter returns SelectAccount("personal").
    handle_key(&mut app, KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
    assert!(matches!(
        handle_key(&mut app, KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
        Some(KeyAction::SelectAccount(name)) if name == "personal"
    ));
    // Filter by plan type "team" narrows to "work", Ctrl+X returns RemoveAccount("work").
    for ch in "team".chars() {
        handle_key(
            &mut app,
            KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE),
        );
    }
    assert!(matches!(
        handle_key(
            &mut app,
            KeyEvent::new(KeyCode::Char('x'), KeyModifiers::CONTROL)
        ),
        Some(KeyAction::RemoveAccount(name)) if name == "work"
    ));
}

#[test]
fn transcript_copy_rejoins_soft_wrapped_paths_and_preserves_hard_breaks() {
    use ratatui::backend::TestBackend;

    let long_path = "/home/user/.gap-harness/sessions/v2-0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef/00000000-0000-7000-8000-000000000001.jsonl";
    let spaced_path =
        "/home/user/projects/gap-harness for windows/very long directory name/file name.txt";

    let mut app = AppState::new(
        PathBuf::new(),
        ProviderKind::Codex,
        "test".into(),
        "OFF".into(),
    );
    app.blocks.push(UiBlock::User(format!(
        "{long_path}\nsecond line with {spaced_path}"
    )));
    app.blocks.push(UiBlock::Assistant {
        text: format!("Check this path:\n\n- {long_path}\n\n```\n{long_path}\n```"),
        thinking: String::new(),
    });
    app.blocks.push(UiBlock::Tool {
        id: "t1".into(),
        name: "bash".into(),
        args: serde_json::json!({"command": "echo path"}),
        output: long_path.into(),
        done: true,
        is_error: false,
        started_at: None,
        elapsed_ms: Some(12),
    });
    app.show_tool_details = true;
    app.blocks.push(UiBlock::System(long_path.into()));

    let mut terminal = Terminal::new(TestBackend::new(60, 40)).unwrap();
    terminal.draw(|f| render::draw(f, &mut app)).unwrap();

    assert_eq!(
        app.transcript_visual_lines.len(),
        app.transcript.row_wraps.len()
    );

    // Select the entire transcript and verify every occurrence of long_path and spaced_path
    // survived soft-wrapping intact with zero injected newlines and zero dropped spaces.
    let sel = TextSelection {
        target: SelectionTarget::Transcript,
        anchor: (0, 0),
        cursor: (u16::MAX, app.transcript_visual_lines.len() - 1),
        dragging: false,
    };
    let copied = extract_transcript_selection_with_wraps(
        &app.transcript_visual_lines,
        &app.transcript.row_wraps,
        &sel,
    );

    // User block + Assistant bullet + Assistant fenced code + expanded Tool output + System block = 5
    assert_eq!(
        copied.matches(long_path).count(),
        5,
        "expected 5 intact occurrences of long_path in copied transcript, got:\n{copied}"
    );
    assert!(
        copied.contains(&format!("{long_path}\nsecond line with {spaced_path}")),
        "expected hard newline preserved and spaced path intact, got:\n{copied}"
    );
    assert!(
        copied.contains(&format!("• {long_path}")),
        "expected bullet hanging indent stripped cleanly on soft wrap, got:\n{copied}"
    );
}

#[test]
fn transcript_copy_preserves_space_at_soft_wrap_boundary() {
    let lines = vec!["  alpha beta ".into(), "  gamma".into()];
    let wraps = vec![
        RowWrap {
            break_after: LineBreak::SoftDirect,
            cont_indent: 0,
        },
        RowWrap {
            break_after: LineBreak::Hard,
            cont_indent: 2,
        },
    ];
    let sel = TextSelection {
        target: SelectionTarget::Transcript,
        anchor: (2, 0),
        cursor: (20, 1),
        dragging: false,
    };
    assert_eq!(
        extract_transcript_selection_with_wraps(&lines, &wraps, &sel),
        "alpha beta gamma"
    );

    let space_wraps = vec![
        RowWrap {
            break_after: LineBreak::SoftSpace,
            cont_indent: 0,
        },
        RowWrap {
            break_after: LineBreak::Hard,
            cont_indent: 2,
        },
    ];
    let lines_no_trailing = vec!["  alpha beta".into(), "  gamma".into()];
    assert_eq!(
        extract_transcript_selection_with_wraps(&lines_no_trailing, &space_wraps, &sel),
        "alpha beta gamma"
    );
}

#[test]
fn input_selection_copy_expands_folded_paste_markers() {
    use ratatui::backend::TestBackend;

    let mut app = AppState::new(
        PathBuf::new(),
        ProviderKind::Codex,
        "test".into(),
        "OFF".into(),
    );
    let body: String = (1..=12).map(|i| format!("line-{i:02}\n")).collect();
    app.insert_text("prefix ");
    app.paste(&body);
    app.insert_text(" suffix");
    assert!(!app.pastes.is_empty(), "expected large paste to fold");

    let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
    terminal.draw(|f| render::draw(f, &mut app)).unwrap();

    let sel = TextSelection {
        target: SelectionTarget::Input,
        anchor: (0, 0),
        cursor: (u16::MAX, app.input_rows.len().saturating_sub(1)),
        dragging: false,
    };
    let copied =
        AppState::expand_pastes_ref(extract_editor_selection(&app.input_rows, &sel), &app.pastes);
    assert_eq!(copied, format!("prefix {body} suffix"));
}
