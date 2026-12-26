//! Monotonic-clock request & concurrency telemetry across parent and subagents.
//!
//! Records every model request span (TTFT, duration, tokens, actor, effort)
//! with zero external I/O so each turn can report exact aggregate TPS, peak
//! stream concurrency, and critical-path visibility.

use serde_json::{Value, json};
use std::sync::{Arc, Mutex};
use std::time::Instant;

#[derive(Debug, Clone)]
pub struct RequestSpan {
    pub actor: String,
    pub model: String,
    pub effort: Option<String>,
    pub started_ms: u64,
    pub first_event_ms: Option<u64>,
    pub ended_ms: u64,
    pub input_tokens: u64,
    pub cached_tokens: u64,
    pub output_tokens: u64,
    pub tool_calls: usize,
}

#[derive(Debug)]
struct TelemetryInner {
    origin: Instant,
    turn_gen: u64,
    in_flight: usize,
    peak_concurrent: usize,
    spans: Vec<RequestSpan>,
}

impl Default for TelemetryInner {
    fn default() -> Self {
        Self {
            origin: Instant::now(),
            turn_gen: 0,
            in_flight: 0,
            peak_concurrent: 0,
            spans: Vec::new(),
        }
    }
}

#[derive(Clone, Debug)]
pub struct TelemetryHub {
    inner: Arc<Mutex<TelemetryInner>>,
}

impl Default for TelemetryHub {
    fn default() -> Self {
        Self::new()
    }
}

impl TelemetryHub {
    pub fn new() -> Self {
        Self {
            inner: Arc::new(Mutex::new(TelemetryInner::default())),
        }
    }

    /// Reset the turn origin & span buffer at the start of a root user turn.
    pub fn reset_turn(&self) {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        g.origin = Instant::now();
        g.turn_gen = g.turn_gen.wrapping_add(1);
        g.in_flight = 0;
        g.peak_concurrent = 0;
        g.spans.clear();
    }

    pub fn begin_span(&self, actor: String, model: String, effort: Option<String>) -> SpanGuard {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        g.in_flight = g.in_flight.saturating_add(1);
        if g.in_flight > g.peak_concurrent {
            g.peak_concurrent = g.in_flight;
        }
        let started_ms = g.origin.elapsed().as_millis() as u64;
        SpanGuard {
            hub: self.clone(),
            turn_gen: g.turn_gen,
            actor,
            model,
            effort,
            started_ms,
            first_event_ms: None,
            finished: false,
        }
    }

    /// Build a compact JSON summary for the `--json` `done` event.
    pub fn summary_json(&self) -> Option<Value> {
        let g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if g.spans.is_empty() {
            return None;
        }
        let wall_s = g.origin.elapsed().as_secs_f64();
        let total_requests = g.spans.len() as u64;
        let parent_requests = g.spans.iter().filter(|s| s.actor == "root").count() as u64;
        let subagent_requests = total_requests.saturating_sub(parent_requests);
        let total_input: u64 = g.spans.iter().map(|s| s.input_tokens).sum();
        let total_cached: u64 = g.spans.iter().map(|s| s.cached_tokens).sum();
        let total_output: u64 = g.spans.iter().map(|s| s.output_tokens).sum();
        let agg_tps = if wall_s > 0.0 {
            ((total_output as f64 / wall_s) * 10.0).round() / 10.0
        } else {
            0.0
        };
        let longest = g
            .spans
            .iter()
            .max_by_key(|s| s.ended_ms.saturating_sub(s.started_ms));
        let longest_json = longest.map(|s| {
            let ttft_ms = s.first_event_ms.map(|f| f.saturating_sub(s.started_ms));
            json!({
                "actor": s.actor,
                "model": s.model,
                "effort": s.effort,
                "duration_s": ((s.ended_ms.saturating_sub(s.started_ms) as f64 / 1000.0) * 100.0).round() / 100.0,
                "ttft_ms": ttft_ms,
                "output_tokens": s.output_tokens,
                "tool_calls": s.tool_calls,
            })
        });
        Some(json!({
            "wall_s": (wall_s * 100.0).round() / 100.0,
            "total_requests": total_requests,
            "parent_requests": parent_requests,
            "subagent_requests": subagent_requests,
            "total_input_tokens": total_input,
            "total_cached_tokens": total_cached,
            "total_output_tokens": total_output,
            "aggregate_tps": agg_tps,
            "peak_concurrent_streams": g.peak_concurrent,
            "longest_span": longest_json,
        }))
    }
}

pub struct SpanGuard {
    hub: TelemetryHub,
    turn_gen: u64,
    actor: String,
    model: String,
    effort: Option<String>,
    started_ms: u64,
    first_event_ms: Option<u64>,
    finished: bool,
}

impl SpanGuard {
    pub fn mark_first_event(&mut self) {
        if self.first_event_ms.is_none() {
            let g = self.hub.inner.lock().unwrap_or_else(|e| e.into_inner());
            if g.turn_gen == self.turn_gen {
                self.first_event_ms = Some(g.origin.elapsed().as_millis() as u64);
            }
        }
    }

    pub fn finish(
        mut self,
        input_tokens: u64,
        cached_tokens: u64,
        output_tokens: u64,
        tool_calls: usize,
    ) {
        self.finished = true;
        let mut g = self.hub.inner.lock().unwrap_or_else(|e| e.into_inner());
        if g.turn_gen != self.turn_gen {
            return;
        }
        g.in_flight = g.in_flight.saturating_sub(1);
        let ended_ms = g.origin.elapsed().as_millis() as u64;
        g.spans.push(RequestSpan {
            actor: self.actor.clone(),
            model: self.model.clone(),
            effort: self.effort.clone(),
            started_ms: self.started_ms,
            first_event_ms: self.first_event_ms,
            ended_ms,
            input_tokens,
            cached_tokens,
            output_tokens,
            tool_calls,
        });
    }
}

impl Drop for SpanGuard {
    fn drop(&mut self) {
        if !self.finished {
            let mut g = self.hub.inner.lock().unwrap_or_else(|e| e.into_inner());
            if g.turn_gen == self.turn_gen {
                g.in_flight = g.in_flight.saturating_sub(1);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn telemetry_tracks_concurrency_and_aggregates_spans() {
        let hub = TelemetryHub::new();
        let mut s1 = hub.begin_span("root".into(), "gpt-6.2-sol".into(), Some("medium".into()));
        let mut s2 = hub.begin_span("worker-a".into(), "gpt-6.2-sol".into(), Some("low".into()));
        s1.mark_first_event();
        s2.mark_first_event();
        s1.finish(1000, 500, 200, 1);
        s2.finish(800, 400, 300, 2);

        let summary = hub.summary_json().unwrap();
        assert_eq!(summary["total_requests"], 2);
        assert_eq!(summary["parent_requests"], 1);
        assert_eq!(summary["subagent_requests"], 1);
        assert_eq!(summary["total_output_tokens"], 500);
        assert_eq!(summary["peak_concurrent_streams"], 2);
    }

    #[test]
    fn reset_turn_ignores_stale_span_guards_from_prior_turn() {
        let hub = TelemetryHub::new();
        let stale_finish = hub.begin_span("root".into(), "gpt-6.2-sol".into(), None);
        let stale_drop = hub.begin_span("worker-a".into(), "gpt-6.2-sol".into(), None);

        hub.reset_turn();
        let active = hub.begin_span("root".into(), "gpt-6.2-sol".into(), None);

        // Prior-turn guards finishing or dropping must not pollute the new turn.
        stale_finish.finish(999, 0, 999, 5);
        drop(stale_drop);

        let concurrent = hub.begin_span("worker-b".into(), "gpt-6.2-sol".into(), None);
        active.finish(100, 50, 40, 1);
        concurrent.finish(80, 20, 30, 0);

        let summary = hub.summary_json().unwrap();
        assert_eq!(summary["total_requests"], 2);
        assert_eq!(summary["total_output_tokens"], 70);
        assert_eq!(summary["peak_concurrent_streams"], 2);
    }
}
