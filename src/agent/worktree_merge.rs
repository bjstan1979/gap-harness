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

// Git 2.43's ort strategy can overwrite ignored files even with
// --no-overwrite-ignore. Inspect the merged tree (including inferred renames)
// before allowing Git to touch the index or working tree.
fn check_merge_destinations(repo: &Path, parent: &str, target: &str) -> Result<(), (bool, String)> {
    let preview = super::git_command(repo)
        .args(["merge-tree", "--write-tree", parent, target])
        .output()
        .map_err(|e| (false, e.to_string()))?;
    if !preview.status.success() {
        let conflict = preview.status.code() == Some(1);
        return Err((
            conflict,
            format!(
                "git merge-tree failed (auto-merge requires Git 2.38+): {}{}",
                String::from_utf8_lossy(&preview.stderr),
                String::from_utf8_lossy(&preview.stdout)
            ),
        ));
    }
    let tree = std::str::from_utf8(&preview.stdout)
        .ok()
        .and_then(|s| s.lines().next())
        .filter(|id| id.len() == parent.len() && id.bytes().all(|b| b.is_ascii_hexdigit()))
        .ok_or_else(|| (false, "Invalid git merge-tree result".into()))?;
    let changes = run_git(
        repo,
        &[
            "diff",
            "--no-renames",
            "--diff-filter=AD",
            "--name-status",
            "-z",
            parent,
            tree,
            "--",
        ],
    )
    .map_err(|e| (false, e.to_string()))?;
    let mut fields = changes.split_terminator('\0');
    let mut added = Vec::new();
    let mut deleted = std::collections::HashSet::new();
    while let Some(status) = fields.next() {
        let name = fields
            .next()
            .ok_or_else(|| (false, "Incomplete merge preview".to_owned()))?;
        if status == "D" {
            deleted.insert(repo.join(name));
        } else {
            added.push(name);
        }
    }
    for name in added {
        let mut path = repo.to_owned();
        let mut parts = Path::new(name).components().peekable();
        while let Some(part) = parts.next() {
            path.push(part);
            match path.symlink_metadata() {
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => break,
                Err(e) => return Err((false, format!("Cannot inspect {}: {e}", path.display()))),
                Ok(meta) if meta.is_dir() && parts.peek().is_some() => continue,
                Ok(meta) if !meta.is_dir() && deleted.contains(&path) => break,
                Ok(meta) if meta.is_dir() && deleted.iter().any(|p| p.starts_with(&path)) => {
                    // Without exclude rules, --others includes ignored files too.
                    let others = run_git(
                        repo,
                        &[
                            "--literal-pathspecs",
                            "ls-files",
                            "--others",
                            "-z",
                            "--",
                            name,
                        ],
                    )
                    .map_err(|e| (false, e.to_string()))?;
                    if others.is_empty() {
                        break;
                    }
                    return Err((
                        false,
                        format!(
                            "Merge would overwrite untracked files in {}",
                            path.display()
                        ),
                    ));
                }
                Ok(_) => {
                    return Err((
                        false,
                        format!(
                            "Merge would overwrite existing parent path: {}",
                            path.display()
                        ),
                    ));
                }
            }
        }
    }
    Ok(())
}

/// Called under GIT_MERGE_LOCK. The flag denotes a conflict in the preview
/// or index, not merely a non-zero exit from git merge.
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
    check_merge_destinations(repo, &parent, &target)?;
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
    fn clean_tracked_file_and_directory_can_replace_each_other() {
        let (tmp, _) = setup();
        let repo = tmp.path();
        let base = run_git(repo, &["rev-parse", "HEAD"]).unwrap();
        fs::remove_file(repo.join("file")).unwrap();
        fs::create_dir(repo.join("file")).unwrap();
        fs::write(repo.join("file/sub"), "data").unwrap();
        run_git(repo, &["add", "-A"]).unwrap();
        run_git_with_identity(repo, &["commit", "-m", "directory"]).unwrap();
        let tree = run_git(repo, &["rev-parse", "HEAD"]).unwrap();
        run_git(repo, &["checkout", "--detach", &base]).unwrap();
        merge_parent(repo, &tree, "worker", || false).unwrap();
        assert!(repo.join("file/sub").is_file());
        run_git(repo, &["rm", "-r", "file"]).unwrap();
        let target = commit(repo, "back");
        run_git(repo, &["checkout", "--detach", &tree]).unwrap();
        fs::write(repo.join("file/extra"), "private").unwrap();
        assert!(merge_parent(repo, &target, "worker", || false).is_err());
        fs::remove_file(repo.join("file/extra")).unwrap();
        merge_parent(repo, &target, "worker", || false).unwrap();
        assert!(repo.join("file").is_file());
    }

    #[test]
    fn ignored_parent_data_survives_worker_merge() {
        for (local, incoming) in [
            ("private", "private"),
            ("private/file", "private"),
            ("private", "private/file"),
        ] {
            let (tmp, _) = setup();
            let repo = tmp.path();
            fs::write(repo.join(".gitignore"), "private\n").unwrap();
            run_git(repo, &["add", ".gitignore"]).unwrap();
            let base = commit(repo, "ignore");
            fs::create_dir_all(repo.join(incoming).parent().unwrap()).unwrap();
            fs::write(repo.join(incoming), "worker").unwrap();
            run_git(repo, &["add", "-f", incoming]).unwrap();
            let target = commit(repo, "incoming");
            run_git(repo, &["checkout", "--detach", &base]).unwrap();
            fs::create_dir_all(repo.join(local).parent().unwrap()).unwrap();
            fs::write(repo.join(local), "parent").unwrap();
            let result = merge_parent(repo, &target, "worker", || false);
            assert_eq!(fs::read(repo.join(local)).unwrap(), b"parent");
            assert!(result.is_err());
            assert_eq!(run_git(repo, &["rev-parse", "HEAD"]).unwrap(), base);
            assert!(!repo.join(".git/MERGE_HEAD").exists());
        }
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
