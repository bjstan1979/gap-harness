use super::recovery::ROLLED_BACK;
use super::*;
use crate::agent::session::SessionStore;
use crate::provider::types::{ChatMessage, ToolCall};
use std::fs;

fn test_runtime(dir: &std::path::Path) -> AgentRuntime {
    let ws = dir.join("ws");
    fs::create_dir_all(&ws).unwrap();
    let session = SessionStore::open_at(dir.join("session.jsonl")).unwrap();
    AgentRuntime::assemble_isolated(ws, "test-model".into(), session).unwrap()
}

#[test]
fn torn_steer_never_promotes_partial_output_to_a_final_answer() {
    let dir = tempfile::tempdir().unwrap();
    let mut rt = test_runtime(dir.path());
    let (tx, _rx) = mpsc::unbounded_channel();
    rt.record_run(ProviderKind::Codex, RunStatus::Running)
        .unwrap();
    rt.begin_user_request("original".into(), &tx, false)
        .unwrap();
    rt.begin_steered_request(
        "new instruction".into(),
        &tx,
        StepOutput {
            text: "partial answer".into(),
            ..Default::default()
        },
    )
    .unwrap();
    let path = rt.session.path.clone();
    drop(rt);
    let log = fs::read_to_string(&path).unwrap();
    let boundary = log.trim_end().rfind('\n').unwrap() + 1;
    assert!(log[..boundary].contains("partial answer"));
    for (contents, expected) in [
        (&log[..boundary], "original"),
        (log.as_str(), "new instruction"),
    ] {
        fs::write(&path, contents).unwrap();
        let mut restored = test_runtime(dir.path());
        assert!(
            matches!(restored.recovery_prompt(ProviderKind::Codex).unwrap(),Recovery::Continue(prompt) if prompt==expected)
        );
    }
}

#[test]
fn shared_slash_commands_stay_consistent() {
    let dir = tempfile::tempdir().unwrap();
    let mut rt = test_runtime(dir.path());

    let status = rt.handle_gap_command("");
    assert!(status.contains("goal: none"));

    let set = rt.handle_gap_command("Keep all unit tests green");
    assert!(set.contains("updated"));
    assert!(
        rt.handle_gap_command("status")
            .contains("Keep all unit tests green")
    );

    let cleared = rt.handle_gap_command("clear");
    assert!(cleared.contains("Cleared"));
    assert!(rt.goal.is_none());

    let undo_list = rt.handle_undo_command("list");
    assert!(undo_list.contains("No file edits recorded"));
}

#[test]
fn undo_command_handles_empty_and_missing_target() {
    let dir = tempfile::tempdir().unwrap();
    let mut rt = test_runtime(dir.path());
    assert!(rt.handle_undo_command("list").contains("No file edits"));
    let msg = rt.handle_undo_command("does-not-exist.txt");
    assert!(msg.contains("Undo failed"));
}

#[test]
fn dangling_tool_calls_and_recovery_detect_already_answered_and_mismatch() {
    let dir = tempfile::tempdir().unwrap();
    let mut rt = test_runtime(dir.path());

    rt.record_run(ProviderKind::Codex, RunStatus::Running)
        .unwrap();
    rt.session
        .append(SessionPayload::Message {
            message: ChatMessage::user("hello"),
        })
        .unwrap();
    rt.session
        .append(SessionPayload::Message {
            message: ChatMessage::Assistant {
                content: "done".into(),
                thinking: String::new(),
                tool_calls: Vec::new(),
                anthropic: None,
                responses: None,
            },
        })
        .unwrap();

    assert!(rt.recovery_prompt(ProviderKind::CodeBuddy).is_err());
    match rt.recovery_prompt(ProviderKind::Codex).unwrap() {
        Recovery::AlreadyAnswered(text, _) => assert_eq!(text, "done"),
        _ => panic!("expected AlreadyAnswered"),
    }

    // Dangling tool call gets settled with OUTCOME_UNKNOWN.
    let mut rt2 = test_runtime(&dir.path().join("r2"));
    rt2.session
        .append(SessionPayload::Message {
            message: ChatMessage::Assistant {
                content: String::new(),
                thinking: String::new(),
                tool_calls: vec![ToolCall {
                    id: "tc-1".into(),
                    name: "bash".into(),
                    arguments: "{}".into(),
                }],
                anthropic: None,
                responses: None,
            },
        })
        .unwrap();
    assert_eq!(dangling_tool_calls(&rt2.session).len(), 1);
    settle_interrupted_calls(&mut rt2.session, OUTCOME_UNKNOWN).unwrap();
    assert!(dangling_tool_calls(&rt2.session).is_empty());
}

#[test]
fn recovery_tracks_pending_workers_across_turns_but_not_after_a_restart() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let mut rt = test_runtime(dir.path());
    let (tx, _rx) = mpsc::unbounded_channel();
    let provider = ProviderKind::Codex;
    rt.begin_user_request("first".into(), &tx, false)?;
    rt.record_run(provider, RunStatus::Running)?;
    let _worker =
        rt.channels
            .register_worker("id".into(), "name".into(), "explore".into(), "model".into());
    let mut snapshot = Vec::new();
    rt.snapshot_worker_collection(&mut snapshot, false);
    rt.session.append_all(snapshot)?;
    rt.record_run(provider, RunStatus::BudgetExhausted)?;

    rt.begin_user_request("next turn with inherited work".into(), &tx, false)?;
    rt.record_run(provider, RunStatus::Running)?;
    let answer = ChatMessage::Assistant {
        content: "answer".into(),
        thinking: String::new(),
        tool_calls: Vec::new(),
        anthropic: None,
        responses: None,
    };
    rt.session.append(SessionPayload::Message {
        message: answer.clone(),
    })?;
    drop(rt);

    let mut rt = test_runtime(dir.path());
    assert!(matches!(
        rt.recovery_prompt(provider)?,
        Recovery::Uncertain(_)
    ));
    // An explicit new turn after restart has no in-memory workers. The old
    // snapshot must not taint a genuinely final answer in that new turn.
    let before = rt.session.entries.len();
    let request = "independent request";
    rt.begin_user_request(request.into(), &tx, false)?;
    let new_entries = &rt.session.entries[before..];
    assert_eq!(new_entries.len(), 2);
    assert!(matches!(
        new_entries[0].payload,
        SessionPayload::AsyncWorkers { pending: false }
    ));
    assert!(matches!(
        &new_entries[1].payload,
        SessionPayload::Message { message: ChatMessage::User { content, .. } }
            if content == request
    ));
    rt.record_run(provider, RunStatus::Running)?;
    rt.session
        .append(SessionPayload::Message { message: answer })?;
    drop(rt);
    let mut rt = test_runtime(dir.path());
    assert!(matches!(
        rt.recovery_prompt(provider)?,
        Recovery::AlreadyAnswered(_, RunStatus::Completed)
    ));
    Ok(())
}

#[test]
fn recovery_ignores_worker_snapshots_before_terminal_runs() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let mut rt = test_runtime(dir.path());
    let (tx, _rx) = mpsc::unbounded_channel();
    let provider = ProviderKind::Codex;
    rt.session
        .append(SessionPayload::AsyncWorkers { pending: true })?;
    rt.record_run(provider, RunStatus::BudgetExhausted)?;

    for request in ["plain request", "next plain request"] {
        let before = rt.session.entries.len();
        rt.begin_user_request(request.into(), &tx, false)?;
        let new_entries = &rt.session.entries[before..];
        assert_eq!(new_entries.len(), 1);
        assert!(matches!(
            &new_entries[0].payload,
            SessionPayload::Message { message: ChatMessage::User { content, .. } }
                if content == request
        ));
        rt.record_run(provider, RunStatus::Running)?;
        rt.record_run(provider, RunStatus::Completed)?;
    }
    Ok(())
}

#[test]
fn next_attempt_bounds_overflow_and_rejected_retries() {
    let mut turn = Turn::new("task".into());
    let overflow = anyhow::anyhow!("context_length_exceeded");
    for expected in 1..=MAX_REDUCTION_LEVEL {
        assert!(next_attempt(&overflow, &mut turn).is_some());
        assert_eq!(turn.reduction_level, expected);
    }
    // Overflow beyond MAX_REDUCTION_LEVEL is fatal.
    assert!(next_attempt(&overflow, &mut turn).is_none());

    let mut turn2 = Turn::new("task".into());
    let rejected = crate::provider::rejected_for_test("bad tool args");
    let limit = crate::provider::correction_limit();
    if limit > 0 {
        assert!(next_attempt(&rejected, &mut turn2).is_some());
    }
    turn2.corrections = limit;
    assert!(next_attempt(&rejected, &mut turn2).is_none());

    let mut turn3 = Turn::new("task".into());
    let empty = crate::provider::empty_response_for_test();
    if limit > 0 {
        let note = next_attempt(&empty, &mut turn3).unwrap();
        assert!(note.contains("Empty model response"), "{note}");
        assert_eq!(turn3.corrections, 1);
        assert!(turn3.correction.is_some());
    }
    // Never loop more than one correction for empty responses.
    assert!(next_attempt(&empty, &mut turn3).is_none());
}

#[test]
fn messages_since_last_compaction_excludes_retained_tail() {
    let dir = tempfile::tempdir().unwrap();
    let mut rt = test_runtime(dir.path());
    assert_eq!(rt.session.messages_since_last_compaction(), None);

    rt.session
        .append(SessionPayload::Compaction {
            summary: "## Key Decisions\n- keep stdlib".into(),
            kept_from_index: 0,
            source_map: String::new(),
        })
        .unwrap();
    assert_eq!(rt.session.messages_since_last_compaction(), Some(0));

    for i in 0..7 {
        rt.session
            .append(SessionPayload::Message {
                message: ChatMessage::user(format!("msg {i}")),
            })
            .unwrap();
    }
    assert_eq!(rt.session.messages_since_last_compaction(), Some(7));
}

#[test]
fn a_request_counts_as_present_only_when_it_stands_on_its_own() {
    assert!(carries_request("go on", "go on"));
    assert!(carries_request("[header]\ngo on\nmore", "go on"));
    assert!(carries_request("note\nOriginal request: go on", "go on"));
    assert!(!carries_request(
        "[Compacted Session Summary]\n- decided to go on with sqlite",
        "go on"
    ));
    assert!(!carries_request("继续优化解析器", "继续"));
}

#[test]
fn delegation_preserves_long_unicode_requests_and_steering() {
    let mut turn = Turn::new("Now use --batch".into());
    turn.earlier
        .push(format!("Original: {}", "例".repeat(30_000)));
    let text = turn.delegation_request();
    assert!(text.starts_with("Original: ") && text.ends_with("Now use --batch"));
    assert!(text.contains(&"例".repeat(30_000)));
}

#[test]
fn an_interjection_keeps_the_task_and_what_was_done_for_it() {
    let dir = tempfile::tempdir().unwrap();
    let mut rt = test_runtime(dir.path());
    let (tx, _rx) = mpsc::unbounded_channel();
    let status = |rt: &mut AgentRuntime, s| rt.record_run(ProviderKind::Codex, s).unwrap();
    rt.begin_user_request("finished work".into(), &tx, false)
        .unwrap();
    status(&mut rt, RunStatus::Completed);

    let turn = rt
        .begin_user_request("port the parser".into(), &tx, false)
        .unwrap();
    assert!(turn.earlier.is_empty());
    status(&mut rt, RunStatus::Running);
    let args = serde_json::json!({"path": "parser.rs"});
    let cwd = rt.cwd.clone();
    rt.gate
        .on_tool_result("edit", &args, false, "ok", &cwd, None);
    let turn = rt
        .begin_user_request("keep the old API".into(), &tx, true)
        .unwrap();
    assert_eq!(turn.earlier, ["port the parser"]);
    assert_eq!(
        turn.delegation_request(),
        "port the parser\n\n[Later user instruction]\nkeep the old API"
    );
    assert_eq!(rt.gate.tracker.modified_paths(), ["parser.rs"]);

    // The task and the newest additions survive a long string of remarks.
    for i in 0..9 {
        rt.begin_user_request(format!("remark {i}"), &tx, true)
            .unwrap();
    }
    let last = rt.session.entries.len() - 1;
    let earlier = rt.earlier_requests(last);
    assert_eq!(earlier.first().unwrap(), "port the parser");
    assert_eq!(earlier.last().unwrap(), "remark 7");
    assert_eq!(earlier.len(), 10);
    assert_eq!(earlier[1], "keep the old API");

    // An unrelated request starts clean.
    status(&mut rt, RunStatus::Completed);
    let turn = rt
        .begin_user_request("something else".into(), &tx, false)
        .unwrap();
    assert!(turn.earlier.is_empty());
    assert!(rt.gate.tracker.modified_paths().is_empty());
}

#[test]
fn record_run_persists_bounded_error_and_omits_when_none() {
    let dir = tempfile::tempdir().unwrap();
    let mut rt = test_runtime(dir.path());

    rt.record_run_with_error(
        ProviderKind::CodeBuddy,
        RunStatus::Interrupted,
        Some("stream read timed out after 100s".into()),
    )
    .unwrap();
    rt.record_run_with_error(
        ProviderKind::CodeBuddy,
        RunStatus::Failed,
        Some("x".repeat(2_500)),
    )
    .unwrap();
    rt.record_run(ProviderKind::CodeBuddy, RunStatus::Completed)
        .unwrap();

    let raw = std::fs::read_to_string(&rt.session.path).unwrap();
    let lines: Vec<serde_json::Value> = raw
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(lines[0]["status"], "interrupted");
    assert_eq!(lines[0]["error"], "stream read timed out after 100s");
    assert_eq!(lines[1]["status"], "failed");
    let trunc = lines[1]["error"].as_str().unwrap();
    assert!(trunc.ends_with('…'));
    assert_eq!(trunc.chars().count(), 2_001);
    assert_eq!(lines[2]["status"], "completed");
    assert!(lines[2].get("error").is_none());

    // Old run records without `error` remain deserializable.
    let legacy: SessionPayload = serde_json::from_value(serde_json::json!({
        "type": "run",
        "status": "interrupted",
        "provider": "codebuddy",
        "model": "hy4flash-free"
    }))
    .unwrap();
    assert!(matches!(
        legacy,
        SessionPayload::Run {
            status: RunStatus::Interrupted,
            error: None,
            telemetry: None,
            ..
        }
    ));

    let with_telemetry = SessionPayload::Run {
        line_stamps: Vec::new(),
        turn_id: Some("t-1".into()),
        status: RunStatus::Completed,
        provider: crate::provider::types::ProviderKind::Codex,
        model: "gpt-6.2-sol".into(),
        error: None,
        telemetry: Some(serde_json::json!({
            "wall_s": 12.34,
            "total_requests": 3,
            "aggregate_tps": 95.2
        })),
    };
    let encoded = serde_json::to_value(&with_telemetry).unwrap();
    assert_eq!(encoded["telemetry"]["total_requests"], 3);
    let decoded: SessionPayload = serde_json::from_value(encoded).unwrap();
    assert!(matches!(
        decoded,
        SessionPayload::Run {
            telemetry: Some(_),
            ..
        }
    ));
}

#[test]
fn recovery_after_self_rollback_keeps_current_turn_and_earlier_interjections() {
    let dir = tempfile::tempdir().unwrap();
    let mut rt = test_runtime(dir.path());

    // Case A: First turn rolls back to "last" (leaving only the rollback note + Running marker).
    rt.session
        .append(SessionPayload::Message {
            message: ChatMessage::user(format!(
                "{ROLLED_BACK}You just rolled back...{ORIGINAL_REQUEST}Build parser"
            )),
        })
        .unwrap();
    rt.record_run(ProviderKind::Codex, RunStatus::Running)
        .unwrap();
    match rt.recovery_prompt(ProviderKind::Codex).unwrap() {
        Recovery::Continue(req) => assert_eq!(req, "Build parser"),
        _ => panic!("expected Continue"),
    }

    // Case B: Turn 1 finished, Turn 2 (with interjection) rolled back past its start and crashed.
    let mut rt2 = test_runtime(&dir.path().join("r2"));
    let (tx, _rx) = mpsc::unbounded_channel();
    rt2.begin_user_request("Old completed task".into(), &tx, false)
        .unwrap();
    rt2.record_run(ProviderKind::Codex, RunStatus::Completed)
        .unwrap();
    rt2.session
        .append(SessionPayload::Message {
            message: ChatMessage::user(format!(
                "{ROLLED_BACK}You just rolled back...{ORIGINAL_REQUEST}Refactor engine{ORIGINAL_REQUEST}Keep public API"
            )),
        })
        .unwrap();
    rt2.record_run(ProviderKind::Codex, RunStatus::Interrupted)
        .unwrap();
    match rt2.recovery_prompt(ProviderKind::Codex).unwrap() {
        Recovery::Continue(req) => assert_eq!(req, "Keep public API"),
        _ => panic!("expected Continue"),
    }
    let idx = rt2.resume_entry.unwrap();
    assert_eq!(rt2.earlier_requests(idx), vec!["Refactor engine"]);
}

#[test]
fn file_undo_command_restores_previous_version_without_touching_session() {
    let dir = tempfile::tempdir().unwrap();
    let mut rt = test_runtime(dir.path());
    let file = rt.cwd.join("calc.txt");
    std::fs::write(&file, "v0\n").unwrap();

    rt.undo
        .lock()
        .unwrap()
        .write_and_record(&file, b"try1\n", None, "write")
        .unwrap();
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "try1\n");

    let listed = rt.handle_undo_command("list");
    assert!(listed.contains("calc.txt"), "{listed}");

    let undone = rt.handle_undo_command("");
    assert!(undone.contains("restored"), "{undone}");
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "v0\n");
}

#[test]
fn looks_like_raw_tool_call_detects_markup_without_false_positives() {
    assert!(looks_like_raw_tool_call(
        "<tool_calls:6124c78e><tool_call:6124c78e>bash"
    ));
    assert!(looks_like_raw_tool_call(
        "\n  <tool_call:abc>read</tool_call:abc>"
    ));
    assert!(looks_like_raw_tool_call(
        "<|tool_calls_section_begin|><|tool_call_begin|>bash"
    ));
    assert!(!looks_like_raw_tool_call(
        "Summary: fixed the parser. Mentioning `<tool_calls:123>` inline is normal prose."
    ));
    assert!(!looks_like_raw_tool_call("All tests passed."));
}

#[test]
fn resume_request_ignores_errors_from_earlier_turns() {
    let dir = tempfile::tempdir().unwrap();
    let mut rt = test_runtime(dir.path());
    rt.session
        .append(SessionPayload::Message {
            message: ChatMessage::user("turn 1"),
        })
        .unwrap();
    rt.record_run_with_error(
        ProviderKind::Codex,
        RunStatus::Failed,
        Some("ANCIENT_ERROR".into()),
    )
    .unwrap();
    rt.session
        .append(SessionPayload::Message {
            message: ChatMessage::user("turn 2"),
        })
        .unwrap();
    rt.record_run(ProviderKind::Codex, RunStatus::Completed)
        .unwrap();
    rt.session
        .append(SessionPayload::Message {
            message: ChatMessage::user("turn 3"),
        })
        .unwrap();
    let idx = rt.session.entries.len() - 1;
    rt.record_run(ProviderKind::Codex, RunStatus::Running)
        .unwrap();

    let notice = rt.resume_request(idx);
    assert!(!notice.contains("ANCIENT_ERROR"), "{notice}");

    rt.record_run_with_error(
        ProviderKind::Codex,
        RunStatus::Interrupted,
        Some("CURRENT_OUTAGE".into()),
    )
    .unwrap();
    let notice = rt.resume_request(idx);
    assert!(notice.contains("CURRENT_OUTAGE"), "{notice}");
}

#[test]
fn child_prompt_is_frozen_at_construction_for_both_modes() {
    for mode in [SubagentMode::Explore, SubagentMode::Worker] {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path().join("child");
        fs::create_dir(&cwd).unwrap();
        fs::write(cwd.join("initial.txt"), "").unwrap();
        let rt = AgentRuntime::new_subagent(
            cwd.clone(),
            "test".into(),
            SessionStore::open_at(dir.path().join("child.jsonl")).unwrap(),
            mode,
            1,
            String::new(),
            5,
        )
        .unwrap();
        fs::remove_file(cwd.join("initial.txt")).unwrap();
        let prompt = rt.system_prompt();
        assert!(prompt.contains("initial.txt"));
        fs::write(cwd.join("later.txt"), "").unwrap();
        assert_eq!(rt.system_prompt(), prompt);
    }
}

#[test]
fn root_system_prompt_matches_active_edit_wire_format() {
    let dir = tempfile::tempdir().unwrap();
    let rt = test_runtime(dir.path());
    let codex_prompt = rt.system_prompt_for(Some(ProviderKind::Codex));
    let json_prompt = rt.system_prompt_for(Some(ProviderKind::CodeBuddy));
    assert!(codex_prompt.contains("*** Apply Patch File:"));
    assert!(codex_prompt.contains("*** Verify:"));
    assert!(!codex_prompt.contains("Unique oldText"));
    assert!(!codex_prompt.contains("write or edit"));
    assert!(json_prompt.contains("Unique oldText"));
    assert!(!json_prompt.contains("write or edit"));
}

#[test]
fn harness_frame_does_not_start_a_turn_or_override_recovery() {
    let dir = tempfile::tempdir().unwrap();
    let mut rt = test_runtime(dir.path());
    let (tx, _rx) = mpsc::unbounded_channel();
    rt.begin_user_request("keep this".into(), &tx, false)
        .unwrap();
    let index = rt.session.entries.len();
    rt.session
        .append(SessionPayload::Message {
            message: ChatMessage::Harness {
                content: format!("{ROLLED_BACK}{ORIGINAL_REQUEST}not the request"),
            },
        })
        .unwrap();
    rt.record_run(ProviderKind::Codex, RunStatus::Running)
        .unwrap();
    assert!(!recovery::starts_turn(&rt.session.entries, index));
    assert_eq!(rt.earlier_requests(index + 1), ["keep this"]);
    assert!(matches!(rt.recovery_prompt(ProviderKind::Codex).unwrap(),
        Recovery::Continue(req) if req == "keep this"));
    rt.session.truncate_to(index).unwrap();
    assert!(matches!(rt.session.active_messages_with_ids().last(),
        Some((_, ChatMessage::User { content, .. })) if content == "keep this"));
}

#[test]
fn constraints_track_steering_resume_expiry_and_torn_batches() -> anyhow::Result<()> {
    use crate::agent::constraints::Rules;
    let dir = tempfile::tempdir()?;
    let (tx, _rx) = mpsc::unbounded_channel();
    let mut rt = test_runtime(dir.path());
    let input = "@constraint session all lang 中文\r\n@constraint turn root lang English\r\naudit";
    let turn = rt.begin_user_request(input.into(), &tx, false)?;
    assert_eq!(turn.request, "audit");
    rt.record_run(ProviderKind::Codex, RunStatus::Running)?;
    let before = fs::read(&rt.session.path)?;
    let turn = rt.begin_user_request(
        "@constraint turn root lang French\ncontinue".into(),
        &tx,
        true,
    )?;
    assert_eq!(turn.earlier, ["audit"]);
    let path = rt.session.path.clone();
    let log = fs::read(&path)?;
    drop(rt);
    let mut rt = test_runtime(dir.path());
    assert!(
        matches!(rt.recovery_prompt(ProviderKind::Codex)?, Recovery::Continue(s) if s == "continue")
    );
    let note = |rt: &AgentRuntime| {
        Rules::replay(&rt.session)
            .render(SubagentMode::Root)
            .unwrap()
    };
    assert!(note(&rt).contains("French"));
    rt.session.turn_id = uuid::Uuid::new_v4();
    assert!(note(&rt).contains("中文"));
    drop(rt);
    fs::write(&path, &log[..log.len() - 5])?;
    let mut rt = test_runtime(dir.path());
    assert!(
        matches!(rt.recovery_prompt(ProviderKind::Codex)?, Recovery::Continue(s) if s == "audit")
    );
    assert!(note(&rt).contains("English"));
    assert_eq!(fs::read(path)?, before);
    Ok(())
}

#[test]
fn constraint_errors_never_partially_apply_or_consume_the_task() {
    let dir = tempfile::tempdir().unwrap();
    let mut rt = test_runtime(dir.path());
    let (tx, _rx) = mpsc::unbounded_channel();
    for invalid in [
        "turn root lang",
        "always root k v",
        "session other k v",
        "turn worker k v\n@constraint turn worker k",
    ] {
        let text = format!("@constraint session all k value\n@constraint {invalid}\nrun");
        assert!(rt.begin_user_request(text, &tx, false).is_err());
        assert!(rt.session.entries.is_empty());
    }
    let example = "Example:\n@constraint session all lang test";
    assert_eq!(
        rt.begin_user_request(example.into(), &tx, false)
            .unwrap()
            .request,
        example
    );
    assert!(rt.constraints.render(SubagentMode::Root).is_none());
}

#[test]
fn truncated_restored_plan_hint_supplies_valid_entry_id_and_dereferences() {
    let dir = tempfile::tempdir().unwrap();
    let mut rt = test_runtime(dir.path());
    let big_goal = format!("FINISH_UNIQUE_SENTINEL {}", "x".repeat(4_000));
    let args = serde_json::json!({
        "steps": [
            {"id": "s1", "goal": big_goal, "status": "in_progress"},
            {"id": "s2", "goal": "verify everything", "status": "pending"}
        ]
    });
    let call_id = "call_plan_big";
    let assistant_entry = rt
        .session
        .append(SessionPayload::Message {
            message: ChatMessage::Assistant {
                content: String::new(),
                thinking: String::new(),
                tool_calls: vec![ToolCall {
                    id: call_id.into(),
                    name: "update_plan".into(),
                    arguments: args.to_string(),
                }],
                anthropic: None,
                responses: None,
            },
        })
        .unwrap();
    crate::agent::plan::execute(call_id, &args, &mut rt.session).unwrap();
    // A later non-plan tool call reusing the same call_id must not shadow the plan entry.
    rt.session
        .append(SessionPayload::Message {
            message: ChatMessage::Assistant {
                content: String::new(),
                thinking: String::new(),
                tool_calls: vec![ToolCall {
                    id: call_id.into(),
                    name: "bash".into(),
                    arguments: serde_json::json!({"command": "true"}).to_string(),
                }],
                anthropic: None,
                responses: None,
            },
        })
        .unwrap();
    let plan = rt.session.latest_plan().expect("plan persisted");

    // Use highest reduction level (2_000 char limit) so the 4k-char plan truncates.
    let note = rt.format_restored_plan_note(&plan, true, 3);
    let prefix = "history_ref(";
    let start = note
        .find(prefix)
        .expect("truncated plan note should include history_ref hint")
        + prefix.len();
    let end = note[start..]
        .find(")]")
        .expect("history_ref hint should close cleanly")
        + start;
    let hint_args: serde_json::Value = serde_json::from_str(&note[start..end]).unwrap();
    assert_eq!(hint_args["entryId"], assistant_entry.id);
    assert_eq!(hint_args["toolCallId"], call_id);

    let deref = rt
        .session
        .deref_history_ref(
            hint_args["entryId"].as_str().unwrap(),
            hint_args["toolCallId"].as_str(),
            0,
        )
        .expect("entryId + toolCallId from plan recall hint must dereference");
    assert!(deref.contains("FINISH_UNIQUE_SENTINEL"), "{deref}");

    // When no matching assistant entry exists for the tool_call_id, omit the recall call.
    let mut orphan = plan.clone();
    orphan.tool_call_id = "missing_call_id".into();
    let orphan_note = rt.format_restored_plan_note(&orphan, true, 3);
    assert!(orphan_note.contains("[Plan truncated for overflow recovery]"));
    assert!(!orphan_note.contains("history_ref("));
}

#[tokio::test]
async fn post_compaction_read_progress_stays_in_stable_prefix_for_append_only_cache() {
    let dir = tempfile::tempdir().unwrap();
    let mut rt = test_runtime(dir.path());
    let (tx, _rx) = mpsc::unbounded_channel();
    let (_cancel_tx, mut cancel_rx) = watch::channel(false);
    let provider = ProviderClient::new(
        ProviderKind::Codex,
        crate::provider::auth_store::AuthStore::new(dir.path().join("auth.json")),
    )
    .unwrap();

    let mut turn = rt
        .begin_user_request("fix the compacted service".into(), &tx, false)
        .unwrap();
    rt.record_run(ProviderKind::Codex, RunStatus::Running)
        .unwrap();

    // Simulate a pre-compaction read that gets compacted away.
    rt.session
        .append(SessionPayload::Message {
            message: ChatMessage::Assistant {
                content: String::new(),
                thinking: String::new(),
                tool_calls: vec![ToolCall {
                    id: "call_r1".into(),
                    name: "read".into(),
                    arguments: r#"{"path":"src/old.py"}"#.into(),
                }],
                anthropic: None,
                responses: None,
            },
        })
        .unwrap();
    rt.session
        .append(SessionPayload::Message {
            message: ChatMessage::Tool {
                tool_call_id: "call_r1".into(),
                tool_name: "read".into(),
                content: "File: src/old.py (120 lines, showing 1..120)\n1 | pass".into(),
                is_error: false,
                images: Vec::new(),
                process: None,
            },
        })
        .unwrap();
    let kept_from = rt.session.entries.len();
    rt.session
        .append(SessionPayload::Compaction {
            summary: "## Key Decisions\n- preserve API".into(),
            kept_from_index: kept_from,
            source_map: "e_1..e_3".into(),
        })
        .unwrap();

    let (msgs1, _) = rt
        .prepare_context(&provider, "sys", &[], &mut turn, &tx, &mut cancel_rx)
        .await
        .unwrap();
    assert_eq!(msgs1.len(), 3);
    assert!(
        matches!(&msgs1[0], ChatMessage::User { content, .. } if content == "fix the compacted service")
    );
    assert!(
        matches!(&msgs1[1], ChatMessage::User { content, .. } if content.starts_with("[Compacted Session Summary]\n"))
    );
    assert!(
        matches!(&msgs1[2], ChatMessage::Harness { content } if content.starts_with("[Read progress this turn;"))
    );

    // Next step appends an assistant turn + a new read tool result.
    rt.session
        .append(SessionPayload::Message {
            message: ChatMessage::Assistant {
                content: String::new(),
                thinking: String::new(),
                tool_calls: vec![ToolCall {
                    id: "call_r2".into(),
                    name: "read".into(),
                    arguments: r#"{"path":"src/new.py"}"#.into(),
                }],
                anthropic: None,
                responses: None,
            },
        })
        .unwrap();
    rt.session
        .append(SessionPayload::Message {
            message: ChatMessage::Tool {
                tool_call_id: "call_r2".into(),
                tool_name: "read".into(),
                content: "File: src/new.py (40 lines, showing 1..40)\n1 | x = 1".into(),
                is_error: false,
                images: Vec::new(),
                process: None,
            },
        })
        .unwrap();

    let (msgs2, _) = rt
        .prepare_context(&provider, "sys", &[], &mut turn, &tx, &mut cancel_rx)
        .await
        .unwrap();
    assert_eq!(msgs2.len(), 5);
    // Strict append-only invariant: msgs1 must be an exact prefix of msgs2!
    let json1 = serde_json::to_value(&msgs1).unwrap();
    let json2 = serde_json::to_value(&msgs2[..msgs1.len()]).unwrap();
    assert_eq!(
        json1, json2,
        "post-compaction prefix must stay identical across steps"
    );
}
