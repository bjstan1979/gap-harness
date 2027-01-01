use crate::provider::types::ToolSpec;
use std::sync::LazyLock;

// Keep static schemas as data rather than generating thousands of instructions
// to construct JSON objects. Apply host and experiment settings once.
pub fn builtin_tool_specs() -> &'static [ToolSpec] {
    static SPECS: LazyLock<Vec<ToolSpec>> = LazyLock::new(|| {
        let mut specs: Vec<ToolSpec> = serde_json::from_str(include_str!("tool_specs.json"))
            .expect("valid built-in tool definitions");
        let shell = crate::agent::shell_launch::name();
        for spec in &mut specs {
            if spec.name == "edit" && crate::agent::edit::stable::automatic() {
                spec.description = "Patch UTF-8. Use startLine/endLine (inclusive) or beforeLine/afterLine on one current read for large deletions/replacements; after writes read again for line edits. Use unique oldText (or nearLine/replaceAll) for small surgical edits; keep full indentation. Empty newText deletes. content: new, fully read <=120 lines or session-created <=400; rewrites <=16 KiB. Batch multi-file edits via files. Undo per file.".into();
            }
            if spec.name == "edit" && crate::agent::edit::stable::explicit() {
                spec.description = "Patch UTF-8 on original lines: inclusive startLine/endLine or beforeLine/afterLine. Prefer beforeLine at boundaries. Unique oldText unless nearLine or replaceAll; keep full indentation. Empty newText deletes. content: new, fully read <=120 lines or session-created <=400; rewrites <=16 KiB. Batch via files. Undo per file.".into();
                spec.parameters["properties"]["view"] = serde_json::json!({"type":"string","description":"Prefer latest read ID for single-path line edits. Complete lines shown there only; expires on change. No oldText/nearLine/replaceAll/content/files."});
            }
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
            edit_json.find("\"path\"").unwrap() < edit_json.find("\"edits\"").unwrap(),
            "edit schema must emit path before edits: {edit_json}"
        );
        assert!(specs.iter().all(|t| t.name != "write"));
        assert!(edit_json.find("\"path\"").unwrap() < edit_json.find("\"content\"").unwrap());
    }
}
