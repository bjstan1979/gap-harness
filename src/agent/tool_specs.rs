use crate::provider::types::ToolSpec;
use serde_json::json;

pub fn builtin_tool_specs() -> Vec<ToolSpec> {
    let lifecycle = json!({
        "type": "string",
        "enum": ["detached", "linked"],
        "description": "Background only. Default detached. linked stops on turn cancellation."
    });
    vec![
        ToolSpec {
            name: "read".into(),
            description: "Read a UTF-8 text file (with 1-based line numbers) or image (jpg/png/gif/webp/bmp). Set mode='outline' to list declarations/headings with line numbers for large files. Safe to call in parallel across multiple files.".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "path": { "type": "string", "description": "File path (relative to cwd or absolute)" },
                    "offset": { "type": "integer", "description": "1-based start line (default 1)" },
                    "limit": { "type": "integer", "description": "Max lines to read (default 500, max 2000)" },
                    "mode": { "type": "string", "enum": ["lines", "outline"], "description": "Default 'lines'; 'outline' returns structural symbols with line numbers" }
                },
                "required": ["path"]
            }),
        },
        ToolSpec {
            name: "glob".into(),
            description: "Fast native file finder respecting .gitignore (no shell startup). Prefer this over bash find/ls. Safe to call in parallel.".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "pattern": { "type": "string", "description": "Glob pattern, e.g. '**/*.rs', '*.ts', 'src/**/*.py'" },
                    "path": { "type": "string", "description": "Root directory (default cwd)" },
                    "limit": { "type": "integer", "description": "Max results (default 100, max 500)" }
                },
                "required": ["pattern"]
            }),
        },
        ToolSpec {
            name: "grep".into(),
            description: "Fast native regex/text search respecting .gitignore (no shell startup). Prefer this over bash rg/grep. Safe to call in parallel.".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "pattern": { "type": "string", "description": "Regex pattern (or literal when literal=true)" },
                    "path": { "type": "string", "description": "File or directory to search (default cwd)" },
                    "glob": { "type": "string", "description": "Optional filename glob filter, e.g. '*.rs'" },
                    "mode": { "type": "string", "enum": ["matches", "files", "count"], "description": "Default 'matches'" },
                    "case_insensitive": { "type": "boolean" },
                    "literal": { "type": "boolean" },
                    "context": { "type": "integer", "description": "Context lines around matches (0..5)" },
                    "limit": { "type": "integer", "description": "Max matches/files (default 50, max 200)" }
                },
                "required": ["pattern"]
            }),
        },
        ToolSpec {
            name: "write".into(),
            description: "Create or overwrite a UTF-8 file atomically and record its previous state for file-level undo. Distinct files can be written in parallel.".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "path": { "type": "string" },
                    "content": { "type": "string" }
                },
                "required": ["path", "content"]
            }),
        },
        ToolSpec {
            name: "edit".into(),
            description: "Batch non-overlapping changes to one file in edits, all against the original content. Applied atomically. Omit unused fields. oldText matches whole lines first (tolerating whitespace/indentation), then exact fragment; must be unique unless nearLine or replaceAll is given. Line-range edits need a fresh read. Send independent edits to different files in the same response.".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "path": { "type": "string" },
                    "edits": {
                        "type": "array",
                        "items": {
                            "type": "object",
                            "properties": {
                                "oldText": { "type": "string" },
                                "newText": { "type": "string" },
                                "nearLine": { "type": "integer" },
                                "replaceAll": { "type": "boolean" },
                                "startLine": { "type": "integer" },
                                "endLine": { "type": "integer" },
                                "afterLine": { "type": "integer" }
                            }
                        }
                    },
                    "dryRun": { "type": "boolean" }
                },
                "required": ["path", "edits"]
            }),
        },
        ToolSpec {
            name: "undo".into(),
            description: "Lightweight file-level undo for recent write/edit calls only (does not undo bash side effects). Use action='list' to inspect undoable edits, or action='undo' to revert the last N edits (optionally scoped to one path).".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "action": { "type": "string", "enum": ["undo", "list"], "description": "Default 'undo'" },
                    "path": { "type": "string", "description": "Optional file path to undo edits for" },
                    "steps": { "type": "integer", "description": "How many recent edits to revert (default 1, max 20)" },
                    "force": { "type": "boolean", "description": "Overwrite even if the file changed outside write/edit" }
                }
            }),
        },
        ToolSpec {
            name: "bash".into(),
            description: format!(
                "Run {} in the foreground ({}s, max {}s). Multiple independent bash calls in one turn run in parallel. For long-running jobs, use background=true (bg_task) without &. Detached daemons (e.g. browser sessions) survive normal exit; timeout/cancel kills the process tree.",
                crate::agent::shell_launch::name(),
                crate::agent::shell::DEFAULT_TIMEOUT_SECS,
                crate::agent::shell::MAX_TIMEOUT_SECS,
            ),
            parameters: json!({
                "type": "object",
                "properties": {
                    "command": { "type": "string" },
                    "cwd": { "type": "string" },
                    "background": { "type": "boolean", "description": "Defaults to false. Foreground commands ignore lifecycle." },
                    "lifecycle": lifecycle,
                    "timeout": { "type": "integer", "description": "Seconds before kill; background uses bg_task limits." }
                },
                "required": ["command"]
            }),
        },
        ToolSpec {
            name: "bg_task".into(),
            description: format!(
                "Start {} without &. Use id for status (tail/log), wait or cancel. list: latest 30 plus active. Wait timeout leaves job running. Completions wake open sessions. Check final status.",
                crate::agent::shell_launch::name()
            ),
            parameters: json!({
                "type": "object",
                "required": ["action"],
                "properties": {
                    "action": { "type": "string", "enum": ["start", "list", "status", "wait", "cancel"] },
                    "id": { "type": "string", "description": "Job UUID or unique prefix of at least 8 characters" },
                    "command": { "type": "string" },
                    "cwd": { "type": "string" },
                    "lifecycle": lifecycle,
                    "timeout": { "type": "integer", "description": "Seconds: start 86400 (max 604800), wait 30 (max 600)." }
                }
            }),
        },
        ToolSpec {
            name: "schedule".into(),
            description: "Wake this session later (even after turn end). Use bg_task for commands/conditions. set/list return current time. Cancel repeating alarms when done.".into(),
            parameters: json!({
                "type": "object",
                "required": ["action"],
                "properties": {
                    "action": { "type": "string", "enum": ["set", "list", "cancel"] },
                    "message": { "type": "string", "description": "Self-contained wake prompt" },
                    "in": { "type": "string", "description": "90s, 20m, 2h, 1d" },
                    "at": { "type": "string", "description": "Local HH:MM or YYYY-MM-DD HH:MM" },
                    "every": { "type": "string", "description": "Repeat >=60s" },
                    "times": { "type": "integer", "description": "Max rings (default unlimited)" },
                    "id": { "type": "string", "description": "cancel: id or 'all'" }
                }
            }),
        },
        ToolSpec {
            name: "gap_review".into(),
            description: "Optional pre-delivery review for complex, risky, or escalated turns. Call alone once for objective evidence and review prompts; skip for simple, well-verified turns.".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "escalations": {
                        "type": "array",
                        "description": "Optional log of minimal necessary boundary escalations made to avoid irreversible cost.",
                        "items": {
                            "type": "object",
                            "properties": {
                                "constraint": { "type": "string" },
                                "invalidating_fact": { "type": "string" },
                                "irreversible_cost": { "type": "string" },
                                "unknowns": { "type": "string" },
                                "action": { "type": "string" }
                            },
                            "required": ["constraint", "invalidating_fact", "irreversible_cost", "unknowns", "action"]
                        }
                    }
                }
            }),
        },
        ToolSpec {
            name: "history_ref".into(),
            description: "Recover a historical entry verbatim by entryId without re-running commands: tool output, message, compaction summary, or, with the toolCallId of an assistant entry, the arguments of that call.".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "entryId": { "type": "string" },
                    "toolCallId": { "type": "string" },
                    "offset": { "type": "integer", "description": "Character offset for pagination (default 0)" }
                },
                "required": ["entryId"]
            }),
        },
        ToolSpec {
            name: "subagent".into(),
            description: "Delegate independent work when direct batched tools would be slower. 1..12 tasks, up to 6 concurrent streams. action: 'run' (default), 'start' (async), 'status', 'wait', 'cancel'. mode: 'explore' or 'worker' (fast adaptive effort). Use worktree=true + auto_merge=true for parallel writes, contract for shared specs, depends_on for staged handoffs, verify for post-merge check. Parent-read files auto-inherit.".into(),
            parameters: {
                let task_item = json!({
                    "type": "object",
                    "required": ["prompt"],
                    "properties": {
                        "name": { "type": "string" },
                        "prompt": { "type": "string" },
                        "mode": { "type": "string", "enum": ["explore", "worker"] },
                        "model": { "type": "string" },
                        "reasoning_effort": { "type": "string", "enum": ["off", "low", "medium", "high", "inherit"] },
                        "cwd": { "type": "string" },
                        "worktree": { "type": "boolean" },
                        "auto_merge": { "type": "boolean" },
                        "branch": { "type": "string" },
                        "context_files": { "type": "array", "items": { "type": "string" } },
                        "depends_on": { "type": "array", "items": { "type": "string" } },
                        "produces": { "type": "array", "items": { "type": "string" } },
                        "max_calls": { "type": "integer" }
                    }
                });
                json!({
                    "type": "object",
                    "properties": {
                        "action": { "type": "string", "enum": ["run", "start", "status", "wait", "cancel"] },
                        "ids": { "type": "array", "items": { "type": "string" } },
                        "wait_all": { "type": "boolean" },
                        "timeout": { "type": "integer" },
                        "prompt": { "type": "string" },
                        "name": { "type": "string" },
                        "mode": { "type": "string", "enum": ["explore", "worker"] },
                        "model": { "type": "string" },
                        "reasoning_effort": { "type": "string", "enum": ["off", "low", "medium", "high", "inherit"] },
                        "cwd": { "type": "string" },
                        "worktree": { "type": "boolean" },
                        "auto_merge": { "type": "boolean" },
                        "branch": { "type": "string" },
                        "context_files": { "type": "array", "items": { "type": "string" } },
                        "contract": { "description": "Shared contract string/object injected into all units" },
                        "verify": { "description": "Optional post-merge check command string or {command,cwd?,timeout?}" },
                        "max_calls": { "type": "integer" },
                        "tasks": {
                            "type": "array",
                            "description": "1..12 units (inherit top-level mode/worktree/auto_merge/context_files)",
                            "items": task_item
                        }
                    }
                })
            },
        },
        ToolSpec {
            name: "update_plan".into(),
            description: "Sideband control channel: replace the working plan (at most one in_progress). Runs inline without blocking parallel tool waves; ALWAYS pair with real work calls in the same turn, never spend a solo turn only calling update_plan.".into(),
            parameters: json!({
                "type": "object",
                "required": ["steps"],
                "properties": {
                    "steps": {
                        "type": "array",
                        "minItems": 1,
                        "items": {
                            "type": "object",
                            "required": ["id", "goal", "status"],
                            "properties": {
                                "id": { "type": "string" },
                                "goal": { "type": "string" },
                                "status": { "type": "string", "enum": ["pending", "in_progress", "completed"] }
                            }
                        }
                    },
                    "progress": {
                        "type": "object",
                        "properties": {
                            "files_changed": { "type": "array", "items": { "type": "string" } },
                            "verification": { "type": "array", "items": { "type": "string" } },
                            "decisions": { "type": "array", "items": { "type": "string" } }
                        }
                    }
                }
            }),
        },
    ]
}

#[cfg(test)]
mod tests {
    use super::builtin_tool_specs;

    #[test]
    fn tool_schemas_keep_path_before_large_payloads() {
        let specs = builtin_tool_specs();
        let edit = specs.iter().find(|t| t.name == "edit").unwrap();
        let edit_json = serde_json::to_string(&edit.parameters["properties"]).unwrap();
        assert!(
            edit_json.find("\"path\"").unwrap() < edit_json.find("\"edits\"").unwrap(),
            "edit schema must emit path before edits: {edit_json}"
        );
        let write = specs.iter().find(|t| t.name == "write").unwrap();
        let write_json = serde_json::to_string(&write.parameters["properties"]).unwrap();
        assert!(
            write_json.find("\"path\"").unwrap() < write_json.find("\"content\"").unwrap(),
            "write schema must emit path before content: {write_json}"
        );
    }
}
