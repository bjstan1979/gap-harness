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
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Entry {
    pub path: String,
    pub before: String,
    pub after: String,
}

pub(crate) fn plan(
    path: &Path,
    change: &Entry,
    view: Option<FileView>,
    dry: bool,
) -> Result<EditPlan> {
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
        normalized == normalize(&change.before),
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
    let mode = if dry {
        "[dryRun] Would apply"
    } else {
        "Applied"
    };
    let mut diff = format!("{mode} 1 edit(s) to {}:\n", path.display());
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
    if !args["patchFile"].is_string() || !args["files"].is_null() {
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

#[derive(Default)]
pub(crate) struct Review {
    groups: std::collections::BTreeMap<String, (usize, String)>,
    unchanged: usize,
}

// Match the entire changed span, ignoring digit runs only. The example keeps
// actual values. Never use this grouping for validation or applying changes.
impl Review {
    pub(crate) fn add(&mut self, entry: &Entry, plan: &EditPlan) {
        let EditPlan::Changed(edit) = plan else {
            self.unchanged += 1;
            return;
        };
        let mut shape = String::new();
        let mut pos = "";
        for line in edit.diff.lines().skip(1) {
            if line.starts_with("@@") {
                pos = line
                    .split_once('-')
                    .and_then(|(_, s)| s.split_once(','))
                    .map_or("", |(n, _)| n);
                continue;
            }
            let mut digit = false;
            for ch in line.chars() {
                if ch.is_ascii_digit() {
                    if !digit {
                        shape.push('\0');
                    }
                } else {
                    shape.push(ch);
                }
                digit = ch.is_ascii_digit();
            }
            shape.push('\n');
        }
        let before = entry.before.replace("\r\n", "\n");
        let after = entry.after.replace("\r\n", "\n");
        let start = before
            .chars()
            .zip(after.chars())
            .take_while(|(a, b)| a == b)
            .map(|(ch, _)| ch.len_utf8())
            .sum::<usize>();
        // Keep whole numeric literals in examples, even when only one digit changed.
        let start = before[..start]
            .trim_end_matches(|c: char| c.is_ascii_digit())
            .len();
        let (old, new) = (&before[start..], &after[start..]);
        let suffix = old
            .chars()
            .rev()
            .zip(new.chars().rev())
            .take_while(|(a, b)| a == b)
            .map(|(ch, _)| ch.len_utf8())
            .sum::<usize>();
        let suffix = old[old.len() - suffix..]
            .trim_start_matches(|c: char| c.is_ascii_digit())
            .len();
        let example = |s: &str| {
            let diff = &s[..s.len() - suffix];
            if diff.len() > 32 {
                format!("{:?}...", &diff[..diff.floor_char_boundary(32)])
            } else {
                format!("{diff:?}")
            }
        };
        let context = before[..start]
            .rsplit('\n')
            .next()
            .unwrap_or("")
            .trim_start();
        let context = &context[context.ceil_char_boundary(context.len().saturating_sub(22))..];
        let sample = format!(
            "{}:{pos} {context}{} -> {}",
            entry.path,
            example(old),
            example(new)
        );
        self.groups.entry(shape).or_insert((0, sample)).0 += 1;
    }

    pub(crate) fn summary(self) -> String {
        let mut groups = self.groups.into_values().collect::<Vec<_>>();
        groups.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)));
        let count = groups.len();
        let unique = groups.iter().filter(|g| g.0 == 1).count();
        let mut text = format!(
            "Patch review: {} changed, {} unchanged, {count} patterns (digits grouped), {unique} unique. Samples only.",
            groups.iter().map(|g| g.0).sum::<usize>(),
            self.unchanged
        );
        for (i, (n, sample)) in groups.iter().enumerate() {
            let label = if *n == 1 {
                "unique".into()
            } else {
                format!("{n}x")
            };
            if text.len() + sample.len() > 3800 {
                text.push_str(&format!("\n{} more patterns in history.", count - i));
                break;
            }
            text.push_str(&format!("\n{label} {sample}"));
        }
        text
    }
}
