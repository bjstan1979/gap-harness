//! Repository map: lightweight lexical symbol index and nested module layout skeleton.
//!
//! - Zero-dependency lexical scanners for 10 source language families skip comments,
//!   string literals, and function bodies without bundling C parser state tables.
//! - Python decorators (`@dataclass`, `@property`, `@pytest.fixture`) stay transparent.
//! - Root-level files are grouped under `./` rather than appearing as fake module
//!   directories (e.g. `cron_eval.py/`).
//! - Skipped files (oversize, binary, unreadable, unsupported, 0 symbols) do not
//!   consume `max_files` quota.
//! - Non-source directories fall back cleanly to all visible files (including
//!   Markdown heading outlines).

use crate::agent::tools::resolve_path;
use anyhow::{Result, ensure};
use ignore::WalkBuilder;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

pub(super) const DEFAULT_MAX_FILES: usize = 60;
pub(super) const MAX_FILES_CAP: usize = 200;
const MAX_SYMBOLS_PER_FILE: usize = 100;
const MAX_OUTPUT_CHARS: usize = 12_000;
const MAX_DIR_TREE_CHARS: usize = 9_000;
pub(super) const MAX_FILE_BYTES: usize = 512 * 1024;
use super::{MAX_WALK_FILES, display_rel, read_limited};
const MAX_DEPTH: u32 = 1;

struct WalkResult {
    files: Vec<(String, PathBuf)>,
    scan_capped: bool,
    walk_errors: usize,
}

fn build_walker(target: &Path) -> WalkBuilder {
    let mut wb = WalkBuilder::new(target);
    wb.hidden(true)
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
                    ".git"
                        | "node_modules"
                        | "__pycache__"
                        | ".venv"
                        | "venv"
                        | ".pytest_cache"
                        | ".mypy_cache"
                        | ".ruff_cache"
                        | "target"
                        | "dist"
                        | "build"
                        | ".next"
                        | ".nuxt"
                        | ".cache"
                        | "coverage"
                        | ".tox"
                        | "vendor"
                ))
        });
    wb
}

/// Bounded orientation independent of the symbol index. Keep filenames on
/// one line even when the filesystem allows control characters.
pub(in crate::agent) fn top_level(root: &Path) -> String {
    let mut entries = Vec::new();
    let mut partial = false;
    for item in build_walker(root)
        .max_depth(Some(1))
        .build()
        .skip(1)
        .take(257)
    {
        let Ok(entry) = item else {
            partial = true;
            continue;
        };
        let dir = entry.file_type().is_some_and(|t| t.is_dir());
        let name = entry.file_name().to_string_lossy();
        if name.len() > 120 {
            partial = true;
            continue;
        }
        entries.push((
            !dir,
            format!("{}{}", name.escape_debug(), if dir { "/" } else { "" }),
        ));
    }
    entries.sort();
    let mut line = String::new();
    for (i, (_, name)) in entries.into_iter().enumerate() {
        if i >= 32 || line.len() + name.len() > 600 {
            partial = true;
            break;
        }
        if !line.is_empty() {
            line.push_str(", ");
        }
        line.push_str(&name);
    }
    if partial {
        line.push_str(" … (partial)");
    }
    line
}

fn list_files(root: &Path, target: &Path) -> WalkResult {
    if target.is_file() {
        return WalkResult {
            files: vec![(display_rel(target, root), target.to_path_buf())],
            scan_capped: false,
            walk_errors: 0,
        };
    }

    let mut files = Vec::new();
    let mut has_code = false;
    let (scan_capped, walk_errors) =
        super::walk_files(build_walker(target), MAX_WALK_FILES, |abs| {
            let rel = display_rel(&abs, root);
            let code = supports_symbols(&rel);
            if code && !has_code {
                files.clear();
                has_code = true;
            }
            if code || !has_code {
                files.push((rel, abs));
            }
        });
    files.sort_by(|a, b| a.0.cmp(&b.0));

    WalkResult {
        files,
        scan_capped,
        walk_errors,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Lang {
    Rust,
    Python,
    TypeScript,
    JavaScript,
    Go,
    Java,
    C,
    Cpp,
    Ruby,
    Php,
}

fn language_for(path: &str) -> Option<Lang> {
    let ext = Path::new(path).extension()?.to_str()?.to_ascii_lowercase();
    Some(match ext.as_str() {
        "rs" => Lang::Rust,
        "py" | "pyi" => Lang::Python,
        "ts" | "mts" | "cts" | "tsx" => Lang::TypeScript,
        "js" | "jsx" | "mjs" | "cjs" => Lang::JavaScript,
        "go" => Lang::Go,
        "java" => Lang::Java,
        "c" | "h" => Lang::C,
        "cpp" | "cc" | "cxx" | "hpp" | "hh" | "hxx" => Lang::Cpp,
        "rb" => Lang::Ruby,
        "php" => Lang::Php,
        _ => return None,
    })
}

/// Whether `path` has a built-in lexical symbol scanner.
pub(super) fn supports_symbols(path: &str) -> bool {
    language_for(path).is_some()
}

fn is_markdown(path: &str) -> bool {
    Path::new(path)
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| matches!(e.to_ascii_lowercase().as_str(), "md" | "markdown"))
}

fn fold_ws(s: &str) -> String {
    s.split_whitespace().collect::<Vec<&str>>().join(" ")
}

pub(super) struct Declaration {
    pub name: String,
    pub line: usize,
    pub signature: String,
    pub depth: u32,
}

// ---------------------------------------------------------------------------
// Unified lightweight token scanner for brace-delimited languages.
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TokKind {
    Ident,
    Punct(u8),
    StringLit,
    Other,
}

#[derive(Debug, Clone, Copy)]
struct Tok {
    kind: TokKind,
    start: usize,
    end: usize,
    line: usize,
}

impl Tok {
    fn text(self, source: &str) -> &str {
        &source[self.start..self.end]
    }
    fn is_ident(self, source: &str, kw: &str) -> bool {
        self.kind == TokKind::Ident && self.text(source) == kw
    }
    fn is_punct(self, ch: u8) -> bool {
        self.kind == TokKind::Punct(ch)
    }
}

fn is_ident_start(b: u8) -> bool {
    b.is_ascii_alphabetic() || b == b'_' || b >= 0x80
}

fn is_ident_cont(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b >= 0x80
}

fn advance_newlines(bytes: &[u8], from: usize, to: usize, line: &mut usize) {
    for &b in &bytes[from..to] {
        if b == b'\n' {
            *line += 1;
        }
    }
}

/// Skip a Rust raw string (`r"..."`, `r#"..."#`, `br#"..."#`, `cr#"..."#`) if present.
fn try_skip_rust_raw_string(bytes: &[u8], start: usize) -> Option<usize> {
    let mut i = start;
    if matches!(bytes.get(i), Some(b'b' | b'c')) && bytes.get(i + 1) == Some(&b'r') {
        i += 2;
    } else if bytes.get(i) == Some(&b'r') {
        i += 1;
    } else {
        return None;
    }
    let hash_start = i;
    while bytes.get(i) == Some(&b'#') {
        i += 1;
    }
    let hashes = i - hash_start;
    if bytes.get(i) != Some(&b'"') {
        return None;
    }
    i += 1;
    while i < bytes.len() {
        if bytes[i] == b'"' {
            let mut k = 0;
            while k < hashes && bytes.get(i + 1 + k) == Some(&b'#') {
                k += 1;
            }
            if k == hashes {
                return Some(i + 1 + hashes);
            }
        }
        i += 1;
    }
    Some(bytes.len())
}

/// Skip a Rust char literal (`'a'`, `'\n'`, `'\u{1234}'`) without swallowing lifetimes (`'a`).
fn try_skip_rust_char_lit(source: &str, start: usize) -> Option<usize> {
    let bytes = source.as_bytes();
    if bytes.get(start) != Some(&b'\'') {
        return None;
    }
    let i = start + 1;
    if i >= bytes.len() {
        return None;
    }
    if bytes[i] == b'\\' {
        let mut j = i + 2;
        while j < bytes.len() && bytes[j] != b'\'' && bytes[j] != b'\n' && j - start <= 12 {
            j += 1;
        }
        return (bytes.get(j) == Some(&b'\'')).then_some(j + 1);
    }
    let ch = source[i..].chars().next()?;
    let after = i + ch.len_utf8();
    (ch != '\n' && bytes.get(after) == Some(&b'\'')).then_some(after + 1)
}

fn skip_quoted(bytes: &[u8], start: usize, quote: u8, allow_escape: bool) -> usize {
    let mut i = start + 1;
    while i < bytes.len() {
        if allow_escape && bytes[i] == b'\\' {
            i = (i + 2).min(bytes.len());
            continue;
        }
        if bytes[i] == quote {
            return i + 1;
        }
        i += 1;
    }
    bytes.len()
}

/// Skip a JS/TS template literal `` `...${expr}...` `` handling nested template/braces.
fn skip_template_literal(bytes: &[u8], start: usize) -> usize {
    let mut i = start + 1;
    while i < bytes.len() {
        if bytes[i] == b'\\' {
            i = (i + 2).min(bytes.len());
            continue;
        }
        if bytes[i] == b'`' {
            return i + 1;
        }
        if bytes[i] == b'$' && bytes.get(i + 1) == Some(&b'{') {
            i += 2;
            let mut depth = 1usize;
            while i < bytes.len() && depth > 0 {
                match bytes[i] {
                    b'\\' => i = (i + 2).min(bytes.len()),
                    b'"' | b'\'' => i = skip_quoted(bytes, i, bytes[i], true),
                    b'`' => i = skip_template_literal(bytes, i),
                    b'{' => {
                        depth += 1;
                        i += 1;
                    }
                    b'}' => {
                        depth -= 1;
                        i += 1;
                    }
                    _ => i += 1,
                }
            }
            continue;
        }
        i += 1;
    }
    bytes.len()
}

fn tokenize_brace_lang(source: &str, lang: Lang) -> Vec<Tok> {
    let bytes = source.as_bytes();
    let mut toks = Vec::with_capacity(bytes.len() / 6);
    let mut i = 0;
    let mut line = 1usize;
    let mut at_line_start = true;

    while i < bytes.len() {
        let b = bytes[i];
        if b == b'\n' {
            line += 1;
            at_line_start = true;
            i += 1;
            continue;
        }
        if b.is_ascii_whitespace() {
            i += 1;
            continue;
        }
        // Line comments: `//` (all brace langs) and `#` (PHP, or C/C++ preprocessor directives).
        if b == b'/' && bytes.get(i + 1) == Some(&b'/') {
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        if b == b'#' {
            if lang == Lang::Php && bytes.get(i + 1) != Some(&b'[') {
                while i < bytes.len() && bytes[i] != b'\n' {
                    i += 1;
                }
                continue;
            }
            if matches!(lang, Lang::C | Lang::Cpp) && at_line_start {
                while i < bytes.len() {
                    if bytes[i] == b'\\' && bytes.get(i + 1) == Some(&b'\n') {
                        line += 1;
                        i += 2;
                        continue;
                    }
                    if bytes[i] == b'\n' {
                        break;
                    }
                    i += 1;
                }
                continue;
            }
        }
        // Block comments `/* ... */` (nested in Rust).
        if b == b'/' && bytes.get(i + 1) == Some(&b'*') {
            let mut j = i + 2;
            let mut depth = 1usize;
            while j < bytes.len() && depth > 0 {
                if bytes[j] == b'\n' {
                    line += 1;
                    j += 1;
                } else if lang == Lang::Rust && bytes[j] == b'/' && bytes.get(j + 1) == Some(&b'*')
                {
                    depth += 1;
                    j += 2;
                } else if bytes[j] == b'*' && bytes.get(j + 1) == Some(&b'/') {
                    depth -= 1;
                    j += 2;
                } else {
                    j += 1;
                }
            }
            i = j;
            at_line_start = false;
            continue;
        }
        // Rust raw strings `r#"..."#`.
        if lang == Lang::Rust
            && let Some(end) = try_skip_rust_raw_string(bytes, i)
        {
            let tok_line = line;
            advance_newlines(bytes, i, end, &mut line);
            toks.push(Tok {
                kind: TokKind::StringLit,
                start: i,
                end,
                line: tok_line,
            });
            i = end;
            at_line_start = false;
            continue;
        }
        // Quoted strings & char literals.
        if b == b'"' {
            let tok_line = line;
            let end = skip_quoted(bytes, i, b'"', true);
            advance_newlines(bytes, i, end, &mut line);
            toks.push(Tok {
                kind: TokKind::StringLit,
                start: i,
                end,
                line: tok_line,
            });
            i = end;
            at_line_start = false;
            continue;
        }
        if b == b'\'' {
            if lang == Lang::Rust {
                if let Some(end) = try_skip_rust_char_lit(source, i) {
                    toks.push(Tok {
                        kind: TokKind::StringLit,
                        start: i,
                        end,
                        line,
                    });
                    i = end;
                } else {
                    toks.push(Tok {
                        kind: TokKind::Punct(b'\''),
                        start: i,
                        end: i + 1,
                        line,
                    });
                    i += 1;
                }
            } else {
                let tok_line = line;
                let end = skip_quoted(bytes, i, b'\'', true);
                advance_newlines(bytes, i, end, &mut line);
                toks.push(Tok {
                    kind: TokKind::StringLit,
                    start: i,
                    end,
                    line: tok_line,
                });
                i = end;
            }
            at_line_start = false;
            continue;
        }
        if b == b'`' && matches!(lang, Lang::Go | Lang::JavaScript | Lang::TypeScript) {
            let tok_line = line;
            let end = if lang == Lang::Go {
                skip_quoted(bytes, i, b'`', false)
            } else {
                skip_template_literal(bytes, i)
            };
            advance_newlines(bytes, i, end, &mut line);
            toks.push(Tok {
                kind: TokKind::StringLit,
                start: i,
                end,
                line: tok_line,
            });
            i = end;
            at_line_start = false;
            continue;
        }
        // PHP `$var` stays opaque so variable names never collide with declarations.
        if lang == Lang::Php && b == b'$' {
            let start = i;
            i += 1;
            while i < bytes.len() && is_ident_cont(bytes[i]) {
                i += 1;
            }
            toks.push(Tok {
                kind: TokKind::Other,
                start,
                end: i,
                line,
            });
            at_line_start = false;
            continue;
        }
        if is_ident_start(b) {
            let start = i;
            i += 1;
            while i < bytes.len() && is_ident_cont(bytes[i]) {
                i += 1;
            }
            toks.push(Tok {
                kind: TokKind::Ident,
                start,
                end: i,
                line,
            });
            at_line_start = false;
            continue;
        }
        if b.is_ascii_digit() {
            let start = i;
            i += 1;
            while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                i += 1;
            }
            toks.push(Tok {
                kind: TokKind::Other,
                start,
                end: i,
                line,
            });
            at_line_start = false;
            continue;
        }
        toks.push(Tok {
            kind: TokKind::Punct(b),
            start: i,
            end: i + 1,
            line,
        });
        i += 1;
        at_line_start = false;
    }

    toks
}

/// Given `toks[idx]` is `open`, returns the index of its matching `close` (if found).
fn find_matching(toks: &[Tok], idx: usize, open: u8, close: u8) -> Option<usize> {
    if !toks.get(idx)?.is_punct(open) {
        return None;
    }
    let mut depth = 1usize;
    let mut i = idx + 1;
    while i < toks.len() {
        if toks[i].is_punct(open) {
            depth += 1;
        } else if toks[i].is_punct(close) {
            depth -= 1;
            if depth == 0 {
                return Some(i);
            }
        }
        i += 1;
    }
    None
}

fn skip_balanced(toks: &[Tok], idx: usize, open: u8, close: u8) -> usize {
    find_matching(toks, idx, open, close).map_or(toks.len(), |end| end + 1)
}

fn skip_angles(toks: &[Tok], idx: usize) -> usize {
    if !toks.get(idx).is_some_and(|t| t.is_punct(b'<')) {
        return idx;
    }
    let mut depth = 1usize;
    let mut i = idx + 1;
    while i < toks.len() {
        if toks[i].is_punct(b'<') {
            depth += 1;
        } else if toks[i].is_punct(b'>') {
            depth -= 1;
            if depth == 0 {
                return i + 1;
            }
        } else if toks[i].is_punct(b'{') || toks[i].is_punct(b';') {
            return idx;
        }
        i += 1;
    }
    idx
}

fn skip_to_stmt_end(toks: &[Tok], mut i: usize) -> usize {
    while i < toks.len() {
        if toks[i].is_punct(b';') {
            return i + 1;
        }
        if toks[i].is_punct(b'{') {
            return skip_balanced(toks, i, b'{', b'}');
        }
        if toks[i].is_punct(b'(') {
            i = skip_balanced(toks, i, b'(', b')');
            continue;
        }
        if toks[i].is_punct(b'[') {
            i = skip_balanced(toks, i, b'[', b']');
            continue;
        }
        i += 1;
    }
    toks.len()
}

fn slice_source<'a>(source: &'a str, toks: &[Tok], start: usize, end_excl: usize) -> &'a str {
    if start >= end_excl || end_excl > toks.len() {
        return "";
    }
    &source[toks[start].start..toks[end_excl - 1].end]
}

// ---------------------------------------------------------------------------
// Rust lexical declaration extractor.
// ---------------------------------------------------------------------------

fn walk_rust(
    source: &str,
    toks: &[Tok],
    depth: u32,
    visit: &mut impl FnMut(Declaration) -> bool,
) -> bool {
    let mut i = 0;
    while i < toks.len() {
        // Attributes: `#[...]` or `#![...]`.
        if toks[i].is_punct(b'#') {
            let bracket = if toks.get(i + 1).is_some_and(|t| t.is_punct(b'!')) {
                i + 2
            } else {
                i + 1
            };
            if toks.get(bracket).is_some_and(|t| t.is_punct(b'[')) {
                i = skip_balanced(toks, bracket, b'[', b']');
                continue;
            }
        }
        // Visibility & item prefixes.
        if toks[i].is_ident(source, "pub") {
            i += 1;
            if toks.get(i).is_some_and(|t| t.is_punct(b'(')) {
                i = skip_balanced(toks, i, b'(', b')');
            }
            continue;
        }
        if toks[i].is_ident(source, "default")
            || toks[i].is_ident(source, "async")
            || toks[i].is_ident(source, "unsafe")
        {
            i += 1;
            continue;
        }
        if toks[i].is_ident(source, "const")
            && toks.get(i + 1).is_some_and(|t| {
                t.is_ident(source, "fn")
                    || t.is_ident(source, "unsafe")
                    || t.is_ident(source, "extern")
            })
        {
            i += 1;
            continue;
        }
        if toks[i].is_ident(source, "extern") {
            let mut j = i + 1;
            if toks.get(j).is_some_and(|t| t.kind == TokKind::StringLit) {
                j += 1;
            }
            if toks.get(j).is_some_and(|t| t.is_punct(b'{')) {
                if let Some(end) = find_matching(toks, j, b'{', b'}') {
                    if !walk_rust(source, &toks[j + 1..end], depth, visit) {
                        return false;
                    }
                    i = end + 1;
                    continue;
                }
            }
            if toks
                .get(j)
                .is_some_and(|t| t.is_ident(source, "fn") || t.is_ident(source, "unsafe"))
            {
                i = j;
                continue;
            }
            i = skip_to_stmt_end(toks, i);
            continue;
        }

        if toks[i].is_ident(source, "fn") {
            let line = toks[i].line;
            let Some(name_tok) = toks.get(i + 1).filter(|t| t.kind == TokKind::Ident) else {
                i += 1;
                continue;
            };
            let name = name_tok.text(source).to_owned();
            let mut j = skip_angles(toks, i + 2);
            let params = if let Some(rp) = find_matching(toks, j, b'(', b')') {
                let s = &source[toks[j].start..toks[rp].end];
                j = rp + 1;
                s
            } else {
                ""
            };
            let mut ret = "";
            if toks.get(j).is_some_and(|t| t.is_punct(b'-'))
                && toks.get(j + 1).is_some_and(|t| t.is_punct(b'>'))
            {
                j += 2;
                let ret_start = j;
                while j < toks.len()
                    && !toks[j].is_punct(b'{')
                    && !toks[j].is_punct(b';')
                    && !toks[j].is_ident(source, "where")
                {
                    if toks[j].is_punct(b'(') {
                        j = skip_balanced(toks, j, b'(', b')');
                    } else if toks[j].is_punct(b'[') {
                        j = skip_balanced(toks, j, b'[', b']');
                    } else if toks[j].is_punct(b'<') {
                        let next = skip_angles(toks, j);
                        j = if next == j { j + 1 } else { next };
                    } else {
                        j += 1;
                    }
                }
                ret = slice_source(source, toks, ret_start, j).trim();
            }
            let sig = if ret.is_empty() {
                fold_ws(&format!("fn {name}{params}"))
            } else {
                fold_ws(&format!("fn {name}{params} -> {ret}"))
            };
            if !visit(Declaration {
                name,
                line,
                signature: sig,
                depth,
            }) {
                return false;
            }
            i = skip_to_stmt_end(toks, j);
            continue;
        }

        if toks[i].is_ident(source, "impl") {
            let line = toks[i].line;
            let mut j = skip_angles(toks, i + 1);
            if toks.get(j).is_some_and(|t| t.is_punct(b'!')) {
                j += 1;
            }
            let head_start = j;
            let mut for_idx = None;
            while j < toks.len()
                && !toks[j].is_punct(b'{')
                && !toks[j].is_punct(b';')
                && !toks[j].is_ident(source, "where")
            {
                if toks[j].is_ident(source, "for") && for_idx.is_none() {
                    for_idx = Some(j);
                    j += 1;
                } else if toks[j].is_punct(b'<') {
                    let next = skip_angles(toks, j);
                    j = if next == j { j + 1 } else { next };
                } else if toks[j].is_punct(b'(') {
                    j = skip_balanced(toks, j, b'(', b')');
                } else if toks[j].is_punct(b'[') {
                    j = skip_balanced(toks, j, b'[', b']');
                } else {
                    j += 1;
                }
            }
            let (sig, name) = if let Some(fi) = for_idx {
                let tr = slice_source(source, toks, head_start, fi).trim();
                let ty = slice_source(source, toks, fi + 1, j).trim();
                (fold_ws(&format!("impl {tr} for {ty}")), fold_ws(ty))
            } else {
                let ty = slice_source(source, toks, head_start, j).trim();
                (fold_ws(&format!("impl {ty}")), fold_ws(ty))
            };
            if !name.is_empty()
                && !visit(Declaration {
                    name,
                    line,
                    signature: sig,
                    depth,
                })
            {
                return false;
            }
            while j < toks.len() && !toks[j].is_punct(b'{') && !toks[j].is_punct(b';') {
                j += 1;
            }
            if toks.get(j).is_some_and(|t| t.is_punct(b'{')) {
                if let Some(end) = find_matching(toks, j, b'{', b'}') {
                    if !walk_rust(source, &toks[j + 1..end], depth + 1, visit) {
                        return false;
                    }
                    i = end + 1;
                    continue;
                }
            }
            i = skip_to_stmt_end(toks, j);
            continue;
        }

        if let Some(kw) = ["struct", "enum", "trait", "mod", "type", "const", "static"]
            .into_iter()
            .find(|&kw| toks[i].is_ident(source, kw))
        {
            let line = toks[i].line;
            if let Some(name_tok) = toks.get(i + 1).filter(|t| t.kind == TokKind::Ident) {
                let name = name_tok.text(source).to_owned();
                if !visit(Declaration {
                    signature: format!("{kw} {name}"),
                    name,
                    line,
                    depth,
                }) {
                    return false;
                }
                let mut j = i + 2;
                if matches!(kw, "trait" | "mod") {
                    while j < toks.len() && !toks[j].is_punct(b'{') && !toks[j].is_punct(b';') {
                        j += 1;
                    }
                    if toks.get(j).is_some_and(|t| t.is_punct(b'{')) {
                        if let Some(end) = find_matching(toks, j, b'{', b'}') {
                            if !walk_rust(source, &toks[j + 1..end], depth + 1, visit) {
                                return false;
                            }
                            i = end + 1;
                            continue;
                        }
                    }
                }
                i = skip_to_stmt_end(toks, j);
                continue;
            }
        }

        if toks[i].is_ident(source, "macro_rules")
            && toks.get(i + 1).is_some_and(|t| t.is_punct(b'!'))
            && let Some(name_tok) = toks.get(i + 2).filter(|t| t.kind == TokKind::Ident)
        {
            let line = toks[i].line;
            let name = name_tok.text(source).to_owned();
            if !visit(Declaration {
                signature: format!("macro_rules! {name}"),
                name,
                line,
                depth,
            }) {
                return false;
            }
            i = skip_to_stmt_end(toks, i + 3);
            continue;
        }

        i = skip_to_stmt_end(toks, i);
    }
    true
}

// ---------------------------------------------------------------------------
// TypeScript / JavaScript lexical declaration extractor.
// ---------------------------------------------------------------------------

fn is_control_keyword(s: &str) -> bool {
    matches!(
        s,
        "if" | "else"
            | "for"
            | "while"
            | "do"
            | "switch"
            | "case"
            | "catch"
            | "try"
            | "finally"
            | "return"
            | "throw"
            | "new"
            | "delete"
            | "typeof"
            | "void"
            | "await"
            | "yield"
            | "sizeof"
            | "decltype"
            | "alignof"
            | "synchronized"
    )
}

fn looks_like_js_fn_expr(source: &str, toks: &[Tok], mut i: usize) -> bool {
    if toks.get(i).is_some_and(|t| t.is_ident(source, "async")) {
        i += 1;
    }
    if toks.get(i).is_some_and(|t| t.is_ident(source, "function")) {
        return true;
    }
    // Single-param arrow: `x => ...`
    if toks.get(i).is_some_and(|t| t.kind == TokKind::Ident)
        && toks.get(i + 1).is_some_and(|t| t.is_punct(b'='))
        && toks.get(i + 2).is_some_and(|t| t.is_punct(b'>'))
    {
        return true;
    }
    // Optional TS type params `<T>(...) =>` or `(...) [: Ret] =>`
    i = skip_angles(toks, i);
    if toks.get(i).is_some_and(|t| t.is_punct(b'(')) {
        let mut j = skip_balanced(toks, i, b'(', b')');
        if toks.get(j).is_some_and(|t| t.is_punct(b':')) {
            j += 1;
            while j < toks.len()
                && !(toks[j].is_punct(b'=') && toks.get(j + 1).is_some_and(|t| t.is_punct(b'>')))
                && !toks[j].is_punct(b';')
                && !toks[j].is_punct(b'{')
            {
                j += 1;
            }
        }
        return toks.get(j).is_some_and(|t| t.is_punct(b'='))
            && toks.get(j + 1).is_some_and(|t| t.is_punct(b'>'));
    }
    false
}

fn skip_js_statement(toks: &[Tok], mut i: usize) -> usize {
    let start_line = toks.get(i).map_or(0, |t| t.line);
    while i < toks.len() {
        if toks[i].is_punct(b';') {
            return i + 1;
        }
        if toks[i].is_punct(b'{') {
            return skip_balanced(toks, i, b'{', b'}');
        }
        if toks[i].is_punct(b'(') {
            i = skip_balanced(toks, i, b'(', b')');
            continue;
        }
        if toks[i].is_punct(b'[') {
            i = skip_balanced(toks, i, b'[', b']');
            continue;
        }
        if i > 0 && toks[i].line > start_line && toks[i - 1].kind != TokKind::Punct(b',') {
            // ASI fallback only if we are not continuing an operator.
            if !matches!(
                toks[i - 1].kind,
                TokKind::Punct(b'=' | b':' | b'+' | b'-' | b'*' | b'/' | b'&' | b'|' | b'?' | b'.')
            ) {
                return i;
            }
        }
        i += 1;
    }
    toks.len()
}

fn walk_ts_js(
    source: &str,
    toks: &[Tok],
    depth: u32,
    visit: &mut impl FnMut(Declaration) -> bool,
) -> bool {
    let mut i = 0;
    while i < toks.len() {
        // Decorators `@dec` / `@dec(...)`.
        if toks[i].is_punct(b'@') {
            i += 1;
            while i < toks.len() && (toks[i].kind == TokKind::Ident || toks[i].is_punct(b'.')) {
                i += 1;
            }
            if toks.get(i).is_some_and(|t| t.is_punct(b'(')) {
                i = skip_balanced(toks, i, b'(', b')');
            }
            continue;
        }
        if [
            "export",
            "default",
            "declare",
            "abstract",
            "async",
            "public",
            "private",
            "protected",
            "static",
            "readonly",
            "override",
            "accessor",
            "get",
            "set",
        ]
        .into_iter()
        .any(|kw| toks[i].is_ident(source, kw))
        {
            // Keep `get()` / `set()` when used directly as method names inside a class.
            if depth > 0
                && (toks[i].is_ident(source, "get") || toks[i].is_ident(source, "set"))
                && toks.get(i + 1).is_some_and(|t| t.is_punct(b'('))
            {
                // Fall through to class member handling.
            } else {
                i += 1;
                continue;
            }
        }

        if toks[i].is_ident(source, "function") {
            let line = toks[i].line;
            let mut j = i + 1;
            if toks.get(j).is_some_and(|t| t.is_punct(b'*')) {
                j += 1;
            }
            if let Some(name_tok) = toks.get(j).filter(|t| t.kind == TokKind::Ident) {
                let name = name_tok.text(source).to_owned();
                if !visit(Declaration {
                    signature: format!("fn {name}"),
                    name,
                    line,
                    depth,
                }) {
                    return false;
                }
                i = skip_to_stmt_end(toks, j + 1);
                continue;
            }
        }

        if let Some(kw) = ["class", "interface", "namespace", "module"]
            .into_iter()
            .find(|&kw| toks[i].is_ident(source, kw))
        {
            let line = toks[i].line;
            if let Some(name_tok) = toks.get(i + 1).filter(|t| t.kind == TokKind::Ident) {
                let name = name_tok.text(source).to_owned();
                if !visit(Declaration {
                    signature: format!("{kw} {name}"),
                    name,
                    line,
                    depth,
                }) {
                    return false;
                }
                let mut j = i + 2;
                while j < toks.len() && !toks[j].is_punct(b'{') && !toks[j].is_punct(b';') {
                    j += 1;
                }
                if toks.get(j).is_some_and(|t| t.is_punct(b'{')) {
                    if let Some(end) = find_matching(toks, j, b'{', b'}') {
                        if !walk_ts_js(source, &toks[j + 1..end], depth + 1, visit) {
                            return false;
                        }
                        i = end + 1;
                        continue;
                    }
                }
                i = skip_to_stmt_end(toks, j);
                continue;
            }
        }

        if toks[i].is_ident(source, "enum")
            && let Some(name_tok) = toks.get(i + 1).filter(|t| t.kind == TokKind::Ident)
        {
            let line = toks[i].line;
            let name = name_tok.text(source).to_owned();
            if !visit(Declaration {
                signature: format!("enum {name}"),
                name,
                line,
                depth,
            }) {
                return false;
            }
            i = skip_to_stmt_end(toks, i + 2);
            continue;
        }

        if toks[i].is_ident(source, "type")
            && let Some(name_tok) = toks.get(i + 1).filter(|t| t.kind == TokKind::Ident)
        {
            let after_name = skip_angles(toks, i + 2);
            if toks.get(after_name).is_some_and(|t| t.is_punct(b'=')) {
                let line = toks[i].line;
                let name = name_tok.text(source).to_owned();
                if !visit(Declaration {
                    signature: format!("type {name}"),
                    name,
                    line,
                    depth,
                }) {
                    return false;
                }
                i = skip_js_statement(toks, after_name + 1);
                continue;
            }
        }

        if depth == 0
            && (toks[i].is_ident(source, "const")
                || toks[i].is_ident(source, "let")
                || toks[i].is_ident(source, "var"))
        {
            let line = toks[i].line;
            if let Some(name_tok) = toks.get(i + 1).filter(|t| t.kind == TokKind::Ident) {
                let mut j = i + 2;
                if toks.get(j).is_some_and(|t| t.is_punct(b':')) {
                    j += 1;
                    while j < toks.len() && !toks[j].is_punct(b'=') && !toks[j].is_punct(b';') {
                        if toks[j].is_punct(b'(') {
                            j = skip_balanced(toks, j, b'(', b')');
                        } else if toks[j].is_punct(b'{') {
                            j = skip_balanced(toks, j, b'{', b'}');
                        } else if toks[j].is_punct(b'<') {
                            let next = skip_angles(toks, j);
                            j = if next == j { j + 1 } else { next };
                        } else {
                            j += 1;
                        }
                    }
                }
                if toks.get(j).is_some_and(|t| t.is_punct(b'='))
                    && looks_like_js_fn_expr(source, toks, j + 1)
                {
                    let name = name_tok.text(source).to_owned();
                    if !visit(Declaration {
                        signature: format!("fn {name}"),
                        name,
                        line,
                        depth,
                    }) {
                        return false;
                    }
                    i = skip_js_statement(toks, j + 1);
                    continue;
                }
            }
            i = skip_js_statement(toks, i + 1);
            continue;
        }

        // Class / interface member method: `name<T>(...) [: Ret] {` or `;`.
        if depth > 0 && toks[i].kind == TokKind::Ident && !is_control_keyword(toks[i].text(source))
        {
            let line = toks[i].line;
            let name = toks[i].text(source).to_owned();
            let mut j = i + 1;
            if toks.get(j).is_some_and(|t| t.is_punct(b'?')) {
                j += 1;
            }
            j = skip_angles(toks, j);
            if toks.get(j).is_some_and(|t| t.is_punct(b'(')) {
                let after_params = skip_balanced(toks, j, b'(', b')');
                let label = if name == "constructor" {
                    "constructor"
                } else {
                    "method"
                };
                if !visit(Declaration {
                    signature: format!("{label} {name}"),
                    name,
                    line,
                    depth,
                }) {
                    return false;
                }
                i = skip_js_statement(toks, after_params);
                continue;
            }
        }

        if toks[i].is_punct(b'{') {
            i = skip_balanced(toks, i, b'{', b'}');
        } else {
            i += 1;
        }
    }
    true
}

// ---------------------------------------------------------------------------
// Go lexical declaration extractor.
// ---------------------------------------------------------------------------

fn walk_go(source: &str, toks: &[Tok], visit: &mut impl FnMut(Declaration) -> bool) {
    let mut i = 0;
    while i < toks.len() {
        if toks[i].is_ident(source, "func") {
            let line = toks[i].line;
            let (label, name_idx) = if toks.get(i + 1).is_some_and(|t| t.is_punct(b'(')) {
                ("method", skip_balanced(toks, i + 1, b'(', b')'))
            } else {
                ("fn", i + 1)
            };
            if let Some(name_tok) = toks.get(name_idx).filter(|t| t.kind == TokKind::Ident) {
                let name = name_tok.text(source).to_owned();
                if !visit(Declaration {
                    signature: format!("{label} {name}"),
                    name,
                    line,
                    depth: 0,
                }) {
                    return;
                }
                let mut j = skip_angles(toks, name_idx + 1);
                while j < toks.len() && !toks[j].is_punct(b'{') {
                    if toks[j].is_punct(b'(') {
                        j = skip_balanced(toks, j, b'(', b')');
                    } else if toks[j].is_ident(source, "func") || toks[j].is_ident(source, "type") {
                        break;
                    } else {
                        j += 1;
                    }
                }
                if toks.get(j).is_some_and(|t| t.is_punct(b'{')) {
                    i = skip_balanced(toks, j, b'{', b'}');
                } else {
                    i = j;
                }
                continue;
            }
        }
        if toks[i].is_ident(source, "type") {
            if toks.get(i + 1).is_some_and(|t| t.is_punct(b'(')) {
                if let Some(end) = find_matching(toks, i + 1, b'(', b')') {
                    let mut j = i + 2;
                    let mut last_line = 0usize;
                    while j < end {
                        if toks[j].line != last_line && toks[j].kind == TokKind::Ident {
                            let line = toks[j].line;
                            last_line = line;
                            let name = toks[j].text(source).to_owned();
                            if !visit(Declaration {
                                signature: format!("type {name}"),
                                name,
                                line,
                                depth: 0,
                            }) {
                                return;
                            }
                            j += 1;
                            while j < end && toks[j].line == line {
                                if toks[j].is_punct(b'{') {
                                    j = skip_balanced(toks, j, b'{', b'}');
                                } else {
                                    j += 1;
                                }
                            }
                            continue;
                        }
                        if toks[j].is_punct(b'{') {
                            j = skip_balanced(toks, j, b'{', b'}');
                        } else {
                            j += 1;
                        }
                    }
                    i = end + 1;
                    continue;
                }
            } else if let Some(name_tok) = toks.get(i + 1).filter(|t| t.kind == TokKind::Ident) {
                let line = toks[i].line;
                let name = name_tok.text(source).to_owned();
                if !visit(Declaration {
                    signature: format!("type {name}"),
                    name,
                    line,
                    depth: 0,
                }) {
                    return;
                }
                let mut j = i + 2;
                while j < toks.len() && toks[j].line == line {
                    if toks[j].is_punct(b'{') {
                        j = skip_balanced(toks, j, b'{', b'}');
                        break;
                    }
                    j += 1;
                }
                i = j;
                continue;
            }
        }
        if toks[i].is_punct(b'{') {
            i = skip_balanced(toks, i, b'{', b'}');
        } else {
            i += 1;
        }
    }
}

// ---------------------------------------------------------------------------
// Java / C / C++ / PHP lexical declaration extractors.
// ---------------------------------------------------------------------------

fn walk_java(
    source: &str,
    toks: &[Tok],
    depth: u32,
    visit: &mut impl FnMut(Declaration) -> bool,
) -> bool {
    let mut i = 0;
    while i < toks.len() {
        if toks[i].is_punct(b'@') {
            i += 1;
            while i < toks.len() && (toks[i].kind == TokKind::Ident || toks[i].is_punct(b'.')) {
                i += 1;
            }
            if toks.get(i).is_some_and(|t| t.is_punct(b'(')) {
                i = skip_balanced(toks, i, b'(', b')');
            }
            continue;
        }
        if let Some(kw) = ["class", "interface", "enum", "record"]
            .into_iter()
            .find(|&kw| toks[i].is_ident(source, kw))
        {
            let line = toks[i].line;
            if let Some(name_tok) = toks.get(i + 1).filter(|t| t.kind == TokKind::Ident) {
                let name = name_tok.text(source).to_owned();
                if !visit(Declaration {
                    signature: format!("{kw} {name}"),
                    name,
                    line,
                    depth,
                }) {
                    return false;
                }
                let mut j = i + 2;
                while j < toks.len() && !toks[j].is_punct(b'{') && !toks[j].is_punct(b';') {
                    j += 1;
                }
                if toks.get(j).is_some_and(|t| t.is_punct(b'{')) {
                    if let Some(end) = find_matching(toks, j, b'{', b'}') {
                        if !walk_java(source, &toks[j + 1..end], depth + 1, visit) {
                            return false;
                        }
                        i = end + 1;
                        continue;
                    }
                }
                i = skip_to_stmt_end(toks, j);
                continue;
            }
        }
        if depth > 0
            && toks[i].kind == TokKind::Ident
            && !is_control_keyword(toks[i].text(source))
            && toks.get(i + 1).is_some_and(|t| t.is_punct(b'('))
        {
            let name_tok = toks[i];
            let after_params = skip_balanced(toks, i + 1, b'(', b')');
            let mut j = after_params;
            if toks.get(j).is_some_and(|t| t.is_ident(source, "throws")) {
                j += 1;
                while j < toks.len() && !toks[j].is_punct(b'{') && !toks[j].is_punct(b';') {
                    j += 1;
                }
            }
            if toks
                .get(j)
                .is_some_and(|t| t.is_punct(b'{') || t.is_punct(b';'))
            {
                let name = name_tok.text(source).to_owned();
                if !visit(Declaration {
                    signature: format!("method {name}"),
                    name,
                    line: name_tok.line,
                    depth,
                }) {
                    return false;
                }
                i = skip_to_stmt_end(toks, j);
                continue;
            }
        }
        if toks[i].is_punct(b'{') {
            i = skip_balanced(toks, i, b'{', b'}');
        } else {
            i += 1;
        }
    }
    true
}

fn walk_c_cpp(
    source: &str,
    toks: &[Tok],
    depth: u32,
    visit: &mut impl FnMut(Declaration) -> bool,
) -> bool {
    let mut i = 0;
    while i < toks.len() {
        if let Some(kw) = ["namespace", "class", "struct", "enum", "union"]
            .into_iter()
            .find(|&kw| toks[i].is_ident(source, kw))
        {
            let line = toks[i].line;
            let mut j = i + 1;
            if kw == "enum"
                && toks
                    .get(j)
                    .is_some_and(|t| t.is_ident(source, "class") || t.is_ident(source, "struct"))
            {
                j += 1;
            }
            if let Some(name_tok) = toks.get(j).filter(|t| t.kind == TokKind::Ident) {
                let name = name_tok.text(source).to_owned();
                let mut k = j + 1;
                while k < toks.len()
                    && !toks[k].is_punct(b'{')
                    && !toks[k].is_punct(b';')
                    && !toks[k].is_punct(b'(')
                {
                    k += 1;
                }
                if toks.get(k).is_some_and(|t| t.is_punct(b'{')) {
                    if !visit(Declaration {
                        signature: format!("{kw} {name}"),
                        name,
                        line,
                        depth,
                    }) {
                        return false;
                    }
                    if let Some(end) = find_matching(toks, k, b'{', b'}') {
                        if matches!(kw, "namespace" | "class" | "struct")
                            && !walk_c_cpp(source, &toks[k + 1..end], depth + 1, visit)
                        {
                            return false;
                        }
                        i = end + 1;
                        continue;
                    }
                }
            }
        }
        // Function or method definition: `name(...) [qualifiers] {`.
        if toks[i].kind == TokKind::Ident
            && !is_control_keyword(toks[i].text(source))
            && toks.get(i + 1).is_some_and(|t| t.is_punct(b'('))
        {
            let name_tok = toks[i];
            let after_params = skip_balanced(toks, i + 1, b'(', b')');
            let mut j = after_params;
            while j < toks.len()
                && !toks[j].is_punct(b'{')
                && !toks[j].is_punct(b';')
                && !toks[j].is_punct(b',')
                && !toks[j].is_punct(b')')
            {
                if toks[j].is_punct(b'(') {
                    j = skip_balanced(toks, j, b'(', b')');
                } else {
                    j += 1;
                }
            }
            if toks.get(j).is_some_and(|t| t.is_punct(b'{')) {
                let name = name_tok.text(source).to_owned();
                let label = if depth > 0 { "method" } else { "fn" };
                if !visit(Declaration {
                    signature: format!("{label} {name}"),
                    name,
                    line: name_tok.line,
                    depth,
                }) {
                    return false;
                }
                i = skip_balanced(toks, j, b'{', b'}');
                continue;
            }
        }
        if toks[i].is_punct(b'{') {
            i = skip_balanced(toks, i, b'{', b'}');
        } else {
            i += 1;
        }
    }
    true
}

fn walk_php(
    source: &str,
    toks: &[Tok],
    depth: u32,
    visit: &mut impl FnMut(Declaration) -> bool,
) -> bool {
    let mut i = 0;
    while i < toks.len() {
        if let Some(kw) = ["namespace", "class", "interface", "trait", "enum"]
            .into_iter()
            .find(|&kw| toks[i].is_ident(source, kw))
        {
            let line = toks[i].line;
            if let Some(name_tok) = toks.get(i + 1).filter(|t| t.kind == TokKind::Ident) {
                let name = name_tok.text(source).to_owned();
                if !visit(Declaration {
                    signature: format!("{kw} {name}"),
                    name,
                    line,
                    depth,
                }) {
                    return false;
                }
                let mut j = i + 2;
                while j < toks.len() && !toks[j].is_punct(b'{') && !toks[j].is_punct(b';') {
                    j += 1;
                }
                if toks.get(j).is_some_and(|t| t.is_punct(b'{')) {
                    if let Some(end) = find_matching(toks, j, b'{', b'}') {
                        if !walk_php(source, &toks[j + 1..end], depth + 1, visit) {
                            return false;
                        }
                        i = end + 1;
                        continue;
                    }
                }
                i = skip_to_stmt_end(toks, j);
                continue;
            }
        }
        if toks[i].is_ident(source, "function") {
            let line = toks[i].line;
            let mut j = i + 1;
            if toks.get(j).is_some_and(|t| t.is_punct(b'&')) {
                j += 1;
            }
            if let Some(name_tok) = toks.get(j).filter(|t| t.kind == TokKind::Ident) {
                let name = name_tok.text(source).to_owned();
                let label = if depth > 0 { "method" } else { "fn" };
                if !visit(Declaration {
                    signature: format!("{label} {name}"),
                    name,
                    line,
                    depth,
                }) {
                    return false;
                }
                i = skip_to_stmt_end(toks, j + 1);
                continue;
            }
        }
        if toks[i].is_punct(b'{') {
            i = skip_balanced(toks, i, b'{', b'}');
        } else {
            i += 1;
        }
    }
    true
}

// ---------------------------------------------------------------------------
// Python and Ruby indentation/line lexical extractors.
// ---------------------------------------------------------------------------

fn leading_ident(s: &str) -> Option<&str> {
    let bytes = s.as_bytes();
    if bytes.is_empty() || !is_ident_start(bytes[0]) {
        return None;
    }
    let end = bytes
        .iter()
        .position(|&b| !is_ident_cont(b))
        .unwrap_or(bytes.len());
    Some(&s[..end])
}

fn update_py_multiline_state(line: &str, triple: &mut Option<u8>, paren_depth: &mut usize) {
    let bytes = line.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if let Some(q) = *triple {
            if bytes[i] == b'\\' {
                i += 2;
                continue;
            }
            if bytes[i] == q && bytes.get(i + 1) == Some(&q) && bytes.get(i + 2) == Some(&q) {
                *triple = None;
                i += 3;
                continue;
            }
            i += 1;
            continue;
        }
        let b = bytes[i];
        if b == b'#' {
            break;
        }
        if matches!(b, b'\'' | b'"') {
            if bytes.get(i + 1) == Some(&b) && bytes.get(i + 2) == Some(&b) {
                *triple = Some(b);
                i += 3;
            } else {
                i = skip_quoted(bytes, i, b, true);
            }
            continue;
        }
        match b {
            b'(' | b'[' | b'{' => *paren_depth += 1,
            b')' | b']' | b'}' => *paren_depth = paren_depth.saturating_sub(1),
            _ => {}
        }
        i += 1;
    }
}

fn visit_python(source: &str, visit: &mut impl FnMut(Declaration) -> bool) {
    let mut triple: Option<u8> = None;
    let mut paren_depth = 0usize;
    // Stack of `(indent_cols, is_class)`.
    let mut scopes: Vec<(usize, bool)> = Vec::new();

    for (idx, line) in source.lines().enumerate() {
        let in_string_or_expr = triple.is_some() || paren_depth > 0;
        let trimmed = line.trim_start();
        if !in_string_or_expr && !trimmed.is_empty() && !trimmed.starts_with('#') {
            let indent = line
                .bytes()
                .take_while(|&b| b == b' ' || b == b'\t')
                .map(|b| if b == b'\t' { 4 } else { 1 })
                .sum::<usize>();
            if !trimmed.starts_with('@') {
                while scopes.last().is_some_and(|&(s_ind, _)| s_ind >= indent) {
                    scopes.pop();
                }
                let inside_fn = scopes.iter().any(|&(_, is_class)| !is_class);
                if !inside_fn {
                    let depth = scopes.len() as u32;
                    if let Some(rest) = trimmed.strip_prefix("class ")
                        && let Some(name) = leading_ident(rest.trim_start())
                    {
                        if !visit(Declaration {
                            signature: format!("class {name}"),
                            name: name.to_owned(),
                            line: idx + 1,
                            depth,
                        }) {
                            return;
                        }
                        scopes.push((indent, true));
                    } else if let Some(rest) = trimmed
                        .strip_prefix("def ")
                        .or_else(|| trimmed.strip_prefix("async def "))
                        && let Some(name) = leading_ident(rest.trim_start())
                    {
                        if !visit(Declaration {
                            signature: format!("fn {name}"),
                            name: name.to_owned(),
                            line: idx + 1,
                            depth,
                        }) {
                            return;
                        }
                        scopes.push((indent, false));
                    }
                }
            }
        }
        update_py_multiline_state(line, &mut triple, &mut paren_depth);
    }
}

fn visit_ruby(source: &str, visit: &mut impl FnMut(Declaration) -> bool) {
    let mut in_block_comment = false;
    let mut scopes: Vec<(usize, bool)> = Vec::new();
    for (idx, line) in source.lines().enumerate() {
        let trimmed = line.trim_start();
        if in_block_comment {
            if trimmed.starts_with("=end") {
                in_block_comment = false;
            }
            continue;
        }
        if trimmed.starts_with("=begin") {
            in_block_comment = true;
            continue;
        }
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let indent = line
            .bytes()
            .take_while(|&b| b == b' ' || b == b'\t')
            .map(|b| if b == b'\t' { 2 } else { 1 })
            .sum::<usize>();
        while scopes.last().is_some_and(|&(s_ind, _)| s_ind >= indent) {
            scopes.pop();
        }
        let inside_fn = scopes.iter().any(|&(_, is_container)| !is_container);
        if inside_fn {
            continue;
        }
        let depth = scopes.len() as u32;
        if let Some(rest) = trimmed.strip_prefix("module ")
            && let Some(name) = leading_ident(rest.trim_start())
        {
            if !visit(Declaration {
                signature: format!("module {name}"),
                name: name.to_owned(),
                line: idx + 1,
                depth,
            }) {
                return;
            }
            scopes.push((indent, true));
        } else if let Some(rest) = trimmed.strip_prefix("class ")
            && let Some(name) = leading_ident(rest.trim_start())
        {
            if !visit(Declaration {
                signature: format!("class {name}"),
                name: name.to_owned(),
                line: idx + 1,
                depth,
            }) {
                return;
            }
            scopes.push((indent, true));
        } else if let Some(rest) = trimmed.strip_prefix("def ") {
            let rest = rest.trim_start();
            let raw = rest.strip_prefix("self.").unwrap_or(rest);
            if let Some(name) = leading_ident(raw) {
                let label = if depth > 0 { "method" } else { "fn" };
                if !visit(Declaration {
                    signature: format!("{label} {name}"),
                    name: name.to_owned(),
                    line: idx + 1,
                    depth,
                }) {
                    return;
                }
                scopes.push((indent, false));
            }
        }
    }
}

// Walk declarations, skipping comments, strings, and function bodies.
pub(super) fn visit_declarations(
    path: &str,
    source: &[u8],
    mut visit: impl FnMut(Declaration) -> bool,
) -> Option<()> {
    let lang = language_for(path)?;
    let text = std::str::from_utf8(source).ok()?;
    match lang {
        Lang::Python => visit_python(text, &mut visit),
        Lang::Ruby => visit_ruby(text, &mut visit),
        Lang::Rust => {
            let toks = tokenize_brace_lang(text, lang);
            walk_rust(text, &toks, 0, &mut visit);
        }
        Lang::TypeScript | Lang::JavaScript => {
            let toks = tokenize_brace_lang(text, lang);
            walk_ts_js(text, &toks, 0, &mut visit);
        }
        Lang::Go => {
            let toks = tokenize_brace_lang(text, lang);
            walk_go(text, &toks, &mut visit);
        }
        Lang::Java => {
            let toks = tokenize_brace_lang(text, lang);
            walk_java(text, &toks, 0, &mut visit);
        }
        Lang::C | Lang::Cpp => {
            let toks = tokenize_brace_lang(text, lang);
            walk_c_cpp(text, &toks, 0, &mut visit);
        }
        Lang::Php => {
            let toks = tokenize_brace_lang(text, lang);
            walk_php(text, &toks, 0, &mut visit);
        }
    }
    Some(())
}

/// Tracks Markdown fences for the line-oriented heading outlines.
#[derive(Default)]
pub(super) struct MarkdownFence(Option<(u8, usize)>);

impl MarkdownFence {
    /// Returns true for lines inside a fence, including the fence delimiters.
    pub(super) fn contains(&mut self, line: &str) -> bool {
        let bytes = line.as_bytes();
        let indent = bytes.iter().take_while(|&&b| b == b' ').count();
        if indent <= 3 && indent < bytes.len() {
            let marker = bytes[indent];
            if marker == b'`' || marker == b'~' {
                let count = bytes[indent..].iter().take_while(|&&b| b == marker).count();
                if count >= 3 {
                    let rest = &line[indent + count..];
                    match self.0 {
                        Some((open, len))
                            if marker == open
                                && count >= len
                                && rest.trim_matches([' ', '\t']).is_empty() =>
                        {
                            self.0 = None;
                            return true;
                        }
                        None if marker != b'`' || !rest.contains('`') => {
                            self.0 = Some((marker, count));
                            return true;
                        }
                        _ => {}
                    }
                }
            }
        }
        self.0.is_some()
    }
}

#[cfg(test)]
mod markdown_fence_regressions {
    use super::*;

    #[test]
    fn symbols_ignore_mismatched_fence_markers_and_lengths() {
        let mut symbols = Vec::new();
        extract_markdown_symbols(
            b"# One\n~~~~\n```\n# Hidden\n~~~\n# Hidden too\n~~~~info\n# Still hidden\n~~~~\n# Two\n",
            &mut symbols,
        );
        assert_eq!(symbols.len(), 2, "{symbols:?}");
        assert!(symbols[0].contains("# One"));
        assert!(symbols[1].contains("# Two"));
    }
}

fn extract_markdown_symbols(source: &[u8], symbols: &mut Vec<String>) {
    let Ok(text) = std::str::from_utf8(source) else {
        return;
    };
    let mut fence = MarkdownFence::default();
    for (idx, line) in text.lines().enumerate() {
        if symbols.len() >= MAX_SYMBOLS_PER_FILE {
            return;
        }
        let trimmed = line.trim();
        if !fence.contains(line) && trimmed.starts_with('#') {
            let mut chars = trimmed.chars();
            let heading: String = chars.by_ref().take(120).collect();
            let heading = if chars.next().is_some() {
                format!("{heading}...")
            } else {
                heading
            };
            symbols.push(format!("  {heading}  (L{})", idx + 1));
        }
    }
}

fn extension_of(path: &str) -> String {
    Path::new(path)
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| format!(".{e}"))
        .unwrap_or_else(|| "(none)".to_string())
}

fn skip_note(
    skipped: &BTreeMap<String, usize>,
    oversize: usize,
    binary: usize,
    unreadable: usize,
) -> Option<String> {
    if skipped.is_empty() && oversize == 0 && binary == 0 && unreadable == 0 {
        return None;
    }
    let mut parts = Vec::new();
    if !skipped.is_empty() {
        let list = skipped
            .iter()
            .map(|(ext, n)| format!("{ext} ({n})"))
            .collect::<Vec<_>>()
            .join(", ");
        parts.push(format!("no symbol grammar for {list}"));
    }
    if oversize > 0 {
        parts.push(format!("{oversize} file(s) over the size cap"));
    }
    if binary > 0 {
        parts.push(format!("{binary} binary"));
    }
    if unreadable > 0 {
        parts.push(format!("{unreadable} unreadable"));
    }
    Some(format!("skipped: {}", parts.join("; ")))
}

fn count_lines(source: &[u8]) -> usize {
    source.iter().filter(|&&b| b == b'\n').count()
        + usize::from(!source.ends_with(b"\n") && !source.is_empty())
}

fn summarize_remaining_dirs(files: &[(String, PathBuf)]) -> String {
    let mut counts: BTreeMap<String, usize> = BTreeMap::new();
    for (rel, _) in files {
        let dir = rel
            .rsplit_once('/')
            .map(|(d, _)| format!("{d}/"))
            .unwrap_or_else(|| "./".to_string());
        *counts.entry(dir).or_default() += 1;
    }
    let mut ranked: Vec<(String, usize)> = counts.into_iter().collect();
    ranked.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    let shown: Vec<String> = ranked
        .iter()
        .take(8)
        .map(|(d, n)| format!("{d} ({n})"))
        .collect();
    let extra = ranked.len().saturating_sub(shown.len());
    if extra > 0 {
        format!("remaining: {}, +{extra} more dir(s)", shown.join(", "))
    } else {
        format!("remaining: {}", shown.join(", "))
    }
}

/// Build a scoped lexical symbol map for a directory or single file.
pub(super) fn build_repo_map(root: &Path, scope: &str, max_files: usize) -> Result<String> {
    let mut map = render_repo_map(root, scope, max_files)?;
    // Include headers, notes, a single oversized section and fallback listings.
    const NOTICE: &str = "\n… (character budget reached; narrow the path)";
    if map.chars().nth(MAX_OUTPUT_CHARS).is_some() {
        let end = map
            .char_indices()
            .nth(MAX_OUTPUT_CHARS - NOTICE.chars().count())
            .unwrap()
            .0;
        map.truncate(end);
        map.push_str(NOTICE);
    }
    Ok(map)
}

fn render_repo_map(root: &Path, scope: &str, max_files: usize) -> Result<String> {
    let target = resolve_path(root, scope);
    ensure!(target.exists(), "Path does not exist: {}", target.display());
    let single_file = target.is_file();

    let walked = list_files(root, &target);
    if walked.files.is_empty() {
        let mut notes = Vec::new();
        if walked.scan_capped {
            notes.push(format!("walk capped at {MAX_WALK_FILES} entries"));
        }
        if walked.walk_errors > 0 {
            notes.push(format!("{} walk error(s)", walked.walk_errors));
        }
        let suffix = if notes.is_empty() {
            String::new()
        } else {
            format!(" ({})", notes.join("; "))
        };
        return Ok(format!(
            "No visible files under {}{suffix}",
            target.display()
        ));
    }

    let total = walked.files.len();
    let max_files = max_files.clamp(1, MAX_FILES_CAP);
    let mut out = String::new();
    let mut fallback_files: Vec<String> = Vec::new();
    let mut file_count = 0usize;
    let mut size_capped = false;
    let mut hit_max_files = false;
    let mut remaining_start = total;

    let mut skipped: BTreeMap<String, usize> = BTreeMap::new();
    let mut oversize = 0usize;
    let mut binary = 0usize;
    let mut unreadable = 0usize;

    for (idx, (rel, abs)) in walked.files.iter().enumerate() {
        if file_count >= max_files {
            hit_max_files = true;
            remaining_start = idx;
            break;
        }
        let source = match read_limited(abs, MAX_FILE_BYTES as u64) {
            Ok(Some(bytes)) => bytes,
            Ok(None) => {
                oversize += 1;
                continue;
            }
            Err(_) => {
                unreadable += 1;
                continue;
            }
        };
        if source.contains(&0) {
            binary += 1;
            continue;
        }

        let mut symbols: Vec<String> = Vec::new();
        if supports_symbols(rel) {
            if visit_declarations(rel, &source, |decl| {
                if decl.depth <= MAX_DEPTH {
                    let pad = if decl.depth == 0 { "  " } else { "    " };
                    symbols.push(format!("{pad}{}  (L{})", decl.signature, decl.line));
                }
                symbols.len() < MAX_SYMBOLS_PER_FILE
            })
            .is_none()
            {
                *skipped.entry(extension_of(rel)).or_default() += 1;
                continue;
            }
        } else if is_markdown(rel) {
            extract_markdown_symbols(&source, &mut symbols);
        } else {
            *skipped.entry(extension_of(rel)).or_default() += 1;
            let line_count = count_lines(&source);
            let unit = if line_count == 1 { "line" } else { "lines" };
            fallback_files.push(format!("{rel} ({line_count} {unit})"));
            continue;
        }

        if symbols.len() >= MAX_SYMBOLS_PER_FILE {
            symbols.push("  ... (per-file symbol cap reached)".to_string());
        }

        let line_count = count_lines(&source);
        let unit = if line_count == 1 { "line" } else { "lines" };
        if symbols.is_empty() {
            if single_file {
                return Ok(format!(
                    "{rel} ({line_count} {unit})\n  (no structural declarations detected)"
                ));
            }
            fallback_files.push(format!("{rel} ({line_count} {unit})"));
            continue;
        }

        let mut section = String::new();
        if file_count > 0 {
            section.push('\n');
        }
        section.push_str(&format!("{rel} ({line_count} {unit})\n"));
        section.push_str(&symbols.join("\n"));
        section.push('\n');

        if out.chars().count() + section.chars().count() > MAX_OUTPUT_CHARS && file_count > 0 {
            size_capped = true;
            remaining_start = idx;
            break;
        }

        out.push_str(&section);
        file_count += 1;
    }

    let mut notes = Vec::new();
    if size_capped {
        let remaining = summarize_remaining_dirs(&walked.files[remaining_start..]);
        notes.push(format!(
            "showing {file_count} of {total} files; {MAX_OUTPUT_CHARS} char budget; {remaining}; pass a narrower path"
        ));
    } else if hit_max_files && remaining_start < total {
        notes.push(format!(
            "showing {file_count} of {total} files; pass a narrower path or higher max_files"
        ));
    }
    if let Some(note) = skip_note(&skipped, oversize, binary, unreadable) {
        notes.push(note);
    }
    if walked.scan_capped {
        notes.push(format!("walk capped at {MAX_WALK_FILES} entries"));
    }
    if walked.walk_errors > 0 {
        notes.push(format!("{} walk error(s)", walked.walk_errors));
    }

    if out.is_empty() {
        if !fallback_files.is_empty() {
            let shown = fallback_files.len().min(max_files);
            let mut body = fallback_files[..shown].join("\n");
            if shown < fallback_files.len() {
                notes.push(format!(
                    "showing {shown} of {} fallback files",
                    fallback_files.len()
                ));
            }
            if !notes.is_empty() {
                body.push_str(&format!("\n({})", notes.join("; ")));
            }
            return Ok(body);
        }
        return Ok(if notes.is_empty() {
            "(no symbols found)".to_string()
        } else {
            format!("(no symbols found)\n({})", notes.join("; "))
        });
    }

    let mut result = format!("Repository map ({file_count} of {total} files shown):\n\n{out}");
    if size_capped && !notes.is_empty() {
        result.push_str(&format!("... ({})", notes.join("; ")));
    } else if !notes.is_empty() {
        result.push_str(&format!("({})", notes.join("; ")));
    }
    Ok(result.trim_end().to_string())
}

// ---------------------------------------------------------------------------
// Directory skeleton: nested module -> package layout.
// ---------------------------------------------------------------------------

struct DirNode {
    count: usize,
    children: BTreeMap<String, DirNode>,
}

impl DirNode {
    fn new() -> Self {
        Self {
            count: 0,
            children: BTreeMap::new(),
        }
    }

    fn insert(&mut self, comps: &[String], count: usize) {
        let mut cur = self;
        for c in comps {
            cur = cur.children.entry(c.clone()).or_insert_with(DirNode::new);
        }
        cur.count += count;
    }

    fn render(&self, out: &mut String, name: &str, indent: usize) {
        let pad = "  ".repeat(indent);
        let count = if self.count > 0 {
            format!(" ({})", self.count)
        } else {
            String::new()
        };
        out.push_str(&format!("{pad}{name}/{count}\n"));
        for (cn, child) in &self.children {
            child.render(out, cn, indent + 1);
        }
    }
}

fn split_module_package(path: &str) -> Option<(String, Vec<String>)> {
    let comps: Vec<&str> = path.split('/').collect();
    let si = comps.iter().position(|c| *c == "src")?;
    let ji = (si + 1..comps.len()).find(|&i| comps[i] == "java")?;
    if ji + 1 >= comps.len() {
        return None;
    }
    let module = if si == 0 {
        ".".to_string()
    } else {
        comps[..si].join("/")
    };
    let pkg = comps[ji + 1..comps.len() - 1]
        .iter()
        .map(|s| (*s).to_string())
        .collect();
    Some((module, pkg))
}

fn common_prefix(dirs: &[&[String]]) -> usize {
    let Some(first) = dirs.first() else {
        return 0;
    };
    let mut n = 0;
    'outer: for i in 0..first.len() {
        for d in dirs.iter().skip(1) {
            if d.get(i) != Some(&first[i]) {
                break 'outer;
            }
        }
        n = i + 1;
    }
    n
}

/// Build the whole-workspace nested module -> package skeleton.
pub(super) fn build_dir_tree(root: &Path) -> Result<String> {
    ensure!(root.exists(), "Path does not exist: {}", root.display());
    let walked = list_files(root, root);
    if walked.files.is_empty() {
        if walked.walk_errors > 0 || walked.scan_capped {
            return Ok(format!(
                "No visible files in partial scan ({} walk errors, capped: {})",
                walked.walk_errors, walked.scan_capped
            ));
        }
        return Ok("(workspace has no visible files)".to_string());
    }

    let mut entries: Vec<(String, Vec<String>, bool)> = Vec::new();
    let mut totals: BTreeMap<String, usize> = BTreeMap::new();
    for (rel, _) in &walked.files {
        let (module, pkg, is_maven) = match split_module_package(rel) {
            Some((m, p)) => (m, p, true),
            None => {
                let comps: Vec<&str> = rel.split('/').collect();
                if comps.len() == 1 {
                    (".".to_string(), Vec::new(), false)
                } else {
                    let module = comps[0].to_string();
                    let pkg = comps[1..comps.len() - 1]
                        .iter()
                        .map(|s| (*s).to_string())
                        .collect();
                    (module, pkg, false)
                }
            }
        };
        *totals.entry(module.clone()).or_insert(0) += 1;
        entries.push((module, pkg, is_maven));
    }

    let maven_pkgs: Vec<&[String]> = entries
        .iter()
        .filter(|(_, p, is_maven)| *is_maven && !p.is_empty())
        .map(|(_, p, _)| p.as_slice())
        .collect();
    let strip = if maven_pkgs.len() >= 2 {
        common_prefix(&maven_pkgs)
    } else {
        0
    };

    let mut modules: BTreeMap<String, DirNode> = BTreeMap::new();
    for (module, pkg, is_maven) in entries {
        let node = modules.entry(module).or_insert_with(DirNode::new);
        let trimmed = if is_maven && !pkg.is_empty() {
            &pkg[strip.min(pkg.len())..]
        } else {
            &pkg[..]
        };
        node.insert(trimmed, 1);
    }

    let mut out = String::new();
    for (module, node) in &modules {
        let total = totals.get(module).copied().unwrap_or(0);
        let unit = if total == 1 { "file" } else { "files" };
        out.push_str(&format!("{module}/  ({total} {unit})\n"));
        for (name, child) in &node.children {
            child.render(&mut out, name, 1);
        }
        out.push('\n');
    }

    let module_label = if modules.len() == 1 {
        "module"
    } else {
        "modules"
    };
    let file_label = if walked.files.len() == 1 {
        "file"
    } else {
        "files"
    };
    let mut result = format!(
        "Repository layout ({} {module_label}, {} {file_label}):\n\n{out}",
        modules.len(),
        walked.files.len()
    );
    if result.chars().count() > MAX_DIR_TREE_CHARS {
        let mut kept = String::new();
        for line in result.lines() {
            if kept.chars().count() + line.chars().count() + 1 > MAX_DIR_TREE_CHARS {
                break;
            }
            kept.push_str(line);
            kept.push('\n');
        }
        kept.push_str("...(truncated)");
        result = kept;
    }
    if walked.scan_capped {
        result.push_str(&format!("\n(scan capped at {MAX_WALK_FILES} entries)"));
    }
    if walked.walk_errors > 0 {
        result.push_str(&format!(
            "\n({} walk error(s); scope may be incomplete)",
            walked.walk_errors
        ));
    }
    Ok(result.trim_end().to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn skip_note_is_silent_when_nothing_was_skipped() {
        assert_eq!(skip_note(&BTreeMap::new(), 0, 0, 0), None);
    }

    #[test]
    fn skip_note_names_extensions_and_oversize_files() {
        let mut skipped = BTreeMap::new();
        skipped.insert(".rb".to_string(), 3usize);
        skipped.insert(".go".to_string(), 1usize);
        let note = skip_note(&skipped, 2, 1, 0).unwrap();
        assert!(
            note.contains("no symbol grammar for .go (1), .rb (3)"),
            "{note}"
        );
        assert!(note.contains("2 file(s) over the size cap"), "{note}");
        assert!(note.contains("1 binary"), "{note}");
    }

    #[test]
    fn first_file_cannot_bypass_character_budget() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(
            dir.path().join("big.rs"),
            format!("fn {}() {{}}", "字".repeat(MAX_OUTPUT_CHARS)),
        )
        .unwrap();
        let map = build_repo_map(dir.path(), "big.rs", 1).unwrap();
        assert!(map.contains("budget"));
        assert!(map.chars().count() <= MAX_OUTPUT_CHARS);
    }

    #[test]
    fn fold_ws_squishes_a_multiline_signature_to_one_line() {
        assert_eq!(
            fold_ws("fn launch_with(\n    platform: Platform,\n) LaunchOutcome"),
            "fn launch_with( platform: Platform, ) LaunchOutcome"
        );
        assert_eq!(fold_ws("fn tick()"), "fn tick()");
    }

    #[test]
    fn extracts_rust_pub_in_impl_methods_and_macros() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(
            dir.path().join("mod.rs"),
            r#"
pub(in crate::agent) fn read_page(path: &Path) -> Result<String> { Ok(String::new()) }
pub struct Boxed;
pub trait Runner {
    fn run(&self);
}
impl Runner for Boxed {
    fn run(&self) {}
}
macro_rules! demo_mac { () => {} }
"#,
        )
        .unwrap();
        let out = build_repo_map(dir.path(), "mod.rs", 10).unwrap();
        assert!(
            out.contains("fn read_page(path: &Path) -> Result<String>  (L2)"),
            "{out}"
        );
        assert!(out.contains("struct Boxed  (L3)"), "{out}");
        assert!(out.contains("impl Runner for Boxed  (L7)"), "{out}");
        assert!(out.contains("    fn run(&self)  (L8)"), "{out}");
        assert!(out.contains("macro_rules! demo_mac  (L10)"), "{out}");
    }

    #[test]
    fn extracts_python_decorated_classes_and_functions() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(
            dir.path().join("models.py"),
            r#"
from dataclasses import dataclass

@dataclass
class Node:
    name: str
    def label(self) -> str:
        return self.name

async def fetch():
    pass
"#,
        )
        .unwrap();
        let out = build_repo_map(dir.path(), "models.py", 10).unwrap();
        assert!(out.contains("class Node  (L5)"), "{out}");
        assert!(out.contains("fn label  (L7)"), "{out}");
        assert!(out.contains("fn fetch  (L10)"), "{out}");
    }

    #[test]
    fn extracts_ts_and_go_symbols() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(
            dir.path().join("service.ts"),
            "export interface Config { host: string }\nexport class Client {\n  connect() {}\n}\nexport function start() {}\n",
        )
        .unwrap();
        fs::write(
            dir.path().join("main.go"),
            "package main\ntype Server struct{}\nfunc (s *Server) Run() {}\nfunc main() {}\n",
        )
        .unwrap();
        let out = build_repo_map(dir.path(), ".", 10).unwrap();
        assert!(out.contains("interface Config"), "{out}");
        assert!(out.contains("class Client"), "{out}");
        assert!(out.contains("connect"), "{out}");
        assert!(out.contains("fn start"), "{out}");
        assert!(out.contains("type Server"), "{out}");
        assert!(out.contains("method Run"), "{out}");
        assert!(out.contains("fn main"), "{out}");
    }

    #[test]
    fn nested_layout_groups_root_files_and_prunes_build_dirs() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(dir.path().join("crates/core/src")).unwrap();
        fs::create_dir_all(dir.path().join("crates/cli/src")).unwrap();
        fs::create_dir_all(dir.path().join("target/debug")).unwrap();
        fs::create_dir_all(dir.path().join("docs")).unwrap();
        fs::write(dir.path().join("build.rs"), "fn main() {}\n").unwrap();
        fs::write(dir.path().join("crates/core/src/lib.rs"), "pub fn a() {}\n").unwrap();
        fs::write(dir.path().join("crates/cli/src/main.rs"), "fn main() {}\n").unwrap();
        fs::write(dir.path().join("target/debug/gen.rs"), "fn gen() {}\n").unwrap();
        fs::write(dir.path().join("docs/README.md"), "# docs\n").unwrap();

        let layout = build_dir_tree(dir.path()).unwrap();
        assert!(
            layout.contains("Repository layout (2 modules, 3 files):"),
            "{layout}"
        );
        assert!(layout.contains("./  (1 file)"), "{layout}");
        assert!(!layout.contains("build.rs/"), "{layout}");
        assert!(layout.contains("crates/  (2 files)"), "{layout}");
        assert!(layout.contains("cli/"), "{layout}");
        assert!(layout.contains("core/"), "{layout}");
        assert!(!layout.contains("target"), "{layout}");
        assert!(!layout.contains("docs/"), "{layout}");
    }

    #[test]
    fn maven_layout_strips_common_package_prefix() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(dir.path().join("svc-a/src/main/java/com/acme/auth")).unwrap();
        fs::create_dir_all(dir.path().join("svc-b/src/main/java/com/acme/billing")).unwrap();
        fs::write(
            dir.path()
                .join("svc-a/src/main/java/com/acme/auth/Login.java"),
            "class Login {}\n",
        )
        .unwrap();
        fs::write(
            dir.path()
                .join("svc-b/src/main/java/com/acme/billing/Bill.java"),
            "class Bill {}\n",
        )
        .unwrap();
        let layout = build_dir_tree(dir.path()).unwrap();
        assert!(layout.contains("svc-a/  (1 file)"), "{layout}");
        assert!(layout.contains("  auth/ (1)"), "{layout}");
        assert!(layout.contains("  billing/ (1)"), "{layout}");
        assert!(!layout.contains("com/"), "{layout}");
    }

    #[test]
    fn skipped_binaries_do_not_consume_max_files_quota() {
        let dir = tempfile::tempdir().unwrap();
        for i in 0..5 {
            fs::write(dir.path().join(format!("00_{i}.rs")), b"\0\0\0binary").unwrap();
        }
        fs::write(dir.path().join("a.rs"), "pub fn alpha() {}\n").unwrap();
        fs::write(dir.path().join("b.rs"), "pub fn beta() {}\n").unwrap();

        let out = build_repo_map(dir.path(), ".", 2).unwrap();
        assert!(
            out.contains("Repository map (2 of 7 files shown):"),
            "{out}"
        );
        assert!(out.contains("a.rs") && out.contains("b.rs"), "{out}");
        assert!(out.contains("5 binary"), "{out}");
    }

    #[test]
    fn docs_only_dir_falls_back_to_markdown_headings() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(
            dir.path().join("GUIDE.md"),
            "# Guide\n```sh\n# ignored\n```\n## Usage\n",
        )
        .unwrap();
        let layout = build_dir_tree(dir.path()).unwrap();
        assert!(
            layout.contains("Repository layout (1 module, 1 file):"),
            "{layout}"
        );
        let map = build_repo_map(dir.path(), ".", 10).unwrap();
        assert!(map.contains("# Guide  (L1)"), "{map}");
        assert!(map.contains("## Usage  (L5)"), "{map}");
        assert!(!map.contains("# ignored"), "{map}");
    }

    #[test]
    fn lexical_scanners_skip_comments_strings_and_bodies_across_languages() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(
            dir.path().join("tricky.rs"),
            r##"
/* outer /* nested fn fake_nested() {} */ still comment fn fake2() {} */
pub fn borrow<'a>(s: &'a str) -> &'a str {
    let raw = r#"fn fake_raw() {}"#;
    fn inner_helper() {}
    s
}
"##,
        )
        .unwrap();
        fs::write(
            dir.path().join("doc.py"),
            "\"\"\"\ndef fake_in_docstring():\n    pass\n\"\"\"\ndef real_fn():\n    def local(): pass\n",
        )
        .unwrap();
        fs::write(
            dir.path().join("app.cpp"),
            "#include <vector>\nnamespace core {\nclass Engine {\n  int run(int x) { return x; }\n};\n}\n",
        )
        .unwrap();
        fs::write(
            dir.path().join("svc.rb"),
            "=begin\ndef fake_rb\nend\n=end\nmodule Api\n  def self.boot\n  end\nend\n",
        )
        .unwrap();
        fs::write(
            dir.path().join("web.php"),
            "<?php\nclass Router {\n  public function dispatch($req) {}\n}\n",
        )
        .unwrap();

        let map = build_repo_map(dir.path(), ".", 20).unwrap();
        assert!(map.contains("fn borrow(s: &'a str) -> &'a str"), "{map}");
        for fake in [
            "fake_nested",
            "fake2",
            "fake_raw",
            "inner_helper",
            "fake_in_docstring",
            "local",
            "fake_rb",
        ] {
            assert!(!map.contains(fake), "should skip {fake} in:\n{map}");
        }
        assert!(map.contains("fn real_fn"), "{map}");
        assert!(
            map.contains("namespace core") && map.contains("class Engine"),
            "{map}"
        );
        assert!(
            map.contains("module Api") && map.contains("method boot"),
            "{map}"
        );
        assert!(
            map.contains("class Router") && map.contains("method dispatch"),
            "{map}"
        );
    }
}
