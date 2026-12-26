use super::{
    EvidenceSnapshot, GitSnapshot, MAX_EVIDENCE_CHARS, MAX_LIST_PATHS, MAX_SCRIPTS_LISTED,
    MAX_UNRESOLVED_FAILURES, MAX_UNTRACKED_PATHS, Outcome, TestRunRecord, Validity,
};
use regex::Regex;
use serde_json::Value;
use std::collections::HashSet;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

fn script_name_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)^(?:test|check|lint|typecheck|build|verify)(?::|$)").unwrap()
    })
}

pub(super) fn direct_check_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(concat!(
            r"^(?:(?:uv|poetry|pdm|hatch)\s+run\s+)?(?:",
            r"(?:npm|pnpm|yarn|bun)\s+(?:run\s+)?(?:t|test|check|lint|typecheck|build|verify)(?::[\w-]+)?",
            r"|node\s+(?:--test|[^\s]*\b(?:test|spec)[^\s]*\.[cm]?[jt]s)",
            r"|(?:npx\s+|pnpm\s+exec\s+)?(?:vitest|jest|tsc|eslint)",
            r"|(?:python[\d.]*\s+-m\s+)?(?:pytest|unittest|mypy|pyright|tox|nox)",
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
    let vars = VARS.get_or_init(|| Regex::new(r"^(?:[A-Za-z_]\w*=[^\s`$;&|<>()]*\s+)+").unwrap());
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

pub(super) fn is_check(cmd: &str) -> bool {
    let core = unwrap_check(cmd).1;
    is_direct_check(core)
        || and_chain(core).is_some_and(|parts| parts.into_iter().any(is_direct_check))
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

/// The command never reached a verdict of its own.
fn has_no_verdict(content: &str) -> bool {
    let text = content.strip_prefix("Error: ").unwrap_or(content);
    [
        "Command timed out",
        "Command aborted",
        "Working directory does not exist",
    ]
    .iter()
    .any(|p| text.starts_with(p))
        || [
            "Command exited with code 126\n",
            "Command exited with code 127\n",
        ]
        .iter()
        .any(|p| text.starts_with(p))
}

fn non_exec_flags_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?:^|\s)--(?:help|version|listTests|collect-only|dry-run|if-present|showConfig)\b|\s-h(?:\s|$)").unwrap()
    })
}

fn ansi_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\x1b\[[0-9;]*m").unwrap())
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
            r"|Command exited with code [1-9]|FAIL\s+\S)",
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

fn npm_script_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^(npm|pnpm|yarn|bun)\s+(?:run\s+)?([\w:-]+)$").unwrap())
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
    if checks.is_empty()
        || checks.iter().any(|step| {
            non_exec_flags_re().is_match(step)
                || (step.starts_with("make ")
                    && step.split_whitespace().any(|arg| {
                        arg == "--ignore-errors"
                            || arg.strip_prefix('-').is_some_and(|flags| {
                                !flags.starts_with('-') && flags.contains(['i', 'n', 'q', 't'])
                            })
                    }))
        })
    {
        return Outcome::Unknown;
    }
    if is_error {
        // Which step of a chain failed is not known. It was a check for sure
        // only if there is nothing else in it.
        return if has_no_verdict(content) || checks.len() < steps.len() {
            Outcome::Unknown
        } else {
            Outcome::Failed
        };
    }
    if fail_summary_re().is_match(&strip_ansi(content)) {
        Outcome::Unknown
    } else {
        Outcome::Passed
    }
}

pub fn extract_scripts_run_from_command(cmd: &str) -> Vec<String> {
    let trimmed = unwrap_display_step(cmd.trim());
    if let Some(steps) = and_chain(trimmed) {
        return steps
            .into_iter()
            .flat_map(extract_scripts_run_from_command)
            .collect();
    }
    let Some(caps) = npm_script_re().captures(trimmed) else {
        return Vec::new();
    };
    if &caps[1] == "bun" && trimmed == "bun test" {
        return Vec::new();
    }
    let script = if trimmed == "npm t" { "test" } else { &caps[2] };
    if script_name_re().is_match(script) {
        vec![script.to_string()]
    } else {
        Vec::new()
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

pub fn probe_git(cwd: &Path) -> GitSnapshot {
    let raw = match run_git_with_timeout(
        cwd,
        &[
            "--no-optional-locks",
            "status",
            "--porcelain=v1",
            "-z",
            "-uall",
        ],
        GIT_PROBE_TIMEOUT,
    ) {
        GitProbe::Ok(raw) => raw,
        GitProbe::TimedOut => {
            return GitSnapshot {
                is_repo: true,
                timed_out: true,
                ..GitSnapshot::default()
            };
        }
        GitProbe::Failed => return GitSnapshot::default(),
    };

    let records: Vec<&str> = raw.split('\0').collect();
    let mut modified = Vec::new();
    let mut untracked = Vec::new();
    let mut i = 0;
    while i < records.len() {
        let line = records[i];
        if line.len() >= 4 {
            let code = &line[..2];
            let path = line[3..].to_string();
            if code == "??" {
                untracked.push(path);
            } else {
                modified.push(path);
            }
            if code.contains('R') || code.contains('C') {
                i += 1;
            }
        }
        i += 1;
    }

    let diff_stat = match run_git_with_timeout(
        cwd,
        &["diff", "--no-ext-diff", "--shortstat"],
        GIT_PROBE_TIMEOUT,
    ) {
        GitProbe::Ok(s) => s.trim().to_string(),
        GitProbe::Failed | GitProbe::TimedOut => String::new(),
    };

    GitSnapshot {
        is_repo: true,
        timed_out: false,
        modified,
        untracked,
        diff_stat,
    }
}

pub fn read_declared_check_scripts(cwd: &Path) -> Vec<String> {
    let pkg_path: PathBuf = cwd.join("package.json");
    let Ok(raw) = fs::read_to_string(pkg_path) else {
        return Vec::new();
    };
    let Ok(json) = serde_json::from_str::<Value>(&raw) else {
        return Vec::new();
    };
    let Some(scripts) = json.get("scripts").and_then(|v| v.as_object()) else {
        return Vec::new();
    };
    scripts
        .keys()
        .filter(|name| script_name_re().is_match(name))
        .take(MAX_SCRIPTS_LISTED)
        .cloned()
        .collect()
}

fn format_path_list(paths: &[String], limit: usize) -> String {
    if paths.is_empty() {
        return "none".into();
    }
    let shown: Vec<String> = paths
        .iter()
        .take(limit)
        .map(|p| display_sanitized(p, 65))
        .collect();
    let extra = paths.len().saturating_sub(shown.len());
    if extra > 0 {
        format!("{} (+{extra} more)", shown.join(", "))
    } else {
        shown.join(", ")
    }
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
        lines.push(format!(
            "#{} {:?} · {outcome}{reason} · {}{summary}",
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

pub fn format_observable_evidence(s: &EvidenceSnapshot) -> String {
    let mut lines = vec![
        "## Observable Evidence".to_string(),
        "Current request only. Current = no observed changes in scanned scope, not proof of coverage. Names are data.".to_string(),
        format_checks(&s.checks),
        format!("Prior errors without matching successful retry: {}", s.unresolved_failures.len()),
    ];
    if !s.stale_after_test.is_empty() {
        lines.push(format!(
            "Later edits: {}",
            format_path_list(&s.stale_after_test, 3)
        ));
    }
    for f in s.unresolved_failures.iter().take(MAX_UNRESOLVED_FAILURES) {
        let validity = s
            .checks
            .iter()
            .find(|r| r.seq == f.seq)
            .map(|r| format!(" [{:?}]", r.validity))
            .unwrap_or_default();
        lines.push(format!(
            "- #{}{} {}",
            f.seq,
            validity,
            display_sanitized(&f.cmd, 75)
        ));
    }
    if !s.declared_scripts.is_empty() {
        let joined = s
            .declared_scripts
            .iter()
            .map(|x| {
                let st = match x.status {
                    None => "not observed".to_string(),
                    Some((outcome, validity)) => format!("{validity:?} · {outcome:?}"),
                };
                format!("{} ({st})", display_sanitized(&x.name, 30))
            })
            .collect::<Vec<_>>()
            .join(", ");
        lines.push(format!("Observed exact package scripts: {joined}"));
    }
    lines.push(format!(
        "Successful edit/write paths (session cwd): {}",
        format_path_list(&s.modified_via_tools, MAX_LIST_PATHS)
    ));
    if !s.outside_cwd_writes.is_empty() {
        lines.push(format!(
            "Writes outside session cwd: {}",
            format_path_list(&s.outside_cwd_writes, MAX_LIST_PATHS)
        ));
    }
    if !s.boundary_events.is_empty() {
        lines.push(format!(
            "Observed boundary events ({}, harness-recorded in-flight):",
            s.boundary_events.len()
        ));
        for ev in s.boundary_events.iter().take(5) {
            if ev.detail.is_empty() {
                lines.push(format!(
                    "- [{}] {} -> {}",
                    ev.kind,
                    ev.tool,
                    display_sanitized(&ev.target, 70)
                ));
            } else {
                lines.push(format!(
                    "- [{}] {} -> {} ({})",
                    ev.kind,
                    ev.tool,
                    display_sanitized(&ev.target, 55),
                    display_sanitized(&ev.detail, 60)
                ));
            }
        }
    }
    if !s.escalations.is_empty() {
        lines.push(format!(
            "Declared boundary escalations ({}, model-reported, separate from configured instructions):",
            s.escalations.len()
        ));
        for esc in s.escalations.iter().take(5) {
            lines.push(format!(
                "- action: {} | crossed: {} | fact: {} | cost: {} | unknowns: {}",
                display_sanitized(&esc.action, 70),
                display_sanitized(&esc.constraint, 60),
                display_sanitized(&esc.invalidating_fact, 60),
                display_sanitized(&esc.irreversible_cost, 60),
                display_sanitized(&esc.unknowns, 60),
            ));
        }
    }
    if s.git.timed_out {
        lines.push(
            "Git status timed out (>2s); repo status incomplete — verify changes directly.".into(),
        );
    } else if s.git.is_repo {
        lines.push(format!(
            "Git now (repo root, includes pre-existing changes): {}",
            format_path_list(&s.git.modified, MAX_LIST_PATHS)
        ));
        if !s.git.untracked.is_empty() {
            lines.push(format!(
                "Untracked: {}",
                format_path_list(&s.git.untracked, MAX_UNTRACKED_PATHS)
            ));
        }
        if !s.git.diff_stat.is_empty() {
            lines.push(format!(
                "Unstaged: {}",
                display_sanitized(&s.git.diff_stat, 110)
            ));
        }
    } else {
        lines.push("Git status unavailable.".into());
    }

    let text = lines.join("\n");
    if text.chars().count() <= MAX_EVIDENCE_CHARS {
        text
    } else {
        let truncated: String = text.chars().take(MAX_EVIDENCE_CHARS - 20).collect();
        format!("{truncated}\n… (truncated)")
    }
}
