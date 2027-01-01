//! Wire-only Codex custom tool. Only the header is syntax; the remainder is data.
use crate::provider::types::ToolCall;
use anyhow::{Result, ensure};
use serde_json::{Value, json};

const HEADER: &str = "*** File: ";

pub(super) fn spec() -> Value {
    json!({
        "type":"custom", "name":"write",
        "description":"Create exactly one NEW UTF-8 file. First line: `*** File: path` followed by LF. Everything after that LF is literal file content, including any final newline. No quoting, fences, commands or extra headers. Use edit for existing files.",
        "format":{"type":"grammar", "syntax":"lark",
            "definition":"start: HEADER NEWLINE BODY?\nHEADER: /\\*\\*\\* File: [^\\r\\n]+/\nNEWLINE: /\\n/\nBODY: /[\\s\\S]+/\n"}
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
    let (path, content) = input
        .strip_prefix(HEADER)
        .and_then(|s| s.split_once('\n'))
        .ok_or_else(|| anyhow::anyhow!("Expected *** File: path followed by LF"))?;
    ensure!(
        !path.is_empty() && path.trim() == path && !path.chars().any(char::is_control),
        "Invalid write path"
    );
    Ok(json!({"path":path,"content":content,"_create_only":true}).to_string())
}

pub(super) fn replay(tc: &ToolCall, id: Option<&str>) -> Option<Value> {
    let args: Value = serde_json::from_str(&tc.arguments).ok()?;
    if tc.name != "edit" || args["_create_only"] != true {
        return None;
    }
    let input = format!(
        "{HEADER}{}\n{}",
        args["path"].as_str()?,
        args["content"].as_str()?
    );
    let mut item = json!({"type":"custom_tool_call","name":"write","call_id":tc.id,"input":input,"status":"completed"});
    if let Some(id) = id.filter(|s| s.starts_with("ctc_") && s.len() <= 64) {
        item["id"] = json!(id);
    }
    Some(item)
}
