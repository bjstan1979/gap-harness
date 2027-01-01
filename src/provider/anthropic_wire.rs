//! The Anthropic Messages protocol (`/v1/messages`, SSE streaming, tool use).
use crate::provider::codex::is_terminal_rate_limit_error;
use crate::provider::types::{
    AnthropicReplay, ChatMessage, ChatRequest, ImageAttachment, StreamEvent, ToolCall, ToolChoice,
    Usage,
};
use crate::provider::{interrupted, rejected};
use anyhow::Result;
use futures::StreamExt;
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fmt::Write as _;
use tokio::sync::mpsc;

pub(super) const DEFAULT_ANTHROPIC_VERSION: &str = "2023-06-01";
pub(super) const DEFAULT_ANTHROPIC_MAX_TOKENS: u32 = 8_192;

pub(super) fn anthropic_prefix_hash(
    system: Option<&Value>,
    tools: Option<&Value>,
    messages: &[Value],
) -> String {
    let mut hasher = Sha256::new();
    for part in [system, tools] {
        if let Some(v) = part {
            hasher.update(serde_json::to_string(v).unwrap_or_default().as_bytes());
        }
        hasher.update([0]);
    }
    hasher.update(
        serde_json::to_string(messages)
            .unwrap_or_default()
            .as_bytes(),
    );
    let digest = hasher.finalize();
    let mut hex = String::with_capacity(digest.len() * 2);
    for b in digest {
        let _ = write!(&mut hex, "{b:02x}");
    }
    hex
}

fn strip_thinking_blocks(messages: &mut [Value]) {
    for msg in messages {
        if msg.get("role").and_then(Value::as_str) != Some("assistant") {
            continue;
        }
        let Some(blocks) = msg.get_mut("content").and_then(Value::as_array_mut) else {
            continue;
        };
        let before = blocks.len();
        blocks.retain(|b| {
            !matches!(
                b.get("type").and_then(Value::as_str),
                Some("thinking" | "redacted_thinking")
            )
        });
        if blocks.len() != before && blocks.is_empty() {
            blocks.push(json!({ "type": "text", "text": "" }));
        }
    }
}

fn push_blocks(messages: &mut Vec<Value>, role: &str, mut blocks: Vec<Value>) {
    if blocks.is_empty() {
        return;
    }
    if let Some(last) = messages.last_mut()
        && last.get("role").and_then(Value::as_str) == Some(role)
        && let Some(existing) = last.get_mut("content").and_then(Value::as_array_mut)
    {
        existing.append(&mut blocks);
        return;
    }
    messages.push(json!({
        "role": role,
        "content": blocks,
    }));
}

pub(super) fn build_anthropic_messages_body(
    req: &ChatRequest,
    max_tokens: u32,
    replay_reasoning: bool,
) -> Value {
    let system_val = (!req.system_prompt.is_empty()).then(|| json!(req.system_prompt));
    let tools_val = (!req.tools.is_empty()).then(|| {
        let tools: Vec<Value> = req
            .tools
            .iter()
            .map(|t| {
                json!({
                    "name": t.name,
                    "description": t.description,
                    "input_schema": t.parameters,
                })
            })
            .collect();
        json!(tools)
    });

    let mut messages: Vec<Value> = Vec::new();

    let turn = req
        .messages
        .iter()
        .rposition(|m| matches!(m, ChatMessage::User {content,..} if !crate::agent::runner::is_async_notice(content)))
        .unwrap_or(0);
    for (idx, msg) in req.messages.iter().enumerate() {
        match msg {
            ChatMessage::Harness { content } => {
                if !content.is_empty() {
                    push_blocks(
                        &mut messages,
                        "user",
                        vec![json!({ "type": "text", "text": content })],
                    );
                }
            }
            ChatMessage::User { content, images } => {
                let mut blocks = Vec::new();
                if !content.is_empty() || images.is_empty() {
                    blocks.push(json!({ "type": "text", "text": content }));
                }
                blocks.extend(images.iter().map(anthropic_image_block));
                push_blocks(&mut messages, "user", blocks);
            }
            ChatMessage::Assistant {
                content,
                anthropic,
                tool_calls,
                ..
            } => {
                let mut blocks = Vec::new();
                // A tool loop must keep all signed blocks whose wire prefix still
                // matches, even with history replay off. If a prefix changed
                // (e.g. tool_search, compaction, --recover), drop that block and
                // every thinking block before it so upstream signature checks pass.
                let eligible = anthropic
                    .as_ref()
                    .filter(|r| r.route == req.model && (replay_reasoning || idx >= turn));
                let native = eligible.and_then(|r| {
                    let current =
                        anthropic_prefix_hash(system_val.as_ref(), tools_val.as_ref(), &messages);
                    if r.prefix_hash.as_deref() == Some(current.as_str()) {
                        Some(r)
                    } else {
                        strip_thinking_blocks(&mut messages);
                        None
                    }
                });
                if !content.is_empty() {
                    blocks.push(json!({ "type": "text", "text": content }));
                }
                for tc in tool_calls {
                    let input = serde_json::from_str::<Value>(&tc.arguments)
                        .ok()
                        .filter(|v| v.is_object())
                        .unwrap_or_else(|| json!({}));
                    blocks.push(json!({
                        "type": "tool_use",
                        "id": tc.id,
                        "name": tc.name,
                        "input": input,
                    }));
                }
                if blocks.is_empty() {
                    blocks.push(json!({ "type": "text", "text": "" }));
                }
                if let Some(native) = native {
                    let mut tools = blocks.into_iter().filter(|b| b["type"] == "tool_use");
                    let mut ordered = Vec::new();
                    let mut text = content.as_str();
                    for item in &native.blocks {
                        match item["type"].as_str() {
                            Some("thinking" | "redacted_thinking") => ordered.push(item.clone()),
                            Some("text") => {
                                let len = item["bytes"].as_u64().unwrap_or(0) as usize;
                                if let Some((part, rest)) = text.split_at_checked(len) {
                                    if !part.is_empty() {
                                        ordered.push(json!({"type":"text","text":part}));
                                    }
                                    text = rest;
                                }
                            }
                            Some("tool_use") => ordered.extend(tools.next()),
                            _ => {}
                        }
                    }
                    if !text.is_empty() {
                        ordered.push(json!({"type":"text","text":text}));
                    }
                    ordered.extend(tools);
                    blocks = ordered;
                }
                push_blocks(&mut messages, "assistant", blocks);
            }
            ChatMessage::Tool {
                tool_call_id,
                content,
                is_error,
                images,
                ..
            } => {
                let tool_content = if images.is_empty() {
                    let text = if !content.trim().is_empty() {
                        content.as_str()
                    } else {
                        "(no tool output)"
                    };
                    json!(text)
                } else {
                    let mut parts = Vec::new();
                    if !content.trim().is_empty() {
                        parts.push(json!({ "type": "text", "text": content }));
                    }
                    parts.extend(images.iter().map(anthropic_image_block));
                    json!(parts)
                };
                let mut block = json!({
                    "type": "tool_result",
                    "tool_use_id": tool_call_id,
                    "content": tool_content,
                });
                if *is_error {
                    block["is_error"] = json!(true);
                }
                push_blocks(&mut messages, "user", vec![block]);
            }
        }
    }

    let mut body = json!({
        "model": req.model,
        "max_tokens": max_tokens,
        "messages": messages,
        "stream": true,
    });
    if let Some(system) = system_val {
        body["system"] = system;
    }
    if let Some(tools) = tools_val {
        body["tools"] = tools;
        body["tool_choice"] = match req.tool_choice {
            ToolChoice::Auto => json!({ "type": "auto" }),
            ToolChoice::None => json!({ "type": "none" }),
        };
    }
    body
}

fn anthropic_image_block(img: &ImageAttachment) -> Value {
    json!({
        "type": "image",
        "source": {
            "type": "base64",
            "media_type": img.mime_type,
            "data": img.data,
        }
    })
}

#[derive(Default)]
struct PendingToolUse {
    id: String,
    name: String,
    partial_json: String,
    initial_input: Option<Value>,
    sent_ready: bool,
}

impl PendingToolUse {
    fn resolved_arguments(&self) -> String {
        if !self.partial_json.trim().is_empty() {
            return self.partial_json.clone();
        }
        if let Some(ref val) = self.initial_input
            && val.as_object().is_some_and(|m| !m.is_empty())
        {
            return val.to_string();
        }
        "{}".to_owned()
    }
}

#[derive(Deserialize)]
struct AnthropicEvent {
    #[serde(rename = "type")]
    event_type: Option<String>,
    index: Option<usize>,
    message: Option<MessageStartPayload>,
    content_block: Option<ContentBlockStart>,
    delta: Option<AnthropicDelta>,
    usage: Option<AnthropicUsage>,
    error: Option<Value>,
}

#[derive(Deserialize)]
struct MessageStartPayload {
    usage: Option<AnthropicUsage>,
}

#[derive(Deserialize)]
struct ContentBlockStart {
    #[serde(rename = "type")]
    block_type: String,
    id: Option<String>,
    name: Option<String>,
    input: Option<Value>,
    text: Option<String>,
    thinking: Option<String>,
    signature: Option<String>,
    data: Option<String>,
}

#[derive(Deserialize)]
struct AnthropicDelta {
    #[serde(rename = "type")]
    delta_type: Option<String>,
    signature: Option<String>,
    text: Option<String>,
    thinking: Option<String>,
    partial_json: Option<String>,
    stop_reason: Option<String>,
}

#[derive(Deserialize)]
struct AnthropicUsage {
    input_tokens: Option<u64>,
    output_tokens: Option<u64>,
    cache_read_input_tokens: Option<u64>,
    cache_creation_input_tokens: Option<u64>,
}

fn apply_usage(target: &mut Option<Usage>, u: &AnthropicUsage) {
    let entry = target.get_or_insert_with(Usage::default);
    if u.input_tokens.is_some()
        || u.cache_read_input_tokens.is_some()
        || u.cache_creation_input_tokens.is_some()
    {
        let base = u.input_tokens.unwrap_or_else(|| {
            entry
                .input_tokens
                .saturating_sub(entry.cached_tokens)
                .saturating_sub(entry.cache_creation_input_tokens)
        });
        let cache_read = u.cache_read_input_tokens.unwrap_or(entry.cached_tokens);
        let cache_create = u
            .cache_creation_input_tokens
            .unwrap_or(entry.cache_creation_input_tokens);
        entry.cache_creation_input_tokens = cache_create;
        entry.input_tokens = base.saturating_add(cache_read).saturating_add(cache_create);
        if u.cache_read_input_tokens.is_some() {
            entry.cached_tokens = cache_read;
            entry.cached_tokens_reported = true;
        }
    }
    if let Some(out) = u.output_tokens {
        entry.output_tokens = out;
    }
}

pub(super) async fn parse_anthropic_sse_stream(
    resp: reqwest::Response,
    route: String,
    prefix_hash: Option<String>,
    tx: mpsc::UnboundedSender<StreamEvent>,
    source: &str,
) -> Result<()> {
    let mut stream = crate::provider::sse::events(resp.bytes_stream().boxed());
    let mut pending_tools: BTreeMap<usize, PendingToolUse> = BTreeMap::new();
    let mut stop_reason = String::new();
    let mut usage: Option<Usage> = None;
    let mut tool_delta_seen = false;
    let mut native = BTreeMap::<usize, Value>::new();
    let mut message_stopped = false;

    let _ = tx.send(StreamEvent::Transport {
        name: "sse",
        delta: None,
    });

    while let Some(ev) = stream.next().await {
        let ev = match ev {
            Ok(e) => e,
            Err(e) => return Err(interrupted(format!("SSE stream error: {e}"))),
        };
        let data = ev.data.trim();
        if data.is_empty() {
            continue;
        }
        let parsed = serde_json::from_str::<AnthropicEvent>(data)
            .map_err(|_| interrupted(format!("Malformed {source} event")))?;
        let kind = parsed
            .event_type
            .as_deref()
            .filter(|s| !s.is_empty())
            .unwrap_or(ev.event.as_str());

        match kind {
            "ping" => continue,
            "error" => {
                let err_val = parsed.error.unwrap_or_else(|| json!({ "raw": data }));
                return Err(classify_anthropic_sse_error(&err_val, source));
            }
            "message_start" => {
                if let Some(u) = parsed.message.and_then(|m| m.usage) {
                    apply_usage(&mut usage, &u);
                }
            }
            "content_block_start" => {
                let idx = parsed.index.unwrap_or(0);
                if let Some(block) = parsed.content_block {
                    let item = match block.block_type.as_str() {
                        "thinking" => {
                            json!({"type":"thinking","thinking":block.thinking.as_deref().unwrap_or(""),"signature":block.signature.unwrap_or_default()})
                        }
                        "redacted_thinking" => {
                            json!({"type":"redacted_thinking","data":block.data})
                        }
                        "text" => {
                            json!({"type":"text","bytes":block.text.as_deref().unwrap_or("").len()})
                        }
                        "tool_use" => json!({"type":"tool_use"}),
                        _ => continue,
                    };
                    native.insert(idx, item);
                    match block.block_type.as_str() {
                        "text" => {
                            if let Some(t) = block.text.filter(|s| !s.is_empty()) {
                                let _ = tx.send(StreamEvent::TextDelta(t));
                            }
                        }
                        "thinking" => {
                            if let Some(t) = block.thinking.filter(|s| !s.is_empty()) {
                                let _ = tx.send(StreamEvent::ThinkingDelta(t));
                            }
                        }
                        "tool_use" => {
                            pending_tools.insert(
                                idx,
                                PendingToolUse {
                                    id: block.id.unwrap_or_default(),
                                    name: block.name.unwrap_or_default(),
                                    partial_json: String::new(),
                                    initial_input: block.input,
                                    sent_ready: false,
                                },
                            );
                        }
                        _ => {}
                    }
                }
            }
            "content_block_delta" => {
                let idx = parsed.index.unwrap_or(0);
                if let Some(delta) = parsed.delta {
                    let kind = delta.delta_type.as_deref().unwrap_or("");
                    if let Some(item) = native.get_mut(&idx) {
                        match kind {
                            "text_delta" => {
                                item["bytes"] = json!(
                                    item["bytes"].as_u64().unwrap_or(0)
                                        + delta.text.as_deref().unwrap_or("").len() as u64
                                )
                            }
                            "thinking_delta" | "signature_delta" => {
                                let (key, part) = if kind == "thinking_delta" {
                                    ("thinking", delta.thinking.as_deref())
                                } else {
                                    ("signature", delta.signature.as_deref())
                                };
                                if let Value::String(s) = &mut item[key] {
                                    s.push_str(part.unwrap_or(""));
                                }
                            }
                            _ => {}
                        }
                    }
                    match kind {
                        "text_delta" => {
                            if let Some(t) = delta.text.filter(|s| !s.is_empty()) {
                                let _ = tx.send(StreamEvent::TextDelta(t));
                            }
                        }
                        "thinking_delta" => {
                            if let Some(t) = delta.thinking.filter(|s| !s.is_empty()) {
                                let _ = tx.send(StreamEvent::ThinkingDelta(t));
                            }
                        }
                        "input_json_delta" => {
                            if let Some(chunk) = delta.partial_json {
                                if !tool_delta_seen && !chunk.is_empty() {
                                    tool_delta_seen = true;
                                    let _ = tx.send(StreamEvent::FirstToolDelta);
                                }
                                if let Some(slot) = pending_tools.get_mut(&idx) {
                                    slot.partial_json.push_str(&chunk);
                                }
                            }
                        }
                        _ => {}
                    }
                }
            }
            "content_block_stop" => {
                let idx = parsed.index.unwrap_or(0);
                if let Some(slot) = pending_tools.get_mut(&idx)
                    && !slot.sent_ready
                    && !slot.id.is_empty()
                    && !slot.name.is_empty()
                {
                    let args_str = slot.resolved_arguments();
                    if serde_json::from_str::<Value>(&args_str).is_ok_and(|v| v.is_object()) {
                        slot.sent_ready = true;
                        let _ = tx.send(StreamEvent::ToolCallReady(ToolCall {
                            id: slot.id.clone(),
                            name: slot.name.clone(),
                            arguments: args_str,
                        }));
                    }
                }
            }
            "message_delta" => {
                if let Some(u) = parsed.usage {
                    apply_usage(&mut usage, &u);
                }
                if let Some(sr) = parsed
                    .delta
                    .and_then(|d| d.stop_reason)
                    .filter(|s| !s.is_empty())
                {
                    stop_reason = normalize_stop_reason(&sr).to_owned();
                }
            }
            "message_stop" => {
                message_stopped = true;
                break;
            }
            _ => {}
        }
    }

    if let Some(u) = usage {
        let _ = tx.send(StreamEvent::Usage(u));
    }
    if stop_reason.is_empty() {
        if message_stopped {
            stop_reason = if pending_tools.is_empty() {
                "stop".into()
            } else {
                "tool_calls".into()
            };
        } else {
            return Err(interrupted(format!(
                "{source} stream closed without stop_reason"
            )));
        }
    }
    if stop_reason == "length" {
        return Err(rejected("it was cut off by the output limit"));
    }
    anyhow::ensure!(
        matches!(stop_reason.as_str(), "stop" | "tool_calls"),
        "{source} incomplete response: {stop_reason}"
    );

    let mut completed = Vec::with_capacity(pending_tools.len());
    for (_, slot) in pending_tools {
        if slot.name.is_empty() {
            return Err(rejected("a tool call was incomplete"));
        }
        let id = if slot.id.is_empty() {
            format!("call_{}", uuid::Uuid::new_v4().simple())
        } else {
            slot.id.clone()
        };
        completed.push(ToolCall {
            id,
            name: slot.name.clone(),
            arguments: slot.resolved_arguments(),
        });
    }
    if stop_reason == "tool_calls" && completed.is_empty() {
        return Err(rejected("it announced a tool call but contained none"));
    }
    if !completed.is_empty() {
        stop_reason = "tool_calls".into();
    }
    native.retain(|_, b| match b["type"].as_str() {
        Some("thinking") => b["signature"].as_str().is_some_and(|s| !s.is_empty()),
        Some("redacted_thinking") => b["data"].as_str().is_some_and(|s| !s.is_empty()),
        _ => true,
    });
    if native
        .values()
        .any(|b| matches!(b["type"].as_str(), Some("thinking" | "redacted_thinking")))
    {
        let _ = tx.send(StreamEvent::AnthropicReplay(AnthropicReplay {
            route,
            blocks: native.into_values().collect(),
            prefix_hash,
        }));
    }
    for tc in completed {
        let _ = tx.send(StreamEvent::ToolCallDone(tc));
    }
    let _ = tx.send(StreamEvent::Done { stop_reason });
    Ok(())
}

fn normalize_stop_reason(reason: &str) -> &str {
    match reason {
        "end_turn" | "stop_sequence" => "stop",
        "tool_use" => "tool_calls",
        "max_tokens" => "length",
        other => other,
    }
}

fn classify_anthropic_sse_error(error: &Value, source: &str) -> anyhow::Error {
    let raw = error.to_string();
    let kind = error.get("type").and_then(Value::as_str).unwrap_or("");
    let msg = error
        .get("message")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let lower_msg = msg.unwrap_or(&raw).to_ascii_lowercase();
    let transient = (matches!(kind, "overloaded_error" | "rate_limit_error" | "api_error")
        || [
            "overloaded",
            "temporarily unavailable",
            "service unavailable",
            "internal server error",
        ]
        .iter()
        .any(|needle| lower_msg.contains(needle)))
        && !is_terminal_rate_limit_error(&raw);
    if transient {
        return interrupted(msg.map(str::to_owned).unwrap_or(raw));
    }
    anyhow::anyhow!("{source} stream error: {error}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::provider::types::ToolSpec;

    fn sample_req() -> ChatRequest {
        ChatRequest {
            session_id: "s1".into(),
            prompt_cache_key: None,
            model: "deepseek-flash".into(),
            system_prompt: "Be helpful.".into(),
            messages: vec![
                ChatMessage::user("hi"),
                ChatMessage::Assistant {
                    content: "checking".into(),
                    thinking: "plan".into(),
                    tool_calls: vec![ToolCall {
                        id: "tc_1".into(),
                        name: "read".into(),
                        arguments: r#"{"path":"a.rs"}"#.into(),
                    }],
                    anthropic: None,
                    responses: None,
                },
                ChatMessage::Tool {
                    process: None,
                    tool_call_id: "tc_1".into(),
                    tool_name: "read".into(),
                    content: "fn main() {}".into(),
                    is_error: false,
                    images: Vec::new(),
                },
                ChatMessage::Harness {
                    content: "[notice]".into(),
                },
            ],
            tools: vec![ToolSpec {
                name: "read".into(),
                description: "Read file".into(),
                parameters: json!({"type": "object", "properties": {"path": {"type": "string"}}}),
            }],
            tool_choice: ToolChoice::Auto,
            max_tokens: None,
            reasoning_effort: None,
        }
    }

    #[test]
    fn builds_anthropic_body_with_merged_user_turns_and_tool_schema() {
        let body = build_anthropic_messages_body(&sample_req(), 4096, false);
        assert_eq!(body["model"], "deepseek-flash");
        assert_eq!(body["max_tokens"], 4096);
        assert_eq!(body["stream"], true);
        assert_eq!(body["system"], "Be helpful.");
        assert_eq!(body["tools"][0]["name"], "read");
        assert_eq!(body["tools"][0]["input_schema"]["type"], "object");
        assert_eq!(body["tool_choice"], json!({"type": "auto"}));

        let msgs = body["messages"].as_array().unwrap();
        // user, assistant, merged(tool_result + harness)
        assert_eq!(msgs.len(), 3);
        assert_eq!(msgs[0]["role"], "user");
        assert_eq!(msgs[1]["role"], "assistant");
        assert_eq!(msgs[1]["content"][0]["type"], "text");
        assert_eq!(msgs[1]["content"][1]["type"], "tool_use");
        assert_eq!(msgs[1]["content"][1]["input"], json!({"path": "a.rs"}));
        assert_eq!(msgs[2]["role"], "user");
        let last_blocks = msgs[2]["content"].as_array().unwrap();
        assert_eq!(last_blocks.len(), 2);
        assert_eq!(last_blocks[0]["type"], "tool_result");
        assert_eq!(last_blocks[0]["tool_use_id"], "tc_1");
        assert_eq!(last_blocks[1]["type"], "text");
        assert_eq!(last_blocks[1]["text"], "[notice]");
    }

    #[test]
    fn legacy_unsigned_thinking_is_never_synthesized() {
        let body = build_anthropic_messages_body(&sample_req(), 4096, true);
        let assistant_blocks = body["messages"][1]["content"].as_array().unwrap();
        assert_eq!(assistant_blocks[0]["type"], "text");
    }

    #[test]
    fn prefix_hash_keeps_valid_chain_and_drops_mismatched_and_earlier_thinking() {
        let req0 = ChatRequest {
            session_id: "s1".into(),
            prompt_cache_key: None,
            model: "a/opus".into(),
            system_prompt: "sys-v1".into(),
            messages: vec![ChatMessage::user("start")],
            tools: vec![ToolSpec {
                name: "read".into(),
                description: "Read".into(),
                parameters: json!({"type": "object"}),
            }],
            tool_choice: ToolChoice::Auto,
            max_tokens: None,
            reasoning_effort: None,
        };
        let b0 = build_anthropic_messages_body(&req0, 4096, false);
        let h1 = anthropic_prefix_hash(
            b0.get("system"),
            b0.get("tools"),
            b0["messages"].as_array().unwrap(),
        );
        let a1 = ChatMessage::Assistant {
            content: "step1".into(),
            thinking: "t1".into(),
            tool_calls: vec![ToolCall {
                id: "c1".into(),
                name: "read".into(),
                arguments: "{}".into(),
            }],
            anthropic: Some(AnthropicReplay {
                route: "a/opus".into(),
                blocks: vec![
                    json!({"type": "thinking", "thinking": "t1", "signature": "sig-1"}),
                    json!({"type": "text", "bytes": 5}),
                    json!({"type": "tool_use"}),
                ],
                prefix_hash: Some(h1),
            }),
            responses: None,
        };
        let t1 = ChatMessage::Tool {
            process: None,
            tool_call_id: "c1".into(),
            tool_name: "read".into(),
            content: "ok".into(),
            is_error: false,
            images: Vec::new(),
        };

        // Same prefix -> keeps a1 thinking and produces h2.
        let mut req1 = req0.clone();
        req1.messages.extend([a1.clone(), t1.clone()]);
        let b1 = build_anthropic_messages_body(&req1, 4096, false);
        assert_eq!(b1["messages"][1]["content"][0]["signature"], "sig-1");
        let h2 = anthropic_prefix_hash(
            b1.get("system"),
            b1.get("tools"),
            b1["messages"].as_array().unwrap(),
        );

        // Changing tools (tool_search) invalidates a1; a new assistant generated after
        // stripping a1 hashes against the new tools + stripped a1 and stays valid.
        let mut req_expanded = req1.clone();
        req_expanded.tools.push(ToolSpec {
            name: "glob".into(),
            description: "Glob".into(),
            parameters: json!({"type": "object"}),
        });
        let b_expanded = build_anthropic_messages_body(&req_expanded, 4096, false);
        assert!(
            !b_expanded["messages"][1]["content"]
                .to_string()
                .contains("sig-1")
        );
        let h2_after_strip = anthropic_prefix_hash(
            b_expanded.get("system"),
            b_expanded.get("tools"),
            b_expanded["messages"].as_array().unwrap(),
        );
        let a2_after_strip = ChatMessage::Assistant {
            content: "step2".into(),
            thinking: "t2".into(),
            tool_calls: vec![],
            anthropic: Some(AnthropicReplay {
                route: "a/opus".into(),
                blocks: vec![
                    json!({"type": "thinking", "thinking": "t2", "signature": "sig-2"}),
                    json!({"type": "text", "bytes": 5}),
                ],
                prefix_hash: Some(h2_after_strip),
            }),
            responses: None,
        };
        req_expanded.messages.push(a2_after_strip);
        let b_next = build_anthropic_messages_body(&req_expanded, 4096, false);
        assert!(
            !b_next["messages"][1]["content"]
                .to_string()
                .contains("sig-1")
        );
        assert_eq!(b_next["messages"][3]["content"][0]["signature"], "sig-2");

        // Mid-chain mutation (t1 changes after a1 matched) invalidates a2 AND strips earlier a1.
        let a2_orig = ChatMessage::Assistant {
            content: "step2".into(),
            thinking: "t2".into(),
            tool_calls: vec![],
            anthropic: Some(AnthropicReplay {
                route: "a/opus".into(),
                blocks: vec![
                    json!({"type": "thinking", "thinking": "t2", "signature": "sig-2-orig"}),
                    json!({"type": "text", "bytes": 5}),
                ],
                prefix_hash: Some(h2),
            }),
            responses: None,
        };
        let mut req_mutated = req0.clone();
        req_mutated.messages.extend([
            a1,
            ChatMessage::Tool {
                process: None,
                tool_call_id: "c1".into(),
                tool_name: "read".into(),
                content: "truncated".into(),
                is_error: false,
                images: Vec::new(),
            },
            a2_orig,
        ]);
        let b_mutated = build_anthropic_messages_body(&req_mutated, 4096, false);
        let rendered = b_mutated["messages"].to_string();
        assert!(
            !rendered.contains("sig-1") && !rendered.contains("sig-2-orig"),
            "{rendered}"
        );

        // Final-only Harness message does NOT start a new turn, so valid thinking survives.
        let mut req_final = req1;
        req_final.tool_choice = ToolChoice::None;
        req_final.messages.push(ChatMessage::Harness {
            content: "[Harness] Turn tool or time limit reached.".into(),
        });
        let b_final = build_anthropic_messages_body(&req_final, 4096, false);
        assert_eq!(b_final["messages"][1]["content"][0]["signature"], "sig-1");
    }

    #[test]
    fn usage_combines_base_and_cache_input_tokens() {
        let mut usage = None;
        apply_usage(
            &mut usage,
            &AnthropicUsage {
                input_tokens: Some(100),
                output_tokens: Some(1),
                cache_read_input_tokens: Some(400),
                cache_creation_input_tokens: Some(50),
            },
        );
        apply_usage(
            &mut usage,
            &AnthropicUsage {
                input_tokens: None,
                output_tokens: Some(42),
                cache_read_input_tokens: None,
                cache_creation_input_tokens: None,
            },
        );
        let u = usage.unwrap();
        assert_eq!(u.input_tokens, 550);
        assert_eq!(u.cached_tokens, 400);
        assert!(u.cached_tokens_reported);
        assert_eq!(u.output_tokens, 42);
    }
}
