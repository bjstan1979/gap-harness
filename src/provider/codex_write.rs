//! Wire-only Codex custom tool for `edit` using the Lark multi-file patch grammar.
use crate::agent::edit::patch::parse_patch;
use crate::provider::types::ToolCall;
use anyhow::Result;
use serde_json::{Value, json};

const PATCH_GRAMMAR: &str = "\
start: begin_patch verify_line? (apply_file | hunk+) end_patch
begin_patch: \"*** Begin Patch\" LF
verify_line: \"*** Verify: \" /(.+)/ LF
apply_file: \"*** Apply Patch File: \" filename LF
end_patch: \"*** End Patch\" LF?

hunk: add_hunk | delete_hunk | update_hunk
add_hunk: \"*** Add File: \" filename LF add_line*
delete_hunk: \"*** Delete File: \" filename LF
update_hunk: \"*** Update File: \" filename LF change_move? change?

filename: /(.+)/
add_line: \"+\" /(.*)/ LF -> line

change_move: \"*** Move to: \" filename LF
change: (change_context | change_line)+ eof_line?
change_context: (\"@@\" | \"@@ \" /(.+)/) LF
change_line: (\"+\" | \"-\" | \" \") /(.*)/ LF
eof_line: \"*** End of File\" LF

%import common.LF
";

pub(super) fn spec() -> Value {
    json!({
        "type": "custom",
        "name": "edit",
        "description": "Create, update, move, or delete one or more UTF-8 files in a single patch.\nFormat:\n*** Begin Patch\n[*** Verify: <shell command>]\n*** Add File: <path>\n+<line>\n*** Update File: <path>\n[*** Move to: <new_path>]\n@@ [context line]\n <unchanged context>\n-<removed line>\n+<added line>\n*** Delete File: <path>\n*** End Patch\nBulk/generated edits: to apply a locally generated patch file (same '*** Begin Patch ... *** End Patch' format) or JSON manifest ([{\"path\",\"before\",\"after\"}], using \"before\": null to create a new file) inside the workspace without retranscribing large outputs through model tokens, send:\n*** Begin Patch\n[*** Verify: <shell command>]\n*** Apply Patch File: <path>\n*** End Patch\nRules: Use relative workspace paths. Prefix every content line in Add File with '+'. In Update File, include ~3 unchanged context lines (prefixed with a space) around edits so each hunk matches uniquely. Optional '*** Verify: cmd' right after '*** Begin Patch' runs a post-edit shell check (Bash pipefail; failure keeps edits) in the same turn. Undo per file.",
        "format": {
            "type": "grammar",
            "syntax": "lark",
            "definition": PATCH_GRAMMAR,
        }
    })
}

pub(crate) fn enabled() -> bool {
    let disabled = |key: &str| std::env::var(key).is_ok_and(|s| s.trim() == "0");
    !disabled("GAP_RAW_EDIT") && !disabled("GAP_RAW_WRITE")
}

pub(super) fn offered(body: &Value) -> bool {
    body["tools"].as_array().is_some_and(|tools| {
        tools
            .iter()
            .any(|t| t["type"] == "custom" && t["name"] == "edit")
    })
}

pub(super) fn arguments(input: &str) -> Result<String> {
    let parsed = parse_patch(input)?;
    let mut obj = json!({ "patch": input });
    if let Some(cmd) = parsed.verify {
        obj["verify"] = json!(cmd);
    }
    Ok(obj.to_string())
}

pub(super) fn replay(tc: &ToolCall, id: Option<&str>) -> Option<Value> {
    if tc.name != "edit" {
        return None;
    }
    let args: Value = serde_json::from_str(&tc.arguments).ok()?;
    let patch = args["patch"].as_str()?;
    let mut item = json!({
        "type": "custom_tool_call",
        "name": "edit",
        "call_id": tc.id,
        "input": patch,
        "status": "completed",
    });
    if let Some(id) = id.filter(|s| s.starts_with("ctc_") && s.len() <= 64) {
        item["id"] = json!(id);
    }
    Some(item)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn raw_patch_arguments_validate_and_extract_verify() {
        let raw =
            "*** Begin Patch\n*** Verify: cargo test\n*** Add File: a.txt\n+hello\n*** End Patch\n";
        let args: Value = serde_json::from_str(&arguments(raw).unwrap()).unwrap();
        assert_eq!(args["patch"], raw);
        assert_eq!(args["verify"], "cargo test");

        let plain = "*** Begin Patch\n*** Update File: a.txt\n@@\n-old\n+new\n*** End Patch\n";
        let args: Value = serde_json::from_str(&arguments(plain).unwrap()).unwrap();
        assert_eq!(args["patch"], plain);
        assert!(args.get("verify").is_none());

        assert!(arguments("not a patch").is_err());
    }

    #[test]
    fn replay_emits_custom_tool_call_verbatim_for_patch_edits_and_skips_json_edits() {
        let raw = "*** Begin Patch\n*** Add File: a.rs\n+fn main() {}\n*** End Patch\n";
        let tc = ToolCall {
            id: "call_1".into(),
            name: "edit".into(),
            arguments: json!({"patch": raw}).to_string(),
        };
        let item = replay(&tc, Some("ctc_1")).unwrap();
        assert_eq!(item["type"], "custom_tool_call");
        assert_eq!(item["name"], "edit");
        assert_eq!(item["input"], raw);
        assert_eq!(item["id"], "ctc_1");

        let json_edit = ToolCall {
            id: "call_2".into(),
            name: "edit".into(),
            arguments: json!({"path": "a.rs", "content": "hi"}).to_string(),
        };
        assert!(replay(&json_edit, Some("ctc_2")).is_none());
    }
}
