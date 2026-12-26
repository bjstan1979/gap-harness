use super::{ChatMessage, exceeds_chars, truncate_for_summary};

/// Total budget for enduring constraints carried from summary to summary,
/// newest first. Kept compact so multi-round compactions cannot snowball;
/// full prior summaries remain losslessly accessible via `history_ref`.
pub(super) const MAX_INHERITED_CHARS: usize = 2_500;
const INHERITED_DROP_MARKER: &str =
    "- [older inherited lines dropped; see earlier compaction entries]";

fn update_fence_state(open_fence: &mut Option<(char, usize)>, line: &str) {
    let trimmed = line.trim_start();
    if let Some((ch, len)) = *open_fence {
        let run = trimmed.chars().take_while(|&c| c == ch).count();
        if run >= len && trimmed[run..].trim().is_empty() {
            *open_fence = None;
        }
    } else if trimmed.starts_with("```") || trimmed.starts_with("~~~") {
        let ch = trimmed.chars().next().unwrap();
        let run = trimmed.chars().take_while(|&c| c == ch).count();
        *open_fence = Some((ch, run));
    }
}

/// Checks whether a Markdown summary has an unclosed code fence (borrowed from custom-compaction).
pub fn has_unclosed_fence(md: &str) -> bool {
    let mut open_fence: Option<(char, usize)> = None;
    for line in md.lines() {
        update_fence_state(&mut open_fence, line);
    }
    open_fence.is_some()
}

/// Extracts a level-2 (`## <title>`) markdown section body, respecting fenced code blocks.
pub fn extract_h2_section(md: &str, heading: &str) -> Option<String> {
    let target = format!("## {heading}");
    let mut open_fence: Option<(char, usize)> = None;
    let mut capturing = false;
    let mut body = Vec::new();

    for line in md.lines() {
        update_fence_state(&mut open_fence, line);
        if open_fence.is_none() && line.starts_with("## ") {
            if capturing {
                break;
            }
            if line.trim().eq_ignore_ascii_case(&target) {
                capturing = true;
                continue;
            }
        }
        if capturing {
            body.push(line);
        }
    }
    if capturing {
        let joined = body.join("\n").trim().to_string();
        if !joined.is_empty() {
            return Some(joined);
        }
    }
    None
}

fn normalize_summary_line(line: &str) -> String {
    line.chars()
        .map(|c| {
            if c.is_alphanumeric() || c == '_' || c == '/' || c == '.' || c == '-' {
                c.to_ascii_lowercase()
            } else {
                ' '
            }
        })
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

fn token_set(norm: &str) -> std::collections::HashSet<&str> {
    norm.split_whitespace().filter(|w| w.len() >= 3).collect()
}

fn is_covered_by_existing(norm: &str, existing_norms: &[String]) -> bool {
    if norm.is_empty() {
        return true;
    }
    if existing_norms.iter().any(|e| e == norm) {
        return true;
    }
    let tokens = token_set(norm);
    if tokens.len() < 4 {
        return false;
    }
    for e in existing_norms {
        let e_tokens = token_set(e);
        if e_tokens.is_empty() {
            continue;
        }
        let overlap = tokens.iter().filter(|t| e_tokens.contains(*t)).count();
        if overlap * 100 >= tokens.len() * 65 {
            return true;
        }
    }
    false
}

/// Deterministically carries forward enduring `## Key Decisions` from the
/// previous compaction summary so stable constraints never silently drift,
/// while enforcing a budget and paraphrase deduplication to prevent multi-round
/// compaction snowballing. Volatile sections (`Critical Context`, `Progress`)
/// are not carried forward verbatim so outdated state never contradicts newer
/// summaries; earlier summaries stay accessible via `history_ref`.
pub fn merge_stable_sections(prev_summary: Option<&str>, new_summary: &str) -> String {
    let Some(prev) = prev_summary else {
        return new_summary.trim().to_string();
    };
    let mut carry_blocks = Vec::new();
    let mut total_used = 0usize;
    let mut global_seen: Vec<String> = Vec::new();
    for heading in ["Key Decisions", "Critical Context"] {
        if let Some(sec) = extract_h2_section(new_summary, heading) {
            for line in sec.lines() {
                let norm = normalize_summary_line(line);
                if !norm.is_empty() {
                    global_seen.push(norm);
                }
            }
        }
    }

    for heading in ["Key Decisions"] {
        if total_used >= MAX_INHERITED_CHARS {
            break;
        }
        // Include what the previous summary itself inherited, otherwise a
        // constraint disappears after the second compaction.
        let inherited = format!("Inherited {heading}");
        let newest = extract_h2_section(prev, heading).unwrap_or_default();
        let older = extract_h2_section(prev, &inherited).unwrap_or_default();
        let mut kept = Vec::new();
        for line in newest.lines().chain(older.lines()) {
            let trimmed = line.trim();
            if trimmed.is_empty() || trimmed == INHERITED_DROP_MARKER {
                continue;
            }
            let norm = normalize_summary_line(trimmed);
            if is_covered_by_existing(&norm, &global_seen) {
                continue;
            }
            let cost = line.chars().count() + 1;
            if total_used + cost > MAX_INHERITED_CHARS {
                kept.push(INHERITED_DROP_MARKER);
                total_used = MAX_INHERITED_CHARS;
                break;
            }
            total_used += cost;
            global_seen.push(norm);
            kept.push(line);
        }
        if !kept.is_empty() {
            carry_blocks.push(format!("## {inherited}\n{}", kept.join("\n")));
        }
    }
    if carry_blocks.is_empty() {
        new_summary.trim().to_string()
    } else {
        format!("{}\n\n{}", carry_blocks.join("\n\n"), new_summary.trim())
    }
}

pub fn build_compaction_transcript(items: &[(String, ChatMessage)]) -> (String, Vec<String>) {
    let mut lines = Vec::new();
    let mut history_refs = Vec::new();
    for (entry_id, msg) in items {
        match msg {
            ChatMessage::Harness { content } => {
                lines.push(format!(
                    "[{entry_id} HARNESS]\n{}",
                    truncate_for_summary(content, 16_000)
                ));
            }
            ChatMessage::User { content, images } => {
                // Requirements are what a summary is for.
                let img_note = if images.is_empty() {
                    String::new()
                } else {
                    format!("\n[{} image(s) attached]", images.len())
                };
                lines.push(format!(
                    "[{entry_id} USER]\n{}{img_note}",
                    truncate_for_summary(content, 16_000)
                ));
            }
            ChatMessage::Assistant {
                content,
                tool_calls,
                ..
            } => {
                let mut block = format!(
                    "[{entry_id} ASSISTANT]\n{}",
                    truncate_for_summary(content, 2000)
                );
                // Without arguments the summarizer sees results but not their cause.
                for call in tool_calls {
                    block.push_str(&format!(
                        "\n[call {} {}]",
                        call.name,
                        truncate_for_summary(&call.arguments, 400)
                    ));
                }
                lines.push(block);
            }
            ChatMessage::Tool {
                tool_call_id,
                tool_name,
                content,
                is_error,
                images,
            } => {
                if exceeds_chars(content, 800) && !content.contains("[pruned via history_ref") {
                    history_refs.push(format!(
                        "{{\"entryId\":\"{entry_id}\",\"toolCallId\":\"{tool_call_id}\",\"tool\":\"{tool_name}\"}}"
                    ));
                }
                let tag = if *is_error { "ERROR" } else { "OK" };
                let img_note = if images.is_empty() {
                    String::new()
                } else {
                    let mimes: Vec<&str> =
                        images.iter().map(|img| img.mime_type.as_str()).collect();
                    format!(
                        "\n[{} image(s) attached: {}]",
                        images.len(),
                        mimes.join(", ")
                    )
                };
                lines.push(format!(
                    "[{entry_id} TOOL:{tool_name} {tag}]\n{}{img_note}",
                    truncate_for_summary(content, 1200)
                ));
            }
        }
    }
    (lines.join("\n\n"), history_refs)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extract_h2_section_respects_fence_char_and_length() {
        let md = "\
## Key Decisions
```text
~~~
## Critical Context
still inside backtick fence
```
## Critical Context
- real critical line
";
        let decisions = extract_h2_section(md, "Key Decisions").unwrap();
        assert!(
            decisions.contains("still inside backtick fence"),
            "{decisions}"
        );
        assert!(!has_unclosed_fence(&decisions), "{decisions}");
        let critical = extract_h2_section(md, "Critical Context").unwrap();
        assert_eq!(critical, "- real critical line");
    }
}
