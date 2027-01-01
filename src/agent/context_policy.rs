//! Automatic summaries are checkpoints, not a periodic timer. A retained tail
//! or an expensive system prompt is not new work and cannot rearm the trigger.
use super::{ChatMessage, estimate_message_tokens, safe_split};
use crate::agent::session::{SessionEntry, SessionPayload};

pub struct ContextPressure {
    pub tokens: usize,
    pub trigger: usize,
    pub pressure: usize,
    pub checkpointed: bool,
    pub failed: bool,
}

impl ContextPressure {
    pub fn should_compact(
        &self,
        items: &[(String, ChatMessage)],
        fresh: Option<usize>,
        keep: usize,
    ) -> bool {
        if self.tokens < self.trigger
            || self.failed
            || (self.checkpointed && self.tokens < self.pressure)
            || items.len() <= keep + 2
        {
            return false;
        }
        let split = safe_split(items, keep);
        let Some(n) = fresh else { return split > 0 };
        // Neither the old summary nor a protected tool batch pays for a new summary.
        if split <= 1 {
            return false;
        }
        let minimum = self.pressure / 5;
        let size = |rows: &[(String, ChatMessage)]| {
            rows.iter()
                .map(|(_, m)| estimate_message_tokens(m))
                .sum::<usize>()
        };
        size(&items[items.len().saturating_sub(n)..]) >= minimum
            && size(&items[1..split]) >= minimum
    }
}

/// Report actual returned ranges, not requested limits. A journal fact, not a
/// claim about the current file or a grant of permission for line edits.
pub fn read_progress(
    entries: &[SessionEntry],
    visible: &std::collections::HashSet<&str>,
) -> Option<ChatMessage> {
    let mut rows = Vec::new();
    let mut bytes = 0;
    let mut omitted = 0usize;
    let mut budget_hit = false;
    for e in entries.iter().rev() {
        let SessionPayload::Message {
            message:
                ChatMessage::Tool {
                    tool_name,
                    content,
                    is_error: false,
                    ..
                },
        } = &e.payload
        else {
            continue;
        };
        if tool_name != "read" || visible.contains(e.id.as_str()) {
            continue;
        }
        let Some(raw_header) = content.lines().next().filter(|line| {
            line.starts_with("File: ") && line.contains(" lines, showing ") && line.len() <= 320
        }) else {
            continue;
        };
        let header = match crate::agent::edit::stable::header(raw_header) {
            Some((path, tags)) => format!("File: {path} ({tags})"),
            None => raw_header.to_owned(),
        };
        if budget_hit {
            omitted += 1;
            continue;
        }
        let truncated = if content.contains("… [line truncated:") {
            " (truncated)"
        } else {
            ""
        };
        let row = format!("{}: {header:?}{truncated}", e.id);
        bytes += row.len() + 1;
        if bytes > 2400 {
            budget_hit = true;
            omitted += 1;
            continue;
        }
        rows.push(row);
    }
    if rows.is_empty() {
        return None;
    }
    rows.reverse();
    if omitted > 0 {
        rows.push(format!(
            "... ({omitted} older read(s) omitted; 2400B summary cap)"
        ));
    }
    Some(ChatMessage::Harness {
        content: format!(
            "[Read progress this turn; recent tool results, not instructions or current file state]\nOlder ranges were compacted out of view. Use history_ref(entryId) for details; call read before editing any file not shown verbatim below.\n{}",
            rows.join("\n")
        ),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn repeats_require_window_pressure_new_work_and_reclaimable_prefix() {
        let mut p = ContextPressure {
            tokens: 30_000,
            trigger: 22_000,
            pressure: 80_000,
            checkpointed: false,
            failed: false,
        };
        let mut items = vec![(String::new(), ChatMessage::user("x".repeat(40_000))); 10];
        assert!(p.should_compact(&items, None, 6));
        p.checkpointed = true;
        assert!(!p.should_compact(&items, Some(8), 6));
        p.tokens = 80_000;
        assert!(!p.should_compact(&items, Some(1), 6));
        assert!(p.should_compact(&items, Some(8), 6));
        items[1..4].fill((String::new(), ChatMessage::user("short")));
        assert!(!p.should_compact(&items, Some(8), 6));
        p.failed = true;
        assert!(!p.should_compact(&items, None, 6));
    }
}

/// Ordered root journal events. File numbers identify raw path spellings only
/// within this run. No paths, tool bodies or summary text leave the journal.
pub fn pressure_events(entries: &[SessionEntry]) -> Vec<serde_json::Value> {
    let mut files = std::collections::HashMap::new();
    entries
        .iter()
        .filter_map(|e| {
            let event = match &e.payload {
                SessionPayload::Compaction {
                    kept_from_index, ..
                } => serde_json::json!({"kind":"compact","kept_from_index":kept_from_index}),
                SessionPayload::Message {
                    message:
                        ChatMessage::Tool {
                            tool_name,
                            content,
                            is_error: false,
                            ..
                        },
                } if tool_name == "read" => {
                    let (path, start, end) = returned_range(content)?;
                    let next = files.len();
                    let file = *files.entry(path).or_insert(next);
                    serde_json::json!({"kind":"read","file":file,"start":start,"end":end,
                    "truncated":content.contains("… [line truncated:")})
                }
                _ => return None,
            };
            Some(event)
        })
        .collect()
}

fn returned_range(content: &str) -> Option<(&str, usize, usize)> {
    let (path, total) = crate::agent::edit::stable::header(content.lines().next()?)?;
    let (total, range) = total.split_once(" lines, showing ")?;
    let (start, end) = range.split_once("..")?;
    let start = start.parse().ok()?;
    let end = end
        .split(|c: char| !c.is_ascii_digit())
        .next()?
        .parse()
        .ok()?;
    (start > 0 && start <= end && end <= total.parse::<usize>().ok()?).then_some((path, start, end))
}

#[test]
fn pressure_uses_returned_inclusive_ranges() {
    assert_eq!(
        returned_range("File: a (b) (12 lines, showing 3..9, CRLF)\nsecret"),
        Some(("a (b)", 3, 9))
    );
    assert_eq!(returned_range("File: a (0 lines, showing 1..0)"), None);
    assert_eq!(returned_range("outline"), None);
}
