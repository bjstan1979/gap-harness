//! A draft lives in the existing journal. Only preflight failures and previews
//! can be retried. Never infer replayability from an arbitrary tool error.
use super::session::{SessionEntry, SessionPayload};
use crate::provider::types::ChatMessage;
use anyhow::{Result, bail, ensure};
use serde_json::Value;

pub(super) const INVALID: &str = "Invalid edit retry: ";
const PREFIX: &str = "[edit draft ";

pub(super) fn preview(id: &str, diff: &str) -> String {
    format!(
        "{PREFIX}{id}] Preview only. Apply without resending code: edit(retry={id:?}, dryRun=false).\n{diff}"
    )
}

// Historical drafts may contain whole-file operations. Resolve those only for
// journal reconstruction; exec_edit rejects content on all live calls.
fn is_content_entry(entry: &Value) -> bool {
    !entry["content"].is_null() && entry["edits"].as_array().is_none_or(Vec::is_empty)
}

pub(super) fn hint(id: &str, args: &Value, file: usize, error: &str) -> String {
    let preview = args["dryRun"]
        .as_bool()
        .or_else(|| args["dry_run"].as_bool())
        == Some(true);
    let mode = if preview {
        " Retry stays in preview unless dryRun:false."
    } else if args["verify"].is_string() {
        " Retry retains verify unless overridden."
    } else {
        ""
    };
    if error == "All edits are no-ops; nothing written."
        || error.ends_with(": All edits are no-ops; nothing written.")
    {
        return format!(
            "{PREFIX}{id}] Nothing written. All edits are no-ops. No retry needed for these changes."
        );
    }
    if error.contains("\n[also file ") || error.contains("\n[op ") {
        return format!(
            "{PREFIX}{id}] Nothing written.{mode} Review all listed problems. Read any missing ranges, then send one edit(retry={id:?}, fixes=[{{file:...,op:...,...changed fields}},...]) covering all corrections (1-based), or send a fresh edit.\n{error}"
        );
    }
    let entry = args["files"].get(file - 1).unwrap_or(args);
    if error.contains("Missing lines supplied from ") {
        return format!(
            "{PREFIX}{id}] Nothing written.{mode} Review the lines below. If correct, send edit(retry={id:?}) alone. Redundant contained line deletions are skipped.\n{error}"
        );
    }
    if error.contains("File changed since read") {
        return format!(
            "{PREFIX}{id}] Nothing written.{mode} Re-read the changed target with read (do not use bash), then send edit(retry={id:?}) alone to revalidate. Send a fresh edit if changes are needed.\n{error}"
        );
    }
    if error.contains("Stale or missing read view") || error.contains("Unread or truncated") {
        return format!(
            "{PREFIX}{id}] Nothing written.{mode} Read missing lines with read, then send edit(retry={id:?}) alone to revalidate. Send a fresh edit if changes are needed.\n{error}"
        );
    }
    // Strip the known path before looking for planner metadata. File names
    // and quoted source in diagnostics must not select an operation.
    let detail = error
        .strip_prefix(&format!("file {file}: "))
        .unwrap_or(error);
    let detail = entry["path"]
        .as_str()
        .and_then(|p| detail.strip_prefix(&format!("{p}: ")))
        .unwrap_or(detail);
    let op = detail
        .strip_prefix("Edit #")
        .and_then(|s| s.split_once(':'))
        .and_then(|(n, _)| n.parse::<usize>().ok())
        .or_else(|| (entry["edits"].as_array()?.len() == 1).then_some(1));
    let Some(index) = op.filter(|&n| n > 0 && entry["edits"].get(n - 1).is_some()) else {
        return format!("{PREFIX}{id}] Nothing written.{mode} Send a fresh edit.\n{error}");
    };
    let header = format!("{PREFIX}{id}] Nothing written. Target {file}:{index}.{mode}");
    if let Some((_, tail)) = error.split_once("unknown field `")
        && let Some((key, _)) = tail.split_once('`')
        && entry["edits"][index - 1].get(key).is_some()
    {
        return format!(
            "{header} Use edit({{\"retry\":{id:?},\"removeField\":{key:?}}}) with any replacement fields, or send a fresh edit.\n{error}"
        );
    }
    let fields = if detail.contains("Ambiguous oldText") {
        "nearLine=<line>"
    } else if detail.contains("oldText not found") {
        "oldText=\"...\""
    } else {
        "...changed fields"
    };
    format!("{header} Use edit(retry={id:?}, {fields}) or send a fresh edit.\n{error}")
}

// Expand each shortcut against its own journal receipt, including earlier
// retries in a chain. Never search the error body for a target.
fn expand_shortcut(request: &mut Value, id: &str, receipt: &str) -> Result<()> {
    let Some(fields) = request.as_object_mut() else {
        bail!("Expected retry object")
    };
    let mut fix = serde_json::Map::new();
    for key in [
        "oldText",
        "newText",
        "startLine",
        "endLine",
        "beforeLine",
        "afterLine",
        "nearLine",
        "replaceAll",
        "removeField",
    ] {
        if let Some(value) = fields.remove(key) {
            fix.insert(key.into(), value);
        }
    }
    if fix.is_empty() {
        return Ok(());
    }
    ensure!(
        !fields.contains_key("fixes"),
        "Use direct corrections or fixes, not both"
    );
    let (file, op) = receipt
        .strip_prefix(&format!("{PREFIX}{id}] Nothing written. Target "))
        .and_then(|s| s.split_once('.'))
        .and_then(|(s, _)| s.split_once(':'))
        .ok_or_else(|| {
            anyhow::anyhow!("No unique failed operation. Send a fresh edit or indexed fixes.")
        })?;
    fix.insert("file".into(), file.parse::<usize>()?.into());
    fix.insert("op".into(), op.parse::<usize>()?.into());
    fields.insert("fixes".into(), Value::Array(vec![Value::Object(fix)]));
    Ok(())
}

// Recover the most recent draft, including any prior corrections, without
// copying large generated files back into subsequent model requests.
pub(crate) fn resolve(entries: &[SessionEntry], request: &Value) -> Result<Value> {
    if let Some(draft) = patch_preview(entries, request) {
        return draft;
    }
    resolve_latest(entries, request)
}

// A generated preview is bound to both manifest bytes and every target base.
// Unlike a failed text edit it can survive sibling previews and a report write.
// Resolve from the original receipt, never from the current manifest on disk.
pub(super) fn patch_preview(entries: &[SessionEntry], request: &Value) -> Option<Result<Value>> {
    let id = request["retry"].as_str().filter(|s| !s.is_empty())?;
    if request["dryRun"] != false && request["dry_run"] != false {
        return None;
    }
    for (index, entry) in entries.iter().enumerate().rev() {
        let message = match &entry.payload {
            SessionPayload::Message { message } => message,
            SessionPayload::Compaction { .. } | SessionPayload::Run { .. } => break,
            _ => continue,
        };
        match message {
            ChatMessage::User { content, .. } if !super::runner::is_async_notice(content) => break,
            ChatMessage::Tool {
                tool_call_id,
                tool_name,
                content,
                is_error,
                ..
            } if tool_name == "edit" => {
                if content.starts_with(INVALID) {
                    continue;
                }
                let args =
                    super::session::receipt_args(&entries[..index], tool_name, tool_call_id)?;
                if tool_call_id == id {
                    if *is_error
                        || !args["patchFile"].is_string()
                        || !content.starts_with(&format!("{PREFIX}{id}] Preview only."))
                    {
                        return None;
                    }
                    return Some(resolve_latest(&entries[..=index], request));
                }
                if args["retry"] == id {
                    return Some(Err(anyhow::anyhow!(
                        "Patch preview already used. Preview again."
                    )));
                }
                if args["patchFile"].is_null() && args["retry"].is_null() {
                    break;
                }
            }
            ChatMessage::Tool { tool_name, .. }
                if tool_name != "write" && !super::tool::is_harmless(tool_name) =>
            {
                break;
            }
            _ => {}
        }
    }
    None
}

fn resolve_latest(entries: &[SessionEntry], request: &Value) -> Result<Value> {
    let mut pending = vec![request.clone()];
    let mut expected = None;
    let mut preview_base = None;
    for (index, entry) in entries.iter().enumerate().rev() {
        if matches!(entry.payload, SessionPayload::Compaction { .. }) {
            break;
        }
        let SessionPayload::Message { message } = &entry.payload else {
            continue;
        };
        match message {
            ChatMessage::User { content, .. } if super::runner::is_async_notice(content) => {
                continue;
            }
            ChatMessage::User { .. } => break,
            // Earlier siblings precede the draft, so cannot invalidate it.
            ChatMessage::Tool { .. } if expected.is_some() => continue,
            ChatMessage::Tool {
                tool_name,
                tool_call_id,
                content,
                ..
            } if tool_name == "edit" => {
                if content.starts_with(INVALID) {
                    // Rejected before scheduling. The previous draft is still live.
                    continue;
                }
                let retry = pending.last().unwrap()["retry"]
                    .as_str()
                    .unwrap_or_default();
                ensure!(
                    expected.is_none()
                        && !retry.is_empty()
                        && retry == tool_call_id
                        && content.starts_with(&format!("{PREFIX}{retry}]")),
                    "No matching current edit draft. Only an uncommitted edit can be retried."
                );
                // A later read refreshes the file view, but must never authorize
                // applying a preview's old line numbers to different bytes.
                if content.starts_with(&format!("{PREFIX}{retry}] Preview only.")) {
                    let base = content
                        .lines()
                        .nth(1)
                        .and_then(|line| line.strip_prefix("Preview base: "))
                        .filter(|s| s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit()))
                        .ok_or_else(|| {
                            anyhow::anyhow!("Preview has no valid base. Send a fresh edit.")
                        })?;
                    preview_base = Some(base);
                }
                expand_shortcut(pending.last_mut().unwrap(), tool_call_id, content)?;
                expected = Some(tool_call_id);
            }
            // A wait receipt can interleave with a draft. Match its actual
            // originating call, never infer the action from tool output.
            ChatMessage::Tool {
                tool_name,
                tool_call_id,
                ..
            } if tool_name == "subagent" => {
                let args = super::session::receipt_args(&entries[..index], tool_name, tool_call_id);
                if !args.is_some_and(|a| a["action"] == "wait" || a["action"] == "status") {
                    break;
                }
            }
            ChatMessage::Tool { tool_name, .. } if !super::tool::is_harmless(tool_name) => {
                break;
            }
            ChatMessage::Assistant { tool_calls, .. } if expected.is_some() => {
                let id = expected.take().unwrap();
                let Some(call) = tool_calls.iter().find(|c| c.name == "edit" && c.id == *id) else {
                    break;
                };
                let mut args: Value = serde_json::from_str(&call.arguments)?;
                if !args["retry"].is_null() {
                    ensure!(
                        pending.len() < 16,
                        "Too many edit corrections. Send a fresh edit."
                    );
                    pending.push(args);
                    continue;
                }
                for patch in pending.into_iter().rev() {
                    correct(&mut args, patch)?;
                }
                if let Some(base) = preview_base {
                    args["_preview_base"] = Value::from(base);
                }
                return Ok(args);
            }
            _ => {}
        }
    }
    bail!("No matching edit draft in this request.")
}

fn correct(args: &mut Value, request: Value) -> Result<()> {
    let fields = request
        .as_object()
        .ok_or_else(|| anyhow::anyhow!("Expected retry object"))?;
    for key in fields.keys() {
        match key.as_str() {
            "retry" | "fixes" | "dryRun" | "dry_run" | "verify" | "verify_timeout_sec" => {}
            "path" => {
                // A redundant path may confirm the original target, never select one.
                ensure!(
                    args.get("files").is_none()
                        && request["path"].is_string()
                        && args["path"] == request["path"],
                    "Top-level path does not match a single-file draft. Remove path to keep the draft targets, or send a fresh edit to change them."
                );
            }
            _ => bail!(
                "Unexpected top-level field {key:?}. Remove it. Use retry with changed fields or send a fresh edit"
            ),
        }
    }
    let fixes = match request.get("fixes") {
        Some(Value::Array(values)) => values.as_slice(),
        None => &[],
        _ => bail!("fixes must be an array"),
    };
    for (fix_index, fix) in fixes.iter().enumerate() {
        let index = |key: &str| {
            fix[key]
                .as_u64()
                .and_then(|n| usize::try_from(n).ok())
                .and_then(|n| n.checked_sub(1))
                .ok_or_else(|| anyhow::anyhow!("Expected 1-based {key}"))
        };
        let file = index("file")?;
        let op = index("op")?;
        let entry = if args["files"].is_array() {
            args["files"]
                .get_mut(file)
                .ok_or_else(|| anyhow::anyhow!("Unknown draft file {}", file + 1))?
        } else {
            ensure!(file == 0, "Single-file edits use file:1");
            &mut *args
        };
        if is_content_entry(entry) {
            ensure!(
                op == 0 && fix["newText"].is_string(),
                "Content corrections require op:1 and newText"
            );
            if fix.as_object().is_some_and(|m| m.len() == 3) {
                entry["content"] = fix["newText"].clone();
                continue;
            }
            // A locator switches just this item to the ordinary patch path.
            // Require an explicit replacement, never splice the whole draft into a span.
            ensure!(
                ["oldText", "startLine", "beforeLine", "afterLine"]
                    .iter()
                    .any(|k| !fix[*k].is_null()),
                "Expected a locator to switch from content to edits"
            );
            entry.as_object_mut().unwrap().remove("content");
            entry["edits"] = serde_json::json!([]);
        }
        let ops = entry["edits"]
            .as_array_mut()
            .ok_or_else(|| anyhow::anyhow!("Draft file has no edits"))?;
        ensure!(op <= ops.len(), "Next available op is {}", ops.len() + 1);
        if op == ops.len() {
            ops.push(serde_json::json!({}));
        }
        // Clearing both locators on a redundant deletion explicitly drops
        // that operation. Only do so on the last correction, preserving the
        // operation numbers used by the rest of this request.
        if fix_index + 1 == fixes.len()
            && fix["removeField"] == "endLine"
            && fix.get("startLine") == Some(&Value::Null)
            && fix.as_object().is_some_and(|m| m.len() == 4)
            && ops[op]["newText"] == ""
            && let (Some(lo), Some(hi)) =
                (ops[op]["startLine"].as_u64(), ops[op]["endLine"].as_u64())
            && lo > 0
            && lo <= hi
            && ops.iter().any(|other| {
                matches!((other["startLine"].as_u64(), other["endLine"].as_u64()),
                (Some(a),Some(b)) if a<=lo && hi<=b && (a<lo || hi<b))
            })
        {
            ops.remove(op);
            continue;
        }
        let target = ops[op]
            .as_object_mut()
            .ok_or_else(|| anyhow::anyhow!("Invalid original operation"))?;
        let fields = fix.as_object().unwrap();
        ensure!(fields.len() > 2, "Specify changed edit fields");
        if let Some(value) = fields.get("removeField") {
            let field = value
                .as_str()
                .ok_or_else(|| anyhow::anyhow!("Expected field name"))?;
            ensure!(
                (!fields.contains_key(field) || matches!(field, "file" | "op" | "removeField"))
                    && target.remove(field).is_some(),
                "Expected an existing, unchanged field to remove"
            );
        }
        for (key, v) in fields {
            // Journaled EditOps may use snake_case. A correction must
            // replace (or clear) the original field, never duplicate it.
            let alias = match key.as_str() {
                "file" | "op" | "removeField" => continue,
                "oldText" => "old_text",
                "newText" => "new_text",
                "nearLine" => "near_line",
                "replaceAll" => "replace_all",
                "startLine" => "start_line",
                "endLine" => "end_line",
                "beforeLine" => "before_line",
                "afterLine" => "after_line",
                _ if v.is_null() && target.remove(key).is_some() => continue,
                _ => bail!("Unknown correction field {key}"),
            };
            target.remove(alias);
            if v.is_null() {
                target.remove(key);
            } else {
                target.insert(key.clone(), v.clone());
            }
        }
    }
    ensure!(
        !fields.contains_key("dryRun") || !fields.contains_key("dry_run"),
        "Specify only one of dryRun or dry_run"
    );
    if let Some(dry) = request.get("dryRun").or_else(|| request.get("dry_run")) {
        ensure!(dry.is_boolean(), "dryRun must be boolean");
        args.as_object_mut().unwrap().remove("dry_run");
        args["dryRun"] = dry.clone();
    }
    for key in ["verify", "verify_timeout_sec"] {
        if let Some(v) = request.get(key) {
            args[key] = v.clone();
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn retry_can_confirm_but_never_change_a_draft_path() {
        let mut draft = json!({"path":"a","edits":[{"oldText":"d","newText":"cd"}]});
        correct(
            &mut draft,
            json!({"retry":"id","path":"a","fixes":[{"file":1,"op":1,"oldText":"c"}]}),
        )
        .unwrap();
        assert_eq!(
            draft,
            json!({"path":"a","edits":[{"oldText":"c","newText":"cd"}]})
        );
        for path in [json!("b"), json!(null)] {
            assert!(
                correct(&mut draft, json!({"path":path}))
                    .unwrap_err()
                    .to_string()
                    .contains("Remove path")
            );
        }
        assert!(correct(&mut json!({"files":[draft]}), json!({"path":"a"})).is_err());
        assert!(
            correct(&mut draft, json!({"edits":[]}))
                .unwrap_err()
                .to_string()
                .contains("edits")
        );
    }

    #[test]
    fn correction_updates_original_aliases_instead_of_duplicating_them() {
        let mut args = json!({"files":[{"path":"a","edits":[{"old_text":"x","new_text":"keep","near_line":3,"replace_all":false}]}]});
        correct(
            &mut args,
            json!({"fixes":[{"file":1,"op":1,"oldText":"y","nearLine":null,"replaceAll":true}]}),
        )
        .unwrap();
        assert_eq!(
            args["files"][0]["edits"][0],
            json!({"oldText":"y","new_text":"keep","replaceAll":true})
        );
    }

    #[test]
    fn correction_can_clear_a_stray_key_without_overwriting_valid_text() {
        let draft = json!({"path":"x", "edits":[{"oldText":"a",".newText":"","newText":"b"}],"verify":"true"});
        let mut args = draft.clone();
        let patch = json!({"fixes":[{"file":1,"op":1,".newText":null}]});
        correct(&mut args, patch.clone()).unwrap();
        assert_eq!(
            args,
            json!({"path":"x","edits":[{"oldText":"a","newText":"b"}],"verify":"true"})
        );
        assert!(correct(&mut args, patch).is_err());
        assert!(
            correct(
                &mut draft.clone(),
                json!({"fixes":[{"file":1,"op":1,".newText":"c"}]})
            )
            .is_err()
        );
    }

    #[test]
    fn resolve_skips_async_notices_but_stops_at_real_user_or_rollback() {
        use crate::provider::types::ToolCall;
        let entry = |id: &str, message: ChatMessage| SessionEntry {
            id: id.into(),
            timestamp: String::new(),
            payload: SessionPayload::Message { message },
        };
        let draft_args = json!({
            "path": "tests/session.rs",
            "edits": [{"afterLine": 364, "newText": "added"}]
        });
        let base_entries = vec![
            entry(
                "e1",
                ChatMessage::User {
                    content: "fix tests".into(),
                    images: Vec::new(),
                },
            ),
            entry(
                "e2",
                ChatMessage::Assistant {
                    content: String::new(),
                    thinking: String::new(),
                    tool_calls: vec![ToolCall {
                        id: "call_draft".into(),
                        name: "edit".into(),
                        arguments: draft_args.to_string(),
                    }],
                    anthropic: None,
                    responses: None,
                },
            ),
            entry(
                "e3",
                ChatMessage::Tool {
                    tool_call_id: "call_draft".into(),
                    tool_name: "edit".into(),
                    content: hint(
                        "call_draft",
                        &draft_args,
                        1,
                        "Unread or truncated line around afterLine 364",
                    ),
                    is_error: true,
                    process: None,
                    images: Vec::new(),
                },
            ),
            entry(
                "e4",
                ChatMessage::Tool {
                    tool_call_id: "call_read".into(),
                    tool_name: "read".into(),
                    content: "364 | }".into(),
                    is_error: false,
                    process: None,
                    images: Vec::new(),
                },
            ),
        ];

        let patched = resolve(
            &base_entries,
            &json!({
                "retry":"call_draft", "path":"tests/session.rs",
                "fixes":[{"file":1,"op":1,"newText":"corrected"}]
            }),
        )
        .unwrap();
        assert_eq!(patched["edits"][0]["newText"], "corrected");
        assert_eq!(patched["path"], draft_args["path"]);

        for notice in [
            "[Background task update] Session events, not a new user request.\njob completed",
            "[Alarm ringing] check status",
            "[Channel wakeup] worker finished",
        ] {
            let mut entries = base_entries.clone();
            entries.push(entry(
                "e5",
                ChatMessage::User {
                    content: notice.into(),
                    images: Vec::new(),
                },
            ));
            let resolved = resolve(&entries, &json!({"retry": "call_draft"})).unwrap();
            assert_eq!(resolved, draft_args, "failed for notice: {notice}");
        }

        for (action, allowed) in [
            ("wait", true),
            ("status", true),
            ("start", false),
            ("cancel", false),
        ] {
            let mut entries = base_entries.clone();
            entries.push(entry(
                "e5",
                ChatMessage::Assistant {
                    content: String::new(),
                    thinking: String::new(),
                    anthropic: None,
                    responses: None,
                    tool_calls: vec![ToolCall {
                        id: "worker".into(),
                        name: "subagent".into(),
                        arguments: json!({"action":action}).to_string(),
                    }],
                },
            ));
            entries.push(entry(
                "e6",
                ChatMessage::Tool {
                    tool_name: "subagent".into(),
                    tool_call_id: "worker".into(),
                    content: "collected".into(),
                    process: None,
                    images: Vec::new(),
                    is_error: false,
                },
            ));
            assert_eq!(
                resolve(&entries, &json!({"retry":"call_draft"})).is_ok(),
                allowed
            );
        }

        for boundary in [
            "start a different task",
            "[user shell] $ cargo fmt",
            "[checkpoint rollback completed] rolled back",
        ] {
            let mut entries = base_entries.clone();
            entries.push(entry(
                "e5",
                ChatMessage::User {
                    content: boundary.into(),
                    images: Vec::new(),
                },
            ));
            assert!(
                resolve(&entries, &json!({"retry": "call_draft"})).is_err(),
                "should break at: {boundary}"
            );
        }
    }

    #[test]
    fn stale_edits_file_changed_hint_guides_reread_and_bare_retry() {
        let args = json!({
            "path": "tests/test_regression.py",
            "edits": [{"oldText": "def foo():", "newText": "def bar():"}],
        });
        let msg = hint(
            "call_stale",
            &args,
            1,
            "file 1: Edit #1: File changed since read. Re-read the target and confirm its context before retrying oldText.",
        );
        assert!(
            msg.contains("read") && msg.contains("do not use bash"),
            "{msg}"
        );
        assert!(msg.contains("edit(retry=\"call_stale\") alone"), "{msg}");
        assert!(!msg.contains("fixes=[{file:1"), "{msg}");
    }

    #[test]
    fn hint_extracts_op_index_from_overlapping_edits_error() {
        let args = json!({"files": [{"path": "a.gd", "edits": vec![json!({}); 12]}]});
        let msg = hint(
            "call_1",
            &args,
            1,
            "file 1: a.gd: Edit #12: Overlapping edits with Edit #11 at lines 216..229 and 229..235",
        );
        assert!(msg.contains("Target 1:12."), "{msg}");
    }
}
