//! Zero-fork native Rust exploration tools (`glob`, `grep`, and `read` outline).
//!
//! Built directly on `ignore` + `globset` + `regex` so codebase exploration runs
//! in-process in milliseconds without spawning login shells.

use crate::agent::tools::resolve_path;
use anyhow::{Context, Result, ensure};
use globset::{GlobBuilder, GlobMatcher};
use ignore::WalkBuilder;
use regex::RegexBuilder;
use serde_json::Value;
use std::fs;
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
    let effective = if !normalized.contains('/') && !normalized.starts_with("**/") {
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

fn display_rel(path: &Path, root: &Path) -> String {
    let rel = path.strip_prefix(root).unwrap_or(path);
    rel.to_string_lossy().replace('\\', "/")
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
    let mut scanned = 0usize;
    let mut scan_capped = false;

    for entry in build_walker(&root, include_hidden).build() {
        let Ok(entry) = entry else { continue };
        if entry.depth() == 0 {
            continue;
        }
        scanned += 1;
        if scanned > MAX_WALK_FILES {
            scan_capped = true;
            break;
        }
        if !entry.file_type().is_some_and(|ft| ft.is_file()) {
            continue;
        }
        let rel = display_rel(entry.path(), &root);
        if matcher.is_match(&rel) {
            matches.push(rel);
        }
    }

    matches.sort();
    let total = matches.len();
    if total == 0 {
        let cap_note = if scan_capped {
            " (walk capped at 50k entries; narrow 'path')"
        } else {
            ""
        };
        return Ok(format!("No files matched '{pattern}'{cap_note}."));
    }
    let truncated = total > limit;
    if truncated {
        matches.truncate(limit);
    }
    let mut out = matches.join("\n");
    if truncated {
        out.push_str(&format!(
            "\n… ({} more matched; showing first {limit} of {total})",
            total - limit
        ));
    } else if scan_capped {
        out.push_str("\n… (walk capped at 50k entries; narrow 'path' for exhaustive search)");
    }
    Ok(out)
}

pub fn exec_grep(args: &Value, cwd: &Path) -> Result<String> {
    let pattern = args
        .get("pattern")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .context("grep requires a non-empty 'pattern'")?;
    let target = match args.get("path").and_then(Value::as_str) {
        Some(raw) if !raw.trim().is_empty() => resolve_path(cwd, raw),
        _ => cwd.to_path_buf(),
    };
    ensure!(target.exists(), "Path does not exist: {}", target.display());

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
        matches!(mode, "matches" | "files" | "count"),
        "grep 'mode' must be 'matches', 'files', or 'count'"
    );
    let context_lines = args
        .get("context")
        .and_then(Value::as_u64)
        .unwrap_or(0)
        .min(5) as usize;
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
    let base_root = if target.is_file() {
        files.push(target.clone());
        target.parent().unwrap_or(cwd).to_path_buf()
    } else {
        let include_hidden = args
            .get("glob")
            .and_then(Value::as_str)
            .is_some_and(should_include_hidden);
        let mut scanned = 0usize;
        for entry in build_walker(&target, include_hidden).build() {
            let Ok(entry) = entry else { continue };
            if entry.depth() == 0 {
                continue;
            }
            scanned += 1;
            if scanned > MAX_WALK_FILES {
                break;
            }
            if !entry.file_type().is_some_and(|ft| ft.is_file()) {
                continue;
            }
            let p = entry.into_path();
            if let Some(ref filter) = file_filter {
                let rel = display_rel(&p, &target);
                if !filter.is_match(&rel) {
                    continue;
                }
            }
            files.push(p);
        }
        files.sort();
        target.clone()
    };

    let mut out_lines: Vec<String> = Vec::new();
    let mut total_matches = 0usize;
    let mut matched_files = 0usize;
    let mut hit_limit = false;

    'files: for file in &files {
        let Ok(meta) = fs::metadata(file) else {
            continue;
        };
        if meta.len() == 0 || meta.len() > MAX_GREP_FILE_BYTES {
            continue;
        }
        let Ok(bytes) = fs::read(file) else {
            continue;
        };
        // Skip binary files quickly by inspecting the leading 8 KiB for NUL.
        if bytes[..bytes.len().min(8192)].contains(&0) {
            continue;
        }
        let Ok(text) = std::str::from_utf8(&bytes) else {
            continue;
        };
        if !text.lines().any(|line| re.is_match(line)) {
            continue;
        }
        matched_files += 1;
        let rel = if target.is_file() {
            display_rel(file, cwd)
        } else {
            display_rel(file, &base_root)
        };

        match mode {
            "files" => {
                out_lines.push(rel);
                if out_lines.len() >= limit {
                    hit_limit = true;
                    break 'files;
                }
            }
            "count" => {
                let count = text.lines().filter(|l| re.is_match(l)).count();
                total_matches += count;
                out_lines.push(format!("{rel}: {count}"));
                if out_lines.len() >= limit {
                    hit_limit = true;
                    break 'files;
                }
            }
            _ => {
                let lines: Vec<&str> = text.lines().collect();
                let mut last_printed: Option<usize> = None;
                for (idx, line) in lines.iter().enumerate() {
                    if !re.is_match(line) {
                        continue;
                    }
                    total_matches += 1;
                    let start = idx.saturating_sub(context_lines);
                    let end = (idx + context_lines + 1).min(lines.len());
                    if let Some(prev) = last_printed
                        && start > prev + 1
                        && context_lines > 0
                    {
                        out_lines.push("--".into());
                    }
                    for (j, l) in lines.iter().enumerate().take(end).skip(start) {
                        if last_printed.is_some_and(|p| j <= p) {
                            continue;
                        }
                        let sep = if j == idx || (j > idx && re.is_match(l)) {
                            ':'
                        } else {
                            '-'
                        };
                        out_lines.push(format!(
                            "{rel}:{}{sep} {}",
                            j + 1,
                            trim_line(l, MAX_GREP_LINE_CHARS)
                        ));
                        last_printed = Some(j);
                    }
                    if total_matches >= limit {
                        hit_limit = true;
                        break 'files;
                    }
                }
            }
        }
    }

    if out_lines.is_empty() {
        return Ok(format!("No matches for '{pattern}'."));
    }
    let mut result = out_lines.join("\n");
    if hit_limit {
        result.push_str(&format!(
            "\n… (limit {limit} reached across {matched_files} file(s); narrow 'path', 'glob', or raise 'limit')"
        ));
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
    let mut in_fence = false;
    for (idx, line) in text.lines().enumerate() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if is_md {
            if trimmed.starts_with("```") || trimmed.starts_with("~~~") {
                in_fence = !in_fence;
                continue;
            }
            if !in_fence && trimmed.starts_with('#') {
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

fn is_declaration_line(trimmed: &str, ext: &str) -> bool {
    if trimmed.starts_with("//") || trimmed.starts_with('#') || trimmed.starts_with('*') {
        return false;
    }
    match ext {
        "rs" => {
            let s = trimmed
                .strip_prefix("pub(crate) ")
                .or_else(|| trimmed.strip_prefix("pub(super) "))
                .or_else(|| trimmed.strip_prefix("pub "))
                .unwrap_or(trimmed);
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
        assert_eq!(files, "a.rs\nb.rs");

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
}
