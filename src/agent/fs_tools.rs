//! Zero-fork native Rust exploration tools (`glob`, `grep`, and `read` outline).
//!
//! Built directly on `ignore` + `globset` + `regex` so codebase exploration runs
//! in-process in milliseconds without spawning login shells.

use crate::agent::tools::resolve_path;
use anyhow::{Context, Result, ensure};

#[path = "grep.rs"]
mod grep;
#[path = "repomap.rs"]
mod repomap;
use globset::{GlobBuilder, GlobMatcher};
pub use grep::exec_grep;
use ignore::WalkBuilder;
pub(super) use repomap::top_level;
use serde_json::Value;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};

const DEFAULT_GLOB_LIMIT: usize = 100;
const MAX_GLOB_LIMIT: usize = 500;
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

    let mut map = match raw_path {
        None => repomap::build_dir_tree(cwd)?,
        Some(scope) => repomap::build_repo_map(cwd, scope, max_files)?,
    };
    let root = raw_path
        .map(|scope| crate::agent::tools::resolve_path(cwd, scope))
        .unwrap_or_else(|| cwd.to_owned());
    if root.is_dir() {
        let entries = top_level(&root);
        if !entries.is_empty() {
            map.insert_str(0, &format!("Top level: {entries}\n"));
        }
    }
    Ok(map)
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

        fs::create_dir(dir.path().join("docs")).unwrap();
        fs::create_dir(dir.path().join("target")).unwrap();
        fs::write(dir.path().join("docs/HANDBOOK.md"), "guide").unwrap();
        let skeleton = exec_repo_map(&json!({}), dir.path()).unwrap();
        assert!(skeleton.contains("Top level: docs/, src/"));
        assert!(!skeleton.contains("target/"));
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
}
