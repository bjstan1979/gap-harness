//! Format only whole lines supplied by this edit. Never run a write-mode
//! formatter on the workspace or rewrite the caller's verification script.
use super::ResolvedSpan;
use std::io::{Read, Seek, Write};
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

pub(in crate::agent) fn edition(
    args: &serde_json::Value,
    cwd: &Path,
    path: &Path,
) -> Option<String> {
    if path.extension()? != "rs" || !args["_preview_base"].is_null() {
        return None;
    }
    let relative = path.strip_prefix(cwd).ok()?;
    if relative
        .components()
        .any(|c| matches!(c, std::path::Component::ParentDir))
    {
        return None;
    }
    let first = args["verify"].as_str()?.split("&&").next()?.trim();
    let words = first.split_whitespace().collect::<Vec<_>>();
    let value = match words.as_slice() {
        ["cargo", "fmt", "--", "--check"]
        | ["cargo", "fmt", "--all", "--", "--check"]
        | ["cargo", "fmt", "--check"]
        | ["cargo", "fmt", "--all", "--check"] => {
            // Only infer simple package editions. Skip inherited workspace settings.
            let manifest = path
                .parent()?
                .ancestors()
                .take_while(|p| p.starts_with(cwd))
                .map(|p| p.join("Cargo.toml"))
                .find(|p| p.is_file())?;
            if manifest.metadata().ok()?.len() > LIMIT {
                return None;
            }
            let text = std::fs::read_to_string(manifest).ok()?;
            text.lines()
                .map(str::trim)
                .skip_while(|l| *l != "[package]")
                .skip(1)
                .take_while(|l| !l.starts_with('['))
                .find_map(|l| {
                    let (key, value) = l.split_once('=')?;
                    (key.trim() == "edition").then(|| value.trim().trim_matches('"').to_owned())
                })?
        }
        ["rustfmt", "--edition", edition, "--check", files @ ..]
        | ["rustfmt", "--check", "--edition", edition, files @ ..]
            if files.iter().any(|f| {
                globset::GlobBuilder::new(f)
                    .literal_separator(true)
                    .build()
                    .is_ok_and(|g| g.compile_matcher().is_match(relative))
            }) =>
        {
            edition.to_string()
        }
        _ => return None,
    };
    matches!(value.as_str(), "2015" | "2018" | "2021" | "2024").then_some(value)
}

pub(super) const LIMIT: u64 = 2 * 1024 * 1024;

fn rustfmt(path: &Path, edition: &str, draft: &str) -> Option<String> {
    // Seekable streams avoid pipe deadlock even when the formatter stalls.
    let mut input = tempfile::tempfile().ok()?;
    input.write_all(draft.as_bytes()).ok()?;
    input.rewind().ok()?;
    let mut output = tempfile::tempfile().ok()?;
    let mut cmd = Command::new("rustfmt");
    crate::agent::secrets::strip(&mut cmd);
    let mut child = cmd
        .args(["--edition", edition, "--emit", "stdout"])
        .current_dir(path.parent()?)
        .stdin(input)
        .stdout(output.try_clone().ok()?)
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let start = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(status)) if status.success() => break,
            Ok(None) if start.elapsed() < Duration::from_secs(2) => {
                std::thread::sleep(Duration::from_millis(5))
            }
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    }
    output.rewind().ok()?;
    let mut formatted = String::new();
    output.take(LIMIT + 1).read_to_string(&mut formatted).ok()?;
    (formatted.len() as u64 <= LIMIT && !formatted.contains('\0')).then_some(formatted)
}

pub(super) fn apply(
    path: &Path,
    edition: &str,
    lines: &[String],
    spans: &mut [ResolvedSpan],
) -> Option<()> {
    if spans.is_empty() || spans.len() > 64 {
        return None;
    }
    let mut draft = String::new();
    let mut gaps = Vec::new();
    let mut cursor = 0;
    for span in spans.iter() {
        let start = draft.len();
        for line in &lines[cursor..span.start_line] {
            draft.push_str(line);
            draft.push('\n');
        }
        gaps.push(start..draft.len());
        for line in &span.replacement_lines {
            draft.push_str(line);
            draft.push('\n');
        }
        if draft.len() as u64 > LIMIT {
            return None;
        }
        cursor = span.end_line;
    }
    let suffix = draft.len();
    for line in &lines[cursor..] {
        draft.push_str(line);
        draft.push('\n');
    }
    if draft.len() as u64 > LIMIT {
        return None;
    }
    let formatted = rustfmt(path, edition, &draft)?.replace("\r\n", "\n");
    if draft == formatted {
        return None;
    }

    // Match untouched blocks byte-for-byte, including line boundaries.
    // Reject missing or ambiguous anchors before changing any span.
    let mut rest = formatted
        .strip_prefix(&draft[gaps[0].clone()])?
        .strip_suffix(&draft[suffix..])?;
    let mut changes = Vec::new();
    for gap in gaps.into_iter().skip(1) {
        if gap.is_empty() {
            return None;
        }
        let anchor = &draft[gap];
        let pos = rest.find(anchor)?;
        if (pos > 0 && !rest[..pos].ends_with('\n'))
            || rest[pos + anchor.chars().next()?.len_utf8()..].contains(anchor)
        {
            return None;
        }
        changes.push(&rest[..pos]);
        rest = &rest[pos + anchor.len()..];
    }
    changes.push(rest);
    for (span, change) in spans.iter().zip(&changes) {
        if change.is_empty() != span.replacement_lines.is_empty()
            || (!change.is_empty() && !change.ends_with('\n'))
        {
            return None;
        }
    }
    for (span, replacement) in spans.iter_mut().zip(changes) {
        span.replacement_lines = replacement.lines().map(str::to_owned).collect();
    }
    Some(())
}
