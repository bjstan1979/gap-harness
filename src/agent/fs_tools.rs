//! Zero-fork native Rust exploration tools (`glob`, `grep`, and `read` outline).
//!
//! Built directly on `ignore` + `globset` + `regex` so codebase exploration runs
//! in-process in milliseconds without spawning login shells.

use crate::agent::tools::resolve_path;
use anyhow::{Context, Result, ensure};

#[path = "repomap.rs"]
mod repomap;
use globset::{GlobBuilder, GlobMatcher};
use ignore::WalkBuilder;
use regex::RegexBuilder;
use serde_json::Value;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};

const DEFAULT_GLOB_LIMIT: usize = 100;
const MAX_GLOB_LIMIT: usize = 500;
const DEFAULT_GREP_LIMIT: usize = 50;
const MAX_GREP_LIMIT: usize = 200;
const MAX_GREP_FILE_BYTES: u64 = 8 * 1024 * 1024;
const MAX_GREP_LINE_CHARS: usize = 300;
const MAX_WALK_FILES: usize = 50_000;

fn compile_glob(pattern: &str) -> Result<GlobMatcher> {
    let trimmed = pattern.trim();
    ensure!(!trimmed.is_empty(), "glob pattern cannot be empty");
    let normalized = trimmed.replace('\\', "/");
    // A bare pattern like `*.rs` or `Cargo.toml` matches at any depth.
    let effective = if !normalized.contains('/') {
        format!("**/{normalized}")
    } else {
        normalized
    };
    let glob = GlobBuilder::new(&effective)
        .literal_separator(true)
        .build()
        .with_context(|| format!("Invalid glob pattern: {pattern}"))?;
    Ok(glob.compile_matcher())
}

fn should_include_hidden(pattern: &str) -> bool {
    pattern.starts_with('.') || pattern.contains("/.") || pattern.contains("\\.")
}

fn build_walker(root: &Path, include_hidden: bool) -> WalkBuilder {
    let mut wb = WalkBuilder::new(root);
    wb.hidden(!include_hidden)
        .git_ignore(true)
        .git_global(true)
        .git_exclude(true)
        .parents(true)
        .ignore(true)
        .filter_entry(|entry| {
            let name = entry.file_name().to_string_lossy();
            !(entry.depth() > 0
                && entry.file_type().is_some_and(|ft| ft.is_dir())
                && matches!(
                    name.as_ref(),
                    ".git" | "node_modules" | "__pycache__" | ".venv" | ".pytest_cache"
                ))
        });
    wb
}

/// Count failed entries against the walk budget. An otherwise valid entry
/// can carry a separate error, such as a malformed ignore rule.
fn walk_files(walker: WalkBuilder, cap: usize, mut visit: impl FnMut(PathBuf)) -> (bool, usize) {
    let mut errors = 0;
    let mut scanned = 0;
    for entry in walker.build() {
        if !matches!(&entry, Ok(e) if e.depth() == 0) {
            if scanned == cap {
                return (true, errors);
            }
            scanned += 1;
        }
        let Ok(entry) = entry else {
            errors += 1;
            continue;
        };
        errors += usize::from(entry.error().is_some());
        if entry.depth() > 0 && entry.file_type().is_some_and(|ft| ft.is_file()) {
            visit(entry.into_path());
        }
    }
    (false, errors)
}

fn display_rel(path: &Path, root: &Path) -> String {
    let rel = path.strip_prefix(root).unwrap_or(path);
    rel.to_string_lossy().replace('\\', "/")
}

/// None means oversize. Bound the actual read even if the file grows after stat.
fn read_limited(path: &Path, limit: u64) -> std::io::Result<Option<Vec<u8>>> {
    let meta = fs::metadata(path)?;
    if !meta.is_file() {
        return Err(std::io::Error::other("not a regular file"));
    }
    if meta.len() > limit {
        return Ok(None);
    }
    let mut bytes = Vec::new();
    fs::File::open(path)?
        .take(limit + 1)
        .read_to_end(&mut bytes)?;
    Ok((bytes.len() as u64 <= limit).then_some(bytes))
}

pub(super) fn changed_file_outline(path: &Path) -> Option<String> {
    let bytes = read_limited(path, repomap::MAX_FILE_BYTES as u64).ok()??;
    if bytes.contains(&0) {
        return None;
    }
    let outline = extract_outline(std::str::from_utf8(&bytes).ok()?, path);
    (!outline.starts_with("(no structural")).then_some(outline)
}

pub fn exec_glob(args: &Value, cwd: &Path) -> Result<String> {
    let pattern = args
        .get("pattern")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .context("glob requires a non-empty 'pattern'")?;
    let root = match args.get("path").and_then(Value::as_str) {
        Some(raw) if !raw.trim().is_empty() => resolve_path(cwd, raw),
        _ => cwd.to_path_buf(),
    };
    ensure!(
        root.is_dir(),
        "Directory does not exist: {}",
        root.display()
    );
    let limit = args
        .get("limit")
        .and_then(Value::as_u64)
        .filter(|&n| n > 0)
        .map(|n| (n as usize).min(MAX_GLOB_LIMIT))
        .unwrap_or(DEFAULT_GLOB_LIMIT);

    let matcher = compile_glob(pattern)?;
    let include_hidden = should_include_hidden(pattern);
    let mut matches: Vec<String> = Vec::new();
    let (scan_capped, walk_errors) = walk_files(
        build_walker(&root, include_hidden),
        MAX_WALK_FILES,
        |path| {
            let rel = display_rel(&path, &root);
            if matcher.is_match(&rel) {
                matches.push(rel);
            }
        },
    );

    matches.sort();
    let total = matches.len();
    if total == 0 {
        let mut notes: Vec<String> = Vec::new();
        if scan_capped {
            notes.push(format!(
                "walk capped at {MAX_WALK_FILES} entries; narrow 'path'"
            ));
        }
        if walk_errors > 0 {
            notes.push(format!(
                "{walk_errors} directory walk error(s); scope may be incomplete"
            ));
        }
        let suffix = if notes.is_empty() {
            String::new()
        } else {
            format!(" ({})", notes.join("; "))
        };
        return Ok(format!("No files matched '{pattern}'{suffix}."));
    }
    let truncated = total > limit;
    if truncated {
        matches.truncate(limit);
    }
    let mut out = matches.join("\n");
    let mut notes: Vec<String> = Vec::new();
    if truncated {
        notes.push(format!(
            "{} more matched; showing first {limit} of {total}",
            total - limit
        ));
    }
    if scan_capped {
        notes.push(format!(
            "walk capped at {MAX_WALK_FILES} entries; narrow 'path' for exhaustive search"
        ));
    }
    if walk_errors > 0 {
        notes.push(format!(
            "{walk_errors} directory walk error(s); scope may be incomplete"
        ));
    }
    if !notes.is_empty() {
        out.push_str(&format!("\n… ({})", notes.join("; ")));
    }
    Ok(out)
}

pub fn exec_grep(args: &Value, cwd: &Path) -> Result<String> {
    exec_grep_with_walk_cap(args, cwd, MAX_WALK_FILES)
}

fn exec_grep_with_walk_cap(args: &Value, cwd: &Path, max_walk_files: usize) -> Result<String> {
    let pattern = args
        .get("pattern")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .context("grep requires a non-empty 'pattern'")?;
    let target = match args.get("path").and_then(Value::as_str) {
        Some(raw) if !raw.trim().is_empty() => resolve_path(cwd, raw),
        _ => cwd.to_path_buf(),
    };
    let target_meta = fs::metadata(&target)
        .with_context(|| format!("Cannot access grep path: {}", target.display()))?;
    ensure!(
        target_meta.is_file() || target_meta.is_dir(),
        "Grep path is not a regular file or directory: {}",
        target.display()
    );

    let case_insensitive = args
        .get("case_insensitive")
        .or_else(|| args.get("caseInsensitive"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let literal = args
        .get("literal")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let mode = args
        .get("mode")
        .and_then(Value::as_str)
        .unwrap_or("matches");
    ensure!(
        matches!(mode, "matches" | "files" | "count" | "symbols"),
        "grep 'mode' must be 'matches', 'files', 'count', or 'symbols'"
    );
    let context_lines = args
        .get("context")
        .and_then(Value::as_u64)
        .unwrap_or(0)
        .min(5) as usize;
    // Extra trailing context is opt-in and bounded across the whole result,
    // not per file. Never spend the match quota on these lines.
    let after = args["after"].as_u64().unwrap_or(0).min(40) as usize;
    let mut extra_left = 120usize;
    let mut after_capped = false;
    let limit = args
        .get("limit")
        .and_then(Value::as_u64)
        .filter(|&n| n > 0)
        .map(|n| (n as usize).min(MAX_GREP_LIMIT))
        .unwrap_or(DEFAULT_GREP_LIMIT);

    let file_filter = match args.get("glob").and_then(Value::as_str) {
        Some(raw) if !raw.trim().is_empty() => Some(compile_glob(raw)?),
        _ => None,
    };

    let regex_src = if literal {
        regex::escape(pattern)
    } else {
        pattern.to_owned()
    };
    let re = RegexBuilder::new(&regex_src)
        .case_insensitive(case_insensitive)
        .build()
        .with_context(|| format!("Invalid grep regex: {pattern}"))?;

    let mut files: Vec<PathBuf> = Vec::new();
    let mut scan_capped = false;
    let mut walk_errors = 0usize;
    let single_file = target_meta.is_file();
    let base_root = if single_file {
        let include = match file_filter {
            Some(ref filter) => {
                let rel = display_rel(&target, cwd);
                let name = target
                    .file_name()
                    .map(|n| n.to_string_lossy().replace('\\', "/"))
                    .unwrap_or_default();
                filter.is_match(&rel) || (!name.is_empty() && filter.is_match(&name))
            }
            None => true,
        };
        if include {
            files.push(target.clone());
        }
        target.parent().unwrap_or(cwd).to_path_buf()
    } else {
        let include_hidden = args
            .get("glob")
            .and_then(Value::as_str)
            .is_some_and(should_include_hidden);
        (scan_capped, walk_errors) = walk_files(
            build_walker(&target, include_hidden),
            max_walk_files,
            |path| {
                if file_filter
                    .as_ref()
                    .is_none_or(|filter| filter.is_match(display_rel(&path, &target)))
                {
                    files.push(path);
                }
            },
        );
        files.sort();
        target.clone()
    };

    let mut out_lines: Vec<String> = Vec::new();
    let mut total_matches = 0usize;
    let mut matched_files = 0usize;
    let mut searched = 0usize;
    let mut too_large = 0usize;
    let mut binary = 0usize;
    let mut bad_encoding = 0usize;
    let mut access_errors = 0usize;
    let mut unsearched_files = 0usize;
    let mut unchecked_tail = false;

    let mut unsupported = 0;
    let mut symbol_skips = 0;
    let mut parse_budget = 32 * 1024 * 1024usize;
    'files: for (file_idx, file) in files.iter().enumerate() {
        let byte_limit = if mode == "symbols" {
            if !repomap::supports_symbols(&file.to_string_lossy()) {
                unsupported += 1;
                continue;
            }
            repomap::MAX_FILE_BYTES as u64
        } else {
            MAX_GREP_FILE_BYTES
        };
        let bytes = match read_limited(file, byte_limit) {
            Ok(Some(bytes)) => bytes,
            Ok(None) => {
                if mode == "symbols" {
                    symbol_skips += 1;
                } else {
                    too_large += 1;
                }
                continue;
            }
            Err(_) => {
                access_errors += 1;
                continue;
            }
        };
        if bytes.contains(&0) {
            binary += 1;
            continue;
        }
        let Ok(text) = std::str::from_utf8(&bytes) else {
            bad_encoding += 1;
            continue;
        };
        searched += 1;
        let relative_path = || {
            if single_file {
                display_rel(file, cwd)
            } else {
                display_rel(file, &base_root)
            }
        };

        match mode {
            "symbols" => {
                if bytes.len() > parse_budget {
                    searched -= 1;
                    unsearched_files = files.len() - file_idx;
                    break;
                }
                parse_budget -= bytes.len();
                let rel = relative_path();
                let before = out_lines.len();
                if repomap::visit_declarations(&rel, &bytes, |decl| {
                    if re.is_match(&decl.name) {
                        out_lines.push(format!(
                            "{rel}:{}: {}",
                            decl.line,
                            trim_line(&decl.signature, 240)
                        ));
                    }
                    out_lines.len() < limit
                })
                .is_none()
                {
                    searched -= 1;
                    unsupported += 1;
                }
                matched_files += usize::from(out_lines.len() > before);
                if out_lines.len() >= limit {
                    unsearched_files = files.len() - file_idx - 1;
                    unchecked_tail = true;
                    break;
                }
            }
            "files" => {
                if !text.lines().any(|line| re.is_match(line)) {
                    continue;
                }
                matched_files += 1;
                out_lines.push(relative_path());
                if out_lines.len() >= limit {
                    unsearched_files = files.len() - file_idx - 1;
                    break 'files;
                }
            }
            "count" => {
                let count = text.lines().filter(|l| re.is_match(l)).count();
                if count == 0 {
                    continue;
                }
                matched_files += 1;
                out_lines.push(format!("{}: {count}", relative_path()));
                if out_lines.len() >= limit {
                    unsearched_files = files.len() - file_idx - 1;
                    break 'files;
                }
            }
            _ => {
                let Some(first) = text.lines().position(|line| re.is_match(line)) else {
                    continue;
                };
                matched_files += 1;
                let rel = relative_path();
                // Keep line indexing for context, but don't allocate it for misses
                // or re-run the regex over lines checked while finding the first hit.
                let lines: Vec<&str> = text.lines().collect();
                let mut last_printed: Option<usize> = None;
                // A hit can be emitted by earlier context before its own
                // iteration expands its window. Charge it only when emitted.
                let mut remaining_hits = limit - total_matches;
                for (idx, line) in lines.iter().enumerate().skip(first) {
                    if idx != first && !re.is_match(line) {
                        continue;
                    }
                    total_matches += 1;
                    let start = idx.saturating_sub(context_lines);
                    let base_end = (idx + context_lines + 1).min(lines.len());
                    let end = (idx + context_lines.max(after) + 1).min(lines.len());
                    if let Some(prev) = last_printed
                        && start > prev + 1
                        && (context_lines > 0 || after > 0)
                    {
                        out_lines.push("--".into());
                    }
                    for (j, l) in lines.iter().enumerate().take(end).skip(start) {
                        if last_printed.is_some_and(|p| j <= p) {
                            continue;
                        }
                        let hit = j == idx || (j > idx && re.is_match(l));
                        if hit {
                            if remaining_hits == 0 {
                                break;
                            }
                            remaining_hits -= 1;
                        }
                        if j >= base_end && !hit {
                            if extra_left == 0 {
                                after_capped = true;
                                break;
                            }
                            extra_left -= 1;
                        }
                        let sep = if hit { ':' } else { '-' };
                        out_lines.push(format!(
                            "{rel}:{}{sep} {}",
                            j + 1,
                            trim_line(l, MAX_GREP_LINE_CHARS)
                        ));
                        last_printed = Some(j);
                    }
                    if total_matches >= limit {
                        unsearched_files = files.len() - file_idx - 1;
                        unchecked_tail = idx + 1 < lines.len();
                        break 'files;
                    }
                }
            }
        }
    }

    let mut notes = Vec::new();
    let mut skipped = Vec::new();
    for (count, reason) in [
        (unsupported, "unsupported language or parser error"),
        (symbol_skips, "over 512 KiB symbol limit"),
        (too_large, "over 8 MiB"),
        (binary, "binary (NUL)"),
        (bad_encoding, "invalid UTF-8"),
        (access_errors, "access errors"),
    ] {
        if count > 0 {
            skipped.push(format!("{count} {reason}"));
        }
    }
    if !skipped.is_empty() {
        notes.push(format!("files not searched: {}", skipped.join(", ")));
    }
    if walk_errors > 0 {
        notes.push(format!(
            "{walk_errors} traversal error(s); scope may be incomplete"
        ));
    }
    if scan_capped {
        notes.push(format!(
            "walk capped at {max_walk_files} entries; remaining entries not searched"
        ));
    }
    if mode == "symbols" && unsearched_files > 0 && !unchecked_tail {
        notes.push(format!(
            "32 MiB symbol scan budget reached; {unsearched_files} files not searched"
        ));
    } else if unsearched_files > 0 || unchecked_tail {
        let tail = if unchecked_tail {
            ", stopped counting matches in last file"
        } else {
            ""
        };
        notes.push(format!(
            "limit {limit} reached across {matched_files} file(s); {unsearched_files} candidate file(s) not searched{tail}"
        ));
    }
    if after_capped {
        notes.push("extra trailing context capped at 120 lines".into());
    }
    let mut result = if out_lines.is_empty() {
        if searched == 0 {
            if single_file && files.is_empty() {
                format!(
                    "No files searched for '{pattern}': '{}' excluded by glob.",
                    target.display()
                )
            } else {
                format!(
                    "No files searched for '{pattern}' under '{}'.",
                    target.display()
                )
            }
        } else {
            format!("No matches for '{pattern}' in {searched} searched file(s).")
        }
    } else {
        out_lines.join("\n")
    };
    if out_lines.is_empty() && !single_file {
        let hidden = if args
            .get("glob")
            .and_then(Value::as_str)
            .is_some_and(should_include_hidden)
        {
            ""
        } else {
            "hidden entries, "
        };
        let glob = if file_filter.is_some() {
            " and entries outside glob"
        } else {
            ""
        };
        notes.push(format!("directory scope excludes {hidden}ignored entries, pruned directories and non-regular files{glob}"));
    }
    if !notes.is_empty() {
        result.push_str(&format!("\n… ({})", notes.join("; ")));
    }
    Ok(result)
}

fn trim_line(line: &str, max_chars: usize) -> String {
    let mut chars = line.chars();
    let kept: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{kept}…")
    } else {
        kept
    }
}

pub(super) fn directory_summary(path: &Path, outline: bool) -> Result<String> {
    if outline {
        return repomap::build_repo_map(path, ".", repomap::DEFAULT_MAX_FILES);
    }
    let mut entries = Vec::new();
    let mut errors = 0;
    for entry in build_walker(path, false)
        .max_depth(Some(1))
        .build()
        .skip(1)
        .take(101)
    {
        let Ok(entry) = entry else {
            errors += 1;
            continue;
        };
        let suffix = if entry.file_type().is_some_and(|t| t.is_dir()) {
            "/"
        } else {
            ""
        };
        entries.push(format!("{}{suffix}", entry.file_name().to_string_lossy()));
    }
    entries.sort();
    let mut result = String::from("Entries:\n");
    for (i, entry) in entries.iter().enumerate() {
        if i >= 100 || result.len() + entry.len() > 4000 {
            result.push_str("… (entries truncated)\n");
            break;
        }
        result.push_str(entry);
        result.push('\n');
    }
    if errors > 0 {
        result.push_str(&format!("({errors} entry errors)\n"));
    }
    result.push_str(&repomap::build_dir_tree(path)?);
    Ok(result)
}

/// Lightweight structural outline extractor for `read(mode="outline")`.
/// Returns numbered lines matching top-level/member declarations or markdown headings.
pub fn extract_outline(text: &str, path: &Path) -> String {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    let is_md = matches!(ext.as_str(), "md" | "markdown");
    let mut out = Vec::new();
    if text.len() <= repomap::MAX_FILE_BYTES && !is_md {
        let lines: Vec<_> = text.lines().collect();
        repomap::visit_declarations(&path.to_string_lossy(), text.as_bytes(), |decl| {
            let line = lines.get(decl.line - 1).copied().unwrap_or("");
            let label = if line.contains(&decl.name) {
                line
            } else {
                &decl.signature
            };
            out.push(format!("{:>5} | {}", decl.line, trim_line(label, 160)));
            out.len() <= 250
        });
        if !out.is_empty() {
            if out.len() > 250 {
                out[250] = "… (more symbols omitted)".into();
            }
            return out.join("\n");
        }
    }
    let mut fence = repomap::MarkdownFence::default();
    for (idx, line) in text.lines().enumerate() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if is_md {
            if !fence.contains(line) && trimmed.starts_with('#') {
                out.push(format!("{:>5} | {}", idx + 1, trim_line(trimmed, 160)));
            }
            continue;
        }
        let indent = line.len() - line.trim_start().len();
        // Keep top-level and 1-level indented declarations (methods inside impl/class).
        if indent <= 8 && is_declaration_line(trimmed, &ext) {
            out.push(format!("{:>5} | {}", idx + 1, trim_line(line, 160)));
        }
    }
    if out.is_empty() {
        return "(no structural declarations detected; call read without mode='outline')".into();
    }
    if out.len() > 250 {
        let total = out.len();
        out.truncate(250);
        out.push(format!("… ({} more symbols omitted)", total - 250));
    }
    out.join("\n")
}

/// Produce a structural map of the repository:
/// - No `path`: nested module -> package layout with file counts.
/// - With `path`: per-file line counts and declared symbols with line numbers.
pub fn exec_repo_map(args: &Value, cwd: &Path) -> Result<String> {
    let raw_path = args
        .get("path")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let max_files = args
        .get("max_files")
        .and_then(Value::as_u64)
        .filter(|&n| n > 0)
        .map(|n| (n as usize).min(repomap::MAX_FILES_CAP))
        .unwrap_or(repomap::DEFAULT_MAX_FILES);

    match raw_path {
        None => repomap::build_dir_tree(cwd),
        Some(scope) => repomap::build_repo_map(cwd, scope, max_files),
    }
}

fn is_declaration_line(trimmed: &str, ext: &str) -> bool {
    if trimmed.starts_with("//") || trimmed.starts_with('#') || trimmed.starts_with('*') {
        return false;
    }
    match ext {
        "rs" => {
            let s = if let Some(rest) = trimmed.strip_prefix("pub(") {
                rest.split_once(") ")
                    .map(|(_, tail)| tail)
                    .unwrap_or(trimmed)
            } else {
                trimmed.strip_prefix("pub ").unwrap_or(trimmed)
            };
            let s = s.strip_prefix("async ").unwrap_or(s);
            let s = s.strip_prefix("unsafe ").unwrap_or(s);
            let s = s.strip_prefix("const ").unwrap_or(s);
            s.starts_with("fn ")
                || s.starts_with("struct ")
                || s.starts_with("enum ")
                || s.starts_with("trait ")
                || s.starts_with("impl")
                || s.starts_with("mod ")
                || s.starts_with("type ")
                || s.starts_with("static ")
                || s.starts_with("macro_rules! ")
        }
        "py" => {
            trimmed.starts_with("def ")
                || trimmed.starts_with("async def ")
                || trimmed.starts_with("class ")
        }
        "ts" | "tsx" | "js" | "jsx" | "mjs" | "cjs" => {
            let s = trimmed.strip_prefix("export ").unwrap_or(trimmed);
            let s = s.strip_prefix("default ").unwrap_or(s);
            let s = s.strip_prefix("declare ").unwrap_or(s);
            let s = s.strip_prefix("async ").unwrap_or(s);
            s.starts_with("function ")
                || s.starts_with("class ")
                || s.starts_with("interface ")
                || s.starts_with("type ")
                || s.starts_with("enum ")
                || ((s.starts_with("const ") || s.starts_with("let "))
                    && (s.contains("=>") || s.contains("= function")))
        }
        "go" => trimmed.starts_with("func ") || trimmed.starts_with("type "),
        _ => {
            trimmed.starts_with("fn ")
                || trimmed.starts_with("pub ")
                || trimmed.starts_with("def ")
                || trimmed.starts_with("class ")
                || trimmed.starts_with("function ")
                || trimmed.starts_with("func ")
                || trimmed.starts_with("interface ")
                || trimmed.starts_with("struct ")
                || trimmed.starts_with("enum ")
                || trimmed.starts_with("export ")
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn changed_outlines_and_symbol_search_skip_large_and_binary_files() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("large.rs");
        fs::write(
            &file,
            format!("fn hit() {{}}\n{}", " ".repeat(repomap::MAX_FILE_BYTES)),
        )
        .unwrap();
        assert!(changed_file_outline(&file).is_none());
        let result = exec_grep(&json!({"mode":"symbols","pattern":"hit"}), dir.path()).unwrap();
        assert!(result.contains("over 512 KiB"), "{result}");
        fs::write(&file, "fn hit() {}\n\0").unwrap();
        assert!(changed_file_outline(&file).is_none());
        fs::write(&file, "fn hit() {}").unwrap();
        assert!(changed_file_outline(&file).unwrap().contains("hit"));
    }

    #[test]
    fn symbols_match_declarations_beyond_map_limit() {
        let dir = tempfile::tempdir().unwrap();
        let mut source = "fn other() { run(); } // run\n".repeat(110);
        source.push_str("impl Demo { pub fn run(&self) {} }");
        fs::write(dir.path().join("lib.rs"), source).unwrap();
        let result = exec_grep(
            &json!({"pattern":"^RUN$", "case_insensitive":true, "mode":"symbols"}),
            dir.path(),
        )
        .unwrap();
        assert_eq!(result, "lib.rs:111: fn run(&self)");
    }

    #[test]
    fn symbols_handle_wrappers_filters_and_fallback() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(
            dir.path().join("a.py"),
            "class A:\n    @staticmethod\n    def run(): pass\nrun()",
        )
        .unwrap();
        fs::write(dir.path().join("b.txt"), "run").unwrap();
        let result = exec_grep(&json!({"pattern":"run","mode":"symbols"}), dir.path()).unwrap();
        assert!(result.starts_with("a.py:3: fn run\n"), "{result}");
        assert!(result.contains("unsupported language"));
        let ts = "export class A {\n  run() {}\n}\nexport const go = () => 1;";
        let outline = extract_outline(ts, Path::new("a.ts"));
        assert!(
            outline.contains("2 |   run()") && outline.contains("4 | export const go"),
            "{outline}"
        );
        assert!(extract_outline("function hello() {}", Path::new("x.unknown")).contains("hello"));
    }

    #[test]
    fn grep_limit_does_not_emit_future_hits_as_context() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("a"), "hit\n".repeat(6)).unwrap();
        for key in ["after", "context"] {
            for limit in [1, 3] {
                let mut args = json!({"pattern": "hit", "limit": limit});
                args[key] = json!(2);
                let result = exec_grep(&args, dir.path()).unwrap();
                let expected: String = (1..=limit).map(|n| format!("a:{n}: hit\n")).collect();
                assert!(result.starts_with(&expected), "{result}");
                assert_eq!(result.matches(": hit").count(), limit, "{result}");
                assert!(!result.contains("- hit"), "{result}");
            }
        }
    }

    #[test]
    fn markdown_outline_ignores_mismatched_fences() {
        let text =
            "# Visible\n````rust\n~~~\n# Hidden\n```\n# Also hidden\n````\n# Visible again\n";
        let out = extract_outline(text, Path::new("test.md"));
        assert!(out.contains("# Visible again"), "{out}");
        assert!(
            !out.contains("# Hidden") && !out.contains("# Also hidden"),
            "{out}"
        );
    }

    #[test]
    fn grep_after_merges_overlaps_and_preserves_later_hits_at_cap() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("a"), "skip\nhit\nbody\nhit\nend\nlast").unwrap();
        let args = json!({"pattern":"hit", "after":2});
        assert_eq!(
            exec_grep(&args, dir.path()).unwrap(),
            "a:2: hit\na:3- body\na:4: hit\na:5- end\na:6- last"
        );
        let body = format!("hit\n{}", "body\n".repeat(50));
        fs::write(dir.path().join("a"), body.repeat(5)).unwrap();
        let result = exec_grep(&json!({"pattern":"hit", "after":99}), dir.path()).unwrap();
        assert_eq!(result.matches("- body").count(), 120);
        assert_eq!(result.matches(": hit").count(), 5);
        assert!(!result.contains("a:42-"));
        assert!(result.contains("capped at 120"));
    }

    #[test]
    fn grep_matches_per_line_in_every_mode_and_marks_adjacent_hits() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("a"), "header\r\nfoo\r\nfoo\r\n").unwrap();
        for (mode, expected) in [
            ("files", "a"),
            ("count", "a: 2"),
            ("matches", "a:1- header\na:2: foo\na:3: foo"),
        ] {
            let result = exec_grep(
                &json!({"pattern":"^foo$", "mode":mode, "context":1}),
                dir.path(),
            )
            .unwrap();
            assert_eq!(result, expected);
        }
    }

    #[test]
    fn grep_limits_skip_nonmatching_files_and_count_the_right_units() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("a"), "miss\n").unwrap();
        fs::write(
            dir.path().join("b"),
            "before\nhit\nafter\ngap\nlast\nhit\nhit\n",
        )
        .unwrap();
        fs::write(dir.path().join("c"), "hit\n").unwrap();

        for (mode, expected, limit) in [
            ("files", "b\nc", 2),
            ("count", "b: 3\nc: 1", 2),
            (
                "matches",
                "b:1- before\nb:2: hit\nb:3- after\n--\nb:5- last\nb:6: hit",
                2,
            ),
        ] {
            let result = exec_grep(
                &json!({"pattern":"^hit$", "mode":mode, "context":1, "limit":limit}),
                dir.path(),
            )
            .unwrap();
            if mode == "matches" {
                assert!(result.starts_with(&format!("{expected}\n")), "{result}");
                assert!(result.contains("limit 2 reached"), "{result}");
                assert!(
                    result.contains("1 candidate file(s) not searched"),
                    "{result}"
                );
                assert!(
                    result.contains("stopped counting matches in last file"),
                    "{result}"
                );
            } else {
                assert_eq!(result, expected);
            }
        }
    }

    #[test]
    fn grep_limit_takes_the_first_match_in_path_order() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("z.txt"), "hit\n").unwrap();
        fs::write(dir.path().join("a.txt"), "miss\nhit\nhit\n").unwrap();
        for (mode, first) in [
            ("files", "a.txt"),
            ("count", "a.txt: 2"),
            ("matches", "a.txt:2: hit"),
        ] {
            let output = exec_grep(
                &json!({"pattern":"^hit$", "mode":mode, "limit":1}),
                dir.path(),
            )
            .unwrap();
            assert_eq!(output.lines().next(), Some(first));
        }
    }

    #[test]
    fn glob_matches_files_and_skips_git() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(dir.path().join("src/sub")).unwrap();
        fs::create_dir_all(dir.path().join(".git")).unwrap();
        fs::write(dir.path().join("src/main.rs"), "fn main() {}\n").unwrap();
        fs::write(dir.path().join("src/sub/lib.rs"), "pub fn hi() {}\n").unwrap();
        fs::write(dir.path().join(".git/config.rs"), "ignored\n").unwrap();

        let out = exec_glob(&json!({"pattern": "*.rs"}), dir.path()).unwrap();
        assert!(out.contains("src/main.rs"));
        assert!(out.contains("src/sub/lib.rs"));
        assert!(!out.contains(".git"));
        assert_eq!(
            exec_glob(&json!({"pattern":"src/*.rs"}), dir.path()).unwrap(),
            "src/main.rs"
        );
        assert_eq!(
            exec_glob(&json!({"pattern":"src/**/*.rs"}), dir.path()).unwrap(),
            out
        );
    }

    #[test]
    fn grep_supports_matches_files_count_and_skips_binary() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("a.rs"), "fn alpha() {}\nfn beta() {}\n").unwrap();
        fs::write(dir.path().join("b.rs"), "fn alpha_two() {}\n").unwrap();
        fs::write(dir.path().join("bin.dat"), b"\0\0alpha\0").unwrap();

        let matches = exec_grep(&json!({"pattern": "alpha"}), dir.path()).unwrap();
        assert!(matches.contains("a.rs:1: fn alpha() {}"));
        assert!(matches.contains("b.rs:1: fn alpha_two() {}"));
        assert!(!matches.contains("bin.dat"));

        let files = exec_grep(&json!({"pattern": "alpha", "mode": "files"}), dir.path()).unwrap();
        assert_eq!(files, "a.rs\nb.rs\n… (files not searched: 1 binary (NUL))");

        let count = exec_grep(&json!({"pattern": "fn ", "mode": "count"}), dir.path()).unwrap();
        assert!(count.contains("a.rs: 2"));
        assert!(count.contains("b.rs: 1"));
    }

    #[test]
    fn outline_extracts_rust_and_markdown_structure() {
        let rs = "use std::fs;\n\npub struct Demo {\n    x: i32,\n}\n\nimpl Demo {\n    pub async fn run(&self) {}\n}\n";
        let out = extract_outline(rs, Path::new("demo.rs"));
        assert!(out.contains("pub struct Demo"));
        assert!(out.contains("impl Demo"));
        assert!(out.contains("pub async fn run"));
        assert!(!out.contains("x: i32"));

        let md = "# Title\ntext\n```sh\n# not a heading\n```\n## Section\n";
        let md_out = extract_outline(md, Path::new("README.md"));
        assert!(md_out.contains("# Title"));
        assert!(md_out.contains("## Section"));
        assert!(!md_out.contains("not a heading"));
    }

    #[test]
    fn repo_map_does_not_suggest_raising_file_limit_when_size_capped() {
        let dir = tempfile::tempdir().unwrap();
        let body = format!("fn {}() {{}}\n", "a".repeat(100)).repeat(24);
        for i in 0..15 {
            fs::write(dir.path().join(format!("{i:02}.rs")), &body).unwrap();
        }
        let map = exec_repo_map(&json!({"path":".", "max_files":14}), dir.path()).unwrap();
        assert!(map.contains("budget"), "{map}");
        assert!(!map.contains("higher max_files"), "{map}");
        assert!(map.contains("remaining:"), "{map}");
    }

    #[test]
    fn repo_map_builds_skeleton_and_scoped_symbol_map() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(dir.path().join("src/sub")).unwrap();
        fs::write(
            dir.path().join("src/main.rs"),
            "pub struct App {}\npub fn start() {}\n",
        )
        .unwrap();
        fs::write(
            dir.path().join("src/sub/worker.rs"),
            "pub async fn work() {}\n",
        )
        .unwrap();

        let skeleton = exec_repo_map(&json!({}), dir.path()).unwrap();
        assert!(
            skeleton.contains("Repository layout (1 module, 2 files):"),
            "{skeleton}"
        );
        assert!(skeleton.contains("src/  (2 files)"), "{skeleton}");
        assert!(skeleton.contains("  sub/ (1)"), "{skeleton}");

        let scoped = exec_repo_map(&json!({"path": "src"}), dir.path()).unwrap();
        assert!(
            scoped.contains("Repository map (2 of 2 files shown):"),
            "{scoped}"
        );
        assert!(scoped.contains("src/main.rs (2 lines)"), "{scoped}");
        assert!(scoped.contains("struct App  (L1)"), "{scoped}");
        assert!(scoped.contains("fn start()  (L2)"), "{scoped}");
        assert!(scoped.contains("src/sub/worker.rs (1 line)"), "{scoped}");
        assert!(scoped.contains("fn work()  (L1)"), "{scoped}");
    }

    #[test]
    fn after_budget_excludes_matching_lines() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("a"), "hit\n".repeat(121) + "tail\n").unwrap();
        let out = exec_grep(&json!({"pattern":"hit","after":5,"limit":200}), dir.path()).unwrap();
        assert!(
            out.contains("122- tail") && !out.contains("capped at 120"),
            "{out}"
        );
    }

    #[test]
    fn grep_single_file_respects_glob_filter() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("example.txt"), "needle\n").unwrap();
        fs::write(dir.path().join("example.rs"), "needle\n").unwrap();

        let filtered_out = exec_grep(
            &json!({"pattern": "needle", "path": "example.txt", "glob": "*.rs"}),
            dir.path(),
        )
        .unwrap();
        assert!(filtered_out.starts_with("No files searched for 'needle'"));
        assert!(filtered_out.contains("excluded by glob"));

        let matched = exec_grep(
            &json!({"pattern": "needle", "path": "example.rs", "glob": "*.rs"}),
            dir.path(),
        )
        .unwrap();
        assert!(matched.contains("example.rs:1: needle"), "{matched}");
    }

    #[test]
    fn grep_distinguishes_unsearched_files_from_observed_misses() {
        let dir = tempfile::tempdir().unwrap();
        let mut binary = vec![b'a'; 8192];
        binary.extend_from_slice(b"\0needle");
        fs::write(dir.path().join("binary"), binary).unwrap();
        fs::write(dir.path().join("encoding"), b"\xffneedle").unwrap();
        fs::File::create(dir.path().join("large"))
            .unwrap()
            .set_len(MAX_GREP_FILE_BYTES + 1)
            .unwrap();
        let args = json!({"pattern": "needle"});
        let skipped = exec_grep(&args, dir.path()).unwrap();
        assert!(skipped.starts_with("No files searched"), "{skipped}");
        assert!(
            skipped.contains("1 over 8 MiB, 1 binary (NUL), 1 invalid UTF-8"),
            "{skipped}"
        );
        fs::write(dir.path().join("empty"), "").unwrap();
        let partial = exec_grep(&args, dir.path()).unwrap();
        assert!(
            partial.starts_with("No matches for 'needle' in 1 searched file(s)."),
            "{partial}"
        );
        assert!(partial.contains("files not searched"), "{partial}");
        assert!(
            partial.contains("directory scope excludes hidden entries"),
            "{partial}"
        );
    }

    #[test]
    fn grep_distinguishes_path_access_and_traversal_errors() {
        let dir = tempfile::tempdir().unwrap();
        let error =
            exec_grep(&json!({"pattern": "needle", "path": "missing"}), dir.path()).unwrap_err();
        assert!(error.to_string().contains("Cannot access grep path"));

        fs::write(dir.path().join(".ignore"), "[z-a]\n").unwrap();
        fs::write(dir.path().join("file"), "other\n").unwrap();
        let result = exec_grep(&json!({"pattern": "needle"}), dir.path()).unwrap();
        assert!(result.contains("1 searched file(s)"), "{result}");
        assert!(result.contains("traversal error(s)"), "{result}");
        let glob = exec_glob(&json!({"pattern":"*"}), dir.path()).unwrap();
        assert!(glob.contains("walk error"), "{glob}");
        let layout = directory_summary(dir.path(), false).unwrap();
        assert!(layout.contains("walk error"), "{layout}");
    }

    #[test]
    fn grep_reports_walk_cap_when_truncated() {
        let dir = tempfile::tempdir().unwrap();
        for i in 0..5 {
            fs::write(dir.path().join(format!("file_{i}.txt")), "other\n").unwrap();
        }
        let no_match =
            exec_grep_with_walk_cap(&json!({"pattern": "needle"}), dir.path(), 2).unwrap();
        assert!(
            no_match.contains("walk capped at 2 entries"),
            "expected walk cap notice on empty result, got: {no_match}"
        );

        for i in 0..5 {
            fs::write(dir.path().join(format!("file_{i}.txt")), "needle\n").unwrap();
        }
        let partial =
            exec_grep_with_walk_cap(&json!({"pattern": "needle", "limit": 1}), dir.path(), 2)
                .unwrap();
        assert!(partial.contains("limit 1 reached"), "{partial}");
        assert!(
            partial.contains("1 candidate file(s) not searched"),
            "{partial}"
        );
        assert!(
            partial.contains("walk capped at 2 entries"),
            "expected walk cap notice on partial result, got: {partial}"
        );
    }
}
