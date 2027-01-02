//! Unified Lark-grammar multi-file patch parser and atomic executor (`*** Begin Patch` ... `*** End Patch`).
use super::{FileViewTracker, MAX_EDIT_BYTES, file_key, lock_files, sha256_hex};
use crate::agent::tools::{resolve_path, validate_file_target_path};
use crate::agent::undo::FileUndoStack;
use anyhow::{Context, Result, anyhow, bail, ensure};
use std::collections::{BTreeSet, HashMap};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

const BEGIN_PATCH: &str = "*** Begin Patch";
const END_PATCH: &str = "*** End Patch";
const VERIFY_PREFIX: &str = "*** Verify: ";
const APPLY_FILE_PREFIX: &str = "*** Apply Patch File: ";
const ADD_PREFIX: &str = "*** Add File: ";
const DELETE_PREFIX: &str = "*** Delete File: ";
const UPDATE_PREFIX: &str = "*** Update File: ";
const MOVE_PREFIX: &str = "*** Move to: ";
const EOF_MARKER: &str = "*** End of File";
const MAX_PATCH_FILE_TARGETS: usize = 200;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ParsedPatch {
    pub verify: Option<String>,
    pub hunks: Vec<PatchHunk>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum PatchHunk {
    ApplyFile {
        path: String,
    },
    Add {
        path: String,
        content: String,
    },
    Delete {
        path: String,
    },
    Update {
        path: String,
        move_to: Option<String>,
        chunks: Vec<UpdateChunk>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct UpdateChunk {
    pub change_context: Option<String>,
    pub old_lines: Vec<String>,
    pub new_lines: Vec<String>,
    pub is_end_of_file: bool,
}

/// Fast path extractor for parallel wave conflict detection, GapGate evidence, and TUI labels.
pub(crate) fn extract_paths(input: &str) -> Vec<&str> {
    let mut out = Vec::new();
    for raw in input.lines() {
        let line = raw.strip_suffix('\r').unwrap_or(raw).trim();
        let target = line
            .strip_prefix(ADD_PREFIX)
            .or_else(|| line.strip_prefix(UPDATE_PREFIX))
            .or_else(|| line.strip_prefix(DELETE_PREFIX))
            .or_else(|| line.strip_prefix(MOVE_PREFIX));
        if let Some(p) = target.map(str::trim).filter(|s| !s.is_empty()) {
            out.push(p);
        }
    }
    out
}

pub(crate) fn has_apply_file(input: &str) -> bool {
    input.lines().any(|raw| {
        raw.strip_suffix('\r')
            .unwrap_or(raw)
            .trim()
            .starts_with(APPLY_FILE_PREFIX)
    })
}

fn validate_raw_path(path: &str) -> Result<()> {
    ensure!(
        !path.is_empty() && path.trim() == path && !path.chars().any(char::is_control),
        "Invalid patch path: {path:?}"
    );
    Ok(())
}

pub(crate) fn parse_patch(input: &str) -> Result<ParsedPatch> {
    let lines: Vec<&str> = input
        .trim()
        .split('\n')
        .map(|l| l.strip_suffix('\r').unwrap_or(l))
        .collect();
    ensure!(
        lines.first().map(|l| l.trim()) == Some(BEGIN_PATCH),
        "The first line of the patch must be '{BEGIN_PATCH}'"
    );
    ensure!(
        lines.len() >= 2 && lines.last().map(|l| l.trim()) == Some(END_PATCH),
        "The last line of the patch must be '{END_PATCH}'"
    );

    let end = lines.len() - 1;
    let mut idx = 1;
    let mut verify = None;
    if idx < end
        && let Some(cmd) = lines[idx].strip_prefix(VERIFY_PREFIX)
    {
        let cmd = cmd.trim();
        ensure!(!cmd.is_empty(), "Empty '*** Verify:' command");
        verify = Some(cmd.to_owned());
        idx += 1;
    }

    let mut hunks = Vec::new();
    while idx < end {
        let header = lines[idx].trim();
        if header.is_empty() {
            idx += 1;
            continue;
        }
        if let Some(path) = header.strip_prefix(APPLY_FILE_PREFIX) {
            validate_raw_path(path)?;
            ensure!(
                hunks.is_empty(),
                "'*** Apply Patch File:' cannot be combined with inline file hunks"
            );
            idx += 1;
            while idx < end && lines[idx].trim().is_empty() {
                idx += 1;
            }
            ensure!(
                idx == end,
                "'*** Apply Patch File:' cannot be combined with additional hunks (line {})",
                idx + 1
            );
            hunks.push(PatchHunk::ApplyFile {
                path: path.to_owned(),
            });
            break;
        } else if let Some(path) = header.strip_prefix(ADD_PREFIX) {
            validate_raw_path(path)?;
            idx += 1;
            let mut body_lines = Vec::new();
            while idx < end {
                let line = lines[idx];
                if let Some(rest) = line.strip_prefix('+') {
                    body_lines.push(rest);
                    idx += 1;
                } else if is_hunk_header(line.trim()) {
                    break;
                } else {
                    bail!(
                        "Invalid line {} in Add File '{}': expected '+' prefix, got {:?}",
                        idx + 1,
                        path,
                        line
                    );
                }
            }
            let mut content = body_lines.join("\n");
            if !body_lines.is_empty() {
                content.push('\n');
            }
            hunks.push(PatchHunk::Add {
                path: path.to_owned(),
                content,
            });
        } else if let Some(path) = header.strip_prefix(DELETE_PREFIX) {
            validate_raw_path(path)?;
            idx += 1;
            if idx < end && !is_hunk_header(lines[idx].trim()) && !lines[idx].trim().is_empty() {
                bail!(
                    "Unexpected line {} after Delete File '{}': {:?}",
                    idx + 1,
                    path,
                    lines[idx]
                );
            }
            hunks.push(PatchHunk::Delete {
                path: path.to_owned(),
            });
        } else if let Some(path) = header.strip_prefix(UPDATE_PREFIX) {
            validate_raw_path(path)?;
            idx += 1;
            let mut move_to = None;
            if idx < end
                && let Some(dest) = lines[idx].trim().strip_prefix(MOVE_PREFIX)
            {
                validate_raw_path(dest)?;
                move_to = Some(dest.to_owned());
                idx += 1;
            }
            let mut chunks = Vec::new();
            let mut current: Option<UpdateChunk> = None;
            while idx < end {
                let line = lines[idx];
                let trimmed = line.trim();
                if is_hunk_header(trimmed) {
                    break;
                }
                if trimmed == EOF_MARKER {
                    let chunk = current.as_mut().ok_or_else(|| {
                        anyhow!(
                            "Unexpected '{EOF_MARKER}' at line {} in Update File '{path}'",
                            idx + 1
                        )
                    })?;
                    chunk.is_end_of_file = true;
                    idx += 1;
                    continue;
                }
                if line == "@@" || line.starts_with("@@ ") {
                    if let Some(prev) = current.take() {
                        chunks.push(prev);
                    }
                    let ctx = line
                        .strip_prefix("@@ ")
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned);
                    current = Some(UpdateChunk {
                        change_context: ctx,
                        old_lines: Vec::new(),
                        new_lines: Vec::new(),
                        is_end_of_file: false,
                    });
                    idx += 1;
                    continue;
                }
                let chunk = current.get_or_insert_with(|| UpdateChunk {
                    change_context: None,
                    old_lines: Vec::new(),
                    new_lines: Vec::new(),
                    is_end_of_file: false,
                });
                if let Some(rest) = line.strip_prefix(' ') {
                    chunk.old_lines.push(rest.to_owned());
                    chunk.new_lines.push(rest.to_owned());
                } else if let Some(rest) = line.strip_prefix('-') {
                    chunk.old_lines.push(rest.to_owned());
                } else if let Some(rest) = line.strip_prefix('+') {
                    chunk.new_lines.push(rest.to_owned());
                } else if line.is_empty() {
                    // Bare empty line inside a hunk counts as an unchanged empty context line.
                    chunk.old_lines.push(String::new());
                    chunk.new_lines.push(String::new());
                } else {
                    bail!(
                        "Invalid patch line {} in Update File '{}': expected ' ', '-', '+', or '@@', got {:?}",
                        idx + 1,
                        path,
                        line
                    );
                }
                idx += 1;
            }
            if let Some(last) = current.take() {
                chunks.push(last);
            }
            ensure!(
                move_to.is_some() || !chunks.is_empty(),
                "Update File '{path}' has no changes and no Move to target"
            );
            hunks.push(PatchHunk::Update {
                path: path.to_owned(),
                move_to,
                chunks,
            });
        } else {
            bail!(
                "Invalid hunk header at line {}: {:?}. Expected '*** Apply Patch File:', '*** Add File:', '*** Update File:', or '*** Delete File:'",
                idx + 1,
                header
            );
        }
    }

    ensure!(!hunks.is_empty(), "Patch contains no file operations");
    Ok(ParsedPatch { verify, hunks })
}

fn is_hunk_header(trimmed: &str) -> bool {
    trimmed.starts_with(APPLY_FILE_PREFIX)
        || trimmed.starts_with(ADD_PREFIX)
        || trimmed.starts_with(DELETE_PREFIX)
        || trimmed.starts_with(UPDATE_PREFIX)
        || trimmed == END_PATCH
}

fn normalize_unicode_punct(s: &str) -> String {
    s.trim()
        .chars()
        .map(|c| match c {
            '\u{2018}' | '\u{2019}' | '\u{201A}' | '\u{201B}' => '\'',
            '\u{201C}' | '\u{201D}' | '\u{201E}' | '\u{201F}' => '"',
            '\u{2010}' | '\u{2011}' | '\u{2012}' | '\u{2013}' | '\u{2014}' | '\u{2015}'
            | '\u{2212}' => '-',
            '\u{00A0}' | '\u{2002}'..='\u{200A}' | '\u{202F}' | '\u{205F}' | '\u{3000}' => ' ',
            other => other,
        })
        .collect()
}

/// 4-tier sequence matcher modeled after Codex CLI / OpenCode `apply_patch`.
fn seek_sequence(lines: &[String], pattern: &[String], start: usize, eof: bool) -> Option<usize> {
    if pattern.is_empty() {
        return Some(start.min(lines.len()));
    }
    if pattern.len() > lines.len() {
        return None;
    }
    let max_start = lines.len() - pattern.len();
    let search_start = if eof && lines.len() >= pattern.len() {
        max_start
    } else {
        start.min(max_start)
    };

    let try_range = |from: usize, to: usize, pred: fn(&str, &str) -> bool| -> Option<usize> {
        (from..=to).find(|&i| {
            pattern
                .iter()
                .enumerate()
                .all(|(j, p)| pred(&lines[i + j], p))
        })
    };

    let tiers: [fn(&str, &str) -> bool; 4] = [
        |a, b| a == b,
        |a, b| a.trim_end() == b.trim_end(),
        |a, b| a.trim() == b.trim(),
        |a, b| normalize_unicode_punct(a) == normalize_unicode_punct(b),
    ];

    for pred in tiers {
        if let Some(pos) = try_range(search_start, max_start, pred) {
            return Some(pos);
        }
        // Fallback: if cursor advanced past an out-of-order hunk, scan from 0..search_start.
        if search_start > 0
            && let Some(pos) = try_range(0, search_start - 1, pred)
        {
            return Some(pos);
        }
    }
    None
}

fn apply_chunks_to_text(path: &str, original: &str, chunks: &[UpdateChunk]) -> Result<String> {
    let had_trailing_nl = original.ends_with('\n');
    let mut lines: Vec<String> = if original.is_empty() {
        Vec::new()
    } else {
        original
            .strip_suffix('\n')
            .unwrap_or(original)
            .split('\n')
            .map(str::to_owned)
            .collect()
    };

    let mut cursor = 0usize;
    let mut replacements: Vec<(usize, usize, Vec<String>)> = Vec::new();

    for (ci, chunk) in chunks.iter().enumerate() {
        if let Some(ctx) = &chunk.change_context {
            let ctx_pat = [ctx.clone()];
            if let Some(pos) = seek_sequence(&lines, &ctx_pat, cursor, false) {
                cursor = pos + 1;
            } else {
                bail!(
                    "Failed to locate context '@@ {ctx}' in '{path}' (hunk {})",
                    ci + 1
                );
            }
        }

        if chunk.old_lines.is_empty() {
            // Pure insertion at end of file (or at cursor).
            let insert_at = if chunk.is_end_of_file || chunk.change_context.is_none() {
                lines.len()
            } else {
                cursor
            };
            replacements.push((insert_at, 0, chunk.new_lines.clone()));
            continue;
        }

        let mut pat = chunk.old_lines.as_slice();
        let mut new_slice = chunk.new_lines.as_slice();
        let mut found = seek_sequence(&lines, pat, cursor, chunk.is_end_of_file);
        // Handle trailing empty line artifact when patch omits final newline line.
        if found.is_none() && pat.last().is_some_and(|l| l.is_empty()) {
            pat = &pat[..pat.len() - 1];
            if new_slice.last().is_some_and(|l| l.is_empty()) {
                new_slice = &new_slice[..new_slice.len() - 1];
            }
            found = seek_sequence(&lines, pat, cursor, chunk.is_end_of_file);
        }

        let Some(pos) = found else {
            let preview = chunk
                .old_lines
                .iter()
                .take(4)
                .map(|l| format!("  {l}"))
                .collect::<Vec<_>>()
                .join("\n");
            bail!(
                "Failed to match hunk {} in '{path}'. Expected lines:\n{preview}",
                ci + 1
            );
        };

        replacements.push((pos, pat.len(), new_slice.to_vec()));
        cursor = pos + pat.len();
    }

    // Apply in reverse index order so earlier splices don't shift later indices.
    replacements.sort_by_key(|(pos, _, _)| *pos);
    for pair in replacements.windows(2) {
        let (p0, l0, _) = &pair[0];
        let (p1, _, _) = &pair[1];
        ensure!(
            p0 + l0 <= *p1,
            "Overlapping hunks in '{path}' at lines {}..{} and {}",
            p0 + 1,
            p0 + l0,
            p1 + 1
        );
    }
    for (pos, old_len, new_lines) in replacements.into_iter().rev() {
        lines.splice(pos..pos + old_len, new_lines);
    }

    let mut out = lines.join("\n");
    if !out.is_empty() && (had_trailing_nl || !chunks.is_empty()) {
        out.push('\n');
    }
    Ok(out)
}

#[derive(Debug)]
struct StagedFile {
    raw_display: String,
    path: PathBuf,
    existed_on_disk: bool,
    disk_base_hash: Option<String>,
    /// `Some(bytes)` to write, `None` to delete.
    final_bytes: Option<Vec<u8>>,
    summary: String,
}

fn compact_patch_diff(old: &str, new: &str) -> String {
    let old_lines: Vec<&str> = old.lines().collect();
    let new_lines: Vec<&str> = new.lines().collect();
    let mut prefix = 0;
    while prefix < old_lines.len()
        && prefix < new_lines.len()
        && old_lines[prefix] == new_lines[prefix]
    {
        prefix += 1;
    }
    let mut suffix = 0;
    while suffix < old_lines.len() - prefix
        && suffix < new_lines.len() - prefix
        && old_lines[old_lines.len() - 1 - suffix] == new_lines[new_lines.len() - 1 - suffix]
    {
        suffix += 1;
    }
    let removed = &old_lines[prefix..old_lines.len() - suffix];
    let added = &new_lines[prefix..new_lines.len() - suffix];
    let mut out = format!(
        "Applied patch (lines {}..{}, +{} -{}).\n",
        prefix + 1,
        (prefix + added.len()).max(prefix + 1),
        added.len(),
        removed.len()
    );
    let max_lines = 40;
    let mut shown = 0;
    for l in removed {
        if shown >= max_lines {
            out.push_str("… (diff truncated)\n");
            break;
        }
        out.push('-');
        out.push_str(l);
        out.push('\n');
        shown += 1;
    }
    for l in added {
        if shown >= max_lines {
            if !out.ends_with("… (diff truncated)\n") {
                out.push_str("… (diff truncated)\n");
            }
            break;
        }
        out.push('+');
        out.push_str(l);
        out.push('\n');
        shown += 1;
    }
    out.trim_end_matches('\n').to_owned()
}

pub(crate) fn apply_patch(
    patch_text: &str,
    cwd: &Path,
    views: &Arc<Mutex<FileViewTracker>>,
    undo: &Arc<Mutex<FileUndoStack>>,
) -> Result<String> {
    let parsed = parse_patch(patch_text)?;
    if let [PatchHunk::ApplyFile { path }] = parsed.hunks.as_slice() {
        return apply_patch_file(path, cwd, views, undo);
    }
    apply_parsed_hunks(&parsed.hunks, cwd, views, undo, false)
}

fn apply_patch_file(
    raw_manifest: &str,
    cwd: &Path,
    views: &Arc<Mutex<FileViewTracker>>,
    undo: &Arc<Mutex<FileUndoStack>>,
) -> Result<String> {
    let text = super::generated::load(cwd, raw_manifest)?;
    let trimmed = text.trim_start_matches('\u{feff}').trim();
    if trimmed.starts_with(BEGIN_PATCH) {
        let inner =
            parse_patch(trimmed).with_context(|| format!("Parsing patch file '{raw_manifest}'"))?;
        ensure!(
            inner.verify.is_none(),
            "Put '*** Verify:' on the outer edit call, not inside patch file '{raw_manifest}'"
        );
        ensure!(
            !inner
                .hunks
                .iter()
                .any(|h| matches!(h, PatchHunk::ApplyFile { .. })),
            "Nested '*** Apply Patch File:' is not allowed in '{raw_manifest}'"
        );
        ensure!(
            inner.hunks.len() <= MAX_PATCH_FILE_TARGETS,
            "Patch file '{raw_manifest}' has {} file hunks (max {MAX_PATCH_FILE_TARGETS}); split into smaller patch files",
            inner.hunks.len()
        );
        return apply_parsed_hunks(&inner.hunks, cwd, views, undo, true);
    }
    if trimmed.starts_with('[') {
        return apply_json_manifest(raw_manifest, trimmed, cwd, views, undo);
    }
    bail!(
        "Patch file '{raw_manifest}' must contain a '*** Begin Patch ... *** End Patch' patch or a JSON array of {{path, before, after}} entries"
    );
}

fn apply_json_manifest(
    raw_manifest: &str,
    trimmed: &str,
    cwd: &Path,
    views: &Arc<Mutex<FileViewTracker>>,
    undo: &Arc<Mutex<FileUndoStack>>,
) -> Result<String> {
    let entries: Vec<super::generated::Entry> =
        serde_json::from_str(trimmed).with_context(|| {
            format!("Expected JSON array of {{path,before,after}} in '{raw_manifest}'")
        })?;
    ensure!(
        (1..=MAX_PATCH_FILE_TARGETS).contains(&entries.len()),
        "Patch file '{raw_manifest}' must contain 1..={MAX_PATCH_FILE_TARGETS} entries"
    );
    enum ManifestItem {
        Create {
            raw_path: String,
            path: PathBuf,
            content: String,
        },
        Edit {
            raw_path: String,
            path: PathBuf,
            plan: super::EditPlan,
        },
    }
    let mut seen = std::collections::HashSet::new();
    let mut all_paths = BTreeSet::new();
    let mut staged = Vec::with_capacity(entries.len());
    for entry in &entries {
        validate_file_target_path(&entry.path, "edit")?;
        let resolved = resolve_path(cwd, &entry.path);
        crate::agent::sandbox::check(&resolved)?;
        if entry.before.is_none() {
            super::generated::check_target_or_new(cwd, &entry.path, &resolved)?;
        } else {
            super::generated::check_target(cwd, &entry.path, &resolved)?;
        }
        ensure!(
            seen.insert(file_key(&resolved)),
            "Duplicate path '{}' in patch file '{raw_manifest}'",
            entry.path
        );
        all_paths.insert(resolved.clone());
        if entry.before.is_none() {
            let content = super::generated::plan_create(&resolved, &entry.after)?;
            staged.push(ManifestItem::Create {
                raw_path: entry.path.clone(),
                path: resolved,
                content,
            });
        } else {
            let view = views
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .snapshot(&resolved);
            let plan = super::generated::plan(&resolved, entry, view)?;
            staged.push(ManifestItem::Edit {
                raw_path: entry.path.clone(),
                path: resolved,
                plan,
            });
        }
    }
    if staged.iter().all(|item| {
        matches!(
            item,
            ManifestItem::Edit {
                plan: super::EditPlan::Unchanged { .. },
                ..
            }
        )
    }) {
        bail!("All entries in '{raw_manifest}' are no-ops; nothing written.");
    }
    let undo_handle = undo.lock().unwrap_or_else(|e| e.into_inner()).clone();
    let locks = lock_files(all_paths.iter().map(PathBuf::as_path))?;
    // Re-check hashes and absence of newly created targets under held locks before publishing.
    for item in &staged {
        match item {
            ManifestItem::Create { path, .. } => {
                ensure!(
                    matches!(fs::symlink_metadata(path), Err(e) if e.kind() == std::io::ErrorKind::NotFound),
                    "File appeared while preparing patch file: {}",
                    path.display()
                );
            }
            ManifestItem::Edit { path, plan, .. } => {
                let base = match plan {
                    super::EditPlan::Changed(p) => &p.base,
                    super::EditPlan::Unchanged { base } => base,
                };
                ensure!(
                    fs::symlink_metadata(path)?.is_file()
                        && fs::metadata(path)?.len() <= MAX_EDIT_BYTES
                        && sha256_hex(&fs::read(path)?) == *base,
                    "File changed while preparing patch file: {}",
                    path.display()
                );
            }
        }
    }
    let mut reports = Vec::with_capacity(staged.len());
    let mut applied_targets = Vec::new();
    for item in staged {
        match item {
            ManifestItem::Create {
                raw_path,
                path,
                content,
            } => {
                let file = super::WriteGuard::for_path(&locks, &path)?;
                let warn = undo_handle.write_and_record_locked(
                    &path,
                    content.as_bytes(),
                    None,
                    "create",
                    file,
                )?;
                {
                    let mut guard = views.lock().unwrap_or_else(|e| e.into_inner());
                    guard.record_created(&path, content.as_bytes());
                }
                applied_targets.push(serde_json::json!({ "path": raw_path }));
                let mut report = format!(
                    "=== {raw_path} ===\nWrote {raw_path} ({} bytes, {} lines).",
                    content.len(),
                    content.lines().count()
                );
                if let Some(note) = warn {
                    report.push_str(&format!("\n[note: {note}]"));
                }
                reports.push(report);
            }
            ManifestItem::Edit {
                raw_path,
                plan: super::EditPlan::Unchanged { .. },
                ..
            } => {
                reports.push(format!("=== {raw_path} ===\nUnchanged (no-op skipped)."));
            }
            ManifestItem::Edit {
                raw_path,
                path,
                plan: super::EditPlan::Changed(prepared),
            } => {
                let file = super::WriteGuard::for_path(&locks, &path)?;
                let warn = undo_handle.write_and_record_locked(
                    &path,
                    prepared.content.as_bytes(),
                    Some(&prepared.base),
                    "edit",
                    file,
                )?;
                {
                    let mut guard = views.lock().unwrap_or_else(|e| e.into_inner());
                    prepared.record_view(&path, &mut guard);
                }
                applied_targets.push(serde_json::json!({ "path": raw_path }));
                let mut report = format!("=== {raw_path} ===\n{}", prepared.diff);
                if let Some(note) = warn {
                    report.push_str(&format!("\n[note: {note}]"));
                }
                reports.push(report);
            }
        }
    }
    drop(locks);
    Ok(format!(
        "{}{}\n{}",
        super::generated::TARGETS,
        serde_json::Value::Array(applied_targets),
        reports.join("\n\n")
    ))
}

fn apply_parsed_hunks(
    hunks: &[PatchHunk],
    cwd: &Path,
    views: &Arc<Mutex<FileViewTracker>>,
    undo: &Arc<Mutex<FileUndoStack>>,
    from_patch_file: bool,
) -> Result<String> {
    // Validate and resolve every path before locking or reading.
    let mut all_paths = BTreeSet::new();
    for hunk in hunks {
        match hunk {
            PatchHunk::ApplyFile { .. } => {
                bail!("Unexpected nested '*** Apply Patch File:' hunk");
            }
            PatchHunk::Add { path, .. } | PatchHunk::Delete { path } => {
                validate_file_target_path(path, "edit")?;
                let resolved = resolve_path(cwd, path);
                crate::agent::sandbox::check(&resolved)?;
                if from_patch_file {
                    super::generated::check_target_or_new(cwd, path, &resolved)?;
                }
                all_paths.insert(resolved);
            }
            PatchHunk::Update { path, move_to, .. } => {
                validate_file_target_path(path, "edit")?;
                let resolved = resolve_path(cwd, path);
                crate::agent::sandbox::check(&resolved)?;
                if from_patch_file {
                    super::generated::check_target(cwd, path, &resolved)?;
                }
                all_paths.insert(resolved);
                if let Some(dest) = move_to {
                    validate_file_target_path(dest, "edit")?;
                    let resolved_dest = resolve_path(cwd, dest);
                    crate::agent::sandbox::check(&resolved_dest)?;
                    if from_patch_file {
                        super::generated::check_target_or_new(cwd, dest, &resolved_dest)?;
                    }
                    all_paths.insert(resolved_dest);
                }
            }
        }
    }

    let undo_handle = undo.lock().unwrap_or_else(|e| e.into_inner()).clone();
    let locks = lock_files(all_paths.iter().map(PathBuf::as_path))?;

    // Phase 1: Stage and validate all hunks in memory (all-or-nothing preflight).
    let mut staged: HashMap<PathBuf, StagedFile> = HashMap::new();
    let mut order: Vec<PathBuf> = Vec::new();

    let load_current = |path: &Path,
                        staged: &HashMap<PathBuf, StagedFile>|
     -> Result<(Option<Vec<u8>>, bool, Option<String>)> {
        let key = file_key(path);
        if let Some(entry) = staged.get(&key) {
            return Ok((
                entry.final_bytes.clone(),
                entry.existed_on_disk,
                entry.disk_base_hash.clone(),
            ));
        }
        match fs::symlink_metadata(path) {
            Ok(meta) => {
                ensure!(
                    !meta.file_type().is_symlink() && meta.is_file(),
                    "Refusing to patch symlink or non-regular file: {}",
                    path.display()
                );
                ensure!(
                    meta.len() <= MAX_EDIT_BYTES,
                    "File exceeds edit size limit: {}",
                    path.display()
                );
                let bytes =
                    fs::read(path).with_context(|| format!("Cannot read {}", path.display()))?;
                let hash = sha256_hex(&bytes);
                Ok((Some(bytes), true, Some(hash)))
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok((None, false, None)),
            Err(err) => Err(err).with_context(|| format!("Cannot inspect {}", path.display())),
        }
    };

    for hunk in hunks {
        match hunk {
            PatchHunk::ApplyFile { .. } => {
                bail!("Unexpected nested '*** Apply Patch File:' hunk");
            }
            PatchHunk::Add { path: raw, content } => {
                ensure!(
                    !content.contains('\0') && content.len() as u64 <= MAX_EDIT_BYTES,
                    "Content for '{raw}' contains NUL bytes or exceeds size limit"
                );
                let resolved = resolve_path(cwd, raw);
                let key = file_key(&resolved);
                let (existing, existed_on_disk, disk_base_hash) = load_current(&resolved, &staged)?;
                if existing.is_some() {
                    let view = views
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .snapshot(&resolved);
                    if let (Some(v), Some(disk_hash)) = (view.as_ref(), disk_base_hash.as_deref())
                        && v.hash != disk_hash
                    {
                        bail!("'{raw}' changed since last read. Read it again before overwriting.");
                    }
                }
                let summary = if existing.is_some() {
                    format!(
                        "Replaced {raw} ({} bytes, {} lines).",
                        content.len(),
                        content.lines().count()
                    )
                } else {
                    format!(
                        "Wrote {raw} ({} bytes, {} lines).",
                        content.len(),
                        content.lines().count()
                    )
                };
                if !staged.contains_key(&key) {
                    order.push(key.clone());
                }
                staged.insert(
                    key,
                    StagedFile {
                        raw_display: raw.clone(),
                        path: resolved,
                        existed_on_disk,
                        disk_base_hash,
                        final_bytes: Some(content.as_bytes().to_vec()),
                        summary,
                    },
                );
            }
            PatchHunk::Delete { path: raw } => {
                let resolved = resolve_path(cwd, raw);
                let key = file_key(&resolved);
                let (existing, existed_on_disk, disk_base_hash) = load_current(&resolved, &staged)?;
                ensure!(existing.is_some(), "Cannot delete '{raw}': file not found");
                if !staged.contains_key(&key) {
                    order.push(key.clone());
                }
                staged.insert(
                    key,
                    StagedFile {
                        raw_display: raw.clone(),
                        path: resolved,
                        existed_on_disk,
                        disk_base_hash,
                        final_bytes: None,
                        summary: format!("Deleted {raw}."),
                    },
                );
            }
            PatchHunk::Update {
                path: raw,
                move_to,
                chunks,
            } => {
                let resolved = resolve_path(cwd, raw);
                let key = file_key(&resolved);
                let (existing, existed_on_disk, disk_base_hash) = load_current(&resolved, &staged)?;
                let old_bytes =
                    existing.ok_or_else(|| anyhow!("Cannot update '{raw}': file not found"))?;
                ensure!(
                    !old_bytes.contains(&0),
                    "Refusing to patch binary file: '{raw}'"
                );
                if let Some(disk_hash) = disk_base_hash.as_deref() {
                    let view = views
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .snapshot(&resolved);
                    if let Some(v) = view.as_ref()
                        && v.hash != disk_hash
                    {
                        bail!("'{raw}' changed since last read. Read it again before patching.");
                    }
                }
                let old_str = std::str::from_utf8(&old_bytes)
                    .with_context(|| format!("'{raw}' is not valid UTF-8"))?;
                let had_bom = old_str.starts_with('\u{feff}');
                let body = old_str.strip_prefix('\u{feff}').unwrap_or(old_str);
                let is_crlf = body.contains("\r\n") && !body.replace("\r\n", "").contains('\n');
                let normalized = if is_crlf {
                    body.replace("\r\n", "\n")
                } else {
                    body.to_owned()
                };

                let updated_norm = if chunks.is_empty() {
                    normalized.clone()
                } else {
                    apply_chunks_to_text(raw, &normalized, chunks)?
                };
                if move_to.is_none() && updated_norm == normalized {
                    bail!("Patch for '{raw}' produced no changes.");
                }

                let mut final_text = if is_crlf {
                    updated_norm.replace('\n', "\r\n")
                } else {
                    updated_norm.clone()
                };
                if had_bom {
                    final_text.insert(0, '\u{feff}');
                }
                ensure!(
                    final_text.len() as u64 <= MAX_EDIT_BYTES,
                    "Patched '{raw}' exceeds edit size limit"
                );
                let diff = if updated_norm == normalized {
                    format!("Moved {raw}.")
                } else {
                    compact_patch_diff(&normalized, &updated_norm)
                };

                if let Some(dest_raw) = move_to {
                    let dest_resolved = resolve_path(cwd, dest_raw);
                    let dest_key = file_key(&dest_resolved);
                    let (dest_existing, dest_existed_on_disk, dest_disk_hash) =
                        load_current(&dest_resolved, &staged)?;
                    ensure!(
                        dest_key == key || dest_existing.is_none(),
                        "Cannot move '{raw}' to '{dest_raw}': destination already exists"
                    );
                    if dest_key != key {
                        if !staged.contains_key(&key) {
                            order.push(key.clone());
                        }
                        staged.insert(
                            key,
                            StagedFile {
                                raw_display: raw.clone(),
                                path: resolved,
                                existed_on_disk,
                                disk_base_hash,
                                final_bytes: None,
                                summary: format!("Moved {raw} -> {dest_raw}."),
                            },
                        );
                        if !staged.contains_key(&dest_key) {
                            order.push(dest_key.clone());
                        }
                        staged.insert(
                            dest_key,
                            StagedFile {
                                raw_display: dest_raw.clone(),
                                path: dest_resolved,
                                existed_on_disk: dest_existed_on_disk,
                                disk_base_hash: dest_disk_hash,
                                final_bytes: Some(final_text.into_bytes()),
                                summary: diff,
                            },
                        );
                    }
                } else {
                    if !staged.contains_key(&key) {
                        order.push(key.clone());
                    }
                    staged.insert(
                        key,
                        StagedFile {
                            raw_display: raw.clone(),
                            path: resolved,
                            existed_on_disk,
                            disk_base_hash,
                            final_bytes: Some(final_text.into_bytes()),
                            summary: diff,
                        },
                    );
                }
            }
        }
    }

    // Phase 2: Commit staged changes under held locks.
    let mut reports = Vec::new();
    let mut applied_targets = Vec::new();
    let multi = order.len() > 1 || from_patch_file;

    for key in &order {
        let entry = &staged[key];
        let file = super::WriteGuard::for_path(&locks, &entry.path)?;
        match &entry.final_bytes {
            Some(bytes) => {
                let tool = if entry.existed_on_disk {
                    "edit"
                } else {
                    "create"
                };
                let warning = undo_handle.write_and_record_locked(
                    &entry.path,
                    bytes,
                    entry.disk_base_hash.as_deref(),
                    tool,
                    file,
                )?;
                let mut guard = views.lock().unwrap_or_else(|e| e.into_inner());
                if entry.existed_on_disk {
                    guard.record_post_verify(&entry.path, bytes);
                } else {
                    guard.record_created(&entry.path, bytes);
                }
                applied_targets.push(serde_json::json!({ "path": entry.raw_display }));
                let mut section = if multi {
                    format!("=== {} ===\n{}", entry.raw_display, entry.summary)
                } else {
                    entry.summary.clone()
                };
                if let Some(note) = warning {
                    section.push_str(&format!("\n[note: {note}]"));
                }
                reports.push(section);
            }
            None => {
                if entry.existed_on_disk {
                    let warning = undo_handle.delete_and_record_locked(
                        &entry.path,
                        entry.disk_base_hash.as_deref(),
                        "delete",
                        file,
                    )?;
                    views
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .invalidate(&entry.path);
                    applied_targets.push(serde_json::json!({ "path": entry.raw_display }));
                    let mut section = if multi {
                        format!("=== {} ===\n{}", entry.raw_display, entry.summary)
                    } else {
                        entry.summary.clone()
                    };
                    if let Some(note) = warning {
                        section.push_str(&format!("\n[note: {note}]"));
                    }
                    reports.push(section);
                }
            }
        }
    }

    drop(locks);
    let body = reports.join("\n\n");
    if from_patch_file {
        Ok(format!(
            "{}{}\n{}",
            super::generated::TARGETS,
            serde_json::Value::Array(applied_targets),
            body
        ))
    } else {
        Ok(body)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_multi_file_patch_with_optional_verify() {
        let raw = "\
*** Begin Patch
*** Verify: cargo test
*** Add File: src/new.rs
+pub fn hi() -> &'static str {
+    \"hi\"
+}
*** Update File: src/lib.rs
@@ fn main()
-    old();
+    new();
*** Delete File: src/old.rs
*** End Patch
";
        let parsed = parse_patch(raw).unwrap();
        assert_eq!(parsed.verify.as_deref(), Some("cargo test"));
        assert_eq!(parsed.hunks.len(), 3);
        assert_eq!(
            extract_paths(raw),
            vec!["src/new.rs", "src/lib.rs", "src/old.rs"]
        );
    }

    #[test]
    fn applies_add_update_move_delete_and_undo() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("a.txt"), "one\ntwo\nthree\n").unwrap();
        fs::write(dir.path().join("gone.txt"), "bye\n").unwrap();
        let views = Arc::new(Mutex::new(FileViewTracker::default()));
        let undo = Arc::new(Mutex::new(FileUndoStack::default()));

        let patch = "\
*** Begin Patch
*** Add File: created.txt
+hello
+world
*** Update File: a.txt
*** Move to: b.txt
@@
 one
-two
+TWO
 three
*** Delete File: gone.txt
*** End Patch
";
        let out = apply_patch(patch, dir.path(), &views, &undo).unwrap();
        assert!(out.contains("created.txt"));
        assert_eq!(
            fs::read_to_string(dir.path().join("created.txt")).unwrap(),
            "hello\nworld\n"
        );
        assert!(!dir.path().join("a.txt").exists());
        assert_eq!(
            fs::read_to_string(dir.path().join("b.txt")).unwrap(),
            "one\nTWO\nthree\n"
        );
        assert!(!dir.path().join("gone.txt").exists());

        // Undo deleted file restores it cleanly.
        let mut stack = undo.lock().unwrap();
        stack
            .undo(Some(&dir.path().join("gone.txt")), 1, false)
            .unwrap();
        assert_eq!(
            fs::read_to_string(dir.path().join("gone.txt")).unwrap(),
            "bye\n"
        );
    }

    #[test]
    fn failed_hunk_leaves_all_files_untouched() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("existing.txt"), "alpha\nbeta\n").unwrap();
        let views = Arc::new(Mutex::new(FileViewTracker::default()));
        let undo = Arc::new(Mutex::new(FileUndoStack::default()));

        let patch = "\
*** Begin Patch
*** Add File: should_not_exist.txt
+nope
*** Update File: existing.txt
@@
-missing_line
+replacement
*** End Patch
";
        assert!(apply_patch(patch, dir.path(), &views, &undo).is_err());
        assert!(!dir.path().join("should_not_exist.txt").exists());
        assert_eq!(
            fs::read_to_string(dir.path().join("existing.txt")).unwrap(),
            "alpha\nbeta\n"
        );
    }

    #[test]
    fn apply_patch_file_supports_lark_patch_and_json_manifest() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("crlf.py"), "x = 1\r\ny = 2\r\n").unwrap();
        fs::write(dir.path().join("plain.py"), "a = 10\n").unwrap();
        let patch_body = "\
*** Begin Patch
*** Update File: crlf.py
@@
-x = 1
+x = 42
 y = 2
*** Add File: reports/audit.json
+{\"ok\": true}
*** End Patch
";
        fs::write(dir.path().join("gen.patch"), patch_body).unwrap();

        let views = Arc::new(Mutex::new(FileViewTracker::default()));
        let undo = Arc::new(Mutex::new(FileUndoStack::default()));

        let wrapper = "*** Begin Patch\n*** Apply Patch File: gen.patch\n*** End Patch\n";
        let out = apply_patch(wrapper, dir.path(), &views, &undo).unwrap();
        assert!(out.starts_with(super::super::generated::TARGETS), "{out}");
        assert_eq!(
            fs::read(dir.path().join("crlf.py")).unwrap(),
            b"x = 42\r\ny = 2\r\n"
        );
        assert_eq!(
            fs::read_to_string(dir.path().join("reports/audit.json")).unwrap(),
            "{\"ok\": true}\n"
        );

        let mut args = serde_json::json!({ "patch": wrapper });
        super::super::generated::recover_targets(&mut args, &out);
        let paths = crate::gap::evidence::write_edit_paths(&args);
        assert_eq!(paths, vec!["crlf.py", "reports/audit.json"]);

        // JSON manifest support via the same directive (both updates and before:null creates).
        let manifest = serde_json::json!([
            {
                "path": "plain.py",
                "before": "a = 10\n",
                "after": "a = 99\n"
            },
            {
                "path": "nested/created.json",
                "before": null,
                "after": "{\"created\": true}\n"
            }
        ])
        .to_string();
        fs::write(dir.path().join("gen.json"), manifest).unwrap();
        let out_json = apply_patch(
            "*** Begin Patch\n*** Apply Patch File: gen.json\n*** End Patch\n",
            dir.path(),
            &views,
            &undo,
        )
        .unwrap();
        assert!(out_json.starts_with(super::super::generated::TARGETS));
        assert_eq!(
            fs::read_to_string(dir.path().join("plain.py")).unwrap(),
            "a = 99\n"
        );
        assert_eq!(
            fs::read_to_string(dir.path().join("nested/created.json")).unwrap(),
            "{\"created\": true}\n"
        );

        // Reject nested Apply Patch File and parent-escape targets.
        fs::write(dir.path().join("nested.patch"), wrapper).unwrap();
        assert!(
            apply_patch(
                "*** Begin Patch\n*** Apply Patch File: nested.patch\n*** End Patch\n",
                dir.path(),
                &views,
                &undo,
            )
            .is_err()
        );
        fs::write(
            dir.path().join("escape.patch"),
            "*** Begin Patch\n*** Add File: ../escape.txt\n+bad\n*** End Patch\n",
        )
        .unwrap();
        assert!(
            apply_patch(
                "*** Begin Patch\n*** Apply Patch File: escape.patch\n*** End Patch\n",
                dir.path(),
                &views,
                &undo,
            )
            .is_err()
        );
    }
}
