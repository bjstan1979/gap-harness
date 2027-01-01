//! A worker's interrupted verdict is provisional until the restart policy decides.
use super::{EXIT_CANCELLED, EXIT_INTERRUPTED, EXIT_TIMEOUT};
use crate::headless::line;
use serde_json::{Value, json};
use std::time::{Duration, Instant};
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::ChildStdout;

#[derive(Default)]
struct Turn {
    done: Option<Value>,
    telemetry: Option<Value>,
    usage: [u64; 4],
    restarts: u32,
    incomplete: bool,
    active: bool,
}

const COUNTERS: [&str; 4] = ["requests", "inputTokens", "outputTokens", "cachedTokens"];

pub(super) struct Stream {
    id: String,
    quiet: bool,
    stay: bool,
    announced: bool,
    started: Instant,
    turn: Turn,
}

impl Stream {
    pub(super) fn new(id: &str, quiet: bool, stay: bool) -> Self {
        Self {
            id: id.into(),
            quiet,
            stay,
            announced: false,
            started: Instant::now(),
            turn: Turn::default(),
        }
    }

    pub(super) async fn drain(&mut self, pipe: ChildStdout) -> std::io::Result<()> {
        let mut input = BufReader::new(pipe);
        let mut buf = Vec::new();
        loop {
            buf.clear();
            if input.read_until(b'\n', &mut buf).await? == 0 {
                break;
            }
            let Ok(event) = serde_json::from_slice::<Value>(&buf) else {
                // A killed worker can leave half a JSON line on the pipe.
                self.turn.incomplete = true;
                continue;
            };
            self.accept(event);
        }
        Ok(())
    }

    fn accept(&mut self, event: Value) {
        if event["type"] != "session" {
            if !self.turn.active && self.stay && self.turn.restarts == 0 {
                self.started = Instant::now();
            }
            self.turn.active = true;
        }
        match event["type"].as_str() {
            Some("session") => {
                if self.announced {
                    return;
                }
                self.announced = true;
                if let Some(id) = event["sessionId"].as_str() {
                    self.id = id.into();
                }
            }
            Some("usage" | "compaction_usage") => {
                // Keep the live counters even if the worker dies before done.
                let mut counted =
                    event["type"] == "compaction_usage" || event["cachedTokensReported"] == true;
                for (i, key) in COUNTERS.iter().enumerate().skip(1) {
                    let n = event[key].as_u64().unwrap_or_default();
                    self.turn.usage[i] += n;
                    counted |= n != 0;
                }
                self.turn.usage[0] += u64::from(counted);
            }
            Some("done") => {
                let mut done = event;
                if let Some(t) = done.as_object_mut().and_then(|o| o.remove("telemetry")) {
                    merge(&mut self.turn.telemetry, t);
                }
                let completed = done["status"] == "completed";
                self.turn.done = Some(done);
                if self.stay && completed {
                    self.emit(0);
                }
                return;
            }
            _ => {}
        }
        if !self.quiet {
            line(&event);
        }
    }

    pub(super) fn restart(&mut self, outage: bool, delay: Duration) {
        let previous = self.turn.done.take();
        self.turn.incomplete |= previous.is_none();
        self.turn.restarts += 1;
        if !self.quiet {
            let message = if outage {
                "Worker interrupted; resuming session"
            } else {
                "Worker exited unexpectedly; resuming session"
            };
            line(&json!({
                "type":"retry", "source":"supervisor", "attempt":self.turn.restarts,
                "delayMs":delay.as_millis(), "message":message,
                "reason":previous.as_ref().and_then(|v| v.get("error"))
            }));
        }
    }

    pub(super) fn finish(mut self, code: i32) {
        if self.stay && self.announced && !self.turn.active {
            return;
        }
        self.emit(code);
    }

    fn emit(&mut self, code: i32) {
        let turn = std::mem::take(&mut self.turn);
        let mut done = turn.done.unwrap_or_else(|| {
            json!({
                "type":"done", "sessionId":self.id, "status":"failed", "aborted":true,
                "text":"", "error":format!("Worker exited without a final result (exit {code})")
            })
        });
        if matches!(code, EXIT_CANCELLED | EXIT_INTERRUPTED | EXIT_TIMEOUT) {
            done["status"] = json!(if code == EXIT_CANCELLED {
                "cancelled"
            } else {
                "interrupted"
            });
            done["aborted"] = json!(true);
            done["text"] = json!("");
            if code == EXIT_TIMEOUT {
                done["error"] = json!("Supervisor timeout");
            }
        }
        let parent_usage = crate::provider::types::Usage {
            input_tokens: turn.usage[1],
            output_tokens: turn.usage[2],
            cached_tokens: turn.usage[3],
            cache_creation_input_tokens: 0,
            cached_tokens_reported: false,
        };
        done["usage"] = crate::headless::build_done_usage(
            &parent_usage,
            turn.usage[0],
            turn.telemetry.as_ref(),
        );
        if let Some(mut t) = turn.telemetry {
            if turn.restarts > 0 {
                let wall = self.started.elapsed().as_secs_f64();
                t["wall_s"] = json!((wall * 100.0).round() / 100.0);
                t["aggregate_tps"] = json!(
                    (t["total_output_tokens"].as_f64().unwrap_or_default() * 10.0 / wall).round()
                        / 10.0
                );
            }
            done["telemetry"] = t;
        }
        if turn.restarts > 0 || turn.incomplete {
            done["supervisor"] =
                json!({"restarts":turn.restarts,"metricsIncomplete":turn.incomplete});
        }
        line(&done);
    }
}

fn merge(total: &mut Option<Value>, next: Value) {
    let Some(t) = total else {
        *total = Some(next);
        return;
    };
    for key in ["cache_trace", "request_spans"] {
        if let Some(rows) = next[key].as_array() {
            if let Some(prev) = t[key].as_array_mut() {
                prev.extend_from_slice(rows);
            } else {
                t[key] = Value::Array(rows.clone());
            }
        }
    }
    for key in [
        "total_requests",
        "parent_requests",
        "parent_tool_requests",
        "parent_solo_requests",
        "parent_tool_calls",
        "shell_nonzero_exits",
        "edit_errors",
        "edit_verify_errors",
        "subagent_requests",
        "subagent_successful_requests",
        "subagent_input_tokens",
        "subagent_cached_tokens",
        "subagent_output_tokens",
        "total_input_tokens",
        "total_cached_tokens",
        "total_output_tokens",
    ] {
        t[key] =
            json!(t[key].as_u64().unwrap_or_default() + next[key].as_u64().unwrap_or_default());
    }
    if next["peak_concurrent_streams"].as_u64() > t["peak_concurrent_streams"].as_u64() {
        t["peak_concurrent_streams"] = next["peak_concurrent_streams"].clone();
    }
    if next["longest_span"]["duration_s"].as_f64() > t["longest_span"]["duration_s"].as_f64() {
        t["longest_span"] = next["longest_span"].clone();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counts_compaction_but_not_context_refresh_across_restarts() {
        let mut stream = Stream::new("s", true, false);
        stream.accept(
            json!({"type":"compaction_usage","inputTokens":80,"outputTokens":7,"cachedTokens":20}),
        );
        stream.accept(json!({"type":"usage","inputTokens":0,"outputTokens":0,"cachedTokens":0,"cachedTokensReported":false}));
        stream.accept(json!({"type":"done","status":"interrupted","telemetry":{
            "request_spans":[1,2,3],"total_requests":3,"peak_concurrent_streams":2,"longest_span":{"duration_s":10}
        }}));
        stream.restart(true, Duration::from_secs(2));
        assert!(stream.turn.done.is_none());
        stream.accept(json!({"type":"usage","inputTokens":50,"outputTokens":10,"cachedTokens":30}));
        stream.accept(json!({"type":"done","status":"completed","telemetry":{
            "request_spans":[4,5],"total_requests":2,"peak_concurrent_streams":1,"longest_span":{"duration_s":1}
        }}));
        assert_eq!(stream.turn.usage, [2, 130, 17, 50]);
        let metrics = stream.turn.telemetry.unwrap();
        assert_eq!(metrics["total_requests"], 5);
        assert_eq!(metrics["request_spans"], json!([1, 2, 3, 4, 5]));
        assert_eq!(metrics["peak_concurrent_streams"], 2);
        assert_eq!(metrics["longest_span"]["duration_s"], 10);
    }
}
