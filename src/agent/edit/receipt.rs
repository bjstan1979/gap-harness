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
    // Never parse shell output as diff lines, even if it looks like a hunk.
    let diff = if content.starts_with("Edits applied. Verification exit 0 (") {
        crate::gap::evidence::split_verification(content)?.1
    } else if content.starts_with("Applied ") || content.starts_with("=== ") {
        content
    } else {
        return None;
    };
    if diff.len() < 256
        || diff.len() > crate::agent::shell::EDIT_PREVIEW_BYTES
        || diff.contains("edit-output:")
        || diff.lines().any(|line| line.starts_with('['))
    {
        return None;
    }
    let args: Value = serde_json::from_str(arguments).ok()?;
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
            format!("[dryRun] {diff}"),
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
