//! Locally generated changes. Implicit selection is confined to the workspace.
use super::{EditPlan, FileView, MAX_EDIT_BYTES, PreparedEdit, sha256_hex};
use anyhow::{Context, Result, ensure};
use serde::Deserialize;
use std::{fs, io::Read, path::Path};

pub(crate) fn load(cwd: &Path, raw: &str) -> Result<String> {
    ensure!(!raw.trim().is_empty(), "Missing generated file path");
    let path = crate::agent::tools::resolve_path(cwd, raw);
    read_text(&path)
}

fn read_text(path: &Path) -> Result<String> {
    crate::agent::sandbox::check(path)?;
    let meta = fs::symlink_metadata(path).with_context(|| format!("Reading {}", path.display()))?;
    ensure!(
        meta.is_file() && meta.len() <= MAX_EDIT_BYTES,
        "Expected a regular generated file up to 64 MiB"
    );
    let mut text = String::new();
    fs::File::open(path)?
        .take(MAX_EDIT_BYTES + 1)
        .read_to_string(&mut text)?;
    ensure!(
        text.len() as u64 <= MAX_EDIT_BYTES && !text.contains('\0'),
        "Invalid generated file size or NUL"
    );
    Ok(text)
}

// An array avoids ambiguous duplicate JSON object keys.
// `before: null` (or omitted) creates a new file inside the workspace.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Entry {
    pub path: String,
    #[serde(default)]
    pub before: Option<String>,
    pub after: String,
}

pub(crate) fn plan_create(path: &Path, after: &str) -> Result<String> {
    ensure!(
        !after.contains('\0') && after.len() as u64 <= MAX_EDIT_BYTES,
        "Generated content for {} contains NUL or exceeds edit size limit",
        path.display()
    );
    match fs::symlink_metadata(path) {
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(after.to_owned()),
        Err(err) => Err(err).with_context(|| format!("Inspecting {}", path.display())),
        Ok(_) => anyhow::bail!(
            "{} already exists; provide 'before' text to update an existing file",
            path.display()
        ),
    }
}

pub(crate) fn plan(path: &Path, change: &Entry, view: Option<FileView>) -> Result<EditPlan> {
    let before = change.before.as_deref().ok_or_else(|| {
        anyhow::anyhow!("Missing 'before' text for existing file {}", path.display())
    })?;
    let old = read_text(path)?;
    let base = sha256_hex(old.as_bytes());
    ensure!(
        view.as_ref().is_none_or(|v| v.hash == base),
        "Stale view of {}. Read again before applying",
        path.display()
    );
    let body = old.strip_prefix('\u{feff}').unwrap_or(&old);
    let normalized = body.replace("\r\n", "\n");
    let normalize = |s: &str| {
        s.strip_prefix('\u{feff}')
            .unwrap_or(s)
            .replace("\r\n", "\n")
    };
    ensure!(
        normalized == normalize(before),
        "Generated base mismatch for {}",
        path.display()
    );
    ensure!(
        !body.contains("\r\n") || !body.replace("\r\n", "").contains('\n'),
        "Mixed line endings in {}. Use explicit edits",
        path.display()
    );
    let new = normalize(&change.after);
    ensure!(
        !new.trim().is_empty() && !new.contains('\0'),
        "Use explicit edits to clear files. NUL is forbidden"
    );
    if normalized == new {
        return Ok(EditPlan::Unchanged { base });
    }
    let mut content = if body.contains("\r\n") {
        new.replace('\n', "\r\n")
    } else {
        new.clone()
    };
    if old.starts_with('\u{feff}') {
        content.insert(0, '\u{feff}');
    }
    ensure!(
        content.len() as u64 <= MAX_EDIT_BYTES,
        "Generated result exceeds edit size limit"
    );
    let mut diff = format!("Applied 1 edit(s) to {}:\n", path.display());
    let prefix = normalized
        .split_inclusive('\n')
        .zip(new.split_inclusive('\n'))
        .take_while(|(a, b)| a == b)
        .count();
    let skip = normalized
        .split_inclusive('\n')
        .take(prefix)
        .map(str::len)
        .sum::<usize>();
    let a = &normalized[skip..];
    let b = &new[skip..];
    let suffix = a
        .split_inclusive('\n')
        .rev()
        .zip(b.split_inclusive('\n').rev())
        .take_while(|(x, y)| x == y)
        .map(|(x, _)| x.len())
        .sum::<usize>();
    let a = &a[..a.len() - suffix];
    let b = &b[..b.len() - suffix];
    let start = prefix + 1;
    diff.push_str(&format!(
        "@@ -{start},{} +{start},{} @@\n",
        a.lines().count(),
        b.lines().count()
    ));
    for (sign, lines) in [('-', a), ('+', b)] {
        for (i, line) in lines.split_inclusive('\n').enumerate() {
            diff.push_str(&format!("{sign}{:>4} | {line}", start + i));
            if !line.ends_with('\n') {
                diff.push_str("\n\\ No newline at end of file\n");
            }
        }
    }
    Ok(EditPlan::Changed(PreparedEdit {
        diff,
        content,
        base,
        covered: vec![],
        known_ranges: 0,
        read_full: false,
        created_in_session: view.is_some_and(|v| v.created_in_session),
    }))
}

// Persist the targets with the result, never re-open a mutable manifest on replay.
pub(crate) const TARGETS: &str = "Applied patchFile targets: ";

pub(crate) fn recover_targets(args: &mut serde_json::Value, content: &str) {
    let is_generated_patch = args["patchFile"].is_string()
        || args["patch"]
            .as_str()
            .is_some_and(super::patch::has_apply_file);
    if !is_generated_patch || !args["files"].is_null() {
        return;
    }
    let detail = crate::gap::evidence::split_verification(content).map_or(content, |(_, d)| d);
    if let Some(line) = detail.lines().next().and_then(|s| s.strip_prefix(TARGETS))
        && let Ok(files @ serde_json::Value::Array(_)) = serde_json::from_str(line)
    {
        args["files"] = files;
    }
}

pub(crate) fn check_target(cwd: &Path, raw: &str, path: &Path) -> Result<()> {
    ensure!(
        raw.trim() == raw
            && !raw.chars().any(char::is_control)
            && !Path::new(raw)
                .components()
                .any(|c| matches!(c, std::path::Component::ParentDir))
            && path
                .canonicalize()
                .with_context(|| format!("Resolving patchFile target {raw}"))?
                .starts_with(cwd.canonicalize()?),
        "Automatic patchFile target must stay inside the workspace: {raw}"
    );
    Ok(())
}

/// Workspace containment check that also allows newly created files whose final
/// component (or nested parent directories) do not exist on disk yet.
pub(crate) fn check_target_or_new(cwd: &Path, raw: &str, path: &Path) -> Result<()> {
    ensure!(
        raw.trim() == raw
            && !raw.is_empty()
            && !raw.chars().any(char::is_control)
            && !Path::new(raw)
                .components()
                .any(|c| matches!(c, std::path::Component::ParentDir)),
        "Automatic patch file target must stay inside the workspace: {raw}"
    );
    let cwd_canon = cwd.canonicalize()?;
    if path.exists() {
        ensure!(
            path.canonicalize()
                .with_context(|| format!("Resolving patch file target {raw}"))?
                .starts_with(&cwd_canon),
            "Automatic patch file target must stay inside the workspace: {raw}"
        );
        return Ok(());
    }
    // Walk up until an existing ancestor is found and confirm it is inside cwd.
    let mut cur = path.parent();
    while let Some(ancestor) = cur {
        if ancestor.exists() {
            ensure!(
                ancestor
                    .canonicalize()
                    .with_context(|| format!("Resolving patch file parent for {raw}"))?
                    .starts_with(&cwd_canon),
                "Automatic patch file target must stay inside the workspace: {raw}"
            );
            return Ok(());
        }
        cur = ancestor.parent();
    }
    anyhow::bail!("Automatic patch file target must stay inside the workspace: {raw}");
}
