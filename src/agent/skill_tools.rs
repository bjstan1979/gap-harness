//! Native `skill` tool: discover, search, and load local `SKILL.md` skills on demand.
//!
//! Scans workspace skill roots first (`.agents/skills`, `.claude/skills`, `.gap-harness/skills`),
//! then user-level roots (`~/.gap-harness/skills`, `~/.agents/skills`, `~/.claude/skills`,
//! `~/.codex/skills`). Workspace skills take precedence over user skills with the same name.

use crate::agent::home_dir;
use anyhow::{Context, Result, bail};
use serde_json::Value;
use std::collections::HashSet;
use std::fs;
use std::io::Read as _;
use std::path::{Path, PathBuf};

const MAX_SKILLS: usize = 64;
const MAX_FRONTMATTER_BYTES: usize = 8 * 1024;
const MAX_SKILL_BODY_BYTES: usize = 128 * 1024;
const MAX_BUNDLED_FILES: usize = 24;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkillEntry {
    pub name: String,
    pub folder: String,
    pub description: String,
    pub scope: &'static str,
    pub root_label: &'static str,
    pub dir: PathBuf,
    pub file: PathBuf,
}

fn skill_roots(cwd: &Path, home: Option<&Path>) -> Vec<(&'static str, &'static str, PathBuf)> {
    let mut roots = vec![
        (
            ".agents/skills",
            "workspace",
            cwd.join(".agents").join("skills"),
        ),
        (
            ".claude/skills",
            "workspace",
            cwd.join(".claude").join("skills"),
        ),
        (
            ".gap-harness/skills",
            "workspace",
            cwd.join(".gap-harness").join("skills"),
        ),
    ];
    if let Some(h) = home {
        roots.push((
            "~/.gap-harness/skills",
            "user",
            h.join(".gap-harness").join("skills"),
        ));
        roots.push(("~/.agents/skills", "user", h.join(".agents").join("skills")));
        roots.push(("~/.claude/skills", "user", h.join(".claude").join("skills")));
        roots.push(("~/.codex/skills", "user", h.join(".codex").join("skills")));
    }
    roots
}

/// Discover local skills in precedence order (workspace overrides user).
pub fn discover_skills(cwd: &Path, home: Option<&Path>) -> Vec<SkillEntry> {
    let mut seen: HashSet<String> = HashSet::new();
    let mut out: Vec<SkillEntry> = Vec::new();

    for (root_label, scope, root) in skill_roots(cwd, home) {
        let Ok(entries) = fs::read_dir(&root) else {
            continue;
        };
        let mut dirs: Vec<PathBuf> = entries.flatten().map(|e| e.path()).collect();
        dirs.sort();
        for dir in dirs {
            if out.len() >= MAX_SKILLS {
                return out;
            }
            if !dir.is_dir() {
                continue;
            }
            let Some(folder) = dir.file_name().and_then(|s| s.to_str()) else {
                continue;
            };
            if folder.starts_with('.') {
                continue;
            }
            let file = dir.join("SKILL.md");
            if !file.is_file() {
                continue;
            }
            let Ok(head) = read_prefix(&file, MAX_FRONTMATTER_BYTES) else {
                continue;
            };
            let (fm_name, fm_desc) = parse_frontmatter_meta(&head);
            let name = fm_name.unwrap_or_else(|| folder.to_owned());
            let key = name.to_ascii_lowercase();
            if !seen.insert(key) {
                continue;
            }
            out.push(SkillEntry {
                name,
                folder: folder.to_owned(),
                description: fm_desc.unwrap_or_default(),
                scope,
                root_label,
                dir,
                file,
            });
        }
    }
    out
}

/// Convenience helper for `/tools` UI panel to display discovered local skill names.
pub fn discovered_skill_names(cwd: &Path) -> Vec<String> {
    let home = home_dir();
    discover_skills(cwd, home.as_deref())
        .into_iter()
        .map(|s| s.name)
        .collect()
}

/// Execute the `skill` tool (`action`: `"load" | "list" | "search"`).
pub fn exec_skill(args: &Value, cwd: &Path) -> Result<String> {
    let home = home_dir();
    exec_skill_with_home(args, cwd, home.as_deref())
}

pub fn exec_skill_with_home(args: &Value, cwd: &Path, home: Option<&Path>) -> Result<String> {
    let name = args
        .get("name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let query = args
        .get("query")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let skill_args = args
        .get("args")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let action = args
        .get("action")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| {
            if name.is_some() {
                "load"
            } else if query.is_some() {
                "search"
            } else {
                "list"
            }
        });

    let skills = discover_skills(cwd, home);

    match action {
        "list" | "search" => {
            let terms: Vec<String> = query
                .map(|q| {
                    q.to_ascii_lowercase()
                        .split_whitespace()
                        .map(str::to_owned)
                        .collect()
                })
                .unwrap_or_default();
            let matched: Vec<&SkillEntry> = skills
                .iter()
                .filter(|s| {
                    if terms.is_empty() {
                        return true;
                    }
                    let hay = format!(
                        "{} {} {} {}",
                        s.name.to_ascii_lowercase(),
                        s.folder.to_ascii_lowercase(),
                        s.description.to_ascii_lowercase(),
                        s.root_label.to_ascii_lowercase()
                    );
                    terms.iter().all(|t| hay.contains(t))
                })
                .collect();

            if matched.is_empty() {
                if skills.is_empty() {
                    return Ok(
                        "No local skills found in .agents/skills, .claude/skills, .gap-harness/skills, or ~/.agents/skills."
                            .into(),
                    );
                }
                let avail: Vec<&str> = skills.iter().map(|s| s.name.as_str()).collect();
                return Ok(format!(
                    "No skills matched query '{}'. Available skills ({}): {}",
                    query.unwrap_or(""),
                    avail.len(),
                    avail.join(", ")
                ));
            }

            let mut lines = Vec::with_capacity(matched.len() + 1);
            lines.push(format!("Available skills ({}):", matched.len()));
            for s in matched {
                let desc = if s.description.is_empty() {
                    "(no description)"
                } else {
                    s.description.as_str()
                };
                lines.push(format!(
                    "- `{}` ({}, {}/{}): {}",
                    s.name, s.scope, s.root_label, s.folder, desc
                ));
            }
            Ok(lines.join("\n"))
        }
        "load" => {
            let target = name.context("skill load requires a non-empty 'name'")?;
            let found = skills
                .iter()
                .find(|s| s.name == target || s.folder == target)
                .or_else(|| {
                    skills.iter().find(|s| {
                        s.name.eq_ignore_ascii_case(target) || s.folder.eq_ignore_ascii_case(target)
                    })
                });
            let Some(entry) = found else {
                if skills.is_empty() {
                    bail!("Skill '{target}' not found (no local skills are installed).");
                }
                let avail: Vec<&str> = skills.iter().map(|s| s.name.as_str()).collect();
                bail!(
                    "Skill '{target}' not found. Available skills ({}): {}",
                    avail.len(),
                    avail.join(", ")
                );
            };

            let raw = read_prefix(&entry.file, MAX_SKILL_BODY_BYTES)
                .with_context(|| format!("Failed to read {}", entry.file.display()))?;
            let mut body = strip_frontmatter(&raw).trim().to_owned();
            if let Some(arg_val) = skill_args {
                body = body.replace("$ARGUMENTS", arg_val);
            }
            let bundled = list_bundled_files(&entry.dir);

            let mut out = String::new();
            out.push_str(&format!("# Skill: {} ({})\n", entry.name, entry.scope));
            out.push_str(&format!("Directory: {}\n", entry.dir.display()));
            out.push_str(&format!("File: {}\n", entry.file.display()));
            if !bundled.is_empty() {
                out.push_str(&format!("Bundled files: {}\n", bundled.join(", ")));
            }
            out.push('\n');
            out.push_str(&body);
            let size = fs::metadata(&entry.file).map_or(0, |meta| meta.len());
            if size > MAX_SKILL_BODY_BYTES as u64 {
                out.push_str(&format!(
                    "\n\n[SKILL.md truncated: first {MAX_SKILL_BODY_BYTES} of {size} bytes; use read on the file for the rest]"
                ));
            }
            Ok(out)
        }
        other => bail!("Unsupported skill action '{other}'. Use 'load', 'list', or 'search'."),
    }
}

fn read_prefix(path: &Path, max_bytes: usize) -> Result<String> {
    let mut buf = Vec::with_capacity(max_bytes.min(8192));
    fs::File::open(path)?
        .take(max_bytes as u64)
        .read_to_end(&mut buf)?;
    Ok(String::from_utf8_lossy(&buf).into_owned())
}

/// `name` and `description`, the only fields used here. The description may be
/// a block (`|`, `>`), run over several lines or be quoted, as many published
/// skills have it. Line breaks do not matter in a listing.
fn parse_frontmatter_meta(text: &str) -> (Option<String>, Option<String>) {
    let stripped = text.trim_start_matches('\u{feff}');
    let mut lines = stripped.lines();
    if lines.next().map(str::trim) != Some("---") {
        return (None, None);
    }
    let mut lines = lines
        .take_while(|line| !matches!(line.trim_end(), "---" | "..."))
        .peekable();
    let mut name: Option<String> = None;
    let mut desc: Option<String> = None;
    while let Some(line) = lines.next() {
        let Some((key @ ("name" | "description"), first)) = line.split_once(':') else {
            continue;
        };
        let first = first.trim();
        let mut value = if is_block_header(first) {
            String::new()
        } else {
            first.to_owned()
        };
        while let Some(more) =
            lines.next_if(|line| line.trim().is_empty() || line.starts_with([' ', '\t']))
        {
            value.push(' ');
            value.push_str(more.trim());
        }
        let value = value.split_whitespace().collect::<Vec<_>>().join(" ");
        let value = unquote_yaml(&value);
        if value.is_empty() {
            continue;
        }
        if key == "description" {
            desc = Some(truncate_desc(&value, 220));
        } else if value.chars().count() <= 128 {
            name = Some(value);
        }
    }
    (name, desc)
}

/// `|` or `>` with optional indentation and chomping marks, or a comment.
fn is_block_header(value: &str) -> bool {
    value.strip_prefix(['|', '>']).is_some_and(|rest| {
        rest.split('#')
            .next()
            .unwrap_or_default()
            .trim_end()
            .chars()
            .all(|c| matches!(c, '+' | '-') || c.is_ascii_digit())
    })
}

fn strip_frontmatter(text: &str) -> &str {
    let stripped = text.trim_start_matches('\u{feff}');
    let Some(rest) = stripped
        .strip_prefix("---\n")
        .or_else(|| stripped.strip_prefix("---\r\n"))
    else {
        return stripped;
    };
    let mut offset = 0usize;
    for line in rest.split_inclusive('\n') {
        let trimmed = line.trim();
        offset += line.len();
        if trimmed == "---" || trimmed == "..." {
            return &rest[offset..];
        }
    }
    stripped
}

fn unquote_yaml(raw: &str) -> String {
    let inside = |quote| raw.strip_prefix(quote)?.strip_suffix(quote);
    if let Some(text) = inside('"') {
        text.replace("\\\"", "\"").replace("\\\\", "\\")
    } else if let Some(text) = inside('\'') {
        text.replace("''", "'")
    } else {
        raw.to_owned()
    }
}

fn truncate_desc(s: &str, max_chars: usize) -> String {
    if s.chars().count() <= max_chars {
        s.to_owned()
    } else {
        let mut out: String = s.chars().take(max_chars.saturating_sub(3)).collect();
        out.push_str("...");
        out
    }
}

/// List up to `MAX_BUNDLED_FILES` files inside the skill directory (1-2 levels deep,
/// excluding `SKILL.md` and dotfiles) so the model can find bundled scripts/references.
fn list_bundled_files(skill_dir: &Path) -> Vec<String> {
    let mut files = Vec::new();
    let Ok(entries) = fs::read_dir(skill_dir) else {
        return files;
    };
    let mut items: Vec<PathBuf> = entries.flatten().map(|e| e.path()).collect();
    items.sort();
    for item in items {
        if files.len() >= MAX_BUNDLED_FILES {
            break;
        }
        let Some(name) = item.file_name().and_then(|s| s.to_str()) else {
            continue;
        };
        if name.starts_with('.') || name == "SKILL.md" {
            continue;
        }
        if item.is_file() {
            files.push(name.to_owned());
        } else if item.is_dir() {
            let Ok(sub) = fs::read_dir(&item) else {
                continue;
            };
            let mut sub_items: Vec<PathBuf> = sub.flatten().map(|e| e.path()).collect();
            sub_items.sort();
            for s in sub_items {
                if files.len() >= MAX_BUNDLED_FILES {
                    break;
                }
                let Some(sname) = s.file_name().and_then(|v| v.to_str()) else {
                    continue;
                };
                if sname.starts_with('.') {
                    continue;
                }
                if s.is_file() {
                    files.push(format!("{name}/{sname}"));
                } else if s.is_dir() {
                    files.push(format!("{name}/{sname}/"));
                }
            }
        }
    }
    files
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn descriptions_may_span_lines_and_be_quoted() {
        let parse = |body: &str| parse_frontmatter_meta(&format!("---\n{body}\n---\nBody\n"));
        for (body, expected) in [
            (
                "description: >-\n  Make\n  slides.\n\n  Or not.\nlicense: MIT",
                "Make slides. Or not.",
            ),
            ("description: |\r\n  Make\r\n  slides.\r", "Make slides."),
            ("description: >2 # folded\n    Make slides.", "Make slides."),
            (
                "description:\n  Make slides:\n  all kinds.",
                "Make slides: all kinds.",
            ),
            ("description: Make\n  slides.\nother: x", "Make slides."),
            (r#"description: "Say \"hi\"""#, r#"Say "hi""#),
            ("description: 'It''s\n  here'", "It's here"),
            ("description: > 5 files", "> 5 files"),
        ] {
            assert_eq!(parse(body).1.as_deref(), Some(expected), "{body:?}");
        }
        assert_eq!(
            parse("description: |\nname: demo"),
            (Some("demo".into()), None)
        );
        assert_eq!(
            parse("metadata:\n  name: inner\nname: outer").0.as_deref(),
            Some("outer")
        );
    }

    #[test]
    fn a_cut_off_skill_says_so() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join(".agents/skills/big");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("SKILL.md"), "x".repeat(MAX_SKILL_BODY_BYTES + 1)).unwrap();
        let loaded = exec_skill_with_home(&json!({"name": "big"}), tmp.path(), None).unwrap();
        assert!(loaded.contains("[SKILL.md truncated: first 131072 of 131073 bytes"));
    }

    #[test]
    fn workspace_skill_overrides_user_skill_and_loads_with_bundled_files() {
        let tmp = tempfile::tempdir().unwrap();
        let cwd = tmp.path().join("repo");
        let home = tmp.path().join("home");

        let ws_skill = cwd.join(".agents/skills/demo");
        let user_dup = home.join(".agents/skills/demo");
        let user_other = home.join(".agents/skills/notes");
        fs::create_dir_all(ws_skill.join("scripts")).unwrap();
        fs::create_dir_all(&user_dup).unwrap();
        fs::create_dir_all(&user_other).unwrap();

        fs::write(
            ws_skill.join("SKILL.md"),
            "---\nname: demo\ndescription: Workspace demo skill\n---\n\nRun with $ARGUMENTS.\n",
        )
        .unwrap();
        fs::write(ws_skill.join("scripts/run.py"), "print('hi')\n").unwrap();
        fs::write(
            user_dup.join("SKILL.md"),
            "---\nname: demo\ndescription: User demo skill\n---\n\nOld body.\n",
        )
        .unwrap();
        fs::write(
            user_other.join("SKILL.md"),
            "---\nname: notes\ndescription: Take structured notes\n---\n\nNotes body.\n",
        )
        .unwrap();

        let listed = exec_skill_with_home(&json!({}), &cwd, Some(&home)).unwrap();
        assert!(listed.contains("`demo` (workspace, .agents/skills/demo): Workspace demo skill"));
        assert!(listed.contains("`notes` (user, ~/.agents/skills/notes): Take structured notes"));
        assert!(!listed.contains("User demo skill"));

        let searched =
            exec_skill_with_home(&json!({"query": "structured"}), &cwd, Some(&home)).unwrap();
        assert!(searched.contains("`notes`"));
        assert!(!searched.contains("`demo`"));

        let loaded = exec_skill_with_home(
            &json!({"name": "demo", "args": "--fast"}),
            &cwd,
            Some(&home),
        )
        .unwrap();
        assert!(loaded.contains("# Skill: demo (workspace)"));
        assert!(loaded.contains("Bundled files: scripts/run.py"));
        assert!(loaded.contains("Run with --fast."));
        assert!(!loaded.contains("description: Workspace demo skill"));
    }

    #[test]
    fn missing_skill_returns_helpful_available_list() {
        let tmp = tempfile::tempdir().unwrap();
        let cwd = tmp.path().join("repo");
        let home = tmp.path().join("home");
        let skill_dir = home.join(".agents/skills/alpha");
        fs::create_dir_all(&skill_dir).unwrap();
        fs::write(
            skill_dir.join("SKILL.md"),
            "---\nname: alpha\ndescription: Alpha skill\n---\nBody\n",
        )
        .unwrap();

        let err = exec_skill_with_home(&json!({"name": "missing"}), &cwd, Some(&home))
            .unwrap_err()
            .to_string();
        assert!(err.contains("Skill 'missing' not found"));
        assert!(err.contains("alpha"));
    }
}
