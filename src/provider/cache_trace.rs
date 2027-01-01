//! Local diagnostics only. Never include payloads, fingerprints or cache keys in telemetry.
use super::types::{ChatRequest, ProviderKind, Usage};
use serde_json::{Value, json};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::sync::Mutex;
use std::time::Instant;

fn fingerprint(v: impl Hash) -> u64 {
    let mut h = DefaultHasher::new();
    v.hash(&mut h);
    h.finish()
}

// serde_json::Value's Hash sorts object keys, hiding wire-order changes and
// allocating a temporary vector per object. Walk in insertion order instead.
struct Ordered<'a>(&'a Value);

impl Hash for Ordered<'_> {
    fn hash<H: Hasher>(&self, state: &mut H) {
        std::mem::discriminant(self.0).hash(state);
        match self.0 {
            Value::Object(map) => {
                map.len().hash(state);
                for (key, value) in map {
                    key.hash(state);
                    Ordered(value).hash(state);
                }
            }
            Value::Array(list) => {
                list.len().hash(state);
                for item in list {
                    Ordered(item).hash(state);
                }
            }
            scalar => scalar.hash(state),
        }
    }
}

struct Shape {
    route: u64,
    options: u64,
    system: u64,
    tools: u64,
    messages: Vec<u64>,
    reasoning_bytes: usize,
}

impl Shape {
    fn new(body: &Value) -> Self {
        let mut rows = body
            .get("input")
            .unwrap_or(&body["messages"])
            .as_array()
            .map(Vec::as_slice)
            .unwrap_or_default();
        let system = rows
            .first()
            .filter(|m| matches!(m["role"].as_str(), Some("system" | "developer")));
        if system.is_some() {
            rows = &rows[1..];
        }
        let reasoning_bytes = rows
            .iter()
            .map(|m| m["reasoning_content"].as_str().map_or(0, str::len))
            .sum();
        Self {
            route: fingerprint((&body["model"], &body["prompt_cache_key"])),
            options: fingerprint((
                Ordered(&body["reasoning"]),
                &body["reasoning_effort"],
                Ordered(&body["thinking"]),
            )),
            system: fingerprint((system.map(Ordered), Ordered(&body["instructions"]))),
            tools: fingerprint((
                Ordered(&body["tools"]),
                &body["tool_choice"],
                &body["parallel_tool_calls"],
            )),
            messages: rows.iter().map(Ordered).map(fingerprint).collect(),
            reasoning_bytes,
        }
    }
}

pub(crate) enum Kind {
    Step(u8),
    Summary,
}

pub(crate) struct Probe {
    shape: Mutex<Option<Shape>>,
    provider: ProviderKind,
    model: String,
    session: u64,
    kind: Kind,
    start: Instant,
}

impl Probe {
    pub fn new(req: &ChatRequest, provider: ProviderKind, kind: Kind) -> Self {
        Self {
            shape: Mutex::default(),
            provider,
            model: req.model.clone(),
            session: fingerprint(&req.session_id),
            kind,
            start: Instant::now(),
        }
    }

    pub fn observe(&self, body: &Value) {
        // A provider may rebuild its body on retry. Keep the last attempt only.
        *self.shape.lock().unwrap_or_else(|e| e.into_inner()) = Some(Shape::new(body));
    }
}

struct Previous {
    shape: Shape,
    input: u64,
    provider: ProviderKind,
    model: String,
    session: u64,
}

#[derive(Default)]
pub(crate) struct Tracker {
    previous: Option<Previous>,
    pub compacted: bool,
}

impl Tracker {
    pub fn configured() -> Option<Box<Self>> {
        (std::env::var_os("GAP_CACHE_TRACE").as_deref() == Some("1".as_ref())).then(Box::default)
    }

    pub fn record(
        &mut self,
        probe: &Probe,
        actor: &str,
        usage: &Usage,
        success: bool,
        first: Option<u64>,
        retries: usize,
    ) -> Value {
        let shape = probe.shape.lock().unwrap_or_else(|e| e.into_inner()).take();
        let Probe {
            provider,
            model,
            session,
            kind,
            start,
            ..
        } = probe;
        let summary = matches!(kind, Kind::Summary);
        let prev = self.previous.as_ref().filter(|_| !summary);
        let mut changes = Vec::new();
        let mut common = 0;
        if summary {
            changes.push("summary");
        } else if self.compacted {
            changes.push("compaction");
        }
        if matches!(kind, Kind::Step(1..)) {
            changes.push("reduction");
        }
        if let Some(s) = &shape {
            if let Some(p) = prev {
                if p.provider != *provider || &p.model != model {
                    changes.push("model");
                }
                if p.session != *session || p.shape.route != s.route {
                    changes.push("route");
                }
                if p.shape.options != s.options {
                    changes.push("options");
                }
                if p.shape.system != s.system {
                    changes.push("system");
                }
                if p.shape.tools != s.tools {
                    changes.push("tools");
                }
                common = p
                    .shape
                    .messages
                    .iter()
                    .zip(&s.messages)
                    .take_while(|(a, b)| a == b)
                    .count();
                if common < p.shape.messages.len() {
                    changes.push("history");
                }
            } else if !summary {
                changes.push("first");
            }
        } else {
            changes.push("no_body");
        }
        let mut row = json!({
            "actor":actor, "provider":provider.as_str(), "model":model,
            "changes":changes, "common_messages":common,
            "previous_messages":prev.map(|p|p.shape.messages.len()),
            "previous_input":prev.map(|p|p.input),
            "input":usage.input_tokens, "output":usage.output_tokens,
            "cached":usage.cached_tokens_reported.then_some(usage.cached_tokens),
            "success":success,"retries":retries,"ttft_ms":first,
            "elapsed_ms":start.elapsed().as_millis()
        });
        if let Some(s) = &shape
            && s.reasoning_bytes > 0
        {
            row["reasoning_bytes"] = json!(s.reasoning_bytes);
        }
        if !summary
            && success
            && let Some(shape) = shape
        {
            self.previous = Some(Previous {
                shape,
                input: usage.input_tokens,
                provider: *provider,
                model: model.clone(),
                session: *session,
            });
            self.compacted = false;
        }
        row
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::provider::types::ToolChoice;

    fn probe() -> Probe {
        Probe::new(
            &ChatRequest {
                session_id: "s".into(),
                prompt_cache_key: None,
                model: "m".into(),
                system_prompt: String::new(),
                messages: vec![],
                tools: vec![],
                tool_choice: ToolChoice::Auto,
                max_tokens: None,
                reasoning_effort: None,
            },
            ProviderKind::Codex,
            Kind::Step(0),
        )
    }

    #[test]
    fn wire_changes_are_local_and_failed_attempts_do_not_replace_history() {
        let mut t = Tracker::default();
        let mut body = json!({"input":[{"role":"developer","content":"hidden"},{"role":"user","content":"private"}],"tools":[{"name":"a"}]});
        let mut observe = |body: &Value, ok| {
            let p = probe();
            p.observe(body);
            let row = t.record(&p, "root", &Usage::default(), ok, None, 0);
            let encoded = row.to_string();
            assert!(!encoded.contains("hidden") && !encoded.contains("private"));
            assert!(row["cached"].is_null());
            row["changes"].clone()
        };
        assert_eq!(observe(&body, true), json!(["first"]));
        body["input"][1]["content"] = json!("replacement");
        assert_eq!(observe(&body, false), json!(["history"]));
        body["input"][1]["content"] = json!("private");
        body["input"]
            .as_array_mut()
            .unwrap()
            .push(json!({"role":"assistant"}));
        assert_eq!(observe(&body, true), json!([]));
        body["input"][0]["content"] = json!("updated");
        body["tools"][0]["name"] = json!("b");
        assert_eq!(observe(&body, true), json!(["system", "tools"]));
        body["input"][1] = json!({"content":"private","role":"user"});
        assert_eq!(observe(&body, true), json!(["history"]));
    }

    #[test]
    fn retry_uses_last_body_and_summary_has_an_independent_prefix() {
        let mut t = Tracker::default();
        let p = probe();
        let body =
            json!({"messages":[{"role":"system","content":"a"},{"role":"user","content":"b"}]});
        p.observe(&json!({"messages":[]}));
        p.observe(&body);
        let usage = Usage {
            input_tokens: 123,
            cache_creation_input_tokens: 0,
            cached_tokens_reported: true,
            ..Default::default()
        };
        let first = t.record(&p, "root", &usage, true, Some(1), 1);
        assert_eq!(first["cached"], 0);
        assert_eq!(first["retries"], 1);
        let mut summary = probe();
        summary.kind = Kind::Summary;
        summary.observe(&json!({"messages":[]}));
        let row = t.record(&summary, "root", &usage, true, None, 0);
        assert_eq!(row["changes"], json!(["summary"]));
        t.compacted = true;
        p.observe(&body);
        let row = t.record(&p, "root", &usage, true, None, 0);
        assert_eq!(row["changes"], json!(["compaction"]));
        assert_eq!(row["common_messages"], 1);
        assert_eq!(row["previous_input"], 123);
        assert!(row.get("reasoning_bytes").is_none());

        let with_reasoning = probe();
        with_reasoning.observe(&json!({
            "messages": [
                {"role": "assistant", "content": "", "reasoning_content": "thought"}
            ]
        }));
        let r = t.record(&with_reasoning, "root", &usage, true, None, 0);
        assert_eq!(r["reasoning_bytes"], 7);
    }
}
