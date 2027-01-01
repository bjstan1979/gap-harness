pub(super) mod format;
pub(super) mod gap;
mod plan;
pub(super) mod receipt;
use anyhow::{Result, anyhow, bail};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::fs;
use std::io::{Read as _, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::{Mutex, MutexGuard};

pub(super) const MAX_EDIT_BYTES: u64 = 64 * 1024 * 1024;

#[derive(Debug, Clone)]
pub(super) struct FileView {
    hash: String,
    full: bool,
    // A write or inferred edit coverage is not a full read.
    read_full: bool,
    created_in_session: bool,
    /// Merged 1-based inclusive line intervals read without per-line truncation.
    ranges: Vec<(usize, usize)>,
}

/// Tracks SHA-256 hashes and read line coverage of files read or written in the
/// current session (stale-read guard borrowed from pi-agent-edit).
#[derive(Debug, Default)]
pub struct FileViewTracker {
    views: HashMap<PathBuf, FileView>,
    // Dormant until a real read authenticates both the canonical path and bytes.
    resumed: Vec<String>,
}

const MAX_LINE_STAMPS: usize = 64;

impl FileViewTracker {
    fn stamp(key: &Path, hash: &str) -> String {
        let mut h = Sha256::new();
        h.update(key.as_os_str().as_encoded_bytes());
        h.update(hash.as_bytes());
        h.finalize().iter().map(|b| format!("{b:02x}")).collect()
    }

    pub(super) fn line_stamps(&self) -> Vec<String> {
        // Bound journal growth. Omitted views simply require a normal reread.
        let mut known: Vec<_> = self.views.iter().filter(|(_, v)| v.full).collect();
        if known.len() > MAX_LINE_STAMPS {
            known.select_nth_unstable_by_key(MAX_LINE_STAMPS, |(path, _)| *path);
            known.truncate(MAX_LINE_STAMPS);
        }
        known
            .into_iter()
            .map(|(key, v)| Self::stamp(key, &v.hash))
            .collect()
    }

    pub(super) fn resume(stamps: &[String]) -> Self {
        Self {
            resumed: stamps.iter().take(MAX_LINE_STAMPS).cloned().collect(),
            ..Self::default()
        }
    }

    #[cfg(test)]
    pub fn record(&mut self, path: &Path, content: &[u8]) {
        let key = file_key(path);
        let created_in_session = self.views.get(&key).is_some_and(|v| v.created_in_session);
        self.views.insert(
            key,
            FileView {
                hash: sha256_hex(content),
                full: true,
                read_full: false,
                created_in_session,
                ranges: Vec::new(),
            },
        );
    }

    /// Record a complete, untruncated file already shown verbatim in the model's
    /// preloaded context (e.g. `<context_files>`), granting full-read coverage
    /// for both line edits and small-file `content` rewrites while preserving
    /// hash-based staleness detection.
    pub fn record_preloaded(&mut self, path: &Path, content: &[u8]) {
        let key = file_key(path);
        let hash = sha256_hex(content);
        let created_in_session = self.views.get(&key).is_some_and(|v| v.created_in_session);
        self.views.insert(
            key,
            FileView {
                hash,
                full: true,
                read_full: true,
                created_in_session,
                ranges: Vec::new(),
            },
        );
    }

    /// Record a freshly created file whose exact bytes were authored in this
    /// session. Unlike overwriting an unread existing file, this grants
    /// `read_full` and `created_in_session` so an immediate `content` rewrite
    /// does not require a reread.
    pub fn record_created(&mut self, path: &Path, content: &[u8]) {
        let key = file_key(path);
        self.views.insert(
            key,
            FileView {
                hash: sha256_hex(content),
                full: true,
                read_full: true,
                created_in_session: true,
                ranges: Vec::new(),
            },
        );
    }

    pub(super) fn record_rewritten(
        &mut self,
        path: &Path,
        content: &[u8],
        created_in_session: bool,
    ) {
        let key = file_key(path);
        self.views.insert(
            key,
            FileView {
                hash: sha256_hex(content),
                full: true,
                read_full: true,
                created_in_session,
                ranges: Vec::new(),
            },
        );
    }

    /// Record a post-verify hash for a file modified by an `edit`'s own `verify`
    /// command (for example `cargo fmt`). Clears line coverage because line
    /// numbers may have shifted, while keeping unique `oldText` edits working.
    pub fn record_post_verify(&mut self, path: &Path, content: &[u8]) {
        let key = file_key(path);
        let hash = sha256_hex(content);
        if self.views.get(&key).is_some_and(|v| v.hash == hash) {
            return;
        }
        let created_in_session = self.views.get(&key).is_some_and(|v| v.created_in_session);
        self.views.insert(
            key,
            FileView {
                hash,
                full: false,
                read_full: false,
                created_in_session,
                ranges: Vec::new(),
            },
        );
    }

    fn insert_snapshot(&mut self, path: &Path, view: FileView) {
        self.views.insert(file_key(path), view);
    }

    pub fn record_ranges(
        &mut self,
        path: &Path,
        content: &[u8],
        total_lines: usize,
        clean_ranges: &[(usize, usize)],
        is_complete_untruncated: bool,
    ) {
        if is_complete_untruncated {
            let key = file_key(path);
            let hash = sha256_hex(content);
            let created_in_session = self.views.get(&key).is_some_and(|v| v.created_in_session);
            self.views.insert(
                key,
                FileView {
                    hash,
                    full: true,
                    read_full: true,
                    created_in_session,
                    ranges: Vec::new(),
                },
            );
            return;
        }
        self.merge_ranges(path, content, total_lines, clean_ranges, true);
    }

    fn merge_ranges(
        &mut self,
        path: &Path,
        content: &[u8],
        total_lines: usize,
        clean_ranges: &[(usize, usize)],
        from_read: bool,
    ) {
        let hash = sha256_hex(content);
        let key = file_key(path);
        let restored = from_read
            && !self.resumed.is_empty()
            && !clean_ranges.is_empty()
            && !self.views.contains_key(&key)
            && self.resumed.contains(&Self::stamp(&key, &hash));
        let entry = self.views.entry(key).or_insert_with(|| FileView {
            hash: hash.clone(),
            full: restored || total_lines == 0,
            read_full: false,
            created_in_session: false,
            ranges: Vec::new(),
        });
        if entry.hash != hash {
            let created_in_session = entry.created_in_session;
            *entry = FileView {
                hash,
                full: total_lines == 0,
                read_full: false,
                created_in_session,
                ranges: Vec::new(),
            };
        }
        if entry.full {
            return;
        }
        for &(s, e) in clean_ranges {
            if s > 0 && s <= e {
                entry.ranges.push((s, e));
            }
        }
        entry.merge_coverage();
        if total_lines > 0 && entry.ranges.as_slice() == [(1, total_lines)] {
            entry.full = true;
            entry.ranges.clear();
        }
    }

    /// Why the current bytes are not what the model last saw, if they differ.
    #[cfg(test)]
    pub fn mismatch(&self, path: &Path, current_bytes: &[u8]) -> Option<&'static str> {
        match self.views.get(&file_key(path)) {
            None => Some("had not been read in the current context"),
            Some(seen) if seen.hash != sha256_hex(current_bytes) => {
                Some("had changed since you last saw it")
            }
            Some(seen) if !seen.full => Some("had only been partially read in the current context"),
            Some(_) => None,
        }
    }

    #[cfg(test)]
    pub fn is_fresh(&self, path: &Path, bytes: &[u8]) -> bool {
        self.mismatch(path, bytes).is_none()
    }

    pub(super) fn snapshot(&self, path: &Path) -> Option<FileView> {
        self.views.get(&file_key(path)).cloned()
    }

    pub fn clear(&mut self) {
        self.views.clear();
        self.resumed.clear();
    }

    /// Paths currently tracked in `views` that are outside `keep_paths`.
    pub(in crate::agent) fn invalidated_after_compaction(
        &self,
        keep_paths: &std::collections::HashSet<PathBuf>,
    ) -> Vec<PathBuf> {
        let keep_keys: std::collections::HashSet<PathBuf> =
            keep_paths.iter().map(|p| file_key(p)).collect();
        let mut dropped: Vec<PathBuf> = self
            .views
            .keys()
            .filter(|k| !keep_keys.contains(*k))
            .cloned()
            .collect();
        dropped.sort();
        dropped
    }

    /// Retain file views whose receipts are still verbatim in the post-compaction
    /// kept tail, while invalidating summarized-away views (preserving their
    /// `line_stamps` in `resumed` so a clean partial read restores full line
    /// coverage when the file is unchanged on disk).
    pub(in crate::agent) fn retain_after_compaction(
        &mut self,
        keep_paths: &std::collections::HashSet<PathBuf>,
    ) {
        let keep_keys: std::collections::HashSet<PathBuf> =
            keep_paths.iter().map(|p| file_key(p)).collect();
        let stamps = self.line_stamps();
        self.views.retain(|k, _| keep_keys.contains(k));
        self.resumed = stamps;
    }
}

pub(crate) fn snapshot_verify_targets(
    views: &Mutex<FileViewTracker>,
    cwd: &Path,
    raw_paths: &[&str],
) -> Vec<(String, PathBuf, String)> {
    let guard = views.lock().unwrap_or_else(|e| e.into_inner());
    raw_paths
        .iter()
        .filter_map(|raw| {
            let path = super::tools::resolve_path(cwd, raw);
            let hash = guard.snapshot(&path)?.hash;
            Some(((*raw).to_owned(), path, hash))
        })
        .collect()
}

// Require a contiguous source excerpt with a marked failing line near
// this diagnostic. A repeated assertion elsewhere in the log is insufficient.
fn already_shown(before: &str, lines: &[&str], target: usize) -> bool {
    if lines[target].trim().is_empty() {
        return false;
    }
    let start = if target > 0 && !lines[0].trim().is_empty() {
        0
    } else {
        target
    };
    let end = if lines.last().unwrap().trim().is_empty() {
        target + 1
    } else {
        lines.len()
    };
    let excerpt = &lines[start..end];
    let recent: Vec<_> = before.rsplit('\n').take(32).map(str::trim).collect();
    recent.windows(excerpt.len()).any(|window| {
        window
            .iter()
            .rev()
            .zip(excerpt)
            .enumerate()
            .all(|(i, (printed, source))| {
                if start + i == target {
                    printed
                        .strip_prefix("> ")
                        .is_some_and(|s| s.trim() == source.trim())
                } else {
                    *printed == source.trim()
                }
            })
    })
}

// Diagnostics are untrusted: never open a path supplied by command output.
// Snippets are informational, not additional read coverage.
pub(crate) fn verify_context(
    output: &str,
    cwd: &Path,
    targets: &[(String, PathBuf, String)],
) -> String {
    static LOCATION: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(
            r#"(?:File "([^"\n]+)", line ([1-9][0-9]*)\b)|(?:(?:^|[\s("'])(?:res://)?([^\s()"']+?):([1-9][0-9]*)\b)"#,
        )
        .unwrap()
    });
    let target_keys: Vec<_> = targets.iter().map(|(_, path, _)| file_key(path)).collect();
    let mut context = String::new();
    let mut seen = Vec::new();
    for cap in LOCATION.captures_iter(output).take(32) {
        let (raw_loc, line_str) = match (cap.get(1), cap.get(2)) {
            (Some(p), Some(l)) => (p.as_str(), l.as_str()),
            _ => match (cap.get(3), cap.get(4)) {
                (Some(p), Some(l)) => (p.as_str(), l.as_str()),
                _ => continue,
            },
        };
        let Ok(line) = line_str.parse::<usize>() else {
            continue;
        };
        let location_key = file_key(&cwd.join(raw_loc));
        let Some((_, path, hash)) = targets
            .iter()
            .zip(&target_keys)
            .find(|(_, key)| **key == location_key)
            .map(|(target, _)| target)
        else {
            continue;
        };
        if seen.contains(&(path, line)) {
            continue;
        }
        seen.push((path, line));
        if seen.len() > 3 {
            break;
        }
        let Ok(meta) = fs::symlink_metadata(path) else {
            continue;
        };
        if !meta.is_file() || meta.len() > 2_000_000 {
            continue;
        }
        let Ok(file) = fs::File::open(path) else {
            continue;
        };
        let mut text = String::new();
        if file.take(2_000_001).read_to_string(&mut text).is_err()
            || sha256_hex(text.as_bytes()) != *hash
        {
            continue;
        }
        let start = line.saturating_sub(2);
        let lines: Vec<_> = text
            .lines()
            .skip(start)
            .take(if line == 1 { 2 } else { 3 })
            .collect();
        if lines.len() < line - start
            || already_shown(
                &output[..cap.get(0).unwrap().start()],
                &lines,
                line - start - 1,
            )
        {
            continue;
        }
        context.push_str(&format!("\n[verify context: {raw_loc}:{line}]\n"));
        for (i, source) in lines.iter().enumerate() {
            let n = start + i + 1;
            let marker = if n == line { '>' } else { ' ' };
            context.push_str(&format!("{marker}{n:>4} | {source:.240}\n"));
        }
    }
    context
}

pub(crate) fn refresh_verify_targets(
    views: &Mutex<FileViewTracker>,
    targets: &[(String, PathBuf, String)],
) -> Vec<String> {
    let mut modified = Vec::new();
    for (raw, path, pre_hash) in targets {
        let Ok(meta) = fs::symlink_metadata(path) else {
            continue;
        };
        if !meta.is_file() || meta.len() > MAX_EDIT_BYTES {
            continue;
        }
        let Ok(file) = fs::File::open(path) else {
            continue;
        };
        let mut bytes = Vec::with_capacity(meta.len().min(MAX_EDIT_BYTES) as usize);
        if file
            .take(MAX_EDIT_BYTES + 1)
            .read_to_end(&mut bytes)
            .is_err()
            || bytes.len() as u64 > MAX_EDIT_BYTES
        {
            continue;
        }
        let post_hash = sha256_hex(&bytes);
        if post_hash == *pre_hash {
            continue;
        }
        let mut guard = views.lock().unwrap_or_else(|e| e.into_inner());
        if guard.snapshot(path).is_some_and(|v| v.hash == *pre_hash) {
            guard.record_post_verify(path, &bytes);
            modified.push(raw.clone());
        }
    }
    modified
}

/// Canonicalize the longest existing prefix, so a path uses the same key
/// before creation and after removal, including through parent symlinks.
pub(super) fn file_key(path: &Path) -> PathBuf {
    for ancestor in path.ancestors() {
        let prefix = if ancestor.as_os_str().is_empty() {
            Path::new(".")
        } else {
            ancestor
        };
        if let Ok(mut key) = fs::canonicalize(prefix) {
            let suffix = path.strip_prefix(ancestor).expect("ancestor is a prefix");
            for component in suffix.components() {
                match component {
                    Component::CurDir => {}
                    Component::ParentDir => {
                        key.pop();
                    }
                    _ => key.push(component),
                }
            }
            return key;
        }
    }
    path.to_path_buf()
}

// Atomic rename prevents torn reads but does not make a check followed by
// rename atomic. Runtimes share local stripes; cooperating writers with the
// same harness home also lock stable sidecars, not the replaced file inode.
// Never unlink a sidecar: other processes may already have it open.
// Keep the std file handle private and non-inheritable across exec, so process
// termination releases the OS lock even if a launched command stays alive.
static FILE_LOCKS: [Mutex<()>; 256] = [const { Mutex::new(()) }; 256];

fn file_lock_index(path: &Path) -> usize {
    let key = file_key(path);
    #[cfg(windows)]
    let key = key.to_string_lossy().to_lowercase();
    #[cfg(windows)]
    let bytes = key.as_bytes();
    #[cfg(not(windows))]
    let bytes = key.as_os_str().as_encoded_bytes();
    Sha256::digest(bytes)[0] as usize
}

fn local_lock(index: usize) -> MutexGuard<'static, ()> {
    FILE_LOCKS[index].lock().unwrap_or_else(|e| e.into_inner())
}

pub(super) fn lock_read(path: &Path) -> MutexGuard<'static, ()> {
    local_lock(file_lock_index(path))
}

pub(super) struct WriteGuard {
    index: usize,
    _sidecar: fs::File,
    _local: MutexGuard<'static, ()>,
}

impl WriteGuard {
    pub(super) fn for_path<'a>(guards: &'a [Self], path: &Path) -> Result<&'a Self> {
        let index = file_lock_index(path);
        guards
            .iter()
            .find(|g| g.index == index)
            .ok_or_else(|| anyhow!("Batch target changed during commit: {}", path.display()))
    }
}

fn lock_stripe(index: usize) -> Result<WriteGuard> {
    let local = local_lock(index);
    let dir = super::home_dir()
        .ok_or_else(|| anyhow!("Cannot locate harness home for workspace lock"))?
        .join(".gap-harness")
        .join("workspace-locks");
    fs::create_dir_all(&dir)?;
    let file = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(dir.join(format!("{index:02x}.lock")))?;
    file.lock()?;
    Ok(WriteGuard {
        index,
        _sidecar: file,
        _local: local,
    })
}

pub(super) fn lock_file(path: &Path) -> Result<WriteGuard> {
    lock_stripe(file_lock_index(path))
}

pub(super) fn lock_files<'a>(paths: impl IntoIterator<Item = &'a Path>) -> Result<Vec<WriteGuard>> {
    let mut indices: Vec<_> = paths.into_iter().map(file_lock_index).collect();
    // Acquiring in stripe order avoids ABBA deadlocks between undo batches.
    indices.sort_unstable();
    indices.dedup();
    indices.into_iter().map(lock_stripe).collect()
}

#[cfg(test)]
pub(super) mod lock_test {
    use anyhow::{Context, Result, ensure};
    use std::fs;
    use std::path::Path;
    use std::process::{Child, Command, ExitStatus};
    use std::thread;
    use std::time::{Duration, Instant};

    const ROLE: &str = "GAP_TEST_CRASH_LOCK_ROLE";
    const DEADLINE: Duration = Duration::from_secs(10);
    const POLL: Duration = Duration::from_millis(5);

    pub fn role() -> Option<String> {
        std::env::var(ROLE).ok()
    }

    pub fn command(dir: &Path, test: &str, role: &str) -> Result<Command> {
        // module_path!() includes the crate name, but libtest's --exact names don't.
        let (_, test) = test
            .split_once("::")
            .context("expected a test module path")?;
        let mut command = Command::new(std::env::current_exe()?);
        command
            .args(["--exact", test, "--nocapture"])
            .current_dir(dir)
            .env("GAP_HOME", dir)
            .env(ROLE, role);
        Ok(command)
    }

    pub fn mark(dir: &Path, name: &str) -> Result<()> {
        fs::write(dir.join(name), [])?;
        Ok(())
    }

    pub fn until_mark(dir: &Path, name: &str) -> Result<()> {
        let end = Instant::now() + DEADLINE;
        while !dir.join(name).try_exists()? {
            ensure!(Instant::now() < end, "timed out waiting for {name}");
            thread::sleep(POLL);
        }
        Ok(())
    }

    // An already exec'ed descendant stays alive until the supervisor releases it.
    // It also has a deadline if the holder is killed but the supervisor fails.
    pub fn descendant(dir: &Path) -> Result<()> {
        mark(dir, "descendant-ready")?;
        until_mark(dir, "descendant-stop")?;
        mark(dir, "descendant-done")
    }

    pub struct TestChild(Child);

    impl TestChild {
        pub fn spawn(command: &mut Command) -> Result<Self> {
            Ok(Self(command.spawn()?))
        }

        pub fn remains_running(&mut self) -> Result<()> {
            let end = Instant::now() + Duration::from_millis(150);
            while Instant::now() < end {
                let status = self.0.try_wait()?;
                ensure!(status.is_none(), "child exited unexpectedly: {status:?}");
                thread::sleep(POLL);
            }
            Ok(())
        }

        pub fn wait(&mut self) -> Result<ExitStatus> {
            let end = Instant::now() + DEADLINE;
            loop {
                if let Some(status) = self.0.try_wait()? {
                    return Ok(status);
                }
                ensure!(Instant::now() < end, "timed out waiting for child exit");
                thread::sleep(POLL);
            }
        }

        pub fn kill_holder(&mut self) -> Result<()> {
            ensure!(self.0.try_wait()?.is_none(), "holder already exited");
            self.0.kill()?;
            let status = self.wait()?;
            #[cfg(unix)]
            {
                use std::os::unix::process::ExitStatusExt;
                ensure!(
                    status.signal() == Some(libc::SIGKILL),
                    "holder was not killed: {status}"
                );
            }
            #[cfg(not(unix))]
            ensure!(!status.success(), "holder exited normally");
            Ok(())
        }
    }

    impl Drop for TestChild {
        fn drop(&mut self) {
            if matches!(self.0.try_wait(), Ok(None)) {
                let _ = self.0.kill();
                let end = Instant::now() + Duration::from_secs(1);
                while matches!(self.0.try_wait(), Ok(None)) && Instant::now() < end {
                    thread::sleep(POLL);
                }
            }
        }
    }
}

pub fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    digest.iter().map(|b| format!("{b:02x}")).collect()
}

fn deserialize_null_default<'de, D, T>(deserializer: D) -> std::result::Result<T, D::Error>
where
    T: Default + Deserialize<'de>,
    D: serde::Deserializer<'de>,
{
    Ok(Option::<T>::deserialize(deserializer)?.unwrap_or_default())
}

fn deserialize_opt_usize<'de, D>(deserializer: D) -> std::result::Result<Option<usize>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    struct OptUsizeVisitor;

    impl<'de> serde::de::Visitor<'de> for OptUsizeVisitor {
        type Value = Option<usize>;

        fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("a non-negative integer or digit string")
        }

        fn visit_none<E: serde::de::Error>(self) -> std::result::Result<Self::Value, E> {
            Ok(None)
        }

        fn visit_unit<E: serde::de::Error>(self) -> std::result::Result<Self::Value, E> {
            Ok(None)
        }

        fn visit_some<D2: serde::Deserializer<'de>>(
            self,
            deserializer: D2,
        ) -> std::result::Result<Self::Value, D2::Error> {
            deserializer.deserialize_any(self)
        }

        fn visit_u64<E: serde::de::Error>(self, v: u64) -> std::result::Result<Self::Value, E> {
            usize::try_from(v)
                .map(Some)
                .map_err(|_| E::custom(format!("integer out of range: {v}")))
        }

        fn visit_i64<E: serde::de::Error>(self, v: i64) -> std::result::Result<Self::Value, E> {
            usize::try_from(v)
                .map(Some)
                .map_err(|_| E::custom(format!("expected non-negative integer, got {v}")))
        }

        fn visit_str<E: serde::de::Error>(self, v: &str) -> std::result::Result<Self::Value, E> {
            if !v.is_empty() && v.bytes().all(|b| b.is_ascii_digit()) {
                v.parse::<usize>()
                    .map(Some)
                    .map_err(|_| E::custom(format!("integer out of range: {v}")))
            } else {
                Err(E::invalid_value(serde::de::Unexpected::Str(v), &self))
            }
        }
    }

    deserializer.deserialize_option(OptUsizeVisitor)
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct EditOp {
    #[serde(alias = "old_text")]
    pub old_text: Option<String>,
    #[serde(alias = "new_text")]
    pub new_text: String,
    #[serde(
        alias = "near_line",
        default,
        deserialize_with = "deserialize_opt_usize"
    )]
    pub near_line: Option<usize>,
    #[serde(
        alias = "replace_all",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub replace_all: bool,
    #[serde(
        alias = "start_line",
        default,
        deserialize_with = "deserialize_opt_usize"
    )]
    pub start_line: Option<usize>,
    #[serde(
        alias = "end_line",
        default,
        deserialize_with = "deserialize_opt_usize"
    )]
    pub end_line: Option<usize>,
    #[serde(
        alias = "before_line",
        default,
        deserialize_with = "deserialize_opt_usize"
    )]
    pub before_line: Option<usize>,
    #[serde(
        alias = "after_line",
        default,
        deserialize_with = "deserialize_opt_usize"
    )]
    pub after_line: Option<usize>,
}

#[derive(Debug)]
struct ResolvedSpan {
    op_index: usize,   // 1-based edit op index
    start_line: usize, // 0-based inclusive
    end_line: usize,   // 0-based exclusive
    replacement_lines: Vec<String>,
    no_op: bool,
    keep_last_ending: bool,
    explicit_endings: Option<Vec<&'static str>>,
}

pub struct PreparedEdit {
    pub diff: String,
    pub content: String,
    pub base: String,
    covered: Vec<(usize, usize)>,
    known_ranges: usize,
    read_full: bool,
    created_in_session: bool,
}

impl PreparedEdit {
    // A batch shares one bounded preview across files. Never infer that its
    // individual hunks were visible just because one file had a short diff.
    pub(super) fn retain_known_ranges(&mut self) {
        self.covered.truncate(self.known_ranges);
    }

    /// Publish the updated view only after the checked write succeeds.
    pub fn record_view(&self, path: &Path, views: &mut FileViewTracker) {
        if self.read_full {
            views.record_rewritten(path, self.content.as_bytes(), self.created_in_session);
            return;
        }
        let total = self
            .content
            .strip_prefix('\u{feff}')
            .unwrap_or(&self.content)
            .lines()
            .count();
        views.merge_ranges(path, self.content.as_bytes(), total, &self.covered, false);
    }
}

impl FileView {
    fn merge_coverage(&mut self) {
        self.ranges.sort_unstable();
        let mut merged: Vec<(usize, usize)> = Vec::with_capacity(self.ranges.len());
        for (s, e) in self.ranges.drain(..) {
            if let Some(last) = merged.last_mut()
                && last.1.saturating_add(1) >= s
            {
                last.1 = last.1.max(e);
            } else {
                merged.push((s, e));
            }
        }
        self.ranges = merged;
    }

    fn covers(&self, start: usize, end: usize) -> bool {
        self.full || self.ranges.iter().any(|&(s, e)| s <= start && end <= e)
    }
}

// Keep content rewrites on the same compare-and-swap and undo path as edits.
pub(super) fn prepare_rewrite(
    path: &Path,
    mut content: String,
    dry_run: bool,
    view: Option<FileView>,
) -> Result<PreparedEdit> {
    const LIMIT: u64 = 16 * 1024;
    let meta = fs::symlink_metadata(path)?;
    anyhow::ensure!(
        meta.is_file(),
        "Refusing to replace a symlink or non-regular file"
    );
    anyhow::ensure!(
        meta.len() <= LIMIT,
        "Existing file exceeds 16 KiB. Use edits"
    );
    let mut raw = Vec::new();
    fs::File::open(path)?
        .take(LIMIT + 1)
        .read_to_end(&mut raw)?;
    anyhow::ensure!(
        raw.len() as u64 <= LIMIT && !raw.contains(&0),
        "Expected a small UTF-8 text file. Use edits"
    );
    let old = std::str::from_utf8(&raw)?;
    let created_in_session = view.as_ref().is_some_and(|v| v.created_in_session);
    let max_lines = if created_in_session { 400 } else { 120 };
    anyhow::ensure!(
        old.lines().count() <= max_lines,
        "Existing file exceeds {max_lines} lines. Use edits"
    );
    let base = sha256_hex(&raw);
    if view.as_ref().is_some_and(|v| v.hash != base) {
        bail!("File changed since read. Read again and review before replacing");
    }
    anyhow::ensure!(
        view.is_some_and(|v| v.read_full),
        "Stale or missing read view: existing file requires a full read before replacement"
    );
    anyhow::ensure!(
        !content.trim_start_matches('\u{feff}').trim().is_empty(),
        "Use explicit edits to clear an existing file"
    );
    if old.starts_with('\u{feff}') && !content.starts_with('\u{feff}') {
        content.insert(0, '\u{feff}');
    }
    if old.contains("\r\n") && !old.replace("\r\n", "").contains('\n') {
        content = content.replace("\r\n", "\n").replace('\n', "\r\n");
    }
    anyhow::ensure!(
        content.len() as u64 <= MAX_EDIT_BYTES,
        "Result exceeds edit size limit"
    );
    anyhow::ensure!(
        old != content,
        "Content already matches. Nothing to replace"
    );
    let lines = content.lines().count();
    let mut diff = format!(
        "{} ({} bytes, {lines} lines).",
        if dry_run {
            "[dryRun] Would replace"
        } else {
            "Replaced"
        },
        content.len()
    );
    if dry_run {
        for (prefix, text) in [('-', old), ('+', content.as_str())] {
            for line in text.lines() {
                if diff.len() + line.len() + 2 > super::shell::EDIT_PREVIEW_BYTES {
                    diff.push_str("\n[preview truncated]");
                    break;
                }
                diff.push('\n');
                diff.push(prefix);
                diff.push_str(line);
            }
        }
    }
    Ok(PreparedEdit {
        diff,
        content,
        base,
        covered: vec![(1, lines)],
        known_ranges: 1,
        read_full: true,
        created_in_session,
    })
}

#[cfg(test)]
fn prepare_edits(
    path: &Path,
    edits: &[EditOp],
    dry_run: bool,
    view: Option<FileView>,
) -> Result<PreparedEdit> {
    match plan_edits(path, edits, dry_run, view, None)? {
        EditPlan::Changed(edit) => Ok(edit),
        EditPlan::Unchanged { .. } => bail!("All edits are no-ops; nothing written."),
    }
}

pub(super) enum EditPlan {
    Changed(PreparedEdit),
    Unchanged { base: String },
}

pub(super) fn plan_edits(
    path: &Path,
    edits: &[EditOp],
    dry_run: bool,
    view: Option<FileView>,
    edition: Option<String>,
) -> Result<EditPlan> {
    if edits.is_empty() {
        bail!("edits array cannot be empty");
    }
    let meta = fs::symlink_metadata(path)
        .map_err(|e| anyhow!("Failed to read {}: {e}", path.display()))?;
    if meta.file_type().is_symlink() {
        bail!("Refusing to overwrite symlink: {}", path.display());
    }
    if !meta.is_file() {
        bail!("Refusing to edit non-regular file: {}", path.display());
    }
    if meta.len() > MAX_EDIT_BYTES {
        bail!(
            "Refusing to edit {} ({} bytes exceeds {} byte limit)",
            path.display(),
            meta.len(),
            MAX_EDIT_BYTES
        );
    }
    let mut raw_bytes = Vec::with_capacity(meta.len().min(MAX_EDIT_BYTES) as usize);
    fs::File::open(path)
        .map_err(|e| anyhow!("Failed to read {}: {e}", path.display()))?
        .take(MAX_EDIT_BYTES + 1)
        .read_to_end(&mut raw_bytes)
        .map_err(|e| anyhow!("Failed to read {}: {e}", path.display()))?;
    if raw_bytes.len() as u64 > MAX_EDIT_BYTES {
        bail!(
            "Refusing to edit {} (exceeds {} byte limit while reading)",
            path.display(),
            MAX_EDIT_BYTES
        );
    }
    if raw_bytes.contains(&0) {
        bail!(
            "Refusing to edit binary file (contains NUL bytes): {}",
            path.display()
        );
    }
    // All operations refer to this same immutable base. The commit path
    // independently verifies the on-disk contents before replacement.
    let base = sha256_hex(&raw_bytes);
    let fresh_view = view.as_ref().is_none_or(|v| v.hash == base);
    match plan_edits_from_bytes(
        path,
        &raw_bytes,
        &base,
        edits,
        dry_run,
        view.as_ref(),
        edition.as_deref(),
    ) {
        Ok(plan) => Ok(plan),
        Err(err) if fresh_view && is_pure_old_text_batch(edits) && plan::may_chain(&err) => {
            if let Some(plan) =
                plan_edits_sequential(path, &raw_bytes, &base, edits, dry_run, view.as_ref())
            {
                plan
            } else {
                Err(err)
            }
        }
        Err(err) => Err(err),
    }
}

fn is_pure_old_text_batch(edits: &[EditOp]) -> bool {
    edits.len() > 1
        && edits.iter().all(|op| {
            op.old_text.as_deref().is_some_and(|s| !s.is_empty())
                && op.start_line.is_none_or(|n| n == 0)
                && op.end_line.is_none_or(|n| n == 0)
                && op.before_line.is_none_or(|n| n == 0)
                && op.after_line.is_none_or(|n| n == 0)
                && op.near_line.is_none_or(|n| n == 0)
        })
}

fn plan_edits_sequential(
    path: &Path,
    raw_bytes: &[u8],
    base: &str,
    edits: &[EditOp],
    dry_run: bool,
    view: Option<&FileView>,
) -> Option<Result<EditPlan>> {
    let mut cur_bytes = raw_bytes.to_vec();
    let mut seq_views = FileViewTracker::default();
    if let Some(v) = view {
        seq_views.insert_snapshot(path, v.clone());
    }
    let mut applied = 0usize;
    let mut skipped = 0usize;
    let mut step_bodies = Vec::new();
    for (idx, op) in edits.iter().enumerate() {
        let step_base = sha256_hex(&cur_bytes);
        let step_view = seq_views.snapshot(path);
        match plan_edits_from_bytes(
            path,
            &cur_bytes,
            &step_base,
            std::slice::from_ref(op),
            dry_run,
            step_view.as_ref(),
            None,
        ) {
            Ok(EditPlan::Unchanged { .. }) => {
                skipped += 1;
                step_bodies.push(format!("[Edit #{}: unchanged; skipped]\n", idx + 1));
            }
            Ok(EditPlan::Changed(mut step)) => {
                applied += 1;
                step.retain_known_ranges();
                step.record_view(path, &mut seq_views);
                if let Some((_, body)) = step.diff.split_once('\n') {
                    let renumbered = body.replace("[Edit #1:", &format!("[Edit #{}:", idx + 1));
                    step_bodies.push(renumbered);
                }
                cur_bytes = step.content.into_bytes();
            }
            Err(_) => return None,
        }
    }
    if applied == 0 || cur_bytes == raw_bytes {
        return Some(Ok(EditPlan::Unchanged {
            base: base.to_owned(),
        }));
    }
    let content = String::from_utf8(cur_bytes).ok()?;
    let total = content
        .strip_prefix('\u{feff}')
        .unwrap_or(&content)
        .lines()
        .count();
    let covered = match seq_views.snapshot(path) {
        Some(v) if v.full => {
            if total > 0 {
                vec![(1, total)]
            } else {
                Vec::new()
            }
        }
        Some(v) => v.ranges,
        None => Vec::new(),
    };
    let known_ranges = covered.len();
    let header = if dry_run {
        format!(
            "[dryRun] Would apply {applied} edit(s) to {}:",
            path.display()
        )
    } else if skipped > 0 {
        format!(
            "Applied {applied} edit(s) to {} ({skipped} no-op skipped):",
            path.display()
        )
    } else {
        format!("Applied {applied} edit(s) to {}:", path.display())
    };
    let diff = format!(
        "{header}\n[note: applied edits sequentially because a later op matched text from an earlier op in this batch]\n{}",
        step_bodies.concat()
    );
    Some(Ok(EditPlan::Changed(PreparedEdit {
        diff,
        content,
        base: base.to_owned(),
        covered,
        known_ranges,
        read_full: view.is_some_and(|v| v.hash == base && v.read_full),
        created_in_session: view.is_some_and(|v| v.created_in_session),
    })))
}

fn trim_unchanged_span(orig_lines: &[String], span: &mut ResolvedSpan) {
    if span.no_op || span.explicit_endings.is_some() || span.keep_last_ending {
        return;
    }
    let old = &orig_lines[span.start_line..span.end_line];
    let new = &span.replacement_lines;
    if old == new.as_slice() {
        return;
    }
    let prefix = old.iter().zip(new).take_while(|(a, b)| a == b).count();
    let suffix = old[prefix..]
        .iter()
        .rev()
        .zip(new[prefix..].iter().rev())
        .take_while(|(a, b)| a == b)
        .count();
    if prefix == 0 && suffix == 0 {
        return;
    }
    span.start_line += prefix;
    span.end_line -= suffix;
    let new_len = new.len() - suffix;
    span.replacement_lines.truncate(new_len);
    span.replacement_lines.drain(..prefix);
}

struct EditDocument<'a> {
    without_bom: &'a str,
    normalized: String,
    orig_lines: Vec<String>,
    endings: Vec<&'static str>,
    default_eol: &'static str,
    crlf: usize,
    eol_count: usize,
    has_bom: bool,
    trailing_newline: bool,
}

fn decode_document<'a>(path: &Path, raw_bytes: &'a [u8]) -> Result<EditDocument<'a>> {
    let raw_str = std::str::from_utf8(raw_bytes)
        .map_err(|_| anyhow!("Refusing to edit non-UTF-8 file: {}", path.display()))?;

    let has_bom = raw_str.starts_with('\u{feff}');
    let without_bom = raw_str.strip_prefix('\u{feff}').unwrap_or(raw_str);
    let trailing_newline = without_bom.ends_with('\n');
    // Endings are tracked per line: a mixed file must not be rewritten wholesale
    // by an edit whose diff only shows one line.
    let endings: Vec<&str> = without_bom
        .split_inclusive('\n')
        .map(|line| {
            if line.ends_with("\r\n") {
                "\r\n"
            } else if line.ends_with('\n') {
                "\n"
            } else {
                ""
            }
        })
        .collect();
    let crlf = endings.iter().filter(|e| **e == "\r\n").count();
    let eol_count = endings.iter().filter(|e| !e.is_empty()).count();
    let default_eol = if crlf * 2 > eol_count { "\r\n" } else { "\n" };

    let normalized = without_bom.replace("\r\n", "\n");
    let orig_lines: Vec<String> = if normalized.is_empty() {
        Vec::new()
    } else {
        normalized
            .strip_suffix('\n')
            .unwrap_or(&normalized)
            .split('\n')
            .map(|s| s.to_string())
            .collect()
    };

    Ok(EditDocument {
        without_bom,
        normalized,
        orig_lines,
        endings,
        default_eol,
        crlf,
        eol_count,
        has_bom,
        trailing_newline,
    })
}

struct ResolvedEdits {
    spans: Vec<ResolvedSpan>,
    notices: Vec<String>,
    real_edits: usize,
    total_spans: usize,
    trailing_newline: bool,
}

fn resolve_targets(
    doc: &EditDocument<'_>,
    path: &Path,
    edits: &[EditOp],
    view: Option<&FileView>,
    fresh: Option<&FileView>,
    dry_run: bool,
) -> Result<ResolvedEdits> {
    let EditDocument {
        without_bom,
        ref normalized,
        ref orig_lines,
        ref endings,
        crlf,
        eol_count,
        has_bom,
        mut trailing_newline,
        ..
    } = *doc;
    let mut notices = Vec::new();
    let mut spans: Vec<ResolvedSpan> = Vec::new();
    let mut fragments = FragmentBatch {
        source: normalized,
        mixed_eol: crlf > 0 && crlf < eol_count,
        hits: Vec::new(),
        count: 0,
        skipped: 0,
        skipped_ops: Vec::new(),
        single_op: edits.len() == 1,
    };
    plan::resolve_all(edits, fresh, |idx, op, fresh| {
        // Models often populate unused optional schema fields with type defaults
        // ("" or 0). Treat empty oldText and 0-valued 1-based line fields as unset
        // so text edits are not misclassified as line-based edits and afterLine
        // inserts are not shadowed by oldText: "" / startLine: 0.
        let old_text = op.old_text.as_deref().filter(|s| !s.is_empty());
        let start_line = op.start_line.filter(|&n| n > 0);
        let end_line = op.end_line.filter(|&n| n > 0);
        let near_line = op.near_line.filter(|&n| n > 0);
        let after_pos = op.after_line.filter(|&n| n > 0);
        let before = op.before_line.filter(|&n| n > 0);
        if let Some(line) = before {
            if old_text.is_some()
                || start_line.is_some()
                || end_line.is_some()
                || op.after_line.is_some()
            {
                bail!("Edit #{}: conflicting locators with beforeLine", idx + 1);
            }
            if line > orig_lines.len() {
                bail!(
                    "Edit #{}: beforeLine {line} exceeds file line count ({})",
                    idx + 1,
                    orig_lines.len()
                );
            }
        } else if op.before_line == Some(0)
            && old_text.is_none()
            && start_line.is_none()
            && op.after_line.is_none()
        {
            bail!("Edit #{}: beforeLine must be at least 1", idx + 1);
        }

        if op.new_text.contains('\0') {
            bail!("Edit #{}: newText cannot contain NUL bytes", idx + 1);
        }
        if op.replace_all && (old_text.is_none() || near_line.is_some()) {
            bail!(
                "Edit #{}: replaceAll requires oldText without nearLine",
                idx + 1
            );
        }
        if old_text.is_none()
            && let Some(near) = near_line
            && Some(near) != start_line.or(after_pos).or(before)
        {
            bail!(
                "Edit #{}: nearLine requires oldText or must match the line locator",
                idx + 1
            );
        }
        if let Some(old_text) = old_text {
            if after_pos.is_some() || start_line.is_some() || end_line.is_some() {
                bail!(
                    "Edit #{}: conflicting locators; use oldText with optional nearLine, or line fields separately",
                    idx + 1
                );
            }
            // Strip a copied UTF-8 BOM when editing a BOM file so verbatim line-1
            // copies match and never write a double BOM.
            let old_text = if has_bom {
                old_text.strip_prefix('\u{feff}').unwrap_or(old_text)
            } else {
                old_text
            };
            let new_text = if has_bom {
                op.new_text.strip_prefix('\u{feff}').unwrap_or(&op.new_text)
            } else {
                op.new_text.as_str()
            };
            if view.is_some() && fresh.is_none() {
                // A surviving fragment can belong to a different block after an external edit.
                let key = old_text.replace("\r\n", "\n");
                let block = key.strip_suffix('\n').unwrap_or(&key);
                let unique_full_line = select_literal(normalized, &key, None)
                    .ok()
                    .flatten()
                    .filter(|&(at, _)| {
                        (at == 0 || normalized[..at].ends_with('\n'))
                            && (key.ends_with('\n')
                                || at + key.len() == normalized.len()
                                || normalized[at + key.len()..].starts_with('\n'))
                    });
                let safe = near_line.is_none()
                    && !op.replace_all
                    && (block == normalized.strip_suffix('\n').unwrap_or(normalized)
                        || block
                            .lines()
                            .filter(|l| !l.trim().is_empty())
                            .take(2)
                            .count()
                            == 2)
                    && unique_full_line.is_some();
                if !safe {
                    let mut msg = format!(
                        "Edit #{}: File changed since read. Re-read the target and confirm its context before retrying oldText.",
                        idx + 1
                    );
                    if let Some((_, line_idx)) = unique_full_line {
                        let start = line_idx.saturating_sub(2);
                        let end = (line_idx + 3).min(orig_lines.len());
                        msg.push_str(&format!(
                            "\nUnique match currently at line {} (call read with offset={}, limit={}):",
                            line_idx + 1,
                            start + 1,
                            end - start
                        ));
                        for (i, line) in orig_lines[start..end].iter().enumerate() {
                            msg.push_str(&format!("\n{:>5} | {line:.180}", start + i + 1));
                        }
                    }
                    bail!("{msg}");
                }
            }
            // In mixed files, an exact block with explicit CRLF can specify
            // its own separators. Normalizing it first would lose EOL-only edits.
            if crlf > 0
                && crlf < eol_count
                && !op.replace_all
                && old_text.ends_with('\n')
                && new_text.ends_with('\n')
                && (old_text.contains("\r\n") || new_text.contains("\r\n"))
                && let Some((at, start)) = select_literal(without_bom, old_text, near_line)
                    .map_err(|e| anyhow!("Edit #{}: {e}", idx + 1))?
                && (at == 0 || without_bom[..at].ends_with('\n'))
            {
                spans.push(ResolvedSpan {
                    op_index: idx + 1,
                    start_line: start,
                    end_line: start + old_text.lines().count(),
                    replacement_lines: split_replacement(new_text),
                    no_op: old_text == new_text,
                    keep_last_ending: false,
                    explicit_endings: Some(block_endings(new_text)),
                });
                notices.push(format!(
                    "[Edit #{}: using explicit line endings in matched block]\n",
                    idx + 1
                ));
                return Ok(());
            }
            let (mut resolved, notice) = resolve_text_edit(
                idx + 1,
                orig_lines,
                old_text,
                new_text,
                near_line,
                op.replace_all,
                &mut trailing_newline,
                &mut fragments,
            )
            .map_err(|e| {
                if e.is::<plan::MissingText>() {
                    e
                } else {
                    anyhow!("Edit #{}: {e}", idx + 1)
                }
            })?;
            if let Some(note) = notice {
                notices.push(format!("[Edit #{}: {note}]\n", idx + 1));
            }
            for span in &mut resolved {
                trim_unchanged_span(orig_lines, span);
            }
            spans.extend(resolved);
        } else if op.start_line == Some(0)
            && let Some(end_1) = end_line
            && after_pos != Some(end_1)
        {
            bail!(
                "Edit #{}: Invalid line range 0..={end_1} for file with {} lines",
                idx + 1,
                orig_lines.len()
            );
        } else if let Some(start_1) = start_line {
            if after_pos.is_some() {
                bail!(
                    "Edit #{}: conflicting locators (cannot combine startLine with afterLine)",
                    idx + 1
                );
            }
            let end_1 = end_line.unwrap_or(start_1);
            if end_1 < start_1 || end_1 > orig_lines.len() {
                bail!(
                    "Edit #{}: Invalid line range {start_1}..={end_1} for file with {} lines",
                    idx + 1,
                    orig_lines.len()
                );
            }
            if !fresh.is_some_and(|v| v.covers(start_1, end_1)) {
                if let Some(view) = fresh {
                    if !dry_run
                        && let Some(gap) = gap::ReadGap::new(view, orig_lines, start_1, end_1)
                    {
                        return Err(gap.into());
                    }
                    bail!(
                        "Unread or truncated lines in {start_1}..={end_1} of {} before line-based edit #{}. Read those lines first or use oldText.",
                        path.display(),
                        idx + 1
                    );
                }
                bail!(
                    "Stale or missing read view for {} before line-based edit #{}. Read the file first or use oldText.",
                    path.display(),
                    idx + 1
                );
            }
            let new_text = if has_bom && start_1 == 1 {
                op.new_text.strip_prefix('\u{feff}').unwrap_or(&op.new_text)
            } else {
                op.new_text.as_str()
            };
            let repl = split_replacement(new_text);
            let orig_slice = &orig_lines[start_1 - 1..end_1];
            let add_eol =
                end_1 == orig_lines.len() && !trailing_newline && new_text.ends_with('\n');
            trailing_newline |= add_eol;
            // A numbered block may spell out CRLF and LF in the same
            // replacement. Keep those separators even for EOL-only changes.
            let explicit_endings = (crlf > 0
                && crlf < eol_count
                && new_text.ends_with('\n')
                && new_text.contains("\r\n"))
            .then(|| block_endings(new_text));
            let no_op = !add_eol
                && orig_slice == repl.as_slice()
                && explicit_endings
                    .as_deref()
                    .is_none_or(|e| e == &endings[start_1 - 1..end_1]);
            spans.push(ResolvedSpan {
                op_index: idx + 1,
                start_line: start_1 - 1,
                end_line: end_1,
                replacement_lines: repl,
                no_op,
                keep_last_ending: false,
                explicit_endings,
            });
        } else if let Some(after) = before.map(|line| line - 1).or(op.after_line) {
            if before.is_none()
                && after == 0
                && (op.old_text.as_deref() == Some("")
                    || op.start_line == Some(0)
                    || op.end_line == Some(0)
                    || op.near_line == Some(0))
            {
                bail!(
                    "Edit #{} has defaulted zero/empty locators alongside afterLine: 0; omit unused fields to insert at top of file",
                    idx + 1
                );
            }
            if let Some(end_1) = end_line
                && after_pos != Some(end_1)
            {
                bail!(
                    "Edit #{}: conflicting locators (cannot combine afterLine {after} with endLine {end_1})",
                    idx + 1
                );
            }
            if after > orig_lines.len() {
                bail!(
                    "Edit #{}: afterLine {after} exceeds file line count ({})",
                    idx + 1,
                    orig_lines.len()
                );
            }
            let covered = if orig_lines.is_empty() {
                fresh.is_some_and(|v| v.full)
            } else {
                let anchor = before.unwrap_or_else(|| after.max(1).min(orig_lines.len()));
                fresh.is_some_and(|v| v.covers(anchor, anchor))
            };
            if !covered {
                if fresh.is_some() {
                    bail!(
                        "Unread or truncated line around {} {} of {} before line-based edit #{}. Read those lines first or use oldText.",
                        if before.is_some() {
                            "beforeLine"
                        } else {
                            "afterLine"
                        },
                        before.unwrap_or(after),
                        path.display(),
                        idx + 1
                    );
                }
                bail!(
                    "Stale or missing read view for {} before line-based edit #{}. Read the file first or use oldText.",
                    path.display(),
                    idx + 1
                );
            }
            let new_text = if has_bom && after == 0 {
                op.new_text.strip_prefix('\u{feff}').unwrap_or(&op.new_text)
            } else {
                op.new_text.as_str()
            };
            let repl = split_replacement(new_text);
            if after == orig_lines.len() && new_text.ends_with('\n') {
                trailing_newline = true;
            }
            let no_op = repl.is_empty();
            spans.push(ResolvedSpan {
                op_index: idx + 1,
                start_line: after,
                end_line: after,
                replacement_lines: repl,
                no_op,
                keep_last_ending: false,
                explicit_endings: None,
            });
        } else if op.old_text.is_some() {
            bail!("oldText cannot be empty");
        } else {
            bail!(
                "Edit #{}: must specify oldText, startLine, beforeLine, or afterLine",
                idx + 1
            );
        }
        Ok(())
    })?;

    let total_spans = spans.len() + fragments.count + fragments.skipped;
    for s in &spans {
        if s.no_op {
            let loc = if s.start_line == s.end_line {
                format!("after line {}", s.start_line)
            } else if s.start_line + 1 == s.end_line {
                format!("line {}", s.start_line + 1)
            } else {
                format!("lines {}..{}", s.start_line + 1, s.end_line)
            };
            notices.push(format!(
                "[Edit #{} ({loc}): unchanged; skipped]\n",
                s.op_index
            ));
        }
    }
    for (op_index, line) in &fragments.skipped_ops {
        let loc = match line {
            Some(n) => format!(" (line {n})"),
            None => String::new(),
        };
        notices.push(format!("[Edit #{op_index}{loc}: unchanged; skipped]\n"));
    }
    spans.retain(|s| !s.no_op);
    let real_edits = spans.len() + fragments.count;
    // An insertion at the original EOF now owns the final separator.
    let appended = spans.iter().any(|s| s.start_line == orig_lines.len());
    let append_ending = trailing_newline;
    let before_merge = spans.len();
    fragments.merge(&mut spans, &mut trailing_newline)?;
    for span in &mut spans[before_merge..] {
        trim_unchanged_span(orig_lines, span);
    }
    spans.retain(|s| !s.no_op);
    if appended {
        trailing_newline = append_ending;
    }
    Ok(ResolvedEdits {
        spans,
        notices,
        real_edits,
        total_spans,
        trailing_newline,
    })
}

fn encode_document(
    new_lines: &[String],
    new_endings: &[&str],
    has_bom: bool,
    trailing_newline: bool,
    default_eol: &str,
) -> Result<String> {
    let mut out = String::new();
    if has_bom {
        out.push('\u{feff}');
    }
    for (i, (line, ending)) in new_lines.iter().zip(new_endings).enumerate() {
        out.push_str(line);
        if i + 1 < new_lines.len() || trailing_newline {
            out.push_str(if ending.is_empty() {
                default_eol
            } else {
                ending
            });
        }
    }

    anyhow::ensure!(
        out.len() as u64 <= MAX_EDIT_BYTES,
        "Result exceeds edit size limit"
    );
    Ok(out)
}

fn plan_edits_from_bytes(
    path: &Path,
    raw_bytes: &[u8],
    base: &str,
    edits: &[EditOp],
    dry_run: bool,
    view: Option<&FileView>,
    edition: Option<&str>,
) -> Result<EditPlan> {
    let base = base.to_owned();
    let fresh = view.filter(|v| v.hash == base);
    let doc = decode_document(path, raw_bytes)?;
    let ResolvedEdits {
        mut spans,
        mut notices,
        real_edits,
        total_spans,
        trailing_newline,
    } = resolve_targets(&doc, path, edits, view, fresh, dry_run)?;
    let EditDocument {
        orig_lines,
        endings,
        default_eol,
        crlf,
        eol_count,
        has_bom,
        ..
    } = doc;
    if real_edits == 0 {
        return Ok(EditPlan::Unchanged { base });
    }

    plan::reconcile(&mut spans, &orig_lines, &mut notices)?;

    let formatted = if let Some(edition) = edition
        && !dry_run
        && !has_bom
        && (crlf == 0 || crlf == eol_count)
        && raw_bytes.len() as u64 <= format::LIMIT
        && edits.iter().all(|op| op.old_text.is_none())
        && format::apply(path, edition, &orig_lines, &mut spans).is_some()
    {
        notices.push("[rustfmt adjusted edited lines before verification]\n".into());
        true
    } else {
        false
    };

    // Copy coverage with the unchanged lines. A successful edit reveals its
    // replacement in the diff, not the rest of a partially read file.
    let full = [(1, orig_lines.len())];
    let seen = match fresh {
        Some(v) if v.full => full.as_slice(),
        Some(v) => v.ranges.as_slice(),
        None => &[],
    };
    let mut covered = Vec::new();
    let copy_coverage = |covered: &mut Vec<_>, start: usize, end: usize, dest: usize| {
        if start == end {
            return;
        }
        // Source slice is zero-based and half-open. Views are one-based inclusive.
        let first = seen.partition_point(|&(_, hi)| hi <= start);
        for &(lo, hi) in &seen[first..] {
            if lo > end {
                break;
            }
            covered.push((
                dest + (lo.max(start + 1) - start),
                dest + (hi.min(end) - start),
            ));
        }
    };

    // Reconstruct new lines
    let mut new_lines: Vec<String> = Vec::with_capacity(orig_lines.len() + 16);
    let mut new_endings: Vec<&str> = Vec::with_capacity(orig_lines.len() + 16);
    let mut replacements = Vec::new();
    let mut diff_hunks: Vec<String> = Vec::new();
    let mut cursor = 0usize;

    let mut shifts: Vec<String> = Vec::new();
    let mut last_context = None;
    for (index, span) in spans.iter().enumerate() {
        if cursor < span.start_line && shifts.len() < 4 {
            let delta = new_lines.len() as isize - cursor as isize;
            if delta != 0 {
                let s = cursor + 1;
                let e = span.start_line;
                if s == e {
                    shifts.push(format!("old {s} moved {delta:+}"));
                } else {
                    shifts.push(format!("old {s}..={e} moved {delta:+}"));
                }
            }
        }
        copy_coverage(&mut covered, cursor, span.start_line, new_lines.len());
        new_lines.extend_from_slice(&orig_lines[cursor..span.start_line]);
        new_endings.extend_from_slice(&endings[cursor..span.start_line]);
        let new_start_1 = new_lines.len() + 1;
        let old_count = span.end_line - span.start_line;
        let old_start_1 = if old_count == 0 && span.start_line == 0 {
            0
        } else {
            span.start_line + 1
        };
        let mut hunk = format!(
            "@@ -{old_start_1},{old_count} +{new_start_1},{} @@\n",
            span.replacement_lines.len()
        );
        // Show only unchanged neighbors, numbered in the resulting file.
        if old_count == 0 && span.start_line > cursor && last_context != Some(span.start_line - 1) {
            hunk.push_str(&format!(
                " {:>4} | {}\n",
                new_start_1 - 1,
                orig_lines[span.start_line - 1]
            ));
        }
        for (i, line) in orig_lines[span.start_line..span.end_line]
            .iter()
            .enumerate()
        {
            hunk.push_str(&format!("-{:>4} | {line}\n", span.start_line + 1 + i));
        }
        for (i, line) in span.replacement_lines.iter().enumerate() {
            hunk.push_str(&format!("+{:>4} | {line}\n", new_start_1 + i));
        }
        if old_count == 0
            && spans
                .get(index + 1)
                .is_none_or(|next| next.start_line > span.end_line)
            && let Some(line) = orig_lines.get(span.end_line)
        {
            hunk.push_str(&format!(
                " {:>4} | {line}\n",
                new_start_1 + span.replacement_lines.len()
            ));
            last_context = Some(span.end_line);
        }
        diff_hunks.push(hunk);
        new_lines.extend_from_slice(&span.replacement_lines);
        if !span.replacement_lines.is_empty() {
            let range = (new_start_1, new_lines.len());
            // A full insertion or a replacement of known lines is still known
            // when the returned diff is truncated. A fragment on an unseen
            // line may retain arbitrary original text. Formatter output also
            // needs a visible diff before it counts as read.
            if !formatted
                && (old_count == 0 || fresh.is_some_and(|v| v.covers(old_start_1, span.end_line)))
            {
                covered.push(range);
            } else {
                replacements.push(range);
            }
        }
        if let Some(explicit) = &span.explicit_endings {
            new_endings.extend_from_slice(explicit);
            cursor = span.end_line;
            continue;
        }
        // Keep each replaced line's ending. When lines shift, anchor unchanged
        // suffix context to the old end before assigning endings by position.
        let old = &orig_lines[span.start_line..span.end_line];
        let new = &span.replacement_lines;
        let suffix = if old.len() == new.len() {
            0
        } else {
            let prefix = old.iter().zip(new).take_while(|(a, b)| a == b).count();
            old[prefix..]
                .iter()
                .rev()
                .zip(new[prefix..].iter().rev())
                .take_while(|(a, b)| a == b)
                .count()
        };
        let shared = old.len().min(new.len()) - suffix;
        new_endings.extend_from_slice(&endings[span.start_line..span.start_line + shared]);
        let neighbour = new_endings.last().copied().unwrap_or(default_eol);
        new_endings.extend(std::iter::repeat_n(neighbour, new.len() - suffix - shared));
        new_endings.extend_from_slice(&endings[span.end_line - suffix..span.end_line]);
        if span.keep_last_ending && !new.is_empty() {
            *new_endings.last_mut().unwrap() = endings[span.end_line - 1];
        }
        cursor = span.end_line;
    }
    if cursor < orig_lines.len() && shifts.len() < 4 {
        let delta = new_lines.len() as isize - cursor as isize;
        if delta != 0 {
            shifts.push(format!("old >={} moved {delta:+}", cursor + 1));
        }
    }
    copy_coverage(&mut covered, cursor, orig_lines.len(), new_lines.len());
    new_lines.extend_from_slice(&orig_lines[cursor..]);
    new_endings.extend_from_slice(&endings[cursor..]);

    let out = encode_document(
        &new_lines,
        &new_endings,
        has_bom,
        trailing_newline,
        default_eol,
    )?;
    if out.as_bytes() == raw_bytes {
        return Ok(EditPlan::Unchanged { base });
    }
    let skipped = total_spans - real_edits;
    let header = if dry_run {
        format!(
            "[dryRun] Would apply {real_edits} edit(s) to {}:",
            path.display()
        )
    } else if skipped > 0 {
        format!(
            "Applied {real_edits} edit(s) to {} ({skipped} no-op skipped):",
            path.display()
        )
    } else {
        format!("Applied {real_edits} edit(s) to {}:", path.display())
    };
    let mut diff = format!("{header}\n{}{}", notices.concat(), diff_hunks.concat());
    if !dry_run && !shifts.is_empty() {
        diff.push_str(&format!("[line shift: {}]\n", shifts.join(", ")));
    }
    // Only a complete preview can grant additional coverage for unseen fragments.
    let known_ranges = covered.len();
    if diff.len() <= super::shell::EDIT_PREVIEW_BYTES {
        covered.extend(replacements);
    }
    Ok(EditPlan::Changed(PreparedEdit {
        diff,
        content: out,
        base,
        covered,
        known_ranges,
        read_full: fresh.is_some_and(|v| v.read_full),
        created_in_session: view.is_some_and(|v| v.created_in_session),
    }))
}

fn block_endings(text: &str) -> Vec<&'static str> {
    text.split_inclusive('\n')
        .map(|line| if line.ends_with("\r\n") { "\r\n" } else { "\n" })
        .collect()
}

fn split_replacement(new_text: &str) -> Vec<String> {
    if new_text.is_empty() {
        return Vec::new();
    }
    let norm = new_text.replace("\r\n", "\n");
    norm.strip_suffix('\n')
        .unwrap_or(&norm)
        .split('\n')
        .map(|s| s.to_string())
        .collect()
}

#[allow(clippy::too_many_arguments)]
fn resolve_text_edit(
    op_index: usize,
    lines: &[String],
    old_text: &str,
    new_text: &str,
    near_line: Option<usize>,
    replace_all: bool,
    trailing_newline: &mut bool,
    fragments: &mut FragmentBatch<'_>,
) -> Result<(Vec<ResolvedSpan>, Option<&'static str>)> {
    let needle_norm = old_text.replace("\r\n", "\n");
    if needle_norm.is_empty() {
        bail!("oldText cannot be empty");
    }
    let needle: Vec<&str> = needle_norm
        .strip_suffix('\n')
        .unwrap_or(&needle_norm)
        .split('\n')
        .collect();
    let mut notice = None;
    let mut literal_prefix = None;
    // Preserve whole-line priority for an unqualified patch. With nearLine,
    // rank all literal locations together, including embedded occurrences.
    let literal_only = replace_all || needle_norm.ends_with('\n');
    let mut matches = if literal_only || near_line.is_some() {
        Vec::new()
    } else {
        find_matches(lines, &needle, MatchMode::Exact)
    };
    if matches.is_empty() {
        let source = fragments.source;
        if replace_all {
            if fragments.replace_all(op_index, &needle_norm, new_text)? {
                return Ok((Vec::new(), None));
            }
        } else if let Some((at, start)) = select_literal(source, &needle_norm, near_line)? {
            let left = source[..at].rsplit('\n').next().unwrap();
            let right = source[at + needle_norm.len()..].split('\n').next().unwrap();
            if !literal_only && left.is_empty() && right.is_empty() {
                matches.push((start, Shift::None));
            } else if !literal_only
                && needle.len() == 1
                && !needle_norm.trim().is_empty()
                && left.trim_matches([' ', '\t']).is_empty()
                && right.trim_matches([' ', '\t']).is_empty()
            {
                if left.is_empty() {
                    matches.push((start, Shift::None));
                    notice = Some("matched ignoring trailing whitespace");
                } else {
                    literal_prefix = Some(left);
                    matches.push((start, Shift::Add(left)));
                    notice = Some("matched with uniform indentation adjustment");
                }
            } else {
                let repl_norm = new_text.replace("\r\n", "\n");
                if repl_norm == needle_norm {
                    fragments.skipped += 1;
                    fragments.skipped_ops.push((op_index, Some(start + 1)));
                    return Ok((Vec::new(), None));
                }
                let mut frag_start = at;
                let mut frag_line = start;
                let mut needle_s = needle_norm.as_str();
                let mut repl_s = repl_norm.as_str();
                while frag_start == 0 || source.as_bytes()[frag_start - 1] == b'\n' {
                    let Some(nl) = needle_s.find('\n') else {
                        break;
                    };
                    let head = &needle_s[..=nl];
                    let Some(rest_repl) = repl_s.strip_prefix(head) else {
                        break;
                    };
                    let rest_needle = &needle_s[head.len()..];
                    if rest_needle.is_empty() && !rest_repl.ends_with('\n') {
                        break;
                    }
                    frag_start += head.len();
                    frag_line += 1;
                    needle_s = rest_needle;
                    repl_s = rest_repl;
                }
                while needle_s.ends_with('\n') && repl_s.ends_with('\n') {
                    let tail_start = needle_s[..needle_s.len() - 1]
                        .rfind('\n')
                        .map_or(0, |i| i + 1);
                    let tail = &needle_s[tail_start..];
                    let Some(rest_repl) = repl_s.strip_suffix(tail) else {
                        break;
                    };
                    if !rest_repl.is_empty() && !rest_repl.ends_with('\n') {
                        break;
                    }
                    let rest_needle = &needle_s[..tail_start];
                    if rest_needle.is_empty() && !rest_repl.ends_with('\n') {
                        break;
                    }
                    needle_s = rest_needle;
                    repl_s = rest_repl;
                }
                if needle_s.is_empty() {
                    return Ok((
                        vec![ResolvedSpan {
                            op_index,
                            start_line: frag_line,
                            end_line: frag_line,
                            replacement_lines: split_replacement(repl_s),
                            no_op: false,
                            keep_last_ending: false,
                            explicit_endings: None,
                        }],
                        None,
                    ));
                }
                fragments.push(op_index, frag_start, frag_line, needle_s, repl_s.into());
                return Ok((Vec::new(), None));
            }
        }
        // Only relax after literal lookup fails. Require a real terminator on
        // the last matched line, independent of earlier ops in this batch.
        let terminated = needle_norm.ends_with('\n');
        let allow_block = terminated
            && needle.len() > 1
            && new_text.ends_with('\n')
            && !(fragments.mixed_eol && (old_text.contains("\r\n") || new_text.contains("\r\n")));
        if replace_all || (terminated && !allow_block) {
            return Err(plan::MissingText(
                op_index,
                format!(
                    "oldText not found (exact match required).\n{}",
                    closest_region_hint(lines, &needle, near_line)
                ),
            )
            .into());
        }
        if matches.is_empty() && !needle_norm.trim().is_empty() {
            let eligible = if terminated && !source.ends_with('\n') {
                &lines[..lines.len().saturating_sub(1)]
            } else {
                lines
            };
            matches = find_matches(eligible, &needle, MatchMode::Trailing);
            notice = Some("matched ignoring trailing whitespace");
            if matches.is_empty() {
                matches = find_matches(eligible, &needle, MatchMode::Indent);
                notice = Some(
                    "matched with uniform indentation adjustment (trailing whitespace ignored)",
                );
            }
        }
    }

    if matches.is_empty() {
        let hint = closest_region_hint(lines, &needle, near_line);
        return Err(plan::MissingText(op_index, format!("oldText not found.\n{hint}")).into());
    }

    if matches.len() > 1 {
        if let Some(near) = near_line {
            let near0 = near.saturating_sub(1);
            matches.sort_by_key(|(start, _)| start.abs_diff(near0));
            // Only disambiguate if strictly closer than 2nd candidate
            if matches[0].0.abs_diff(near0) < matches[1].0.abs_diff(near0) {
                matches.truncate(1);
            }
        }
        if matches.len() > 1 {
            let mut msg = format!(
                "Ambiguous oldText: found {} occurrences. Retry with `nearLine` or more surrounding context:\n",
                matches.len()
            );
            for (start, _) in matches.iter().take(5) {
                let ctx_start = start.saturating_sub(1);
                let ctx_end = (*start + needle.len() + 1).min(lines.len());
                msg.push_str(&format!("--- match at line {} ---\n", start + 1));
                for (i, l) in lines[ctx_start..ctx_end].iter().enumerate() {
                    msg.push_str(&format!("{:>4} | {l}\n", ctx_start + 1 + i));
                }
            }
            let line_nums: Vec<String> = matches
                .iter()
                .take(12)
                .map(|(s, _)| (s + 1).to_string())
                .collect();
            msg.push_str(&format!("Matching lines: {}", line_nums.join(", ")));
            bail!(msg);
        }
    }

    let repl_base = split_replacement(new_text);
    let mut out = Vec::new();
    for (start, shift) in matches {
        let end = start + needle.len();
        // A single literal match may omit the source indentation. If all
        // continuation lines already carry it, only the first line needs it.
        // Decide once per block: never flatten relative nesting line by line.
        let replacement_lines = if let Some(prefix) = literal_prefix
            && let [first, rest @ ..] = repl_base.as_slice()
            && !rest.is_empty()
            && !first.starts_with([' ', '\t'])
            && rest
                .iter()
                .all(|line| line.trim().is_empty() || line.starts_with(prefix))
        {
            notice = Some("preserved explicit continuation indentation");
            let mut replacement = repl_base.clone();
            replacement[0] = shift.apply(first)?;
            replacement
        } else {
            repl_base
                .iter()
                .map(|line| shift.apply(line))
                .collect::<Result<Vec<_>>>()?
        };
        let add_eol = end == lines.len() && !*trailing_newline && new_text.ends_with('\n');
        *trailing_newline |= add_eol;
        let no_op = !add_eol && &lines[start..end] == replacement_lines.as_slice();
        out.push(ResolvedSpan {
            op_index,
            start_line: start,
            end_line: end,
            replacement_lines,
            no_op,
            keep_last_ending: false,
            explicit_endings: None,
        });
    }
    Ok((out, notice))
}

struct FragmentHit {
    op_index: usize,
    start: usize,
    end: usize,
    line: usize,
    replacement: std::sync::Arc<str>,
}

struct FragmentBatch<'a> {
    mixed_eol: bool,
    // Normalized original bytes, including any final newline.
    source: &'a str,
    hits: Vec<FragmentHit>,
    count: usize,
    skipped: usize,
    skipped_ops: Vec<(usize, Option<usize>)>,
    single_op: bool,
}

// Single edits must also see overlapping candidates ("aaa" in "aaaa").
// Keep only the closest hit and a bounded diagnostic, even for dense input.
fn select_literal(
    source: &str,
    needle: &str,
    near: Option<usize>,
) -> Result<Option<(usize, usize)>> {
    let mut best = None;
    let mut distance = usize::MAX;
    let mut tied = false;
    let mut listed = Vec::new();
    let mut samples = Vec::new();
    let (mut cursor, mut line, mut count) = (0, 0, 0);
    while let Some(offset) = source[cursor..].find(needle) {
        let at = cursor + offset;
        line += source[cursor..at].matches('\n').count();
        if count < 12 {
            listed.push((line + 1).to_string());
            if samples.len() < 3 {
                samples.push((at, line));
            }
        }
        count += 1;
        let d = near.map_or(0, |n| n.abs_diff(line + 1));
        if d < distance {
            best = Some((at, line));
            distance = d;
            tied = false;
        } else if d == distance {
            tied = true;
        }
        // Further matches on the same line cannot break a tie. Avoid
        // repeatedly searching long, self-overlapping strings at every byte.
        if tied && count >= 12 {
            if near.is_none_or(|n| n <= line + 1) {
                break; // Early exit still reports a bounded sample.
            }
            let Some(next) = source[at..].find('\n') else {
                break;
            };
            cursor = at + next + 1;
            line += 1;
            continue;
        }
        cursor = at + needle.chars().next().unwrap().len_utf8();
        line += usize::from(needle.starts_with('\n'));
    }
    if tied {
        let mut msg = format!(
            "Ambiguous oldText: {} {count} occurrences. Matching lines: {}. Use more surrounding context or nearLine for distinct lines.",
            if count >= 12 { "at least" } else { "found" },
            listed.join(", ")
        );
        for (at, line) in samples {
            let before = &source[..at];
            let prefix = before.rsplit('\n').next().unwrap();
            let col = prefix.chars().count() + 1;
            let prev = before[..before.len() - prefix.len()]
                .lines()
                .next_back()
                .unwrap_or("");
            let mut rest = source[at..].lines();
            let suffix = rest.next().unwrap_or("");
            let next = rest.next().unwrap_or("");
            let left = prefix.char_indices().rev().nth(59).map_or(0, |(i, _)| i);
            msg.push_str(&format!(
                "\n--- line {}, column {col} ---\n{prev:.100}\n{}{suffix:.120}\n{next:.100}",
                line + 1,
                &prefix[left..]
            ));
        }
        bail!(msg);
    }
    Ok(best)
}

impl FragmentBatch<'_> {
    fn push(
        &mut self,
        op_index: usize,
        start: usize,
        line: usize,
        needle: &str,
        replacement: std::sync::Arc<str>,
    ) {
        if replacement.as_ref() == needle {
            self.skipped += 1;
            self.skipped_ops.push((op_index, Some(line + 1)));
        } else {
            self.count += 1;
            self.hits.push(FragmentHit {
                op_index,
                start,
                end: start + needle.len(),
                line,
                replacement,
            });
        }
    }

    fn replace_all(&mut self, op_index: usize, needle: &str, new_text: &str) -> Result<bool> {
        let replacement: std::sync::Arc<str> = new_text.replace("\r\n", "\n").into();
        let source = self.source;
        if replacement.as_ref() == needle {
            let found = source.contains(needle);
            if found {
                self.skipped += 1;
                self.skipped_ops.push((op_index, None));
            }
            return Ok(found);
        }
        // Dense global edits on a single line can otherwise allocate one
        // FragmentHit per byte. Only coalesce when no other op needs offsets.
        if self.single_op && !needle.contains('\n') && !replacement.contains('\n') {
            let mut start = 0;
            let mut size = source.len();
            for (line, text) in source.split('\n').enumerate() {
                let count = text.matches(needle).count();
                if count != 0 {
                    size = (size - count * needle.len())
                        .saturating_add(count.saturating_mul(replacement.len()));
                    anyhow::ensure!(
                        size as u64 <= MAX_EDIT_BYTES,
                        "Replacement exceeds edit size limit"
                    );
                    self.hits.push(FragmentHit {
                        op_index,
                        start,
                        end: start + text.len(),
                        line,
                        replacement: text.replace(needle, &replacement).into(),
                    });
                    self.count += count;
                }
                start += text.len() + 1;
            }
            return Ok(self.count != 0);
        }
        let mut line = 0;
        let mut prev = 0;
        let mut found = false;
        for (at, _) in source.match_indices(needle) {
            found = true;
            line += source[prev..at].matches('\n').count();
            prev = at;
            self.push(op_index, at, line, needle, replacement.clone());
        }
        Ok(found)
    }

    // Expand to whole-line diff hunks only after checking original byte intervals.
    fn merge(mut self, spans: &mut Vec<ResolvedSpan>, trailing_newline: &mut bool) -> Result<()> {
        self.hits.sort_unstable_by_key(|h| h.start);
        // Validate original byte intervals before stripping the terminal LF.
        // Otherwise two edits consuming that same LF can both be accepted.
        for pair in self.hits.windows(2) {
            if pair[0].end > pair[1].start {
                let (a, b) = if pair[0].op_index <= pair[1].op_index {
                    (pair[0].op_index, pair[1].op_index)
                } else {
                    (pair[1].op_index, pair[0].op_index)
                };
                bail!(
                    "Edit #{b}: Overlapping edits with Edit #{a} at line {}",
                    pair[1].line + 1
                );
            }
        }
        // Check aggregate expansion before allocating the replacement text.
        let mut size = self.source.len();
        for hit in &self.hits {
            size = size
                .saturating_sub(hit.end - hit.start)
                .saturating_add(hit.replacement.len());
        }
        anyhow::ensure!(
            size as u64 <= MAX_EDIT_BYTES,
            "Replacement exceeds edit size limit"
        );
        let source = self.source.strip_suffix('\n').unwrap_or(self.source);
        // A fragment removing a separator may abut an independent whole-line
        // edit. Use that replacement as the join suffix, not the old line.
        let mut following = HashMap::new();
        if !self.hits.is_empty() {
            for (i, span) in spans.iter().enumerate() {
                if span.start_line < span.end_line
                    && !span.replacement_lines.is_empty()
                    && span.explicit_endings.is_none()
                {
                    following.insert(span.start_line, i);
                }
            }
        }
        let mut hits = self.hits.iter().peekable();
        while let Some(first) = hits.peek() {
            let op_index = first.op_index;
            let start_line = first.line;
            let mut end_line = start_line;
            let mut cursor = source[..first.start].rfind('\n').map_or(0, |n| n + 1);
            let mut text = String::new();
            let mut ends_on_boundary = false;
            let mut deleted_lines = false;
            while let Some(hit) = hits.next_if(|h| h.line <= end_line) {
                if hit.start < cursor {
                    bail!(
                        "Edit #{}: Overlapping edits at line {}",
                        hit.op_index,
                        hit.line + 1
                    );
                }
                text.push_str(&source[cursor..hit.start]);
                cursor = hit.end.min(source.len());
                end_line = hit.line + source[hit.start..cursor].matches('\n').count();
                if hit.end <= source.len()
                    && source[..cursor].ends_with('\n')
                    && (hit.replacement.ends_with('\n')
                        || (text.is_empty() && hit.replacement.is_empty()))
                {
                    // A retained separator belongs to the current line; don't
                    // claim the following line and conflict with its own edit.
                    end_line -= 1;
                    if let Some(retained) = hit.replacement.strip_suffix('\n') {
                        text.push_str(retained);
                    } else {
                        deleted_lines = true;
                    }
                    ends_on_boundary = true;
                    break;
                } else if hit.end > source.len() {
                    deleted_lines = text.is_empty() && hit.replacement.is_empty();
                    text.push_str(&hit.replacement);
                    if !deleted_lines {
                        *trailing_newline = text.ends_with('\n');
                        if *trailing_newline {
                            text.pop();
                        }
                    }
                } else {
                    text.push_str(&hit.replacement);
                }
            }
            if !ends_on_boundary {
                if cursor < source.len()
                    && source[..cursor].ends_with('\n')
                    && let Some(i) = following.remove(&end_line)
                {
                    let next = &mut spans[i];
                    text.push_str(&next.replacement_lines.join("\n"));
                    end_line = next.end_line - 1;
                    next.no_op = true; // incorporated in this hunk
                } else {
                    text.push_str(source[cursor..].split('\n').next().unwrap());
                }
            }
            spans.push(ResolvedSpan {
                op_index,
                start_line,
                end_line: end_line + 1,
                replacement_lines: if deleted_lines {
                    Vec::new()
                } else {
                    text.split('\n').map(str::to_string).collect()
                },
                no_op: false,
                // When a fragment joins two lines, the separator after the
                // second line is outside the match and must survive intact.
                explicit_endings: None,
                keep_last_ending: !ends_on_boundary && end_line > start_line,
            });
        }
        Ok(())
    }
}

#[derive(Clone, Copy)]
enum MatchMode {
    Exact,
    Trailing,
    Indent,
}

// Compare actual whitespace bytes rather than guessing a tab width. Every
// nonblank line must have exactly the same prefix added or removed.
#[derive(Clone, Copy, PartialEq, Eq, Default)]
enum Shift<'a> {
    #[default]
    None,
    Add(&'a str),
    Remove(&'a str),
}

impl Shift<'_> {
    fn apply(self, line: &str) -> Result<String> {
        if line.trim().is_empty() {
            return Ok(line.to_owned());
        }
        match self {
            Self::None => Ok(line.to_owned()),
            Self::Add(prefix) => Ok(format!("{prefix}{line}")),
            Self::Remove(prefix) => line.strip_prefix(prefix).map(str::to_owned).ok_or_else(|| {
                anyhow!("Cannot apply indentation shift to newText; use exact original indentation")
            }),
        }
    }
}

fn find_matches<'a>(
    lines: &'a [String],
    needle: &[&'a str],
    mode: MatchMode,
) -> Vec<(usize, Shift<'a>)> {
    lines
        .windows(needle.len())
        .enumerate()
        .filter_map(|(start, region)| {
            let mut shift = None;
            for (a, &b) in region.iter().zip(needle) {
                if matches!(mode, MatchMode::Exact) {
                    if a != b {
                        return None;
                    }
                    continue;
                }
                let a = a.trim_end_matches([' ', '\t']);
                let b = b.trim_end_matches([' ', '\t']);
                if matches!(mode, MatchMode::Trailing) {
                    if a != b {
                        return None;
                    }
                    continue;
                }
                if a.is_empty() && b.is_empty() {
                    continue;
                }
                let delta = if a == b {
                    Shift::None
                } else if let Some(prefix) = a
                    .strip_suffix(b)
                    .filter(|p| p.trim_matches([' ', '\t']).is_empty())
                {
                    Shift::Add(prefix)
                } else {
                    let prefix = b
                        .strip_suffix(a)
                        .filter(|p| p.trim_matches([' ', '\t']).is_empty())?;
                    Shift::Remove(prefix)
                };
                if shift.is_some_and(|prev| prev != delta) {
                    return None;
                }
                shift = Some(delta);
            }
            Some((start, shift.unwrap_or_default()))
        })
        .collect()
}

fn closest_region_hint(lines: &[String], needle: &[&str], near: Option<usize>) -> String {
    if lines.is_empty() {
        return "File is empty.".into();
    }
    // Sample at most eight positions. Keep failed searches linear in file size.
    let mut anchors = Vec::new();
    for k in 0..8 {
        let i = k * (needle.len() - 1) / 7;
        if anchors.last().is_some_and(|&(idx, _)| idx == i) {
            continue;
        }
        let text = needle[i].trim();
        if !text.is_empty() {
            anchors.push((i, text));
        }
    }
    let mut best = None;
    for start in 0..lines.len() {
        let mut score = 0;
        for &(offset, text) in &anchors {
            let Some(line) = lines.get(start + offset) else {
                continue;
            };
            let actual = line.trim();
            if actual == text {
                score += 4 + text.len().min(48);
            } else {
                let common = actual
                    .bytes()
                    .zip(text.bytes())
                    .take(48)
                    .take_while(|(a, b)| a == b)
                    .count();
                if common >= 3 {
                    score += common;
                }
            }
        }
        let distance = near.map_or(0, |n| n.abs_diff(start + 1));
        if score > 0 && best.is_none_or(|(s, d, _)| score > s || (score == s && distance < d)) {
            best = Some((score, distance, start));
        }
    }
    let Some((_, _, start)) = best else {
        // Diagnostic only: never turn these hints into edit matches.
        let (line, reason) = if let Some(n) = near.filter(|&n| n > 0 && n <= lines.len()) {
            (n, "requested nearLine")
        } else {
            // Try one distinctive identifier in one pass. Don't guess between lines.
            let separator = |c: char| !c.is_alphanumeric() && c != '_';
            let anchor = anchors
                .iter()
                .flat_map(|(_, text)| text.split(separator))
                .filter(|word| {
                    word.len() <= 64
                        && word.chars().count() >= 8
                        && word.contains(char::is_alphabetic)
                })
                .max_by_key(|word| word.len());
            let unique = anchor.and_then(|word| {
                let mut hits = lines
                    .iter()
                    .enumerate()
                    .filter(|(_, s)| s.split(separator).any(|part| part == word));
                let (first, _) = hits.next()?;
                hits.next().is_none().then_some(first + 1)
            });
            let Some(n) = unique else {
                return "No similar region found. Read the target again.".into();
            };
            (n, "possible location by shared identifier")
        };
        let mut hint = format!("No matching region. Context at line {line} ({reason}):\n");
        for (i, actual) in lines
            .iter()
            .enumerate()
            .take(line + 3)
            .skip(line.saturating_sub(4))
        {
            hint.push_str(&format!("{:>4} | {:.180}\n", i + 1, actual));
        }
        return hint;
    };
    const MAX_HINT_LINES: usize = 20;
    let mut hint = format!("Closest region near line {}:\n", start + 1);
    let mut focus = start;
    let mut saw_diff = false;
    for (offset, (&expected, actual)) in needle.iter().zip(&lines[start..]).enumerate() {
        if expected != actual {
            saw_diff = true;
            focus += offset;
            let col = expected
                .chars()
                .zip(actual.chars())
                .take_while(|(a, b)| a == b)
                .count();
            let line_no = focus + 1;
            hint.push_str(&format!(
                "First difference at line {line_no}, column {}:\n  oldText: {:.180}\n  file:    {:.180}\n",
                col + 1,
                expected,
                actual
            ));
            if needle.get(offset + 1).is_some_and(|next| *next == actual) {
                hint.push_str(&format!(
                    "Hint: extra line in oldText (next oldText line matches file line {line_no}).\n"
                ));
            } else if lines.get(focus + 1).is_some_and(|next| next == expected) {
                hint.push_str(&format!(
                    "Hint: missing line in oldText (expected line matches file line {}).\n",
                    line_no + 1
                ));
            }
            break;
        }
    }
    if !saw_diff && needle.len() > lines.len().saturating_sub(start) {
        focus = lines.len().saturating_sub(1);
        hint.push_str(&format!(
            "First difference at line {}: oldText extends past end of file ({} lines).\n",
            lines.len() + 1,
            lines.len()
        ));
    }
    let region_start = start.saturating_sub(1);
    let region_end = (start + needle.len() + 1).min(lines.len());
    let (win_start, win_end) = if region_end.saturating_sub(region_start) <= MAX_HINT_LINES {
        (region_start, region_end)
    } else {
        let half = MAX_HINT_LINES / 2;
        let mut ws = focus.saturating_sub(half).max(region_start);
        let mut we = (ws + MAX_HINT_LINES).min(region_end);
        if we - ws < MAX_HINT_LINES {
            ws = we.saturating_sub(MAX_HINT_LINES).max(region_start);
        }
        if we > lines.len() {
            we = lines.len();
        }
        (ws, we)
    };
    for (i, line) in lines.iter().enumerate().take(win_end).skip(win_start) {
        hint.push_str(&format!("{:>4} | {:.180}\n", i + 1, line));
    }
    if win_start > region_start || win_end < region_end {
        hint.push_str(&format!(
            "... (showing lines {}..{} of matched region {}..{})\n",
            win_start + 1,
            win_end,
            region_start + 1,
            region_end
        ));
    }
    hint
}

/// Persist a rename. Not every filesystem supports this, so it is best effort.
pub fn sync_parent(path: &Path) {
    #[cfg(unix)]
    if let Some(dir) = path.parent().and_then(|p| fs::File::open(p).ok()) {
        let _ = dir.sync_all();
    }
    #[cfg(not(unix))]
    let _ = path;
}

pub fn atomic_write_checked(
    path: &Path,
    bytes: &[u8],
    check: impl FnOnce() -> Result<()>,
) -> Result<()> {
    atomic_write_with_permissions(
        path,
        bytes,
        fs::metadata(path).ok().map(|m| m.permissions()),
        false,
        check,
    )
}

pub(super) fn atomic_write_with_permissions(
    path: &Path,
    bytes: &[u8],
    existing_perms: Option<fs::Permissions>,
    create_only: bool,
    check: impl FnOnce() -> Result<()>,
) -> Result<()> {
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent)?;
    let raw_name = path.file_name().and_then(|s| s.to_str()).unwrap_or("edit");
    let short_name = truncate_utf8_bytes(raw_name, 64);
    let tmp = parent.join(format!(
        ".{short_name}.tmp.{}",
        uuid::Uuid::new_v4().simple()
    ));
    let mut f = fs::File::create_new(&tmp)?;
    let result = (|| -> Result<()> {
        if let Some(perms) = existing_perms {
            f.set_permissions(perms)?;
        }
        f.write_all(bytes)?;
        f.sync_all()?;
        drop(f);
        check()?;
        if create_only {
            // Publish without replacing a file created concurrently by another process.
            fs::hard_link(&tmp, path)?;
            let _ = fs::remove_file(&tmp);
        } else {
            fs::rename(&tmp, path)?;
        }
        sync_parent(path);
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(tmp);
    }
    result
}

fn truncate_utf8_bytes(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut end = 0;
    for (idx, ch) in s.char_indices() {
        if idx + ch.len_utf8() > max_bytes {
            break;
        }
        end = idx + ch.len_utf8();
    }
    &s[..end]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn document_roundtrip_preserves_bom_mixed_endings_and_empty_lines() {
        let path = Path::new("fixture");
        for text in [
            "",
            "\u{feff}",
            "\n",
            "\u{feff}a\r\n\nb",
            "a\r\n\r\n",
            "a\nb\r\n",
        ] {
            let doc = decode_document(path, text.as_bytes()).unwrap();
            assert_eq!(
                encode_document(
                    &doc.orig_lines,
                    &doc.endings,
                    doc.has_bom,
                    doc.trailing_newline,
                    doc.default_eol
                )
                .unwrap(),
                text
            );
        }
        assert!(decode_document(path, &[0xff]).is_err());
    }

    #[test]
    fn resumed_coverage_requires_a_clean_read_of_the_same_path_and_version() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("a");
        let other = dir.path().join("b");
        let bytes = b"one\ntwo\n";
        let mut old = FileViewTracker::default();
        old.record_ranges(&file, bytes, 2, &[(1, 2)], true);
        let stamps = old.line_stamps();
        let mut views = FileViewTracker::resume(&stamps);
        views.record_ranges(&other, bytes, 2, &[(2, 2)], false);
        assert!(!views.is_fresh(&other, bytes));
        views.record_ranges(&file, bytes, 2, &[], false);
        assert!(!views.is_fresh(&file, bytes));
        let mut views = FileViewTracker::resume(&stamps);
        views.clear();
        views.record_ranges(&file, bytes, 2, &[(2, 2)], false);
        assert!(!views.is_fresh(&file, bytes));
        let mut views = FileViewTracker::resume(&stamps);
        views.record_ranges(&file, bytes, 2, &[(2, 2)], false);
        assert!(views.is_fresh(&file, bytes));
        assert!(!views.snapshot(&file).unwrap().read_full);
        assert!(!views.is_fresh(&file, b"changed\ntwo\n"));
    }

    #[test]
    fn retain_after_compaction_keeps_visible_tail_and_stamps_older_views() {
        let dir = tempfile::tempdir().unwrap();
        let kept = dir.path().join("kept.py");
        let older = dir.path().join("older.py");
        let kept_bytes = b"def kept():\n    return 1\n";
        let older_bytes = b"def older():\n    return 2\n";
        let mut views = FileViewTracker::default();
        views.record_ranges(&kept, kept_bytes, 2, &[(1, 2)], true);
        views.record_ranges(&older, older_bytes, 2, &[(1, 2)], true);

        let keep_set = std::collections::HashSet::from([kept.clone()]);
        let dropped = views.invalidated_after_compaction(&keep_set);
        assert_eq!(dropped, vec![file_key(&older)]);

        views.retain_after_compaction(&keep_set);
        assert!(views.is_fresh(&kept, kept_bytes));
        assert!(!views.is_fresh(&kept, b"def kept():\n    return 99\n"));
        assert!(!views.is_fresh(&older, older_bytes));
        // A clean partial read of the unchanged older file restores full coverage via resumed stamps.
        views.record_ranges(&older, older_bytes, 2, &[(1, 1)], false);
        assert!(views.is_fresh(&older, older_bytes));
    }

    fn apply_edits(
        path: &Path,
        edits: &[EditOp],
        dry_run: bool,
        views: &mut FileViewTracker,
    ) -> Result<String> {
        let prepared = prepare_edits(path, edits, dry_run, views.snapshot(path))?;
        if !dry_run {
            atomic_write_checked(path, prepared.content.as_bytes(), || Ok(()))?;
            prepared.record_view(path, views);
        }
        Ok(prepared.diff)
    }

    #[test]
    fn tolerant_indent_and_crlf_preservation() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("demo.rs");
        fs::write(
            &file,
            "fn main() {\r\n    let x = 1;\r\n    println!(\"{x}\");\r\n}\r\n",
        )
        .unwrap();
        let mut views = FileViewTracker::default();
        let diff = apply_edits(
            &file,
            &[EditOp {
                old_text: Some("let x = 1;".into()),
                new_text: "let x = 42;".into(),
                near_line: None,
                replace_all: false,
                start_line: None,
                end_line: None,
                before_line: None,
                after_line: None,
            }],
            false,
            &mut views,
        )
        .unwrap();
        assert!(diff.contains("+   2 |     let x = 42;"));
        let after = fs::read_to_string(&file).unwrap();
        assert!(after.contains("\r\n    let x = 42;\r\n"));
    }

    fn text_edit(old: &str, new: &str) -> EditOp {
        serde_json::from_value(serde_json::json!({"oldText": old, "newText": new})).unwrap()
    }

    #[test]
    fn mixed_line_endings_and_missing_final_newline_are_preserved() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("mixed");
        let mut views = FileViewTracker::default();
        fs::write(&file, "a\nb\r\nc").unwrap();
        apply_edits(&file, &[text_edit("c", "c1\nc2")], false, &mut views).unwrap();
        assert_eq!(fs::read(&file).unwrap(), b"a\nb\r\nc1\nc2");
        apply_edits(&file, &[text_edit("b", "b1\nb2")], false, &mut views).unwrap();
        assert_eq!(fs::read(&file).unwrap(), b"a\nb1\r\nb2\r\nc1\nc2");
        apply_edits(&file, &[text_edit("a", "")], false, &mut views).unwrap();
        assert_eq!(fs::read(&file).unwrap(), b"b1\r\nb2\r\nc1\nc2");
    }

    #[test]
    fn multiline_edits_preserve_individual_endings_and_shifted_context() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("mixed");
        let mut views = FileViewTracker::default();
        fs::write(&file, "header\r\nalpha\nbeta\r\ngamma\ntail").unwrap();
        let change = text_edit("alpha\nbeta\ngamma", "alpha\nBETA\ngamma");
        apply_edits(&file, &[change], false, &mut views).unwrap();
        assert_eq!(
            fs::read(&file).unwrap(),
            b"header\r\nalpha\nBETA\r\ngamma\ntail"
        );

        let insert = text_edit("alpha\nBETA", "alpha\nextra\nBETA");
        apply_edits(&file, &[insert], false, &mut views).unwrap();
        assert_eq!(
            fs::read(&file).unwrap(),
            b"header\r\nalpha\nextra\nBETA\r\ngamma\ntail"
        );
        let delete = text_edit("alpha\nextra\nBETA", "alpha\nBETA");
        apply_edits(&file, &[delete], false, &mut views).unwrap();
        assert_eq!(
            fs::read(&file).unwrap(),
            b"header\r\nalpha\nBETA\r\ngamma\ntail"
        );
    }

    #[test]
    fn fragments_inside_lines_need_to_be_unique_or_explicit() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("f");
        let mut views = FileViewTracker::default();
        fs::write(&file, "x(1, 1);\ny(1);\nz\n").unwrap();
        let err = apply_edits(&file, &[text_edit("1", "2")], false, &mut views).unwrap_err();
        assert!(err.to_string().contains("3 occurrences"), "{err}");
        let mut all = text_edit("1", "2");
        all.replace_all = true;
        apply_edits(&file, &[all], false, &mut views).unwrap();
        assert_eq!(fs::read_to_string(&file).unwrap(), "x(2, 2);\ny(2);\nz\n");
        apply_edits(&file, &[text_edit(");\ny", ") + y")], false, &mut views).unwrap();
        assert_eq!(fs::read_to_string(&file).unwrap(), "x(2, 2) + y(2);\nz\n");
        let mut near = text_edit("2", "é");
        near.near_line = Some(1);
        // Three candidates on the same line stay ambiguous even with nearLine.
        assert!(apply_edits(&file, &[near], false, &mut views).is_err());
    }

    #[test]
    fn batch_fragments_share_original_byte_offsets_across_lines() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("f");
        let mut views = FileViewTracker::default();
        let original = "甲🙂甲a\r\nb末尾\r\n";
        fs::write(&file, original).unwrap();
        let mut all = text_edit("甲", "较长");
        all.replace_all = true;
        let overlap = [all.clone(), text_edit("🙂甲", "x")];
        let err = apply_edits(&file, &overlap, false, &mut views).unwrap_err();
        assert!(err.to_string().contains("Overlapping edits"));
        assert_eq!(fs::read_to_string(&file).unwrap(), original);
        let edits = [
            text_edit("尾\n", "!"),
            text_edit("a\nb", "X\nY"),
            all,
            text_edit("🙂", ""),
        ];
        apply_edits(&file, &edits, false, &mut views).unwrap();
        assert_eq!(fs::read_to_string(&file).unwrap(), "较长较长X\r\nY末!");
    }
    #[test]
    fn truncated_diff_preserves_known_replacements_but_not_unseen_fragments() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("partial");
        let mut views = FileViewTracker::default();
        let original = b"replace me\nsecret prefix TARGET\n";
        fs::write(&file, original).unwrap();
        views.record_ranges(&file, original, 2, &[(1, 1)], false);
        let ops = serde_json::from_value::<Vec<EditOp>>(serde_json::json!([
            {"startLine":1,"newText":"known line\n".repeat(1000).trim_end()},
            {"oldText":"TARGET","newText":"updated"}
        ]))
        .unwrap();
        apply_edits(&file, &ops, false, &mut views).unwrap();
        let view = views.snapshot(&file).unwrap();
        assert!(view.covers(1, 1000));
        assert!(!view.covers(1001, 1001));
        let patch =
            serde_json::from_value(serde_json::json!({"startLine":47,"newText":"fixed"})).unwrap();
        apply_edits(&file, &[patch], false, &mut views).unwrap();
        assert_eq!(
            fs::read_to_string(&file).unwrap().lines().nth(46),
            Some("fixed")
        );
    }

    #[test]
    fn partial_reads_follow_edits_without_exposing_unread_lines() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("partial");
        let mut views = FileViewTracker::default();
        let original = b"first\nsecond\nthird\nfourth\nPROTECTED\n";
        fs::write(&file, original).unwrap();
        views.record_ranges(&file, original, 5, &[(1, 1), (3, 4)], false);
        let line = |n, text| {
            serde_json::from_value(serde_json::json!({
                "startLine": n, "endLine": n, "newText": text
            }))
            .unwrap()
        };
        apply_edits(&file, &[line(1, "FIRST")], false, &mut views).unwrap();
        assert!(apply_edits(&file, &[line(5, "BLIND")], false, &mut views).is_err());
        apply_edits(&file, &[line(1, "A\nB\nC"), line(3, "")], false, &mut views).unwrap();
        let bytes = fs::read(&file).unwrap();
        assert_eq!(bytes, b"A\nB\nC\nsecond\nfourth\nPROTECTED\n");
        let view = views.snapshot(&file).unwrap();
        assert_eq!(view.hash, sha256_hex(&bytes));
        assert!(view.covers(1, 3));
        assert!(!view.covers(4, 4));
        assert!(view.covers(5, 5));
        assert!(!view.covers(6, 6));
        assert!(!view.full);
    }

    #[test]
    fn guards_stale_line_edits_and_disambiguates_near_line() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("dup.txt");
        fs::write(&file, "a\ntarget\nb\nc\ntarget\nd\n").unwrap();
        let mut views = FileViewTracker::default();

        // Line edit without read fails
        assert!(
            apply_edits(
                &file,
                &[EditOp {
                    old_text: None,
                    new_text: "X".into(),
                    near_line: None,
                    replace_all: false,
                    start_line: Some(1),
                    end_line: Some(1),
                    before_line: None,
                    after_line: None,
                }],
                false,
                &mut views,
            )
            .is_err()
        );

        // Ambiguous without nearLine
        let err = apply_edits(
            &file,
            &[EditOp {
                old_text: Some("target".into()),
                new_text: "REPLACED".into(),
                near_line: None,
                replace_all: false,
                start_line: None,
                end_line: None,
                before_line: None,
                after_line: None,
            }],
            false,
            &mut views,
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("Matching lines: 2, 5"));

        // Resolved with nearLine=5
        apply_edits(
            &file,
            &[EditOp {
                old_text: Some("target".into()),
                new_text: "REPLACED".into(),
                near_line: Some(5),
                replace_all: false,
                start_line: None,
                end_line: None,
                before_line: None,
                after_line: None,
            }],
            false,
            &mut views,
        )
        .unwrap();
        let after = fs::read_to_string(&file).unwrap();
        assert_eq!(after, "a\ntarget\nb\nc\nREPLACED\nd\n");
    }

    #[test]
    fn tolerant_indent_preserves_tabs_on_tab_indented_files() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("tabs.go");
        fs::write(&file, "func main() {\n\t\told()\n\t\tkeep()\n}\n").unwrap();
        let mut views = FileViewTracker::default();
        views.record(&file, &fs::read(&file).unwrap());
        apply_edits(
            &file,
            &[EditOp {
                old_text: Some("\told()\n\tkeep()".into()),
                new_text: "\tupdated()\n\tkeep()".into(),
                near_line: None,
                replace_all: false,
                start_line: None,
                end_line: None,
                before_line: None,
                after_line: None,
            }],
            false,
            &mut views,
        )
        .unwrap();
        assert_eq!(
            fs::read_to_string(&file).unwrap(),
            "func main() {\n\t\tupdated()\n\t\tkeep()\n}\n"
        );
    }

    #[test]
    fn unsafe_approximations_and_missing_replacements_fail_closed() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("demo.py");
        let mut views = FileViewTracker::default();
        let source = "def f():\n    if ok:\n        work()\nx = 'a—b'\n";
        fs::write(&file, source).unwrap();
        for op in [
            text_edit("if ok:\n  work()", "if ok:\n  other()"),
            text_edit("x = 'a-b'", "other"),
            text_edit("x  = 'a—b'", "other"),
            text_edit("work()", "n\0ul"),
        ] {
            for dry in [false, true] {
                assert!(apply_edits(&file, std::slice::from_ref(&op), dry, &mut views).is_err());
                assert_eq!(fs::read_to_string(&file).unwrap(), source);
            }
        }
        for bad in [
            serde_json::json!({"oldText":"work()"}),
            serde_json::json!({"startLine":1,"newText":null}),
        ] {
            assert!(serde_json::from_value::<EditOp>(bad).is_err());
        }
        let diff = apply_edits(
            &file,
            &[text_edit("if ok:\n    work()", "if ok:\n    other()")],
            false,
            &mut views,
        )
        .unwrap();
        assert!(diff.contains("uniform indentation"));
        assert_eq!(
            fs::read_to_string(&file).unwrap(),
            source.replace("work()", "other()")
        );
    }

    #[test]
    fn literal_replacements_follow_string_semantics_at_boundaries() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("f");
        for len in 1..=5 {
            for bits in 0..1 << len {
                let input: String = (0..len)
                    .map(|i| if bits & (1 << i) == 0 { 'a' } else { '\n' })
                    .collect();
                fs::write(&file, &input).unwrap();
                for old in ["a", "aa", "\n", "a\n", "\na", "\n\n", "a\na"] {
                    for new in ["", "b", "b\n", "\n", "\n🐈\n"] {
                        let expected = input.replace(old, new);
                        if expected == input {
                            continue;
                        }
                        let mut op = text_edit(old, new);
                        op.replace_all = true;
                        let prepared = prepare_edits(&file, &[op], false, None).unwrap();
                        assert_eq!(prepared.content, expected, "{input:?} {old:?} -> {new:?}");
                    }
                }
            }
        }
    }

    #[test]
    fn deletion_and_join_keep_the_next_line_independent() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("f");
        fs::write(&path, "a\r\nb\nc\r\n").unwrap();
        let prepared = prepare_edits(
            &path,
            &[text_edit("a\n", ""), text_edit("b", "B")],
            false,
            None,
        )
        .unwrap();
        assert_eq!(prepared.content, "B\nc\r\n");
        let joined = prepare_edits(&path, &[text_edit("a\n", "X")], false, None).unwrap();
        assert_eq!(joined.content, "Xb\nc\r\n");
        fs::write(&path, "a".repeat(8193)).unwrap();
        let mut op = text_edit("a", &"b".repeat(8192));
        op.replace_all = true;
        assert!(
            prepare_edits(&path, &[op], false, None)
                .err()
                .unwrap()
                .to_string()
                .contains("size limit")
        );
    }

    #[test]
    fn literal_global_and_explicit_final_newlines() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("f");
        let mut views = FileViewTracker::default();
        fs::write(&file, "a\na = a\nold").unwrap();
        let mut all = text_edit("a", "b");
        all.replace_all = true;
        apply_edits(&file, &[all, text_edit("old", "new\n")], false, &mut views).unwrap();
        assert_eq!(fs::read_to_string(&file).unwrap(), "b\nb = b\nnew\n");
        apply_edits(&file, &[text_edit("new\n", "end")], false, &mut views).unwrap();
        assert_eq!(fs::read_to_string(&file).unwrap(), "b\nb = b\nend");
        let mut first = text_edit("b\n", "B\n");
        first.near_line = Some(1);
        apply_edits(
            &file,
            &[first, text_edit("b = b", "pair")],
            false,
            &mut views,
        )
        .unwrap();
        assert_eq!(fs::read_to_string(&file).unwrap(), "B\npair\nend");
        assert!(apply_edits(&file, &[text_edit("end\n", "bad")], false, &mut views).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn preview_and_commit_both_reject_symlinks() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("f");
        let link = dir.path().join("l");
        fs::write(&file, "a").unwrap();
        std::os::unix::fs::symlink(&file, &link).unwrap();
        for dry in [true, false] {
            assert!(
                prepare_edits(&link, &[text_edit("a", "b")], dry, None)
                    .err()
                    .unwrap()
                    .to_string()
                    .contains("symlink")
            );
        }
    }

    #[test]
    fn atomic_write_handles_near_name_max_filenames() {
        let dir = tempfile::tempdir().unwrap();
        let long_name = format!("{}.txt", "a".repeat(235));
        let file = dir.path().join(&long_name);
        atomic_write_checked(&file, b"ok\n", || Ok(())).unwrap();
        assert_eq!(fs::read_to_string(&file).unwrap(), "ok\n");
    }

    #[test]
    fn before_line_anchors_on_read_target_and_shows_neighbors() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("battle.gd");
        let bytes = b"previous\nelse:\n    body\n";
        fs::write(&file, bytes).unwrap();
        let mut views = FileViewTracker::default();
        views.record_ranges(&file, bytes, 3, &[(2, 2)], false);
        for invalid in [
            serde_json::json!({"beforeLine":1}),
            serde_json::json!({"beforeLine":0}),
            serde_json::json!({"beforeLine":4}),
            serde_json::json!({"beforeLine":2,"afterLine":1}),
        ] {
            let mut op = invalid;
            op["newText"] = "bad".into();
            assert!(
                apply_edits(
                    &file,
                    &[serde_json::from_value(op).unwrap()],
                    false,
                    &mut views
                )
                .is_err()
            );
        }
        let op = serde_json::from_value(
            serde_json::json!({"beforeLine":2,"newText":"elif pylon:\n    draw()"}),
        )
        .unwrap();
        let diff = apply_edits(&file, &[op], false, &mut views).unwrap();
        assert!(
            diff.contains(
                "    1 | previous\n+   2 | elif pylon:\n+   3 |     draw()\n    4 | else:"
            ),
            "{diff}"
        );
        let targets = [(
            "battle.gd".into(),
            file.clone(),
            sha256_hex(&fs::read(&file).unwrap()),
        )];
        let context = verify_context(
            "at: reload (res://battle.gd:4)\n battle.gd:4:1\n other.gd:1",
            dir.path(),
            &targets,
        );
        assert_eq!(context.matches("[verify context:").count(), 1);
        assert!(context.contains("    3 |     draw()\n>   4 | else:\n    5 |     body"));
        fs::write(&file, "changed").unwrap();
        assert!(verify_context("battle.gd:1", dir.path(), &targets).is_empty());
    }

    #[test]
    fn pytest_context_dedup_needs_the_complete_local_excerpt() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("test_a.py");
        let source = "def test_it():\n    assert foo()\n\n";
        fs::write(&file, source).unwrap();
        let targets = [("test_a.py".into(), file, sha256_hex(source.as_bytes()))];
        let context = |excerpt: &str| {
            verify_context(
                &format!("{excerpt}\nE AssertionError\ntest_a.py:2: AssertionError"),
                dir.path(),
                &targets,
            )
        };
        assert!(context("    def test_it():\n>       assert foo()").is_empty());
        for partial in [
            ">       assert foo()",
            "def other():\n> assert foo()",
            "def test_it():\nassert foo()",
        ] {
            assert!(context(partial).contains("test_a.py:2"));
        }
        assert!(!already_shown(
            "def test_it():\n> assert foo()",
            &["def test_it():", "assert foo()", "work()"],
            1
        ));
        assert!(already_shown(
            "> assert foo()\nwork()",
            &["assert foo()", "work()"],
            0
        ));
    }

    #[test]
    fn verify_context_matches_python_traceback_and_dot_slash_paths() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("quota.py");
        let source = "def allow(x):\n    if x < 0:\n        raise ValueError()\n    return True\n";
        fs::write(&file, source).unwrap();
        let targets = [(
            "quota.py".into(),
            file.clone(),
            sha256_hex(source.as_bytes()),
        )];
        let py_tb = format!(
            "Traceback (most recent call last):\n  File \"{}\", line 3, in allow\n    raise ValueError()\nValueError\n",
            file.display()
        );
        let ctx = verify_context(&py_tb, dir.path(), &targets);
        assert_eq!(ctx.matches("[verify context:").count(), 1, "{ctx}");
        assert!(ctx.contains(">   3 |         raise ValueError()"), "{ctx}");

        let dot_ctx = verify_context("error at ./quota.py:2", dir.path(), &targets);
        assert_eq!(dot_ctx.matches("[verify context:").count(), 1, "{dot_ctx}");
        assert!(dot_ctx.contains(">   2 |     if x < 0:"), "{dot_ctx}");
    }

    #[test]
    fn diff_reports_deterministic_line_shift_only_when_lines_move() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("shift.txt");
        fs::write(&file, "a\nb\nc\nd\n").unwrap();
        let mut views = FileViewTracker::default();
        views.record(&file, b"a\nb\nc\nd\n");

        let same_len: EditOp = serde_json::from_value(serde_json::json!({
            "startLine": 2,
            "endLine": 2,
            "newText": "B"
        }))
        .unwrap();
        let diff_same = apply_edits(&file, &[same_len], false, &mut views).unwrap();
        assert!(!diff_same.contains("[line shift:"), "{diff_same}");

        let insert: EditOp = serde_json::from_value(serde_json::json!({
            "beforeLine": 2,
            "newText": "x\ny"
        }))
        .unwrap();
        let diff_shift = apply_edits(&file, &[insert], false, &mut views).unwrap();
        assert!(
            diff_shift.contains("[line shift: old >=2 moved +2]"),
            "{diff_shift}"
        );
    }

    #[test]
    fn edit_op_accepts_digit_string_line_numbers_and_rejects_invalid_strings() {
        let op: EditOp = serde_json::from_value(serde_json::json!({
            "startLine": "44",
            "endLine": "103",
            "nearLine": null,
            "newText": ""
        }))
        .unwrap();
        assert_eq!(op.start_line, Some(44));
        assert_eq!(op.end_line, Some(103));
        assert_eq!(op.near_line, None);
        assert_eq!(op.before_line, None);

        for bad in [
            serde_json::json!({"startLine": "abc", "newText": ""}),
            serde_json::json!({"startLine": "", "newText": ""}),
            serde_json::json!({"startLine": -1, "newText": ""}),
            serde_json::json!({"beforeLine": "4.5", "newText": ""}),
        ] {
            assert!(
                serde_json::from_value::<EditOp>(bad.clone()).is_err(),
                "{bad}"
            );
        }
    }

    #[test]
    fn zero_value_optional_fields_do_not_break_after_line_old_text_or_ambiguity() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("plan.md");
        fs::write(&file, "first\ntarget\nmiddle\ntarget\nlast\n").unwrap();
        let mut views = FileViewTracker::default();
        views.record(&file, &fs::read(&file).unwrap());

        // 1. afterLine with default empty oldText and zeroed startLine/endLine/nearLine succeeds.
        let append: EditOp = serde_json::from_value(serde_json::json!({
            "oldText": "",
            "newText": "appended",
            "startLine": 0,
            "endLine": 0,
            "nearLine": 0,
            "afterLine": 5,
            "replaceAll": false
        }))
        .unwrap();
        apply_edits(&file, &[append], false, &mut views).unwrap();
        assert!(
            fs::read_to_string(&file)
                .unwrap()
                .ends_with("last\nappended\n")
        );

        // 2. Stale view must NOT block an oldText edit that carries zeroed startLine/afterLine.
        views.clear();
        let text_with_zeros: EditOp = serde_json::from_value(serde_json::json!({
            "oldText": "appended",
            "newText": "updated",
            "startLine": 0,
            "endLine": 0,
            "nearLine": 6,
            "afterLine": 0,
            "replaceAll": false
        }))
        .unwrap();
        apply_edits(&file, &[text_with_zeros], false, &mut views).unwrap();
        assert!(
            fs::read_to_string(&file)
                .unwrap()
                .ends_with("last\nupdated\n")
        );

        // 3. nearLine: 0 must NOT silently pick the first occurrence on ambiguous oldText
        // (neither whole-line nor fragment match).
        let ambiguous_line: EditOp = serde_json::from_value(serde_json::json!({
            "oldText": "target",
            "newText": "CHANGED",
            "startLine": 0,
            "endLine": 0,
            "nearLine": 0,
            "afterLine": 0,
            "replaceAll": false
        }))
        .unwrap();
        let err = apply_edits(&file, &[ambiguous_line], false, &mut views)
            .unwrap_err()
            .to_string();
        assert!(err.contains("Ambiguous oldText"), "{err}");

        let ambiguous_frag: EditOp = serde_json::from_value(serde_json::json!({
            "oldText": "arg",
            "newText": "ARG",
            "nearLine": 0
        }))
        .unwrap();
        let err = apply_edits(&file, &[ambiguous_frag], false, &mut views)
            .unwrap_err()
            .to_string();
        assert!(err.contains("Ambiguous oldText"), "{err}");

        // 4. afterLine: 0 still inserts at the top of the file when the view is fresh.
        views.record(&file, &fs::read(&file).unwrap());
        let top_insert: EditOp = serde_json::from_value(serde_json::json!({
            "afterLine": 0,
            "newText": "header"
        }))
        .unwrap();
        apply_edits(&file, &[top_insert], false, &mut views).unwrap();
        assert!(
            fs::read_to_string(&file)
                .unwrap()
                .starts_with("header\nfirst\n")
        );

        // 5. Empty oldText with no line locator still fails cleanly.
        let empty_only: EditOp = serde_json::from_value(serde_json::json!({
            "oldText": "",
            "newText": "x"
        }))
        .unwrap();
        assert!(apply_edits(&file, &[empty_only], false, &mut views).is_err());

        // 6. Explicit 0-based range (startLine: 0, endLine: 2) still fails cleanly,
        // while afterLine: N with echoed endLine: N and zeroed startLine: 0 is treated as afterLine.
        let bad_range: EditOp = serde_json::from_value(serde_json::json!({
            "startLine": 0,
            "endLine": 2,
            "newText": "x"
        }))
        .unwrap();
        assert!(apply_edits(&file, &[bad_range], false, &mut views).is_err());

        let conflicting: EditOp = serde_json::from_value(serde_json::json!({
            "oldText": "",
            "startLine": 0,
            "endLine": 5,
            "afterLine": 1,
            "newText": "x"
        }))
        .unwrap();
        assert!(apply_edits(&file, &[conflicting], false, &mut views).is_err());

        views.record(&file, &fs::read(&file).unwrap());
        let echoed_after: EditOp = serde_json::from_value(serde_json::json!({
            "oldText": "",
            "newText": "after-line-1",
            "startLine": 0,
            "endLine": 1,
            "nearLine": 1,
            "afterLine": 1,
            "replaceAll": false
        }))
        .unwrap();
        apply_edits(&file, &[echoed_after], false, &mut views).unwrap();
        assert!(
            fs::read_to_string(&file)
                .unwrap()
                .starts_with("header\nafter-line-1\nfirst\n")
        );

        // Without a fresh read view, it reports the actionable stale-read guidance rather than 0..=1.
        views.clear();
        let echoed_stale: EditOp = serde_json::from_value(serde_json::json!({
            "oldText": "",
            "newText": "x",
            "startLine": 0,
            "endLine": 1,
            "nearLine": 1,
            "afterLine": 1,
            "replaceAll": false
        }))
        .unwrap();
        let err = apply_edits(&file, &[echoed_stale], false, &mut views)
            .unwrap_err()
            .to_string();
        assert!(err.contains("Read the file first or use oldText"), "{err}");
    }

    #[test]
    fn bom_literal_quotes_and_eof_fragment_newline_work_cleanly() {
        let dir = tempfile::tempdir().unwrap();
        let mut views = FileViewTracker::default();

        // 1. UTF-8 BOM: editing line 1 works whether oldText/newText include or omit BOM,
        // and never produces a double BOM.
        let bom_file = dir.path().join("bom.txt");
        fs::write(&bom_file, b"\xef\xbb\xbfFIRST\nSECOND\n").unwrap();
        apply_edits(
            &bom_file,
            &[text_edit("\u{feff}FIRST", "\u{feff}FIRST_OK")],
            false,
            &mut views,
        )
        .unwrap();
        assert_eq!(
            fs::read(&bom_file).unwrap(),
            b"\xef\xbb\xbfFIRST_OK\nSECOND\n"
        );

        // 2. Smart quotes are not ASCII quotes.
        let q_file = dir.path().join("quotes.rs");
        fs::write(&q_file, "fn f() {\n    let c = \u{201c}smart\u{201d};\n}\n").unwrap();
        apply_edits(
            &q_file,
            &[text_edit("let c = \"smart\";", "let c = \"ascii\";")],
            false,
            &mut views,
        )
        .unwrap_err();
        assert_eq!(
            fs::read_to_string(&q_file).unwrap(),
            "fn f() {\n    let c = \u{201c}smart\u{201d};\n}\n"
        );

        // 3. Fragment ending with '\n' matches the end of the last line when the file has a trailing '\n'.
        let eof_file = dir.path().join("eof.txt");
        fs::write(&eof_file, "alpha\nlast_line_frag\n").unwrap();
        apply_edits(
            &eof_file,
            &[text_edit("line_frag\n", "LINE_FRAG\n")],
            false,
            &mut views,
        )
        .unwrap();
        assert_eq!(
            fs::read_to_string(&eof_file).unwrap(),
            "alpha\nlast_LINE_FRAG\n"
        );
    }

    #[test]
    fn round1_edit_regressions_eof_noop_nulls_conflicts_overlapping_and_empty_file() {
        let dir = tempfile::tempdir().unwrap();
        let mut views = FileViewTracker::default();

        // 1. Fragment ending in '\n' matches BOTH interior and EOF occurrences (BUG-1).
        let f1 = dir.path().join("eof_multi.txt");
        fs::write(&f1, "foo bar\nbaz bar\n").unwrap();
        // Ambiguous when replaceAll is false:
        let err = apply_edits(&f1, &[text_edit("bar\n", "BAR\n")], false, &mut views)
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("Ambiguous oldText: found 2 occurrences"),
            "{err}"
        );
        // Replaces both when replaceAll is true:
        let op_all: EditOp = serde_json::from_value(serde_json::json!({
            "oldText": "bar\n",
            "newText": "BAR\n",
            "replaceAll": true
        }))
        .unwrap();
        apply_edits(&f1, &[op_all], false, &mut views).unwrap();
        assert_eq!(fs::read_to_string(&f1).unwrap(), "foo BAR\nbaz BAR\n");

        // 2. No-op span must not cause false overlap rejection with a real edit (BUG-2).
        let f2 = dir.path().join("noop_overlap.txt");
        fs::write(&f2, "a\nb\nc\n").unwrap();
        let out = apply_edits(
            &f2,
            &[text_edit("a\nb", "a\nb"), text_edit("b", "B")],
            false,
            &mut views,
        )
        .unwrap();
        assert!(out.contains("1 no-op skipped"), "{out}");
        assert_eq!(fs::read_to_string(&f2).unwrap(), "a\nB\nc\n");

        // 3. All-defaulted zero/empty locators including afterLine: 0 must be rejected (BUG-3).
        let f3 = dir.path().join("zeros.txt");
        fs::write(&f3, "first\nsecond\n").unwrap();
        views.record(&f3, &fs::read(&f3).unwrap());
        let all_zeros: EditOp = serde_json::from_value(serde_json::json!({
            "oldText": "",
            "newText": "X",
            "startLine": 0,
            "endLine": 0,
            "nearLine": 0,
            "afterLine": 0
        }))
        .unwrap();
        assert!(apply_edits(&f3, &[all_zeros], false, &mut views).is_err());
        assert_eq!(fs::read_to_string(&f3).unwrap(), "first\nsecond\n");

        // 4. Conflicting locators and unknown fields are rejected (BUG-4 / B-06).
        let conflict1: EditOp = serde_json::from_value(serde_json::json!({
            "oldText": "first",
            "newText": "FIRST",
            "afterLine": 1
        }))
        .unwrap();
        assert!(apply_edits(&f3, &[conflict1], false, &mut views).is_err());

        let conflict2: EditOp = serde_json::from_value(serde_json::json!({
            "startLine": 1,
            "endLine": 2,
            "afterLine": 2,
            "newText": "NEW"
        }))
        .unwrap();
        assert!(apply_edits(&f3, &[conflict2], false, &mut views).is_err());

        let conflict3: EditOp = serde_json::from_value(serde_json::json!({
            "afterLine": 1,
            "endLine": 2,
            "newText": "NEW"
        }))
        .unwrap();
        assert!(apply_edits(&f3, &[conflict3], false, &mut views).is_err());

        let unknown_key: Result<EditOp, _> = serde_json::from_value(serde_json::json!({
            "oldText": "first",
            "newText": "FIRST",
            "repalceAll": true
        }));
        assert!(unknown_key.is_err());

        // Only explicit empty strings delete lines.
        let delete: EditOp = serde_json::from_value(serde_json::json!({
            "startLine": 1, "endLine": 1, "newText": "", "replaceAll": null
        }))
        .unwrap();
        apply_edits(&f3, &[delete], false, &mut views).unwrap();
        assert_eq!(fs::read_to_string(&f3).unwrap(), "second\n");

        // 6. replaceAll: true with overlapping multi-line matches uses non-overlapping left-to-right (BUG-5).
        let f4 = dir.path().join("overlap_all.txt");
        fs::write(&f4, "a\na\na\n").unwrap();
        let rep_all: EditOp = serde_json::from_value(serde_json::json!({
            "oldText": "a\na",
            "newText": "b",
            "replaceAll": true
        }))
        .unwrap();
        apply_edits(&f4, &[rep_all], false, &mut views).unwrap();
        assert_eq!(fs::read_to_string(&f4).unwrap(), "b\na\n");

        // 7. Empty file afterLine: 0 preserves trailing '\n' from newText and emits @@ -0,0 (BUG-6 / BUG-7).
        let f5 = dir.path().join("empty.txt");
        fs::write(&f5, "").unwrap();
        views.record(&f5, b"");
        let empty_ins: EditOp = serde_json::from_value(serde_json::json!({
            "afterLine": 0,
            "newText": "hello\n"
        }))
        .unwrap();
        let diff = apply_edits(&f5, &[empty_ins], false, &mut views).unwrap();
        assert!(diff.contains("@@ -0,0 +1,1 @@"), "{diff}");
        assert_eq!(fs::read(&f5).unwrap(), b"hello\n");
    }

    #[test]
    fn round2_edit_regressions_crlf_no_trailing_nl_eof_strip_nul_and_partial_zeros() {
        let dir = tempfile::tempdir().unwrap();
        let mut views = FileViewTracker::default();

        // 1. CRLF file without trailing newline keeps CRLF as default_eol (BUG-R2-2).
        let crlf_no_nl = dir.path().join("crlf_no_nl.txt");
        fs::write(&crlf_no_nl, b"a\r\nb").unwrap();
        views.record(&crlf_no_nl, b"a\r\nb");
        let app: EditOp = serde_json::from_value(serde_json::json!({
            "afterLine": 2,
            "newText": "c"
        }))
        .unwrap();
        apply_edits(&crlf_no_nl, &[app], false, &mut views).unwrap();
        assert_eq!(fs::read(&crlf_no_nl).unwrap(), b"a\r\nb\r\nc");

        // 2. Fragment edit replacing "bar\n" with "BAR" (omitting '\n') removes EOF '\n' too (BUG-R2-3).
        let eof_strip = dir.path().join("eof_strip.txt");
        fs::write(&eof_strip, "foo bar\nbaz bar\n").unwrap();
        let strip_all: EditOp = serde_json::from_value(serde_json::json!({
            "oldText": "bar\n",
            "newText": "BAR",
            "replaceAll": true
        }))
        .unwrap();
        apply_edits(&eof_strip, &[strip_all], false, &mut views).unwrap();
        assert_eq!(fs::read(&eof_strip).unwrap(), b"foo BARbaz BAR");

        // 3. Binary file with NUL bytes is rejected by prepare_edits (BUG-R2-1).
        let nul_file = dir.path().join("nul.bin");
        fs::write(&nul_file, b"hello\x00world\n").unwrap();
        let err = apply_edits(&nul_file, &[text_edit("hello", "hi")], false, &mut views)
            .unwrap_err()
            .to_string();
        assert!(err.contains("binary"), "{err}");

        // 4. Partially defaulted afterLine: 0 (e.g. oldText: "" + afterLine: 0) is rejected (EDGE-R2-1).
        let f = dir.path().join("partial_zero.txt");
        fs::write(&f, "first\nsecond\n").unwrap();
        views.record(&f, b"first\nsecond\n");
        let partial: EditOp = serde_json::from_value(serde_json::json!({
            "oldText": "",
            "afterLine": 0,
            "newText": "X"
        }))
        .unwrap();
        assert!(apply_edits(&f, &[partial], false, &mut views).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn round2_edit_refuses_fifo_without_blocking() {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;

        let dir = tempfile::tempdir().unwrap();
        let mut views = FileViewTracker::default();
        let fifo = dir.path().join("pipe");
        let c_path = CString::new(fifo.as_os_str().as_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(c_path.as_ptr(), 0o600) }, 0);

        let err = apply_edits(&fifo, &[text_edit("a", "b")], false, &mut views)
            .unwrap_err()
            .to_string();
        assert!(err.contains("non-regular"), "{err}");
    }

    #[test]
    fn old_text_with_line_range_is_not_an_implicit_hint() {
        let dir = tempfile::tempdir().unwrap();
        let mut views = FileViewTracker::default();
        let file = dir.path().join("dup.rs");
        let content = "fn a() {\n    let x = 1;\n}\nfn b() {\n    let x = 1;\n}\n";
        fs::write(&file, content).unwrap();
        views.record(&file, content.as_bytes());

        let op: EditOp = serde_json::from_value(serde_json::json!({
            "oldText": "    let x = 1;",
            "newText": "    let x = 2;",
            "startLine": 4,
            "endLine": 6
        }))
        .unwrap();
        assert!(
            apply_edits(&file, &[op], false, &mut views)
                .unwrap_err()
                .to_string()
                .contains("conflicting locators")
        );
        assert_eq!(fs::read_to_string(&file).unwrap(), content);
    }

    #[test]
    fn literal_pairs_match_simultaneous_substitution() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("f");
        for len in 2..=5 {
            for bits in 0..1 << len {
                let input: String = (0..len)
                    .map(|i| if bits & (1 << i) == 0 { 'a' } else { '\n' })
                    .collect();
                if !input.contains('a') || !input.contains('\n') {
                    continue;
                }
                fs::write(&file, &input).unwrap();
                for a in ["", "b", "c\n", "\n", "\n猫\n"] {
                    for nl in ["", "x", "y\n", "\n猫\n"] {
                        let expected = input.replace('a', "@").replace('\n', nl).replace('@', a);
                        let mut ops = [text_edit("a", a), text_edit("\n", nl)];
                        for op in &mut ops {
                            op.replace_all = true
                        }
                        let desc = format!("{input:?} a=>{a:?} LF=>{nl:?}");
                        let result = plan_edits(&file, &ops, false, None, None)
                            .unwrap_or_else(|e| panic!("{desc}: {e}"));
                        let actual = match result {
                            EditPlan::Changed(edit) => edit.content,
                            EditPlan::Unchanged { .. } => input.clone(),
                        };
                        assert_eq!(actual, expected, "{desc}");
                    }
                }
            }
        }
    }

    #[test]
    fn joins_and_eof_changes_are_independent_of_submission_order() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("f");
        let mut views = FileViewTracker::default();
        let append =
            serde_json::from_value(serde_json::json!({"afterLine":2,"newText":"X"})).unwrap();
        for (source, mut ops, expected) in [
            (
                "a\r\nb\nc",
                [text_edit("a\n", "α"), text_edit("b", "β")],
                "αβ\nc",
            ),
            ("a\nb\n", [text_edit("b\n", ""), append], "a\nX\n"),
            ("a\nb\n", [text_edit("a\n", ""), text_edit("b\n", "")], ""),
        ] {
            fs::write(&file, source).unwrap();
            views.record(&file, source.as_bytes());
            for _ in 0..2 {
                let edit = prepare_edits(&file, &ops, false, views.snapshot(&file)).unwrap();
                assert_eq!(edit.content, expected);
                ops.reverse();
            }
        }
    }

    #[test]
    fn dense_literal_matches_keep_offsets_and_limit_expansion() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("f");
        let line = "猫".repeat(100_000);
        fs::write(&file, format!("{line}\r\n猫猫\nend猫")).unwrap();
        let mut all = text_edit("猫", "z");
        all.replace_all = true;
        let result = prepare_edits(&file, &[all], false, None).unwrap();
        assert_eq!(
            result.content,
            format!("{}\r\nzz\nendz", "z".repeat(100_000))
        );
        assert!(result.diff.contains("100003 edit(s)"));
        let mut near = text_edit("猫", "🐈");
        near.near_line = Some(3);
        assert_eq!(
            prepare_edits(&file, &[near], false, None).unwrap().content,
            format!("{line}\r\n猫猫\nend🐈")
        );
        assert!(select_literal(&line, &"猫".repeat(40_000), None).is_err());
    }

    #[test]
    fn cancelling_edits_do_not_publish_or_create_an_undo_entry() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("f");
        fs::write(&file, "abc").unwrap();
        let ops = [text_edit("a", "ab"), text_edit("bc", "c")];
        assert!(matches!(
            plan_edits(&file, &ops, false, None, None).unwrap(),
            EditPlan::Unchanged { .. }
        ));
    }

    #[test]
    fn mixed_file_exact_blocks_can_change_only_the_requested_separators() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("release.txt");
        for (old, new) in [
            (
                "split-\r\nname\nobsolete\r\nend\n",
                "split-NAME\nend\nchecksum=pending\n",
            ),
            ("split-NAME\r\nend\n", "split-NAME\nend\n"),
            ("one\ntwo\r\n", "one\r\ntwo\n"),
        ] {
            let before = format!("title\r\n{old}");
            fs::write(&file, &before).unwrap();
            for dry in [true, false] {
                let edit = prepare_edits(&file, &[text_edit(old, new)], dry, None).unwrap();
                assert_eq!(edit.content, format!("title\r\n{new}"));
                assert_eq!(fs::read_to_string(&file).unwrap(), before);
            }
        }
        let original = "title\r\nsplit-name\r\nendX\n";
        fs::write(&file, original).unwrap();
        let mut views = FileViewTracker::default();
        views.record(&file, original.as_bytes());
        for replacement in [
            "title\r\nsplit-name\nend\nchecksum=pending\n",
            "title\r\nsplit-name\nendX\n",
        ] {
            let op = serde_json::from_value(serde_json::json!({
                "startLine":1,"endLine":3,"newText":replacement
            }))
            .unwrap();
            assert_eq!(
                prepare_edits(&file, &[op], false, views.snapshot(&file))
                    .unwrap()
                    .content,
                replacement
            );
        }
        // A normalized match in a uniform CRLF file still preserves its format.
        fs::write(&file, "a\r\nb\r\n").unwrap();
        let edit = prepare_edits(&file, &[text_edit("a\nb\n", "A\nB\n")], false, None).unwrap();
        assert_eq!(edit.content, "A\r\nB\r\n");
    }
    #[test]
    fn diagnostics_locate_repeated_headers_and_same_line_hits() {
        let lines = "#[test]\nfn wrong() {}\n\n\n\n#[test]\nfn target() {}"
            .lines()
            .map(String::from)
            .collect::<Vec<_>>();
        let hint = closest_region_hint(&lines, &["#[test]", "fn target() { }"], Some(6));
        assert!(hint.contains("near line 6") && hint.contains("difference at line 7"));
        assert!(closest_region_hint(&lines, &["#[test]"], Some(6)).contains("near line 6"));
        assert!(closest_region_hint(&lines, &["missing"], None).contains("No similar"));
        let err = select_literal("before\n猫foo foo\nafter", "foo", Some(2))
            .unwrap_err()
            .to_string();
        for part in ["column 2", "column 6", "before", "after"] {
            assert!(err.contains(part), "{err}");
        }
    }

    #[test]
    fn missing_text_context_is_bounded_and_diagnostic_only() {
        let mut lines: Vec<_> = (1..=9).map(|i| format!("row {i}")).collect();
        lines[4] = "async def calculate_total(price):".into();
        let needle = "def calculate_total(price, count):";
        let hint = closest_region_hint(&lines, &["missing"], Some(5));
        assert!(hint.contains("requested nearLine") && hint.contains("5 | async def"));
        assert!(hint.contains("row 2") && hint.contains("row 8"));
        assert!(!hint.contains("row 1") && !hint.contains("row 9"));
        assert!(closest_region_hint(&lines, &["missing"], Some(usize::MAX)).contains("No similar"));
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sample");
        let source = lines.join("\n");
        fs::write(&path, &source).unwrap();
        let err = apply_edits(
            &path,
            &[text_edit(needle, "wrong")],
            false,
            &mut FileViewTracker::default(),
        )
        .unwrap_err()
        .to_string();
        assert!(
            err.contains("shared identifier") && err.contains("5 | async def"),
            "{err}"
        );
        assert_eq!(fs::read_to_string(path).unwrap(), source);
        lines.push("return calculate_total()".into());
        assert!(closest_region_hint(&lines, &[needle], None).contains("No similar"));
    }

    #[test]
    fn stale_text_requires_unique_intact_context() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config");
        let mut views = FileViewTracker::default();
        views.record(&path, b"[A]\noff\n[B]\noff\n");
        fs::write(&path, "[A]\non\n[B]\noff\n").unwrap();
        let mut near = text_edit("off", "on");
        near.near_line = Some(2);
        let mut all = text_edit("off", "on");
        all.replace_all = true;
        for op in [
            near,
            all,
            text_edit("off", "on"),
            text_edit("  [B]\n  off", "  [B]\n  on"),
        ] {
            let err = apply_edits(&path, &[op], false, &mut views).unwrap_err();
            assert!(err.to_string().contains("changed since read"));
        }
        assert_eq!(fs::read_to_string(&path).unwrap(), "[A]\non\n[B]\noff\n");
        apply_edits(
            &path,
            &[text_edit("[B]\noff", "[B]\non")],
            false,
            &mut views,
        )
        .unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "[A]\non\n[B]\non\n");
    }

    #[test]
    fn terminated_fallback_preserves_real_boundaries() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("file");
        let op = text_edit("a\nb\n", "x\ny\n");
        for (src, expected) in [
            ("  a\r\n  b\r\nend", "  x\r\n  y\r\nend"),
            ("a \nb\t\n", "x\ny\n"),
            ("  a\n b\n", ""),
        ] {
            fs::write(&path, src).unwrap();
            let result = prepare_edits(&path, std::slice::from_ref(&op), false, None);
            if expected.is_empty() {
                assert!(result.is_err());
            } else {
                assert_eq!(result.unwrap().content, expected);
            }
        }
        for (src, edit) in [
            ("a\nb", op),
            ("  a\n  b\n", text_edit("a\nb\n", "")),
            ("  a\n  b\n", text_edit("a\nb\n", "X")),
            ("  a\r\n  b\n", text_edit("a\r\nb\n", "x\ny\n")),
        ] {
            fs::write(&path, src).unwrap();
            assert!(prepare_edits(&path, &[edit], false, None).is_err());
        }
    }

    #[test]
    fn shared_unchanged_anchor_lines_do_not_overlap_and_true_overlaps_report_op_indices() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("main.gd");
        let mut views = FileViewTracker::default();
        let original = "\tif old:\n\t\tsound.play(\"boss\")\n\t_update_enemies(dt)\n\t_update_pickups(dt)\n\tkeep()\n";
        fs::write(&path, original).unwrap();
        views.record(&path, original.as_bytes());

        // Op #1 replaces line 1 and keeps line 2 unchanged; op #2 uses line 2 as an
        // unchanged context anchor to delete lines 3..4 (same pattern as flux-raider).
        let ops = [
            text_edit(
                "\tif old:\n\t\tsound.play(\"boss\")",
                "\t_advance()\n\t\tsound.play(\"boss\")",
            ),
            text_edit(
                "\t\tsound.play(\"boss\")\n\t_update_enemies(dt)\n\t_update_pickups(dt)",
                "\t\tsound.play(\"boss\")",
            ),
        ];
        apply_edits(&path, &ops, false, &mut views).unwrap();
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            "\t_advance()\n\t\tsound.play(\"boss\")\n\tkeep()\n"
        );

        // Same boundary-anchor sharing works for newline-terminated fragments too,
        // including pure anchor-bounded insertions.
        let nl_file = dir.path().join("nl.txt");
        fs::write(&nl_file, "a\nb\nc\n").unwrap();
        apply_edits(
            &nl_file,
            &[
                text_edit("a\nb\n", "A\nb\n"),
                text_edit("b\nc\n", "b\nX\nc\n"),
            ],
            false,
            &mut views,
        )
        .unwrap();
        assert_eq!(fs::read_to_string(&nl_file).unwrap(), "A\nb\nX\nc\n");

        // True overlaps still fail and report both 1-based op indices.
        fs::write(&nl_file, "a\nb\nc\n").unwrap();
        let err = apply_edits(
            &nl_file,
            &[text_edit("a\nb", "a\nB1"), text_edit("b\nc", "B2\nc")],
            false,
            &mut views,
        )
        .unwrap_err()
        .to_string();
        assert!(
            err.contains("Edit #2: Overlapping edits with Edit #1"),
            "{err}"
        );
    }

    #[test]
    fn chained_pure_old_text_edits_fall_back_sequentially_without_weakening_guards() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("project.godot");
        let mut views = FileViewTracker::default();
        let original = "config/icon=\"res://art/icon.svg\"\n\n[display]\nwidth=540\n";
        fs::write(&path, original).unwrap();
        views.record(&path, original.as_bytes());

        // Op #2 matches text inserted by Op #1 (exact flux-raider project.godot pattern).
        let chained = [
            text_edit("[display]\n", "[application/run]\n\n[display]\n"),
            text_edit(
                "[application/run]\n\n[display]",
                "[application/run]\nmax_fps=60\n\n[display]",
            ),
        ];
        let diff = apply_edits(&path, &chained, false, &mut views).unwrap();
        assert!(diff.contains("applied edits sequentially"), "{diff}");
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            "config/icon=\"res://art/icon.svg\"\n\n[application/run]\nmax_fps=60\n\n[display]\nwidth=540\n"
        );

        // Stale read view must NEVER fall back sequentially.
        fs::write(&path, original).unwrap();
        views.record(&path, b"stale content\n");
        assert!(apply_edits(&path, &chained, false, &mut views).is_err());
        assert_eq!(fs::read_to_string(&path).unwrap(), original);

        // Genuine typo in op #2 still fails with the original parallel diagnostic.
        views.record(&path, original.as_bytes());
        let bad = [
            text_edit("[display]\n", "[application/run]\n\n[display]\n"),
            text_edit("nonexistent_key", "other"),
        ];
        let err = apply_edits(&path, &bad, false, &mut views)
            .unwrap_err()
            .to_string();
        assert!(err.contains("Edit #2: oldText not found"), "{err}");
    }

    #[test]
    fn post_verify_refresh_allows_old_text_while_keeping_line_and_external_guards() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("outcomes.rs");
        fs::write(&path, "fn f() { let a = 1; }\n").unwrap();
        let views = Mutex::new(FileViewTracker::default());
        views
            .lock()
            .unwrap()
            .record(&path, b"fn f() { let a = 1; }\n");

        let targets = snapshot_verify_targets(&views, dir.path(), &["outcomes.rs"]);
        // Simulate `verify: "cargo fmt"` reformatting the file on disk.
        let formatted = "fn f() {\n    let a = 1;\n}\n";
        fs::write(&path, formatted).unwrap();
        let modified = refresh_verify_targets(&views, &targets);
        assert_eq!(modified, vec!["outcomes.rs"]);

        // Single-line oldText now works without a false "File changed since read".
        let snap = views.lock().unwrap().snapshot(&path);
        let prepared = prepare_edits(
            &path,
            &[text_edit("    let a = 1;", "    let a = 2;")],
            false,
            snap,
        )
        .unwrap();
        assert_eq!(prepared.content, "fn f() {\n    let a = 2;\n}\n");

        // Line-based edits and content rewrites remain blocked until a fresh read.
        let line_op: EditOp =
            serde_json::from_value(serde_json::json!({"startLine": 2, "newText": "x"})).unwrap();
        let snap = views.lock().unwrap().snapshot(&path);
        let line_err = prepare_edits(&path, &[line_op], false, snap)
            .err()
            .unwrap()
            .to_string();
        assert!(line_err.contains("Unread or truncated lines"), "{line_err}");
        let snap = views.lock().unwrap().snapshot(&path);
        assert!(prepare_rewrite(&path, "fn g() {}\n".into(), false, snap).is_err());

        // A later external modification after verify is still caught as stale.
        fs::write(&path, "fn f() {\n    let a = 1;\n    let b = 2;\n}\n").unwrap();
        let snap = views.lock().unwrap().snapshot(&path);
        let stale_err = prepare_edits(
            &path,
            &[text_edit("    let a = 1;", "    let a = 3;")],
            false,
            snap,
        )
        .err()
        .unwrap()
        .to_string();
        assert!(stale_err.contains("File changed since read"), "{stale_err}");
    }

    #[test]
    fn closest_region_hint_shows_full_span_line_diff_and_shift_hints() {
        let lines: Vec<String> = (1..=12).map(|i| format!("line_{i} = {i}")).collect();
        // Extra comment line inside a 9-line oldText near line 7.
        let extra = [
            "line_1 = 1",
            "line_2 = 2",
            "line_3 = 3",
            "line_4 = 4",
            "line_5 = 5",
            "line_6 = 6",
            "# extra comment",
            "line_7 = 7",
            "line_8 = 8",
        ];
        let hint_extra = closest_region_hint(&lines, &extra, None);
        assert!(
            hint_extra.contains("First difference at line 7, column 1:"),
            "{hint_extra}"
        );
        assert!(
            hint_extra.contains("  oldText: # extra comment"),
            "{hint_extra}"
        );
        assert!(hint_extra.contains("  file:    line_7 = 7"), "{hint_extra}");
        assert!(
            hint_extra
                .contains("Hint: extra line in oldText (next oldText line matches file line 7)."),
            "{hint_extra}"
        );
        assert!(hint_extra.contains("   1 | line_1 = 1"), "{hint_extra}");
        assert!(hint_extra.contains("   9 | line_9 = 9"), "{hint_extra}");

        // Missing line inside oldText.
        let missing = ["line_2 = 2", "line_3 = 3", "line_5 = 5", "line_6 = 6"];
        let hint_missing = closest_region_hint(&lines, &missing, None);
        assert!(
            hint_missing
                .contains("Hint: missing line in oldText (expected line matches file line 5)."),
            "{hint_missing}"
        );

        // Large needle (>20 lines) is bounded to 20 shown lines with truncation note.
        let big_lines: Vec<String> = (1..=40).map(|i| format!("row_{i}")).collect();
        let mut big_needle: Vec<&str> = big_lines[..30].iter().map(String::as_str).collect();
        big_needle[15] = "row_16_CHANGED";
        let hint_big = closest_region_hint(&big_lines, &big_needle, None);
        let shown = hint_big.lines().filter(|l| l.contains(" | ")).count();
        assert_eq!(shown, 20, "{hint_big}");
        assert!(hint_big.contains("of matched region"), "{hint_big}");
    }

    #[test]
    fn skipped_noop_edits_report_index_and_location() {
        let dir = tempfile::tempdir().unwrap();
        let mut views = FileViewTracker::default();

        // Whole-line no-op alongside real edit.
        let f1 = dir.path().join("whole.txt");
        fs::write(&f1, "a\nb\nc\n").unwrap();
        let out = apply_edits(
            &f1,
            &[text_edit("a\nb", "a\nb"), text_edit("b", "B")],
            false,
            &mut views,
        )
        .unwrap();
        assert!(out.contains("1 no-op skipped"), "{out}");
        assert!(
            out.contains("[Edit #1 (lines 1..2): unchanged; skipped]"),
            "{out}"
        );

        // Fragment no-op alongside real edit.
        let f2 = dir.path().join("frag.txt");
        fs::write(&f2, "alpha = 1\nbeta = 2\n").unwrap();
        let out_frag = apply_edits(
            &f2,
            &[
                text_edit("alpha", "alpha"),
                text_edit("beta = 2", "beta = 3"),
            ],
            false,
            &mut views,
        )
        .unwrap();
        assert!(out_frag.contains("1 no-op skipped"), "{out_frag}");
        assert!(
            out_frag.contains("[Edit #1 (line 1): unchanged; skipped]"),
            "{out_frag}"
        );

        // Sequential batch with a no-op.
        let f3 = dir.path().join("seq.txt");
        fs::write(&f3, "x = 1\ny = 2\n").unwrap();
        let out_seq = apply_edits(
            &f3,
            &[
                text_edit("x = 1", "x = 10"),
                text_edit("x = 10", "x = 10"),
                text_edit("x = 10", "x = 20"),
            ],
            false,
            &mut views,
        )
        .unwrap();
        assert!(out_seq.contains("1 no-op skipped"), "{out_seq}");
        assert!(
            out_seq.contains("[Edit #2: unchanged; skipped]"),
            "{out_seq}"
        );
        assert_eq!(fs::read_to_string(&f3).unwrap(), "x = 20\ny = 2\n");
    }

    #[test]
    fn session_created_file_allows_content_rewrite_up_to_400_lines_within_16kib() {
        let dir = tempfile::tempdir().unwrap();
        let mut views = FileViewTracker::default();

        // Session-created 300-line (<16 KiB) file can be rewritten via content.
        let created = dir.path().join("created_test.py");
        let body_300: String = (1..=300).map(|i| format!("x{i} = {i}\n")).collect();
        fs::write(&created, &body_300).unwrap();
        views.record_created(&created, body_300.as_bytes());
        let body_305: String = (1..=305).map(|i| format!("y{i} = {i}\n")).collect();
        let prepared =
            prepare_rewrite(&created, body_305.clone(), false, views.snapshot(&created)).unwrap();
        fs::write(&created, &prepared.content).unwrap();
        prepared.record_view(&created, &mut views);
        assert!(views.snapshot(&created).unwrap().created_in_session);

        // Session-created >400-line file is still rejected with the 400-line message.
        let too_long = dir.path().join("too_long.py");
        let body_405: String = (1..=405).map(|i| format!("z{i} = 1\n")).collect();
        assert!(body_405.len() < 16 * 1024);
        fs::write(&too_long, &body_405).unwrap();
        views.record_created(&too_long, body_405.as_bytes());
        let err_400 = prepare_rewrite(
            &too_long,
            "small\n".into(),
            false,
            views.snapshot(&too_long),
        )
        .err()
        .expect("expected >400 line error")
        .to_string();
        assert!(err_400.contains("exceeds 400 lines"), "{err_400}");

        // Pre-existing 150-line file stays capped at 120 lines.
        let existing = dir.path().join("existing.py");
        let body_150: String = (1..=150).map(|i| format!("e{i} = {i}\n")).collect();
        fs::write(&existing, &body_150).unwrap();
        views.record_ranges(&existing, body_150.as_bytes(), 150, &[(1, 150)], true);
        let err_120 = prepare_rewrite(
            &existing,
            "small\n".into(),
            false,
            views.snapshot(&existing),
        )
        .err()
        .expect("expected >120 line error")
        .to_string();
        assert!(err_120.contains("exceeds 120 lines"), "{err_120}");

        // Rewriting a pre-existing 20-line file into 200 lines does NOT mark created_in_session.
        let small_existing = dir.path().join("small_existing.py");
        let body_20: String = (1..=20).map(|i| format!("s{i} = {i}\n")).collect();
        fs::write(&small_existing, &body_20).unwrap();
        views.record_ranges(&small_existing, body_20.as_bytes(), 20, &[(1, 20)], true);
        let body_200: String = (1..=200).map(|i| format!("n{i} = {i}\n")).collect();
        let rewritten = prepare_rewrite(
            &small_existing,
            body_200,
            false,
            views.snapshot(&small_existing),
        )
        .unwrap();
        rewritten.record_view(&small_existing, &mut views);
        assert!(!views.snapshot(&small_existing).unwrap().created_in_session);
    }

    #[test]
    fn stale_single_line_old_text_reports_unique_line_and_read_context() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sample.py");
        let original = "def one():\n    return 1\n\ndef two():\n    return 2\n";
        fs::write(&path, original).unwrap();
        let mut views = FileViewTracker::default();
        views.record_ranges(&path, original.as_bytes(), 5, &[(1, 5)], true);

        // External edit shifts target line and invalidates read view hash.
        fs::write(
            &path,
            "# header\n\ndef one():\n    return 1\n\ndef target_fn():\n    return 2\n",
        )
        .unwrap();
        let err = plan_edits(
            &path,
            &[text_edit("def target_fn():", "def renamed_fn():")],
            false,
            views.snapshot(&path),
            None,
        )
        .err()
        .expect("expected stale-read rejection")
        .to_string();
        assert!(err.contains("File changed since read"), "{err}");
        assert!(err.contains("Unique match currently at line 6"), "{err}");
        assert!(err.contains("call read with offset="), "{err}");
        assert!(err.contains("6 | def target_fn():"), "{err}");
    }

    #[test]
    fn local_edits_preserve_read_full_for_created_and_fully_read_files_only() {
        let dir = tempfile::tempdir().unwrap();
        let mut views = FileViewTracker::default();

        // 1. Session-created 150-line file -> local edit -> immediate rewrite succeeds (e_32 regression).
        let created = dir.path().join("created_150.py");
        let body: String = (1..=150).map(|i| format!("v{i} = {i}\n")).collect();
        fs::write(&created, &body).unwrap();
        views.record_created(&created, body.as_bytes());
        apply_edits(
            &created,
            &[text_edit("v1 = 1", "v1 = 100")],
            false,
            &mut views,
        )
        .unwrap();
        let snap = views.snapshot(&created).unwrap();
        assert!(snap.read_full && snap.created_in_session);
        prepare_rewrite(
            &created,
            body.replace("v1 = 1", "v1 = 200"),
            false,
            Some(snap),
        )
        .unwrap();

        // 2. Session-created file -> sequential edits -> read_full remains true.
        let seq = dir.path().join("created_seq.py");
        let seq_body: String = (1..=140).map(|i| format!("s{i} = {i}\n")).collect();
        fs::write(&seq, &seq_body).unwrap();
        views.record_created(&seq, seq_body.as_bytes());
        apply_edits(
            &seq,
            &[
                text_edit("s1 = 1", "s1 = 10"),
                text_edit("s1 = 10", "s1 = 20"),
            ],
            false,
            &mut views,
        )
        .unwrap();
        let seq_snap = views.snapshot(&seq).unwrap();
        assert!(seq_snap.read_full && seq_snap.created_in_session);
        prepare_rewrite(
            &seq,
            seq_body.replace("s1 = 1", "s1 = 30"),
            false,
            Some(seq_snap),
        )
        .unwrap();

        // 3. Fully read pre-existing small file -> local edit -> read_full stays true, created_in_session stays false.
        let existing = dir.path().join("existing.py");
        let ex_body = "a = 1\nb = 2\n";
        fs::write(&existing, ex_body).unwrap();
        views.record_ranges(&existing, ex_body.as_bytes(), 2, &[(1, 2)], true);
        apply_edits(&existing, &[text_edit("a = 1", "a = 9")], false, &mut views).unwrap();
        let ex_snap = views.snapshot(&existing).unwrap();
        assert!(ex_snap.read_full && !ex_snap.created_in_session);
        prepare_rewrite(&existing, "a = 10\nb = 2\n".into(), false, Some(ex_snap)).unwrap();

        // 4. Partially read file -> local edit -> read_full stays false.
        let partial = dir.path().join("partial.py");
        let part_body = "p1 = 1\np2 = 2\np3 = 3\n";
        fs::write(&partial, part_body).unwrap();
        views.record_ranges(&partial, part_body.as_bytes(), 3, &[(1, 1)], false);
        apply_edits(
            &partial,
            &[text_edit("p1 = 1", "p1 = 10")],
            false,
            &mut views,
        )
        .unwrap();
        assert!(!views.snapshot(&partial).unwrap().read_full);
        let err = prepare_rewrite(&partial, "full\n".into(), false, views.snapshot(&partial))
            .err()
            .expect("partial read must still block content rewrite")
            .to_string();
        assert!(err.contains("full read before replacement"), "{err}");

        // 5. Unread file -> local edit -> read_full stays false.
        let unread = dir.path().join("unread.py");
        fs::write(&unread, "u = 1\n").unwrap();
        apply_edits(&unread, &[text_edit("u = 1", "u = 2")], false, &mut views).unwrap();
        assert!(!views.snapshot(&unread).unwrap().read_full);
    }
}
