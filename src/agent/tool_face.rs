//! Two-tier dynamic tool face (`Resident`, `Deferred`) and `tool_search`.
//!
//! Inspired by phimint's declarative face split:
//! - Resident tools stay on the wire from turn 1.
//! - Deferred tools are named-only in the system prompt roster (with a 1-line capability)
//!   and mount their full JSON schema onto the wire when requested via `tool_search`
//!   (or automatically if invoked directly for backward compatibility).

use crate::provider::types::ToolSpec;
use serde_json::Value;
use std::collections::{BTreeSet, HashMap};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolTier {
    Resident,
    Deferred,
}

#[derive(Debug, Clone, Copy)]
pub struct ToolCatalogEntry {
    pub name: &'static str,
    pub tier: ToolTier,
    pub capability: &'static str,
}

/// Canonical root tool catalog. Ordering here is deterministic so the system prompt
/// roster stays byte-identical across turns and preserves upstream prompt KV-cache.
pub const TOOL_CATALOG: &[ToolCatalogEntry] = &[
    // Resident tools (always on the wire for Root)
    ToolCatalogEntry {
        name: "read",
        tier: ToolTier::Resident,
        capability: "read a text file (with line numbers or outline), image or directory summary",
    },
    ToolCatalogEntry {
        name: "glob",
        tier: ToolTier::Resident,
        capability: "find workspace files by glob pattern",
    },
    ToolCatalogEntry {
        name: "grep",
        tier: ToolTier::Resident,
        capability: "search text or declaration names by regex or literal text",
    },
    ToolCatalogEntry {
        name: "repo_map",
        tier: ToolTier::Resident,
        capability: "inspect directory skeleton or per-file symbol map",
    },
    ToolCatalogEntry {
        name: "edit",
        tier: ToolTier::Resident,
        capability: "create and patch files, optionally run verification",
    },
    ToolCatalogEntry {
        name: "bash",
        tier: ToolTier::Resident,
        capability: "run shell commands (foreground or background=true)",
    },
    ToolCatalogEntry {
        name: "bg_task",
        tier: ToolTier::Resident,
        capability: "manage background shell jobs (start, list, status, wait, extend, cancel)",
    },
    ToolCatalogEntry {
        name: "tool_search",
        tier: ToolTier::Resident,
        capability: "load schemas for deferred tools on demand",
    },
    ToolCatalogEntry {
        name: "history_ref",
        tier: ToolTier::Resident,
        capability: "recover historical text or archived shell and edit output",
    },
    // Deferred tools (named-only at init; mounted via tool_search)
    ToolCatalogEntry {
        name: "web_fetch",
        tier: ToolTier::Deferred,
        capability: "fetch an http/https web page as clean plain text (auto-loads web_search too)",
    },
    ToolCatalogEntry {
        name: "web_search",
        tier: ToolTier::Deferred,
        capability: "search the web concurrently for up-to-date facts and URLs (auto-loads web_fetch too)",
    },
    ToolCatalogEntry {
        name: "skill",
        tier: ToolTier::Deferred,
        capability: "list, search, or load local SKILL.md instructions on demand",
    },
    ToolCatalogEntry {
        name: "mcp_search",
        tier: ToolTier::Deferred,
        capability: "search configured persistent MCP servers and inspect schemas (auto-loads mcp_call too)",
    },
    ToolCatalogEntry {
        name: "mcp_call",
        tier: ToolTier::Deferred,
        capability: "invoke 1..8 tool calls on persistent in-process MCP servers (auto-loads mcp_search too)",
    },
    ToolCatalogEntry {
        name: "tool_register",
        tier: ToolTier::Deferred,
        capability: "register, list, or remove direct-exec script tools (auto-loads script_call too)",
    },
    ToolCatalogEntry {
        name: "script_call",
        tier: ToolTier::Deferred,
        capability: "run a registered script tool directly via argv without bash (auto-loads tool_register too)",
    },
    ToolCatalogEntry {
        name: "subagent",
        tier: ToolTier::Resident,
        capability: "run 1..12 concurrent subagents (default read-only explore; mode=worker for edits)",
    },
    ToolCatalogEntry {
        name: "update_plan",
        tier: ToolTier::Deferred,
        capability: "track working plan steps and progress",
    },
    ToolCatalogEntry {
        name: "undo",
        tier: ToolTier::Deferred,
        capability: "revert recent file changes",
    },
    ToolCatalogEntry {
        name: "schedule",
        tier: ToolTier::Deferred,
        capability: "set, list, or cancel delayed or repeating session alarms",
    },
];

pub fn disabled(name: &str) -> bool {
    name == "subagent" && std::env::var("GAP_DISABLE_SUBAGENTS").as_deref() == Ok("1")
}

pub fn all_tools_resident_env() -> bool {
    std::env::var("GAP_ALL_TOOLS_RESIDENT")
        .is_ok_and(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes"))
}

/// Companion tool pairs that are always used together: loading either tool via
/// `tool_search` (or direct invocation) automatically mounts its partner too so
/// the model never wastes a second `tool_search` turn.
const COMPANION_PAIRS: &[(&str, &str)] = &[
    ("web_search", "web_fetch"),
    ("mcp_search", "mcp_call"),
    ("tool_register", "script_call"),
];

pub fn companion_tools(name: &str) -> Vec<&'static str> {
    let mut out = Vec::new();
    for &(a, b) in COMPANION_PAIRS {
        if name == a {
            out.push(b);
        } else if name == b {
            out.push(a);
        }
    }
    out
}

pub fn catalog_entry(name: &str) -> Option<&'static ToolCatalogEntry> {
    TOOL_CATALOG.iter().find(|e| e.name == name)
}

#[derive(Debug, Clone, Default)]
pub struct ToolFaceState {
    mounted: BTreeSet<String>,
}

impl ToolFaceState {
    pub fn is_on_wire(&self, name: &str) -> bool {
        if all_tools_resident_env() {
            return true;
        }
        match catalog_entry(name) {
            Some(entry) => entry.tier == ToolTier::Resident || self.mounted.contains(name),
            None => true,
        }
    }

    /// Mount a known deferred tool (and any companion pair partner)
    /// onto the wire for subsequent turns. Returns true if at least one tool
    /// was newly mounted.
    pub fn mount(&mut self, name: &str) -> bool {
        let mut changed = false;
        if let Some(entry) = catalog_entry(name)
            && entry.tier != ToolTier::Resident
        {
            changed |= self.mounted.insert(entry.name.to_owned());
            for partner in companion_tools(entry.name) {
                if let Some(p_entry) = catalog_entry(partner)
                    && p_entry.tier != ToolTier::Resident
                {
                    changed |= self.mounted.insert(p_entry.name.to_owned());
                }
            }
        }
        changed
    }

    pub fn mounted(&self) -> &BTreeSet<String> {
        &self.mounted
    }

    /// Reconstruct mounted deferred tools from persisted session history so
    /// `--session` resumes keep the exact same wire `tools` array on request 1.
    pub fn replay(
        entries: &[crate::agent::session::SessionEntry],
        all_specs: &[ToolSpec],
    ) -> Self {
        use crate::agent::session::SessionPayload;
        use crate::provider::types::ChatMessage;

        let mut face = Self::default();
        for entry in entries {
            let SessionPayload::Message {
                message: ChatMessage::Assistant { tool_calls, .. },
            } = &entry.payload
            else {
                continue;
            };
            for tc in tool_calls {
                if tc.name == "tool_search" {
                    if let Ok(args) = serde_json::from_str::<Value>(&tc.arguments) {
                        let _ = face.execute_search(&args, all_specs);
                    }
                } else {
                    face.mount(&tc.name);
                }
            }
        }
        face
    }

    /// Static roster appended to the Root system prompt. Kept deterministic across turns
    /// so upstream prompt KV-cache stays warm even as tools mount on the wire.
    pub fn render_roster() -> String {
        if all_tools_resident_env() {
            return String::new();
        }
        let mut out = String::from(
            "\nAdditional tools are available with schemas loaded on demand via `tool_search` (their full schemas arrive on the next turn):\n",
        );
        for entry in TOOL_CATALOG
            .iter()
            .filter(|e| e.tier == ToolTier::Deferred && !disabled(e.name))
        {
            out.push_str(&format!("- `{}`: {}\n", entry.name, entry.capability));
        }
        out
    }

    /// Search deferred tools by explicit names and/or keyword query,
    /// mount matching tools onto the wire, and return concise inline schema summaries
    /// so the model can invoke them on the very next turn without extra lookups.
    pub fn execute_search(&mut self, args: &Value, all_specs: &[ToolSpec]) -> String {
        let mut requested_names: Vec<String> = Vec::new();
        if let Some(arr) = args.get("names").and_then(Value::as_array) {
            for item in arr {
                if let Some(s) = item.as_str() {
                    let trimmed = s.trim();
                    if !trimmed.is_empty() {
                        requested_names.push(trimmed.to_ascii_lowercase());
                    }
                }
            }
        }
        if let Some(single) = args.get("name").and_then(Value::as_str) {
            let trimmed = single.trim();
            if !trimmed.is_empty() {
                requested_names.push(trimmed.to_ascii_lowercase());
            }
        }
        let query = args
            .get("query")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("");
        let query_lower = query.to_ascii_lowercase();
        let query_terms: Vec<&str> = query_lower.split_whitespace().collect();

        let mut matched: Vec<&ToolSpec> = Vec::new();
        for spec in all_specs.iter().filter(|s| !disabled(&s.name)) {
            let name_lower = spec.name.to_ascii_lowercase();
            let exact_name = requested_names.iter().any(|n| n == &name_lower);
            let query_hit = if !query_terms.is_empty() {
                let cap = catalog_entry(&spec.name)
                    .map(|e| e.capability)
                    .unwrap_or("");
                let haystack = format!(
                    "{} {} {}",
                    name_lower,
                    cap.to_ascii_lowercase(),
                    spec.description.to_ascii_lowercase()
                );
                query_terms.iter().all(|term| haystack.contains(term))
            } else {
                false
            };
            let list_all = requested_names.is_empty() && query_terms.is_empty();
            if exact_name
                || query_hit
                || (list_all
                    && catalog_entry(&spec.name).is_some_and(|e| e.tier != ToolTier::Resident))
            {
                matched.push(spec);
            }
        }

        if matched.is_empty() {
            let available: Vec<&str> = TOOL_CATALOG
                .iter()
                .filter(|e| e.tier != ToolTier::Resident)
                .map(|e| e.name)
                .collect();
            return format!(
                "No matching tools found. Available deferred tools: {}",
                available.join(", ")
            );
        }

        // Expand matched tools with companion pair partners (e.g., web_search <-> web_fetch)
        // so one tool_search call mounts and summarizes both schemas together.
        let mut expanded: Vec<&ToolSpec> = Vec::with_capacity(matched.len() + 4);
        let mut seen_names: BTreeSet<&str> = BTreeSet::new();
        for spec in matched {
            if seen_names.insert(spec.name.as_str()) {
                expanded.push(spec);
            }
            for partner in companion_tools(&spec.name) {
                if seen_names.insert(partner)
                    && let Some(p_spec) = all_specs.iter().find(|s| s.name == partner)
                {
                    expanded.push(p_spec);
                }
            }
        }

        const MAX_MOUNT: usize = 8;
        let omitted_names: Vec<&str> = if expanded.len() > MAX_MOUNT {
            expanded[MAX_MOUNT..]
                .iter()
                .map(|s| s.name.as_str())
                .collect()
        } else {
            Vec::new()
        };
        expanded.truncate(MAX_MOUNT);

        let mut lines = Vec::new();
        let mut newly_mounted = Vec::new();
        for spec in &expanded {
            let was_mounted = self.is_on_wire(&spec.name);
            // Companions were already expanded before applying MAX_MOUNT.
            if !was_mounted {
                self.mounted.insert(spec.name.to_owned());
            }
            if !was_mounted && self.is_on_wire(&spec.name) {
                newly_mounted.push(spec.name.as_str());
            }
            let status = if self.is_on_wire(&spec.name) {
                "loaded"
            } else {
                "available"
            };
            let params_summary =
                parameter_hint(&spec.parameters, 320).unwrap_or_else(|| "none".into());
            lines.push(format!(
                "- `{}` ({status}): {} | params: {}",
                spec.name, spec.description, params_summary
            ));
        }

        if !omitted_names.is_empty() {
            lines.push(format!(
                "... ({} more matched tool(s) not mounted due to limit={MAX_MOUNT}: {}; narrow query or pass exact names)",
                omitted_names.len(),
                omitted_names.join(", ")
            ));
        }

        let header = if newly_mounted.is_empty() {
            format!(
                "Matched {} tool(s) (already loaded on wire):",
                expanded.len()
            )
        } else {
            format!(
                "Loaded {} tool(s) onto next turn's schema ({}):",
                newly_mounted.len(),
                newly_mounted.join(", ")
            )
        };
        format!("{header} (* required)\n{}", lines.join("\n"))
    }
}

pub(super) fn check_call_fields(
    args: &Value,
    allowed: &[&str],
    location: &str,
) -> anyhow::Result<()> {
    use anyhow::Context;
    let obj = args
        .as_object()
        .with_context(|| format!("{location} must be an object"))?;
    for key in obj.keys() {
        anyhow::ensure!(
            allowed.contains(&key.as_str()),
            "{location}: unknown field {key:?}. Use {}. {}",
            allowed.join(", "),
            if allowed.contains(&"calls") {
                "Put tool and arguments inside each calls[] item."
            } else {
                "Put tool parameters inside arguments={...}."
            }
        );
    }
    if let Some(value) = obj.get("arguments") {
        anyhow::ensure!(
            value.is_object(),
            "{location}.arguments must be a JSON object, not a string, array or null"
        );
    }
    Ok(())
}

fn parameter_type(v: &Value) -> String {
    if let Some(values) = v["enum"].as_array()
        && !values.is_empty()
        && values.len() <= 6
        && values.iter().all(|x| {
            x.as_str().is_some_and(|s| {
                !s.is_empty()
                    && s.len() <= 20
                    && s.chars()
                        .all(|c| c.is_ascii_alphanumeric() || "_-.".contains(c))
            })
        })
    {
        return values
            .iter()
            .filter_map(Value::as_str)
            .collect::<Vec<_>>()
            .join("|");
    }
    let ty = v["type"].as_str().unwrap_or("?");
    if ty == "?"
        && let Some(types) = v["type"].as_array()
    {
        return types
            .iter()
            .filter_map(Value::as_str)
            .collect::<Vec<_>>()
            .join("|");
    }
    if ty == "array" {
        return format!("{}[]", v["items"]["type"].as_str().unwrap_or("?"));
    }
    ty.to_owned()
}

/// A bounded discovery hint, never a substitute for JSON Schema validation.
pub(super) fn parameter_hint(schema: &Value, limit: usize) -> Option<String> {
    let props = schema["properties"].as_object().filter(|v| !v.is_empty())?;
    let required: BTreeSet<_> = schema["required"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect();
    let mut out = String::new();
    for mandatory in [true, false] {
        for (key, spec) in props {
            if required.contains(key.as_str()) != mandatory {
                continue;
            }
            if key.len() > limit
                || key.contains([',', ':', '*'])
                || key.chars().any(char::is_control)
            {
                out.push_str(" …");
                return Some(out);
            }
            let marker = if mandatory { "*" } else { "" };
            let field = format!("{key}{marker}:{}", parameter_type(spec));
            if out.len() + field.len() + 2 > limit || field.contains(['\n', '\r', '`']) {
                out.push_str(" …");
                return Some(out);
            }
            if !out.is_empty() {
                out.push_str(", ");
            }
            out.push_str(&field);
        }
    }
    Some(out)
}

#[derive(Debug, Clone, Copy, Default)]
pub struct ToolCallStats {
    pub calls: u64,
    pub fails: u64,
    pub last_used_secs_ago: Option<u64>,
}

fn format_last_used(secs: Option<u64>) -> String {
    let Some(s) = secs else {
        return "never".into();
    };
    if s < 5 {
        "just now".into()
    } else if s < 60 {
        format!("{s}s ago")
    } else if s < 3600 {
        format!("{}m ago", s / 60)
    } else if s < 86_400 {
        format!("{}h ago", s / 3600)
    } else {
        format!("{}d ago", s / 86_400)
    }
}

/// Render a clean box-drawn tool face status table for the TUI `/tools` window.
pub fn render_tools_panel(
    mounted: &BTreeSet<String>,
    stats: &HashMap<String, ToolCallStats>,
    mcp_servers: &[String],
    script_tools: &[String],
    local_skills: &[String],
) -> Vec<String> {
    let all_resident = all_tools_resident_env();
    let profile = if all_resident {
        "all-resident"
    } else {
        "face-default"
    };

    let mut entries: Vec<&ToolCatalogEntry> = TOOL_CATALOG.iter().collect();
    entries.sort_by_key(|e| e.name);

    let mut rows: Vec<[String; 7]> = Vec::with_capacity(entries.len());
    let mut live_count = 0usize;
    let mut dormant_count = 0usize;

    for entry in entries {
        let is_live =
            all_resident || entry.tier == ToolTier::Resident || mounted.contains(entry.name);
        if is_live {
            live_count += 1;
        } else {
            dormant_count += 1;
        }
        let mode = match entry.tier {
            ToolTier::Resident => "resident",
            ToolTier::Deferred => "on demand",
        };
        let state = if is_live { "live" } else { "dormant" };
        let st = stats.get(entry.name).copied().unwrap_or_default();
        let calls_s = if st.calls == 0 {
            "-".into()
        } else {
            st.calls.to_string()
        };
        let fail_s = if st.calls == 0 {
            "-".into()
        } else {
            st.fails.to_string()
        };
        let last_s = format_last_used(st.last_used_secs_ago);
        rows.push([
            entry.name.to_owned(),
            "builtin".into(),
            mode.into(),
            state.into(),
            calls_s,
            fail_s,
            last_s,
        ]);
    }

    let headers = [
        "TOOL",
        "SOURCE",
        "MODE",
        "STATE",
        "CALLS",
        "FAIL",
        "LAST USED",
    ];
    let mut widths: [usize; 7] = headers.map(str::len);
    for row in &rows {
        for (i, cell) in row.iter().enumerate() {
            widths[i] = widths[i].max(cell.len());
        }
    }

    let make_border = |left: char, mid: char, right: char| -> String {
        let mut s = String::new();
        s.push(left);
        for (i, &w) in widths.iter().enumerate() {
            if i > 0 {
                s.push(mid);
            }
            for _ in 0..(w + 2) {
                s.push('─');
            }
        }
        s.push(right);
        s
    };

    let make_row = |cells: &[&str; 7]| -> String {
        let mut s = String::from("│");
        for (i, cell) in cells.iter().enumerate() {
            let w = widths[i];
            s.push(' ');
            s.push_str(&format!("{cell:<w$}"));
            s.push_str(" │");
        }
        s
    };

    let mut out = Vec::with_capacity(rows.len() + 12);
    out.push(format!(
        "● tool face · {profile} · {} tools · {live_count} live · {dormant_count} dormant",
        rows.len()
    ));
    out.push(String::new());
    out.push(make_border('┌', '┬', '┐'));
    out.push(make_row(&headers));
    out.push(make_border('├', '┼', '┤'));
    for row in &rows {
        let refs = [
            row[0].as_str(),
            row[1].as_str(),
            row[2].as_str(),
            row[3].as_str(),
            row[4].as_str(),
            row[5].as_str(),
            row[6].as_str(),
        ];
        out.push(make_row(&refs));
    }
    out.push(make_border('└', '┴', '┘'));
    out.push(String::new());
    if mcp_servers.is_empty() {
        out.push("MCP servers (0): none  (configure ~/.gap-harness/connections.json)".into());
    } else {
        out.push(format!(
            "MCP servers ({}): {}  (via mcp_search / mcp_call)",
            mcp_servers.len(),
            mcp_servers.join(", ")
        ));
    }
    if script_tools.is_empty() {
        out.push("Script tools (0): none  (register via tool_register)".into());
    } else {
        out.push(format!(
            "Script tools ({}): {}  (via script_call)",
            script_tools.len(),
            script_tools.join(", ")
        ));
    }
    if local_skills.is_empty() {
        out.push(
            "Local skills (0): none  (add SKILL.md under .agents/skills or ~/.agents/skills)"
                .into(),
        );
    } else {
        const MAX_SHOW: usize = 8;
        let preview = if local_skills.len() > MAX_SHOW {
            format!(
                "{}, +{} more",
                local_skills[..MAX_SHOW].join(", "),
                local_skills.len() - MAX_SHOW
            )
        } else {
            local_skills.join(", ")
        };
        out.push(format!(
            "Local skills ({}): {}  (via skill)",
            local_skills.len(),
            preview
        ));
    }
    out.push("Tip: set GAP_ALL_TOOLS_RESIDENT=1 to mount all builtin tools from turn 1.".into());
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::tools::builtin_tool_specs;
    use serde_json::json;

    #[test]
    fn compact_hints_keep_required_fields_first_and_bound_untrusted_schema() {
        let schema = json!({"properties":{"other":{"type":"array","items":{"type":"object"}},
            "pattern":{"type":"string"}, "mode":{"enum":["raw","text"]}}, "required":["pattern"]});
        assert_eq!(
            parameter_hint(&schema, 128).unwrap(),
            "pattern*:string, other:object[], mode:raw|text"
        );
        assert_eq!(parameter_hint(&schema, 21).unwrap(), "pattern*:string …");
        assert_eq!(
            parameter_hint(&json!({"properties":{"x\nmisleading":{}}}), 128)
                .unwrap()
                .trim(),
            "…"
        );
        assert!(parameter_hint(&json!({}), 128).is_none());
    }

    #[test]
    fn catalog_covers_every_builtin_tool_spec() {
        let specs = builtin_tool_specs();
        for spec in specs {
            assert!(
                catalog_entry(&spec.name).is_some(),
                "builtin tool '{}' missing from TOOL_CATALOG",
                spec.name
            );
        }
        assert_eq!(specs.len(), TOOL_CATALOG.len());
    }

    #[test]
    fn tool_search_mounts_deferred_tools_and_preserves_resident_defaults() {
        let mut face = ToolFaceState::default();
        assert!(face.is_on_wire("read"));
        assert!(face.is_on_wire("repo_map"));
        assert!(face.is_on_wire("tool_search"));
        assert!(!face.is_on_wire("web_fetch"));
        assert!(face.is_on_wire("bg_task"));
        assert!(face.is_on_wire("history_ref"));

        let specs = builtin_tool_specs();
        let out = face.execute_search(&json!({"names": ["web_fetch", "web_search"]}), specs);
        assert!(out.contains("web_fetch"));
        assert!(out.contains("web_search"));
        assert!(face.is_on_wire("web_fetch"));
        assert!(face.is_on_wire("web_search"));
        assert!(!face.is_on_wire("undo"));

        assert!(face.is_on_wire("bg_task"));
        assert!(face.is_on_wire("history_ref"));
    }

    #[test]
    fn roster_lists_deferred_names_deterministically() {
        let r1 = ToolFaceState::render_roster();
        let r2 = ToolFaceState::render_roster();
        assert_eq!(r1, r2);
        assert!(r1.contains("`web_fetch`"));
        assert!(r1.contains("`web_search`"));
        assert!(!r1.contains("`bg_task`"));
        assert!(!r1.contains("`history_ref`"));
        assert!(!r1.contains("`read`"));
    }

    #[test]
    fn tool_search_auto_mounts_companion_pairs_in_one_call() {
        let mut face = ToolFaceState::default();
        let specs = builtin_tool_specs();

        let web_out = face.execute_search(&json!({"names": ["web_search"]}), specs);
        assert!(web_out.contains("Loaded 2 tool(s)"), "{web_out}");
        assert!(web_out.contains("web_search"), "{web_out}");
        assert!(web_out.contains("web_fetch"), "{web_out}");
        assert!(face.is_on_wire("web_search"));
        assert!(face.is_on_wire("web_fetch"));

        let mcp_out = face.execute_search(&json!({"names": ["mcp_search"]}), specs);
        assert!(mcp_out.contains("mcp_search"), "{mcp_out}");
        assert!(mcp_out.contains("mcp_call"), "{mcp_out}");
        assert!(face.is_on_wire("mcp_search"));
        assert!(face.is_on_wire("mcp_call"));

        let skill_out = face.execute_search(&json!({"names": ["skill"]}), specs);
        assert!(skill_out.contains("skill"), "{skill_out}");
        assert!(face.is_on_wire("skill"));
    }

    #[test]
    fn tool_search_reports_omitted_matches_beyond_mount_cap() {
        let mut face = ToolFaceState::default();
        let specs = builtin_tool_specs();
        let all_names: Vec<&str> = specs.iter().map(|s| s.name.as_str()).collect();
        let out = face.execute_search(&json!({"names": all_names}), specs);
        assert!(
            out.contains("more matched tool(s) not mounted due to limit=8"),
            "{out}"
        );
    }

    #[test]
    fn renders_tools_panel_with_live_dormant_and_stats() {
        let mut mounted = BTreeSet::new();
        mounted.insert("mcp_search".to_owned());
        let mut stats = HashMap::new();
        stats.insert(
            "bash".to_owned(),
            ToolCallStats {
                calls: 3,
                fails: 1,
                last_used_secs_ago: Some(12),
            },
        );
        let lines = render_tools_panel(
            &mounted,
            &stats,
            &["qmd".to_owned(), "tavily".to_owned()],
            &[],
            &["agent-browser".to_owned(), "anysearch".to_owned()],
        );
        let text = lines.join("\n");
        assert!(text.contains("tool face"), "{text}");
        assert!(text.contains("20 tools"), "{text}");
        assert!(text.contains("11 live"), "{text}");
        assert!(text.contains("9 dormant"), "{text}");
        assert!(text.contains("│ bash"), "{text}");
        assert!(text.contains("│ skill"), "{text}");
        assert!(text.contains("12s ago"), "{text}");
        assert!(text.contains("│ mcp_search"), "{text}");
        assert!(text.contains("MCP servers (2): qmd, tavily"), "{text}");
        assert!(
            text.contains("Local skills (2): agent-browser, anysearch"),
            "{text}"
        );
    }

    #[test]
    fn replay_restores_mounted_tools_from_session_history() {
        use crate::agent::session::{SessionEntry, SessionPayload};
        use crate::provider::types::{ChatMessage, ToolCall};

        let entries = vec![SessionEntry {
            id: "e1".into(),
            timestamp: "2026-12-31T00:00:00Z".into(),
            payload: SessionPayload::Message {
                message: ChatMessage::Assistant {
                    content: String::new(),
                    thinking: String::new(),
                    tool_calls: vec![
                        ToolCall {
                            id: "c1".into(),
                            name: "tool_search".into(),
                            arguments: r#"{"names":["web_search"]}"#.into(),
                        },
                        ToolCall {
                            id: "c2".into(),
                            name: "update_plan".into(),
                            arguments: "{}".into(),
                        },
                    ],
                    responses: None,
                },
            },
        }];

        let face = ToolFaceState::replay(&entries, builtin_tool_specs());
        assert!(face.is_on_wire("subagent"));
        assert!(face.is_on_wire("web_search"));
        assert!(face.is_on_wire("web_fetch"));
        assert!(face.is_on_wire("update_plan"));
        assert!(!face.is_on_wire("undo"));
    }
}
