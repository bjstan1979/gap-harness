//! The Chat Completions protocol, shared by CodeBuddy and custom endpoints.
use crate::provider::codex::is_terminal_rate_limit_error;
use crate::provider::types::{
    ChatMessage, ChatRequest, ImageAttachment, StreamEvent, ToolCall, Usage,
};
use crate::provider::{interrupted, is_transient_code, rejected};
use anyhow::Result;
use futures::StreamExt;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::mpsc;

/// Stands in for reasoning that was never recorded. Thinking endpoints refuse a
/// history with gaps, and some refuse an empty string as well.
const NO_REASONING: &str = "(reasoning not recorded)";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ReasoningReplay {
    /// Never replay `reasoning_content`.
    Off,
    /// Replay non-empty `thinking` as `reasoning_content` (and `""` on DeepSeek
    /// models when absent), matching Pi's `openai-completions.js`.
    Present,
    /// Always replay `reasoning_content`, substituting `NO_REASONING` when unknown.
    Always,
}

/// `replay_reasoning` returns the model's own reasoning with every earlier
/// answer, which some endpoints require as soon as tools are involved.
pub(super) fn build_openai_completions_body(req: &ChatRequest, replay_reasoning: bool) -> Value {
    let mode = if replay_reasoning {
        ReasoningReplay::Always
    } else {
        ReasoningReplay::Off
    };
    build_openai_completions_body_with_replay(req, mode)
}

pub(super) fn build_openai_completions_body_with_replay(
    req: &ChatRequest,
    replay: ReasoningReplay,
) -> Value {
    let requires_empty_reasoning = req.model.to_ascii_lowercase().contains("deepseek");
    let active_turn_start = req
        .messages
        .iter()
        .rposition(|m| {
            matches!(
                m,
                ChatMessage::User { content, .. }
                    if !crate::agent::runner::is_async_notice(content)
            )
        })
        .map_or(0, |idx| idx + 1);
    let mut messages = Vec::new();
    if !req.system_prompt.is_empty() {
        messages.push(json!({ "role": "system", "content": req.system_prompt }));
    }
    let mut i = 0;
    while i < req.messages.len() {
        match &req.messages[i] {
            // Use an unprivileged protocol role only at the wire boundary.
            ChatMessage::Harness { content } => {
                messages.push(json!({ "role": "user", "content": content }));
                i += 1;
            }
            ChatMessage::User { content, images } => {
                let content = if images.is_empty() {
                    json!(content)
                } else {
                    let mut parts = vec![json!({ "type": "text", "text": content })];
                    parts.extend(images.iter().map(image_part));
                    json!(parts)
                };
                messages.push(json!({ "role": "user", "content": content }));
                i += 1;
            }
            ChatMessage::Assistant {
                content,
                thinking,
                tool_calls,
                ..
            } => {
                let mut obj = json!({ "role": "assistant" });
                let known = !thinking.trim().is_empty();
                match replay {
                    ReasoningReplay::Off => {}
                    ReasoningReplay::Present => {
                        if i >= active_turn_start {
                            if known {
                                obj["reasoning_content"] = json!(thinking);
                            } else if requires_empty_reasoning {
                                obj["reasoning_content"] = json!("");
                            }
                        }
                    }
                    ReasoningReplay::Always => {
                        obj["reasoning_content"] =
                            json!(if known { thinking } else { NO_REASONING });
                    }
                }
                if !content.is_empty() {
                    obj["content"] = json!(content);
                } else if tool_calls.is_empty() {
                    obj["content"] = json!("");
                }
                if !tool_calls.is_empty() {
                    let tcs: Vec<Value> = tool_calls
                        .iter()
                        .map(|tc| {
                            json!({
                                "id": tc.id,
                                "type": "function",
                                "function": {
                                    "name": tc.name,
                                    "arguments": tc.arguments,
                                }
                            })
                        })
                        .collect();
                    obj["tool_calls"] = json!(tcs);
                }
                messages.push(obj);
                i += 1;
            }
            ChatMessage::Tool { .. } => {
                // Match Pi's openai-completions.js: emit all consecutive role:"tool" messages
                // with text first, then follow with a single user message carrying image_url parts.
                let mut image_groups: Vec<(&str, &[ImageAttachment])> = Vec::new();
                while i < req.messages.len() {
                    let ChatMessage::Tool {
                        tool_call_id,
                        content,
                        images,
                        ..
                    } = &req.messages[i]
                    else {
                        break;
                    };
                    let tool_text = if !content.trim().is_empty() {
                        content.as_str()
                    } else if !images.is_empty() {
                        "(see attached image)"
                    } else {
                        "(no tool output)"
                    };
                    messages.push(json!({
                        "role": "tool",
                        "tool_call_id": tool_call_id,
                        "content": tool_text,
                    }));
                    if !images.is_empty() {
                        image_groups.push((tool_call_id.as_str(), images.as_slice()));
                    }
                    i += 1;
                }
                if !image_groups.is_empty() {
                    let mut user_content = Vec::new();
                    if image_groups.len() == 1 {
                        user_content.push(json!({
                            "type": "text",
                            "text": "Attached image(s) from tool result:",
                        }));
                        user_content.extend(image_groups[0].1.iter().map(image_part));
                    } else {
                        for (id, imgs) in image_groups {
                            user_content.push(json!({
                                "type": "text",
                                "text": format!("Attached image(s) from tool result (tool_call_id={id}):"),
                            }));
                            user_content.extend(imgs.iter().map(image_part));
                        }
                    }
                    messages.push(json!({
                        "role": "user",
                        "content": user_content,
                    }));
                }
            }
        }
    }

    let mut body = json!({
        "model": req.model,
        "messages": messages,
        "stream": true,
        "stream_options": { "include_usage": true },
    });
    if let Some(max_tokens) = req.max_tokens {
        body["max_tokens"] = json!(max_tokens);
    }
    if let Some(effort) = req
        .reasoning_effort
        .as_deref()
        .map(str::trim)
        .filter(|e| !e.is_empty() && !matches!(*e, "off" | "default"))
    {
        body["reasoning_effort"] = json!(effort);
    }
    if !req.tools.is_empty() {
        let tools: Vec<Value> = req
            .tools
            .iter()
            .map(|t| {
                json!({
                    "type": "function",
                    "function": {
                        "name": t.name,
                        "description": t.description,
                        "parameters": t.parameters,
                    }
                })
            })
            .collect();
        body["tools"] = json!(tools);
        body["tool_choice"] = json!(req.tool_choice.as_str());
    }
    body
}

fn image_part(img: &ImageAttachment) -> Value {
    json!({
        "type": "image_url",
        "image_url": { "url": format!("data:{};base64,{}", img.mime_type, img.data) }
    })
}

#[derive(Default)]
struct PendingToolCall {
    seen: bool,
    id: String,
    name: String,
    arguments: String,
    sent_ready: bool,
}

#[derive(Deserialize)]
struct SseChunk {
    error: Option<Value>,
    /// Gateway-level error envelope (e.g. CodeBuddy `{"code": 11133, "message": "..."}`).
    code: Option<Value>,
    message: Option<String>,
    choices: Option<Vec<SseChoice>>,
    usage: Option<SseUsage>,
}

#[derive(Deserialize)]
struct SseChoice {
    index: Option<usize>,
    delta: Option<SseDelta>,
    finish_reason: Option<String>,
}

#[derive(Deserialize)]
struct SseDelta {
    content: Option<String>,
    reasoning_content: Option<String>,
    /// The same under the name OpenRouter, Ollama, Groq and newer vLLM use.
    reasoning: Option<Value>,
    tool_calls: Option<Vec<SseToolCallDelta>>,
}

#[derive(Deserialize)]
struct SseToolCallDelta {
    index: Option<usize>,
    id: Option<String>,
    function: Option<SseFunctionDelta>,
}

#[derive(Deserialize)]
struct SseFunctionDelta {
    name: Option<String>,
    arguments: Option<String>,
}

#[derive(Deserialize)]
struct SseUsage {
    prompt_tokens: Option<u64>,
    completion_tokens: Option<u64>,
    completion_tokens_details: Option<Value>,
    prompt_tokens_details: Option<SsePromptDetails>,
    /// DeepSeek's own name for cached input.
    prompt_cache_hit_tokens: Option<u64>,
}

#[derive(Deserialize)]
struct SsePromptDetails {
    cached_tokens: Option<u64>,
}

/// `source` names the endpoint in error messages.
pub(super) async fn parse_openai_sse_stream(
    resp: reqwest::Response,
    tx: mpsc::UnboundedSender<StreamEvent>,
    source: &str,
) -> Result<()> {
    let mut stream = crate::provider::sse::events(resp.bytes_stream().boxed());
    let mut pending_tools: Vec<PendingToolCall> = Vec::new();
    let mut last_slot = 0;
    let mut stop_reason = String::new();
    let _ = tx.send(StreamEvent::Transport {
        name: "sse",
        delta: None,
    });
    let mut tool_delta_seen = false;
    let mut usage = None;

    while let Some(ev) = stream.next().await {
        let ev = match ev {
            Ok(e) => e,
            Err(e) => {
                let msg = format!("SSE stream error: {e}");
                return Err(interrupted(msg));
            }
        };
        let data = ev.data.trim();
        if data.is_empty() {
            continue;
        }
        if data == "[DONE]" {
            break;
        }
        let chunk = serde_json::from_str::<SseChunk>(data)
            .map_err(|_| interrupted(format!("Malformed {source} event")))?;
        if let Some(error) = chunk.error {
            return Err(classify_chat_sse_error(&error, source));
        }
        if let Some(code) = chunk.code.as_ref().filter(|c| !c.is_null() && *c != 0)
            && chunk.choices.is_none()
        {
            let synthetic = json!({
                "code": code,
                "message": chunk.message.as_deref().unwrap_or(""),
            });
            return Err(classify_chat_sse_error(&synthetic, source));
        }
        if let Some(u) = chunk.usage {
            if let Some(n) = u
                .completion_tokens_details
                .as_ref()
                .and_then(|v| v["reasoning_tokens"].as_u64())
            {
                let _ = tx.send(StreamEvent::ReasoningTokens(n));
            }
            // Some backends repeat a running total in every chunk. Only the
            // last one should count toward reported usage.
            let cached = u
                .prompt_tokens_details
                .and_then(|d| d.cached_tokens)
                .or(u.prompt_cache_hit_tokens);
            usage = Some(Usage {
                input_tokens: u.prompt_tokens.unwrap_or(0),
                output_tokens: u.completion_tokens.unwrap_or(0),
                cached_tokens: cached.unwrap_or(0),
                cache_creation_input_tokens: 0,
                cached_tokens_reported: cached.is_some(),
            });
        }
        if let Some(choices) = chunk.choices {
            // This client requests a single completion. Never combine alternate
            // candidates' tool calls, arguments, or stop reasons with choice 0.
            if choices.len() > 1 && choices.iter().any(|choice| choice.index.is_none()) {
                return Err(rejected("multiple choices without an index"));
            }
            for choice in choices {
                if choice.index.unwrap_or(0) != 0 {
                    continue;
                }
                // Some servers send an empty reason with every chunk.
                if let Some(fr) = choice.finish_reason.filter(|fr| !fr.is_empty()) {
                    stop_reason = fr;
                }
                if let Some(delta) = choice.delta {
                    // A server in transition sends both names with the same text.
                    let thought = delta
                        .reasoning_content
                        .as_deref()
                        .filter(|s| !s.is_empty())
                        .or_else(|| delta.reasoning.as_ref()?.as_str().filter(|s| !s.is_empty()));
                    if let Some(text) = thought {
                        let _ = tx.send(StreamEvent::ThinkingDelta(text.to_owned()));
                    }
                    if let Some(c) = delta.content {
                        if !c.is_empty() {
                            let _ = tx.send(StreamEvent::TextDelta(c));
                        }
                    }
                    if let Some(tcs) = delta.tool_calls {
                        for tc in tcs {
                            let idx = tc.index.unwrap_or_else(|| {
                                // Some compatible endpoints omit indexes. A repeated
                                // ID can resume an earlier call after another one's delta.
                                let Some(id) = tc.id.as_deref().filter(|id| !id.is_empty()) else {
                                    return last_slot;
                                };
                                pending_tools
                                    .iter()
                                    .position(|p| p.id == id)
                                    .unwrap_or_else(|| {
                                        if pending_tools
                                            .get(last_slot)
                                            .is_some_and(|p| p.id.is_empty())
                                        {
                                            last_slot
                                        } else {
                                            pending_tools.len()
                                        }
                                    })
                            });
                            anyhow::ensure!(idx < 1024, "Invalid tool index");
                            if tc.index.is_some() && idx > last_slot {
                                let ready_limit = idx.min(pending_tools.len());
                                for prev in pending_tools.iter_mut().take(ready_limit) {
                                    if !prev.sent_ready
                                        && !prev.id.is_empty()
                                        && !prev.name.is_empty()
                                    {
                                        let args_str = if prev.arguments.trim().is_empty() {
                                            "{}"
                                        } else {
                                            prev.arguments.as_str()
                                        };
                                        if serde_json::from_str::<Value>(args_str)
                                            .is_ok_and(|v| v.is_object())
                                        {
                                            prev.sent_ready = true;
                                            let _ = tx.send(StreamEvent::ToolCallReady(ToolCall {
                                                id: prev.id.clone(),
                                                name: prev.name.clone(),
                                                arguments: args_str.to_owned(),
                                            }));
                                        }
                                    }
                                }
                            }
                            last_slot = idx;
                            while pending_tools.len() <= idx {
                                pending_tools.push(PendingToolCall::default());
                            }
                            let slot = &mut pending_tools[idx];
                            slot.seen = true;
                            // Continuation chunks may carry an empty id or repeat the existing id.
                            let mut repeated_id = false;
                            if let Some(id) = tc.id.filter(|id| !id.is_empty()) {
                                if !slot.id.is_empty() && slot.id != id {
                                    return Err(rejected("a tool index changed call IDs"));
                                }
                                repeated_id = !slot.id.is_empty();
                                slot.id = id;
                            }
                            if let Some(f) = tc.function {
                                if let Some(name) = f.name.filter(|name| !name.is_empty()) {
                                    let chunk_has_args =
                                        f.arguments.as_deref().is_some_and(|a| !a.is_empty());
                                    append_tool_name_chunk(
                                        slot,
                                        &name,
                                        chunk_has_args,
                                        repeated_id,
                                    );
                                }
                                if let Some(args) = f.arguments {
                                    if !tool_delta_seen && !args.is_empty() {
                                        tool_delta_seen = true;
                                        let _ = tx.send(StreamEvent::FirstToolDelta);
                                    }
                                    slot.arguments.push_str(&args);
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    if let Some(usage) = usage {
        let _ = tx.send(StreamEvent::Usage(usage));
    }
    if stop_reason.is_empty() {
        return Err(interrupted(format!(
            "{source} stream closed without finish_reason"
        )));
    }
    if stop_reason == "length" {
        return Err(rejected("it was cut off by the output limit"));
    }
    anyhow::ensure!(
        matches!(stop_reason.as_str(), "stop" | "tool_calls"),
        "{source} incomplete response: {stop_reason}"
    );
    let (stop_reason, completed_tools) = finalize_pending_tools(pending_tools, stop_reason)?;
    for tc in completed_tools {
        let _ = tx.send(StreamEvent::ToolCallDone(tc));
    }

    let _ = tx.send(StreamEvent::Done { stop_reason });
    Ok(())
}

fn classify_chat_sse_error(error: &Value, source: &str) -> anyhow::Error {
    let raw = error.to_string();
    let msg = error
        .get("message")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let code_val = error
        .get("code")
        .filter(|v| !v.is_null())
        .or_else(|| error.get("type").filter(|v| !v.is_null()));
    let is_codebuddy_11133 = code_val.and_then(Value::as_i64) == Some(11133);
    let lower_msg = msg.unwrap_or(&raw).to_ascii_lowercase();
    let msg_transient = [
        "overloaded",
        "temporarily unavailable",
        "service unavailable",
        "upstream connect",
        "connection reset",
        "internal server error",
    ]
    .iter()
    .any(|needle| lower_msg.contains(needle));
    let transient =
        (is_codebuddy_11133 || code_val.is_some_and(is_transient_code) || msg_transient)
            && !is_terminal_rate_limit_error(&raw);
    if transient {
        return interrupted(msg.map(str::to_owned).unwrap_or(raw));
    }
    anyhow::anyhow!("{source} stream error: {error}")
}

fn finalize_pending_tools(
    pending_tools: Vec<PendingToolCall>,
    mut stop_reason: String,
) -> Result<(String, Vec<ToolCall>)> {
    // Skip untouched slots left behind by 1-based or sparse tool_calls[].index values.
    let seen_tools: Vec<PendingToolCall> = pending_tools.into_iter().filter(|tc| tc.seen).collect();
    if stop_reason == "tool_calls" && seen_tools.is_empty() {
        return Err(rejected("it announced a tool call but contained none"));
    }
    // Some models finish with "stop" although they called tools. The calls are
    // complete, and their arguments are validated before anything runs.
    if !seen_tools.is_empty() {
        stop_reason = "tool_calls".into();
    }
    let mut out = Vec::with_capacity(seen_tools.len());
    for tc in seen_tools {
        if tc.name.is_empty() {
            return Err(rejected("a tool call was incomplete"));
        }
        let id = if tc.id.is_empty() {
            format!("call_{}", uuid::Uuid::new_v4().simple())
        } else {
            tc.id
        };
        out.push(ToolCall {
            id,
            name: tc.name,
            arguments: tc.arguments,
        });
    }
    Ok((stop_reason, out))
}

/// Append a streamed tool-call function name fragment, suppressing only clear
/// full-name repeats (when arguments are already streaming or the call ID was
/// repeated) so legitimate repeated fragments like `"foo"` + `"foo"` concatenate.
fn append_tool_name_chunk(
    slot: &mut PendingToolCall,
    name: &str,
    chunk_has_args: bool,
    repeated_id: bool,
) {
    let has_args = !slot.arguments.is_empty() || chunk_has_args;
    let repeated_full = !slot.name.is_empty() && name == slot.name && (has_args || repeated_id);
    if !repeated_full {
        slot.name.push_str(name);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn append_tool_name_chunk_keeps_repeated_fragments_and_dedups_full_name() {
        let mut streamed = PendingToolCall::default();
        append_tool_name_chunk(&mut streamed, "foo", false, false);
        append_tool_name_chunk(&mut streamed, "foo", false, false);
        assert_eq!(streamed.name, "foofoo");

        let mut repeated_with_args = PendingToolCall {
            name: "read".into(),
            arguments: "{\"path\":".into(),
            ..PendingToolCall::default()
        };
        append_tool_name_chunk(&mut repeated_with_args, "read", true, false);
        assert_eq!(repeated_with_args.name, "read");

        let mut repeated_with_id = PendingToolCall {
            id: "call_1".into(),
            name: "read".into(),
            ..PendingToolCall::default()
        };
        append_tool_name_chunk(&mut repeated_with_id, "read", false, true);
        assert_eq!(repeated_with_id.name, "read");
    }

    #[test]
    fn finalize_pending_tools_skips_sparse_unseen_slots_and_rejects_incomplete_seen() {
        let sparse = vec![
            PendingToolCall::default(),
            PendingToolCall {
                seen: true,
                id: "call_1".into(),
                name: "read".into(),
                arguments: r#"{"path":"a.rs"}"#.into(),
                sent_ready: false,
            },
            PendingToolCall::default(),
            PendingToolCall {
                seen: true,
                id: "call_3".into(),
                name: "edit".into(),
                arguments: r#"{"path":"a.rs"}"#.into(),
                sent_ready: false,
            },
        ];
        let (reason, calls) = finalize_pending_tools(sparse, "stop".into()).unwrap();
        assert_eq!(reason, "tool_calls");
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[0].id, "call_1");
        assert_eq!(calls[1].id, "call_3");

        let incomplete = vec![PendingToolCall {
            seen: true,
            id: "call_bad".into(),
            name: String::new(),
            arguments: "{}".into(),
            sent_ready: false,
        }];
        assert!(finalize_pending_tools(incomplete, "tool_calls".into()).is_err());

        let empty_only = vec![PendingToolCall::default()];
        assert!(finalize_pending_tools(empty_only, "tool_calls".into()).is_err());
    }

    #[test]
    fn reasoning_replay_present_matches_pi_for_deepseek_and_general_models() {
        let mk = |model: &str, thinking: &str| ChatRequest {
            session_id: "s1".into(),
            prompt_cache_key: None,
            model: model.into(),
            system_prompt: String::new(),
            messages: vec![ChatMessage::Assistant {
                content: "ok".into(),
                thinking: thinking.into(),
                tool_calls: Vec::new(),
                anthropic: None,
                responses: None,
            }],
            tools: Vec::new(),
            tool_choice: crate::provider::types::ToolChoice::Auto,
            max_tokens: None,
            reasoning_effort: None,
        };

        let with_think = build_openai_completions_body_with_replay(
            &mk("hy4.1-flash", "step 1"),
            ReasoningReplay::Present,
        );
        assert_eq!(with_think["messages"][0]["reasoning_content"], "step 1");

        let no_think_general = build_openai_completions_body_with_replay(
            &mk("hy4.1-flash", ""),
            ReasoningReplay::Present,
        );
        assert!(
            no_think_general["messages"][0]
                .get("reasoning_content")
                .is_none()
        );

        let no_think_deepseek = build_openai_completions_body_with_replay(
            &mk("deepseek-v4.1-flash", ""),
            ReasoningReplay::Present,
        );
        assert_eq!(no_think_deepseek["messages"][0]["reasoning_content"], "");
    }

    #[test]
    fn classifies_chat_sse_transient_type_and_codebuddy_11133_errors() {
        use crate::provider::retryable;

        let by_type = classify_chat_sse_error(
            &json!({"type": "server_error", "message": "upstream failure"}),
            "CodeBuddy",
        );
        assert!(retryable(&by_type), "{by_type}");

        let by_11133 = classify_chat_sse_error(
            &json!({"code": 11133, "message": "transient gateway check"}),
            "CodeBuddy",
        );
        assert!(retryable(&by_11133), "{by_11133}");

        let quota = classify_chat_sse_error(
            &json!({"code": "rate_limit_exceeded", "message": "insufficient_quota"}),
            "CodeBuddy",
        );
        assert!(!retryable(&quota), "{quota}");
    }

    #[test]
    fn reasoning_replay_present_only_replays_active_user_turn() {
        let req = ChatRequest {
            session_id: "s1".into(),
            prompt_cache_key: None,
            model: "deepseek-v4.1-flash".into(),
            system_prompt: String::new(),
            messages: vec![
                ChatMessage::User {
                    content: "first task".into(),
                    images: Vec::new(),
                },
                ChatMessage::Assistant {
                    content: "done".into(),
                    thinking: "old reasoning".into(),
                    tool_calls: Vec::new(),
                    anthropic: None,
                    responses: None,
                },
                ChatMessage::User {
                    content: "second task".into(),
                    images: Vec::new(),
                },
                ChatMessage::Assistant {
                    content: String::new(),
                    thinking: "active reasoning".into(),
                    tool_calls: vec![ToolCall {
                        id: "tc_1".into(),
                        name: "bash".into(),
                        arguments: "{}".into(),
                    }],
                    anthropic: None,
                    responses: None,
                },
                ChatMessage::Tool {
                    tool_call_id: "tc_1".into(),
                    tool_name: "bash".into(),
                    content: "ok".into(),
                    is_error: false,
                    process: None,
                    images: Vec::new(),
                },
                ChatMessage::Harness {
                    content: "<channels>\n[evidence] note\n</channels>".into(),
                },
                ChatMessage::Assistant {
                    content: "still working".into(),
                    thinking: "".into(),
                    tool_calls: Vec::new(),
                    anthropic: None,
                    responses: None,
                },
            ],
            tools: Vec::new(),
            tool_choice: crate::provider::types::ToolChoice::Auto,
            max_tokens: None,
            reasoning_effort: None,
        };
        let body = build_openai_completions_body_with_replay(&req, ReasoningReplay::Present);
        let msgs = body["messages"].as_array().unwrap();
        // Earlier completed turn omits reasoning_content.
        assert!(msgs[1].get("reasoning_content").is_none(), "{}", msgs[1]);
        // Active turn keeps thinking across Harness notices and emits "" on DeepSeek when empty.
        assert_eq!(msgs[3]["reasoning_content"], "active reasoning");
        assert_eq!(msgs[6]["reasoning_content"], "");
    }
}
