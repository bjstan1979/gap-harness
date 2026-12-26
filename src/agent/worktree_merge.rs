use super::{run_git, run_git_with_identity};
use std::path::Path;

pub(super) fn ensure_idle(dir: &Path) -> anyhow::Result<()> {
    for marker in [
        "MERGE_HEAD",
        "MERGE_AUTOSTASH",
        "CHERRY_PICK_HEAD",
        "REVERT_HEAD",
        "REBASE_HEAD",
        "rebase-apply",
        "rebase-merge",
        "sequencer",
        "BISECT_START",
        "index.lock",
        "SQUASH_MSG",
    ] {
        match dir.join(marker).symlink_metadata() {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => (),
            Err(e) => anyhow::bail!("cannot check {marker}: {e}"),
            Ok(_) => {
                anyhow::bail!("Git operation in progress ({marker})");
            }
        }
    }
    Ok(())
}

/// Called under GIT_MERGE_LOCK. The error flag denotes an observed index conflict,
/// not merely a non-zero exit from git merge.
pub(super) fn merge_parent(
    repo: &Path,
    expected_head: &str,
    worker: &str,
    cancelled: impl Fn() -> bool,
) -> Result<(), (bool, String)> {
    let git = |args: &[&str]| run_git(repo, args).map_err(|e| (false, e.to_string()));
    if !matches!(expected_head.len(), 40 | 64)
        || !expected_head.bytes().all(|b| b.is_ascii_hexdigit())
    {
        return Err((false, "Expected a full worker commit ID".into()));
    }
    let target = git(&[
        "rev-parse",
        "--verify",
        &format!("{expected_head}^{{commit}}"),
    ])?;
    if !target.eq_ignore_ascii_case(expected_head) {
        return Err((
            false,
            "Worker ID does not identify a commit directly".into(),
        ));
    }

    // .git may be a gitfile; operation state belongs to the individual worktree.
    let dir = git(&["rev-parse", "--absolute-git-dir"])?;
    let dir = Path::new(&dir);
    let parent = git(&["rev-parse", "--verify", "HEAD"])?;
    ensure_idle(dir).map_err(|e| (false, format!("Parent {e}")))?;
    // Git itself protects unrelated unstaged edits. Never include an existing index
    // change in our merge, or reset an unrelated edit on conflict.
    let pristine = git(&["status", "--porcelain", "--untracked-files=no"])?.is_empty();
    if !git(&["diff", "--cached", "--name-only", "HEAD", "--"])?.is_empty() {
        return Err((false, "Parent has staged changes".into()));
    }
    if cancelled() {
        return Err((false, "Merge cancelled".into()));
    }
    let message = format!(
        "Merge subagent worker '{worker}' [{}]",
        uuid::Uuid::new_v4()
    );
    let Err(err) = run_git_with_identity(
        repo,
        &[
            "merge",
            "--no-ff",
            "--no-autostash",
            "--no-overwrite-ignore",
            "-m",
            &message,
            &target,
        ],
    ) else {
        return Ok(());
    };

    // Never abort a pre-existing or unrelated operation, even on ordinary Git
    // rejection. A hook failure can leave our merge open without conflicts.
    let conflict = !git(&["ls-files", "--unmerged"])?.is_empty();
    let mut detail = err.to_string();
    if pristine
        && std::fs::read_to_string(dir.join("MERGE_MSG")).is_ok_and(|s| s.starts_with(&message))
        && std::fs::read_to_string(dir.join("MERGE_HEAD")).is_ok_and(|s| s.trim() == target)
        && git(&["rev-parse", "HEAD"]).is_ok_and(|s| s == parent)
        && git(&["rev-parse", "ORIG_HEAD"]).is_ok_and(|s| s == parent)
    {
        if let Err(abort) = run_git(repo, &["merge", "--abort"]) {
            detail.push_str(&format!("; merge cleanup failed: {abort}"));
        }
    } else if dir.join("MERGE_HEAD").exists() {
        detail.push_str("; merge left in place: check the parent repository manually");
    }
    Err((conflict, detail))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn commit(repo: &Path, text: &str) -> String {
        fs::write(repo.join("file"), text).unwrap();
        run_git(repo, &["add", "file"]).unwrap();
        run_git_with_identity(repo, &["commit", "-m", text]).unwrap();
        run_git(repo, &["rev-parse", "HEAD"]).unwrap()
    }

    fn setup() -> (tempfile::TempDir, String) {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path();
        run_git(repo, &["init", "-q"]).unwrap();
        run_git(repo, &["config", "commit.gpgsign", "false"]).unwrap();
        let base = commit(repo, "base");
        let target = commit(repo, "worker");
        run_git(repo, &["checkout", "--detach", &base]).unwrap();
        (tmp, target)
    }

    #[test]
    fn preserves_existing_merge_in_linked_worktree() {
        let (tmp, target) = setup();
        run_git(
            tmp.path(),
            &["worktree", "add", "--detach", "linked", "HEAD"],
        )
        .unwrap();
        let linked = tmp.path().join("linked");
        run_git_with_identity(&linked, &["merge", "--no-ff", "--no-commit", &target]).unwrap();
        // Even a clean index must not be taken as proof of no operation.
        run_git(
            &linked,
            &["restore", "--source=HEAD", "--staged", "--worktree", "file"],
        )
        .unwrap();
        let state = || {
            let git_dir = run_git(&linked, &["rev-parse", "--absolute-git-dir"]).unwrap();
            let dir = Path::new(&git_dir);
            [
                dir.join("MERGE_HEAD"),
                dir.join("MERGE_MSG"),
                dir.join("HEAD"),
                dir.join("index"),
                linked.join("file"),
            ]
            .map(|path| fs::read(path).unwrap())
        };
        let before = state();
        let (conflict, reason) = merge_parent(&linked, &target, "worker", || false).unwrap_err();
        assert!(!conflict && reason.contains("MERGE_HEAD"));
        assert_eq!(state(), before);
        assert_eq!(
            run_git(&linked, &["rev-parse", "MERGE_HEAD"]).unwrap(),
            target
        );
    }

    #[test]
    fn refuses_operation_markers_and_staged_edits() {
        let (tmp, target) = setup();
        let repo = tmp.path();
        let head = run_git(repo, &["rev-parse", "HEAD"]).unwrap();
        for marker in [
            "CHERRY_PICK_HEAD",
            "REVERT_HEAD",
            "rebase-merge",
            "rebase-apply",
            "sequencer",
        ] {
            let path = repo.join(".git").join(marker);
            fs::write(&path, &target).unwrap();
            let (conflict, error) = merge_parent(repo, &target, "worker", || false).unwrap_err();
            assert!(!conflict && error.contains(marker), "{error}");
            assert_eq!(fs::read_to_string(&path).unwrap(), target);
            fs::remove_file(path).unwrap();
        }
        fs::write(repo.join("local"), "mine").unwrap();
        run_git(repo, &["add", "local"]).unwrap();
        assert!(
            !merge_parent(repo, &target, "worker", || false)
                .unwrap_err()
                .0
        );
        assert_eq!(run_git(repo, &["show", ":local"]).unwrap(), "mine");
        assert_eq!(run_git(repo, &["rev-parse", "HEAD"]).unwrap(), head);
    }

    #[test]
    fn conflict_restores_parent() {
        let (tmp, target) = setup();
        let repo = tmp.path();
        let parent = commit(repo, "parent");
        assert!(
            merge_parent(repo, &target, "worker", || false)
                .unwrap_err()
                .0
        );
        assert_eq!(run_git(repo, &["rev-parse", "HEAD"]).unwrap(), parent);
        assert!(
            run_git(repo, &["status", "--porcelain"])
                .unwrap()
                .is_empty()
        );
        assert!(!repo.join(".git/MERGE_HEAD").exists());
    }

    #[test]
    fn untracked_collision_is_not_a_conflict() {
        let (tmp, _) = setup();
        let repo = tmp.path();
        run_git(repo, &["rm", "file"]).unwrap();
        run_git_with_identity(repo, &["commit", "-m", "remove"]).unwrap();
        let target = commit(repo, "new");
        run_git(repo, &["checkout", "--detach", "HEAD^"]).unwrap();
        fs::write(repo.join("file"), "local").unwrap();
        assert!(
            !merge_parent(repo, &target, "worker", || false)
                .unwrap_err()
                .0
        );
        assert_eq!(fs::read_to_string(repo.join("file")).unwrap(), "local");
        assert!(!repo.join(".git/MERGE_HEAD").exists());
    }
}
