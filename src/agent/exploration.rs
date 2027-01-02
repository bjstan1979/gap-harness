//! Model-only projection of repetitive, successful foreground shell output.
//! Never rewrite the journal, process evidence, archive references, or UI.
use crate::provider::types::ChatMessage;
use regex::Regex;
use std::collections::HashMap;
use std::sync::LazyLock;

const MIN_BYTES: usize = 6000;

pub(super) fn project(items: &mut [(String, ChatMessage)]) {
    let mut calls = &[][..];
    let mut seen = HashMap::new();
    for (id, message) in items {
        match message {
            ChatMessage::User { .. } => {
                calls = &[];
                seen.clear();
            }
            ChatMessage::Assistant { tool_calls, .. } => calls = tool_calls,
            ChatMessage::Tool {
                process: Some(status),
                tool_name,
                tool_call_id,
                content,
                is_error: false,
                ..
            } if tool_name == "bash"
                && content.len() >= MIN_BYTES
                && status.exit_code == Some(0)
                && status.interruption.is_none()
                && status.signal.is_none()
                && status.verification.is_none()
                && status.nonzero_steps.is_empty()
                && status.pipelines.iter().flatten().all(|n| *n == 0) =>
            {
                let Some(call) = calls
                    .iter()
                    .find(|c| c.name == "bash" && c.id == *tool_call_id)
                else {
                    continue;
                };
                let Ok(args) = serde_json::from_str::<serde_json::Value>(&call.arguments) else {
                    continue;
                };
                if args["fullOutput"] == true || protected(content) {
                    continue;
                }
                // Only refer backwards; appending messages must not change an earlier prefix.
                if !content.contains("output is truncated") && !content.contains("output recall:") {
                    let fingerprint = super::edit::sha256_hex(content.as_bytes());
                    if let Some(first) = seen.get(&fingerprint) {
                        *content = format!(
                            "{}[Same {} bytes as {first}. Recall this result: history_ref({{\"entryId\":\"{id}\"}})]",
                            process_header(content),
                            content.len()
                        );
                        continue;
                    }
                    seen.insert(fingerprint, id.as_str());
                }
                if let Some(short) = sample(content, id) {
                    *content = short;
                }
            }
            _ => {}
        }
    }
}

fn process_header(text: &str) -> &str {
    text.split_inclusive('\n')
        .next()
        .filter(|l| l.starts_with("[process "))
        .unwrap_or("")
}

fn protected(text: &str) -> bool {
    text.contains("[stderr]")
        || text.contains("archive unavailable")
        || text.contains("non-UTF-8")
        || text
            .lines()
            .any(|l| l.starts_with("diff --git ") || l.starts_with("@@ ") || l.starts_with("+++ "))
}

// Keep rare lines, labels and diagnostics. Numeric values and identifier-like
// row keys may differ even when two lines have the same structure.
fn sample(text: &str, id: &str) -> Option<String> {
    static FIELDS: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?m)(?:^|/)[a-zA-Z]+(?:_[a-zA-Z]+)+\b|[0-9]+").unwrap());
    static IMPORTANT: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?i)\b(?:err(?:or)?s?|warn(?:ings?)?|fail(?:ed|ures?)?|panic|exception|traceback|fatal|denied|invalid|mismatch|unresolved|conflict|unexpected|skipped|missing|summary|total|unsupported|unknown|outlier|anomal(?:y|ies)|critical|refused|timeout|timed out|no sampled|not found)\b").unwrap()
    });
    let lines: Vec<_> = text.split_inclusive('\n').collect();
    if lines.len() < 40 {
        return None;
    }
    // A single deviating value among identical rows is a useful exception.
    // Keep infrequent variants when one exact row dominates its shape.
    let mut exact = HashMap::new();
    let mut counts = HashMap::new();
    let mut keys = Vec::with_capacity(lines.len());
    for line in &lines {
        let key = FIELDS.replace_all(line, "\0");
        let frequency = exact.entry(*line).or_insert(0usize);
        *frequency += 1;
        let group = counts.entry(key.clone()).or_insert((0usize, 0usize));
        group.0 += 1;
        group.1 = group.1.max(*frequency);
        keys.push(key);
    }
    let mut body = String::new();
    let mut occurrences = HashMap::new();
    let mut omitted = 0;
    let mut gap = 0;
    for (i, (line, key)) in lines.iter().zip(keys).enumerate() {
        let (count, peak) = counts[&key];
        let identical = peak == count;
        let exception = peak * 2 >= count && exact[line] < peak;
        let n = occurrences.entry(key).or_insert(0usize);
        *n += 1;
        if i >= 4
            && i + 4 < lines.len()
            && count >= if identical { 3 } else { 4 }
            && !exception
            && *n > 1
            && (identical || *n < count)
            && !line.trim().is_empty()
            && !line.starts_with(['[', '#'])
            && (identical || !line.trim_end().ends_with(':'))
            && !IMPORTANT.is_match(line)
        {
            gap += 1;
            omitted += 1;
            continue;
        }
        if gap > 0 {
            body.push_str(&format!("[... {gap} rows ...]\n"));
            gap = 0;
        }
        body.push_str(line);
    }
    let header = process_header(text);
    let projected = format!(
        "{header}[Sampled repetitive output. Omitted {omitted}/{} lines. Values may differ. Use history_ref({{\"entryId\":\"{id}\"}}) with optional pattern or offset.]\n{}",
        lines.len(),
        &body[header.len()..]
    );
    (projected.len() * 4 <= text.len() * 3).then_some(projected)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preserves_rare_numeric_variant_in_repeated_rows() {
        let line = "measurement unit count 200\n";
        let text = format!(
            "{}measurement unit count 500\n{}",
            line.repeat(130),
            line.repeat(130)
        );
        let result = sample(&text, "e_1").unwrap();
        assert!(result.contains("count 500"));
    }

    #[test]
    fn keeps_process_header_rare_diagnostics_and_archive_reference() {
        let header = "[process metadata]\n";
        let mut body = header.to_owned();
        for i in 0..200 {
            body.push_str(&format!(
                "item {i} repeated structured output value {}\n",
                i * 3
            ));
            if i == 50 {
                body.push_str("孤立的结果\n");
            }
            if (70..80).contains(&i) {
                body.push_str(&format!("warning {i}\n"));
            }
        }
        body.push_str("[inline output is truncated]\n[stdout output recall: bash-output:2]\n");
        let short = sample(&body, "e_3").unwrap();
        assert!(short.starts_with(header));
        assert!(short.contains("孤立的结果") && short.contains("warning 77"));
        assert!(short.contains("bash-output:2") && short.contains("e_3"));
        assert!(short.len() < body.len() / 3);
        for marker in [
            "[stderr]\n",
            "diff --git a/a b/a\n",
            "@@ -1 +1 @@\n",
            "archive unavailable",
        ] {
            assert!(protected(&format!("{marker}{body}")));
        }
    }
}
