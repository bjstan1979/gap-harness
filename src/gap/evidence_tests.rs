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
        let checks = tracker.observed_checks(cwd);
        assert_eq!(checks.len(), index + 1);
        assert_eq!(checks[0].passed, None, "{cmd:?}");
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
        "Error: Cannot start shell: permission denied",
        "Error: Command exited with code 124\n",
        "Error: Command exited with code 137\n",
        "Error: Command exited with code 127\nx",
    ] {
        assert_eq!(infer_test_outcome(true, text, "pytest"), Outcome::Unknown);
    }
    let failed = "Error: Command exited with code 1\nx";
    assert_eq!(infer_test_outcome(true, failed, "pytest"), Outcome::Failed);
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
fn a_chain_tracks_verdict_and_input_freshness() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path();
    fs::write(cwd.join("test_a.py"), "").unwrap();
    let mut tracker = EvidenceTracker::default();
    let chain = json!({"command": "npm run lint && npm test"});

    check(&mut tracker, cwd, chain.clone(), true);
    assert_eq!(tracker.observed_checks(cwd)[0].passed, Some(false));

    check(&mut tracker, cwd, chain, false);
    let checks = tracker.observed_checks(cwd);
    assert_eq!(checks[0].passed, Some(true));
    assert_eq!(checks[0].validity, Validity::Current);
    let shown = tracker.delivery_snapshot_line().unwrap();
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
    assert_eq!(tracker.observed_checks(cwd)[0].validity, Validity::Stale);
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
    let checks = tracker.observed_checks(cwd);
    assert_eq!(
        (checks[0].passed, checks[0].validity),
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
    let checks = tracker.observed_checks(dir.path());
    assert_eq!(checks.len(), 1);
    assert_eq!(checks[0].passed, Some(true));
    assert_eq!(checks[0].validity, Validity::Unknown);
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
    let checks = tracker.observed_checks(cwd);
    assert_eq!(tracker.modified_paths(), vec!["src/lib.rs"]);
    assert_eq!(checks[0].validity, Validity::Unknown);

    let redacted = display_sanitized("curl -H 'Authorization: Bearer sk-secret123'", 110);
    assert!(redacted.contains("Bearer [redacted]"));
    assert!(!redacted.contains("sk-secret123"));
}

fn check(tracker: &mut EvidenceTracker, cwd: &Path, args: Value, error: bool) {
    tracker.before_shell(&args, cwd);
    let output = if error {
        "Error: Command exited with code 1\n"
    } else {
        ""
    };
    tracker.record_tool_result("bash", &args, error, output, cwd);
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
    let checks = tracker.observed_checks(cwd);
    assert!(checks.iter().all(|r| r.validity == Validity::Unknown));
    assert!(
        tracker
            .delivery_snapshot_line()
            .unwrap()
            .contains("impact unclear: README.md")
    );
    fs::write(cwd.join("main.rs"), "updated").unwrap();
    let _ = tracker.observed_checks(cwd);
    let evidence = tracker.delivery_snapshot_line().unwrap();
    assert!(evidence.contains("Stale · failed"), "{evidence}");
    check(
        &mut tracker,
        cwd,
        json!({"command":"pytest main.rs"}),
        false,
    );
    let checks = tracker.observed_checks(cwd);
    assert_eq!(checks[0].validity, Validity::Current);
    assert_eq!(checks[1].validity, Validity::Unknown);
    tracker.reset();
    assert!(tracker.observed_checks(cwd).is_empty());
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
    let checks = tracker.observed_checks(cwd);
    assert_eq!(checks.len(), 3);
    assert_eq!(checks[0].validity, Validity::Unknown);
    assert_eq!(checks[1].validity, Validity::Current);
    assert!(checks[2].reason.as_ref().unwrap().contains("during check"));
    fs::remove_file(cwd.join("new.rs")).unwrap();
    assert!(tracker.recovery_update(cwd).unwrap().contains("new.rs"));
    assert!(tracker.recovery_update(cwd).is_none());
}

#[test]
fn ignored_artifacts_do_not_invalidate_and_incomplete_observation_is_unknown() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path();
    let mut tracker = EvidenceTracker::default();
    check(&mut tracker, cwd, json!({"command":"cargo test"}), false);
    fs::create_dir(cwd.join("target")).unwrap();
    fs::write(cwd.join("target/temp.rs"), "artifact").unwrap();
    assert_eq!(tracker.observed_checks(cwd)[0].validity, Validity::Current);
    let checks = tracker.observed_checks(&cwd.join("missing"));
    assert_eq!(checks[0].validity, Validity::Unknown);
    assert!(
        tracker
            .delivery_snapshot_line()
            .unwrap()
            .contains("incomplete workspace scan")
    );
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
    assert_eq!(tracker.observed_checks(cwd)[0].validity, Validity::Current);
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

    let checks = tracker.observed_checks(cwd);
    assert_eq!(checks.len(), 6);
    for run in &checks {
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
    let checks2 = tracker.observed_checks(cwd);
    let piped = checks2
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
    assert_eq!(tracker.observed_checks(cwd)[0].validity, Validity::Current);

    // Source directory named `src/target/` MUST be observed and invalidate the check.
    fs::write(
        cwd.join("src/target/arm.rs"),
        "pub fn init() { panic!() }\n",
    )
    .unwrap();
    let checks = tracker.observed_checks(cwd);
    assert_eq!(checks[0].validity, Validity::Unknown);
    assert!(
        checks[0]
            .reason
            .as_deref()
            .is_some_and(|r| r.replace('\\', "/").contains("src/target/arm.rs")),
        "{:?}",
        checks[0].reason
    );
}

#[test]
fn env_vars_preserve_check_identity_and_secondary_lint_does_not_revive_stale_check() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path();
    fs::write(cwd.join("core.rs"), "v1\n").unwrap();
    let mut tracker = EvidenceTracker::default();

    // 1. Failing `cargo test` is NOT overwritten by passing `SKIP_DB=1 cargo test`.
    check(&mut tracker, cwd, json!({"command": "cargo test"}), true);
    check(
        &mut tracker,
        cwd,
        json!({"command": "SKIP_DB=1 cargo test"}),
        false,
    );
    let checks = tracker.observed_checks(cwd);
    assert_eq!(checks.len(), 2);
    assert!(
        checks
            .iter()
            .any(|c| c.cmd == "SKIP_DB=1 cargo test" && c.passed == Some(true))
    );
    assert!(
        checks
            .iter()
            .any(|c| c.cmd == "cargo test" && c.passed == Some(false))
    );

    // 2. Passing `cargo test`, editing `core.rs`, then running `cargo fmt --check` leaves `cargo test` unknown.
    check(&mut tracker, cwd, json!({"command": "cargo test"}), false);
    tracker.record_tool_result("edit", &json!({"path": "core.rs"}), false, "ok", cwd);
    check(
        &mut tracker,
        cwd,
        json!({"command": "cargo fmt --check"}),
        false,
    );
    let checks2 = tracker.observed_checks(cwd);
    assert!(
        checks2
            .iter()
            .any(|c| c.cmd == "cargo test" && c.validity == Validity::Unknown),
        "{checks2:?}"
    );
}

#[test]
fn boundary_detector_flags_outside_cwd_edits() {
    let outer = tempfile::tempdir().unwrap();
    let cwd = outer.path().join("repo");
    fs::create_dir_all(&cwd).unwrap();
    let outside_file = outer.path().join("external.txt");
    fs::write(&outside_file, "v1\n").unwrap();
    fs::write(cwd.join("inside.txt"), "v1\n").unwrap();

    assert!(detect_boundary_event("edit", &json!({"path": "inside.txt"}), false, &cwd).is_none());
    let ev = detect_boundary_event(
        "edit",
        &json!({"path": outside_file.to_string_lossy()}),
        false,
        &cwd,
    )
    .expect("outside cwd edit should emit boundary event");
    assert_eq!(ev.kind, "outside_cwd_write");
    assert!(ev.target.contains("external.txt"), "{ev:?}");
}

#[test]
fn python_bytecode_flag_and_quoted_pwd_preserve_check_identity_and_verdict() {
    let cmd = r#"TMPDIR="$PWD" python3 -B -m unittest -v evals.test_soak_process"#;
    assert!(is_check(cmd));
    assert_eq!(
        infer_test_outcome(false, "Ran 5 tests\nOK", cmd),
        Outcome::Passed
    );
    assert_eq!(
        infer_test_outcome(true, "Command exited with code 1\nFAILED (failures=1)", cmd),
        Outcome::Failed
    );
    for suffix in [" | tail", " || true", " --help", "\necho ok"] {
        assert_eq!(
            infer_test_outcome(false, "ok", &format!("{cmd}{suffix}")),
            Outcome::Unknown
        );
    }
    assert!(!is_check(r#"TMPDIR="$(echo /tmp)" python3 -B -m unittest"#));
    assert!(!is_check("python3 -c -m unittest"));
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path();
    let mut t = EvidenceTracker::default();
    check(&mut t, cwd, json!({"command":cmd}), true);
    check(
        &mut t,
        cwd,
        json!({"command":"python3 -B -m unittest -v evals.test_soak_process"}),
        false,
    );
    let checks = t.observed_checks(cwd);
    assert_eq!(checks.len(), 2);
    assert_eq!(checks[1].cmd, cmd);
}

#[test]
fn ordinary_tool_results_stay_in_history_without_live_echo() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path();
    let mut tracker = EvidenceTracker::default();
    let args = json!({"command": "pytest"});
    check(&mut tracker, cwd, args, false);
    assert!(tracker.live_status_line().is_none());
    assert_eq!(tracker.sorted_checks()[0].passed, Some(true));

    let args = json!({"command": "cd missing && pytest"});
    tracker.record_tool_result(
        "bash",
        &args,
        true,
        "Error: Command exited with code 1\ncd: missing",
        cwd,
    );
    assert!(tracker.live_status_line().is_none());
    assert_eq!(tracker.sorted_checks()[0].passed, None);
}

#[test]
fn reported_unittest_counts_in_scripts_never_grant_a_pass() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path();
    let mut tracker = EvidenceTracker::default();
    let edit = json!({"path":"a.py"});
    tracker.record_tool_result("edit", &edit, false, "ok", cwd);
    let args =
        json!({"command":"set -eu\nexport TMPDIR=\"$PWD\"\npython3 -m unittest test_a\necho done"});
    let output = "Ran 5 tests in 0.075s\n\nOK\n";
    tracker.record_tool_result("bash", &args, false, output, cwd);
    assert!(tracker.observed_checks(cwd).is_empty());
    assert!(tracker.live_status_line().is_none());
    tracker.commit_feedback();
    tracker.record_tool_result("edit", &edit, false, "ok", cwd);
    assert!(tracker.live_status_line().is_none());
}

#[test]
fn structured_verdict_distinguishes_filters_and_unavailable_results() {
    use Outcome::{Failed, Passed, Unknown};
    for (cmd, code, rows, text, expected) in [
        ("cargo test | tail", 0, vec![vec![101, 0]], "", Failed),
        (
            "pytest | grep -E 'one|two'",
            1,
            vec![vec![0, 1]],
            "",
            Passed,
        ),
        ("pytest | head", 0, vec![vec![141, 0]], "", Unknown),
        ("pytest | tail", 0, vec![], "PASSED", Unknown),
        ("cd missing && pytest | tail", 1, vec![vec![1]], "", Unknown),
        (
            "cd sub && pytest | tail",
            0,
            vec![vec![0], vec![1, 0]],
            "",
            Failed,
        ),
        ("pytest; echo ok", 0, vec![vec![1], vec![0]], "ok", Failed),
        ("pytest || true", 0, vec![], "ok", Unknown),
        ("pytest", 0, vec![], "Command exited with code 7", Passed),
        ("pytest", 0, vec![], "FAILED (failures=1)", Unknown),
        ("pytest", 127, vec![], "not found", Unknown),
        (
            "python3 -m unittest",
            0,
            vec![],
            "Ran 0 tests in 0.000s",
            Unknown,
        ),
        (
            "pytest --collect-only | cat",
            0,
            vec![vec![0, 0]],
            "",
            Unknown,
        ),
        ("make test -n", 0, vec![], "", Unknown),
        ("cargo test --no-run", 0, vec![], "", Unknown),
    ] {
        let status = ProcessStatus::new(cmd, Some(code), None, None, rows, text);
        assert_eq!(status.verification, Some(expected), "{cmd}");
    }
    for (signal, interruption) in [
        (Some(9), None),
        (None, Some("timed_out")),
        (None, Some("cancelled")),
    ] {
        let p = ProcessStatus::new("pytest", None, signal, interruption, vec![], "1 passed");
        assert_eq!(p.verification, Some(Unknown));
        assert!(p.failed());
    }
}

#[test]
fn replay_keeps_pipeline_verdict_without_reparsing_display_text() {
    use crate::agent::session::{SessionEntry, SessionPayload};
    use crate::provider::types::{ChatMessage, ToolCall};
    let dir = tempfile::tempdir().unwrap();
    for name in ["bash", "edit"] {
        let cmd = "pytest | tail";
        let args = if name == "edit" {
            json!({"path":"sample","verify":cmd})
        } else {
            json!({"command":cmd})
        };
        let process = ProcessStatus::new(cmd, Some(0), None, None, vec![vec![1, 0]], "");
        let recorded = if name == "edit" {
            verified_edit_output(true, Some(&process), "shortened", "diff")
        } else {
            "shortened".into()
        };
        let entries = [
            ChatMessage::Assistant {
                content: String::new(),
                thinking: String::new(),
                tool_calls: vec![ToolCall {
                    id: "t".into(),
                    name: name.into(),
                    arguments: args.to_string(),
                }],
                anthropic: None,
                responses: None,
            },
            ChatMessage::Tool {
                tool_call_id: "t".into(),
                tool_name: name.into(),
                content: recorded,
                is_error: name == "edit",
                images: vec![],
                process: Some(process),
            },
        ]
        .map(|message| SessionEntry {
            id: String::new(),
            timestamp: String::new(),
            payload: SessionPayload::Message { message },
        });
        let mut tracker = EvidenceTracker::default();
        tracker.restore_records(&entries, dir.path());
        let checks = tracker.sorted_checks();
        assert_eq!(checks.len(), 1);
        assert_eq!(checks[0].passed, Some(false));
        assert_ne!(checks[0].validity, Validity::Current);
    }
}

#[test]
fn an_empty_suite_verdict_stays_unknown_until_tests_run() {
    let dir = tempfile::tempdir().unwrap();
    let mut tracker = EvidenceTracker::default();
    let cmd = "python3 -m unittest";
    let args = json!({"command":cmd});
    for (code, output, passed) in [
        (1, "FAILED (errors=1)", Some(false)),
        (0, "Ran 0 tests in 0.00s", None),
        (0, "Ran 1 test in 0.00s\n\nOK", Some(true)),
    ] {
        let status = ProcessStatus::new(cmd, Some(code), None, None, vec![], output);
        tracker.before_shell(&args, dir.path());
        tracker.record_process("bash", &args, false, output, dir.path(), Some(&status));
        assert_eq!(tracker.sorted_checks()[0].passed, passed);
    }
}

#[test]
fn discovery_and_skipped_suites_are_not_successful_checks() {
    for (cmd, text) in [
        ("cargo test -- --list", "example: test"),
        (
            "cargo test --lib",
            "running 1 test\ni\ntest result: ok. 0 passed; 0 failed; 1 ignored",
        ),
        ("pytest -q", "1 skipped in 0.00s"),
        ("go test -list=.", "TestExample"),
        ("pytest --co", "2 tests collected"),
        (
            "python3 -m unittest",
            "Ran 2 tests in 0.000s\r\n\r\nOK (skipped=2)\r\n",
        ),
        ("node --test", "ℹ tests 1\nℹ pass 0\nℹ fail 0\nℹ skipped 1"),
        ("node --test", "# tests 0\n# pass 0\n# fail 0"),
    ] {
        let status = ProcessStatus::new(cmd, Some(0), None, None, vec![], text);
        assert_eq!(status.verification, Some(Outcome::Unknown), "{cmd}");
        assert_eq!(infer_test_outcome(false, text, cmd), Outcome::Unknown);
    }
    for (cmd, text) in [
        (
            "python3 -m unittest",
            "Ran 2 tests in 0.010s\n\nOK (skipped=1)",
        ),
        ("node --test", "ℹ pass 1\nℹ skipped 2"),
        ("pytest -q", "1 passed, 1 skipped in 0.00s"),
        ("cargo test", "running 0 tests\nrunning 2 tests\n2 passed"),
    ] {
        assert_eq!(
            ProcessStatus::new(cmd, Some(0), None, None, vec![], text).verification,
            Some(Outcome::Passed)
        );
    }
}

#[test]
fn live_refresh_stops_after_invalidation_and_never_revives_a_pass() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path();
    let path = cwd.join("test_a.py");
    fs::write(&path, "pass").unwrap();
    let mut t = EvidenceTracker::default();
    assert!(!t.refresh_current(cwd));
    assert!(t.workspace.is_none());
    let args = json!({"command":"pytest test_a.py"});
    check(&mut t, cwd, args.clone(), false);
    assert!(!t.refresh_current(cwd));
    fs::remove_file(&path).unwrap();
    assert!(t.refresh_current(cwd));
    assert!(
        t.delivery_snapshot_line()
            .unwrap()
            .contains("Inferred: 0 check")
    );
    fs::write(&path, "pass").unwrap();
    assert!(!t.refresh_current(cwd));
    assert!(
        !t.workspace
            .as_ref()
            .unwrap()
            .contains(Path::new("test_a.py"))
    );
    assert_eq!(t.sorted_checks()[0].validity, Validity::Stale);
    check(&mut t, cwd, args, false);
    assert_eq!(t.sorted_checks()[0].validity, Validity::Current);
}

#[test]
fn explicit_ignored_test_file_cannot_be_current() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path();
    fs::create_dir(cwd.join("target")).unwrap();
    fs::write(cwd.join("target/test_ok.py"), "pass").unwrap();
    let mut tracker = EvidenceTracker::default();
    check(
        &mut tracker,
        cwd,
        json!({"command":"python3 -B target/test_ok.py"}),
        false,
    );
    assert_eq!(tracker.sorted_checks()[0].validity, Validity::Unknown);
    assert!(
        tracker
            .delivery_snapshot_line()
            .unwrap()
            .contains("Inferred: 0 check")
    );
}

#[test]
fn latest_check_reports_process_exit_even_when_tool_dispatch_succeeded() {
    let dir = tempfile::tempdir().unwrap();
    let cmd = "python3 -m pytest -q && git status --short && git diff --stat";
    let args = json!({"command":cmd});
    let mut tracker = EvidenceTracker::default();
    for (code, text) in [
        (Some(1), "2 failed, 79 passed in 0.59s"),
        (Some(0), "81 passed in 0.55s"),
        (None, ""),
    ] {
        let status = ProcessStatus::new(cmd, code, None, None, vec![], text);
        tracker.before_shell(&args, dir.path());
        tracker.record_process("bash", &args, false, text, dir.path(), Some(&status));
        assert!(tracker.live_status_line().is_none());
        assert_eq!(status.exit_code, code);
        assert!(status.annotate(text.into()).contains("[process "));
        assert!(
            !tracker
                .delivery_snapshot_line()
                .unwrap()
                .contains("latest check")
        );
    }
}

#[test]
fn masked_pytest_exit_reports_conflict_without_attributing_a_compound_exit() {
    let dir = tempfile::tempdir().unwrap();
    let cmd = "pytest -q && git status --short 2>/dev/null || true";
    let args = json!({"command":cmd});
    let mut tracker = EvidenceTracker::default();
    for (text, conflict) in [
        ("14 failed, 50 passed in 30.48s", true),
        ("0 failed, 64 passed", false),
        ("64 passed in 0.32s", false),
    ] {
        let status = ProcessStatus::new(cmd, Some(0), None, None, vec![], text);
        tracker.record_process("bash", &args, false, text, dir.path(), Some(&status));
        assert!(tracker.live_status_line().is_none());
        let line = status.annotate(text.to_owned());
        assert_eq!(
            line.contains("command exited 0 but output reports test failures"),
            conflict,
            "{line}"
        );
        if conflict {
            assert!(line.contains("14 failed, 50 passed"), "{line}");
        }
    }
}

#[test]
fn later_failure_hides_shell_assignments_and_clears_on_exact_retry() {
    let dir = tempfile::tempdir().unwrap();
    let mut t = EvidenceTracker::default();
    check(&mut t, dir.path(), json!({"command":"pytest -q"}), false);
    t.commit_feedback();
    let args = json!({"command":"CUSTOM=private python3 -c 'exit(1)'"});
    t.record_tool_result("bash", &args, true, "", dir.path());
    assert!(
        t.live_status_line().is_none(),
        "do not repeat either the old pass or shell arguments"
    );
    t.record_tool_result("bash", &args, false, "", dir.path());
    assert!(t.live_status_line().is_none());
}

#[test]
fn interrupted_and_masked_checks_retain_observations_across_handoffs() {
    let dir = tempfile::tempdir().unwrap();
    let mut t = EvidenceTracker::default();
    let mut old: ProcessStatus = serde_json::from_value(json!({
        "exit_code": 0, "verification": "unknown"
    }))
    .unwrap();
    assert!(old.status_note().is_empty());
    old.interruption = Some("cancelled".into());
    for (cmd, status, note) in [
        (
            "pytest",
            ProcessStatus::new("pytest", None, Some(15), None, vec![], ""),
            "signal 15",
        ),
        ("pytest -q", old, "interruption: cancelled"),
        (
            "timeout 20 pytest | tail; echo ok",
            ProcessStatus::new(
                "timeout 20 pytest | tail; echo ok",
                Some(0),
                None,
                None,
                vec![vec![124, 0], vec![0]],
                "",
            ),
            "pipeline exits [[124, 0]]",
        ),
        (
            "timeout 15 pytest; echo ok",
            ProcessStatus::new(
                "timeout 15 pytest; echo ok",
                Some(0),
                None,
                None,
                vec![vec![124], vec![0]],
                "",
            ),
            "nonzero step exits [124]",
        ),
    ] {
        let status = serde_json::from_str(&serde_json::to_string(&status).unwrap()).unwrap();
        t.record_process(
            "bash",
            &json!({"command":cmd}),
            false,
            "1 passed",
            dir.path(),
            Some(&status),
        );
        assert!(t.live_status_line().is_none());
        {
            let line = t.historical_checks().unwrap();
            assert!(line.contains(note), "{line}");
            assert!(!line.contains("1 passed"), "{line}");
        }
    }
    let delivery = t.delivery_snapshot_line().unwrap();
    assert!(
        delivery.contains("signal 15") && delivery.contains("nonzero step exits [124]"),
        "{delivery}"
    );
}

#[test]
fn trailing_pytest_requires_observed_setup_and_test_exits() {
    let cmd = "python3 - <<'PY'\nprint('setup')\nPY\npytest -q";
    for (exit, rows, expected) in [
        (0, vec![vec![0], vec![0]], Outcome::Passed),
        (1, vec![vec![0], vec![1]], Outcome::Failed),
        (0, vec![vec![1], vec![0]], Outcome::Unknown),
        (0, vec![vec![0]], Outcome::Unknown),
        (0, vec![], Outcome::Unknown),
    ] {
        let status = ProcessStatus::new(cmd, Some(exit), None, None, rows, "1 passed");
        assert_eq!(status.verification, Some(expected));
    }
    for unsupported in [
        "python3 - <<'PY'\npytest -q\nPY",
        "python3 - <<'PY'\nprint('setup')\nPY\npytest -q || true",
        "python3 - <<'PY'\nprint('setup')\nPY\ncd elsewhere\npytest -q",
        "python3 - <<PY\n$(echo pytest)\nPY\npytest -q",
        "cat >> a;b <<'PY'\npass\nPY\npytest -q",
    ] {
        assert!(!is_check(unsupported), "{unsupported}");
    }
}

#[test]
fn trailing_pytest_after_cat_heredoc_and_during_check_nudge() {
    let cmd = "cat >> tests/test_regression.py <<'PY'\npass\nPY\npytest -q";
    assert!(is_check(cmd));
    for (exit, rows, expected) in [
        (0, vec![vec![0], vec![0]], Outcome::Passed),
        (1, vec![vec![0], vec![1]], Outcome::Failed),
        (0, vec![vec![1], vec![0]], Outcome::Unknown),
    ] {
        let status = ProcessStatus::new(cmd, Some(exit), None, None, rows, "1 passed");
        assert_eq!(status.verification, Some(expected), "{cmd}");
    }

    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path();
    fs::write(cwd.join("tests_mod.py"), "x = 1\n").unwrap();
    let mut tracker = EvidenceTracker::default();
    let args = json!({"command": "pytest -q"});
    tracker.before_shell(&args, cwd);
    fs::write(cwd.join("tests_mod.py"), "x = 2\n").unwrap();
    let status = ProcessStatus::new("pytest -q", Some(1), None, None, vec![vec![1]], "1 failed");
    tracker.record_process("bash", &args, false, "1 failed", cwd, Some(&status));
    let line = tracker.live_status_line().unwrap();
    assert!(
        line.contains("during check:") && !line.contains("use edit"),
        "{line}"
    );
}

#[test]
fn shell_boundary_tracks_literal_writes_without_scanning_heredoc_data() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("repo");
    fs::create_dir_all(root.join("sub")).unwrap();
    let outside = tmp.path().join("outside file");
    let dest = outside.to_string_lossy();
    let detect =
        |script: &str| detect_boundary_event("bash", &json!({"command":script}), false, &root);
    for cmd in [
        format!("cat > '{dest}' <<'EOF'\nfrom ledger import Ledger\nEOF\npython3 '{dest}'"),
        format!("echo x 2>>\"{dest}\""),
        format!("echo x | tee -a '{dest}'"),
        format!("cp source '{dest}'"),
        format!("touch '{dest}'"),
        format!("mkdir '{dest}'"),
    ] {
        let event = detect(&cmd).unwrap_or_else(|| panic!("{cmd}"));
        assert_eq!(event.kind, "possible_outside_cwd_write");
        assert_eq!(event.target, dest);
        let mut t = EvidenceTracker::default();
        t.record_boundary_event(event);
        assert!(
            t.live_status_line()
                .unwrap()
                .contains("Possible shell write")
        );
        t.commit_feedback();
        assert!(t.live_status_line().is_none());
        assert!(t.delivery_snapshot_line().unwrap().contains("outside file"));
    }
    for cmd in [
        "cat < ../input",
        "echo 'x > ../file'",
        "cat <<'EOF'\ntouch ../file\nEOF",
        "cp ../input output",
        "echo ok >/dev/null 2>&1",
        "echo data > sub/local",
    ] {
        assert!(detect(cmd).is_none(), "{cmd}");
    }
    assert!(detect("mkdir -p ../new/child").is_some());
    assert!(detect("mkdir -p new/child").is_none());
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(tmp.path(), root.join("link")).unwrap();
        assert!(detect("mkdir -p link/new/child").is_some());
    }
    for (cmd, outside) in [("echo x > ../local", false), ("echo x > ../../out", true)] {
        assert_eq!(
            detect_boundary_event("bash", &json!({"command":cmd,"cwd":"sub"}), true, &root)
                .is_some(),
            outside
        );
    }
}

#[test]
fn visible_edit_silently_invalidates_and_new_check_supersedes_pending_notice() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path();
    let file = cwd.join("test_a.py");
    fs::write(&file, "pass").unwrap();
    let mut t = EvidenceTracker::default();
    let args = json!({"command":"pytest test_a.py"});
    check(&mut t, cwd, args.clone(), false);
    t.commit_feedback();
    fs::write(&file, "pass # edited").unwrap();
    t.record_tool_result("edit", &json!({"path":"test_a.py"}), false, "ok", cwd);
    assert_eq!(t.sorted_checks()[0].validity, Validity::Stale);
    assert!(t.live_status_line().is_none());
    check(&mut t, cwd, args.clone(), false);
    t.commit_feedback();
    fs::remove_file(&file).unwrap();
    assert!(t.refresh_current(cwd));
    assert!(t.live_status_line().unwrap().contains("Earlier pass"));
    fs::write(&file, "assert False").unwrap();
    check(&mut t, cwd, args, true);
    assert!(t.live_status_line().is_none());
    assert_eq!(t.sorted_checks()[0].passed, Some(false));
}

#[test]
fn late_background_pass_never_replaces_foreground_failure() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path();
    let mut t = EvidenceTracker::default();
    check(&mut t, cwd, json!({"command":"pytest"}), true);
    t.commit_feedback();
    let job = json!({"id":"older","command":"pytest","status":"completed",
        "exit_code":0,"tail":"5 passed"})
    .to_string();
    t.record_tool_result("bg_task", &json!({"action":"wait"}), false, &job, cwd);
    let records = t.sorted_checks();
    assert_eq!(records.len(), 2);
    assert_eq!(records[0].validity, Validity::Unknown);
    assert!(records[0].cmd.contains("[job older]"));
    assert_eq!(records[1].validity, Validity::Current);
    assert_eq!(records[1].passed, Some(false));
    assert!(t.live_status_line().is_none());
}

fn passed_python_project(cwd: &Path, cmd: &str) -> EvidenceTracker {
    fs::write(
        cwd.join("test_app.py"),
        "# open('NOTES.md') in a comment\ndef test_app(): assert True\n",
    )
    .unwrap();
    fs::write(cwd.join("pytest.ini"), "[pytest]\npythonpath = .\n").unwrap();
    let mut t = EvidenceTracker::default();
    check(&mut t, cwd, json!({"command":cmd}), false);
    assert_eq!(t.sorted_checks()[0].validity, Validity::Current);
    t.commit_feedback();
    t
}

#[test]
fn new_markdown_is_quiet_but_does_not_preserve_or_blind_a_pass() {
    for cmd in ["pytest -q", "python3 -m pytest -q && git diff --check"] {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path();
        let mut t = passed_python_project(cwd, cmd);
        for name in ["NOTES.md", "another.MD"] {
            fs::write(cwd.join(name), "notes").unwrap();
            assert!(t.refresh_current(cwd));
            assert!(t.live_status_line().is_none());
            assert_eq!(t.sorted_checks()[0].validity, Validity::Unknown);
            assert!(
                t.delivery_snapshot_line()
                    .unwrap()
                    .contains("0 check pass(es)")
            );
            t.commit_feedback();
        }
        fs::write(cwd.join("test_app.py"), "assert False").unwrap();
        assert!(t.refresh_current(cwd));
        assert!(t.live_status_line().unwrap().contains("test_app.py"));
        t.commit_feedback();
        assert!(!t.has_current_checks());
    }
}

#[test]
fn new_note_does_not_hide_a_simultaneous_source_change_or_missing_baseline() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path();
    let mut t = passed_python_project(cwd, "pytest -q");
    fs::write(cwd.join("A.md"), "notes").unwrap();
    fs::write(cwd.join("test_app.py"), "assert False").unwrap();
    t.refresh_current(cwd);
    assert!(t.live_status_line().unwrap().contains("test_app.py"));
    let mut t = passed_python_project(cwd, "pytest -q");
    fs::write(cwd.join("B.md"), "more notes").unwrap();
    t.refresh_current(cwd);
    assert!(t.live_status_line().is_none());
    t.workspace = None;
    t.refresh_current(cwd);
    assert!(
        t.live_status_line()
            .unwrap()
            .contains("missing workspace baseline")
    );
}

#[test]
fn risky_document_changes_keep_the_notice() {
    for (file, content) in [
        (
            "app.py",
            "from pathlib import Path\nassert not Path('NOTES.md').exists()",
        ),
        ("app.py", "data = open(name).read()"),
        ("app.py", "doc = 'NOTES.md'"),
        ("app.py", "def broken("),
        ("conftest.py", ""),
        ("pytest.ini", "[pytest]\naddopts = --doctest-glob=*.md"),
        ("NOTES.md", "old"),
        ("pyproject.toml", "[tool.pytest.ini_options]"),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path();
        fs::write(cwd.join(file), content).unwrap();
        let mut t = passed_python_project(cwd, "pytest -q");
        if file == "pytest.ini" {
            fs::write(cwd.join(file), content).unwrap();
            check(&mut t, cwd, json!({"command":"pytest -q"}), false);
            t.commit_feedback();
        }
        fs::write(cwd.join("NOTES.md"), "new note").unwrap();
        t.refresh_current(cwd);
        assert!(t.live_status_line().unwrap().contains("NOTES.md"), "{file}");
    }
}

#[test]
fn note_exception_is_specific_to_each_check_and_never_applies_during_execution() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path();
    let mut t = passed_python_project(cwd, "pytest -q");
    check(
        &mut t,
        cwd,
        json!({"command":"pytest --doctest-glob=*.md"}),
        false,
    );
    t.commit_feedback();
    fs::write(cwd.join("A.md"), "new").unwrap();
    t.refresh_current(cwd);
    let notice = t.live_status_line().unwrap();
    assert!(notice.contains("--doctest-glob") && !notice.contains("pytest -q"));
    t.commit_feedback();
    let args = json!({"command":"pytest -q"});
    t.before_shell(&args, cwd);
    fs::write(cwd.join("B.md"), "new").unwrap();
    t.record_tool_result("bash", &args, false, "1 passed", cwd);
    assert!(t.live_status_line().unwrap().contains("during check:"));
}

#[test]
fn applied_edit_distinguishes_command_errors_from_check_failures() {
    let output = "Traceback\nKeyError: 'Weight'";
    for (cmd, code, interruption, rows, status) in [
        (
            "python3 check_tariffs.py",
            Some(1),
            None,
            vec![],
            COMMAND_FAILED,
        ),
        (
            "python3 check_tariffs.py",
            None,
            Some("timed_out"),
            vec![],
            COMMAND_TIMEOUT,
        ),
        (
            "set -o pipefail\npython3 check_tariffs.py; cut -c1 report",
            Some(0),
            None,
            vec![vec![1], vec![0]],
            EARLIER_NONZERO,
        ),
        ("python3 check_tariffs.py", Some(0), None, vec![], "exit 0"),
    ] {
        let p = ProcessStatus::new(cmd, code, None, interruption, rows, output);
        let text = verified_edit_output(p.failed(), Some(&p), output, "diff");
        assert!(
            text.starts_with(&format!("Edits applied. Verification {status} (")),
            "{text}"
        );
        assert_eq!(split_verification(&text), Some((output, "diff")));
    }
    assert_eq!(
        split_verification("Edits applied. Verification failed (1 bytes)\nx\ndiff"),
        Some(("x", "diff"))
    );
}

#[test]
fn process_status_bounds_large_pipeline_loops_and_preserves_failures() {
    let mut rows = vec![vec![0, 0]; 100];
    rows[50] = vec![0, 1];
    let p = ProcessStatus::new(
        "for f in *; do file $f | grep -q x; done",
        Some(0),
        None,
        None,
        rows,
        "ok\n",
    );
    assert_eq!(p.pipelines.len(), 16);
    assert_eq!(p.pipelines_omitted, 84);
    assert!(p.pipelines.contains(&vec![0, 1]), "{:?}", p.pipelines);
    let annotated = p.annotate("ok\n".into());
    assert!(
        annotated.contains("\"pipelines_omitted\":84"),
        "{annotated}"
    );
    assert!(
        annotated.len() < 400,
        "header must stay compact: {annotated}"
    );

    // Small pipeline lists stay byte-identical without pipelines_omitted.
    let small = ProcessStatus::new("a | b", Some(0), None, None, vec![vec![0, 1]], "ok\n");
    assert_eq!(small.pipelines_omitted, 0);
    let small_annotated = small.annotate("ok\n".into());
    assert!(
        small_annotated.starts_with(
            "[process {\"exit_code\":0,\"pipelines\":[[0,1]],\"verification\":null}]\n"
        ),
        "{small_annotated}"
    );
}

#[test]
fn boundary_feedback_deduplicates_repeated_targets_and_alerts_on_new_targets() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("repo");
    fs::create_dir_all(&root).unwrap();
    let scratch_a = tmp.path().join("scratch_a");
    let scratch_b = tmp.path().join("scratch_b");
    let cmd_a = json!({"command": format!("mkdir -p '{}'", scratch_a.display())});
    let cmd_b = json!({"command": format!("mkdir -p '{}'", scratch_b.display())});

    let mut t = EvidenceTracker::default();
    let ev1 = detect_boundary_event("bash", &cmd_a, false, &root).unwrap();
    t.record_boundary_event(ev1);
    let first = t.live_status_line().unwrap();
    assert!(first.contains("scratch_a"), "{first}");
    // Rendering without commit must not consume the notice.
    assert!(t.live_status_line().unwrap().contains("scratch_a"));
    t.commit_feedback();
    assert!(t.live_status_line().is_none());

    // Repeated writes to the same target are recorded for audit, but do not spam live feedback.
    let ev2 = detect_boundary_event("bash", &cmd_a, false, &root).unwrap();
    t.record_boundary_event(ev2);
    assert!(t.live_status_line().is_none());
    t.commit_feedback();

    // A new outside target still triggers an immediate notice.
    let ev3 = detect_boundary_event("bash", &cmd_b, false, &root).unwrap();
    t.record_boundary_event(ev3);
    let second = t.live_status_line().unwrap();
    assert!(
        second.contains("scratch_b") && !second.contains("scratch_a"),
        "{second}"
    );
}
