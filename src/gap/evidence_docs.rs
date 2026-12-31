//! Narrow exception for a new standalone document after plain pytest.
//! This controls notification only. It never establishes test coverage.
use super::Workspace;
use std::io::Read;
use std::path::Path;

pub(super) fn plain_pytest(command: &str) -> bool {
    let mut parts = command.split("&&");
    let Some(first) = parts.next() else {
        return false;
    };
    let words: Vec<_> = first.split_whitespace().collect();
    let args = match words.as_slice() {
        ["pytest", args @ ..] | ["python" | "python3", "-m", "pytest", args @ ..] => args,
        _ => return false,
    };
    args.iter().all(|arg| matches!(*arg, "-q" | "-v" | "-x"))
        && parts.all(|step| step.trim() == "git diff --check")
}

pub(super) fn new_note(path: &Path, before: &Workspace, after: &Workspace) -> bool {
    path.components().count() == 1
        && path
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("md"))
        && !before.contains(path)
        && after.is_regular(path)
}

// No reads in the common case. On a candidate change only, look for local
// collection hooks, document settings and file access. Fall back to notifying
// on ambiguity, parse errors, oversized projects or unsupported inputs.
pub(super) fn low_risk(cwd: &Path, snapshot: &Workspace) -> bool {
    if ["PYTEST_ADDOPTS", "PYTEST_PLUGINS"]
        .iter()
        .any(|k| std::env::var_os(k).is_some_and(|v| !v.is_empty()))
    {
        return false;
    }
    let mut remaining = 128 * 1024;
    let mut files = 0;
    let mut found_python = false;
    for (path, _) in snapshot.iter() {
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            return false;
        };
        if matches!(
            name,
            "conftest.py"
                | "pyproject.toml"
                | "setup.cfg"
                | "tox.ini"
                | "pytest.toml"
                | ".pytest.toml"
                | ".pytest.ini"
        ) {
            return false;
        }
        let ini = name == "pytest.ini";
        if !ini && path.extension().is_none_or(|ext| ext != "py") {
            continue;
        }
        files += 1;
        if files > 32 || !snapshot.is_regular(path) {
            return false;
        }
        let mut options = std::fs::OpenOptions::new();
        options.read(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
        }
        let Ok(file) = options.open(cwd.join(path)) else {
            return false;
        };
        let mut source = String::new();
        if file
            .take(remaining + 1)
            .read_to_string(&mut source)
            .is_err()
            || source.len() as u64 > remaining
        {
            return false;
        }
        remaining -= source.len() as u64;
        if ini {
            if !source
                .lines()
                .map(str::trim)
                .all(|line| matches!(line, "" | "[pytest]" | "pythonpath = ."))
            {
                return false;
            }
        } else {
            found_python = true;
            if may_access_documents(&source) {
                return false;
            }
        }
    }
    found_python
}

fn is_risky_ident(ident: &str) -> bool {
    matches!(
        ident,
        "open"
            | "pathlib"
            | "os"
            | "glob"
            | "rglob"
            | "listdir"
            | "iterdir"
            | "exists"
            | "read_text"
            | "read_bytes"
            | "subprocess"
            | "importlib"
            | "__import__"
            | "exec"
            | "eval"
            | "pytest_plugins"
            | "doctest"
    )
}

fn is_ident_start(b: u8) -> bool {
    b.is_ascii_alphabetic() || b == b'_' || b >= 0x80
}

fn is_ident_cont(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b >= 0x80
}

/// Parse a Python string prefix (`r`, `u`, `b`, `f`, `rb`, `br`, `rf`, `fr`,
/// case-insensitive) immediately preceding a quote byte. Returns `(quote_idx, is_fstring)`.
fn string_prefix(bytes: &[u8], i: usize) -> Option<(usize, bool)> {
    let b0 = *bytes.get(i)?;
    if matches!(b0, b'\'' | b'"') {
        return Some((i, false));
    }
    let c0 = b0.to_ascii_lowercase();
    if matches!(c0, b'r' | b'u' | b'b' | b'f') {
        if matches!(bytes.get(i + 1), Some(b'\'' | b'"')) {
            return Some((i + 1, c0 == b'f'));
        }
        if let Some(&b1) = bytes.get(i + 1) {
            let c1 = b1.to_ascii_lowercase();
            let valid_pair = matches!(
                (c0, c1),
                (b'r', b'b') | (b'b', b'r') | (b'r', b'f') | (b'f', b'r')
            );
            if valid_pair && matches!(bytes.get(i + 2), Some(b'\'' | b'"')) {
                return Some((i + 2, c0 == b'f' || c1 == b'f'));
            }
        }
    }
    None
}

/// Lex Python source for risky identifiers, `.md` string literals, or unbalanced
/// delimiters/strings. Comments are skipped; any ambiguity returns `true`.
fn may_access_documents(source: &str) -> bool {
    let bytes = source.as_bytes();
    let mut i = 0;
    let mut brackets: Vec<u8> = Vec::new();

    while i < bytes.len() {
        let b = bytes[i];
        if b == b'#' {
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        if let Some((q_idx, is_fstring)) = string_prefix(bytes, i) {
            let quote = bytes[q_idx];
            let triple =
                bytes.get(q_idx + 1) == Some(&quote) && bytes.get(q_idx + 2) == Some(&quote);
            let mut j = q_idx + if triple { 3 } else { 1 };
            let body_start = j;
            let mut closed = false;
            while j < bytes.len() {
                if bytes[j] == b'\\' {
                    j = (j + 2).min(bytes.len());
                    continue;
                }
                if !triple && bytes[j] == b'\n' {
                    return true;
                }
                if bytes[j] == quote {
                    if triple {
                        if bytes.get(j + 1) == Some(&quote) && bytes.get(j + 2) == Some(&quote) {
                            let body = &source[body_start..j];
                            if body.to_ascii_lowercase().contains(".md") {
                                return true;
                            }
                            if is_fstring && fstring_expr_risky(body) {
                                return true;
                            }
                            j += 3;
                            closed = true;
                            break;
                        }
                    } else {
                        let body = &source[body_start..j];
                        if body.to_ascii_lowercase().contains(".md") {
                            return true;
                        }
                        if is_fstring && fstring_expr_risky(body) {
                            return true;
                        }
                        j += 1;
                        closed = true;
                        break;
                    }
                }
                j += 1;
            }
            if !closed {
                return true;
            }
            i = j;
            continue;
        }
        if is_ident_start(b) {
            let start = i;
            i += 1;
            while i < bytes.len() && is_ident_cont(bytes[i]) {
                i += 1;
            }
            if is_risky_ident(&source[start..i]) {
                return true;
            }
            continue;
        }
        match b {
            b'(' => brackets.push(b')'),
            b'[' => brackets.push(b']'),
            b'{' => brackets.push(b'}'),
            b')' | b']' | b'}' if brackets.pop() != Some(b) => {
                return true;
            }
            _ => {}
        }
        i += 1;
    }

    !brackets.is_empty()
}

fn fstring_expr_risky(body: &str) -> bool {
    let bytes = body.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'{' {
            if bytes.get(i + 1) == Some(&b'{') {
                i += 2;
                continue;
            }
            let start = i + 1;
            let mut depth = 1usize;
            i += 1;
            while i < bytes.len() && depth > 0 {
                match bytes[i] {
                    b'{' => depth += 1,
                    b'}' => depth -= 1,
                    _ => {}
                }
                i += 1;
            }
            if depth != 0 || may_access_documents(&body[start..i - 1]) {
                return true;
            }
            continue;
        }
        i += 1;
    }
    false
}
