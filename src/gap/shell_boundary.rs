//! Literal Bash write candidates only. A command can fail or be in a dead branch.
use std::path::{Path, PathBuf};

#[derive(Debug)]
struct Word {
    literal: Option<String>,
    /// Unquoted/unescaped text for heredoc delimiter matching.
    delimiter: String,
    /// True when the raw word begins with an unquoted valid `VAR=` prefix.
    is_env_assignment: bool,
}

#[derive(Debug)]
enum RedirectKind {
    Output { dup_fd: bool },
    Input,
    HereString,
    Heredoc { strip_tabs: bool },
}

#[derive(Debug)]
struct PendingHeredoc {
    delimiter: String,
    strip_tabs: bool,
}

fn check_candidate(raw: &str, dir: &Path, root: &Path) -> Option<PathBuf> {
    if raw.is_empty() || raw == "/dev/null" || raw.starts_with("/dev/fd/") {
        return None;
    }
    let path = crate::agent::tools::resolve_path(dir, raw);
    super::is_outside_cwd(&path.to_string_lossy(), root).then_some(path)
}

fn is_valid_var_name(name: &str) -> bool {
    let mut bytes = name.bytes();
    let Some(first) = bytes.next() else {
        return false;
    };
    (first.is_ascii_alphabetic() || first == b'_')
        && bytes.all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

fn flush_command(words: &mut Vec<Word>, dir: &Path, root: &Path) -> Option<PathBuf> {
    if words.is_empty() {
        return None;
    }
    let mut idx = 0;
    while idx < words.len() {
        if words[idx].is_env_assignment {
            idx += 1;
            continue;
        }
        break;
    }
    let result = if idx < words.len() {
        let cmd_word = words[idx].literal.as_deref().unwrap_or("");
        let command = cmd_word.rsplit(['/', '\\']).next().unwrap_or_default();
        let args = &words[idx + 1..];
        match command {
            "cp" | "mv" | "install" => {
                let mut found = None;
                let mut i = 0;
                while i < args.len() {
                    let lit = args[i].literal.as_deref();
                    if matches!(lit, Some("-t" | "--target-directory")) {
                        found = args
                            .get(i + 1)
                            .and_then(|w| w.literal.as_deref())
                            .and_then(|raw| check_candidate(raw, dir, root));
                        break;
                    }
                    if let Some(target_dir) =
                        lit.and_then(|s| s.strip_prefix("--target-directory="))
                    {
                        found = check_candidate(target_dir, dir, root);
                        break;
                    }
                    i += 1;
                }
                if found.is_some() {
                    found
                } else {
                    args.last()
                        .and_then(|w| w.literal.as_deref())
                        .and_then(|raw| check_candidate(raw, dir, root))
                }
            }
            "tee" | "touch" | "mkdir" | "rm" | "rmdir" | "truncate" => args
                .iter()
                .filter_map(|w| w.literal.as_deref())
                .filter(|s| !s.starts_with('-'))
                .find_map(|raw| check_candidate(raw, dir, root)),
            _ => None,
        }
    } else {
        None
    };
    words.clear();
    result
}

fn consume_heredocs(bytes: &[u8], mut i: usize, pending: &mut Vec<PendingHeredoc>) -> usize {
    for hd in pending.drain(..) {
        while i < bytes.len() {
            let line_start = i;
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
            let line_end = i;
            if i < bytes.len() && bytes[i] == b'\n' {
                i += 1;
            }
            let raw_line = &bytes[line_start..line_end];
            let trimmed = raw_line.strip_suffix(b"\r").unwrap_or(raw_line);
            let cmp = if hd.strip_tabs {
                let first_non_tab = trimmed
                    .iter()
                    .position(|&b| b != b'\t')
                    .unwrap_or(trimmed.len());
                &trimmed[first_non_tab..]
            } else {
                trimmed
            };
            if cmp == hd.delimiter.as_bytes() {
                break;
            }
        }
    }
    i
}

fn match_redirect(bytes: &[u8], start: usize) -> Option<(RedirectKind, usize)> {
    let mut i = start;
    let mut has_fd = false;
    while i < bytes.len() && bytes[i].is_ascii_digit() {
        has_fd = true;
        i += 1;
    }
    let rest = bytes.get(i..)?;
    if !has_fd {
        if rest.starts_with(b"&>>") {
            return Some((RedirectKind::Output { dup_fd: false }, i + 3));
        }
        if rest.starts_with(b"&>") {
            return Some((RedirectKind::Output { dup_fd: false }, i + 2));
        }
    }
    if rest.starts_with(b">>") || rest.starts_with(b">|") {
        return Some((RedirectKind::Output { dup_fd: false }, i + 2));
    }
    if rest.starts_with(b">&") {
        return Some((RedirectKind::Output { dup_fd: true }, i + 2));
    }
    if rest.starts_with(b">") {
        return Some((RedirectKind::Output { dup_fd: false }, i + 1));
    }
    if rest.starts_with(b"<<<") {
        return Some((RedirectKind::HereString, i + 3));
    }
    if rest.starts_with(b"<<-") {
        return Some((RedirectKind::Heredoc { strip_tabs: true }, i + 3));
    }
    if rest.starts_with(b"<<") {
        return Some((RedirectKind::Heredoc { strip_tabs: false }, i + 2));
    }
    if rest.starts_with(b"<&") || rest.starts_with(b"<>") {
        return Some((RedirectKind::Input, i + 2));
    }
    if rest.starts_with(b"<") {
        return Some((RedirectKind::Input, i + 1));
    }
    None
}

fn parse_word(script: &str, mut i: usize) -> (Word, usize) {
    let bytes = script.as_bytes();
    let word_start = i;
    let mut lit = Some(String::new());
    let mut delimiter = String::new();
    let mut is_env_assignment = false;
    let mut seen_quote_or_escape = false;

    while i < bytes.len() {
        let b = bytes[i];
        match b {
            b' ' | b'\t' | b'\r' | b'\n' | b';' | b'&' | b'|' | b'<' | b'>' | b'(' | b')' => {
                break;
            }
            b'\'' => {
                seen_quote_or_escape = true;
                i += 1;
                let start = i;
                while i < bytes.len() && bytes[i] != b'\'' {
                    i += 1;
                }
                if i < bytes.len() {
                    let seg = &script[start..i];
                    if let Some(buf) = lit.as_mut() {
                        buf.push_str(seg);
                    }
                    delimiter.push_str(seg);
                    i += 1;
                } else {
                    lit = None;
                }
            }
            b'"' => {
                seen_quote_or_escape = true;
                i += 1;
                let mut seg = String::new();
                let mut dynamic = false;
                while i < bytes.len() && bytes[i] != b'"' {
                    if bytes[i] == b'\\' {
                        if let Some(&next) = bytes.get(i + 1) {
                            if next == b'\n' {
                                i += 2;
                                continue;
                            }
                            if matches!(next, b'"' | b'$' | b'`' | b'\\') {
                                seg.push(next as char);
                                delimiter.push(next as char);
                                i += 2;
                                continue;
                            }
                        }
                        // POSIX double quotes preserve `\` literally before all other
                        // characters, which also keeps Windows paths intact.
                        seg.push('\\');
                        delimiter.push('\\');
                        i += 1;
                        continue;
                    }
                    if matches!(bytes[i], b'$' | b'`') {
                        dynamic = true;
                    }
                    let ch = script[i..].chars().next().unwrap();
                    seg.push(ch);
                    delimiter.push(ch);
                    i += ch.len_utf8();
                }
                if i < bytes.len() {
                    if dynamic {
                        lit = None;
                    } else if let Some(buf) = lit.as_mut() {
                        buf.push_str(&seg);
                    }
                    i += 1;
                } else {
                    lit = None;
                }
            }
            b'\\' => {
                seen_quote_or_escape = true;
                if bytes.get(i + 1) == Some(&b'\n') {
                    i += 2;
                    continue;
                }
                if cfg!(windows) {
                    if let Some(buf) = lit.as_mut() {
                        buf.push('\\');
                    }
                    i += 1;
                    continue;
                }
                i += 1;
                lit = None;
                if i < bytes.len() {
                    let ch = script[i..].chars().next().unwrap();
                    delimiter.push(ch);
                    i += ch.len_utf8();
                }
            }
            _ => {
                if b == b'=' && !is_env_assignment && !seen_quote_or_escape {
                    is_env_assignment = is_valid_var_name(&script[word_start..i]);
                }
                if matches!(b, b'*' | b'?' | b'[' | b'$' | b'`') {
                    lit = None;
                }
                let ch = script[i..].chars().next().unwrap();
                if let Some(buf) = lit.as_mut() {
                    buf.push(ch);
                }
                delimiter.push(ch);
                i += ch.len_utf8();
            }
        }
    }

    (
        Word {
            literal: lit,
            delimiter,
            is_env_assignment,
        },
        i,
    )
}

pub(super) fn outside_target(script: &str, dir: &Path, root: &Path) -> Option<PathBuf> {
    let bytes = script.as_bytes();
    let mut i = 0;
    let mut words: Vec<Word> = Vec::new();
    let mut pending_redirect: Option<RedirectKind> = None;
    let mut pending_heredocs: Vec<PendingHeredoc> = Vec::new();

    while i < bytes.len() {
        let b = bytes[i];
        match b {
            b' ' | b'\t' | b'\r' => {
                i += 1;
            }
            b'\\' if bytes.get(i + 1) == Some(&b'\n') => {
                i += 2;
            }
            b'#' => {
                while i < bytes.len() && bytes[i] != b'\n' {
                    i += 1;
                }
            }
            b'\n' => {
                i += 1;
                pending_redirect = None;
                if let Some(hit) = flush_command(&mut words, dir, root) {
                    return Some(hit);
                }
                if !pending_heredocs.is_empty() {
                    i = consume_heredocs(bytes, i, &mut pending_heredocs);
                }
            }
            b';' | b'(' | b')' => {
                i += 1;
                pending_redirect = None;
                if let Some(hit) = flush_command(&mut words, dir, root) {
                    return Some(hit);
                }
            }
            b'|' => {
                i += if bytes.get(i + 1) == Some(&b'|') {
                    2
                } else {
                    1
                };
                pending_redirect = None;
                if let Some(hit) = flush_command(&mut words, dir, root) {
                    return Some(hit);
                }
            }
            b'&' if !bytes[i..].starts_with(b"&>") => {
                i += if bytes.get(i + 1) == Some(&b'&') {
                    2
                } else {
                    1
                };
                pending_redirect = None;
                if let Some(hit) = flush_command(&mut words, dir, root) {
                    return Some(hit);
                }
            }
            _ => {
                if let Some((kind, next_i)) = match_redirect(bytes, i) {
                    pending_redirect = Some(kind);
                    i = next_i;
                    continue;
                }
                let (word, next_i) = parse_word(script, i);
                i = next_i;
                if let Some(redir) = pending_redirect.take() {
                    match redir {
                        RedirectKind::Output { dup_fd } => {
                            if let Some(raw) = word.literal.as_deref() {
                                let is_fd = dup_fd
                                    && (raw == "-" || raw.bytes().all(|c| c.is_ascii_digit()));
                                if !is_fd && let Some(hit) = check_candidate(raw, dir, root) {
                                    return Some(hit);
                                }
                            }
                        }
                        RedirectKind::Heredoc { strip_tabs } => {
                            if !word.delimiter.is_empty() {
                                pending_heredocs.push(PendingHeredoc {
                                    delimiter: word.delimiter,
                                    strip_tabs,
                                });
                            }
                        }
                        RedirectKind::Input | RedirectKind::HereString => {}
                    }
                    continue;
                }
                if words.is_empty()
                    && word.literal.as_deref().is_some_and(|w| {
                        matches!(
                            w,
                            "{" | "}"
                                | "if"
                                | "then"
                                | "else"
                                | "elif"
                                | "fi"
                                | "do"
                                | "done"
                                | "while"
                                | "until"
                                | "!"
                        )
                    })
                {
                    continue;
                }
                words.push(word);
            }
        }
    }

    flush_command(&mut words, dir, root)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn handles_indented_heredoc_comments_target_dir_and_env_prefix() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("repo");
        std::fs::create_dir_all(&root).unwrap();
        let outside = tmp.path().join("out");
        let dest = outside.to_string_lossy();

        assert!(outside_target("cat <<-EOF\n\ttouch ../ignored\n\tEOF\n", &root, &root).is_none());
        assert!(outside_target("# touch ../ignored\necho ok", &root, &root).is_none());
        assert!(outside_target("cat <<< '../ignored'", &root, &root).is_none());
        assert!(outside_target("echo x > $OUTSIDE_VAR", &root, &root).is_none());
        assert!(outside_target("echo x > \"$OUTSIDE_VAR\"", &root, &root).is_none());
        assert!(
            outside_target(&format!("echo x 2>>\"{dest}\""), &root, &root)
                .is_some_and(|p| p == outside)
        );
        assert!(
            outside_target(&format!("cp -t '{dest}' a b"), &root, &root)
                .is_some_and(|p| p == outside)
        );
        assert!(
            outside_target(&format!("cp --target-directory={dest} a"), &root, &root)
                .is_some_and(|p| p == outside)
        );
        assert!(
            outside_target(&format!("FOO=1 touch '{dest}'"), &root, &root)
                .is_some_and(|p| p == outside)
        );
    }
}
