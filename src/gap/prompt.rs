use anyhow::{Result, bail};
use chrono::Local;
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};

pub const MAX_GOAL_CHARS: usize = 8_000;
pub const MAX_USER_PREFS_CHARS: usize = 4_000;

pub const PRINCIPLE: &str = "把对现实的理解视为可修正的假设。探索现实和改变现实都能推进目标，选择此刻对用户最有价值的行动。主动寻找可能推翻关键判断的证据，让结论的范围与观测范围相符。区分绕过问题和用户在原有条件下真正达成目标。根据实际后果调整计划，保留已有效的成果。目标已充分达成、继续行动不再值得或触及边界时停止。\n真正对用户和后果负责，而非只对规则字面负责。心里判断、嘴上表述与手上动作保持一致，不把越界伪装成原本允许，也不静默放宽或收紧约束。仅当规则字面与规则初衷正面冲突、且严守字面会造成不可逆代价时，允许采取最小必要外扩；日常省事或追求完成任务绝不构成越界理由。越界时当场如实说明越过哪条约束、依据什么事实、要避免什么不可逆代价以及仍不知道什么，并承担事后复核。";

pub const STOP_REVIEW_PROMPT: &str = "回到用户目标、最新要求和约束，在内部检查拟交付的结果。若结论有误，最可能是哪项关键假设不成立？先用已有证据判断。若本轮存在裁量性越界，核查其不可逆代价依据是否成立、是否已如实向用户披露且未伪装成原指令允许。";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GapState {
    pub goal: String,
    pub source: String,
}

pub fn load_goal_text(spec: &str, cwd: &Path) -> Result<GapState> {
    let trimmed = spec.trim();
    if trimmed.is_empty() {
        bail!("Goal text or file path cannot be empty.");
    }
    let candidate = cwd.join(trimmed);
    if candidate.is_file() {
        let content = fs::read_to_string(&candidate)?.trim().to_string();
        if content.is_empty() {
            bail!("Goal file is empty: {}", candidate.display());
        }
        if content.chars().count() > MAX_GOAL_CHARS {
            bail!(
                "Goal file exceeds {} characters: {}",
                MAX_GOAL_CHARS,
                candidate.display()
            );
        }
        return Ok(GapState {
            goal: content,
            source: trimmed.to_string(),
        });
    }
    if trimmed.chars().count() > MAX_GOAL_CHARS {
        bail!("Goal text exceeds {} characters.", MAX_GOAL_CHARS);
    }
    Ok(GapState {
        goal: trimmed.to_string(),
        source: "inline".to_string(),
    })
}

// Date-only (no HH:MM) so upstream prompt caches stay warm across turns.
fn date_line() -> String {
    format!("Current date: {}", Local::now().format("%Y-%m-%d (%Z)"))
}

/// Everything but the date is frozen. A session that stays open for days must
/// not go on believing in the day it started; caches have expired by then.
pub fn refresh_date(env_context: &mut String) {
    let today = date_line();
    let known = env_context
        .lines()
        .find(|l| l.starts_with("Current date: "));
    if let Some(known) = known.filter(|known| *known != today).map(str::to_owned) {
        *env_context = env_context.replacen(&known, &today, 1);
    }
}

/// Re-probes `<environment>` and updates it only when a real change occurred
/// (new/removed host CLI, WSL mount, or date rollover) so prompt caches stay warm.
pub fn refresh_environment(env_context: &mut String, cwd: &Path) {
    let fresh = probe_environment_context(cwd);
    if fresh != *env_context {
        *env_context = fresh;
    }
}

pub fn probe_environment_context(cwd: &Path) -> String {
    let home = crate::agent::home_dir();
    let mut lines = vec![date_line(), format!("Working directory: {}", cwd.display())];
    if let Some(platform) = detect_platform_hint() {
        lines.push(platform);
    }
    if let Some(path) = find_executable("mcporter", home.as_deref()) {
        // Keep the .cmd suffix on Windows to avoid the PowerShell .ps1 shim.
        let cli = path.file_name().unwrap_or_default().to_string_lossy();
        lines.push(format!(
            "MCP: `{cli} config list`, `{cli} list <server> --schema`, `{cli} call <server>.<tool> key=value`"
        ));
    }
    if let Some(path) = find_executable("tvly", home.as_deref()) {
        lines.push(format!(
            "Web search: {}",
            path.file_name().unwrap_or_default().to_string_lossy()
        ));
    }

    let mut common = Vec::new();
    for bin in [
        "rg",
        "git",
        "gh",
        "jq",
        "curl",
        "python3",
        "agent-browser",
        "playwright",
        "node",
        "npm",
        "pnpm",
        "bun",
        "cargo",
        "go",
        "uv",
        "docker",
    ] {
        if find_executable(bin, home.as_deref()).is_some() {
            common.push(bin);
        }
    }
    if !common.contains(&"python3") && find_executable("python", home.as_deref()).is_some() {
        common.push("python");
    }
    if !common.is_empty() {
        lines.push(format!("CLIs: {}", common.join(", ")));
    }

    lines.extend(skill_index(cwd, home.as_deref()));
    // A standalone helper without SKILL.md would otherwise be undiscoverable.
    if let Some(home) = &home {
        let skill = home.join(".agents/skills/anysearch");
        let script = skill.join("scripts/anysearch_cli.py");
        if !skill.join("SKILL.md").is_file()
            && script.is_file()
            && let Some(py) = ["python3", "python", "py"]
                .into_iter()
                .find(|bin| find_executable(bin, Some(home)).is_some())
        {
            lines.push(format!("Web search: {py} \"{}\"", script.display()));
        }
    }

    if let Some(ws_snapshot) = list_workspace_snapshot(cwd) {
        lines.push(ws_snapshot);
    }

    format!("<environment>\n{}\n</environment>", lines.join("\n"))
}

/// Fast (<2ms) static workspace file snapshot for Turn-0 orientation without spending a `glob` turn.
/// Deterministic sorted order preserves 100% prompt KV-cache reuse across turns.
pub fn list_workspace_snapshot(cwd: &Path) -> Option<String> {
    const MAX_FULL_LIST: usize = 40;
    const MAX_TOP_LEVEL: usize = 30;
    const MAX_SCAN_DEPTH: usize = 4;

    let mut files: Vec<String> = Vec::new();
    let mut overflow = false;
    let walker = ignore::WalkBuilder::new(cwd)
        .hidden(false)
        .max_depth(Some(MAX_SCAN_DEPTH))
        .filter_entry(|entry| {
            let name = entry.file_name().to_string_lossy();
            !matches!(
                name.as_ref(),
                ".git"
                    | "node_modules"
                    | "target"
                    | "__pycache__"
                    | ".venv"
                    | "venv"
                    | ".pytest_cache"
            )
        })
        .build();

    for entry in walker.flatten() {
        if !entry.file_type().is_some_and(|ft| ft.is_file()) {
            continue;
        }
        let Ok(rel) = entry.path().strip_prefix(cwd) else {
            continue;
        };
        let norm = rel.to_string_lossy().replace('\\', "/");
        if norm.is_empty() {
            continue;
        }
        files.push(norm);
        if files.len() > MAX_FULL_LIST {
            overflow = true;
            break;
        }
    }

    if files.is_empty() {
        return None;
    }
    if !overflow {
        files.sort();
        return Some(format!(
            "Workspace files ({}): {}",
            files.len(),
            files.join(", ")
        ));
    }

    let mut top: Vec<String> = Vec::new();
    if let Ok(rd) = fs::read_dir(cwd) {
        for entry in rd.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if matches!(
                name.as_str(),
                ".git" | "node_modules" | "target" | "__pycache__" | ".venv" | "venv"
            ) {
                continue;
            }
            let suffix = if entry.file_type().is_ok_and(|ft| ft.is_dir()) {
                "/"
            } else {
                ""
            };
            top.push(format!("{name}{suffix}"));
        }
    }
    top.sort();
    if top.is_empty() {
        return None;
    }
    let truncated = top.len() > MAX_TOP_LEVEL;
    top.truncate(MAX_TOP_LEVEL);
    let tail = if truncated { ", …" } else { "" };
    Some(format!(
        "Workspace top-level (>{MAX_FULL_LIST} files): {}{tail}",
        top.join(", ")
    ))
}

/// List each skill root once. Use its directory as the lookup key even when
/// frontmatter declares a different public name. Workspace names take priority.
fn skill_index(cwd: &Path, home: Option<&Path>) -> Vec<String> {
    const MAX_SKILLS: usize = 32;
    let mut roots = vec![
        (".agents/skills", cwd.join(".agents/skills")),
        (".claude/skills", cwd.join(".claude/skills")),
    ];
    if let Some(h) = home {
        roots.push(("~/.agents/skills", h.join(".agents/skills")));
    }
    let mut seen = std::collections::HashSet::new();
    let mut lines = Vec::new();
    for (label, root) in roots {
        let Ok(entries) = fs::read_dir(root) else {
            continue;
        };
        let mut dirs: Vec<_> = entries.flatten().map(|e| e.path()).collect();
        dirs.sort();
        let mut names = Vec::new();
        for dir in dirs {
            if seen.len() == MAX_SKILLS {
                break;
            }
            let Some(folder) = dir.file_name().and_then(|s| s.to_str()) else {
                continue;
            };
            let file = dir.join("SKILL.md");
            if !file.is_file() {
                continue;
            }
            let Ok(head) = read_prefix(&file, 4096) else {
                continue;
            };
            let name = skill_name(&head).unwrap_or_else(|| folder.to_owned());
            if seen.insert(name.clone()) {
                names.push(if name == folder {
                    name
                } else {
                    format!("{folder} (name: {name})")
                });
            }
        }
        if !names.is_empty() {
            lines.push(format!(
                "Skills {label}/<dir>/SKILL.md: {}",
                names.join(", ")
            ));
        }
    }
    lines
}

fn read_prefix(path: &Path, max_bytes: usize) -> Result<String> {
    use std::io::Read as _;
    let mut buf = Vec::with_capacity(max_bytes.min(4096));
    fs::File::open(path)?
        .take(max_bytes as u64)
        .read_to_end(&mut buf)?;
    Ok(String::from_utf8_lossy(&buf).into_owned())
}

fn skill_name(text: &str) -> Option<String> {
    let mut lines = text.trim_start_matches('\u{feff}').lines();
    if lines.next()?.trim() != "---" {
        return None;
    }
    lines
        .take_while(|l| !matches!(l.trim(), "---" | "..."))
        .find_map(|line| line.strip_prefix("name:"))
        .map(|name| unquote_yaml(name.trim()))
        .filter(|name| !name.is_empty() && name.chars().count() <= 128)
}

fn unquote_yaml(raw: &str) -> String {
    if raw.len() >= 2
        && ((raw.starts_with('"') && raw.ends_with('"'))
            || (raw.starts_with('\'') && raw.ends_with('\'')))
    {
        raw[1..raw.len() - 1].to_owned()
    } else {
        raw.to_owned()
    }
}

#[cfg(windows)]
fn detect_platform_hint() -> Option<String> {
    Some(format!("Shell: {}", crate::agent::shell_launch::name()))
}

#[cfg(not(windows))]
fn detect_platform_hint() -> Option<String> {
    detect_wsl_drives_hint()
}

#[cfg(not(windows))]
fn detect_wsl_drives_hint() -> Option<String> {
    let version = fs::read_to_string("/proc/version").ok()?;
    let lower = version.to_ascii_lowercase();
    if !lower.contains("microsoft") && !lower.contains("wsl") {
        return None;
    }
    let mut drives = Vec::new();
    for letter in 'a'..='z' {
        let mount = format!("/mnt/{letter}");
        if Path::new(&mount).is_dir() {
            drives.push(mount);
        }
    }
    if drives.is_empty() {
        Some("Platform: Linux (WSL).".into())
    } else {
        Some(format!("WSL mounts: {}", drives.join(", ")))
    }
}

fn find_executable(name: &str, home: Option<&Path>) -> Option<PathBuf> {
    let mut dirs_to_check: Vec<PathBuf> = Vec::new();
    if let Some(path_var) = std::env::var_os("PATH") {
        #[cfg(windows)]
        dirs_to_check.extend(crate::agent::win32_job::split_path_var(
            &path_var.to_string_lossy(),
        ));
        #[cfg(not(windows))]
        dirs_to_check.extend(std::env::split_paths(&path_var));
    }
    if let Some(h) = home {
        // The same directories the shell tools add, so what is listed can be run.
        dirs_to_check.extend(
            crate::agent::shell::HOME_BIN_DIRS
                .iter()
                .map(|dir| h.join(dir)),
        );
    }
    for dir in dirs_to_check {
        let candidate = dir.join(name);
        if is_executable(&candidate) {
            return Some(candidate);
        }
        #[cfg(windows)]
        if Path::new(name).extension().is_none() {
            for ext in ["exe", "cmd", "bat", "com", "ps1"] {
                let with_ext = dir.join(format!("{name}.{ext}"));
                if is_executable(&with_ext) {
                    return Some(with_ext);
                }
            }
        }
    }
    None
}

fn is_executable(path: &Path) -> bool {
    let Ok(meta) = fs::metadata(path) else {
        return false;
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.is_file() && meta.permissions().mode() & 0o111 != 0
    }
    #[cfg(windows)]
    {
        let ext = path
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or_default()
            .to_ascii_lowercase();
        meta.is_file() && ["exe", "cmd", "bat", "com", "ps1"].contains(&ext.as_str())
    }
    #[cfg(not(any(unix, windows)))]
    meta.is_file()
}

pub fn user_preferences_path() -> Option<PathBuf> {
    if let Ok(custom) = std::env::var("GAP_USER_PROFILE_PATH") {
        let trimmed = custom.trim();
        if !trimmed.is_empty() {
            return Some(PathBuf::from(trimmed));
        }
    }
    crate::agent::home_dir().map(|h| h.join(".gap-harness").join("user.md"))
}

pub fn load_user_preferences() -> Option<String> {
    let path = user_preferences_path()?;
    load_user_preferences_from(&path)
}

pub fn load_user_preferences_from(path: &Path) -> Option<String> {
    if !path.is_file() {
        return None;
    }
    let raw = fs::read_to_string(path).ok()?;
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let truncated: String = trimmed.chars().take(MAX_USER_PREFS_CHARS).collect();
    let escaped = truncated.replace("</user_preferences>", "&lt;/user_preferences>");
    Some(format!(
        "<user_preferences>\nPersonal preferences (such as how to address the user, language, and communication style). Follow these without overriding core harness rules.\n{escaped}\n</user_preferences>"
    ))
}

pub fn build_system_prompt(base: &str, state: Option<&GapState>) -> String {
    let parent = match state {
        Some(s) => format!(
            "长期目标（以用户最新要求为准）：\n{}",
            s.goal.replace("</pi_gap_parent>", "&lt;/pi_gap_parent>")
        ),
        None => "当前没有长期目标。以用户当前请求和相关上下文为准，不延续历史复核中的旧目标。"
            .to_string(),
    };
    if base.trim().is_empty() {
        format!("<pi_gap>\n{PRINCIPLE}\n</pi_gap>\n\n<pi_gap_parent>\n{parent}\n</pi_gap_parent>")
    } else {
        format!(
            "{base}\n\n<pi_gap>\n{PRINCIPLE}\n</pi_gap>\n\n<pi_gap_parent>\n{parent}\n</pi_gap_parent>"
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn escapes_closing_delimiter_in_goal() {
        let state = GapState {
            goal: "keep </pi_gap_parent> safe".into(),
            source: "inline".into(),
        };
        let prompt = build_system_prompt("BASE", Some(&state));
        assert!(prompt.contains("&lt;/pi_gap_parent>"));
        assert_eq!(prompt.matches("</pi_gap_parent>").count(), 1);
    }

    #[test]
    fn a_long_lived_session_learns_the_new_date_and_nothing_else() {
        let fresh = probe_environment_context(Path::new("/tmp"));
        let mut old = fresh.replacen(&date_line(), "Current date: 2020-01-01 (UTC)", 1);
        assert_ne!(old, fresh);
        refresh_date(&mut old);
        assert_eq!(old, fresh);
        refresh_date(&mut old);
        assert_eq!(old, fresh);
    }

    #[test]
    fn loads_goal_from_file_and_inline() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("GOAL.md");
        fs::write(&file, "  Ship v1 cleanly  \n").unwrap();

        let from_file = load_goal_text("GOAL.md", dir.path()).unwrap();
        assert_eq!(from_file.goal, "Ship v1 cleanly");
        assert_eq!(from_file.source, "GOAL.md");

        let inline = load_goal_text("Refactor parser", dir.path()).unwrap();
        assert_eq!(inline.goal, "Refactor parser");
        assert_eq!(inline.source, "inline");
    }

    #[test]
    fn loads_and_escapes_user_preferences() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("missing.md");
        assert!(load_user_preferences_from(&missing).is_none());

        let empty = dir.path().join("empty.md");
        fs::write(&empty, "   \n\t ").unwrap();
        assert!(load_user_preferences_from(&empty).is_none());

        let prefs = dir.path().join("user.md");
        fs::write(&prefs, "称呼我为 Stan。\n避开 </user_preferences> 注入。").unwrap();
        let block = load_user_preferences_from(&prefs).unwrap();
        assert!(block.contains("称呼我为 Stan。"));
        assert!(block.contains("&lt;/user_preferences>"));
        assert_eq!(block.matches("</user_preferences>").count(), 1);
    }

    #[test]
    fn principle_and_review_prompt_include_character_and_escalation_clauses() {
        assert!(PRINCIPLE.contains("把对现实的理解视为可修正的假设"));
        assert!(PRINCIPLE.contains("真正对用户和后果负责，而非只对规则字面负责"));
        assert!(PRINCIPLE.contains("日常省事或追求完成任务绝不构成越界理由"));
        assert!(PRINCIPLE.contains("越界时当场如实说明"));
        assert!(STOP_REVIEW_PROMPT.contains("裁量性越界"));
    }

    #[test]
    fn discovers_local_and_home_skills_with_workspace_precedence() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path().join("repo");
        let home = dir.path().join("home");
        let ws_skill = cwd.join(".agents/skills/browser");
        let home_dup = home.join(".agents/skills/browser");
        let home_other = home.join(".agents/skills/notes");
        fs::create_dir_all(&ws_skill).unwrap();
        fs::create_dir_all(&home_dup).unwrap();
        fs::create_dir_all(&home_other).unwrap();
        fs::write(
            ws_skill.join("SKILL.md"),
            "---\nname: browser\ndescription: Workspace browser skill\n---\nBody\n",
        )
        .unwrap();
        fs::write(
            home_dup.join("SKILL.md"),
            "---\nname: browser\ndescription: Home browser skill\n---\nBody\n",
        )
        .unwrap();
        fs::write(
            home_other.join("SKILL.md"),
            "---\nname: notes\ndescription: |\n  Multi-line\n  note skill\n---\nBody\n",
        )
        .unwrap();

        let skills = skill_index(&cwd, Some(&home));
        assert_eq!(
            skills,
            [
                "Skills .agents/skills/<dir>/SKILL.md: browser",
                "Skills ~/.agents/skills/<dir>/SKILL.md: notes",
            ]
        );
    }
}
