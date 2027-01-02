use crate::agent::mcp_hub::ClientServers;
use anyhow::{Result, bail};
use chrono::Local;
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};

pub const MAX_GOAL_CHARS: usize = 8_000;

pub const PRINCIPLE: &str = "把对现实的理解视为可修正的假设。探索现实和改变现实都能推进目标，选择此刻对用户最有价值的行动。主动寻找可能推翻关键判断的证据，让结论的范围与观测范围相符。区分绕过问题和用户在原有条件下真正达成目标。在投入大量时间或资源前，优先验证那些一旦不成立就会导致返工的关键假设。根据实际后果调整计划，保留已有效的成果。目标已充分达成、继续行动不再值得或触及边界时停止。";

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

fn extract_workspace_snapshot_line(env_context: &str) -> Option<&str> {
    env_context
        .lines()
        .find(|l| l.starts_with("Workspace files (") || l.starts_with("Workspace top-level ("))
}

/// Re-probes `<environment>` and updates it only when a real change occurred
/// (new/removed host CLI, WSL mount, or date rollover) so prompt caches stay warm.
/// The Turn-0 workspace file snapshot is frozen for the session once populated so
/// creating, renaming, or deleting files mid-session never mutates `system_prompt`.
pub fn refresh_environment(env_context: &mut String, cwd: &Path, servers: &ClientServers) {
    let fresh = if env_context.is_empty() {
        probe_environment_context_with_ws(cwd, None, servers)
    } else {
        let frozen_ws = extract_workspace_snapshot_line(env_context).map(str::to_owned);
        probe_environment_context_with_ws(cwd, Some(frozen_ws.as_deref()), servers)
    };
    if fresh != *env_context {
        *env_context = fresh;
    }
}

#[cfg(test)]
pub fn probe_environment_context(cwd: &Path) -> String {
    probe_environment_context_with_ws(cwd, None, &ClientServers::default())
}

fn probe_environment_context_with_ws(
    cwd: &Path,
    frozen_ws: Option<Option<&str>>,
    servers: &ClientServers,
) -> String {
    let home = crate::agent::host_home_dir();
    let mut lines = vec![date_line(), format!("Working directory: {}", cwd.display())];
    if let Some(platform) = detect_platform_hint() {
        lines.push(platform);
    }
    if let Ok(n) = std::thread::available_parallelism() {
        lines.push(format!("Available parallelism: {n}."));
    }
    #[cfg(target_os = "linux")]
    linux_resources(&mut lines);
    let mcp_servers = crate::agent::mcp_hub::configured_server_names(servers);
    if !mcp_servers.is_empty() {
        lines.push(format!(
            "MCP (native persistent hub): servers [{}]; load via `tool_search(query=\"mcp\")` then use `mcp_search` / `mcp_call`",
            mcp_servers.join(", ")
        ));
    } else if let Some(path) = find_executable("mcporter", home.as_deref()) {
        // Keep the .cmd suffix on Windows to avoid the PowerShell .ps1 shim.
        let cli = path.file_name().unwrap_or_default().to_string_lossy();
        lines.push(format!(
            "MCP: `{cli} config list`, `{cli} list <server> --schema`, `{cli} call <server>.<tool> key=value`"
        ));
    }
    let script_tools = crate::agent::script_tools::registered_script_names();
    if !script_tools.is_empty() {
        lines.push(format!(
            "Script tools (direct argv): [{}]; load via `tool_search(query=\"script\")` then use `script_call`",
            script_tools.join(", ")
        ));
    }
    if crate::agent::web_tools::has_web_search_key() {
        lines.push(
            "Web search (native in-process): load via `tool_search(query=\"web\")` then use `web_search` / `web_fetch`".into(),
        );
    } else if let Some(path) = find_executable("tvly", home.as_deref()) {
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
        "pytest",
        "agent-browser",
        "playwright",
        "node",
        "npm",
        "pnpm",
        "bun",
        "cargo",
        "clang",
        "ld.lld",
        "x86_64-w64-mingw32-gcc",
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

    lines.extend(skill_index(cwd, crate::agent::home_dir().as_deref()));
    // A standalone helper without SKILL.md would otherwise be undiscoverable.
    if let Some(home) = &home {
        let skill = home.join(".agents").join("skills").join("anysearch");
        let script = skill.join("scripts").join("anysearch_cli.py");
        if !skill.join("SKILL.md").is_file()
            && script.is_file()
            && let Some(py) = ["python3", "python", "py"]
                .into_iter()
                .find(|bin| find_executable(bin, Some(home)).is_some())
        {
            lines.push(format!("Web search: {py} \"{}\"", script.display()));
        }
    }

    let ws_snapshot = match frozen_ws {
        Some(existing) => existing.map(str::to_owned),
        None => list_workspace_snapshot(cwd),
    };
    if let Some(ws_snapshot) = ws_snapshot {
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
    let mut hit_depth_limit = false;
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
        if entry.depth() == MAX_SCAN_DEPTH && entry.file_type().is_some_and(|ft| ft.is_dir()) {
            hit_depth_limit = true;
            continue;
        }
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

    if files.is_empty() && !hit_depth_limit {
        return None;
    }
    if !overflow && !files.is_empty() {
        files.sort();
        let depth_note = if hit_depth_limit {
            format!(", depth <= {MAX_SCAN_DEPTH}; deeper directories exist")
        } else {
            String::new()
        };
        return Some(format!(
            "Workspace files ({}{depth_note}): {}",
            files.len(),
            files.join(", ")
        ));
    }

    let mut top: Vec<String> = Vec::new();
    let mut scan_budget: usize = 2_000;
    if let Ok(rd) = fs::read_dir(cwd) {
        let mut entries: Vec<_> = rd.flatten().collect();
        entries.sort_by_key(|e| e.file_name());
        for entry in entries {
            let name = entry.file_name().to_string_lossy().into_owned();
            if matches!(
                name.as_str(),
                ".git" | "node_modules" | "target" | "__pycache__" | ".venv" | "venv"
            ) {
                continue;
            }
            if entry.file_type().is_ok_and(|ft| ft.is_dir()) {
                let summary = summarize_top_dir(&entry.path(), &mut scan_budget);
                if summary.is_empty() {
                    top.push(format!("{name}/"));
                } else {
                    top.push(format!("{name}/ ({summary})"));
                }
            } else {
                top.push(name);
            }
        }
    }
    if top.is_empty() {
        return None;
    }
    let total_top = top.len();
    let truncated = total_top > MAX_TOP_LEVEL;
    top.truncate(MAX_TOP_LEVEL);
    let tail = if truncated {
        format!(", … (+{} more)", total_top - MAX_TOP_LEVEL)
    } else {
        String::new()
    };
    let scope_note = if overflow {
        format!(">{MAX_FULL_LIST} files")
    } else {
        format!("depth > {MAX_SCAN_DEPTH}")
    };
    Some(format!(
        "Workspace top-level ({scope_note}): {}{tail}",
        top.join(", ")
    ))
}

/// Compact deterministic 1-level child summary for a top-level directory when
/// the full file list overflows, bounded by a shared entry budget so Turn-0
/// environment probing stays <5ms even on large monorepos.
fn summarize_top_dir(dir: &Path, budget: &mut usize) -> String {
    const MAX_CHILDREN_SHOWN: usize = 6;
    if *budget == 0 {
        return String::new();
    }
    let Ok(rd) = fs::read_dir(dir) else {
        return String::new();
    };
    let mut subdirs: Vec<(String, usize, bool)> = Vec::new();
    let mut direct_files = 0usize;
    let mut entries: Vec<_> = rd.flatten().collect();
    entries.sort_by_key(|e| e.file_name());
    for entry in entries {
        if *budget == 0 {
            break;
        }
        *budget -= 1;
        let name = entry.file_name().to_string_lossy().into_owned();
        if matches!(
            name.as_str(),
            ".git" | "node_modules" | "target" | "__pycache__" | ".venv" | "venv"
        ) {
            continue;
        }
        if entry.file_type().is_ok_and(|ft| ft.is_dir()) {
            let mut count = 0usize;
            let mut capped = false;
            if let Ok(sub_rd) = fs::read_dir(entry.path()) {
                for sub_e in sub_rd.flatten() {
                    let sub_name = sub_e.file_name();
                    if matches!(
                        sub_name.to_str(),
                        Some(".git" | "node_modules" | "target" | "__pycache__")
                    ) {
                        continue;
                    }
                    if *budget == 0 {
                        capped = true;
                        break;
                    }
                    *budget -= 1;
                    count += 1;
                }
            }
            subdirs.push((name, count, capped));
        } else if entry.file_type().is_ok_and(|ft| ft.is_file()) {
            direct_files += 1;
        }
    }
    let mut parts: Vec<String> = Vec::new();
    let hidden_dirs = subdirs.len().saturating_sub(MAX_CHILDREN_SHOWN);
    for (name, count, capped) in subdirs.into_iter().take(MAX_CHILDREN_SHOWN) {
        if count == 0 {
            parts.push(format!("{name}/"));
        } else if capped {
            parts.push(format!("{name}/ {count}+"));
        } else {
            parts.push(format!("{name}/ {count}"));
        }
    }
    if hidden_dirs > 0 {
        parts.push(format!("+{hidden_dirs} dirs"));
    }
    if direct_files > 0 {
        parts.push(if direct_files == 1 {
            "1 file".into()
        } else {
            format!("{direct_files} files")
        });
    }
    parts.join(", ")
}

/// Use the same names, precedence and limits as /tools and skill(load).
/// Keep instructions and bundled files out of the prompt until requested.
fn skill_index(cwd: &Path, home: Option<&Path>) -> Vec<String> {
    let skills = crate::agent::skill_tools::discover_skills(cwd, home);
    let mut lines = Vec::new();
    for group in skills.chunk_by(|a, b| a.root_label == b.root_label) {
        let label = group[0].root_label;
        // On Windows ~ expands to the shell profile, not the portable data root.
        let root = match (cfg!(windows), home, label.strip_prefix("~/")) {
            (true, Some(home), Some(relative)) => home.join(relative).display().to_string(),
            _ => label.to_owned(),
        };
        let names = group
            .iter()
            .map(|skill| {
                if skill.folder == skill.name {
                    skill.name.clone()
                } else {
                    format!("{} (name: {})", skill.folder, skill.name)
                }
            })
            .collect::<Vec<_>>();
        lines.push(format!(
            "Skills {root}/<dir>/SKILL.md: {}",
            names.join(", ")
        ));
    }
    lines
}

// Keep free space and load out of the cacheable prefix. No shell probes.
#[cfg(target_os = "linux")]
fn linux_resources(lines: &mut Vec<String>) {
    if let Ok(info) = fs::read_to_string("/proc/meminfo")
        && let Some(kib) = info
            .lines()
            .find_map(|l| l.strip_prefix("MemTotal:"))
            .and_then(|s| s.split_whitespace().next()?.parse::<u64>().ok())
    {
        lines.push(format!(
            "Linux MemTotal: {} MiB (check free -h and cgroup limits before large jobs).",
            kib / 1024
        ));
    }
    if fs::read_to_string("/proc/self/mounts").is_ok_and(|mounts| {
        mounts.lines().any(|line| {
            let mut f = line.split_whitespace();
            f.nth(1) == Some("/dev/shm")
                && f.next() == Some("tmpfs")
                && f.next()
                    .is_some_and(|opts| opts.split(',').any(|o| o == "rw"))
        })
    }) {
        lines.push("Shared tmpfs /dev/shm: check df -h first; disposable scratch only, never durability tests.".into());
    }
    if fs::read_to_string("/proc/sys/fs/binfmt_misc/WSLInterop")
        .is_ok_and(|s| s.lines().next() == Some("enabled"))
    {
        lines.push("WSL Windows .exe interop registered.".into());
    }
}

#[cfg(any(windows, test))]
fn format_windows_platform_hint(shell: &str) -> String {
    if shell == "Git Bash" {
        format!(
            "Shell: {shell} (MSYS2 /tmp and /c/... paths are not understood by native Windows python/node; use relative paths, $TEMP, or cygpath -w)."
        )
    } else {
        format!("Shell: {shell}")
    }
}

#[cfg(windows)]
fn detect_platform_hint() -> Option<String> {
    Some(format_windows_platform_hint(
        crate::agent::shell_launch::name(),
    ))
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
    if let Some(app_home) = crate::agent::home_dir() {
        // Mirror shell::search_path so portable/bundled skill binaries are discovered too.
        dirs_to_check.extend(crate::agent::shell::app_bin_dirs(&app_home));
    }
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
        dirs_to_check.extend(crate::agent::shell::home_bin_dirs(h));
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

fn read_agents_section(
    scope: &str,
    path: &Path,
    remaining: &mut usize,
    sections: &mut Vec<String>,
) {
    use std::io::Read;
    let mut bytes = Vec::new();
    let read =
        fs::File::open(path).and_then(|f| f.take((*remaining + 1) as u64).read_to_end(&mut bytes));
    let truncated = bytes.len() > *remaining;
    bytes.truncate(*remaining);
    let text = String::from_utf8_lossy(&bytes);
    let text = text.trim_start_matches('\u{feff}').trim();
    if read.is_err() || truncated || !text.is_empty() {
        let mut section = format!("Scope: {scope}\n");
        if read.is_ok() {
            section.push_str(text);
            *remaining -= bytes.len();
        }
        if truncated || read.is_err() {
            section.push_str("\n[Incomplete AGENTS.md. Read the remaining instructions before working in this scope.]");
        }
        sections.push(section);
    }
}

fn scope_label(dir: &Path, depth: usize, relative_scope: bool) -> String {
    if !relative_scope {
        return dir.display().to_string();
    }
    if depth == 0 {
        ".".to_owned()
    } else {
        vec![".."; depth].join("/")
    }
}

/// Snapshot project guidance once per runtime. Only walk above cwd inside a Git worktree.
pub fn project_instructions(cwd: &Path) -> String {
    collect_project_instructions(cwd, false)
}

/// Snapshot project guidance using cwd-relative `Scope:` labels (`.` / `..`) so
/// isolated sibling worktrees share an identical system prompt prefix.
pub fn project_instructions_relative(cwd: &Path) -> String {
    collect_project_instructions(cwd, true)
}

fn collect_project_instructions(cwd: &Path, relative_scope: bool) -> String {
    use std::collections::HashSet;
    const LIMIT: usize = 16 * 1024;
    let Ok(cwd) = cwd.canonicalize() else {
        return String::new();
    };
    let root = cwd
        .ancestors()
        .find(|dir| dir.join(".git").exists())
        .unwrap_or(&cwd);
    let mut remaining = LIMIT;
    let mut sections = Vec::new();
    let mut seen_files = HashSet::new();
    // Reserve space for the closest scope first, render outer scopes first.
    for (depth, dir) in cwd.ancestors().enumerate() {
        let scope = scope_label(dir, depth, relative_scope);
        let path = dir.join("AGENTS.md");
        if let Ok(meta) = fs::symlink_metadata(&path) {
            if meta.is_file() {
                if path
                    .canonicalize()
                    .map_or(true, |canon| seen_files.insert(canon))
                {
                    read_agents_section(&scope, &path, &mut remaining, &mut sections);
                }
            } else if meta.file_type().is_symlink() {
                match fs::canonicalize(&path) {
                    Ok(target)
                        if target.is_file()
                            && target.starts_with(root)
                            && crate::agent::secrets::check_read(&target).is_ok() =>
                    {
                        if seen_files.insert(target.clone()) {
                            read_agents_section(&scope, &target, &mut remaining, &mut sections);
                        }
                    }
                    _ => {
                        sections.push(format!(
                            "Scope: {scope}\n[Skipped AGENTS.md symlink: target must be a readable file inside the repository root.]"
                        ));
                    }
                }
            }
        }
        if dir == root {
            break;
        }
    }
    if sections.is_empty() {
        return String::new();
    }
    sections.reverse();
    let content = sections
        .join("\n\n")
        .replace("</project_instructions>", "&lt;/project_instructions>");
    format!(
        "\n\n<project_instructions>\nRepository guidance from AGENTS.md. Apply within each directory tree, preferring closer instructions. Explicit user requests and harness rules take precedence. Check for more specific AGENTS.md files when entering subdirectories.\n{content}\n</project_instructions>"
    )
}

pub fn user_preferences_path() -> Option<PathBuf> {
    crate::config::ConfigFile::PROFILE.path()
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
    #[cfg(windows)]
    if trimmed == crate::windows_portable::USER_SAMPLE.trim() {
        return None;
    }
    if trimmed.is_empty() {
        return None;
    }
    let escaped = trimmed.replace("</user_preferences>", "&lt;/user_preferences>");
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
        None => "当前没有长期目标。以用户当前请求和相关上下文为准，不延续旧目标。".to_string(),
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
    fn project_guidance_is_scoped_bounded_and_escaped() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let sub = root.join("sub");
        fs::create_dir(&sub).unwrap();
        fs::write(root.join("AGENTS.md"), "outer").unwrap();
        fs::write(sub.join(".git"), "gitdir: elsewhere").unwrap();
        assert!(project_instructions(&sub).is_empty());
        fs::remove_file(sub.join(".git")).unwrap();
        fs::create_dir(root.join(".git")).unwrap();
        fs::write(sub.join("AGENTS.md"), "inner </project_instructions>").unwrap();
        let s = project_instructions(&sub);
        assert!(s.find("outer").unwrap() < s.find("inner").unwrap());
        assert_eq!(s.matches("</project_instructions>").count(), 1);
        fs::write(root.join("AGENTS.md"), "界".repeat(20000)).unwrap();
        let s = project_instructions(&sub);
        assert!(s.contains("Incomplete") && s.contains("inner") && s.len() < 18000);
        #[cfg(unix)]
        {
            // Symlink inside the repository (e.g. AGENTS.md -> CLAUDE.md) is followed and deduplicated.
            fs::remove_file(sub.join("AGENTS.md")).unwrap();
            fs::write(sub.join("CLAUDE.md"), "claude rules").unwrap();
            std::os::unix::fs::symlink(sub.join("CLAUDE.md"), sub.join("AGENTS.md")).unwrap();
            let s = project_instructions(&sub);
            assert!(s.contains("claude rules"), "{s}");

            // Symlink pointing outside the repository root is skipped with a notice and never leaks content.
            fs::remove_file(sub.join("AGENTS.md")).unwrap();
            std::os::unix::fs::symlink(root.join("AGENTS.md"), sub.join("AGENTS.md")).unwrap();
            fs::write(sub.join(".git"), "gitdir: elsewhere").unwrap();
            let outside = project_instructions(&sub);
            assert!(outside.contains("Skipped AGENTS.md symlink"), "{outside}");
            assert!(!outside.contains("界"), "{outside}");
        }
    }

    #[test]
    fn relative_project_instructions_match_across_worktrees() {
        let temp = tempfile::tempdir().unwrap();
        let wt1 = temp.path().join("wt-alpha");
        let wt2 = temp.path().join("wt-beta");
        for wt in [&wt1, &wt2] {
            let sub = wt.join("pkg/sub");
            fs::create_dir_all(&sub).unwrap();
            fs::create_dir(wt.join(".git")).unwrap();
            fs::write(wt.join("AGENTS.md"), "root rules").unwrap();
            fs::write(sub.join("AGENTS.md"), "sub rules").unwrap();
        }
        let s1 = project_instructions_relative(&wt1.join("pkg/sub"));
        let s2 = project_instructions_relative(&wt2.join("pkg/sub"));
        assert_eq!(s1, s2);
        assert!(s1.contains("Scope: ../..\nroot rules"), "{s1}");
        assert!(s1.contains("Scope: .\nsub rules"), "{s1}");
        assert!(!s1.contains("wt-alpha") && !s1.contains("wt-beta"), "{s1}");
    }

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
        fs::write(&prefs, format!("{}END-OF-PREFS", "偏好".repeat(3000))).unwrap();
        assert!(
            load_user_preferences_from(&prefs)
                .unwrap()
                .contains("END-OF-PREFS")
        );
    }

    #[test]
    fn principle_sets_an_explicit_stopping_condition() {
        assert!(PRINCIPLE.contains("把对现实的理解视为可修正的假设"));
        assert!(PRINCIPLE.ends_with("触及边界时停止。"));
    }

    #[test]
    fn discovers_local_and_home_skills_with_workspace_precedence() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path().join("repo");
        let home = dir.path().join("home");
        let ws_skill = cwd.join(".agents/skills/browser");
        let home_dup = home.join(".gap-harness/skills/browser");
        let home_other = home.join(".gap-harness/skills/local-notes");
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
        assert_eq!(skills.len(), 2);
        assert_eq!(skills[0], "Skills .agents/skills/<dir>/SKILL.md: browser");
        assert!(
            skills[1].ends_with(".gap-harness/skills/<dir>/SKILL.md: local-notes (name: notes)")
        );
        assert!(!skills[1].contains("Body"));
    }

    #[test]
    fn workspace_snapshot_nudges_repo_map_only_on_overflow() {
        let dir = tempfile::tempdir().unwrap();
        for i in 0..3 {
            fs::write(dir.path().join(format!("f{i}.rs")), "fn main() {}\n").unwrap();
        }
        let small = list_workspace_snapshot(dir.path()).unwrap();
        assert!(small.starts_with("Workspace files (3): "), "{small}");
        assert!(!small.contains("repo_map"), "{small}");

        for i in 3..45 {
            fs::write(dir.path().join(format!("f{i}.rs")), "fn main() {}\n").unwrap();
        }
        let large = list_workspace_snapshot(dir.path()).unwrap();
        assert!(
            large.starts_with("Workspace top-level (>40 files): "),
            "{large}"
        );
        assert!(!large.contains("repo_map"), "{large}");
    }

    #[test]
    fn refresh_environment_freezes_workspace_snapshot_across_file_changes() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("a.rs"), "fn a() {}\n").unwrap();
        let mut env = probe_environment_context(dir.path());
        assert!(env.contains("Workspace files (1): a.rs"), "{env}");

        // Creating and deleting files mid-session must not mutate `<environment>`.
        fs::write(dir.path().join("b.rs"), "fn b() {}\n").unwrap();
        fs::remove_file(dir.path().join("a.rs")).unwrap();
        let before = env.clone();
        refresh_environment(&mut env, dir.path(), &ClientServers::default());
        assert_eq!(
            env, before,
            "refresh_environment mutated frozen workspace snapshot"
        );
    }

    #[test]
    fn windows_platform_hint_warns_msys_paths_only_for_git_bash() {
        let git_bash = format_windows_platform_hint("Git Bash");
        assert!(git_bash.contains("Shell: Git Bash"), "{git_bash}");
        assert!(git_bash.contains("/tmp"), "{git_bash}");
        assert!(git_bash.contains("$TEMP"), "{git_bash}");

        let powershell = format_windows_platform_hint("PowerShell");
        assert_eq!(powershell, "Shell: PowerShell");
    }
}
