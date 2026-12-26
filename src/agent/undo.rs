//! Lightweight in-memory undo stack for `write` and `edit` tools.
//!
//! Only tracks file mutations made directly by `write` and `edit` in the current
//! runtime. Never scans the workspace, never writes blob stores, and never blocks
//! `bash` or `bg_task` execution.

use crate::agent::edit::{
    atomic_write_with_permissions, file_key, lock_file, lock_files, sha256_hex,
};
use anyhow::{Context, Result, bail, ensure};
use std::collections::VecDeque;
use std::fs;
use std::path::{Path, PathBuf};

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

#[derive(Debug, Default)]
pub struct FileUndoStack {
    entries: VecDeque<UndoEntry>,
    next_id: u64,
}

impl FileUndoStack {
    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    #[cfg(test)]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Atomically write `new_bytes` to `path` and record the previous file state
    /// in the in-memory undo stack (when within size limits).
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn write_and_record(
        &mut self,
        path: &Path,
        new_bytes: &[u8],
        expected_base: Option<&str>,
        tool: &'static str,
    ) -> Result<Option<String>> {
        let file = lock_file(path);
        self.write_and_record_locked(path, new_bytes, expected_base, tool, &file)
    }

    /// Caller holds the file lock across tool-specific preparation and view publication.
    pub(super) fn write_and_record_locked(
        &mut self,
        path: &Path,
        new_bytes: &[u8],
        expected_base: Option<&str>,
        tool: &'static str,
        _file: &std::sync::MutexGuard<'static, ()>,
    ) -> Result<Option<String>> {
        let existing_meta = match fs::symlink_metadata(path) {
            Ok(meta) => Some(meta),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => None,
            Err(err) => {
                return Err(err).with_context(|| format!("Cannot inspect {}", path.display()));
            }
        };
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
        atomic_write_with_permissions(path, new_bytes, existing_perms, || {
            if let Some(base) = expected_base {
                let current = fs::read(path)
                    .with_context(|| format!("Cannot verify {} before rename", path.display()))?;
                ensure!(
                    sha256_hex(&current) == base,
                    "File changed on disk during write: {}",
                    path.display()
                );
            }
            Ok(())
        })?;

        // Record only if we had no size-limit skip.
        if note.is_none() {
            self.next_id += 1;
            let canonical = file_key(path);
            self.entries.push_back(UndoEntry {
                id: self.next_id,
                path: canonical,
                tool,
                before: before_bytes,
                #[cfg(unix)]
                before_mode,
                after_hash,
                timestamp: chrono::Local::now().format("%H:%M:%S").to_string(),
            });
            while self.entries.len() > MAX_UNDO_ENTRIES {
                self.entries.pop_front();
            }
        }
        Ok(note)
    }

    pub fn list(&self) -> Vec<UndoSummary> {
        self.entries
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
        if self.entries.is_empty() {
            return "No file edits recorded in undo history (bash side effects are not tracked)."
                .into();
        }
        let mut lines = vec![format!(
            "File undo history ({} edit(s), newest first; bash side effects are not tracked):",
            self.entries.len()
        )];
        for (idx, e) in self.entries.iter().rev().take(20).enumerate() {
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
        ensure!(steps >= 1, "undo 'steps' must be at least 1");
        let target_norm = target_path.map(file_key);

        // Select matching indices from newest to oldest.
        let mut indices = Vec::with_capacity(steps.min(self.entries.len()));
        for (idx, entry) in self.entries.iter().enumerate().rev() {
            let matches = match &target_norm {
                Some(t) => &entry.path == t || entry.path == target_path.unwrap(),
                None => true,
            };
            if matches {
                indices.push(idx);
                if indices.len() == steps {
                    break;
                }
            }
        }
        if indices.is_empty() {
            if let Some(p) = target_path {
                bail!("No recorded write/edit history for {}", p.display());
            }
            bail!("Nothing to undo (no write/edit history recorded in this session).");
        }

        // Hold every selected path from validation to the last restore, even
        // for force=true. Other runtimes may use independent undo stacks.
        let _files = lock_files(indices.iter().map(|&idx| self.entries[idx].path.as_path()));

        // Pre-validate every file against external changes before mutating disk.
        if !force {
            // The next older snapshot must match what the newer undo restores.
            let mut simulated = std::collections::HashMap::new();
            for &idx in &indices {
                let entry = &self.entries[idx];
                let current = match simulated.insert(&entry.path, entry.before.as_deref()) {
                    Some(bytes) => bytes.map(sha256_hex),
                    None => Some(sha256_hex(&fs::read(&entry.path).with_context(|| {
                        format!("Cannot verify {} before undo (file missing or unreadable; pass force=true to restore anyway)", entry.path.display())
                    })?)),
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
        for idx in indices {
            let entry = &self.entries[idx];
            if let Err(err) = entry.restore() {
                let err = err.context(format!(
                    "Cannot undo #{} ({}); failed and unattempted snapshots retained for retry",
                    entry.id,
                    entry.path.display()
                ));
                if restored.is_empty() && removed.is_empty() {
                    return Err(err);
                }
                return Err(err.context(UndoOutcome { restored, removed }));
            }
            // Consume a snapshot only after its disk operation succeeded.
            let entry = self.entries.remove(idx).expect("valid undo index");
            let (current, previous) = if entry.before.is_some() {
                (&mut restored, &mut removed)
            } else {
                (&mut removed, &mut restored)
            };
            previous.retain(|p| p != &entry.path);
            if !current.contains(&entry.path) {
                current.push(entry.path);
            }
        }

        Ok(UndoOutcome { restored, removed })
    }

    pub fn undo_by_id(&mut self, id: u64, force: bool) -> Result<UndoOutcome> {
        let Some(pos) = self.entries.iter().position(|e| e.id == id) else {
            bail!("Undo entry #{id} not found");
        };
        let path = self.entries[pos].path.clone();
        // Undo this entry and any newer entries for the same file so history stays consistent.
        let steps = self
            .entries
            .iter()
            .skip(pos)
            .filter(|e| e.path == path)
            .count();
        self.undo(Some(&path), steps, force)
    }
}

impl UndoEntry {
    fn restore(&self) -> Result<()> {
        if let Some(bytes) = &self.before {
            #[cfg(unix)]
            let perms = self.before_mode.map(|m| {
                use std::os::unix::fs::PermissionsExt;
                fs::Permissions::from_mode(m)
            });
            #[cfg(not(unix))]
            let perms = fs::metadata(&self.path).ok().map(|m| m.permissions());
            atomic_write_with_permissions(&self.path, bytes, perms, || Ok(()))
        } else {
            match fs::remove_file(&self.path) {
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
