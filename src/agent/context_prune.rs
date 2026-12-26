use super::{ChatMessage, EST_TOKENS_PER_IMAGE, estimate_tokens};
use std::collections::HashMap;

pub const PRUNE_PROTECT_TOKENS: usize = 40_000;
pub const PRUNE_MIN_TOOL_TOKENS: usize = 2_000;
/// Replacing a result in the middle of the history invalidates the upstream
/// cache for everything after it, at least `PRUNE_PROTECT_TOKENS`. Waiting until
/// this much can go at once pays that price rarely instead of at every step.
pub const PRUNE_BATCH_TOKENS: usize = 20_000;
const STUB_HEAD_CHARS: usize = 600;
const STUB_TAIL_CHARS: usize = 400;

/// Deterministic, prefix-cache-preserving tool-result pruner.
/// Once a tool result (keyed by entry_id + tool_call_id) is pruned, the exact same
/// stub bytes are emitted on every future turn so upstream prompt caches stay warm.
#[derive(Debug, Default)]
pub struct ContextPruner {
    pruned_stubs: HashMap<String, String>,
}

impl ContextPruner {
    pub fn prepare_messages(&mut self, items: &[(String, ChatMessage)]) -> Vec<ChatMessage> {
        self.prepare(items, PRUNE_BATCH_TOKENS)
    }

    /// Prune whatever can be pruned: room matters more than the cache now.
    pub fn prune_all(&mut self, items: &[(String, ChatMessage)]) -> Vec<ChatMessage> {
        self.prepare(items, 0)
    }

    /// Estimate newly reclaimable tokens outside the protected tail without mutating
    /// `pruned_stubs`, used for hysteresis so hovering near the compaction threshold
    /// does not invalidate the upstream KV cache on every single step.
    pub fn preview_reclaimable_tokens(&self, items: &[(String, ChatMessage)]) -> usize {
        self.plan_prunable(items, false).1
    }

    fn plan_prunable(
        &self,
        items: &[(String, ChatMessage)],
        protect_last_batch: bool,
    ) -> (Vec<bool>, usize, usize) {
        let mut tail_tokens = 0usize;
        let mut protected_flags = vec![false; items.len()];
        let mut protected_images = 0usize;
        const MAX_PROTECTED_IMAGES: usize = 2;

        for i in (0..items.len()).rev() {
            let (toks, img_count) = match &items[i].1 {
                ChatMessage::Harness { content } => (estimate_tokens(content), 0),
                ChatMessage::Tool {
                    content, images, ..
                }
                | ChatMessage::User { content, images } => (
                    estimate_tokens(content) + images.len() * EST_TOKENS_PER_IMAGE,
                    images.len(),
                ),
                ChatMessage::Assistant {
                    content,
                    tool_calls,
                    ..
                } => {
                    let tc_toks: usize = tool_calls
                        .iter()
                        .map(|tc| estimate_tokens(&tc.name) + estimate_tokens(&tc.arguments) + 8)
                        .sum();
                    (estimate_tokens(content) + tc_toks, 0)
                }
            };
            if img_count > 0 && protected_images >= MAX_PROTECTED_IMAGES {
                // Allow older screenshots to be pruned into lightweight stubs even
                // when total text tokens are still below PRUNE_PROTECT_TOKENS.
                continue;
            }
            if tail_tokens < PRUNE_PROTECT_TOKENS {
                protected_flags[i] = true;
                tail_tokens += toks;
                protected_images += img_count;
            } else {
                break;
            }
        }

        // A parallel batch may exceed the protected tail on its own. Let the
        // model see every result once, even if the user steered mid-batch.
        // Under window pressure prune_all can still reclaim this space.
        if protect_last_batch
            && let Some(i) = items
                .iter()
                .rposition(|(_, m)| matches!(m, ChatMessage::Assistant { .. }))
            && let ChatMessage::Assistant { tool_calls, .. } = &items[i].1
            && !tool_calls.is_empty()
        {
            protected_flags[i + 1..].fill(true);
        }

        let size =
            |content: &str, images: usize| estimate_tokens(content) + images * EST_TOKENS_PER_IMAGE;
        // Old failures are pruned like successes: the stub keeps the exit
        // code, both ends of the output and the way back to all of it.
        let new: Vec<bool> = items
            .iter()
            .enumerate()
            .map(|(i, (entry_id, msg))| {
                // Words of the user stay; a picture shown long ago need not.
                if let ChatMessage::User { images, .. } = msg {
                    return !protected_flags[i]
                        && !images.is_empty()
                        && !self.pruned_stubs.contains_key(entry_id);
                }
                matches!(msg, ChatMessage::Tool { tool_call_id, tool_name, content, images, .. }
                    if !protected_flags[i]
                        && !self.pruned_stubs.contains_key(&format!("{entry_id}:{tool_call_id}"))
                        && is_prunable_tool(tool_name, content)
                        && (!images.is_empty() || estimate_tokens(content) >= PRUNE_MIN_TOOL_TOKENS))
            })
            .collect();
        let waiting: usize = items
            .iter()
            .zip(&new)
            .filter(|(_, new)| **new)
            .map(|((_, msg), _)| match msg {
                ChatMessage::Tool {
                    content, images, ..
                } => size(content, images.len()),
                ChatMessage::User { images, .. } => size("", images.len()),
                _ => 0,
            })
            .sum();
        // Proactively reclaim older image payloads when several screenshots have
        // accumulated outside the protected tail, preventing multimodal context bloat.
        let waiting_images: usize = items
            .iter()
            .zip(&new)
            .filter(|(_, is_new)| **is_new)
            .map(|((_, msg), _)| match msg {
                ChatMessage::Tool { images, .. } | ChatMessage::User { images, .. } => images.len(),
                _ => 0,
            })
            .sum();
        (new, waiting, waiting_images)
    }

    pub(super) fn prepare(
        &mut self,
        items: &[(String, ChatMessage)],
        batch: usize,
    ) -> Vec<ChatMessage> {
        let (new, waiting, waiting_images) = self.plan_prunable(items, batch > 0);
        let prune_now = waiting >= batch || waiting_images >= 2;

        let mut out = Vec::with_capacity(items.len());
        for (i, (entry_id, msg)) in items.iter().enumerate() {
            if let ChatMessage::User { content, images } = msg
                && !images.is_empty()
            {
                if prune_now && new[i] {
                    self.pruned_stubs.insert(
                        entry_id.clone(),
                        format!(
                            "{content}\n[{} attached image(s) no longer shown]",
                            images.len()
                        ),
                    );
                }
                if let Some(stub) = self.pruned_stubs.get(entry_id) {
                    out.push(ChatMessage::user(stub.as_str()));
                    continue;
                }
            }
            if let ChatMessage::Tool {
                tool_call_id,
                tool_name,
                content,
                is_error,
                images,
            } = msg
            {
                let key = format!("{entry_id}:{tool_call_id}");
                if let Some(stub) = self.pruned_stubs.get(&key) {
                    out.push(ChatMessage::Tool {
                        tool_call_id: tool_call_id.clone(),
                        tool_name: tool_name.clone(),
                        content: stub.clone(),
                        is_error: *is_error,
                        images: Vec::new(),
                    });
                    continue;
                }

                if prune_now && new[i] {
                    let stub = if !images.is_empty() {
                        format!(
                            "{content}\n[{} image attachment(s) pruned from older history; re-read the file if needed]",
                            images.len()
                        )
                    } else {
                        build_pruning_stub(entry_id, tool_call_id, content)
                    };
                    self.pruned_stubs.insert(key, stub.clone());
                    out.push(ChatMessage::Tool {
                        tool_call_id: tool_call_id.clone(),
                        tool_name: tool_name.clone(),
                        content: stub,
                        is_error: *is_error,
                        images: Vec::new(),
                    });
                    continue;
                }
            }
            out.push(msg.clone());
        }
        out
    }

    pub fn pruned_count(&self) -> usize {
        self.pruned_stubs.len()
    }
}

fn is_prunable_tool(tool_name: &str, content: &str) -> bool {
    // A recovered entry can be recovered again.
    if matches!(
        tool_name,
        "bash" | "bg_task" | "history_ref" | "glob" | "grep" | "subagent"
    ) {
        return true;
    }
    if tool_name != "read" {
        return false;
    }
    // Never prune SKILL.md or instruction files
    let first_line = content.lines().next().unwrap_or("").to_ascii_lowercase();
    !first_line.contains("skill.md") && !first_line.contains("agents.md")
}

fn build_pruning_stub(entry_id: &str, tool_call_id: &str, content: &str) -> String {
    let chars: Vec<char> = content.chars().collect();
    let total = chars.len();
    let head: String = chars.iter().take(STUB_HEAD_CHARS).collect();
    let tail: String = chars
        .iter()
        .skip(total.saturating_sub(STUB_TAIL_CHARS))
        .collect();
    format!(
        "{head}\n\n… [pruned via history_ref: {total} chars total; recover verbatim with history_ref({{\"entryId\": \"{entry_id}\", \"toolCallId\": \"{tool_call_id}\"}})] …\n\n{tail}"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preview_reclaimable_tokens_is_read_only_and_matches_unpruned_tail() {
        let mut pruner = ContextPruner::default();
        let old_tool = ChatMessage::Tool {
            tool_call_id: "c1".into(),
            tool_name: "bash".into(),
            content: "x".repeat(12_000),
            is_error: false,
            images: Vec::new(),
        };
        let recent_tail = ChatMessage::user("y".repeat(PRUNE_PROTECT_TOKENS * 4 + 1000));
        let items = vec![
            ("e1".to_string(), old_tool),
            ("e2".to_string(), recent_tail),
        ];

        let preview = pruner.preview_reclaimable_tokens(&items);
        assert!(preview >= PRUNE_MIN_TOOL_TOKENS);
        assert_eq!(pruner.pruned_count(), 0);

        let _ = pruner.prune_all(&items);
        assert_eq!(pruner.pruned_count(), 1);
        assert_eq!(pruner.preview_reclaimable_tokens(&items), 0);
    }
}
