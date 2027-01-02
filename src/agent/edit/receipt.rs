//! Model-only projection. The UI, journal, recovery records and history_ref
//! keep the original bounded edit output and any archive pointer.
use crate::provider::types::{ChatMessage, ToolCall};
use serde_json::Value;

pub(crate) fn project(items: &mut [(String, ChatMessage)]) {
    let mut calls: &[ToolCall] = &[];
    for (id, message) in items {
        match message {
            ChatMessage::Assistant { tool_calls, .. } => calls = tool_calls,
            ChatMessage::Tool {
                tool_name,
                tool_call_id,
                content,
                is_error: false,
                ..
            } if tool_name == "edit" && content.len() >= 256 => {
                if let Some(call) = calls
                    .iter()
                    .find(|c| c.id == *tool_call_id && c.name == "edit")
                    && let Some(short) = receipt(content, &call.arguments, id)
                {
                    *content = short;
                }
            }
            ChatMessage::User { .. } => calls = &[],
            _ => {}
        }
    }
}

fn receipt(content: &str, arguments: &str, id: &str) -> Option<String> {
    if content.starts_with("[edit draft ") && content.contains("\n\nPatch review: ") {
        let (preview, _) = content.split_once("\n\n=== ")?;
        let recall = content
            .lines()
            .last()
            .filter(|l| l.starts_with("[edit output recall:"))
            .unwrap_or("");
        if content.contains("[edit output archive unavailable") {
            return None;
        }
        return Some(format!(
            "{preview}\nDetails: history_ref({{\"entryId\":\"{id}\"}})\n{recall}"
        ));
    }
    // Never parse shell output as diff lines, even if it looks like a hunk.
    let unknown = content.starts_with("Edits applied. Verification unknown (");
    let detail = if unknown || content.starts_with("Edits applied. Verification exit 0 (") {
        crate::gap::evidence::split_verification(content)?.1
    } else if content.starts_with("Applied ") || content.starts_with("=== ") {
        content
    } else {
        return None;
    };
    let prefix = &content[..content.len() - detail.len()];
    let mut args: Value = serde_json::from_str(arguments).ok()?;
    if !args.is_object() {
        return None;
    }
    let diff = if let Some(rest) = detail.strip_prefix(super::generated::TARGETS) {
        let (targets, body) = rest.split_once('\n')?;
        args["files"] = serde_json::from_str(targets).ok()?;
        body
    } else {
        detail
    };
    if let Some((header, _)) = diff.split_once('\n')
        && header.starts_with("Applied batch of ")
        && header.ends_with(" files.")
        && let Some(recall) = diff
            .lines()
            .last()
            .filter(|l| l.starts_with("[edit output recall:") && l.contains("edit-output:"))
        && !diff.lines().any(|l| {
            l.starts_with('[')
                && !l.starts_with("[inline edit output truncated:")
                && !l.starts_with("[edit output recall:")
        })
    {
        return Some(format!(
            "{}{header} Details: history_ref({{\"entryId\":\"{id}\"}})\n{recall}",
            prefix
        ));
    }
    let generated = args["patchFile"].is_string() || detail.starts_with(super::generated::TARGETS);
    let recall = diff
        .lines()
        .last()
        .filter(|l| l.starts_with("[edit output recall:") && l.contains("edit-output:"));
    let applied_count = diff
        .lines()
        .filter(|line| {
            line.starts_with("Applied ")
                || line.starts_with("Wrote ")
                || line.starts_with("Replaced ")
                || line.starts_with("Deleted ")
                || line.starts_with("Moved ")
        })
        .count();
    let is_clean_bracket_line = |line: &str| {
        !line.starts_with('[')
            || line.starts_with("[line shift:")
            || (recall.is_some()
                && (line.starts_with("[inline edit output truncated:")
                    || line.starts_with("[edit output recall:")))
    };
    if let Some(files) = args["files"]
        .as_array()
        .filter(|f| f.len() >= 3 || generated)
        && diff.len() >= 512
        && diff.starts_with("=== ")
        && !diff.contains("no-op skipped")
        && diff.lines().all(is_clean_bracket_line)
        && ((recall.is_none() && applied_count == files.len())
            || (recall.is_some() && generated && applied_count > 0))
        && files
            .iter()
            .all(|f| f["path"].is_string() && (generated || f["edits"].is_array()))
    {
        let mut shifts = String::new();
        let mut path = "";
        for line in diff.lines() {
            if line.starts_with("=== ") {
                path = line;
            }
            if line.starts_with("[line shift:") {
                shifts.push_str(&format!("{path} {line}\n"));
            }
        }
        let suffix = recall.map(|r| format!("\n{r}")).unwrap_or_default();
        return Some(format!(
            "{}{shifts}Applied changes to {} files. Details: history_ref({{\"entryId\":\"{id}\"}}){suffix}",
            prefix,
            files.len()
        ));
    }
    // Compact raw Lark patch (`{"patch": "*** Begin Patch..."}`) receipts whose
    // full diff echoes back changes the model just submitted verbatim.
    if let Some(patch_text) = args["patch"].as_str()
        && diff.len() >= 512
        && !diff.contains("no-op skipped")
        && diff.lines().all(is_clean_bracket_line)
    {
        let suffix = recall.map(|r| format!("\n{r}")).unwrap_or_default();
        if diff.starts_with("=== ") {
            let section_count = diff.lines().filter(|l| l.starts_with("=== ")).count();
            let target_count = crate::agent::edit::patch::extract_paths(patch_text).len();
            if section_count >= 2 && (recall.is_some() || applied_count >= section_count) {
                let count = if recall.is_some() && target_count > section_count {
                    target_count
                } else {
                    section_count
                };
                return Some(format!(
                    "{prefix}Applied patch to {count} files. Details: history_ref({{\"entryId\":\"{id}\"}}){suffix}"
                ));
            }
        } else if !unknown
            && recall.is_none()
            && let Some((first_line, _)) = diff.split_once('\n')
            && first_line.starts_with("Applied patch (")
        {
            return Some(format!(
                "{prefix}{first_line} Details: history_ref({{\"entryId\":\"{id}\"}})"
            ));
        }
    }
    if unknown
        || diff.len() < 256
        || diff.len() > crate::agent::shell::EDIT_PREVIEW_BYTES
        || diff.contains("edit-output:")
        || diff.lines().any(|line| line.starts_with('['))
    {
        return None;
    }
    let files = args["files"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or(std::slice::from_ref(&args));
    let authored: Vec<_> = files
        .iter()
        .flat_map(|file| file["edits"].as_array().into_iter().flatten())
        .filter_map(|op| op["newText"].as_str())
        .map(|text| format!("\n{}\n", text.replace("\r\n", "\n")))
        .collect();
    if authored.is_empty() {
        return None;
    }
    let mut short = String::new();
    let mut lines = diff.lines().peekable();
    while let Some(line) = lines.next() {
        short.push_str(line);
        short.push('\n');
        if !line.starts_with("@@ -") {
            continue;
        }
        // Keep the hunk coordinates, deletions and unchanged neighbors. Only
        // omit a contiguous block of additions reproduced verbatim by one op.
        let count: usize = line.strip_suffix(" @@")?.rsplit_once(',')?.1.parse().ok()?;
        if count == 0 {
            continue;
        }
        while lines.peek().is_some_and(|l| l.starts_with([' ', '-'])) {
            short.push_str(lines.next()?);
            short.push('\n');
        }
        let mut block = String::from("\n");
        let prior = short.len();
        for _ in 0..count {
            let added = lines.next()?;
            short.push_str(added);
            short.push('\n');
            let (number, source) = added.strip_prefix('+')?.split_once(" | ")?;
            number.trim().parse::<usize>().ok()?;
            block.push_str(source);
            block.push('\n');
        }
        if short.len() - prior > 32 && authored.iter().any(|text| text.contains(&block)) {
            short.truncate(prior);
            short.push_str(&format!("+ [{count} lines as submitted]\n"));
        }
    }
    short.push_str(&format!(
        "[Full diff: history_ref({{\"entryId\":\"{id}\"}})]"
    ));
    if short.len() + 128 >= diff.len() {
        return None;
    }
    Some(format!("{}{short}", &content[..content.len() - diff.len()]))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn only_verbatim_additions_are_folded_and_verification_is_opaque() {
        let body = "x".repeat(512);
        let args = json!({"files":[{"path":"a","edits":[{"newText":body}]},
            {"path":"b","edits":[{"oldText":"x","newText":"y"}]}]})
        .to_string();
        let diff = format!(
            "=== a ===\nApplied 1 edit(s) to a:\n@@ -1,1 +1,1 @@\n-   1 | original\n+   1 | {body}\n\n=== b ===\nApplied 1 edit(s) to b:\n@@ -1,1 +1,1 @@\n-   1 | xz\n+   1 | yz\n"
        );
        let output = "测试成功\n@@ -1,1 +1,1 @@\n+   1 | keep this\n";
        let full = crate::gap::evidence::verified_edit_output(false, None, output, &diff);
        let short = receipt(&full, &args, "e_9").unwrap();
        let (actual, detail) = crate::gap::evidence::split_verification(&short).unwrap();
        assert_eq!(actual, output);
        assert!(!detail.contains(&body));
        for item in [
            "original",
            "=== b ===",
            "+   1 | yz",
            "history_ref({\"entryId\":\"e_9\"})",
        ] {
            assert!(detail.contains(item), "{detail}");
        }
        for protected in [
            format!("{diff}\n[note: verify modified edited file(s)]"),
            format!("{diff}\n[Edit #1: matched ignoring trailing whitespace]"),
            format!("{diff}\n[rustfmt adjusted edited lines before verification]"),
            format!("{diff}\n[edit output recall: edit-output:1]"),
            crate::gap::evidence::verified_edit_output(true, None, output, &diff),
            full.replace("exit 0", "unknown"),
            full.replace("exit 0", "check passed, command failed"),
        ] {
            assert!(receipt(&protected, &args, "e_9").is_none());
        }
        assert!(receipt(&full, "{}", "e_9").is_none());
        assert!(receipt(&full, &args.replace('x', "w"), "e_9").is_none());
    }
}

#[cfg(test)]
mod generated_tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn unknown_verification_keeps_exact_output_and_replay_targets() {
        let target = json!([{"path":"a.py"}]);
        let diff = format!(
            "{}{target}\n=== a.py ===\nApplied 1 edit(s) to a.py:\n@@ -1,1 +1,1 @@\n+   1 | {}\n",
            super::super::generated::TARGETS,
            "x".repeat(750)
        );
        let output = "检查\n=== fake ===\n[untrusted shell output]\n";
        let full = crate::gap::evidence::verified_edit_output(false, None, output, &diff)
            .replacen("exit 0", "unknown", 1);
        let short = receipt(&full, r#"{"patchFile":"p.json"}"#, "e_3").unwrap();
        assert!(short.starts_with("Edits applied. Verification unknown ("));
        let (actual, detail) = crate::gap::evidence::split_verification(&short).unwrap();
        assert_eq!(actual, output);
        assert!(detail.contains("history_ref") && !detail.contains("xxxx"));
        let mut args = json!({"patchFile":"deleted.json"});
        crate::agent::edit::recover_targets(&mut args, &full);
        assert_eq!(args["files"], target);
        assert!(receipt(&full.replace("unknown", "failed"), "{}", "e_3").is_none());
        assert!(
            receipt(
                &format!("{full}[note: verify modified edited file(s)]"),
                "{}",
                "e_3"
            )
            .is_none()
        );
    }

    #[test]
    fn truncated_patch_file_compacts_to_short_receipt_with_recall() {
        let targets = json!([
            {"path": "a.py"},
            {"path": "b.py"},
            {"path": "c.py"},
            {"path": "d.py"}
        ]);
        let body = format!(
            "{}{targets}\n=== a.py ===\nApplied 1 edit(s) to a.py:\n@@ -1,1 +1,1 @@\n+   1 | {}\n[inline edit output truncated: 4526 of 12718 bytes omitted (6144..10670)]\n=== d.py ===\nApplied 1 edit(s) to d.py:\n[edit output recall: omitted bytes 6144..10670/12718; history_ref({{\"entryId\":\"edit-output:3:abc\",\"offset\":6144}}) (byte offset or pattern)]",
            super::super::generated::TARGETS,
            "x".repeat(700)
        );
        let short = receipt(&body, r#"{"patchFile":"p.json"}"#, "e_49").unwrap();
        assert!(short.len() < 400, "expected compact receipt, got {short}");
        assert!(short.contains("Applied changes to 4 files."));
        assert!(short.contains(r#"history_ref({"entryId":"e_49"})"#));
        assert!(short.contains("[edit output recall:"));
    }

    #[test]
    fn lark_patch_multi_file_and_large_single_file_receipts_compact_cleanly() {
        let patch = "\
*** Begin Patch
*** Update File: a.py
@@
-old_a
+new_a
*** Update File: b.py
@@
-old_b
+new_b
*** End Patch
";
        let args = json!({ "patch": patch }).to_string();
        let filler = "x".repeat(400);
        let multi_body = format!(
            "=== a.py ===\nApplied patch (lines 1..1, +1 -1).\n-old_a\n+new_a_{filler}\n\n=== b.py ===\nApplied patch (lines 1..1, +1 -1).\n-old_b\n+new_b_{filler}"
        );
        let short = receipt(&multi_body, &args, "e_10").unwrap();
        assert_eq!(
            short,
            "Applied patch to 2 files. Details: history_ref({\"entryId\":\"e_10\"})"
        );
        // Preserves verification output verbatim while folding the diff body.
        let verified = crate::gap::evidence::verified_edit_output(false, None, "ok\n", &multi_body);
        let short_v = receipt(&verified, &args, "e_11").unwrap();
        let (v_out, v_detail) = crate::gap::evidence::split_verification(&short_v).unwrap();
        assert_eq!(v_out, "ok\n");
        assert!(v_detail.contains("Applied patch to 2 files."));
        assert!(!v_detail.contains(&filler));

        // Notes/warnings disable compaction so the model never misses them.
        let with_note = format!("{multi_body}\n[note: undo failed]");
        assert!(receipt(&with_note, &args, "e_12").is_none());

        // Single-file large Lark patch collapses to its header line + history_ref.
        let single_body =
            format!("Applied patch (lines 4..38, +35 -35).\n-old_{filler}\n+new_{filler}");
        let short_single = receipt(&single_body, &args, "e_13").unwrap();
        assert_eq!(
            short_single,
            "Applied patch (lines 4..38, +35 -35). Details: history_ref({\"entryId\":\"e_13\"})"
        );

        // Apply Patch File manifest with TARGETS header compacts using generated branch.
        let targets = json!([{"path": "a.py"}, {"path": "b.py"}]);
        let gen_body = format!(
            "{}{targets}\n{multi_body}",
            super::super::generated::TARGETS
        );
        let gen_args = json!({
            "patch": "*** Begin Patch\n*** Apply Patch File: gen.patch\n*** End Patch\n"
        })
        .to_string();
        let short_gen = receipt(&gen_body, &gen_args, "e_14").unwrap();
        assert!(
            short_gen.contains("Applied changes to 2 files."),
            "{short_gen}"
        );
        assert!(!short_gen.contains(&filler));
    }
}
