use super::catalog::normalize_reasoning_effort;
use super::is_terminal_rate_limit_error;
use crate::provider::types::{
    ChatMessage, ChatRequest, ImageAttachment, StreamEvent, ToolCall, Usage,
};
use crate::provider::{interrupted, is_transient_code, rejected};
use anyhow::{Result, bail};
use eventsource_stream::Eventsource;
use futures::StreamExt;
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use tokio::sync::mpsc;

fn image_part(img: &ImageAttachment) -> Value {
    json!({
        "type": "input_image",
        "detail": "auto",
        "image_url": format!("data:{};base64,{}", img.mime_type, img.data),
    })
}

pub(super) fn build_codex_responses_body(req: &ChatRequest) -> Value {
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
                ..
            } => {
                if !content.is_empty() {
                    input.push(json!({
                        "type": "message",
                        "role": "assistant",
                        "status": "completed",
                        "content": [{ "type": "output_text", "text": content }]
                    }));
                }
                for tc in tool_calls {
                    input.push(json!({
                        "type": "function_call",
                        "call_id": tc.id,
                        "name": tc.name,
                        "arguments": tc.arguments,
                    }));
                }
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
                    "type": "function_call_output",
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
        "text": { "verbosity": "low" },
        "include": ["reasoning.encrypted_content"],
    });
    if !req.session_id.is_empty() {
        body["prompt_cache_key"] = json!(req.session_id);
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
        let tools: Vec<Value> = req
            .tools
            .iter()
            .map(|t| {
                json!({
                    "type": "function",
                    "name": t.name,
                    "description": t.description,
                    "parameters": t.parameters,
                })
            })
            .collect();
        body["tools"] = json!(tools);
        body["tool_choice"] = json!(req.tool_choice.as_str());
        body["parallel_tool_calls"] = json!(true);
    }
    body
}

pub(super) async fn parse_responses_sse_stream(
    resp: reqwest::Response,
    tx: mpsc::UnboundedSender<StreamEvent>,
) -> Result<()> {
    let mut stream = resp.bytes_stream().eventsource();
    let mut call_meta: HashMap<String, (String, String, String)> = HashMap::new();
    let mut ready_emitted: HashSet<String> = HashSet::new();
    let mut stop_reason = "stop".to_string();
    let mut complete = false;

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
        let kind = v.get("type").and_then(|t| t.as_str()).unwrap_or("");
        match kind {
            "response.output_text.delta" => {
                if let Some(delta) = v.get("delta").and_then(|d| d.as_str()) {
                    if !delta.is_empty() {
                        let _ = tx.send(StreamEvent::TextDelta(delta.to_string()));
                    }
                }
            }
            "response.reasoning_summary_text.delta" => {
                if let Some(delta) = v.get("delta").and_then(|d| d.as_str()) {
                    if !delta.is_empty() {
                        let _ = tx.send(StreamEvent::ThinkingDelta(delta.to_string()));
                    }
                }
            }
            "response.output_item.added" => {
                if let Some(item) = v.get("item") {
                    if item.get("type").and_then(|t| t.as_str()) == Some("function_call") {
                        let item_id = item
                            .get("id")
                            .and_then(|x| x.as_str())
                            .unwrap_or("")
                            .to_string();
                        let call_id = item
                            .get("call_id")
                            .and_then(|x| x.as_str())
                            .unwrap_or(&item_id)
                            .to_string();
                        let name = item
                            .get("name")
                            .and_then(|x| x.as_str())
                            .unwrap_or("")
                            .to_string();
                        call_meta.insert(item_id, (call_id, name, String::new()));
                    }
                }
            }
            "response.function_call_arguments.delta" => {
                if let (Some(item_id), Some(delta)) = (
                    v.get("item_id").and_then(|x| x.as_str()),
                    v.get("delta").and_then(|x| x.as_str()),
                ) {
                    if let Some(entry) = call_meta.get_mut(item_id) {
                        entry.2.push_str(delta);
                    }
                }
            }
            "response.function_call_arguments.done" => {
                if let Some(item_id) = v.get("item_id").and_then(|x| x.as_str())
                    && let Some(entry) = call_meta.get_mut(item_id)
                {
                    if let Some(args) = v.get("arguments").and_then(|x| x.as_str()) {
                        entry.2 = args.to_string();
                    }
                    if !entry.1.is_empty() && ready_emitted.insert(item_id.to_string()) {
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
                    if item.get("type").and_then(|t| t.as_str()) == Some("function_call") {
                        let item_id = item.get("id").and_then(|x| x.as_str()).unwrap_or("");
                        if item.get("status").is_some_and(|s| s != "completed") {
                            return Err(rejected("a tool call was incomplete"));
                        }
                        let prev = call_meta.remove(item_id);
                        let call_id = item
                            .get("call_id")
                            .and_then(|x| x.as_str())
                            .map(|s| s.to_string())
                            .or_else(|| prev.as_ref().map(|p| p.0.clone()))
                            .unwrap_or_else(|| format!("call_{}", uuid::Uuid::new_v4().simple()));
                        let name = item
                            .get("name")
                            .and_then(|x| x.as_str())
                            .map(|s| s.to_string())
                            .or_else(|| prev.as_ref().map(|p| p.1.clone()))
                            .unwrap_or_default();
                        let args = item
                            .get("arguments")
                            .and_then(|x| x.as_str())
                            .map(|s| s.to_string())
                            .or_else(|| prev.map(|p| p.2))
                            .unwrap_or_default();
                        anyhow::ensure!(!name.is_empty(), "Missing function name");
                        stop_reason = "tool_calls".into();
                        let tc = ToolCall {
                            id: call_id,
                            name,
                            arguments: args,
                        };
                        if !item_id.is_empty() && ready_emitted.insert(item_id.to_string()) {
                            let _ = tx.send(StreamEvent::ToolCallReady(tc.clone()));
                        }
                        let _ = tx.send(StreamEvent::ToolCallDone(tc));
                    }
                }
            }
            "response.completed" => {
                if !call_meta.is_empty() {
                    return Err(interrupted("Unfinished Codex function call"));
                }
                if let Some(status) = v.pointer("/response/status").and_then(Value::as_str) {
                    anyhow::ensure!(status == "completed", "Codex response status: {status}");
                }
                if let Some(u) = v.pointer("/response/usage") {
                    let input_tokens = u.get("input_tokens").and_then(|x| x.as_u64()).unwrap_or(0);
                    let output_tokens =
                        u.get("output_tokens").and_then(|x| x.as_u64()).unwrap_or(0);
                    let cached_tokens = u
                        .pointer("/input_tokens_details/cached_tokens")
                        .and_then(|x| x.as_u64())
                        .unwrap_or(0);
                    let _ = tx.send(StreamEvent::Usage(Usage {
                        input_tokens,
                        output_tokens,
                        cached_tokens,
                    }));
                }
                complete = true;
                break;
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
                return Err(classify_codex_sse_error(&v));
            }
            _ => {}
        }
    }

    if !complete {
        return Err(interrupted("Codex stream closed before response.completed"));
    }
    let _ = tx.send(StreamEvent::Done { stop_reason });
    Ok(())
}

fn classify_codex_sse_error(v: &Value) -> anyhow::Error {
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
    // A bare `response.failed` with `error: null` / no message is usually a transient backend abort.
    if code_val.is_none() && v.get("type").and_then(Value::as_str) == Some("response.failed") {
        return interrupted(format!("Codex response failed without details: {snippet}"));
    }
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
        assert!(retryable(&err), "bare response.failed should retry: {err}");
        assert!(err.to_string().contains("response.failed"));
    }
}
