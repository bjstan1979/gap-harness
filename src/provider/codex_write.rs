//! Wire-only Codex custom tool. Only the header is syntax; the remainder is data.
use crate::provider::types::ToolCall;
use anyhow::{Result, ensure};
use serde_json::{Value, json};

const IMPORT: &str = "*** Import: ";
const HEADER: &str = "*** File: ";

pub(super) fn spec() -> Value {
    json!({
        "type":"custom", "name":"write",
        "description":"Create one UTF-8 file. Replace only fully read files up to 16 KiB and 120 lines (400 if session-created); use edit for patches. First line: `*** File: path` followed by LF. Everything after that LF is literal file content, including any final newline. Alternatively import a generated UTF-8 file into a new target with exactly two lines: `*** Import: target` then the source path.",
        "format":{"type":"grammar", "syntax":"lark",
            "definition":"start: HEADER NEWLINE BODY? | IMPORT NEWLINE SOURCE NEWLINE?\nIMPORT: /\\*\\*\\* Import: [^\\r\\n]+/\nSOURCE: /[^\\r\\n]+/\nHEADER: /\\*\\*\\* File: [^\\r\\n]+/\nNEWLINE: /\\n/\nBODY: /[\\s\\S]+/\n"}
    })
}

pub(super) fn offered(body: &Value) -> bool {
    body["tools"].as_array().is_some_and(|tools| {
        tools
            .iter()
            .any(|t| t["type"] == "custom" && t["name"] == "write")
    })
}

pub(super) fn arguments(input: &str) -> Result<String> {
    let import = input.starts_with(IMPORT);
    let (path, content) = input
        .strip_prefix(if import { IMPORT } else { HEADER })
        .and_then(|s| s.split_once('\n'))
        .ok_or_else(|| anyhow::anyhow!("Expected *** File: path followed by LF"))?;
    ensure!(
        !path.is_empty() && path.trim() == path && !path.chars().any(char::is_control),
        "Invalid write path"
    );
    if import {
        let source = content.strip_suffix('\n').unwrap_or(content);
        ensure!(
            !source.is_empty() && source.trim() == source && !source.chars().any(char::is_control),
            "Invalid import source"
        );
        return Ok(json!({"path":path,"sourceFile":source}).to_string());
    }
    Ok(json!({"path":path,"content":content}).to_string())
}

pub(super) fn replay(tc: &ToolCall, id: Option<&str>) -> Option<Value> {
    let args: Value = serde_json::from_str(&tc.arguments).ok()?;
    if tc.name != "write" && !(tc.name == "edit" && args["_create_only"] == true) {
        return None;
    }
    let input = if let Some(source) = args["sourceFile"].as_str() {
        format!("{IMPORT}{}\n{source}", args["path"].as_str()?)
    } else {
        format!(
            "{HEADER}{}\n{}",
            args["path"].as_str()?,
            args["content"].as_str()?
        )
    };
    let mut item = json!({"type":"custom_tool_call","name":"write","call_id":tc.id,"input":input,"status":"completed"});
    if let Some(id) = id.filter(|s| s.starts_with("ctc_") && s.len() <= 64) {
        item["id"] = json!(id);
    }
    Some(item)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn raw_arguments_preserve_contents_and_reject_invalid_headers() {
        let args: Value =
            serde_json::from_str(&arguments("*** File: a.txt\nhello\n").unwrap()).unwrap();
        assert_eq!(args, json!({"path":"a.txt", "content":"hello\n"}));
        assert!(arguments("*** File:  a.txt\ncontent").is_err());
        assert!(arguments("a.txt\ncontent").is_err());
    }

    #[test]
    fn replay_supports_new_write_and_legacy_raw_edit() {
        for (name, args) in [
            ("write", json!({"path":"a", "content":"text"})),
            (
                "edit",
                json!({"path":"a", "content":"text", "_create_only":true}),
            ),
        ] {
            let tc = ToolCall {
                id: "call_1".into(),
                name: name.into(),
                arguments: args.to_string(),
            };
            let item = replay(&tc, Some("ctc_1")).unwrap();
            assert_eq!(item["input"], "*** File: a\ntext");
            assert_eq!(item["id"], "ctc_1");
        }
    }
}
