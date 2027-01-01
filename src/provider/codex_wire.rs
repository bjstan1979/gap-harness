use super::catalog::normalize_reasoning_effort;
use super::is_terminal_rate_limit_error;
use crate::provider::types::{
    ChatMessage, ChatRequest, ImageAttachment, ResponsesReplay, ResponsesReplayItem, StreamEvent,
    ToolCall, Usage,
};
use crate::provider::{interrupted, is_transient_code, rejected};
use anyhow::{Result, bail};
use futures::StreamExt;
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use tokio::sync::mpsc;

pub(super) const OPENAI_PROMPT_CACHE_KEY_MAX_LEN: usize = 64;

pub(super) fn clamp_prompt_cache_key(key: &str) -> Option<String> {
    if key.is_empty() {
        return None;
    }
    let clamped: String = key.chars().take(OPENAI_PROMPT_CACHE_KEY_MAX_LEN).collect();
    (!clamped.is_empty()).then_some(clamped)
}

fn image_part(img: &ImageAttachment) -> Value {
    json!({
        "type": "input_image",
        "detail": "auto",
        "image_url": format!("data:{};base64,{}", img.mime_type, img.data),
    })
}

fn build_message_item(text: &str, id: Option<&str>, phase: Option<&str>) -> Value {
    let mut item = json!({
        "type": "message",
        "role": "assistant",
        "status": "completed",
        "content": [{ "type": "output_text", "text": text, "annotations": [] }],
    });
    if let Some(id) = id.filter(|s| !s.is_empty() && s.len() <= 64) {
        item["id"] = json!(id);
    }
    if let Some(phase) = phase.filter(|s| !s.is_empty()) {
        item["phase"] = json!(phase);
    }
    item
}

fn build_function_call_item(tc: &ToolCall, item_id: Option<&str>) -> Value {
    let mut item = json!({
        "type": "function_call",
        "call_id": tc.id,
        "name": tc.name,
        "arguments": tc.arguments,
        // Always replay "completed": from GPT-6.2 on, omitting `status` breaks
        // prefix matching against cached/continued responses (`prefix_mismatch`).
        "status": "completed",
    });
    if let Some(id) = item_id.filter(|s| s.starts_with("fc_") && s.len() <= 64) {
        item["id"] = json!(id);
    }
    item
}

/// Serializes an assistant message into OpenAI Responses input items, replaying
/// encrypted reasoning items and paired item IDs when produced by the same model.
pub(super) fn serialize_assistant_items(
    target_model: &str,
    content: &str,
    tool_calls: &[ToolCall],
    responses: Option<&ResponsesReplay>,
    raw_write: bool,
) -> Vec<Value> {
    let mut out = Vec::new();
    if let Some(replay) = responses
        && replay.model == target_model
        && !replay.items.is_empty()
    {
        let mut emitted_calls: HashSet<&str> = HashSet::new();
        let mut emitted_message = false;
        for entry in &replay.items {
            match entry {
                ResponsesReplayItem::Reasoning { item } => {
                    let has_encrypted = item
                        .get("encrypted_content")
                        .and_then(Value::as_str)
                        .is_some_and(|s| !s.is_empty());
                    let has_summary = item
                        .get("summary")
                        .and_then(Value::as_array)
                        .is_some_and(|a| !a.is_empty());
                    if has_encrypted || has_summary {
                        out.push(item.clone());
                    }
                }
                ResponsesReplayItem::Message { id, phase, text } => {
                    let body = text.as_deref().unwrap_or(content);
                    if !body.is_empty() {
                        emitted_message = true;
                        out.push(build_message_item(body, id.as_deref(), phase.as_deref()));
                    }
                }
                ResponsesReplayItem::FunctionCall {
                    call_id,
                    id,
                    raw_write: was_raw,
                } => {
                    if let Some(tc) = tool_calls.iter().find(|tc| tc.id == *call_id)
                        && emitted_calls.insert(tc.id.as_str())
                    {
                        if raw_write
                            && *was_raw
                            && let Some(item) = super::write::replay(tc, id.as_deref())
                        {
                            out.push(item);
                        } else {
                            out.push(build_function_call_item(tc, id.as_deref()));
                        }
                    }
                }
            }
        }
        if !emitted_message && !content.is_empty() {
            out.push(build_message_item(content, None, None));
        }
        for tc in tool_calls {
            if emitted_calls.insert(tc.id.as_str()) {
                out.push(build_function_call_item(tc, None));
            }
        }
        return out;
    }

    // Different model or legacy journal entry without Responses metadata: omit
    // foreign reasoning items and `fc_...` IDs to avoid pairing validation errors,
    // while still preserving `status: "completed"` on every function_call.
    if !content.is_empty() {
        out.push(build_message_item(content, None, None));
    }
    for tc in tool_calls {
        out.push(build_function_call_item(tc, None));
    }
    out
}

pub(super) fn build_codex_responses_body(req: &ChatRequest) -> Value {
    let raw_write = req.tools.iter().any(|t| t.name == "write")
        && !std::env::var("GAP_RAW_WRITE").is_ok_and(|s| s.trim() == "0");
    let mut raw_calls = HashSet::new();
    let mut input = Vec::new();
    if !req.system_prompt.is_empty() {
        input.push(json!({
            "role": "developer",
            "content": [{ "type": "input_text", "text": req.system_prompt }]
        }));
    }

    for m in &req.messages {
        match m {
            // Use an unprivileged protocol role only at the wire boundary.
            ChatMessage::Harness { content } => {
                input.push(
                    json!({ "role": "user", "content": [{"type": "input_text", "text": content}] }),
                );
            }
            ChatMessage::User { content, images } => {
                let mut parts = vec![json!({ "type": "input_text", "text": content })];
                parts.extend(images.iter().map(image_part));
                input.push(json!({ "role": "user", "content": parts }));
            }
            ChatMessage::Assistant {
                content,
                tool_calls,
                responses,
                ..
            } => {
                let items = serialize_assistant_items(
                    &req.model,
                    content,
                    tool_calls,
                    responses.as_ref(),
                    raw_write,
                );
                for item in &items {
                    if item["type"] == "custom_tool_call"
                        && let Some(id) = item["call_id"].as_str()
                    {
                        raw_calls.insert(id.to_owned());
                    }
                }
                input.extend(items);
            }
            ChatMessage::Tool {
                tool_call_id,
                content,
                images,
                ..
            } => {
                let output = if images.is_empty() {
                    json!(content)
                } else {
                    let mut parts = Vec::new();
                    if !content.trim().is_empty() {
                        parts.push(json!({ "type": "input_text", "text": content }));
                    }
                    parts.extend(images.iter().map(image_part));
                    json!(parts)
                };
                input.push(json!({
                    "type": if raw_calls.remove(tool_call_id) { "custom_tool_call_output" } else { "function_call_output" },
                    "call_id": tool_call_id,
                    "output": output,
                }));
            }
        }
    }

    let mut body = json!({
        "model": req.model,
        "store": false,
        "stream": true,
        "input": input,
        "include": ["reasoning.encrypted_content"],
    });
    if let Some(cache_key) = clamp_prompt_cache_key(req.effective_prompt_cache_key()) {
        body["prompt_cache_key"] = json!(cache_key);
    }
    if let Some(max_tokens) = req.max_tokens {
        body["max_output_tokens"] = json!(max_tokens.max(16));
    }
    if let Some(effort) = req
        .reasoning_effort
        .as_deref()
        .and_then(|e| normalize_reasoning_effort(&req.model, e))
    {
        body["reasoning"] = json!({ "effort": effort, "summary": "auto" });
    }
    if !req.tools.is_empty() {
        let mut tools: Vec<Value> = req
            .tools
            .iter()
            .filter(|t| !(raw_write && t.name == "write"))
            .map(|t| {
                // Keep optional parameters optional under Responses schema normalization.
                json!({
                    "strict": false,
                    "type": "function",
                    "name": t.name,
                    "description": t.description,
                    "parameters": t.parameters,
                })
            })
            .collect();
        if raw_write {
            tools.push(super::write::spec());
        }
        body["tools"] = json!(tools);
        body["tool_choice"] = json!(req.tool_choice.as_str());
        body["parallel_tool_calls"] = json!(true);
    }
    body
}

/// Completed stream metadata used by WebSocket continuation (`previous_response_id`).
#[derive(Debug, Clone)]
pub(super) struct CompletedCodexTurn {
    pub response_id: Option<String>,
    pub replayed_output_items: Vec<Value>,
}

/// Shared Responses API event state machine consumed by both HTTP SSE and WebSocket transports.
pub(super) struct CodexStreamState {
    model: String,
    response_id: Option<String>,
    call_meta: HashMap<String, (String, String, String)>,
    ready_emitted: HashSet<String>,
    replay_items: Vec<ResponsesReplayItem>,
    text_buf: String,
    completed_calls: Vec<ToolCall>,
    stop_reason: String,
    complete: bool,
    emitted_thinking: bool,
    tool_delta_seen: bool,
    started: bool,
    raw_write: bool,
}

impl CodexStreamState {
    pub(super) fn new(model: impl Into<String>, raw_write: bool) -> Self {
        Self {
            model: model.into(),
            response_id: None,
            call_meta: HashMap::new(),
            ready_emitted: HashSet::new(),
            replay_items: Vec::new(),
            text_buf: String::new(),
            completed_calls: Vec::new(),
            stop_reason: "stop".to_string(),
            complete: false,
            emitted_thinking: false,
            tool_delta_seen: false,
            started: false,
            raw_write,
        }
    }

    /// Processes a single parsed Responses JSON event. Returns `Ok(true)` when the
    /// stream reached a terminal completion event (`response.completed` / `response.done`).
    pub(super) fn handle_event(
        &mut self,
        v: &Value,
        tx: &mpsc::UnboundedSender<StreamEvent>,
    ) -> Result<bool> {
        let kind = v.get("type").and_then(Value::as_str).unwrap_or("");
        // Only a rejection before any output may restart the request.
        if !self.started
            && matches!(kind, "error" | "response.failed")
            && super::verbosity_refused(v)
        {
            return Err(classify_codex_sse_error(v).context(super::VerbosityRefused));
        }
        self.started |= !matches!(kind, "response.created" | "response.in_progress");
        match kind {
            "response.created" | "response.in_progress" => {
                if let Some(id) = v
                    .pointer("/response/id")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                {
                    self.response_id = Some(id.to_owned());
                }
            }
            "response.output_text.delta" => {
                if let Some(delta) = v.get("delta").and_then(Value::as_str)
                    && !delta.is_empty()
                {
                    self.text_buf.push_str(delta);
                    let _ = tx.send(StreamEvent::TextDelta(delta.to_string()));
                }
            }
            "response.reasoning_summary_text.delta" | "response.reasoning_text.delta" => {
                if let Some(delta) = v.get("delta").and_then(Value::as_str)
                    && !delta.is_empty()
                {
                    self.emitted_thinking = true;
                    let _ = tx.send(StreamEvent::ThinkingDelta(delta.to_string()));
                }
            }
            "response.reasoning_summary_part.done" => {
                if self.emitted_thinking {
                    let _ = tx.send(StreamEvent::ThinkingDelta("\n\n".to_string()));
                }
            }
            "response.output_item.added" => {
                if let Some(item) = v.get("item")
                    && item.get("type").and_then(Value::as_str) == Some("function_call")
                {
                    let item_id = item
                        .get("id")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string();
                    let call_id = item
                        .get("call_id")
                        .and_then(Value::as_str)
                        .unwrap_or(&item_id)
                        .to_string();
                    let name = item
                        .get("name")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string();
                    self.call_meta
                        .insert(item_id, (call_id, name, String::new()));
                }
            }
            "response.custom_tool_call_input.delta" if self.raw_write => {
                if !self.tool_delta_seen && v["delta"].as_str().is_some_and(|d| !d.is_empty()) {
                    self.tool_delta_seen = true;
                    let _ = tx.send(StreamEvent::FirstToolDelta);
                }
            }
            "response.function_call_arguments.delta" => {
                if !self.tool_delta_seen && v["delta"].as_str().is_some_and(|d| !d.is_empty()) {
                    self.tool_delta_seen = true;
                    let _ = tx.send(StreamEvent::FirstToolDelta);
                }
                if let (Some(item_id), Some(delta)) = (
                    v.get("item_id").and_then(Value::as_str),
                    v.get("delta").and_then(Value::as_str),
                ) && let Some(entry) = self.call_meta.get_mut(item_id)
                {
                    entry.2.push_str(delta);
                }
            }
            "response.function_call_arguments.done" => {
                if let Some(item_id) = v.get("item_id").and_then(Value::as_str)
                    && let Some(entry) = self.call_meta.get_mut(item_id)
                {
                    if let Some(args) = v.get("arguments").and_then(Value::as_str) {
                        entry.2 = args.to_string();
                    }
                    if !entry.1.is_empty() && self.ready_emitted.insert(item_id.to_string()) {
                        let _ = tx.send(StreamEvent::ToolCallReady(ToolCall {
                            id: entry.0.clone(),
                            name: entry.1.clone(),
                            arguments: entry.2.clone(),
                        }));
                    }
                }
            }
            "response.output_item.done" => {
                if let Some(item) = v.get("item") {
                    match item.get("type").and_then(Value::as_str) {
                        Some("reasoning") => {
                            self.replay_items
                                .push(ResponsesReplayItem::Reasoning { item: item.clone() });
                        }
                        Some("message") => {
                            let id = item
                                .get("id")
                                .and_then(Value::as_str)
                                .filter(|s| !s.is_empty())
                                .map(str::to_owned);
                            let phase = item
                                .get("phase")
                                .and_then(Value::as_str)
                                .filter(|s| !s.is_empty())
                                .map(str::to_owned);
                            let text = extract_message_text(item);
                            self.replay_items.push(ResponsesReplayItem::Message {
                                id,
                                phase,
                                text: (!text.is_empty()).then_some(text),
                            });
                        }
                        Some(kind @ ("function_call" | "custom_tool_call")) => {
                            let raw = kind == "custom_tool_call";
                            let item_id = item.get("id").and_then(Value::as_str).unwrap_or("");
                            if item.get("status").is_some_and(|s| s != "completed") {
                                return Err(rejected("a tool call was incomplete"));
                            }
                            let prev = self.call_meta.remove(item_id);
                            let call_id = item
                                .get("call_id")
                                .and_then(Value::as_str)
                                .map(str::to_string)
                                .or_else(|| prev.as_ref().map(|p| p.0.clone()))
                                .unwrap_or_else(|| {
                                    format!("call_{}", uuid::Uuid::new_v4().simple())
                                });
                            let name = item
                                .get("name")
                                .and_then(Value::as_str)
                                .map(str::to_string)
                                .or_else(|| prev.as_ref().map(|p| p.1.clone()))
                                .unwrap_or_default();
                            let args = item
                                .get("arguments")
                                .and_then(Value::as_str)
                                .map(str::to_string)
                                .or_else(|| prev.map(|p| p.2))
                                .unwrap_or_default();
                            anyhow::ensure!(!name.is_empty(), "Missing function name");
                            self.stop_reason = "tool_calls".into();
                            anyhow::ensure!(
                                raw || !self.raw_write || name != "write",
                                "Expected custom write, not a JSON function call"
                            );
                            let tc = if raw {
                                anyhow::ensure!(
                                    self.raw_write && name == "write",
                                    "Unadvertised custom tool: {name}"
                                );
                                anyhow::ensure!(
                                    item["status"] == "completed"
                                        && !call_id.is_empty()
                                        && item["call_id"].is_string(),
                                    "Incomplete write call"
                                );
                                let input = item["input"]
                                    .as_str()
                                    .ok_or_else(|| anyhow::anyhow!("Missing write input"))?;
                                ToolCall {
                                    id: call_id.clone(),
                                    name: "write".into(),
                                    arguments: super::write::arguments(input)?,
                                }
                            } else {
                                ToolCall {
                                    id: call_id.clone(),
                                    name,
                                    arguments: args,
                                }
                            };
                            self.replay_items.push(ResponsesReplayItem::FunctionCall {
                                raw_write: raw,
                                call_id,
                                id: (!item_id.is_empty()).then(|| item_id.to_owned()),
                            });
                            self.completed_calls.push(tc.clone());
                            if !item_id.is_empty() && self.ready_emitted.insert(item_id.to_string())
                            {
                                let _ = tx.send(StreamEvent::ToolCallReady(tc.clone()));
                            }
                            let _ = tx.send(StreamEvent::ToolCallDone(tc));
                        }
                        _ => {}
                    }
                }
            }
            "response.completed" | "response.done" => {
                if !self.call_meta.is_empty() {
                    return Err(interrupted("Unfinished Codex function call"));
                }
                if let Some(status) = v.pointer("/response/status").and_then(Value::as_str) {
                    anyhow::ensure!(status == "completed", "Codex response status: {status}");
                }
                if let Some(id) = v
                    .pointer("/response/id")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                {
                    self.response_id = Some(id.to_owned());
                }
                if let Some(output) = v.pointer("/response/output").and_then(Value::as_array) {
                    backfill_reasoning_items(&mut self.replay_items, output);
                }
                if let Some(u) = v.pointer("/response/usage") {
                    if let Some(n) = u
                        .pointer("/output_tokens_details/reasoning_tokens")
                        .and_then(Value::as_u64)
                    {
                        let _ = tx.send(StreamEvent::ReasoningTokens(n));
                    }
                    let input_tokens = u.get("input_tokens").and_then(Value::as_u64).unwrap_or(0);
                    let output_tokens = u.get("output_tokens").and_then(Value::as_u64).unwrap_or(0);
                    let cached_tokens = u
                        .pointer("/input_tokens_details/cached_tokens")
                        .and_then(Value::as_u64);
                    let _ = tx.send(StreamEvent::Usage(Usage {
                        input_tokens,
                        output_tokens,
                        cached_tokens: cached_tokens.unwrap_or(0),
                        cache_creation_input_tokens: 0,
                        cached_tokens_reported: cached_tokens.is_some(),
                    }));
                }
                self.complete = true;
                return Ok(true);
            }
            "response.incomplete" => {
                let reason = v
                    .pointer("/response/incomplete_details/reason")
                    .and_then(Value::as_str)
                    .unwrap_or("unknown");
                if reason == "max_output_tokens" {
                    return Err(rejected("it was cut off by the output limit"));
                }
                bail!("Codex response incomplete: {reason}");
            }
            "error" | "response.failed" => {
                return Err(classify_codex_sse_error(v));
            }
            _ => {}
        }
        Ok(false)
    }

    pub(super) fn finish(
        mut self,
        tx: &mpsc::UnboundedSender<StreamEvent>,
        incomplete_msg: &str,
    ) -> Result<CompletedCodexTurn> {
        if !self.complete {
            return Err(interrupted(incomplete_msg));
        }
        compact_replay_message_text(&mut self.replay_items, &self.text_buf);
        let replay = (!self.replay_items.is_empty()).then(|| ResponsesReplay {
            model: self.model.clone(),
            response_id: self.response_id.clone(),
            items: self.replay_items,
        });
        let replayed_output_items = serialize_assistant_items(
            &self.model,
            &self.text_buf,
            &self.completed_calls,
            replay.as_ref(),
            self.raw_write,
        );
        if let Some(replay) = replay {
            let _ = tx.send(StreamEvent::ResponsesReplay(replay));
        }
        let _ = tx.send(StreamEvent::Done {
            stop_reason: self.stop_reason,
        });
        Ok(CompletedCodexTurn {
            response_id: self.response_id,
            replayed_output_items,
        })
    }
}

fn extract_message_text(item: &Value) -> String {
    let mut out = String::new();
    if let Some(parts) = item.get("content").and_then(Value::as_array) {
        for part in parts {
            let piece = match part.get("type").and_then(Value::as_str) {
                Some("output_text") => part.get("text").and_then(Value::as_str),
                Some("refusal") => part.get("refusal").and_then(Value::as_str),
                _ => None,
            };
            if let Some(s) = piece {
                out.push_str(s);
            }
        }
    }
    out
}

/// Backfill `encrypted_content` (or missing reasoning items) from `response.completed.response.output`.
/// Some gateways omit `encrypted_content` in `response.output_item.done` and only send it at completion.
fn backfill_reasoning_items(
    replay_items: &mut Vec<ResponsesReplayItem>,
    response_output: &[Value],
) {
    let mut matched_ids: HashSet<String> = HashSet::new();
    for entry in replay_items.iter_mut() {
        let ResponsesReplayItem::Reasoning { item } = entry else {
            continue;
        };
        let Some(id) = item.get("id").and_then(Value::as_str) else {
            continue;
        };
        matched_ids.insert(id.to_owned());
        let has_enc = item
            .get("encrypted_content")
            .and_then(Value::as_str)
            .is_some_and(|s| !s.is_empty());
        if has_enc {
            continue;
        }
        if let Some(final_item) = response_output.iter().find(|cand| {
            cand.get("type").and_then(Value::as_str) == Some("reasoning")
                && cand.get("id").and_then(Value::as_str) == Some(id)
        }) && let Some(enc) = final_item
            .get("encrypted_content")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            && let Some(obj) = item.as_object_mut()
        {
            obj.insert("encrypted_content".into(), json!(enc));
        }
    }
    // If the server only surfaced reasoning items inside `response.completed.response.output`,
    // prepend them before subsequent output items so stateless replay still preserves them.
    let missing: Vec<ResponsesReplayItem> = response_output
        .iter()
        .filter(|cand| cand.get("type").and_then(Value::as_str) == Some("reasoning"))
        .filter(|cand| {
            cand.get("id")
                .and_then(Value::as_str)
                .is_none_or(|id| !matched_ids.contains(id))
        })
        .filter(|cand| {
            cand.get("encrypted_content")
                .and_then(Value::as_str)
                .is_some_and(|s| !s.is_empty())
        })
        .cloned()
        .map(|item| ResponsesReplayItem::Reasoning { item })
        .collect();
    if !missing.is_empty() {
        replay_items.splice(0..0, missing);
    }
}

/// Avoid duplicating message text in the journal when a single message item matches `content`.
fn compact_replay_message_text(items: &mut [ResponsesReplayItem], combined_text: &str) {
    let msg_count = items
        .iter()
        .filter(|i| matches!(i, ResponsesReplayItem::Message { .. }))
        .count();
    if msg_count == 1 {
        for item in items.iter_mut() {
            if let ResponsesReplayItem::Message { text, .. } = item
                && text.as_deref() == Some(combined_text)
            {
                *text = None;
            }
        }
    }
}

pub(super) async fn parse_responses_sse_stream(
    model: &str,
    resp: reqwest::Response,
    tx: mpsc::UnboundedSender<StreamEvent>,
    mut timing: Option<super::timing::Timing>,
    raw_write: bool,
) -> Result<CompletedCodexTurn> {
    if let Some(t) = &mut timing {
        t.mark("headers_ms");
    }
    let mut stream = crate::provider::sse::events(resp.bytes_stream().boxed());
    let mut state = CodexStreamState::new(model, raw_write);

    while let Some(ev) = stream.next().await {
        let ev = match ev {
            Ok(e) => e,
            Err(e) => {
                let msg = format!("Codex SSE stream error: {e}");
                return Err(interrupted(msg));
            }
        };
        let data = ev.data.trim();
        if data.is_empty() || data == "[DONE]" {
            continue;
        }
        let v = serde_json::from_str::<Value>(data)
            .map_err(|_| interrupted("Malformed Codex event"))?;
        if let Some(t) = &mut timing {
            t.observe(&v);
        }
        if state.handle_event(&v, &tx)? {
            break;
        }
    }

    if let Some(t) = timing {
        t.emit(&tx);
    }
    state.finish(&tx, "Codex stream closed before response.completed")
}

pub(super) fn extract_codex_error_code(v: &Value) -> Option<&str> {
    let err_obj = v
        .pointer("/response/error")
        .filter(|x| !x.is_null())
        .or_else(|| v.get("error").filter(|x| !x.is_null()));
    err_obj
        .and_then(|e| e.get("code").and_then(Value::as_str))
        .or_else(|| err_obj.and_then(|e| e.get("type").and_then(Value::as_str)))
        .or_else(|| v.get("code").and_then(Value::as_str))
}

pub(super) fn classify_codex_sse_error(v: &Value) -> anyhow::Error {
    let err_obj = v
        .pointer("/response/error")
        .filter(|x| !x.is_null())
        .or_else(|| v.get("error").filter(|x| !x.is_null()));

    let msg_opt = err_obj
        .and_then(|e| e.get("message").and_then(Value::as_str))
        .or_else(|| v.get("message").and_then(Value::as_str))
        .or_else(|| {
            v.pointer("/response/incomplete_details/reason")
                .and_then(Value::as_str)
        })
        .map(str::trim)
        .filter(|s| !s.is_empty());

    let code_val = err_obj
        .and_then(|e| e.get("code").filter(|x| !x.is_null()))
        .or_else(|| err_obj.and_then(|e| e.get("type").filter(|x| !x.is_null())))
        .or_else(|| v.get("code").filter(|x| !x.is_null()))
        .or_else(|| {
            v.get("error")
                .and_then(Value::as_str)
                .map(|_| v.get("error").unwrap())
        });

    let code_str = code_val
        .map(|c| match c {
            Value::String(s) => s.clone(),
            other => other.to_string(),
        })
        .unwrap_or_else(|| "unknown".into());

    let raw_check = format!("{code_str} {}", msg_opt.unwrap_or_default());
    let is_transient =
        code_val.is_some_and(is_transient_code) && !is_terminal_rate_limit_error(&raw_check);

    if is_transient {
        let msg = msg_opt
            .map(str::to_owned)
            .unwrap_or_else(|| format!("Codex stream transient error ({code_str})"));
        return interrupted(msg);
    }

    if let Some(msg) = msg_opt {
        return anyhow::anyhow!("Codex response failed ({code_str}): {msg}");
    }

    let snippet: String = v.to_string().chars().take(320).collect();
    anyhow::anyhow!("Codex response failed ({code_str}): {snippet}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::provider::retryable;
    use serde_json::json;

    #[test]
    fn classifies_nested_sse_error_as_retryable_or_terminal() {
        let transient = json!({
            "type": "error",
            "error": {
                "type": "server_error",
                "code": "server_error",
                "message": "An error occurred while processing your request."
            }
        });
        let err = classify_codex_sse_error(&transient);
        assert!(retryable(&err), "nested server_error should retry: {err}");

        let quota = json!({
            "type": "error",
            "error": {
                "type": "usage_limit_reached",
                "code": "rate_limit_exceeded",
                "message": "The usage limit has been reached"
            }
        });
        let err = classify_codex_sse_error(&quota);
        assert!(
            !retryable(&err),
            "usage_limit_reached must not retry: {err}"
        );
        assert!(err.to_string().contains("The usage limit has been reached"));

        let bare_failed = json!({
            "type": "response.failed",
            "response": { "status": "failed", "error": null }
        });
        let err = classify_codex_sse_error(&bare_failed);
        assert!(
            !retryable(&err),
            "bare response.failed stays terminal: {err}"
        );
        assert!(err.to_string().contains("response.failed"));
    }

    #[test]
    fn clamps_prompt_cache_key_to_64_chars() {
        assert_eq!(clamp_prompt_cache_key(""), None);
        let long = "a".repeat(80);
        assert_eq!(clamp_prompt_cache_key(&long).unwrap().len(), 64);
    }

    #[test]
    fn prompt_cache_key_override_takes_precedence_over_session_id() {
        let req = ChatRequest {
            session_id: "worker-1-abcd".into(),
            prompt_cache_key: Some("parent-sess-worker".into()),
            model: "gpt-6.2-sol".into(),
            system_prompt: "sys".into(),
            messages: vec![ChatMessage::user("hi")],
            tools: Vec::new(),
            tool_choice: crate::provider::types::ToolChoice::Auto,
            max_tokens: None,
            reasoning_effort: None,
        };
        let body = build_codex_responses_body(&req);
        assert_eq!(body["prompt_cache_key"], "parent-sess-worker");
    }

    #[test]
    fn replays_reasoning_and_completed_function_calls_for_same_model_only() {
        let reasoning_item = json!({
            "type": "reasoning",
            "id": "rs_123",
            "summary": [{"type": "summary_text", "text": "**Planning**"}],
            "encrypted_content": "gAAAA_test_cipher"
        });
        let replay = ResponsesReplay {
            model: "gpt-6.2-sol".into(),
            response_id: Some("resp_1".into()),
            items: vec![
                ResponsesReplayItem::Reasoning {
                    item: reasoning_item.clone(),
                },
                ResponsesReplayItem::Message {
                    id: Some("msg_1".into()),
                    phase: Some("commentary".into()),
                    text: None,
                },
                ResponsesReplayItem::FunctionCall {
                    call_id: "call_1".into(),
                    id: Some("fc_1".into()),
                    raw_write: false,
                },
            ],
        };
        let calls = vec![ToolCall {
            id: "call_1".into(),
            name: "read".into(),
            arguments: r#"{"path":"a.rs"}"#.into(),
        }];

        // Same model preserves reasoning item, message id/phase, and fc_1 + status=completed
        let same =
            serialize_assistant_items("gpt-6.2-sol", "Checking a.rs", &calls, Some(&replay), false);
        assert_eq!(same.len(), 3);
        assert_eq!(same[0], reasoning_item);
        assert_eq!(same[1]["type"], "message");
        assert_eq!(same[1]["id"], "msg_1");
        assert_eq!(same[1]["phase"], "commentary");
        assert_eq!(same[1]["status"], "completed");
        assert_eq!(same[2]["type"], "function_call");
        assert_eq!(same[2]["id"], "fc_1");
        assert_eq!(same[2]["call_id"], "call_1");
        assert_eq!(same[2]["status"], "completed");

        // Different model omits foreign reasoning item and fc_1 id, but keeps status=completed
        let diff = serialize_assistant_items(
            "gpt-6.3-astra",
            "Checking a.rs",
            &calls,
            Some(&replay),
            false,
        );
        assert_eq!(diff.len(), 2);
        assert_eq!(diff[0]["type"], "message");
        assert!(diff[0].get("id").is_none());
        assert_eq!(diff[1]["type"], "function_call");
        assert!(diff[1].get("id").is_none());
        assert_eq!(diff[1]["status"], "completed");
    }

    #[test]
    fn stream_state_captures_backfills_encrypted_content_and_accepts_response_done() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let mut state = CodexStreamState::new("gpt-6.2-sol", false);
        assert!(
            !state
                .handle_event(
                    &json!({"type": "response.created", "response": {"id": "resp_42"}}),
                    &tx
                )
                .unwrap()
        );
        // Output item done omits encrypted_content initially (gateway behavior)
        assert!(
            !state
                .handle_event(
                    &json!({
                        "type": "response.output_item.done",
                        "item": {
                            "type": "reasoning",
                            "id": "rs_42",
                            "summary": [{"type": "summary_text", "text": "**Step**"}]
                        }
                    }),
                    &tx
                )
                .unwrap()
        );
        assert!(
            !state
                .handle_event(
                    &json!({
                        "type": "response.output_item.done",
                        "item": {
                            "type": "function_call",
                            "id": "fc_42",
                            "call_id": "call_42",
                            "name": "read",
                            "arguments": r#"{"path":"x.rs"}"#,
                            "status": "completed"
                        }
                    }),
                    &tx
                )
                .unwrap()
        );
        // response.done backfills encrypted_content from response.output
        assert!(
            state
                .handle_event(
                    &json!({
                        "type": "response.done",
                        "response": {
                            "id": "resp_42",
                            "status": "completed",
                            "output": [{
                                "type": "reasoning",
                                "id": "rs_42",
                                "summary": [{"type": "summary_text", "text": "**Step**"}],
                                "encrypted_content": "gAAAA_backfilled"
                            }],
                            "usage": {
                                "input_tokens": 100,
                                "output_tokens": 20,
                                "input_tokens_details": {"cached_tokens": 80}
                            }
                        }
                    }),
                    &tx
                )
                .unwrap()
        );

        let completed = state.finish(&tx, "incomplete").unwrap();
        assert_eq!(completed.response_id.as_deref(), Some("resp_42"));
        assert_eq!(completed.replayed_output_items.len(), 2);
        assert_eq!(
            completed.replayed_output_items[0]["encrypted_content"],
            "gAAAA_backfilled"
        );
        assert_eq!(completed.replayed_output_items[1]["status"], "completed");

        let mut saw_replay = None;
        while let Ok(ev) = rx.try_recv() {
            if let StreamEvent::ResponsesReplay(r) = ev {
                saw_replay = Some(r);
            }
        }
        let replay = saw_replay.expect("ResponsesReplay emitted");
        assert_eq!(replay.model, "gpt-6.2-sol");
        assert_eq!(replay.response_id.as_deref(), Some("resp_42"));
        match &replay.items[0] {
            ResponsesReplayItem::Reasoning { item } => {
                assert_eq!(item["encrypted_content"], "gAAAA_backfilled");
            }
            other => panic!("expected reasoning item, got {other:?}"),
        }
    }
}
