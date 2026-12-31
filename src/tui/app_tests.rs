use super::*;

fn test_app() -> AppState {
    AppState::new(
        PathBuf::from("/tmp"),
        ProviderKind::CodeBuddy,
        "auto".into(),
        "gap: auto".into(),
    )
}

#[test]
fn slash_root_lists_compact_and_compact_model() {
    let mut app = test_app();
    app.set_input("/".into());
    let items = app.slash_completions();
    assert!(items.iter().any(|i| i.label == "/compact"));
    assert!(items.iter().any(|i| i.label == "/compact-model"));
    assert!(!items.iter().any(|i| i.label == "/exit"));
    assert_eq!(items.len(), SLASH_COMMANDS.len() - 1);
    assert!(items.iter().all(|i| i.category.is_some()));

    // Typing /ex still matches the /exit alias.
    app.set_input("/ex".into());
    let ex_items = app.slash_completions();
    assert_eq!(ex_items.len(), 1);
    assert_eq!(ex_items[0].label, "/exit");
}

#[test]
fn slash_prefix_filters_compact_commands() {
    let mut app = test_app();
    app.set_input("/com".into());
    let items = app.slash_completions();
    let labels: Vec<&str> = items.iter().map(|i| i.label.as_str()).collect();
    assert_eq!(labels, vec!["/compact", "/compact-model"]);
}

#[test]
fn slash_subcommand_completion_works() {
    let mut app = test_app();
    app.set_input("/compact-model ".into());
    let items = app.slash_completions();
    let labels: Vec<&str> = items.iter().map(|i| i.label.as_str()).collect();
    assert_eq!(labels, vec!["status", "clear"]);
    assert!(items.iter().all(|i| i.is_argument));

    app.set_input("/provider co".into());
    let items = app.slash_completions();
    let labels: Vec<&str> = items.iter().map(|i| i.label.as_str()).collect();
    assert_eq!(labels, vec!["codebuddy", "codex"]);
}

#[test]
fn freeform_args_and_dismiss_hide_popup() {
    let mut app = test_app();
    app.set_input("/gap implement full kv store".into());
    assert!(app.slash_completions().is_empty());

    app.set_input("/com".into());
    assert!(!app.slash_completions().is_empty());
    app.slash_dismissed = true;
    assert!(app.slash_completions().is_empty());
    app.insert_char('p');
    assert!(!app.slash_completions().is_empty());
}

#[test]
fn input_history_navigates_and_restores_draft() {
    let mut app = test_app();
    app.record_history("first msg");
    app.record_history("second msg");
    app.set_input("work in progress".into());

    app.history_prev();
    assert_eq!(app.input, "second msg");
    app.history_prev();
    assert_eq!(app.input, "first msg");
    app.history_next();
    assert_eq!(app.input, "second msg");
    app.history_next();
    assert_eq!(app.input, "work in progress");
    assert!(app.history_index.is_none());
}

#[test]
fn follow_up_queue_pops_for_edit_without_losing_input() {
    let mut app = test_app();
    app.follow_up_queue.push_back("first queued".into());
    app.follow_up_queue.push_back("second queued".into());
    app.set_input("draft".into());

    assert!(app.pop_queued_for_edit());
    assert_eq!(app.input, "second queued\ndraft");
    assert_eq!(app.follow_up_queue.len(), 1);
}

#[test]
fn transcript_selection_extracts_ascii_cjk_and_multiline_alignment() {
    let lines = vec!["hi 中文".to_string(), "line2".to_string()];
    let sel = TextSelection {
        target: SelectionTarget::Transcript,
        anchor: (0, 0),
        cursor: (4, 1),
        dragging: false,
    };
    assert_eq!(extract_transcript_selection(&lines, &sel), "hi 中文\nline2");

    // Reverse drag yields identical text
    let rev = TextSelection {
        target: SelectionTarget::Transcript,
        anchor: (4, 1),
        cursor: (0, 0),
        dragging: false,
    };
    assert_eq!(extract_transcript_selection(&lines, &rev), "hi 中文\nline2");

    // Wrapped list alignment (no scrollbar, strips shared hanging indent up to sx)
    let list_lines = vec![
        "  1. Alpha".to_string(),
        "     Beta".to_string(),
        "     Gamma".to_string(),
    ];
    let list_sel = TextSelection {
        target: SelectionTarget::Transcript,
        anchor: (5, 0),
        cursor: (9, 2),
        dragging: false,
    };
    assert_eq!(
        extract_transcript_selection(&list_lines, &list_sel),
        "Alpha\nBeta\nGamma"
    );
}

#[test]
fn editor_selection_joins_soft_wraps_and_preserves_newlines_tabs_and_cjk() {
    let rows = vec![
        EditorRow {
            text: "hi\t中".into(),
            has_newline: false,
        },
        EditorRow {
            text: "文ab".into(),
            has_newline: true,
        },
        EditorRow {
            text: "".into(),
            has_newline: true,
        },
        EditorRow {
            text: "last".into(),
            has_newline: false,
        },
    ];
    // Across soft wrap: no fake newline, tab stays '\t', CJK unsplit.
    let soft = TextSelection {
        target: SelectionTarget::Input,
        anchor: (0, 0),
        cursor: (1, 1),
        dragging: false,
    };
    assert_eq!(extract_editor_selection(&rows, &soft), "hi\t中文");

    // Reverse drag across hard newline and blank line.
    let multi = TextSelection {
        target: SelectionTarget::Input,
        anchor: (3, 3),
        cursor: (0, 1),
        dragging: false,
    };
    assert_eq!(extract_editor_selection(&rows, &multi), "文ab\n\nlast");
}

#[test]
fn drag_past_bottom_edge_auto_scrolls_and_extends_offscreen_selection() {
    let mut app = test_app();
    app.transcript_rect = ratatui::layout::Rect::new(0, 2, 40, 5);
    app.transcript_visual_lines = (0..20).map(|i| format!("  line {i:02}")).collect();
    app.max_scroll = 15;
    app.scroll = 0;
    app.auto_scroll = false;

    // Start dragging at "line 01" (col 2, screen row 3 -> doc line 1)
    let start = app.screen_to_doc(2, 3).unwrap();
    assert_eq!(start, (2, 1));
    app.selection = Some(TextSelection {
        target: SelectionTarget::Transcript,
        anchor: start,
        cursor: start,
        dragging: true,
    });

    // Drag below bottom edge (row 8 >= bottom 7) twice -> scrolls down and extends beyond initial screen
    app.update_drag_selection(20, 8, 2);
    app.update_drag_selection(20, 8, 2);
    assert_eq!(app.scroll, 4);
    let sel = app.selection.unwrap();
    assert_eq!(sel.anchor, (2, 1));
    assert_eq!(sel.cursor, (39, 8)); // 4 + (5 - 1) = 8

    let copied = extract_transcript_selection(&app.transcript_visual_lines, &sel);
    let expected = (1..=8)
        .map(|i| format!("line {i:02}"))
        .collect::<Vec<_>>()
        .join("\n");
    assert_eq!(copied, expected);
}

#[test]
fn late_models_join_the_picker_without_moving_the_cursor() {
    let mut app = test_app();
    let model = |provider, id: &str| ModelInfo {
        id: id.into(),
        name: id.into(),
        provider,
        context_window: 1,
        max_output_tokens: 1,
        supports_reasoning: false,
    };
    let (own, late) = (
        model(ProviderKind::Custom, "a/x"),
        model(ProviderKind::CodeBuddy, "auto"),
    );
    let cursor = |app: &AppState| match &app.overlay {
        Some(Overlay::ModelPicker {
            models,
            selected,
            filter,
            ..
        }) => Some(filter_models(models, filter)[*selected].id.clone()),
        _ => None,
    };
    app.model_list = 2;
    app.show_models(1, vec![own.clone()], ModelPickerTarget::Main);
    assert_eq!(
        cursor(&app),
        None,
        "answers to an earlier request are ignored"
    );
    app.show_models(2, vec![own.clone()], ModelPickerTarget::Main);
    assert!(app.models_pending);
    // Enter pressed right now must still choose what is highlighted.
    app.show_models(2, vec![late.clone(), own.clone()], ModelPickerTarget::Main);
    assert_eq!(cursor(&app).as_deref(), Some("a/x"));
    app.overlay = None;
    app.show_models(2, vec![late, own], ModelPickerTarget::Main);
    assert_eq!(cursor(&app), None, "a closed picker stays closed");
}
