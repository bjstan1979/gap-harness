use super::git_command;
use anyhow::{Context, Result, ensure};
use std::{collections::HashSet, fs, path::Path};

fn is_link(meta: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
        if meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return true;
        }
    }
    meta.is_symlink()
}

// Include the index (even new staged files) and HEAD (even staged deletions).
// Keep paths byte-exact on Unix; also protect case variants on insensitive volumes.
fn protected_paths(root: &Path) -> Result<HashSet<Vec<u8>>> {
    let output = git_command(root)
        .args(["ls-files", "--cached", "--with-tree=HEAD", "-z"])
        .output()?;
    ensure!(
        output.status.success(),
        "cannot identify tracked paths for cache cleanup: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(output
        .stdout
        .split(|&b| b == 0)
        .filter(|name| !name.is_empty())
        .map(|name| name.to_ascii_lowercase())
        .collect())
}

fn generated(cache: &Path, file: &Path) -> bool {
    let Ok(relative) = file.strip_prefix(cache) else {
        return false;
    };
    if cache.ends_with("__pycache__") {
        return relative.components().count() == 1
            && matches!(
                relative.extension().and_then(|s| s.to_str()),
                Some("pyc" | "pyo")
            );
    }
    [
        "CACHEDIR.TAG",
        ".gitignore",
        "README.md",
        "v/cache/nodeids",
        "v/cache/lastfailed",
        "v/cache/stepwise",
    ]
    .iter()
    .any(|name| relative == Path::new(name))
}

/// Only unlink known regular cache files. Never recursively remove a directory:
/// unknown contents, nested repositories and links must survive cleanup.
pub(super) fn clean_transient_worktree_artifacts(root: &Path) -> Result<()> {
    let meta = fs::symlink_metadata(root)?;
    ensure!(
        meta.is_dir() && !is_link(&meta),
        "unsafe cache cleanup root"
    );
    let marker = fs::symlink_metadata(root.join(".git")).context("missing worktree marker")?;
    ensure!(!is_link(&marker), "unsafe worktree marker");
    let protected = protected_paths(root)?;
    let mut stack = vec![(root.to_owned(), None, Vec::<u8>::new())];
    let mut dirs = Vec::new();
    while let Some((dir, cache, prefix)) = stack.pop() {
        if is_link(&fs::symlink_metadata(&dir)?) {
            continue;
        }
        if dir != root {
            match fs::symlink_metadata(dir.join(".git")) {
                Ok(_) => continue,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => (),
                Err(e) => return Err(e.into()),
            }
        }
        if cache.as_ref().is_some_and(|base: &std::path::PathBuf| {
            dir == *base || dir == base.join("v") || dir == base.join("v").join("cache")
        }) {
            dirs.push(dir.clone());
        }
        for entry in fs::read_dir(&dir)? {
            let entry = entry?;
            let name = entry.file_name();
            if name.eq_ignore_ascii_case(".git") {
                continue;
            }
            let mut key = prefix.clone();
            key.extend(name.as_encoded_bytes().iter().map(u8::to_ascii_lowercase));
            // Includes gitlinks, which may point to nested repositories.
            if protected.contains(&key) {
                continue;
            }
            let path = entry.path();
            let meta = fs::symlink_metadata(&path)?;
            if is_link(&meta) {
                continue;
            }
            if meta.is_dir() {
                let next = if name == "__pycache__" || name == ".pytest_cache" {
                    Some(path.clone())
                } else {
                    cache.clone()
                };
                key.push(b'/');
                stack.push((path, next, key));
            } else if meta.is_file() && cache.as_ref().is_some_and(|base| generated(base, &path)) {
                fs::remove_file(path)?;
            }
        }
    }
    for dir in dirs.into_iter().rev() {
        if is_link(&fs::symlink_metadata(&dir)?) {
            continue;
        }
        match fs::remove_dir(dir) {
            Ok(()) => (),
            Err(e) if e.kind() == std::io::ErrorKind::DirectoryNotEmpty => (),
            Err(e) => return Err(e.into()),
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(root: &Path, args: &[&str]) {
        assert!(
            git_command(root)
                .args([
                    "-c",
                    "user.name=test",
                    "-c",
                    "user.email=test@example.org",
                    "-c",
                    "commit.gpgsign=false"
                ])
                .args(args)
                .status()
                .unwrap()
                .success()
        );
    }

    fn repo() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        run(root, &["init", "-q"]);
        fs::create_dir(root.join("__pycache__")).unwrap();
        fs::write(root.join("__pycache__/base.pyc"), b"base").unwrap();
        run(root, &["add", "-f", "__pycache__/base.pyc"]);
        run(root, &["commit", "-qm", "base"]);
        dir
    }

    #[test]
    fn preserves_index_head_and_unknown_files() {
        let dir = repo();
        let root = dir.path();
        run(root, &["rm", "--cached", "-q", "__pycache__/base.pyc"]);
        for name in ["staged.pyc", "temp.pyc", "notes"] {
            fs::write(root.join("__pycache__").join(name), b"test").unwrap();
        }
        run(root, &["add", "-f", "__pycache__/staged.pyc"]);
        fs::create_dir_all(root.join("src/.pytest_cache/v/cache")).unwrap();
        fs::write(root.join("src/.pytest_cache/v/cache/nodeids"), b"[]").unwrap();
        clean_transient_worktree_artifacts(root).unwrap();
        for name in ["base.pyc", "staged.pyc", "notes"] {
            assert!(root.join("__pycache__").join(name).exists());
        }
        assert!(!root.join("__pycache__/temp.pyc").exists());
        assert!(!root.join("src/.pytest_cache").exists());
    }

    #[cfg(unix)]
    #[test]
    fn skips_linked_subtrees_and_cache_entries() {
        use std::os::unix::fs::symlink;
        let dir = repo();
        let other = tempfile::tempdir().unwrap();
        fs::create_dir(other.path().join("__pycache__")).unwrap();
        symlink(dir.path(), dir.path().join("loop")).unwrap();
        symlink(other.path(), dir.path().join(".pytest_cache")).unwrap();
        let victim = other.path().join("__pycache__/outside.pyc");
        fs::write(&victim, b"outside").unwrap();
        symlink(other.path(), dir.path().join("linked")).unwrap();
        let link = dir.path().join("__pycache__/linked.pyc");
        symlink(&victim, &link).unwrap();
        clean_transient_worktree_artifacts(dir.path()).unwrap();
        assert!(link.is_symlink());
        assert!(victim.exists());
        assert!(dir.path().join("loop").is_symlink());
        assert!(dir.path().join(".pytest_cache").is_symlink());
    }
}
