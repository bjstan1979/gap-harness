//! Bounded observations of the working directory, independent of Git status.
//! Metadata only. Never descend into symlinks or common generated trees.
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

#[derive(Debug, Clone, Copy)]
pub struct Limits {
    pub entries: usize,
    pub budget: Duration,
}

/// Evidence scans run around every check, so they must stay unnoticeable.
const EVIDENCE: Limits = Limits {
    entries: 8192,
    budget: Duration::from_millis(80),
};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Stamp {
    len: u64,
    modified: SystemTime,
    is_file: bool,
    #[cfg(unix)]
    identity: (u64, u64, i64, i64, u32),
}

#[derive(Debug, Default, Clone, Serialize, Deserialize)]
pub struct Workspace {
    files: BTreeMap<PathBuf, Stamp>,
    pub partial: bool,
}

impl Stamp {
    pub fn of(meta: &fs::Metadata) -> Option<Self> {
        #[cfg(unix)]
        use std::os::unix::fs::MetadataExt;
        Some(Self {
            len: meta.len(),
            modified: meta.modified().ok()?,
            is_file: meta.file_type().is_file(),
            #[cfg(unix)]
            identity: (
                meta.dev(),
                meta.ino(),
                meta.ctime(),
                meta.ctime_nsec(),
                meta.mode(),
            ),
        })
    }
}

impl Workspace {
    pub fn iter(&self) -> impl Iterator<Item = (&Path, &Stamp)> {
        self.files
            .iter()
            .map(|(path, stamp)| (path.as_path(), stamp))
    }

    pub(super) fn is_regular(&self, path: &Path) -> bool {
        self.files.get(path).is_some_and(|stamp| stamp.is_file)
    }

    pub fn contains(&self, path: &Path) -> bool {
        self.files.contains_key(path)
    }

    pub fn capture(root: &Path, skip: &HashSet<PathBuf>) -> Self {
        Self::capture_within(root, EVIDENCE, skip)
    }

    /// `skip` holds directories relative to `root`.
    pub fn capture_within(root: &Path, limits: Limits, skip: &HashSet<PathBuf>) -> Self {
        let mut result = Self::default();
        let start = Instant::now();
        let mut dirs = vec![PathBuf::new()];
        let mut remaining = limits.entries;
        while let Some(dir) = dirs.pop() {
            let Ok(entries) = fs::read_dir(root.join(&dir)) else {
                result.partial = true;
                continue;
            };
            for entry in entries {
                if remaining == 0 || start.elapsed() >= limits.budget {
                    result.partial = true;
                    return result;
                }
                remaining -= 1;
                let Ok(entry) = entry else {
                    result.partial = true;
                    continue;
                };
                let path = dir.join(entry.file_name());
                let Ok(meta) = entry.metadata() else {
                    result.partial = true;
                    continue;
                };
                if meta.is_dir() {
                    let name = entry.file_name();
                    let is_skipped_dir = matches!(
                        name.to_str(),
                        Some(
                            ".git"
                                | "node_modules"
                                | ".venv"
                                | "__pycache__"
                                | ".pytest_cache"
                                | ".mypy_cache"
                                | ".ruff_cache"
                                | ".tox"
                                | ".nox"
                        )
                    ) || (name.to_str() == Some("target")
                        && should_skip_target_dir(root, &dir, &path, skip))
                        || skip.contains(&path);
                    if !is_skipped_dir {
                        dirs.push(path);
                    }
                    continue;
                }
                match Stamp::of(&meta) {
                    Some(stamp) => {
                        result.files.insert(path, stamp);
                    }
                    None => result.partial = true,
                }
            }
        }
        result
    }

    pub fn changes<'a>(&'a self, next: &'a Self) -> impl Iterator<Item = &'a Path> {
        // An omitted entry in a partial scan is not evidence of deletion/addition.
        self.files
            .iter()
            .filter_map(move |(path, before)| match next.files.get(path) {
                Some(after) if before != after => Some(path.as_path()),
                None if !next.partial => Some(path.as_path()),
                _ => None,
            })
            .chain(next.files.keys().filter_map(move |path| {
                (!self.partial && !self.files.contains_key(path)).then_some(path.as_path())
            }))
    }
}

fn should_skip_target_dir(
    root: &Path,
    parent_rel: &Path,
    target_rel: &Path,
    skip: &HashSet<PathBuf>,
) -> bool {
    if skip.contains(target_rel) {
        return true;
    }
    if root.join(target_rel).join("CACHEDIR.TAG").is_file() {
        return true;
    }
    let parent_full = root.join(parent_rel);
    if parent_full.join("Cargo.toml").is_file()
        || parent_full.join("pom.xml").is_file()
        || parent_full.join("build.sbt").is_file()
    {
        return true;
    }
    parent_rel.as_os_str().is_empty() && !root.join(".git").exists()
}
