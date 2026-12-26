use anyhow::{Result, anyhow, bail};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::fs;
use std::io::{Read as _, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::{Mutex, MutexGuard};

const MAX_EDIT_BYTES: u64 = 64 * 1024 * 1024;

#[derive(Debug, Clone)]
pub(super) struct FileView {
    hash: String,
    full: bool,
    /// Merged 1-based inclusive line intervals read without per-line truncation.
    ranges: Vec<(usize, usize)>,
}

/// Tracks SHA-256 hashes and read line coverage of files read or written in the
/// current session (stale-read guard borrowed from pi-agent-edit).
#[derive(Debug, Default)]
pub struct FileViewTracker {
    views: HashMap<PathBuf, FileView>,
}

impl FileViewTracker {
    pub fn record(&mut self, path: &Path, content: &[u8]) {
        self.views.insert(
            file_key(path),
            FileView {
                hash: sha256_hex(content),
                full: true,
                ranges: Vec::new(),
            },
        );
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
            self.record(path, content);
            return;
        }
        let hash = sha256_hex(content);
        let key = file_key(path);
        let entry = self.views.entry(key).or_insert_with(|| FileView {
            hash: hash.clone(),
            full: total_lines == 0,
            ranges: Vec::new(),
        });
        if entry.hash != hash {
            *entry = FileView {
                hash,
                full: total_lines == 0,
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
        entry.ranges.sort_unstable();
        let mut merged: Vec<(usize, usize)> = Vec::with_capacity(entry.ranges.len());
        for (s, e) in entry.ranges.drain(..) {
            if let Some(last) = merged.last_mut()
                && last.1.saturating_add(1) >= s
            {
                last.1 = last.1.max(e);
            } else {
                merged.push((s, e));
            }
        }
        entry.ranges = merged;
        if total_lines > 0 && entry.ranges.as_slice() == [(1, total_lines)] {
            entry.full = true;
            entry.ranges.clear();
        }
    }

    /// Why the current bytes are not what the model last saw, if they differ.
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
    }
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
    _sidecar: fs::File,
    _local: MutexGuard<'static, ()>,
}

fn lock_stripe(index: usize) -> Result<WriteGuard> {
    let local = local_lock(index);
    let dir = super::home_dir()
        .ok_or_else(|| anyhow!("Cannot locate harness home for workspace lock"))?
        .join(".gap-harness/workspace-locks");
    fs::create_dir_all(&dir)?;
    let file = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(dir.join(format!("{index:02x}.lock")))?;
    file.lock()?;
    Ok(WriteGuard {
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

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct EditOp {
    #[serde(alias = "old_text")]
    pub old_text: Option<String>,
    #[serde(
        alias = "new_text",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub new_text: String,
    #[serde(alias = "near_line")]
    pub near_line: Option<usize>,
    #[serde(
        alias = "replace_all",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub replace_all: bool,
    #[serde(alias = "start_line")]
    pub start_line: Option<usize>,
    #[serde(alias = "end_line")]
    pub end_line: Option<usize>,
    #[serde(alias = "after_line")]
    pub after_line: Option<usize>,
}

#[derive(Debug)]
struct ResolvedSpan {
    start_line: usize, // 0-based inclusive
    end_line: usize,   // 0-based exclusive
    replacement_lines: Vec<String>,
    no_op: bool,
}

pub struct PreparedEdit {
    pub diff: String,
    pub content: String,
    pub base: String,
    covered: Vec<(usize, usize)>,
}

impl PreparedEdit {
    /// Publish the updated view only after the checked write succeeds.
    pub fn record_view(&self, path: &Path, views: &mut FileViewTracker) {
        let total = self.content.lines().count();
        views.record_ranges(
            path,
            self.content.as_bytes(),
            total,
            &self.covered,
            total == 0,
        );
    }
}

/// Applies atomic all-or-nothing edits with 4-tier lossless tolerant matching,
/// stale-read guard for line-based edits, CRLF/BOM preservation, and compact numbered diff.
impl FileView {
    fn covers(&self, start: usize, end: usize) -> bool {
        self.full || self.ranges.iter().any(|&(s, e)| s <= start && end <= e)
    }
}

pub(super) fn prepare_edits(
    path: &Path,
    edits: &[EditOp],
    dry_run: bool,
    view: Option<FileView>,
) -> Result<PreparedEdit> {
    if edits.is_empty() {
        bail!("edits array cannot be empty");
    }
    let meta = fs::metadata(path).map_err(|e| anyhow!("Failed to read {}: {e}", path.display()))?;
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
    let fresh = view.as_ref().filter(|v| v.hash == base);
    let raw_str = std::str::from_utf8(&raw_bytes)
        .map_err(|_| anyhow!("Refusing to edit non-UTF-8 file: {}", path.display()))?;

    let has_bom = raw_str.starts_with('\u{feff}');
    let without_bom = raw_str.strip_prefix('\u{feff}').unwrap_or(raw_str);
    let mut trailing_newline = without_bom.ends_with('\n');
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

    let mut spans: Vec<ResolvedSpan> = Vec::new();
    let mut fragments = FragmentBatch {
        source: &normalized,
        hits: Vec::new(),
        count: 0,
        skipped: 0,
    };
    for (idx, op) in edits.iter().enumerate() {
        // Models often populate unused optional schema fields with type defaults
        // ("" or 0). Treat empty oldText and 0-valued 1-based line fields as unset
        // so text edits are not misclassified as line-based edits and afterLine
        // inserts are not shadowed by oldText: "" / startLine: 0.
        let old_text = op.old_text.as_deref().filter(|s| !s.is_empty());
        let start_line = op.start_line.filter(|&n| n > 0);
        let end_line = op.end_line.filter(|&n| n > 0);
        let near_line = op.near_line.filter(|&n| n > 0);
        let after_pos = op.after_line.filter(|&n| n > 0);

        if let Some(old_text) = old_text {
            if start_line.is_some() || end_line.is_some() || after_pos.is_some() {
                bail!(
                    "Edit #{}: conflicting locators (cannot combine oldText with startLine/endLine/afterLine)",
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
            let resolved = resolve_text_edit(
                &orig_lines,
                old_text,
                new_text,
                near_line,
                op.replace_all,
                &mut trailing_newline,
                &mut fragments,
            )?;
            spans.extend(resolved);
        } else if op.start_line == Some(0)
            && let Some(end_1) = end_line
            && after_pos != Some(end_1)
        {
            bail!(
                "Invalid line range 0..={end_1} for file with {} lines",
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
                    "Invalid line range {start_1}..={end_1} for file with {} lines",
                    orig_lines.len()
                );
            }
            if !fresh.is_some_and(|v| v.covers(start_1, end_1)) {
                if fresh.is_some() {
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
            let no_op = orig_slice == repl.as_slice();
            spans.push(ResolvedSpan {
                start_line: start_1 - 1,
                end_line: end_1,
                replacement_lines: repl,
                no_op,
            });
        } else if let Some(after) = op.after_line {
            if after == 0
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
                    "afterLine {after} exceeds file line count ({})",
                    orig_lines.len()
                );
            }
            let covered = if orig_lines.is_empty() {
                fresh.is_some_and(|v| v.full)
            } else {
                let anchor = after.max(1).min(orig_lines.len());
                fresh.is_some_and(|v| v.covers(anchor, anchor))
            };
            if !covered {
                if fresh.is_some() {
                    bail!(
                        "Unread or truncated line around afterLine {after} of {} before line-based edit #{}. Read those lines first or use oldText.",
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
            if orig_lines.is_empty() && new_text.ends_with('\n') {
                trailing_newline = true;
            }
            let no_op = repl.is_empty();
            spans.push(ResolvedSpan {
                start_line: after,
                end_line: after,
                replacement_lines: repl,
                no_op,
            });
        } else if op.old_text.is_some() {
            bail!("oldText cannot be empty");
        } else {
            bail!(
                "Edit #{} must specify oldText, startLine, or afterLine",
                idx + 1
            );
        }
    }

    let total_spans = spans.len() + fragments.count + fragments.skipped;
    spans.retain(|s| !s.no_op);
    let real_edits = spans.len() + fragments.count;
    fragments.merge(&mut spans, &mut trailing_newline)?;
    if real_edits == 0 {
        bail!("All edits are no-ops; nothing written.");
    }

    // Sort & verify non-overlapping (only active, non-no-op spans)
    spans.sort_by_key(|s| (s.start_line, s.end_line));
    for w in spans.windows(2) {
        if w[0].end_line > w[1].start_line {
            bail!(
                "Overlapping edits at lines {}..{} and {}..{}",
                w[0].start_line + 1,
                w[0].end_line,
                w[1].start_line + 1,
                w[1].end_line
            );
        }
    }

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
    let mut diff_hunks: Vec<String> = Vec::new();
    let mut cursor = 0usize;

    for span in &spans {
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
        for (i, line) in orig_lines[span.start_line..span.end_line]
            .iter()
            .enumerate()
        {
            hunk.push_str(&format!("-{:>4} | {line}\n", span.start_line + 1 + i));
        }
        for (i, line) in span.replacement_lines.iter().enumerate() {
            hunk.push_str(&format!("+{:>4} | {line}\n", new_start_1 + i));
        }
        diff_hunks.push(hunk);
        new_lines.extend_from_slice(&span.replacement_lines);
        if !span.replacement_lines.is_empty() {
            covered.push((new_start_1, new_lines.len()));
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
        cursor = span.end_line;
    }
    copy_coverage(&mut covered, cursor, orig_lines.len(), new_lines.len());
    new_lines.extend_from_slice(&orig_lines[cursor..]);
    new_endings.extend_from_slice(&endings[cursor..]);

    let mut out = String::new();
    if has_bom {
        out.push('\u{feff}');
    }
    for (i, (line, ending)) in new_lines.iter().zip(&new_endings).enumerate() {
        out.push_str(line);
        if i + 1 < new_lines.len() || trailing_newline {
            out.push_str(if ending.is_empty() {
                default_eol
            } else {
                ending
            });
        }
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
    Ok(PreparedEdit {
        diff: format!("{header}\n{}", diff_hunks.join("")),
        content: out,
        base,
        covered,
    })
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

fn resolve_text_edit(
    lines: &[String],
    old_text: &str,
    new_text: &str,
    near_line: Option<usize>,
    replace_all: bool,
    trailing_newline: &mut bool,
    fragments: &mut FragmentBatch<'_>,
) -> Result<Vec<ResolvedSpan>> {
    let near_line = near_line.filter(|&n| n > 0);
    let needle_norm = old_text.replace("\r\n", "\n");
    let needle: Vec<&str> = needle_norm
        .strip_suffix('\n')
        .unwrap_or(&needle_norm)
        .split('\n')
        .collect();
    if needle.is_empty() || (needle.len() == 1 && needle[0].is_empty()) {
        bail!("oldText cannot be empty");
    }

    // 4-tier lossless tolerant matching:
    // Tier 1: exact line match
    // Tier 2: trailing whitespace tolerant
    // Tier 3: indentation tolerant (re-indents replacement by delta)
    // Tier 4: relaxed whitespace + smart quotes/dashes (preserving uniform indent)
    let mut matches: Vec<(usize, isize)> = Vec::new(); // (0-based start line, indent_delta)
    let mut matched_tier = 1u8;
    for tier in 1..=4 {
        matches = find_matches(lines, &needle, tier);
        if !matches.is_empty() {
            matched_tier = tier;
            break;
        }
    }

    if matches.is_empty() && fragments.resolve(&needle_norm, new_text, near_line, replace_all)? {
        return Ok(Vec::new());
    }

    if matches.is_empty() {
        let hint = closest_region_hint(lines, &needle);
        bail!("oldText not found.\n{hint}");
    }

    if matches.len() > 1 && !replace_all {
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

    if replace_all && matches.len() > 1 {
        let mut filtered = Vec::with_capacity(matches.len());
        let mut last_end = 0usize;
        for (start, delta) in matches {
            if start >= last_end {
                last_end = start + needle.len();
                filtered.push((start, delta));
            }
        }
        matches = filtered;
    }

    let repl_base = split_replacement(new_text);
    let mut out = Vec::new();
    for (start, indent_delta) in matches {
        let end = start + needle.len();
        let use_tabs = lines[start..end]
            .iter()
            .find(|l| !l.trim().is_empty())
            .is_some_and(|l| l.starts_with('\t'));
        let replacement_lines: Vec<String> = if matched_tier >= 3 && (indent_delta != 0 || use_tabs)
        {
            repl_base
                .iter()
                .map(|l| adjust_indent(l, indent_delta, use_tabs))
                .collect()
        } else {
            repl_base.clone()
        };
        let mut no_op = &lines[start..end] == replacement_lines.as_slice();
        if no_op
            && !*trailing_newline
            && !old_text.ends_with('\n')
            && new_text.ends_with('\n')
            && end == lines.len()
        {
            *trailing_newline = true;
            no_op = false;
        }
        out.push(ResolvedSpan {
            start_line: start,
            end_line: end,
            replacement_lines,
            no_op,
        });
    }
    Ok(out)
}

struct FragmentHit {
    start: usize,
    end: usize,
    line: usize,
    replacement: std::sync::Arc<str>,
}

struct FragmentBatch<'a> {
    // Normalized original bytes, including any final newline.
    source: &'a str,
    hits: Vec<FragmentHit>,
    count: usize,
    skipped: usize,
}

impl FragmentBatch<'_> {
    /// Only used after all whole-line tiers failed.
    fn resolve(
        &mut self,
        needle: &str,
        new_text: &str,
        near_line: Option<usize>,
        replace_all: bool,
    ) -> Result<bool> {
        let replacement: std::sync::Arc<str> = new_text.replace("\r\n", "\n").into();
        let mut line = 0;
        let mut prev = 0;
        let mut hits: Vec<_> = self
            .source
            .match_indices(needle)
            .map(|(at, _)| {
                line += self.source[prev..at].matches('\n').count();
                prev = at;
                (at, line)
            })
            .collect();
        if hits.is_empty() {
            return Ok(false);
        }
        if hits.len() > 1 && !replace_all {
            let listed: Vec<String> = hits
                .iter()
                .take(12)
                .map(|(_, l)| (l + 1).to_string())
                .collect();
            if let Some(near) = near_line {
                hits.sort_by_key(|(_, line)| line.abs_diff(near.saturating_sub(1)));
            }
            let distance = |i: usize| near_line.map(|n| hits[i].1.abs_diff(n.saturating_sub(1)));
            anyhow::ensure!(
                near_line.is_some() && distance(0) < distance(1),
                "Ambiguous oldText: found {} occurrences inside lines {}. Retry with `nearLine` or more surrounding context.",
                hits.len(),
                listed.join(", ")
            );
            hits.truncate(1);
        }
        if replacement.as_ref() == needle {
            self.skipped += 1;
            return Ok(true);
        }
        self.count += 1;
        self.hits
            .extend(hits.into_iter().map(|(start, line)| FragmentHit {
                start,
                end: start + needle.len(),
                line,
                replacement: replacement.clone(),
            }));
        Ok(true)
    }

    // Expand to whole-line diff hunks only after checking original byte intervals.
    fn merge(mut self, spans: &mut Vec<ResolvedSpan>, trailing_newline: &mut bool) -> Result<()> {
        self.hits.sort_unstable_by_key(|h| h.start);
        let source = self.source.strip_suffix('\n').unwrap_or(self.source);
        let mut hits = self.hits.iter().peekable();
        while let Some(first) = hits.peek() {
            let start_line = first.line;
            let mut end_line = start_line;
            let mut cursor = source[..first.start].rfind('\n').map_or(0, |n| n + 1);
            let mut text = String::new();
            while let Some(hit) = hits.next_if(|h| h.line <= end_line) {
                if hit.start < cursor {
                    bail!("Overlapping edits at line {}", hit.line + 1);
                }
                text.push_str(&source[cursor..hit.start]);
                cursor = hit.end.min(source.len());
                end_line = hit.line + source[hit.start..cursor].matches('\n').count();
                if hit.end > source.len() {
                    *trailing_newline = hit.replacement.ends_with('\n');
                    text.push_str(
                        hit.replacement
                            .strip_suffix('\n')
                            .unwrap_or(&hit.replacement),
                    );
                } else {
                    text.push_str(&hit.replacement);
                }
            }
            text.push_str(source[cursor..].split('\n').next().unwrap());
            spans.push(ResolvedSpan {
                start_line,
                end_line: end_line + 1,
                replacement_lines: text.split('\n').map(str::to_string).collect(),
                no_op: false,
            });
        }
        Ok(())
    }
}

fn find_matches(lines: &[String], needle: &[&str], tier: u8) -> Vec<(usize, isize)> {
    let n = needle.len();
    if n > lines.len() {
        return Vec::new();
    }
    let mut hits = Vec::new();
    for start in 0..=(lines.len() - n) {
        let mut ok = true;
        let mut indent_delta: Option<isize> = None;
        let mut indent_uniform = true;
        for i in 0..n {
            let a = lines[start + i].as_str();
            let b = needle[i];
            let matched = match tier {
                1 => a == b,
                2 => a.trim_end() == b.trim_end(),
                3 => {
                    if a.trim() != b.trim() {
                        false
                    } else if !a.trim().is_empty() {
                        let d = leading_cols(a) as isize - leading_cols(b) as isize;
                        match indent_delta {
                            None => {
                                indent_delta = Some(d);
                                true
                            }
                            Some(prev) => prev == d,
                        }
                    } else {
                        true
                    }
                }
                _ => {
                    if relax_str(a) != relax_str(b) {
                        false
                    } else {
                        if !a.trim().is_empty() {
                            let d = leading_cols(a) as isize - leading_cols(b) as isize;
                            match indent_delta {
                                None => indent_delta = Some(d),
                                Some(prev) if prev != d => indent_uniform = false,
                                _ => {}
                            }
                        }
                        true
                    }
                }
            };
            if !matched {
                ok = false;
                break;
            }
        }
        if ok {
            let delta = if indent_uniform {
                indent_delta.unwrap_or(0)
            } else {
                0
            };
            hits.push((start, delta));
        }
    }
    hits
}

const TAB_WIDTH: usize = 4;

fn leading_cols(s: &str) -> usize {
    let mut cols = 0usize;
    for c in s.chars() {
        match c {
            ' ' => cols += 1,
            '\t' => cols += TAB_WIDTH,
            _ => break,
        }
    }
    cols
}

fn adjust_indent(line: &str, delta_cols: isize, use_tabs: bool) -> String {
    if line.trim().is_empty() {
        return line.to_string();
    }
    let cur = leading_cols(line);
    let target = (cur as isize + delta_cols).max(0) as usize;
    let rest = line.trim_start_matches([' ', '\t']);
    if use_tabs {
        format!(
            "{}{}{rest}",
            "\t".repeat(target / TAB_WIDTH),
            " ".repeat(target % TAB_WIDTH)
        )
    } else {
        format!("{}{rest}", " ".repeat(target))
    }
}

/// Normalize typographic quotes/dashes and collapse whitespace outside quoted literals.
/// Whitespace inside `'...'`, `"..."`, or `` `...` `` is preserved verbatim to avoid
/// cross-literal false matches.
fn relax_str(s: &str) -> String {
    let norm = s
        .replace(['\u{2018}', '\u{2019}'], "'")
        .replace(['\u{201c}', '\u{201d}'], "\"")
        .replace(['\u{2013}', '\u{2014}'], "-");
    let mut out = String::with_capacity(norm.len());
    let mut quote: Option<char> = None;
    let mut escaped = false;
    let mut pending_space = false;
    for c in norm.trim().chars() {
        if let Some(q) = quote {
            out.push(c);
            if escaped {
                escaped = false;
            } else if c == '\\' {
                escaped = true;
            } else if c == q {
                quote = None;
            }
            continue;
        }
        if c.is_whitespace() {
            pending_space = true;
            continue;
        }
        if pending_space && !out.is_empty() {
            out.push(' ');
        }
        pending_space = false;
        if matches!(c, '"' | '\'' | '`') {
            quote = Some(c);
        }
        out.push(c);
    }
    out
}

fn closest_region_hint(lines: &[String], needle: &[&str]) -> String {
    if lines.is_empty() {
        return "File is empty.".into();
    }
    let first = needle[0].trim();
    let needle_words: Vec<&str> = first.split_whitespace().collect();
    let mut best_idx = 0usize;
    let mut best_score = 0usize;
    for (i, line) in lines.iter().enumerate() {
        let score = needle_words
            .iter()
            .filter(|w| !w.is_empty() && line.contains(**w))
            .count();
        if score > best_score {
            best_score = score;
            best_idx = i;
        }
    }
    let start = best_idx.saturating_sub(2);
    let end = (best_idx + needle.len() + 2).min(lines.len());
    let mut hint = format!("Closest region near line {}:\n", best_idx + 1);
    for (i, l) in lines[start..end].iter().enumerate() {
        hint.push_str(&format!("{:>4} | {l}\n", start + 1 + i));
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
        check,
    )
}

pub(super) fn atomic_write_with_permissions(
    path: &Path,
    bytes: &[u8],
    existing_perms: Option<fs::Permissions>,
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
        fs::rename(&tmp, path)?;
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
    fn relax_str_preserves_whitespace_inside_quoted_literals() {
        assert_ne!(
            relax_str("let msg = \"hello   world\";"),
            relax_str("let msg = \"hello world\";")
        );
        assert_eq!(
            relax_str("  let   x  =  \"a  b\"; "),
            relax_str("let x = \"a  b\";")
        );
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
    fn bom_tier4_indent_and_eof_fragment_newline_work_cleanly() {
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

        // 2. Tier-4 smart-quote/relaxed match preserves original indentation.
        let q_file = dir.path().join("quotes.rs");
        fs::write(&q_file, "fn f() {\n    let c = \u{201c}smart\u{201d};\n}\n").unwrap();
        apply_edits(
            &q_file,
            &[text_edit("let c = \"smart\";", "let c = \"ascii\";")],
            false,
            &mut views,
        )
        .unwrap();
        assert_eq!(
            fs::read_to_string(&q_file).unwrap(),
            "fn f() {\n    let c = \"ascii\";\n}\n"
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
            "startLine": 1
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

        // 5. Explicit JSON null for newText / replaceAll deserializes cleanly (B-03).
        let null_fields: EditOp = serde_json::from_value(serde_json::json!({
            "startLine": 1,
            "endLine": 1,
            "newText": null,
            "replaceAll": null
        }))
        .unwrap();
        apply_edits(&f3, &[null_fields], false, &mut views).unwrap();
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
}
