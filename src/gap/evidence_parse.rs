use super::{Outcome, TestRunRecord, Validity};
use regex::Regex;
use std::collections::HashSet;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

pub(super) fn direct_check_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(concat!(
            r"^(?:(?:uv|poetry|pdm|hatch)\s+run\s+)?(?:",
            r"(?:npm|pnpm|yarn|bun)\s+(?:run\s+)?(?:t|test|check|lint|typecheck|build|verify)(?::[\w-]+)?",
            r"|node\s+(?:--test|[^\s]*\b(?:test|spec)[^\s]*\.[cm]?[jt]s)",
            r"|(?:npx\s+|pnpm\s+exec\s+)?(?:vitest|jest|tsc|eslint)",
            r"|(?:python[\d.]*(?:[ \t]+-B)?[ \t]+-m[ \t]+)?(?:pytest|unittest|mypy|pyright|tox|nox)",
            r"|ruff\s+check",
            r"|(?:python[\d.]*|bash|sh)\s+(?:-\w+\s+)*(?:[^\s]*[/_.-])?tests?(?:[/_.-][^\s]*)?\.(?:py|sh)",
            r"|cargo\s+(?:test|check|build|clippy|nextest\s+run|fmt\s+(?:[^\s;&|<>]+\s+)*--check)",
            r"|go\s+(?:test|vet|build)|golangci-lint",
            r"|bazel\s+(?:test|build)|zig\s+(?:test|build)|(?:bundle\s+exec\s+)?rspec",
            r"|(?:make|just)\s+(?:test|check|lint|build|verify)|ctest",
            r"|(?:\./)?(?:mvnw?|gradlew?)\s+(?:test|check|build|verify)",
            r"|dotnet\s+(?:test|build)|deno\s+(?:test|check|lint)|swift\s+(?:test|build)",
            r")(?:\s|$|[;&|>])"
        ))
        .unwrap()
    })
}

fn trailing_redirection_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r#"(?:[ \t]+[12]?>&[12]|[ \t]+(?:[12]?>>?|&>>?)[ \t]*(?:"[^"$`\\;&|<>\r\n]*"|'[^'\r\n]*'|[A-Za-z0-9_./:@%+=,-]+))$"#,
        )
        .unwrap()
    })
}

/// Strip benign trailing output redirections (`> out.log`, `>> out.log`, `2>&1`, `&> out.log`)
/// without stripping pipes, command separators (including newlines), or input redirection.
pub(super) fn strip_benign_redirections(mut cmd: &str) -> &str {
    loop {
        cmd = cmd.trim();
        let Some(m) = trailing_redirection_re().find(cmd) else {
            return cmd;
        };
        let before = &cmd[..m.start()];
        if before.ends_with(['\n', '\r']) {
            return cmd;
        }
        cmd = before;
    }
}

/// Strip only benign redirections and `time`/`stdbuf` wrappers that neither
/// change what runs nor what environment/timeout applies.
fn unwrap_display_step(cmd: &str) -> &str {
    static TIME: OnceLock<Regex> = OnceLock::new();
    static STDBUF: OnceLock<Regex> = OnceLock::new();
    let time_re = TIME
        .get_or_init(|| Regex::new(r"^time\s+(?:(?:-[pv]|--portability|--verbose)\s+)*").unwrap());
    let stdbuf_re = STDBUF.get_or_init(|| {
        Regex::new(r"^stdbuf\s+(?:(?:-[ioe]\s*\S+|--(?:input|output|error)=\S+)\s+)+").unwrap()
    });
    let mut core = strip_benign_redirections(cmd);
    loop {
        if let Some(found) = time_re.find(core) {
            core = &core[found.end()..];
            continue;
        }
        if let Some(found) = stdbuf_re.find(core) {
            core = &core[found.end()..];
            continue;
        }
        break;
    }
    core.trim()
}

/// Strip leading `cd DIR &&`, benign trailing redirections, and `time`/`stdbuf`,
/// while keeping environment variable assignments, `env`, and `timeout` intact
/// so check identities and labels reflect what actually ran.
pub(super) fn unwrap_benign_context(cmd: &str) -> (Option<&str>, &str) {
    static CD: OnceLock<Regex> = OnceLock::new();
    let cd = CD.get_or_init(|| {
        Regex::new(r#"^cd\s+(?:"([^"$`\\]+)"|'([^']+)'|([^\s"'$`\\;&|<>*?()]+))\s*&&\s*"#).unwrap()
    });
    let mut core = strip_benign_redirections(cmd);
    let mut dir = None;
    if let Some(caps) = cd.captures(core) {
        dir = caps.iter().skip(1).flatten().next().map(|m| m.as_str());
        core = &core[caps[0].len()..];
    }
    (dir, unwrap_display_step(core))
}

/// The check itself, without wrapping that changes neither what runs nor how
/// its exit status reads: a leading `cd DIR &&`, variable assignments,
/// `env`/`timeout`/`time`/`stdbuf` wrappers, and benign trailing output redirections.
pub(super) fn unwrap_check(cmd: &str) -> (Option<&str>, &str) {
    static CD: OnceLock<Regex> = OnceLock::new();
    static VARS: OnceLock<Regex> = OnceLock::new();
    static ENV: OnceLock<Regex> = OnceLock::new();
    static TIMEOUT: OnceLock<Regex> = OnceLock::new();
    static TIME: OnceLock<Regex> = OnceLock::new();
    static STDBUF: OnceLock<Regex> = OnceLock::new();
    let cd = CD.get_or_init(|| {
        Regex::new(r#"^cd\s+(?:"([^"$`\\]+)"|'([^']+)'|([^\s"'$`\\;&|<>*?()]+))\s*&&\s*"#).unwrap()
    });
    let vars = VARS.get_or_init(|| {
        Regex::new(r#"^(?:[A-Za-z_]\w*=(?:"\$PWD"|[^\s`$;&|<>()]*)[ \t]+)+"#).unwrap()
    });
    let env_re = ENV.get_or_init(|| {
        Regex::new(
            r"^env\s+(?:(?:-i|--ignore-environment|-u\s+\w+|--unset=\w+|[A-Za-z_]\w*=[^\s`$;&|<>()]*|--)\s+)*",
        )
        .unwrap()
    });
    let timeout_re = TIMEOUT.get_or_init(|| {
        Regex::new(
            r"^timeout\s+(?:(?:--foreground|--preserve-status|-v|--verbose|(?:-[ks]|--signal|--kill-after)(?:=|\s+)\S+)\s+)*\d+(?:\.\d+)?[smhd]?\s+",
        )
        .unwrap()
    });
    let time_re = TIME
        .get_or_init(|| Regex::new(r"^time\s+(?:(?:-[pv]|--portability|--verbose)\s+)*").unwrap());
    let stdbuf_re = STDBUF.get_or_init(|| {
        Regex::new(r"^stdbuf\s+(?:(?:-[ioe]\s*\S+|--(?:input|output|error)=\S+)\s+)+").unwrap()
    });

    let mut core = strip_benign_redirections(cmd);
    let mut dir = None;
    loop {
        if dir.is_none()
            && let Some(caps) = cd.captures(core)
        {
            dir = caps.iter().skip(1).flatten().next().map(|m| m.as_str());
            core = &core[caps[0].len()..];
            continue;
        }
        if let Some(found) = vars.find(core) {
            core = &core[found.end()..];
            continue;
        }
        if let Some(found) = env_re.find(core) {
            core = &core[found.end()..];
            continue;
        }
        if let Some(found) = timeout_re.find(core) {
            core = &core[found.end()..];
            continue;
        }
        if let Some(found) = time_re.find(core) {
            core = &core[found.end()..];
            continue;
        }
        if let Some(found) = stdbuf_re.find(core) {
            core = &core[found.end()..];
            continue;
        }
        break;
    }
    (dir, core.trim())
}

pub(crate) fn without_pipefail(cmd: &str) -> &str {
    let cmd = cmd.trim();
    cmd.strip_prefix("set -o pipefail")
        .and_then(|rest| rest.strip_prefix([';', '\n']))
        .unwrap_or(cmd)
        .trim()
}

pub(crate) fn is_check(cmd: &str) -> bool {
    let cmd = without_pipefail(cmd);
    let core = unwrap_check(cmd).1;
    is_direct_check(core)
        || check_after_python_heredoc(core).is_some()
        || and_chain(core).is_some_and(|parts| parts.into_iter().any(is_direct_check))
}

fn is_simple_heredoc_setup(prefix: &str) -> bool {
    if matches!(
        prefix,
        "python -" | "python3 -" | "python -B -" | "python3 -B -"
    ) {
        return true;
    }
    let Some(rest) = prefix.strip_prefix("cat") else {
        return false;
    };
    let rest = rest.trim_start();
    if rest.len() == prefix.len() - 3 {
        return false;
    }
    let Some(target) = rest.strip_prefix(">>").or_else(|| rest.strip_prefix('>')) else {
        return false;
    };
    let target = target.trim();
    !target.is_empty()
        && !target.chars().any(|c| {
            c.is_whitespace()
                || matches!(
                    c,
                    '&' | ';'
                        | '|'
                        | '`'
                        | '$'
                        | '<'
                        | '>'
                        | '('
                        | ')'
                        | '#'
                        | '*'
                        | '?'
                        | '\''
                        | '"'
                )
        })
}

/// Recognize two top-level commands with a literal Python or `cat` heredoc body.
/// Never scan the body for commands or try to interpret general Bash syntax.
pub(super) fn check_after_python_heredoc(cmd: &str) -> Option<&str> {
    let (header, body) = cmd.split_once('\n')?;
    let (python, delimiter) = header.split_once("<<")?;
    if !is_simple_heredoc_setup(python.trim()) {
        return None;
    }
    let delimiter = delimiter.trim();
    let end = delimiter
        .strip_prefix('\'')
        .and_then(|s| s.strip_suffix('\''))
        .or_else(|| {
            delimiter
                .strip_prefix('"')
                .and_then(|s| s.strip_suffix('"'))
        })?;
    if end.is_empty() || !end.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_') {
        return None;
    }
    let mut remaining = body;
    while let Some((line, rest)) = remaining.split_once('\n') {
        if line == end {
            let check = rest.trim();
            return (!has_compound_shell_ops(check)
                && !check.contains(['$', '#', '\\', '(', ')'])
                && matches!(
                    check.split_whitespace().collect::<Vec<_>>().as_slice(),
                    ["pytest", ..]
                        | ["python" | "python3", "-m", "pytest", ..]
                        | ["python" | "python3", "-B", "-m", "pytest", ..]
                ))
            .then_some(check);
        }
        remaining = rest;
    }
    None
}

fn is_direct_check(cmd: &str) -> bool {
    direct_check_re().is_match(cmd)
}

/// The steps of a plain `a && b && c`, unwrapped, or `None` for anything else.
/// Only here does exit status 0 prove that every step ran and succeeded, so
/// whatever could end the shell early, hide a status or change the directory
/// disqualifies the whole command.
pub(super) fn and_chain(cmd: &str) -> Option<Vec<&str>> {
    const DISQUALIFYING: &[&str] = &[
        "!", "exit", "exec", "return", "trap", "eval", "source", ".", "set", "shopt", "alias",
        "enable", "builtin", "command", "kill", "cd", "pushd", "popd", "break", "continue", "if",
        "then", "else", "elif", "fi", "while", "until", "for", "do", "done", "case", "esac",
        "select", "function", "coproc", "{", "}",
    ];
    // Same length as `cmd`, with quoted text blanked out.
    let mut plain = Vec::with_capacity(cmd.len());
    let mut quote = None;
    let mut bytes = cmd.bytes().peekable();
    while let Some(b) = bytes.next() {
        match (quote, b) {
            (Some(q), _) if b == q => quote = None,
            (Some(b'"'), b'`') => return None,
            (Some(b'"'), b'$') if bytes.peek() == Some(&b'(') => return None,
            (Some(b'"'), b'\\') => {
                bytes.next()?;
                plain.push(b'_');
            }
            (Some(_), _) => {}
            (None, b'\'' | b'"') => quote = Some(b),
            (None, b';' | b'|' | b'`' | b'\\' | b'(' | b')' | b'\n' | b'\r') => return None,
            (None, b'#') if plain.last().is_none_or(u8::is_ascii_whitespace) => return None,
            (None, _) => {
                plain.push(b);
                continue;
            }
        }
        plain.push(b'_');
    }
    if quote.is_some() {
        return None;
    }
    let mut parts = Vec::new();
    let mut start = 0;
    let mut ends: Vec<usize> = plain
        .windows(2)
        .enumerate()
        .filter(|(_, pair)| *pair == b"&&")
        .map(|(at, _)| at)
        .collect();
    if ends.is_empty() {
        return None;
    }
    ends.push(cmd.len());
    for end in ends {
        // `&&&` would overlap; leave such input to the shell's own error.
        let raw = cmd.get(start..end)?;
        let lead = raw.len() - raw.trim_start().len();
        let step = strip_benign_redirections(raw);
        let from = start + lead;
        // Another operator is left: a job in the background, input from a file.
        if plain[from..from + step.len()]
            .iter()
            .any(|b| matches!(b, b'&' | b'<' | b'>'))
        {
            return None;
        }
        let core_step = unwrap_check(step).1;
        let word = core_step.split_whitespace().next()?;
        // `'exit' 0` and `$CMD` are only known to the shell.
        let literal = word
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_-./+:@%[".contains(&b));
        if !literal || DISQUALIFYING.contains(&word) {
            return None;
        }
        parts.push(unwrap_display_step(step));
        start = end + 2;
    }
    Some(parts)
}

pub(crate) fn has_nonzero_exit_header(content: &str) -> bool {
    content
        .strip_prefix("Error: ")
        .unwrap_or(content)
        .lines()
        .next()
        .and_then(|line| line.strip_prefix("Command exited with code "))
        .and_then(|code| code.trim().parse::<u8>().ok())
        .is_some_and(|code| code > 0)
}

/// Match the harness's exit error, not a generic tool/setup error. Timeout,
/// missing executables and signal-style statuses don't identify a check result.
fn has_check_exit_error(content: &str) -> bool {
    content
        .strip_prefix("Error: ")
        .unwrap_or(content)
        .lines()
        .next()
        .and_then(|line| line.strip_prefix("Command exited with code "))
        .and_then(|code| code.trim().parse::<u8>().ok())
        .is_some_and(|code| (1..124).contains(&code))
}

fn non_exec_flags_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?:^|\s)--(?:help|version|listTests|collect-only|dry-run|if-present|showConfig|no-run)\b|\s-h(?:\s|$)").unwrap()
    })
}

fn zero_tests_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)(?:\bran 0 tests?\b|\brunning 0 tests\b|\bcollected 0 items\b|\bno tests ran\b|\bno tests to run\b|\b0 passed\b|\b0 tests?\s+run\b|\b0 specs\b|\b\d+ (?:skipped|xfailed|deselected) in [\d.]+s\b)").unwrap()
    })
}

fn positive_pass_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)(?:\b[1-9]\d*\s+passed\b|\btest result:\s*ok\.\s*[1-9]\d*\s+passed\b|\bpassed:\s*[1-9]\d*\b)").unwrap()
    })
}

fn ansi_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\x1b\[[0-9;]*m").unwrap())
}

pub(super) fn has_failure_summary(content: &str) -> bool {
    fail_summary_re().is_match(&strip_ansi(content))
}

fn fail_summary_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(concat!(
            r"(?im)^[ \t]*(?:",
            r"ℹ\s+fail\s+[1-9]\d*|# fail [1-9]\d*",
            r"|(?:Tests?(?: Suites)?:[ \t]*|=+[ \t]+)?(?:\d+ (?:passed|skipped|deselected),[ \t]*)*[1-9]\d* failed\b",
            r"|FAILED \((?:failures|errors)=[1-9]",
            r"|test result: FAILED\.",
            r"|FAIL\s+\S)",
        ))
        .unwrap()
    })
}

fn secret_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)((?:token|password|secret|api[_-]?key|bearer)\b[\s=:]+)\S+").unwrap()
    })
}

fn counts_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"(?im)^(?:ℹ |# )?(?:tests|pass|fail|skipped) +\d+\b|\b\d+ (?:passed|failed|skipped)\b",
        )
        .unwrap()
    })
}

pub fn has_compound_shell_ops(cmd: &str) -> bool {
    let core = strip_benign_redirections(cmd);
    core.contains(';')
        || core.contains('&')
        || core.contains('|')
        || core.contains('`')
        || core.contains('<')
        || core.contains('>')
        || core.contains('\r')
        || core.contains('\n')
        || core.contains("$(")
}

fn strip_ansi(text: &str) -> String {
    ansi_re().replace_all(text, "").into_owned()
}

pub fn display_sanitized(text: &str, limit: usize) -> String {
    let cleaned: String = text
        .chars()
        .map(|c| {
            let cp = c as u32;
            if cp <= 0x1f
                || cp == 0x7f
                || (0x202a..=0x202e).contains(&cp)
                || (0x2066..=0x2069).contains(&cp)
            {
                ' '
            } else {
                c
            }
        })
        .collect();
    let redacted = secret_re().replace_all(&cleaned, "${1}[redacted]");
    let chars: Vec<char> = redacted.chars().collect();
    if chars.len() > limit && limit > 1 {
        let mut s: String = chars[..limit - 1].iter().collect();
        s.push('…');
        s
    } else {
        redacted.into_owned()
    }
}

pub(super) fn extract_counts(text: &str) -> String {
    let clean = strip_ansi(text);
    let matches: Vec<&str> = counts_re().find_iter(&clean).map(|m| m.as_str()).collect();
    if matches.is_empty() {
        return String::new();
    }
    let start = matches.len().saturating_sub(4);
    matches[start..].join(", ")
}

pub(super) fn rel_path(raw: &str, cwd: &Path) -> String {
    let p = Path::new(raw);
    if !p.is_absolute() {
        return raw.strip_prefix("./").unwrap_or(raw).to_string();
    }
    match p.strip_prefix(cwd) {
        Ok(rel) if !rel.as_os_str().is_empty() => rel.to_string_lossy().into_owned(),
        _ => raw.to_string(),
    }
}

fn executable_checks(checks: &[&str]) -> bool {
    !(checks.is_empty()
        || checks.iter().any(|step| {
            non_exec_flags_re().is_match(step)
                || (step.starts_with("cargo test ")
                    && step.split_whitespace().any(|s| s == "--list"))
                || (step.starts_with("go test ")
                    && step
                        .split_whitespace()
                        .any(|s| s == "-list" || s.starts_with("-list=")))
                || (step.split_whitespace().any(|s| s == "pytest")
                    && step.split_whitespace().any(|s| s == "--co"))
                || (step.starts_with("make ")
                    && step.split_whitespace().any(|arg| {
                        arg == "--ignore-errors"
                            || arg.strip_prefix('-').is_some_and(|flags| {
                                !flags.starts_with('-') && flags.contains(['i', 'n', 'q', 't'])
                            })
                    }))
        }))
}

/// Only attribute a stage to a test when it is the first command of a
/// simple pipeline. A filter's exit code is never the test's exit code.
pub(super) fn check_status(cmd: &str, code: Option<i32>, rows: &[Vec<i32>], text: &str) -> Outcome {
    let Some(code) = code else {
        return Outcome::Unknown;
    };
    let (cd, core) = unwrap_benign_context(cmd);
    if let Some(check) = check_after_python_heredoc(core) {
        // Bash recorded both simple commands. A skipped check, failed setup
        // or missing capture cannot establish the result of this check.
        return match rows.get(usize::from(cd.is_some())..) {
            Some([setup, test]) if setup.as_slice() == [0] && test.as_slice() == [code] => {
                check_status(check, Some(code), &[], text)
            }
            _ => Outcome::Unknown,
        };
    }
    let mut check = core;
    let mut result = code;
    let mut masked = false;
    if has_compound_shell_ops(core) && and_chain(core).is_none() {
        let mut parts = core.split([';', '\n']);
        let first = parts.next().unwrap_or("").trim();
        masked = parts.any(|p| !p.trim().is_empty());
        let (program, filters) = first
            .split_once('|')
            .map_or((first, None), |(p, f)| (p, Some(f)));
        check = strip_benign_redirections(program);
        if check.contains(['&', ';', '|', '`', '(', ')', '#'])
            || first.contains("||")
            || filters.is_some_and(|s| s.contains("&&") || s.trim().is_empty())
            || !is_direct_check(unwrap_check(check).1)
        {
            return Outcome::Unknown;
        }
        let Some(row) = rows.get(usize::from(cd.is_some())) else {
            return Outcome::Unknown;
        };
        // Quoted regex patterns in filters can themselves contain pipes.
        // Use the observed width instead of counting literal pipe characters.
        if row.is_empty() || (row.len() > 1) != filters.is_some() {
            return Outcome::Unknown;
        }
        result = row[0];
    } else if code != 0
        && (cd.is_some()
            || and_chain(core)
                .is_some_and(|steps| steps.iter().any(|s| !is_direct_check(unwrap_check(s).1))))
    {
        return Outcome::Unknown;
    }
    let steps = and_chain(check).unwrap_or_else(|| vec![check]);
    let checks: Vec<_> = steps
        .into_iter()
        .map(|step| unwrap_check(step).1)
        .filter(|s| is_direct_check(s))
        .collect();
    if !executable_checks(&checks) {
        return Outcome::Unknown;
    }
    // Test discovery can exit with code 5 when the suite is empty.
    if result == 5
        && (zero_tests_re().is_match(text)
            || check
                .split_whitespace()
                .any(|word| matches!(word, "pytest" | "unittest")))
    {
        return Outcome::Unknown;
    }
    if result != 0 {
        return if (1..124).contains(&result) {
            Outcome::Failed
        } else {
            Outcome::Unknown
        };
    }
    if masked {
        return Outcome::Unknown;
    }
    // Successful user output may itself contain a quoted exit header.
    infer_clean_success(text)
}

/// Compatibility path for old journals without structured process records.
pub fn infer_test_outcome(is_error: bool, content: &str, cmd: &str) -> Outcome {
    let trimmed = cmd.trim();
    let chain = and_chain(trimmed);
    if chain.is_none() && has_compound_shell_ops(cmd) {
        return Outcome::Unknown;
    }
    let steps = chain.unwrap_or_else(|| vec![trimmed]);
    let checks: Vec<&str> = steps
        .iter()
        .map(|step| unwrap_check(step).1)
        .filter(|core| is_direct_check(core))
        .collect();
    if !executable_checks(&checks) {
        return Outcome::Unknown;
    }
    if is_error || has_nonzero_exit_header(content) {
        // Which step of a chain failed is not known. It was a check for sure
        // only if there is nothing else in it.
        return if !has_check_exit_error(content) || checks.len() < steps.len() {
            Outcome::Unknown
        } else {
            Outcome::Failed
        };
    }
    infer_clean_success(content)
}

// A runner can exit zero after discovering tests but skipping every one.
// Do not count a single skipped test against a mixed passing suite.
fn no_executed_tests(text: &str) -> bool {
    static UNITTEST: OnceLock<Regex> = OnceLock::new();
    let unittest = UNITTEST.get_or_init(|| {
        Regex::new(r"(?m)^Ran (\d+) tests? in [\d.]+s\r?\n\r?\nOK \(skipped=(\d+)\)\r?$").unwrap()
    });
    if unittest.captures_iter(text).any(|m| m[1] == m[2]) {
        return true;
    }
    static NODE: OnceLock<Regex> = OnceLock::new();
    let node =
        NODE.get_or_init(|| Regex::new(r"(?m)^(?:ℹ|#)\s+pass[ \t]+(\d+)[ \t]*\r?$").unwrap());
    let mut zero = false;
    for m in node.captures_iter(text) {
        if &m[1] != "0" {
            return false;
        }
        zero = true;
    }
    zero
}

fn infer_clean_success(content: &str) -> Outcome {
    let clean = strip_ansi(content);
    if fail_summary_re().is_match(&clean)
        || no_executed_tests(&clean)
        || (zero_tests_re().is_match(&clean) && !positive_pass_re().is_match(&clean))
    {
        Outcome::Unknown
    } else {
        Outcome::Passed
    }
}

pub fn extract_check_keys(cmd: &str) -> Vec<String> {
    let trimmed = cmd.trim();
    if is_check(trimmed) {
        vec![trimmed.to_string()]
    } else {
        Vec::new()
    }
}

const GIT_PROBE_TIMEOUT: Duration = Duration::from_secs(2);

pub(super) enum GitProbe {
    Ok(String),
    Failed,
    TimedOut,
}

pub(super) fn run_git_with_timeout(cwd: &Path, args: &[&str], timeout: Duration) -> GitProbe {
    let mut cmd = Command::new("git");
    cmd.args(args)
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt as _;
        cmd.creation_flags(0x08000000); // CREATE_NO_WINDOW
    }
    let Ok(mut child) = cmd.spawn() else {
        return GitProbe::Failed;
    };

    let Some(mut stdout) = child.stdout.take() else {
        let _ = child.kill();
        return GitProbe::Failed;
    };
    let (send, output) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = stdout.read_to_end(&mut buf);
        let _ = send.send(buf);
    });

    let start = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                // A helper started by git may keep the pipe open after git is
                // gone. The time limit covers that too.
                let left = timeout
                    .saturating_sub(start.elapsed())
                    .max(Duration::from_millis(50));
                let Ok(bytes) = output.recv_timeout(left) else {
                    return GitProbe::TimedOut;
                };
                return if status.success() {
                    GitProbe::Ok(String::from_utf8_lossy(&bytes).into_owned())
                } else {
                    GitProbe::Failed
                };
            }
            Ok(None) => {
                if start.elapsed() >= timeout {
                    let _ = child.kill();
                    let _ = child.wait();
                    return GitProbe::TimedOut;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                return GitProbe::Failed;
            }
        }
    }
}

/// Directories Git ignores as a whole, relative to `cwd`. Single ignored files,
/// such as a local settings file, are deliberately not included.
pub fn ignored_directories(cwd: &Path) -> HashSet<PathBuf> {
    let args = ["ls-files", "-oi", "--exclude-standard", "--directory", "-z"];
    let GitProbe::Ok(raw) = run_git_with_timeout(cwd, &args, GIT_PROBE_TIMEOUT) else {
        return HashSet::new();
    };
    raw.split('\0')
        .filter_map(|path| path.strip_suffix('/'))
        .map(PathBuf::from)
        .collect()
}

pub(super) fn format_checks(checks: &[TestRunRecord]) -> String {
    if checks.is_empty() {
        return "No direct check observed.".into();
    }
    let mut lines = Vec::new();
    for run in checks.iter().take(4) {
        let outcome = match run.passed {
            Some(true) => "passed",
            Some(false) => "failed",
            None => "unknown",
        };
        let reason = run
            .reason
            .as_ref()
            .map(|r| format!(" ({r})"))
            .unwrap_or_default();
        let summary = if run.summary.is_empty() {
            String::new()
        } else {
            format!(" · {}", display_sanitized(&run.summary, 65))
        };
        let note = if run.process_note.is_empty() {
            String::new()
        } else {
            format!(" · {}", run.process_note)
        };
        lines.push(format!(
            "#{} {:?} · {outcome}{reason} · {}{summary}{note}",
            run.seq, run.validity, run.cmd
        ));
    }
    if checks.len() > lines.len() {
        let older = &checks[lines.len()..];
        let failed = older.iter().filter(|r| r.passed == Some(false)).count();
        let stale = older
            .iter()
            .filter(|r| r.validity == Validity::Stale)
            .count();
        let unknown = older
            .iter()
            .filter(|r| r.validity == Validity::Unknown)
            .count();
        if failed > 0 {
            lines.push(format!(
                "{} older checks omitted ({failed} failed, {stale} stale, {unknown} unknown validity)",
                older.len()
            ));
        } else {
            lines.push(format!(
                "{} older checks omitted ({stale} stale, {unknown} unknown validity)",
                older.len()
            ));
        }
    }
    lines.join("\n")
}

#[cfg(test)]
mod parse_fidelity_tests {
    use super::*;

    #[test]
    fn no_run_and_zero_test_runs_do_not_record_passed() {
        assert_eq!(
            infer_test_outcome(false, "Finished test profile", "cargo test --no-run"),
            Outcome::Unknown
        );
        assert_eq!(
            infer_test_outcome(
                false,
                "running 0 tests\ntest result: ok. 0 passed; 0 failed",
                "cargo test nonexistent_filter"
            ),
            Outcome::Unknown
        );
        assert_eq!(
            infer_test_outcome(
                false,
                "collected 0 items\nno tests ran in 0.01s",
                "pytest -k nonexistent"
            ),
            Outcome::Unknown
        );
        // Workspace cargo test where one crate has 0 tests and another passes 5 tests still passes.
        assert_eq!(
            infer_test_outcome(
                false,
                "running 0 tests\ntest result: ok. 0 passed; 0 failed\nrunning 5 tests\ntest result: ok. 5 passed; 0 failed",
                "cargo test"
            ),
            Outcome::Passed
        );
    }
}
