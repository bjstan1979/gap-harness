use super::{ChatMessage, exceeds_chars, safe_split, truncate_for_summary};
use crate::agent::shell::truncate_middle;

#[derive(Clone, Copy)]
struct RecoveryBudget {
    keep_recent: usize,
    max_prior_users: usize,
    prior_user_chars: usize,
    recent_user_chars: usize,
    assistant_content_chars: usize,
    tool_arg_chars: usize,
    tool_result_trigger_chars: usize,
    tool_result_keep_chars: usize,
}

fn recovery_budget(level: u8) -> RecoveryBudget {
    match level {
        0 | 1 => RecoveryBudget {
            keep_recent: 4,
            max_prior_users: 3,
            prior_user_chars: 4_000,
            recent_user_chars: 8_000,
            assistant_content_chars: 4_000,
            tool_arg_chars: 2_000,
            tool_result_trigger_chars: 2_400,
            tool_result_keep_chars: 1_000,
        },
        2 => RecoveryBudget {
            keep_recent: 2,
            max_prior_users: 1,
            prior_user_chars: 2_000,
            recent_user_chars: 3_000,
            assistant_content_chars: 1_500,
            tool_arg_chars: 600,
            tool_result_trigger_chars: 800,
            tool_result_keep_chars: 400,
        },
        _ => RecoveryBudget {
            keep_recent: 1,
            max_prior_users: 0,
            prior_user_chars: 0,
            recent_user_chars: 1_200,
            assistant_content_chars: 600,
            tool_arg_chars: 200,
            tool_result_trigger_chars: 300,
            tool_result_keep_chars: 160,
        },
    }
}

pub fn recovery_user_char_limit(level: u8) -> usize {
    recovery_budget(level).recent_user_chars
}

/// Progressive context reduction (`level` 1..=MAX_REDUCTION_LEVEL) that bounds
/// prior user messages, recent user/assistant bodies, tool call arguments (kept
/// valid JSON), and tool outputs so repeated context-window rejections can keep
/// degrading instead of failing after a single attempt.
pub fn recovery_context_at_level(
    items: &[(String, ChatMessage)],
    level: u8,
    in_run: impl Fn(&str) -> bool,
) -> Vec<ChatMessage> {
    let budget = recovery_budget(level);
    let cut = safe_split(items, budget.keep_recent);
    let mut out = Vec::new();
    if cut > 0 {
        // Preserve compacted summary and recent real user constraints without
        // letting runtime notices (alarms/jobs/user-shell) evict them.
        let mut users: Vec<String> = Vec::new();
        if budget.prior_user_chars > 0
            && let Some((_, ChatMessage::User { content, .. })) = items[..cut].first()
            && content.starts_with("[Compacted Session Summary]\n")
        {
            users.push(truncate_middle(content, budget.prior_user_chars));
        }
        if budget.max_prior_users > 0 && budget.prior_user_chars > 0 {
            let mut recent_requests: Vec<String> = items[..cut]
                .iter()
                .rev()
                .filter_map(|(id, m)| match m {
                    ChatMessage::User { content, images }
                        if (images.is_empty() || !in_run(id))
                            && !content.starts_with("[Compacted Session Summary]\n")
                            && matches!(
                                crate::agent::runner::classify_user_message(content),
                                crate::agent::runner::UserMessage::Request(_)
                            ) =>
                    {
                        Some(truncate_middle(content, budget.prior_user_chars))
                    }
                    _ => None,
                })
                .take(budget.max_prior_users)
                .collect();
            recent_requests.reverse();
            users.extend(recent_requests);
        }
        let refs: Vec<_> = items[..cut]
            .iter()
            .rev()
            .filter_map(|(id, m)| {
                if let ChatMessage::Tool { tool_call_id, .. } = m {
                    Some(serde_json::json!({"entryId": id,"toolCallId":tool_call_id}))
                } else {
                    None
                }
            })
            .take(8)
            .collect();
        let header = format!(
            "[Context recovery (level {level}): earlier history omitted. Verify before repeating actions. Recent history_ref keys: {}]",
            serde_json::Value::Array(refs)
        );
        let content = if users.is_empty() {
            header
        } else {
            format!("{header}\n{}", users.join("\n"))
        };
        out.push(ChatMessage::user(content));
        // A long tool sequence can push the active request before the cut.
        // Keep its attachments paired with their text, never prior turns' images.
        for (id, message) in &items[..cut] {
            if let ChatMessage::User { content, images } = message
                && !images.is_empty()
                && in_run(id)
            {
                out.push(ChatMessage::User {
                    content: truncate_middle(content, budget.recent_user_chars),
                    images: images.clone(),
                });
            }
        }
    }
    for (id, msg) in &items[cut..] {
        let mut msg = msg.clone();
        match &mut msg {
            ChatMessage::User { content, .. } | ChatMessage::Harness { content } => {
                if exceeds_chars(content, budget.recent_user_chars) {
                    *content = truncate_middle(content, budget.recent_user_chars);
                }
            }
            ChatMessage::Assistant {
                content,
                thinking,
                tool_calls,
                responses,
                anthropic,
            } => {
                thinking.clear();
                *responses = None;
                *anthropic = None;
                if exceeds_chars(content, budget.assistant_content_chars) {
                    *content = truncate_for_summary(content, budget.assistant_content_chars);
                }
                for tc in tool_calls {
                    if exceeds_chars(&tc.arguments, budget.tool_arg_chars) {
                        tc.arguments = serde_json::json!({
                            "_truncated": true,
                            "entryId": id,
                            "toolCallId": tc.id,
                            "preview": truncate_for_summary(&tc.arguments, budget.tool_arg_chars),
                        })
                        .to_string();
                    }
                }
            }
            ChatMessage::Tool {
                content,
                images,
                tool_call_id,
                ..
            } => {
                if exceeds_chars(content, budget.tool_result_trigger_chars) || !images.is_empty() {
                    let img_suffix = if images.is_empty() {
                        ""
                    } else {
                        ", images omitted"
                    };
                    *content = format!(
                        "{}\n[Context reduced; history_ref entryId={id} toolCallId={tool_call_id}{img_suffix}]",
                        truncate_for_summary(content, budget.tool_result_keep_chars)
                    );
                    images.clear();
                }
            }
        }
        out.push(msg);
    }
    out
}

pub fn is_context_error(error: &str) -> bool {
    let lower = error.to_ascii_lowercase();
    [
        "context_length_exceeded",
        "context window",
        "maximum context length",
        "context length exceeded",
        "too many input tokens",
        "input is too long",
        "prompt is too long",
        "request too large",
        "http 413",
    ]
    .iter()
    .any(|s| lower.contains(s))
        || (!lower.contains("rate limit")
            && !lower.contains("too many requests")
            && overflow_wording().is_match(&lower))
}

/// How servers behind custom endpoints say it, after the list pi maintains in
/// `packages/ai/src/utils/overflow.ts`. Applied to lower case.
fn overflow_wording() -> &'static regex::Regex {
    static WORDING: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    WORDING.get_or_init(|| {
        regex::Regex::new(
            &[
                r"prompt too long",                               // z.ai, Ollama
                r"prompt exceeds max length",                     // Zhipu
                r"range of input length should be",               // DashScope, Qwen
                r"exceeded model token limit",                    // Kimi
                r"request_too_large",                             // Anthropic by size
                r"input token count.*exceeds the maximum",        // Gemini
                r"maximum prompt length is \d+",                  // xAI
                r"reduce the length of the messages",             // Groq
                r"exceeds (?:the )?maximum allowed input length", // OpenRouter
                r"longer than the model'?s context length",       // Together
                r"token count of \d+ exceeds the limit of \d+",   // Copilot
                r"exceeds the available context size",            // llama.cpp
                r"greater than the context length",               // LM Studio
                r"configured context size is [\d,]+ tokens",      // DS4
                r"context[_ ]?window[_ ]?exceeded",               // LiteLLM
                r"too many tokens",
                r"token limit exceeded",
            ]
            .join("|"),
        )
        .expect("static pattern")
    })
}
