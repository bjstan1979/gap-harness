//! Client-side observations only. No response text, headers or IDs are logged.
use crate::provider::types::StreamEvent;
use serde_json::{Value, json};
use std::time::Instant;
use tokio::sync::mpsc;

pub(super) fn ping_enabled() -> bool {
    std::env::var("GAP_CODEX_PING").as_deref() == Ok("1")
}

pub(super) fn start(ping: bool) -> Option<Timing> {
    (ping || std::env::var("GAP_CODEX_TIMING").as_deref() == Ok("1"))
        .then(|| Timing::new(Instant::now()))
}

pub(super) struct Timing {
    start: Instant,
    fields: Value,
    previous: Option<(u64, &'static str)>,
    longest: u64,
    samples: Vec<Value>,
}

impl Timing {
    pub(super) fn new(start: Instant) -> Self {
        Self {
            start,
            fields: json!({}),
            previous: None,
            longest: 0,
            samples: Vec::new(),
        }
    }
    pub(super) fn ms(&self) -> u64 {
        self.start.elapsed().as_millis() as u64
    }
    pub(super) fn mark(&mut self, key: &str) {
        self.fields[key] = json!(self.ms());
    }
    pub(super) fn observe(&mut self, v: &Value) {
        self.observe_at(v, self.ms());
    }
    fn observe_at(&mut self, v: &Value, t: u64) {
        let ty = v["type"].as_str().unwrap_or("");
        let item = v.pointer("/item/type").and_then(Value::as_str);
        let phase = match ty {
            "response.created" => "created",
            "response.in_progress" => "in_progress",
            "response.completed" | "response.done" => "completed",
            "response.output_item.added" | "response.output_item.done" => match item {
                Some("reasoning") => "reasoning_item",
                Some("function_call" | "custom_tool_call") => "tool_item",
                Some("message") => "message_item",
                _ => "other",
            },
            "response.reasoning_text.delta" | "response.reasoning_summary_text.delta"
                if v["delta"].as_str().is_some_and(|s| !s.is_empty()) =>
            {
                "reasoning_delta"
            }
            "response.function_call_arguments.delta" | "response.custom_tool_call_input.delta"
                if v["delta"].as_str().is_some_and(|s| !s.is_empty()) =>
            {
                "tool_delta"
            }
            "response.output_text.delta" if v["delta"].as_str().is_some_and(|s| !s.is_empty()) => {
                "text_delta"
            }
            s if s.starts_with("response.reasoning") => "reasoning_event",
            _ => "other",
        };
        if self.previous.is_none() {
            self.fields["first_event_ms"] = json!(t);
        }
        if let Some((prev, from)) = self.previous {
            let gap = t.saturating_sub(prev);
            if gap > self.longest {
                self.longest = gap;
                self.fields["max_gap"] =
                    json!({"start_ms":prev,"end_ms":t,"ms":gap,"from":from,"to":phase});
            }
        }
        self.previous = Some((t, phase));
        if matches!(
            phase,
            "reasoning_item" | "reasoning_event" | "reasoning_delta"
        ) && self.fields["first_reasoning_ms"].is_null()
        {
            self.fields["first_reasoning_ms"] = json!(t);
        }
        let key = match phase {
            "created" => "created_ms",
            "in_progress" => "in_progress_ms",
            "completed" => "completed_ms",
            "reasoning_delta" => "first_reasoning_delta_ms",
            "tool_delta" => "first_tool_delta_ms",
            "text_delta" => "first_text_delta_ms",
            "tool_item" => "first_tool_item_ms",
            _ => return,
        };
        if self.fields[key].is_null() {
            self.fields[key] = json!(t);
        }
    }
    pub(super) fn ping(&mut self) -> usize {
        let i = self.samples.len();
        self.samples.push(json!({"at_ms":self.ms(),"rtt_ms":null}));
        i
    }
    pub(super) fn pong(&mut self, i: usize) {
        let now = self.ms();
        if let Some(s) = self.samples.get_mut(i)
            && s["rtt_ms"].is_null()
        {
            s["rtt_ms"] = json!(now.saturating_sub(s["at_ms"].as_u64().unwrap_or(now)));
        }
    }
    pub(super) fn emit(mut self, tx: &mpsc::UnboundedSender<StreamEvent>) {
        if !self.samples.is_empty() {
            self.fields["pings"] = Value::Array(self.samples);
        }
        let _ = tx.send(StreamEvent::CodexTiming(self.fields));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn gaps_exclude_connection_setup_and_ping_frames() {
        let mut t = Timing::new(Instant::now());
        t.observe_at(&json!({"type":"response.created"}), 200);
        t.observe_at(&json!({"type":"response.in_progress"}), 205);
        t.observe_at(
            &json!({"type":"response.output_item.added","item":{"type":"reasoning"}}),
            215,
        );
        let i = t.ping();
        t.pong(i);
        t.observe_at(
            &json!({"type":"response.reasoning_summary_text.delta","delta":"secret"}),
            3215,
        );
        t.observe_at(
            &json!({"type":"response.function_call_arguments.delta","delta":"a"}),
            3300,
        );
        t.observe_at(
            &json!({"type":"response.function_call_arguments.delta","delta":"b"}),
            3400,
        );
        t.observe_at(&json!({"type":"response.completed"}), 3500);
        let (tx, mut rx) = mpsc::unbounded_channel();
        t.emit(&tx);
        let StreamEvent::CodexTiming(v) = rx.try_recv().unwrap() else {
            panic!()
        };
        assert_eq!(v["created_ms"], 200);
        assert_eq!(v["in_progress_ms"], 205);
        assert_eq!(v["max_gap"]["ms"], 3000);
        assert_eq!(v["first_reasoning_ms"], 215);
        assert_eq!(v["first_reasoning_delta_ms"], 3215);
        assert_eq!(v["first_tool_delta_ms"], 3300);
        assert_eq!(v["completed_ms"], 3500);
        assert!(v["pings"][0]["rtt_ms"].is_number());
        assert!(!v.to_string().contains("secret"));
    }
}
