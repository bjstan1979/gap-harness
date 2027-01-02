use crate::provider::types::ToolSpec;
use std::sync::LazyLock;

// Keep static schemas as data rather than generating thousands of instructions
// to construct JSON objects. Only the shell descriptions depend on the host.
pub fn builtin_tool_specs() -> &'static [ToolSpec] {
    static SPECS: LazyLock<Vec<ToolSpec>> = LazyLock::new(|| {
        let mut specs: Vec<ToolSpec> = serde_json::from_str(include_str!("tool_specs.json"))
            .expect("valid built-in tool definitions");
        let shell = crate::agent::shell_launch::name();
        for spec in &mut specs {
            spec.description = match spec.name.as_str() {
                "bash" => format!(
                    "Run {} in the foreground (normally {}s, max {}s). background=true starts a managed bg_task. Detached daemons (e.g. browser sessions) survive normal exit; timeout/cancel kills the process tree. Current session env: GAP_SESSION_FILE (absolute JSONL path), GAP_SESSION_DIR, GAP_SESSION_ID.",
                    shell,
                    crate::agent::shell::DEFAULT_TIMEOUT_SECS,
                    crate::agent::shell::MAX_TIMEOUT_SECS,
                ),
                "bg_task" => format!(
                    "Start {} without &. Use id for status (tail/log and sampled activity when available), wait, extend or cancel. Extend a running job before expiry instead of restarting. Never exceed user limits. Quiet output alone does not imply a hang. list: latest 30 plus active. Wait timeout leaves job running. Completions wake open sessions. Check final status.",
                    shell
                ),
                _ => continue,
            };
        }
        specs
    });
    &SPECS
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
            edit_json.find("\"path\"").unwrap() < edit_json.find("\"content\"").unwrap(),
            "edit schema must emit path before content: {edit_json}"
        );
        assert!(
            edit_json.find("\"path\"").unwrap() < edit_json.find("\"edits\"").unwrap(),
            "edit schema must emit path before edits: {edit_json}"
        );
        assert!(
            specs.iter().all(|t| t.name != "write"),
            "write must be unified into edit"
        );
    }

    #[test]
    fn subagent_max_calls_schema_documents_live_defaults_and_batch_counting() {
        use crate::agent::subagent::{
            DEFAULT_EXPLORE_MAX_CALLS, DEFAULT_WORKER_MAX_CALLS, MAX_SUBAGENT_CALLS,
        };
        let specs = builtin_tool_specs();
        let subagent = specs.iter().find(|t| t.name == "subagent").unwrap();
        let top_desc = subagent.parameters["properties"]["max_calls"]["description"]
            .as_str()
            .expect("top-level subagent max_calls must have description");
        let task_desc = subagent.parameters["properties"]["tasks"]["items"]["properties"]
            ["max_calls"]["description"]
            .as_str()
            .expect("task-level subagent max_calls must have description");
        for desc in [top_desc, task_desc] {
            assert!(
                desc.contains(&format!("explore {DEFAULT_EXPLORE_MAX_CALLS}")),
                "{desc}"
            );
            assert!(
                desc.contains(&format!("worker {DEFAULT_WORKER_MAX_CALLS}")),
                "{desc}"
            );
            assert!(
                desc.contains(&format!("max {MAX_SUBAGENT_CALLS}")),
                "{desc}"
            );
            assert!(desc.to_ascii_lowercase().contains("batch"), "{desc}");
        }
    }

    #[test]
    fn exploration_schemas_expose_read_outline_and_grep_symbols() {
        let specs = builtin_tool_specs();
        let read = specs.iter().find(|t| t.name == "read").unwrap();
        let read_modes = read.parameters["properties"]["mode"]["enum"]
            .as_array()
            .expect("read.mode enum must be exposed");
        assert!(read_modes.iter().any(|v| v == "outline"), "{read_modes:?}");

        let grep = specs.iter().find(|t| t.name == "grep").unwrap();
        let grep_modes = grep.parameters["properties"]["mode"]["enum"]
            .as_array()
            .expect("grep.mode enum must be exposed");
        assert!(grep_modes.iter().any(|v| v == "symbols"), "{grep_modes:?}");
    }

    #[test]
    fn subagent_wait_schema_discourages_short_polling() {
        let specs = builtin_tool_specs();
        let subagent = specs.iter().find(|t| t.name == "subagent").unwrap();
        let timeout_desc = subagent.parameters["properties"]["timeout"]["description"]
            .as_str()
            .expect("subagent timeout must have description");
        assert!(timeout_desc.contains("300s"), "{timeout_desc}");
        assert!(
            timeout_desc.to_ascii_lowercase().contains("polling"),
            "{timeout_desc}"
        );
    }
}
