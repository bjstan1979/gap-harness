//! Isolation tests. Both the repository and the linked checkout live under TempDir,
//! including the cases that deliberately refuse cleanup.
use super::*;
use std::fs;

fn fixture() -> (tempfile::TempDir, WorktreeHandle) {
    let tmp = tempfile::tempdir().unwrap();
    let repo_root = tmp.path().join("parent");
    fs::create_dir(&repo_root).unwrap();
    run_git(&repo_root, &["init", "-q"]).unwrap();
    run_git(&repo_root, &["config", "commit.gpgsign", "false"]).unwrap();
    run_git_with_identity(&repo_root, &["commit", "--allow-empty", "-qm", "base"]).unwrap();
    let base_commit = full_head(&repo_root).unwrap();
    let path = tmp.path().join("worker");
    let branch = "test/worker".to_owned();
    run_git(
        &repo_root,
        &[
            "worktree",
            "add",
            "-b",
            &branch,
            path.to_str().unwrap(),
            "HEAD",
        ],
    )
    .unwrap();
    let git_dir = linked_git_dir(&path).unwrap();
    (
        tmp,
        WorktreeHandle {
            cwd_prefix: Default::default(),
            parent_ref: parent_branch(&repo_root).unwrap(),
            repo_root,
            path,
            branch,
            base_commit,
            git_dir,
        },
    )
}

fn verify_retained(wt: &WorktreeHandle, info: &Value) {
    assert_eq!(info["worktree_path"], json!(wt.path));
    assert_eq!(info["branch"], wt.branch);
    assert_eq!(info["cleaned_up"], false);
    assert!(wt.path.exists());
    assert_eq!(full_head(&wt.repo_root).unwrap(), wt.base_commit);
    assert!(!wt.repo_root.join("draft").exists());
    assert_eq!(
        run_git(&wt.repo_root, &["rev-parse", &wt.branch]).unwrap(),
        wt.base_commit
    );
}

#[test]
fn failed_probes_and_locked_removal_keep_checkout() {
    let (_tx, rx) = watch::channel(false);
    for fault in ["status", "HEAD", "remove", "detached"] {
        let (_tmp, wt) = fixture();
        match fault {
            "status" => fs::write(wt.git_dir.join("index"), "broken index").unwrap(),
            "HEAD" => {
                // Make the ref unreadable while the symbolic branch name is unchanged.
                let head = wt.repo_root.join(".git/refs/heads/test/worker");
                fs::write(head, "0000000000000000000000000000000000000001\n").unwrap();
            }
            "remove" => {
                run_git(
                    &wt.repo_root,
                    &["worktree", "lock", wt.path.to_str().unwrap()],
                )
                .unwrap();
            }
            _ => {
                run_git(&wt.path, &["checkout", "--detach", "HEAD"]).unwrap();
            }
        }
        let (info, pending, _) =
            finalize_worktree(&wt, "worker", true, RunStatus::Completed, &rx, &rx);
        assert!(pending.is_none(), "{info}");
        assert!(info["error"].is_string(), "{info}");
        if fault == "status" || fault == "remove" {
            assert!(info["error"].as_str().unwrap().contains(fault), "{info}");
        }
        if fault == "HEAD" {
            assert!(
                info["error"].as_str().unwrap().contains("rev-parse"),
                "{info}"
            );
            assert!(wt.path.is_dir());
            assert_eq!(
                run_git(&wt.path, &["symbolic-ref", "HEAD"]).unwrap(),
                "refs/heads/test/worker"
            );
        } else {
            verify_retained(&wt, &info);
        }
    }
}

#[test]
fn incomplete_workers_keep_uncommitted_artifacts_even_with_auto_merge() {
    let (_tmp, wt) = fixture();
    fs::write(wt.path.join("draft"), "partial").unwrap();
    let (_tx, rx) = watch::channel(false);
    for status in [
        RunStatus::Failed,
        RunStatus::Cancelled,
        RunStatus::BudgetExhausted,
        RunStatus::Interrupted,
        RunStatus::Running,
        RunStatus::Completed,
    ] {
        let (_parent, parent) = watch::channel(status == RunStatus::Completed);
        let (info, pending, _) = finalize_worktree(&wt, "worker", true, status, &rx, &parent);
        assert!(pending.is_none());
        verify_retained(&wt, &info);
        assert_eq!(
            run_git(&wt.path, &["status", "--porcelain"]).unwrap(),
            "?? draft"
        );
    }
}

fn ready(wt: &WorktreeHandle, rx: &watch::Receiver<bool>) -> AsyncWorkerOutcome {
    fs::write(wt.path.join("draft"), "ready").unwrap();
    let (info, pending_merge, _) =
        finalize_worktree(wt, "worker", true, RunStatus::Completed, rx, rx);
    assert!(pending_merge.is_some(), "{info}");
    AsyncWorkerOutcome {
        result: json!({"status":"completed", "worktree":info}),
        pending_merge,
        pending_verify: None,
        elapsed_s: 0.1,
    }
}

#[test]
fn deferred_merge_rechecks_run_status_and_current_turn() {
    let (_tmp, wt) = fixture();
    let (_tx, rx) = watch::channel(false);
    let outcome = ready(&wt, &rx);
    for status in [
        "failed",
        "cancelled",
        "budget_exhausted",
        "interrupted",
        "completed",
    ] {
        let mut o = outcome.clone();
        o.result["status"] = json!(status);
        let (_tx, current) = watch::channel(status == "completed");
        let mut graph_unit = o.clone();
        assert!(!settle_graph_unit(
            &mut graph_unit,
            true,
            &ChannelHub::new(),
            &current
        ));
        assert_eq!(graph_unit.result["worktree"]["auto_merged"], false);
        let result: Value = serde_json::from_str(
            &finalize_outcomes(vec![o], &ChannelHub::new(), &current).unwrap(),
        )
        .unwrap();
        assert_eq!(result["worktree"]["auto_merged"], false);
        assert_eq!(full_head(&wt.repo_root).unwrap(), wt.base_commit);
        assert!(wt.path.join("draft").is_file());
    }
}

#[tokio::test]
async fn async_wait_and_reactive_wakeup_reject_cancelled_pending_merges() {
    for explicit in [true, false] {
        let (_tmp, wt) = fixture();
        let hub = ChannelHub::new();
        let rx = hub.register_worker("id".into(), "worker".into(), "worker".into(), "test".into());
        hub.complete_worker("id", ready(&wt, &rx));
        hub.cancel_workers(None);
        let (_tx, mut current) = watch::channel(false);
        let (mut outcomes, _) = hub
            .wait_workers(None, explicit, 1, &mut current)
            .await
            .unwrap();
        let mut o = outcomes.pop().unwrap();
        assert!(!apply_pending_merge(
            &mut o.result,
            o.pending_merge.unwrap(),
            &hub,
            &current
        ));
        assert_eq!(o.result["status"], "cancelled");
        assert_eq!(full_head(&wt.repo_root).unwrap(), wt.base_commit);
        assert!(wt.path.join("draft").is_file());
    }
}

#[tokio::test]
async fn aborted_turn_discards_pending_merge_but_preserves_draft() {
    let (_tmp, wt) = fixture();
    let hub = ChannelHub::new();
    let rx = hub.register_worker("id".into(), "worker".into(), "worker".into(), "test".into());
    hub.complete_worker("id", ready(&wt, &rx));
    hub.cancel_all_workers();
    assert!(*rx.borrow());
    let (_tx, mut current) = watch::channel(false);
    let (outcomes, _) = hub
        .wait_workers(None, false, 1, &mut current)
        .await
        .unwrap();
    assert!(outcomes.is_empty());
    assert_eq!(full_head(&wt.repo_root).unwrap(), wt.base_commit);
    assert!(wt.path.join("draft").is_file());
}

#[test]
fn changed_worker_head_is_not_merged_and_cleanup_errors_are_not_success() {
    for drift in [true, false] {
        let (_tmp, wt) = fixture();
        let (_tx, rx) = watch::channel(false);
        let mut o = ready(&wt, &rx);
        if drift {
            run_git_with_identity(&wt.path, &["commit", "--allow-empty", "-qm", "late"]).unwrap();
        } else {
            run_git(
                &wt.repo_root,
                &["worktree", "lock", wt.path.to_str().unwrap()],
            )
            .unwrap();
        }
        let ok = apply_pending_merge(
            &mut o.result,
            o.pending_merge.unwrap(),
            &ChannelHub::new(),
            &rx,
        );
        let info = &o.result["worktree"];
        assert_eq!(ok, !drift, "{info}");
        assert_eq!(info["cleaned_up"], false);
        assert!(
            info[if drift {
                "merge_error"
            } else {
                "cleanup_error"
            }]
            .is_string()
        );
        assert_eq!(wt.repo_root.join("draft").exists(), !drift);
        assert!(wt.path.join("draft").is_file());
    }
}

#[test]
fn refuses_to_merge_into_a_different_parent_branch() {
    let (_tmp, wt) = fixture();
    let (_tx, rx) = watch::channel(false);
    let mut o = ready(&wt, &rx);
    run_git(&wt.repo_root, &["checkout", "-qb", "unrelated"]).unwrap();
    assert!(!apply_pending_merge(
        &mut o.result,
        o.pending_merge.unwrap(),
        &ChannelHub::new(),
        &rx
    ));
    assert_eq!(full_head(&wt.repo_root).unwrap(), wt.base_commit);
    assert!(wt.path.join("draft").is_file());
}

#[cfg(unix)]
#[test]
fn worktree_parent_is_private_and_refuses_redirects() {
    use std::os::unix::fs::{PermissionsExt, symlink};
    let tmp = tempfile::tempdir().unwrap();
    let root = worktree_parent(tmp.path()).unwrap();
    assert_eq!(fs::metadata(&root).unwrap().permissions().mode() & 0o077, 0);
    fs::set_permissions(&root, fs::Permissions::from_mode(0o755)).unwrap();
    assert!(worktree_parent(tmp.path()).is_err());
    fs::remove_dir(&root).unwrap();
    symlink(tmp.path(), &root).unwrap();
    assert!(worktree_parent(tmp.path()).is_err());
}
