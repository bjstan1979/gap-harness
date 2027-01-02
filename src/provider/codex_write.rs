//! Wire-only Codex custom tool. Only the header is syntax; the remainder is data.
use crate::provider::types::ToolCall;
use anyhow::{Result, ensure};
use serde_json::{Value, json};

const IMPORT: &str = "*** Import: ";
const HEADER: &str = "*** File: ";
const VERIFY: &str = "*** Verify: ";

pub(super) fn spec() -> Value {
    json!({
        "type":"custom", "name":"write",
        "description":"Create one UTF-8 file. Replace only fully read files up to 16 KiB and 120 lines (400 if session-created); use edit for patches. First line: `*** File: path` followed by LF. Optional second line: `*** Verify: cmd` followed by LF runs a post-write shell check (Bash pipefail). Everything after the header LF is literal file content, including any final newline. Alternatively import a generated UTF-8 file into a new target with `*** Import: target`, the source path on line 2, and optional `*** Verify: cmd` on line 3.",
        "format":{"type":"grammar", "syntax":"lark",
            "definition":"start: HEADER NEWLINE (VERIFY NEWLINE)? BODY? | IMPORT NEWLINE SOURCE (NEWLINE VERIFY)? NEWLINE?\nIMPORT: /\\*\\*\\* Import: [^\\r\\n]+/\nSOURCE: /[^\\r\\n]+/\nHEADER: /\\*\\*\\* File: [^\\r\\n]+/\nVERIFY: /\\*\\*\\* Verify: [^\\r\\n]+/\nNEWLINE: /\\n/\nBODY: /[\\s\\S]+/\n"}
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
    let (path, rest) = input
        .strip_prefix(if import { IMPORT } else { HEADER })
        .and_then(|s| s.split_once('\n'))
        .ok_or_else(|| anyhow::anyhow!("Expected *** File: path followed by LF"))?;
    ensure!(
        !path.is_empty() && path.trim() == path && !path.chars().any(char::is_control),
        "Invalid write path"
    );
    if import {
        let rest = rest.strip_suffix('\n').unwrap_or(rest);
        let (source, verify) = if let Some((src, tail)) = rest.split_once('\n') {
            let cmd = tail
                .strip_prefix(VERIFY)
                .ok_or_else(|| anyhow::anyhow!("Invalid import verify header"))?;
            ensure!(
                !cmd.trim().is_empty() && !cmd.contains('\n') && !cmd.contains('\r'),
                "Invalid verify command"
            );
            (src, Some(cmd))
        } else {
            (rest, None)
        };
        ensure!(
            !source.is_empty() && source.trim() == source && !source.chars().any(char::is_control),
            "Invalid import source"
        );
        let mut obj = json!({"path": path, "sourceFile": source});
        if let Some(cmd) = verify {
            obj["verify"] = json!(cmd);
        }
        return Ok(obj.to_string());
    }
    let (verify, content) = if let Some(after_verify) = rest.strip_prefix(VERIFY) {
        let (cmd, body) = after_verify.split_once('\n').unwrap_or((after_verify, ""));
        ensure!(
            !cmd.trim().is_empty() && !cmd.contains('\r'),
            "Invalid verify command"
        );
        (Some(cmd), body)
    } else {
        (None, rest)
    };
    let mut obj = json!({"path": path, "content": content});
    if let Some(cmd) = verify {
        obj["verify"] = json!(cmd);
    }
    Ok(obj.to_string())
}

pub(super) fn replay(tc: &ToolCall, id: Option<&str>) -> Option<Value> {
    let args: Value = serde_json::from_str(&tc.arguments).ok()?;
    if tc.name != "write" && !(tc.name == "edit" && args["_create_only"] == true) {
        return None;
    }
    let verify = args["verify"].as_str();
    let input = if let Some(source) = args["sourceFile"].as_str() {
        match verify {
            Some(cmd) => format!(
                "{IMPORT}{}\n{source}\n{VERIFY}{cmd}",
                args["path"].as_str()?
            ),
            None => format!("{IMPORT}{}\n{source}", args["path"].as_str()?),
        }
    } else {
        match verify {
            Some(cmd) => format!(
                "{HEADER}{}\n{VERIFY}{cmd}\n{}",
                args["path"].as_str()?,
                args["content"].as_str()?
            ),
            None => format!(
                "{HEADER}{}\n{}",
                args["path"].as_str()?,
                args["content"].as_str()?
            ),
        }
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
        let verified: Value = serde_json::from_str(
            &arguments("*** File: run.py\n*** Verify: python3 run.py\nprint(1)\n").unwrap(),
        )
        .unwrap();
        assert_eq!(
            verified,
            json!({"path":"run.py", "content":"print(1)\n", "verify":"python3 run.py"})
        );
        let imported: Value = serde_json::from_str(
            &arguments("*** Import: out.json\n/tmp/gen.json\n*** Verify: test -s out.json\n")
                .unwrap(),
        )
        .unwrap();
        assert_eq!(
            imported,
            json!({"path":"out.json", "sourceFile":"/tmp/gen.json", "verify":"test -s out.json"})
        );
        assert!(arguments("*** File:  a.txt\ncontent").is_err());
        assert!(arguments("a.txt\ncontent").is_err());
    }

    #[test]
    fn replay_supports_new_write_and_legacy_raw_edit() {
        for (name, args, expected) in [
            (
                "write",
                json!({"path":"a", "content":"text"}),
                "*** File: a\ntext",
            ),
            (
                "write",
                json!({"path":"a.py", "content":"x=1\n", "verify":"python3 a.py"}),
                "*** File: a.py\n*** Verify: python3 a.py\nx=1\n",
            ),
            (
                "edit",
                json!({"path":"a", "content":"text", "_create_only":true}),
                "*** File: a\ntext",
            ),
        ] {
            let tc = ToolCall {
                id: "call_1".into(),
                name: name.into(),
                arguments: args.to_string(),
            };
            let item = replay(&tc, Some("ctc_1")).unwrap();
            assert_eq!(item["input"], expected);
            assert_eq!(item["id"], "ctc_1");
        }
    }
}
