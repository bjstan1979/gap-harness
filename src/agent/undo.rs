//! Lightweight in-memory undo stack for `write` and `edit` tools.
//!
//! Only tracks file mutations made directly by `write` and `edit` in the current
//! runtime. Never scans the workspace, never writes blob stores, and never blocks
//! `bash` or `bg_task` execution.

use crate::agent::edit::{atomic_write_with_permissions, file_key, lock_files, sha256_hex};
use anyhow::{Context, Result, bail, ensure};
use std::collections::VecDeque;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

const MAX_UNDO_ENTRIES: usize = 64;
const MAX_SNAPSHOT_BYTES: usize = 2 * 1024 * 1024; // 2 MiB per file snapshot

#[derive(Debug, Clone)]
pub struct UndoEntry {
    pub id: u64,
    pub path: PathBuf,
    pub tool: &'static str,
    /// `None` means the file did not exist before this write (undo deletes it).
    pub before: Option<Vec<u8>>,
    #[cfg(unix)]
    pub before_mode: Option<u32>,
    pub after_hash: String,
    pub timestamp: String,
}

#[derive(Debug, Clone)]
pub struct UndoSummary {
    pub id: u64,
    pub path: PathBuf,
    pub tool: &'static str,
    pub created: bool,
    pub timestamp: String,
}

#[derive(Debug, Clone)]
pub struct UndoOutcome {
    pub restored: Vec<PathBuf>,
    pub removed: Vec<PathBuf>,
}

impl std::fmt::Display for UndoOutcome {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Partial undo: {}", self.format_summary())
    }
}

impl UndoOutcome {
    /// A failed batch carries its completed mutations as typed error context.
    pub fn completed(result: &Result<Self>) -> Option<&Self> {
        match result {
            Ok(out) => Some(out),
            Err(err) => err.downcast_ref::<Self>(),
        }
    }

    pub fn touched_paths(&self) -> impl Iterator<Item = &Path> {
        self.restored
            .iter()
            .chain(self.removed.iter())
            .map(PathBuf::as_path)
    }

    pub fn format_summary(&self) -> String {
        let mut lines = Vec::new();
        for p in &self.restored {
            lines.push(format!("restored {}", p.display()));
        }
        for p in &self.removed {
            lines.push(format!("removed newly created {}", p.display()));
        }
        format!(
            "Undone {} file edit(s): {}",
            self.restored.len() + self.removed.len(),
            lines.join("; ")
        )
    }
}

// The runtime's outer mutex protects the handle, not the history. Tool callers
// clone this handle before taking any file locks and never reacquire the outer
// mutex while holding one (the command interface still calls undo through it).
#[derive(Debug, Default, Clone)]
pub struct FileUndoStack {
    history: Arc<Mutex<UndoHistory>>,
}

#[derive(Debug, Default)]
struct UndoHistory {
    entries: VecDeque<Arc<UndoEntry>>,
    next_id: u64,
}

impl FileUndoStack {
    fn history(&self) -> std::sync::MutexGuard<'_, UndoHistory> {
        self.history.lock().unwrap_or_else(|e| e.into_inner())
    }

    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.history().entries.len()
    }

    #[cfg(test)]
    pub fn is_empty(&self) -> bool {
        self.history().entries.is_empty()
    }

    /// Atomically write `new_bytes` to `path` and record the previous file state
    /// in the in-memory undo stack (when within size limits).
    #[cfg(test)]
    pub fn write_and_record(
        &mut self,
        path: &Path,
        new_bytes: &[u8],
        expected_base: Option<&str>,
        tool: &'static str,
    ) -> Result<Option<String>> {
        let file = super::edit::lock_file(path)?;
        self.write_and_record_locked(path, new_bytes, expected_base, tool, &file)
    }

    /// Caller holds the file lock across tool-specific preparation and view publication.
    pub(super) fn write_and_record_locked(
        &self,
        path: &Path,
        new_bytes: &[u8],
        expected_base: Option<&str>,
        tool: &'static str,
        _file: &super::edit::WriteGuard,
    ) -> Result<Option<String>> {
        let existing_meta = match fs::symlink_metadata(path) {
            Ok(meta) => Some(meta),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => None,
            Err(err) => {
                return Err(err).with_context(|| format!("Cannot inspect {}", path.display()));
            }
        };
        ensure!(
            tool != "create" || existing_meta.is_none(),
            "File already exists: {}",
            path.display()
        );
        let mut before_bytes: Option<Vec<u8>> = None;
        let mut note: Option<String> = None;

        #[cfg(unix)]
        let before_mode = existing_meta.as_ref().map(|m| {
            use std::os::unix::fs::PermissionsExt;
            m.permissions().mode()
        });
        let existing_perms = existing_meta.as_ref().map(|m| m.permissions());

        if let Some(meta) = &existing_meta {
            ensure!(
                !meta.file_type().is_symlink(),
                "Refusing to overwrite symlink: {}",
                path.display()
            );
            ensure!(
                meta.is_file(),
                "Refusing to overwrite non-regular file: {}",
                path.display()
            );
            if meta.len() <= MAX_SNAPSHOT_BYTES as u64 {
                let old = fs::read(path)
                    .with_context(|| format!("Cannot read existing {}", path.display()))?;
                if let Some(base) = expected_base {
                    ensure!(
                        sha256_hex(&old) == base,
                        "File changed on disk while preparing edit: {}",
                        path.display()
                    );
                }
                before_bytes = Some(old);
            } else {
                if let Some(base) = expected_base {
                    let old = fs::read(path)
                        .with_context(|| format!("Cannot read existing {}", path.display()))?;
                    ensure!(
                        sha256_hex(&old) == base,
                        "File changed on disk while preparing edit: {}",
                        path.display()
                    );
                }
                note = Some(format!(
                    "undo snapshot skipped (file exceeds {} MiB)",
                    MAX_SNAPSHOT_BYTES / (1024 * 1024)
                ));
            }
        } else if expected_base.is_some() {
            bail!("File vanished before write completed: {}", path.display());
        }

        let after_hash = sha256_hex(new_bytes);
        let target = super::sandbox::target(path, true)?;
        atomic_write_with_permissions(
            &target.path,
            new_bytes,
            existing_perms,
            tool == "create",
            || {
                if let Some(base) = expected_base {
                    let current = fs::read(path).with_context(|| {
                        format!("Cannot verify {} before rename", path.display())
                    })?;
                    ensure!(
                        sha256_hex(&current) == base,
                        "File changed on disk during write: {}",
                        path.display()
                    );
                }
                Ok(())
            },
        )?;

        // Record only if we had no size-limit skip.
        if note.is_none() {
            let canonical = file_key(path);
            let timestamp = chrono::Local::now().format("%H:%M:%S").to_string();
            let mut history = self.history();
            history.next_id += 1;
            let id = history.next_id;
            history.entries.push_back(Arc::new(UndoEntry {
                id,
                path: canonical,
                tool,
                before: before_bytes,
                #[cfg(unix)]
                before_mode,
                after_hash,
                timestamp,
            }));
            while history.entries.len() > MAX_UNDO_ENTRIES {
                history.entries.pop_front();
            }
        }
        Ok(note)
    }

    /// Delete `path` under an already-held lock and record the previous bytes for undo.
    pub(super) fn delete_and_record_locked(
        &self,
        path: &Path,
        expected_base: Option<&str>,
        tool: &'static str,
        _file: &super::edit::WriteGuard,
    ) -> Result<Option<String>> {
        let meta = fs::symlink_metadata(path)
            .with_context(|| format!("Cannot inspect {}", path.display()))?;
        ensure!(
            !meta.file_type().is_symlink() && meta.is_file(),
            "Refusing to delete symlink or non-regular file: {}",
            path.display()
        );
        #[cfg(unix)]
        let before_mode = {
            use std::os::unix::fs::PermissionsExt;
            Some(meta.permissions().mode())
        };
        let mut before_bytes: Option<Vec<u8>> = None;
        let mut note: Option<String> = None;
        if meta.len() <= MAX_SNAPSHOT_BYTES as u64 {
            let old = fs::read(path).with_context(|| format!("Cannot read {}", path.display()))?;
            if let Some(base) = expected_base {
                ensure!(
                    sha256_hex(&old) == base,
                    "File changed on disk before delete: {}",
                    path.display()
                );
            }
            before_bytes = Some(old);
        } else {
            if let Some(base) = expected_base {
                let old =
                    fs::read(path).with_context(|| format!("Cannot read {}", path.display()))?;
                ensure!(
                    sha256_hex(&old) == base,
                    "File changed on disk before delete: {}",
                    path.display()
                );
            }
            note = Some(format!(
                "undo snapshot skipped (file exceeds {} MiB)",
                MAX_SNAPSHOT_BYTES / (1024 * 1024)
            ));
        }

        let target = super::sandbox::target(path, false)?;
        fs::remove_file(&target.path)
            .with_context(|| format!("Cannot delete {}", path.display()))?;

        if note.is_none() {
            let canonical = file_key(path);
            let timestamp = chrono::Local::now().format("%H:%M:%S").to_string();
            let mut history = self.history();
            history.next_id += 1;
            let id = history.next_id;
            history.entries.push_back(Arc::new(UndoEntry {
                id,
                path: canonical,
                tool,
                before: before_bytes,
                #[cfg(unix)]
                before_mode,
                after_hash: String::new(),
                timestamp,
            }));
            while history.entries.len() > MAX_UNDO_ENTRIES {
                history.entries.pop_front();
            }
        }
        Ok(note)
    }

    pub fn list(&self) -> Vec<UndoSummary> {
        self.history()
            .entries
            .iter()
            .rev()
            .map(|e| UndoSummary {
                id: e.id,
                path: e.path.clone(),
                tool: e.tool,
                created: e.before.is_none(),
                timestamp: e.timestamp.clone(),
            })
            .collect()
    }

    pub fn format_list(&self, cwd: &Path) -> String {
        let history = self.history();
        if history.entries.is_empty() {
            return "No file edits recorded in undo history (bash side effects are not tracked)."
                .into();
        }
        let mut lines = vec![format!(
            "File undo history ({} edit(s), newest first; bash side effects are not tracked):",
            history.entries.len()
        )];
        for (idx, e) in history.entries.iter().rev().take(20).enumerate() {
            let rel = e.path.strip_prefix(cwd).unwrap_or(&e.path);
            let kind = if e.before.is_none() {
                "created"
            } else {
                e.tool
            };
            lines.push(format!(
                "  {}. [#{}] {} ({}, {})",
                idx + 1,
                e.id,
                rel.display(),
                kind,
                e.timestamp
            ));
        }
        lines.join("\n")
    }

    /// Undo the most recent `steps` edits (optionally filtered to a single `target_path`).
    /// Unless `force` is true, refuses to overwrite a file whose current on-disk content
    /// differs from the last recorded `write`/`edit` (e.g. modified externally via `bash`).
    pub fn undo(
        &mut self,
        target_path: Option<&Path>,
        steps: usize,
        force: bool,
    ) -> Result<UndoOutcome> {
        self.undo_with(target_path, steps, force, |_| {})
    }

    /// Report completed restores (including a partial batch) before releasing
    /// file locks, so callers can invalidate views before a writer updates them.
    pub(super) fn undo_with(
        &self,
        target_path: Option<&Path>,
        steps: usize,
        force: bool,
        on_completed: impl FnOnce(&UndoOutcome),
    ) -> Result<UndoOutcome> {
        ensure!(steps >= 1, "undo 'steps' must be at least 1");
        let target_norm = target_path.map(file_key);
        self.undo_selected(
            |history| history.select(target_path, target_norm.as_deref(), steps),
            force,
            on_completed,
        )
    }

    pub fn undo_by_id(&mut self, id: u64, force: bool) -> Result<UndoOutcome> {
        self.undo_selected(|history| history.select_by_id(id), force, |_| {})
    }

    fn undo_selected(
        &self,
        select: impl Fn(&UndoHistory) -> Result<Vec<Arc<UndoEntry>>>,
        force: bool,
        on_completed: impl FnOnce(&UndoOutcome),
    ) -> Result<UndoOutcome> {
        loop {
            let entries = select(&self.history())?;
            // Never hold history while waiting on a file lock: a writer on
            // that file may need history to publish its snapshot and finish.
            let _files = lock_files(entries.iter().map(|entry| entry.path.as_path()))?;
            let current = select(&self.history())?;
            if !entries
                .iter()
                .map(|e| e.id)
                .eq(current.iter().map(|e| e.id))
            {
                // A write, another undo, or eviction changed the selection.
                // Drop all guards before replanning (lock stripes may overlap).
                continue;
            }

            // The selection is now fixed. Keep its snapshots alive even if
            // unrelated writes subsequently evict them from the bounded log.
            let result = self.restore_selected(&entries, force);
            if let Some(completed) = UndoOutcome::completed(&result) {
                on_completed(completed);
            }
            return result;
        }
    }

    fn restore_selected(&self, entries: &[Arc<UndoEntry>], force: bool) -> Result<UndoOutcome> {
        for entry in entries {
            super::sandbox::check(&entry.path)?;
        }
        // Pre-validate every file against external changes before mutating disk.
        if !force {
            // The next older snapshot must match what the newer undo restores.
            let mut simulated = std::collections::HashMap::new();
            for entry in entries {
                let current = match simulated.insert(&entry.path, entry.before.as_deref()) {
                    Some(bytes) => bytes.map(sha256_hex),
                    None => {
                        if entry.after_hash.is_empty() {
                            match fs::symlink_metadata(&entry.path) {
                                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                                    Some(String::new())
                                }
                                Ok(_) => bail!(
                                    "{} reappeared after delete; pass force=true to overwrite with the earlier snapshot",
                                    entry.path.display()
                                ),
                                Err(err) => {
                                    return Err(err).with_context(|| {
                                        format!(
                                            "Cannot verify {} before undo",
                                            entry.path.display()
                                        )
                                    });
                                }
                            }
                        } else {
                            ensure!(
                                fs::symlink_metadata(&entry.path).is_ok_and(|m| m.is_file()),
                                "Cannot verify {} before undo (missing or not a regular file; pass force=true to restore anyway)",
                                entry.path.display()
                            );
                            Some(sha256_hex(&fs::read(&entry.path).with_context(|| {
                                format!(
                                    "Cannot verify {} before undo (file missing or unreadable; pass force=true to restore anyway)",
                                    entry.path.display()
                                )
                            })?))
                        }
                    }
                };
                ensure!(
                    current.as_ref() == Some(&entry.after_hash),
                    "{} was modified outside write/edit (e.g. via bash or user); pass force=true to overwrite with the earlier snapshot",
                    entry.path.display()
                );
            }
        }

        let mut restored = Vec::new();
        let mut removed = Vec::new();
        for entry in entries {
            if let Err(err) = entry.restore() {
                let err = err.context(format!(
                    "Cannot undo #{} ({}); failed and unattempted snapshots not consumed",
                    entry.id,
                    entry.path.display()
                ));
                if restored.is_empty() && removed.is_empty() {
                    return Err(err);
                }
                return Err(err.context(UndoOutcome { restored, removed }));
            }
            // Consume only after success, by ID: other files can append,
            // undo or evict entries while we're doing disk I/O.
            self.history().entries.retain(|e| e.id != entry.id);
            let (current, previous) = if entry.before.is_some() {
                (&mut restored, &mut removed)
            } else {
                (&mut removed, &mut restored)
            };
            previous.retain(|p| p != &entry.path);
            if !current.contains(&entry.path) {
                current.push(entry.path.clone());
            }
        }

        Ok(UndoOutcome { restored, removed })
    }
}

impl UndoHistory {
    fn select(
        &self,
        target_path: Option<&Path>,
        target_norm: Option<&Path>,
        steps: usize,
    ) -> Result<Vec<Arc<UndoEntry>>> {
        let entries: Vec<_> = self
            .entries
            .iter()
            .rev()
            .filter(|e| {
                target_norm.is_none()
                    || Some(e.path.as_path()) == target_norm
                    || Some(e.path.as_path()) == target_path
            })
            .take(steps)
            .cloned()
            .collect();
        if entries.is_empty() {
            if let Some(p) = target_path {
                bail!("No recorded write/edit history for {}", p.display());
            }
            bail!("Nothing to undo (no write/edit history recorded in this session).");
        }
        Ok(entries)
    }

    fn select_by_id(&self, id: u64) -> Result<Vec<Arc<UndoEntry>>> {
        let Some(entry) = self.entries.iter().find(|e| e.id == id) else {
            bail!("Undo entry #{id} not found");
        };
        // Undo this entry and any newer entries for the same file so history stays consistent.
        Ok(self
            .entries
            .iter()
            .rev()
            .take_while(|e| e.id >= id)
            .filter(|e| e.path == entry.path)
            .cloned()
            .collect())
    }
}

impl UndoEntry {
    fn restore(&self) -> Result<()> {
        let target = super::sandbox::target(&self.path, self.before.is_some())?;
        if let Some(bytes) = &self.before {
            #[cfg(unix)]
            let perms = self.before_mode.map(|m| {
                use std::os::unix::fs::PermissionsExt;
                fs::Permissions::from_mode(m)
            });
            #[cfg(not(unix))]
            let perms = fs::metadata(&self.path).ok().map(|m| m.permissions());
            atomic_write_with_permissions(&target.path, bytes, perms, false, || Ok(()))
        } else {
            match fs::remove_file(&target.path) {
                Ok(()) => Ok(()),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
                Err(e) => Err(e.into()),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn forced_undo_replans_when_a_writer_publishes_on_the_locked_file() {
        use std::sync::mpsc;
        use std::time::{Duration, Instant};

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("file");
        let mut stack = FileUndoStack::default();
        stack
            .write_and_record(&path, b"older", None, "write")
            .unwrap();
        let file = crate::agent::edit::lock_file(&path).unwrap();
        let undo = stack.clone();
        let (selected_tx, selected_rx) = mpsc::channel();
        let (done_tx, done_rx) = mpsc::channel();
        let worker = std::thread::spawn(move || {
            let first = std::cell::Cell::new(true);
            let result = undo.undo_selected(
                |history| {
                    let selected = history.select(None, None, 1)?;
                    if first.replace(false) {
                        selected_tx.send(selected[0].id).unwrap();
                    }
                    Ok(selected)
                },
                true,
                |_| {},
            );
            done_tx.send(result).unwrap();
        });
        let timeout = Duration::from_secs(10);
        assert_eq!(selected_rx.recv_timeout(timeout).unwrap(), 1);
        // If a regression keeps history locked while waiting for `file`,
        // fail with a timeout rather than deadlocking the test process.
        let deadline = Instant::now() + timeout;
        while stack.history.try_lock().is_err() {
            assert!(
                Instant::now() < deadline,
                "undo blocked history publication"
            );
            std::thread::sleep(Duration::from_millis(1));
        }
        stack
            .write_and_record_locked(&path, b"newer", None, "write", &file)
            .unwrap();
        drop(file);
        done_rx.recv_timeout(timeout).unwrap().unwrap();
        worker.join().unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"older");
        assert_eq!(stack.list().iter().map(|e| e.id).collect::<Vec<_>>(), [1]);
    }

    #[test]
    fn batch_undo_rejects_external_change_between_snapshots_before_restoring() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("file");
        let mut stack = FileUndoStack::default();
        fs::write(&path, "A").unwrap();
        stack.write_and_record(&path, b"B", None, "write").unwrap();
        fs::write(&path, "C").unwrap();
        stack.write_and_record(&path, b"D", None, "write").unwrap();
        assert!(stack.undo(None, 2, false).is_err());
        assert_eq!(stack.len(), 2);
        assert_eq!(fs::read(&path).unwrap(), b"D");
        stack.undo(None, 1, false).unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"C");
        assert!(stack.undo(None, 1, false).is_err());
    }

    #[test]
    #[cfg(unix)]
    fn undo_refuses_a_replacement_symlink() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a");
        let mut stack = FileUndoStack::default();
        stack.write_and_record(&path, b"x", None, "write").unwrap();
        fs::rename(&path, dir.path().join("b")).unwrap();
        std::os::unix::fs::symlink("b", &path).unwrap();
        assert!(stack.undo(None, 1, false).is_err());
        assert!(path.is_symlink());
    }

    #[test]
    fn write_and_undo_restores_modified_and_removes_created() {
        let dir = tempfile::tempdir().unwrap();
        let existing = dir.path().join("a.txt");
        let created = dir.path().join("b.txt");
        fs::write(&existing, "v1\n").unwrap();

        let mut stack = FileUndoStack::default();
        stack
            .write_and_record(&existing, b"v2\n", None, "edit")
            .unwrap();
        stack
            .write_and_record(&created, b"new\n", None, "write")
            .unwrap();
        assert_eq!(stack.len(), 2);
        assert_eq!(fs::read_to_string(&existing).unwrap(), "v2\n");
        assert_eq!(fs::read_to_string(&created).unwrap(), "new\n");

        // Undo created file first
        let out1 = stack.undo(None, 1, false).unwrap();
        assert_eq!(out1.removed.len(), 1);
        assert!(!created.exists());

        // Undo edit to existing file
        let out2 = stack.undo(None, 1, false).unwrap();
        assert_eq!(out2.restored.len(), 1);
        assert_eq!(fs::read_to_string(&existing).unwrap(), "v1\n");
        assert!(stack.is_empty());
    }

    #[test]
    fn failed_restore_preserves_failed_and_older_snapshots_for_retry() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("blocked");
        let mut stack = FileUndoStack::default();
        stack.write_and_record(&file, b"a", None, "write").unwrap();
        stack.write_and_record(&file, b"b", None, "edit").unwrap();
        fs::remove_file(&file).unwrap();
        fs::create_dir(&file).unwrap();
        assert!(stack.undo_by_id(1, true).is_err());
        assert_eq!(stack.len(), 2);
        fs::remove_dir(&file).unwrap();
        stack.undo_by_id(2, true).unwrap();
        assert_eq!(fs::read(&file).unwrap(), b"a");
        stack.undo_by_id(1, false).unwrap();
        assert!(!file.exists());
    }

    #[test]
    fn undo_guards_against_external_modifications_unless_forced() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("guarded.txt");
        fs::write(&file, "orig\n").unwrap();

        let mut stack = FileUndoStack::default();
        stack
            .write_and_record(&file, b"edited\n", None, "edit")
            .unwrap();
        // Simulate external bash modification
        fs::write(&file, "external\n").unwrap();

        let err = stack.undo(Some(&file), 1, false).unwrap_err();
        assert!(err.to_string().contains("modified outside write/edit"));
        assert_eq!(fs::read_to_string(&file).unwrap(), "external\n");

        // Forced undo overwrites with earlier snapshot
        stack.undo(Some(&file), 1, true).unwrap();
        assert_eq!(fs::read_to_string(&file).unwrap(), "orig\n");
    }
}
