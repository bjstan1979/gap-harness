use super::*;
use serde_json::json;
use std::fs;
use std::process::Command;

#[test]
fn rejects_compound_and_dry_run_checks() {
    assert_eq!(
        infer_test_outcome(false, "ok", "cargo test"),
        Outcome::Passed
    );
    assert_eq!(
        infer_test_outcome(false, "ok", "cargo test ; echo hi"),
        Outcome::Unknown
    );
    assert_eq!(
        infer_test_outcome(false, "ok", "pytest --collect-only"),
        Outcome::Unknown
    );
    assert_eq!(
        infer_test_outcome(false, "2 failed, 1 passed", "pytest"),
        Outcome::Unknown
    );
}

#[test]
fn a_redirection_only_command_on_the_next_line_can_mask_failure() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path();
    let mut tracker = EvidenceTracker::default();
    for (index, cmd) in [
        "python3 -B test_fails.py\n> check.log",
        "python3 -B test_fails.py\n> check.log && echo done",
        "python3 -B test_fails.py\r\n\t> check.log",
    ]
    .into_iter()
    .enumerate()
    {
        // Bash exits 0 after opening the log even if the preceding check failed.
        assert!(has_compound_shell_ops(cmd), "{cmd:?}");
        assert_eq!(infer_test_outcome(false, "", cmd), Outcome::Unknown);
        check(&mut tracker, cwd, json!({"command": cmd}), false);
        let snap = tracker.snapshot(cwd, Some(GitSnapshot::default()), None);
        assert_eq!(snap.checks.len(), index + 1);
        assert_eq!(snap.checks[0].passed, None, "{cmd:?}");
        assert_eq!(snap.last_passed_test_seq, 0);
    }
}

#[test]
fn negative_runner_summaries_do_not_turn_into_passes_on_exit_zero() {
    for (cmd, output) in [
        (
            "python3 -B test_fails.py",
            "Ran 1 test\n\nFAILED (errors=1)",
        ),
        ("cargo test", "test result: FAILED. 0 passed; 1 failed"),
        ("jest", "\x1b[31m  Tests: 1 failed, 2 passed\x1b[0m"),
    ] {
        assert_eq!(infer_test_outcome(false, output, cmd), Outcome::Unknown);
    }
    assert_eq!(
        infer_test_outcome(false, "test result: ok. 1 passed; 0 failed", "cargo test"),
        Outcome::Passed
    );
}

#[test]
fn recognizes_wrapped_checks_without_trusting_masked_exit_codes() {
    for cmd in [
        "cd sub && cargo test 2>&1",
        "RUST_LOG=info cargo nextest run",
        "uv run pytest -q",
        "python3 -m unittest",
        "python3 -B tests/reliability.py",
        "bash scripts/test.sh",
        "make check",
        "./gradlew test",
    ] {
        assert!(is_check(cmd), "{cmd}");
        let core = unwrap_check(cmd).1;
        assert_eq!(
            infer_test_outcome(false, "ok", core),
            Outcome::Passed,
            "{cmd}"
        );
    }
    for cmd in [
        "python3 latest.py",
        "cat tests/a.py",
        "cd $X && cargo test",
        "make deploy",
    ] {
        assert!(!is_check(cmd), "{cmd}");
    }
    // A pipe hides the exit status, wrapped or not.
    let core = unwrap_check("cd sub && cargo test 2>&1 | tail -5").1;
    assert_eq!(infer_test_outcome(false, "ok", core), Outcome::Unknown);
    for text in [
        "Error: Command timed out after 1s",
        "Error: Command exited with code 127\nx",
    ] {
        assert_eq!(infer_test_outcome(true, text, "pytest"), Outcome::Unknown);
    }
    let failed = "Error: Command exited with code 1\nx";
    assert_eq!(infer_test_outcome(true, failed, "pytest"), Outcome::Failed);
}

#[test]
fn an_error_is_settled_by_the_same_step_succeeding() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path();
    let mut tracker = EvidenceTracker::default();
    let open = |t: &mut EvidenceTracker| {
        t.snapshot(cwd, Some(GitSnapshot::default()), None)
            .unresolved_failures
    };

    let chain = json!({"command": "cargo test | tail -5 && cargo clippy"});
    check(&mut tracker, cwd, chain.clone(), true);
    assert_eq!(open(&mut tracker).len(), 1);
    check(&mut tracker, cwd, chain, false);
    assert!(open(&mut tracker).is_empty());
    // Settling the error is not a verdict on the check.
    assert_eq!(tracker.snapshot(cwd, None, None).checks[0].passed, None);

    let file = json!({"path": "a.rs"});
    tracker.record_tool_result("edit", &file, true, "not found", cwd);
    assert_eq!(open(&mut tracker)[0].cmd, "edit a.rs");
    tracker.record_tool_result("write", &file, false, "ok", cwd);
    assert!(open(&mut tracker).is_empty());

    let secret = json!({"command": "deploy --token=abc123"});
    tracker.record_tool_result("bash", &secret, true, "no", cwd);
    let cmd = open(&mut tracker)[0].cmd.clone();
    assert!(
        cmd.starts_with("bash: deploy") && !cmd.contains("abc123"),
        "{cmd}"
    );
}

#[test]
fn a_plain_and_chain_is_judged_by_its_exit_status() {
    let failed = "Error: Command exited with code 1\nx";
    for cmd in [
        "cargo fmt --check && cargo test",
        "cargo test && echo done",
        "npm ci && npm test",
        "CI=1 cargo clippy 2>&1 && timeout 60 cargo test > out.log 2>&1",
        "cargo test 'a && exit; #' && echo \"it's $HOME\"",
        "test -f Cargo.toml && cargo test",
    ] {
        assert!(is_check(cmd), "{cmd}");
        assert_eq!(
            infer_test_outcome(false, "ok", cmd),
            Outcome::Passed,
            "{cmd}"
        );
        assert_eq!(
            infer_test_outcome(false, "2 failed, 1 passed", cmd),
            Outcome::Unknown,
            "{cmd}"
        );
    }
    // Some check failed, or perhaps only the step around it.
    let checks_only = "cargo fmt --check && cargo test";
    assert_eq!(
        infer_test_outcome(true, failed, checks_only),
        Outcome::Failed
    );
    assert_eq!(
        infer_test_outcome(true, "Command timed out after 1s", checks_only),
        Outcome::Unknown
    );
    assert_eq!(
        infer_test_outcome(true, failed, "npm ci && npm test"),
        Outcome::Unknown
    );
}

#[test]
fn a_chain_whose_status_could_mislead_stays_unknown() {
    for cmd in [
        "cargo test && echo ok || true",
        "cargo test && echo ok; true",
        "cargo test | tail -5 && echo ok",
        "cargo test && echo ok &",
        "cargo test & echo a && echo b",
        "cargo test && ! cargo clippy",
        "! cargo test && cargo clippy",
        "exit 0 && cargo test",
        "exec true && cargo test",
        "trap 'exit 0' EXIT && cargo test",
        "'exit' 0 && cargo test",
        "e'xi't 0 && cargo test",
        "$QUIT && cargo test",
        "A=1 exit 0 && cargo test",
        "eval 'exit 0' && cargo test",
        "cargo fmt --check && echo # && cargo test",
        "cargo test && (cargo clippy)",
        "cargo test && echo $(false)",
        "cargo test && echo \"$(false)\" `false`",
        "cargo fmt --check && cd sub && cargo test",
        "cargo test &&\ncargo clippy",
        "cargo test && cargo clippy --help",
        "cargo test && cat < in",
        "cargo test &&",
        "echo 'cargo test && cargo clippy'",
        "echo a && echo b",
        "cargo test && echo 'open",
    ] {
        assert_eq!(
            infer_test_outcome(false, "ok", cmd),
            Outcome::Unknown,
            "{cmd}"
        );
    }
}

#[test]
fn a_chain_stands_for_its_steps() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path();
    fs::write(cwd.join("test_a.py"), "").unwrap();
    let mut tracker = EvidenceTracker::default();
    let scripts = || Some(vec!["lint".to_string(), "test".to_string()]);
    let none = || Some(GitSnapshot::default());
    let chain = json!({"command": "npm run lint && npm test"});

    check(&mut tracker, cwd, json!({"command": "npm test"}), true);
    assert_eq!(
        tracker
            .snapshot(cwd, none(), scripts())
            .unresolved_failures
            .len(),
        1
    );
    check(&mut tracker, cwd, chain.clone(), true);
    let snap = tracker.snapshot(cwd, none(), scripts());
    assert_eq!(snap.checks[0].passed, Some(false));
    assert!(
        snap.declared_scripts[0].status.is_none(),
        "which step failed is unknown"
    );

    check(&mut tracker, cwd, chain, false);
    let snap = tracker.snapshot(cwd, none(), scripts());
    assert!(snap.unresolved_failures.is_empty());
    assert!(
        snap.declared_scripts
            .iter()
            .all(|s| s.status == Some((Outcome::Passed, Validity::Current)))
    );
    let shown = format_observable_evidence(&snap);
    assert!(
        shown.contains("Current · passed · npm run lint && npm test"),
        "{shown}"
    );

    // A file named in any step is an input of the whole run.
    check(
        &mut tracker,
        cwd,
        json!({"command": "ruff check . && pytest test_a.py"}),
        false,
    );
    tracker.record_tool_result("edit", &json!({"path": "test_a.py"}), false, "ok", cwd);
    assert_eq!(
        tracker.snapshot(cwd, none(), None).checks[0].validity,
        Validity::Stale
    );
}

#[test]
fn a_chain_that_changes_files_is_not_current() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path();
    let mut tracker = EvidenceTracker::default();
    let args = json!({"command": "cargo test && touch late.rs"});
    tracker.before_shell(&args, cwd);
    fs::write(cwd.join("late.rs"), "").unwrap();
    tracker.record_tool_result("bash", &args, false, "ok", cwd);
    let snap = tracker.snapshot(cwd, Some(GitSnapshot::default()), None);
    assert_eq!(
        (snap.checks[0].passed, snap.checks[0].validity),
        (Some(true), Validity::Unknown)
    );
}

#[cfg(unix)]
#[test]
fn a_helper_holding_the_pipe_does_not_outlast_the_git_time_limit() {
    // `git` runs an alias through a shell; the shell leaves a child behind.
    let dir = tempfile::tempdir().unwrap();
    let start = std::time::Instant::now();
    let probe = run_git_with_timeout(
        dir.path(),
        &["-c", "alias.x=!sleep 20 & echo", "x"],
        std::time::Duration::from_millis(300),
    );
    assert!(matches!(probe, GitProbe::TimedOut));
    assert!(start.elapsed() < std::time::Duration::from_secs(5));
}

#[test]
fn finished_job_is_recorded_once_and_never_as_current() {
    let dir = tempfile::tempdir().unwrap();
    let mut tracker = EvidenceTracker::default();
    let record = |status: &str| {
        json!({"id":"j1","command":"cargo test","cwd":dir.path().to_str(),"status":status,
               "exit_code":0,"tail":"5 passed"})
        .to_string()
    };
    let args = json!({"action":"wait"});
    for status in ["running", "completed", "completed"] {
        tracker.record_tool_result("bg_task", &args, false, &record(status), dir.path());
    }
    let snap = tracker.snapshot(dir.path(), Some(GitSnapshot::default()), Some(vec![]));
    assert_eq!(snap.checks.len(), 1);
    assert_eq!(snap.checks[0].passed, Some(true));
    assert_eq!(snap.checks[0].validity, Validity::Unknown);
}

#[test]
fn tracks_stale_edits_and_redacts_secrets() {
    let mut tracker = EvidenceTracker::default();
    let project = tempfile::tempdir().unwrap();
    let cwd = project.path();
    tracker.record_tool_result(
        "bash",
        &json!({"command": "cargo test"}),
        false,
        "test result: ok. 5 passed; 0 failed",
        cwd,
    );
    tracker.record_tool_result("edit", &json!({"path": "src/lib.rs"}), false, "ok", cwd);
    let snap = tracker.snapshot(cwd, Some(GitSnapshot::default()), Some(vec![]));
    assert_eq!(snap.stale_after_test, vec!["src/lib.rs"]);
    assert_eq!(snap.checks[0].validity, Validity::Unknown);

    let redacted = display_sanitized("curl -H 'Authorization: Bearer sk-secret123'", 110);
    assert!(redacted.contains("Bearer [redacted]"));
    assert!(!redacted.contains("sk-secret123"));
}

fn check(tracker: &mut EvidenceTracker, cwd: &Path, args: Value, error: bool) {
    tracker.before_shell(&args, cwd);
    tracker.record_tool_result("bash", &args, error, "", cwd);
}

#[test]
fn external_changes_affect_passes_and_failures_until_exact_rerun() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path();
    let mut tracker = EvidenceTracker::default();
    fs::write(cwd.join("main.rs"), "before").unwrap();
    check(&mut tracker, cwd, json!({"command":"npm test"}), false);
    check(&mut tracker, cwd, json!({"command":"pytest main.rs"}), true);
    fs::write(cwd.join("README.md"), "notes").unwrap();
    let snap = tracker.snapshot(cwd, Some(GitSnapshot::default()), None);
    assert!(snap.checks.iter().all(|r| r.validity == Validity::Unknown));
    assert!(format_observable_evidence(&snap).contains("impact unclear: README.md"));
    fs::write(cwd.join("main.rs"), "updated").unwrap();
    let snap = tracker.snapshot(cwd, None, Some(vec!["test".into()]));
    let evidence = format_observable_evidence(&snap);
    assert!(evidence.contains("Stale · failed"), "{evidence}");
    assert!(evidence.contains("test (Unknown · Passed)"));
    check(
        &mut tracker,
        cwd,
        json!({"command":"pytest main.rs"}),
        false,
    );
    let snap = tracker.snapshot(cwd, None, None);
    assert_eq!(snap.checks[0].validity, Validity::Current);
    assert_eq!(snap.checks[1].validity, Validity::Unknown);
    assert!(snap.unresolved_failures.is_empty());
    tracker.reset();
    assert!(tracker.snapshot(cwd, None, None).checks.is_empty());
}

#[test]
fn distinguish_working_directories_and_changes_during_check() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path();
    fs::create_dir(cwd.join("sub")).unwrap();
    let mut tracker = EvidenceTracker::default();
    let cmd = json!({"command":"cargo test"});
    tracker.before_shell(&cmd, cwd);
    fs::write(cwd.join("new.rs"), "code").unwrap();
    tracker.record_tool_result("bash", &cmd, false, "", cwd);
    check(
        &mut tracker,
        cwd,
        json!({"command":"cargo test", "cwd":"sub"}),
        false,
    );
    check(
        &mut tracker,
        cwd,
        json!({"command":"cargo test", "cwd":".."}),
        false,
    );
    let snap = tracker.snapshot(cwd, None, None);
    assert_eq!(snap.checks.len(), 3);
    assert_eq!(snap.checks[0].validity, Validity::Unknown);
    assert_eq!(snap.checks[1].validity, Validity::Current);
    assert!(
        snap.checks[2]
            .reason
            .as_ref()
            .unwrap()
            .contains("during check")
    );
    fs::remove_file(cwd.join("new.rs")).unwrap();
    assert!(tracker.review_update(cwd).unwrap().contains("new.rs"));
    assert!(tracker.review_update(cwd).is_none());
}

#[test]
fn ignored_artifacts_do_not_invalidate_and_incomplete_observation_is_unknown() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path();
    let mut tracker = EvidenceTracker::default();
    check(&mut tracker, cwd, json!({"command":"cargo test"}), false);
    fs::create_dir(cwd.join("target")).unwrap();
    fs::write(cwd.join("target/temp.rs"), "artifact").unwrap();
    assert_eq!(
        tracker.snapshot(cwd, None, None).checks[0].validity,
        Validity::Current
    );
    let snap = tracker.snapshot(&cwd.join("missing"), Some(GitSnapshot::default()), None);
    assert_eq!(snap.checks[0].validity, Validity::Unknown);
    assert!(format_observable_evidence(&snap).contains("incomplete workspace scan"));
}

#[test]
fn gitignored_directories_are_skipped_by_workspace_observation() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path();
    assert!(
        Command::new("git")
            .args(["init", "-q"])
            .current_dir(cwd)
            .status()
            .unwrap()
            .success()
    );
    fs::write(cwd.join(".gitignore"), "dist/\n").unwrap();
    fs::create_dir(cwd.join("dist")).unwrap();
    fs::write(cwd.join("dist/bundle.js"), "v1").unwrap();

    let mut tracker = EvidenceTracker::default();
    check(&mut tracker, cwd, json!({"command": "cargo test"}), false);
    fs::write(cwd.join("dist/bundle.js"), "v2-updated").unwrap();
    assert_eq!(
        tracker.snapshot(cwd, None, None).checks[0].validity,
        Validity::Current
    );
}

#[test]
fn unwraps_common_prefixes_new_check_commands_and_benign_redirections() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path();
    let mut tracker = EvidenceTracker::default();

    for cmd in [
        "timeout 30s cargo test > out.log 2>&1",
        "env -i RUST_BACKTRACE=1 cargo fmt --all -- --check",
        "time -p golangci-lint run ./...",
        "stdbuf -oL bazel test //...",
        "zig test src/main.zig >> test.log",
        "bundle exec rspec spec/foo_spec.rb &> rspec.log",
    ] {
        check(&mut tracker, cwd, json!({"command": cmd}), false);
    }

    let snap = tracker.snapshot(cwd, Some(GitSnapshot::default()), None);
    assert_eq!(snap.checks.len(), 6);
    for run in &snap.checks {
        assert_eq!(run.passed, Some(true), "expected Passed for {}", run.cmd);
        assert!(
            !run.cmd.contains("[compound]"),
            "benign wrapper/redirection should not be compound: {}",
            run.cmd
        );
    }

    // Bare `cargo fmt` mutates files and must not count as a check.
    assert_eq!(infer_test_outcome(false, "", "cargo fmt"), Outcome::Unknown);
    // Pipes and command chains must remain compound / Unknown.
    assert!(has_compound_shell_ops("cargo test | tail -5"));
    assert!(has_compound_shell_ops("cargo test && echo ok"));
    assert!(has_compound_shell_ops("cargo test > $(evil)"));
    assert!(!has_compound_shell_ops("cargo test > out.log 2>&1"));
    assert_eq!(
        infer_test_outcome(false, "ok", "cargo test | tail -5"),
        Outcome::Unknown
    );
    assert_eq!(
        infer_test_outcome(false, "ok", "cargo test > out.log 2>&1"),
        Outcome::Passed
    );

    // Compound piped check with `2>&1` must not leave a dangling `2` in its display label.
    check(
        &mut tracker,
        cwd,
        json!({"command": "python3 -m unittest discover -s tests -v 2>&1 | tail -n 25"}),
        false,
    );
    let snap2 = tracker.snapshot(cwd, Some(GitSnapshot::default()), None);
    let piped = snap2
        .checks
        .iter()
        .find(|c| c.cmd.contains("unittest"))
        .expect("unittest check recorded");
    assert_eq!(
        piped.cmd, "python3 -m unittest discover -s tests -v [compound]",
        "{}",
        piped.cmd
    );
}

#[test]
fn git_timeout_is_distinguished_from_non_repo() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path();
    let mut tracker = EvidenceTracker::default();
    let timed_out = tracker.snapshot(
        cwd,
        Some(GitSnapshot {
            is_repo: true,
            timed_out: true,
            ..GitSnapshot::default()
        }),
        None,
    );
    let formatted = format_observable_evidence(&timed_out);
    assert!(formatted.contains("Git status timed out (>2s)"));
    assert!(!formatted.contains("Git status unavailable."));

    let non_repo = tracker.snapshot(cwd, Some(GitSnapshot::default()), None);
    assert!(format_observable_evidence(&non_repo).contains("Git status unavailable."));
}

#[test]
fn tracked_src_target_is_observed_while_cargo_target_dir_is_skipped() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path();
    fs::write(cwd.join("Cargo.toml"), "[package]\nname = \"demo\"\n").unwrap();
    fs::create_dir_all(cwd.join("src/target")).unwrap();
    fs::write(cwd.join("src/target/arm.rs"), "pub fn init() {}\n").unwrap();

    let mut tracker = EvidenceTracker::default();
    check(&mut tracker, cwd, json!({"command": "cargo test"}), false);

    // Top-level Cargo build directory next to Cargo.toml is ignored.
    fs::create_dir_all(cwd.join("target/debug")).unwrap();
    fs::write(cwd.join("target/debug/out"), "artifact").unwrap();
    assert_eq!(
        tracker
            .snapshot(cwd, Some(GitSnapshot::default()), None)
            .checks[0]
            .validity,
        Validity::Current
    );

    // Source directory named `src/target/` MUST be observed and invalidate the check.
    fs::write(
        cwd.join("src/target/arm.rs"),
        "pub fn init() { panic!() }\n",
    )
    .unwrap();
    let snap = tracker.snapshot(cwd, Some(GitSnapshot::default()), None);
    assert_eq!(snap.checks[0].validity, Validity::Unknown);
    assert!(
        snap.checks[0]
            .reason
            .as_deref()
            .is_some_and(|r| r.replace('\\', "/").contains("src/target/arm.rs")),
        "{:?}",
        snap.checks[0].reason
    );
}

#[test]
fn env_vars_preserve_check_identity_and_secondary_lint_does_not_hide_later_edits() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path();
    fs::write(cwd.join("core.rs"), "v1\n").unwrap();
    let mut tracker = EvidenceTracker::default();

    // 1. Failing `cargo test` is NOT cleared by passing `SKIP_DB=1 cargo test`.
    check(&mut tracker, cwd, json!({"command": "cargo test"}), true);
    check(
        &mut tracker,
        cwd,
        json!({"command": "SKIP_DB=1 cargo test"}),
        false,
    );
    let snap = tracker.snapshot(cwd, Some(GitSnapshot::default()), None);
    assert_eq!(snap.checks.len(), 2);
    assert!(
        snap.checks
            .iter()
            .any(|c| c.cmd == "SKIP_DB=1 cargo test" && c.passed == Some(true))
    );
    assert!(
        snap.checks
            .iter()
            .any(|c| c.cmd == "cargo test" && c.passed == Some(false))
    );
    assert_eq!(snap.unresolved_failures.len(), 1);

    // 2. Passing `cargo test`, editing `core.rs`, then running `cargo fmt --check` keeps `Later edits: core.rs`.
    check(&mut tracker, cwd, json!({"command": "cargo test"}), false);
    tracker.record_tool_result("edit", &json!({"path": "core.rs"}), false, "ok", cwd);
    check(
        &mut tracker,
        cwd,
        json!({"command": "cargo fmt --check"}),
        false,
    );
    let snap2 = tracker.snapshot(cwd, Some(GitSnapshot::default()), None);
    assert!(
        snap2.stale_after_test.contains(&"core.rs".to_string()),
        "expected core.rs in stale_after_test, got {:?}",
        snap2.stale_after_test
    );
}

#[test]
fn evidence_tracks_outside_cwd_writes_and_declared_escalations() {
    let outer = tempfile::tempdir().unwrap();
    let cwd = outer.path().join("repo");
    fs::create_dir_all(&cwd).unwrap();
    let outside_file = outer.path().join("external.txt");
    fs::write(&outside_file, "v1\n").unwrap();
    fs::write(cwd.join("inside.txt"), "v1\n").unwrap();

    let mut tracker = EvidenceTracker::default();
    tracker.record_tool_result("write", &json!({"path": "inside.txt"}), false, "ok", &cwd);
    tracker.record_tool_result(
        "write",
        &json!({"path": outside_file.to_string_lossy()}),
        false,
        "ok",
        &cwd,
    );
    tracker.record_escalation(BoundaryEscalation {
        constraint: "stay inside repo".into(),
        invalidating_fact: "shared lock file lives outside repo".into(),
        irreversible_cost: "stale lock causes permanent data corruption".into(),
        unknowns: "whether another process holds the lock".into(),
        action: "updated external.txt".into(),
        time_ms: 12345,
    });

    let snap = tracker.snapshot(&cwd, Some(GitSnapshot::default()), None);
    assert_eq!(snap.outside_cwd_writes.len(), 1);
    assert!(snap.outside_cwd_writes[0].contains("external.txt"));
    assert_eq!(snap.escalations.len(), 1);

    let formatted = format_observable_evidence(&snap);
    assert!(formatted.contains("Writes outside session cwd:"));
    assert!(formatted.contains("external.txt"));
    assert!(formatted.contains("Declared boundary escalations (1"));
    assert!(formatted.contains("stay inside repo"));
    assert!(formatted.contains("updated external.txt"));

    // Recovery from SessionPayload::Escalation preserves declared escalations.
    let entry = crate::agent::session::SessionEntry {
        id: "e1".into(),
        timestamp: "2026-12-25T00:00:00Z".into(),
        payload: crate::agent::session::SessionPayload::Escalation {
            escalation: snap.escalations[0].clone(),
        },
    };
    let mut restored = EvidenceTracker::default();
    restored.restore_records(&[entry], &cwd);
    let restored_snap = restored.snapshot(&cwd, Some(GitSnapshot::default()), None);
    assert_eq!(restored_snap.escalations, snap.escalations);
}
