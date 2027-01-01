//! Monotonic-clock request & concurrency telemetry across parent and subagents.
//!
//! Records every model request span (TTFT, duration, tokens, actor, effort)
//! with zero external I/O so each turn can report exact aggregate TPS, peak
//! stream concurrency, and critical-path visibility.

use crate::provider::timing::Attempt;
use serde_json::{Value, json};
use std::sync::{Arc, Mutex};
use std::time::Instant;

#[derive(Debug, Clone)]
pub struct RequestSpan {
    pub transport: Option<&'static str>,
    pub codex_timing: Option<Value>,
    pub ws_delta: Option<bool>,
    pub reasoning_tokens: Option<u64>,
    pub actor: String,
    is_subagent: bool,
    succeeded: bool,
    pub model: String,
    pub effort: Option<String>,
    pub started_ms: u64,
    pub first_event_ms: Option<u64>,
    pub ended_ms: u64,
    pub input_tokens: u64,
    pub cached_tokens: u64,
    pub cache_creation_input_tokens: u64,
    pub output_tokens: u64,
    pub tool_calls: usize,
    pub retries: u32,
    pub last_retry: Option<String>,
    attempts: Vec<Attempt>,
}

impl RequestSpan {
    fn summary(&self) -> Value {
        let mut row = json!({
            "actor": self.actor,
            "is_subagent": self.is_subagent,
            "succeeded": self.succeeded,
            "model": self.model,
            "effort": self.effort,
            "started_ms": self.started_ms,
            "duration_ms": self.ended_ms.saturating_sub(self.started_ms),
            "ttft_ms": self.first_event_ms.map(|t| t.saturating_sub(self.started_ms)),
            "transport": self.transport,
            "ws_delta": self.ws_delta,
            "reasoning_tokens": self.reasoning_tokens,
            "input_tokens": self.input_tokens,
            "cached_tokens": self.cached_tokens,
            "cache_creation_input_tokens":self.cache_creation_input_tokens,
            "output_tokens": self.output_tokens,
            "tool_calls": self.tool_calls,
            "retries": self.retries,
        });
        if !self.attempts.is_empty() {
            let success = self.attempts.last().filter(|a| a.error.is_none());
            let first = success.and_then(|a| a.first_event_ms);
            let generation = success.and_then(|a| first.map(|ms| a.duration_ms.saturating_sub(ms)));
            let connections = self.attempts.iter().flat_map(|a| &a.connections);
            let mut handshakes = connections.clone().filter_map(|c| c.tls_ms).peekable();
            let tls_ms = handshakes.peek().is_some().then(|| handshakes.sum::<u64>());
            let connect_ms = connections
                .clone()
                .next()
                .is_some()
                .then(|| connections.map(|c| c.connect_ms).sum::<u64>());
            row["network"] = json!({
                "connect_ms": connect_ms,
                "tls_ms": tls_ms,
                "attempts": self.attempts,
                "failed_attempt_ms": self.attempts.iter().filter(|a| a.error.is_some()).map(|a| a.duration_ms).sum::<u64>(),
                "backoff_ms": self.attempts.iter().map(|a| a.backoff_ms).sum::<u64>(),
                "success_ttft_ms": first,
                "generation_ms": generation,
            });
        }
        if let Some(timing) = &self.codex_timing {
            row["codex_timing"] = timing.clone();
        }
        row
    }
}

#[derive(Debug, Default, serde::Serialize)]
pub(super) struct NetworkStats {
    pub attempts: u64,
    pub errors: std::collections::BTreeMap<&'static str, u64>,
    pub fast_limit_hits: u64,
    pub backoff_ms: u64,
}

#[derive(Debug)]
struct TelemetryInner {
    network: NetworkStats,
    origin: Instant,
    turn_gen: u64,
    in_flight: usize,
    peak_concurrent: usize,
    spans: Vec<RequestSpan>,
    cache_trace: Vec<Value>,
    shell_nonzero_exits: usize,
    edit_errors: usize,
    edit_verify_errors: usize,
    aborted_retries: u64,
    aborted_last_retry: Option<String>,
}

impl Default for TelemetryInner {
    fn default() -> Self {
        Self {
            network: NetworkStats::default(),
            origin: Instant::now(),
            turn_gen: 0,
            in_flight: 0,
            peak_concurrent: 0,
            spans: Vec::new(),
            cache_trace: Vec::new(),
            shell_nonzero_exits: 0,
            edit_errors: 0,
            edit_verify_errors: 0,
            aborted_retries: 0,
            aborted_last_retry: None,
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
        g.network = NetworkStats::default();
        g.cache_trace.clear();
        g.shell_nonzero_exits = 0;
        g.edit_errors = 0;
        g.edit_verify_errors = 0;
        g.aborted_retries = 0;
        g.aborted_last_retry = None;
    }

    pub fn record_edit_error(&self, applied: bool) {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if applied {
            g.edit_verify_errors += 1;
        } else {
            g.edit_errors += 1;
        }
    }

    pub fn record_shell_nonzero_exit(&self) {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        g.shell_nonzero_exits = g.shell_nonzero_exits.saturating_add(1);
    }

    pub fn trace_summary(&self, row: Value) {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .cache_trace
            .push(row);
    }

    pub fn begin_span(
        &self,
        is_subagent: bool,
        actor: String,
        model: String,
        effort: Option<String>,
    ) -> SpanGuard {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        g.in_flight = g.in_flight.saturating_add(1);
        if g.in_flight > g.peak_concurrent {
            g.peak_concurrent = g.in_flight;
        }
        let started_ms = g.origin.elapsed().as_millis() as u64;
        SpanGuard {
            hub: self.clone(),
            turn_gen: g.turn_gen,
            is_subagent,
            actor,
            model,
            effort,
            started_ms,
            first_event_ms: None,
            transport: None,
            codex_timing: None,
            ws_delta: None,
            reasoning_tokens: None,
            retries: 0,
            last_retry: None,
            attempts: Vec::new(),
            cache_row: None,
            cache_creation_input_tokens: 0,
            finished: false,
        }
    }

    /// Build a compact JSON summary for the `--json` `done` event.
    pub fn summary_json(&self) -> Option<Value> {
        let g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if g.spans.is_empty() && g.aborted_retries == 0 {
            return None;
        }
        let wall_s = g.origin.elapsed().as_secs_f64();
        let total_requests = g.spans.len() as u64;
        let parent_requests = g.spans.iter().filter(|s| !s.is_subagent).count() as u64;
        let subagent_requests = total_requests.saturating_sub(parent_requests);
        let parent_batches = g
            .spans
            .iter()
            .filter(|s| !s.is_subagent && s.tool_calls > 0);
        let parent_tool_requests = parent_batches.clone().count();
        let parent_solo_requests = parent_batches.clone().filter(|s| s.tool_calls == 1).count();
        let parent_tool_calls: usize = parent_batches.map(|s| s.tool_calls).sum();
        let total_input: u64 = g.spans.iter().map(|s| s.input_tokens).sum();
        let total_cached: u64 = g.spans.iter().map(|s| s.cached_tokens).sum();
        let total_output: u64 = g.spans.iter().map(|s| s.output_tokens).sum();
        // Keep failed spans for diagnostics, but exclude them from done.usage.
        let successful = g.spans.iter().filter(|s| s.is_subagent && s.succeeded);
        let subagent_input: u64 = successful.clone().map(|s| s.input_tokens).sum();
        let subagent_cached: u64 = successful.clone().map(|s| s.cached_tokens).sum();
        let subagent_output: u64 = successful.clone().map(|s| s.output_tokens).sum();
        let total_retries: u64 = g
            .spans
            .iter()
            .map(|s| u64::from(s.retries))
            .sum::<u64>()
            .saturating_add(g.aborted_retries);
        let last_retry = g
            .aborted_last_retry
            .as_deref()
            .or_else(|| g.spans.iter().rev().find_map(|s| s.last_retry.as_deref()))
            .map(str::to_owned);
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
            let mut obj = json!({
                "actor": s.actor,
                "model": s.model,
                "effort": s.effort,
                "duration_s": ((s.ended_ms.saturating_sub(s.started_ms) as f64 / 1000.0) * 100.0).round() / 100.0,
                "ttft_ms": ttft_ms,
                "output_tokens": s.output_tokens,
                "tool_calls": s.tool_calls,
            });
            if s.retries > 0 {
                obj["retries"] = json!(s.retries);
            }
            obj
        });
        let mut summary = json!({
            "wall_s": (wall_s * 100.0).round() / 100.0,
            "total_requests": total_requests,
            "request_spans": g.spans.iter().map(RequestSpan::summary).collect::<Vec<_>>(),
            "parent_requests": parent_requests,
            "parent_tool_requests": parent_tool_requests,
            "parent_solo_requests": parent_solo_requests,
            "parent_tool_calls": parent_tool_calls,
            "shell_nonzero_exits": g.shell_nonzero_exits,
            "edit_errors": g.edit_errors,
            "edit_verify_errors": g.edit_verify_errors,
            "subagent_requests": subagent_requests,
            "subagent_successful_requests": successful.count(),
            "subagent_input_tokens": subagent_input,
            "subagent_cached_tokens": subagent_cached,
            "subagent_output_tokens": subagent_output,
            "total_input_tokens": total_input,
            "total_cached_tokens": total_cached,
            "total_cache_creation_input_tokens":g.spans.iter().map(|s|s.cache_creation_input_tokens).sum::<u64>(),
            "total_output_tokens": total_output,
            "aggregate_tps": agg_tps,
            "peak_concurrent_streams": g.peak_concurrent,
            "longest_span": longest_json,
        });
        if !g.network.errors.is_empty() {
            summary["network"] = json!(g.network);
        }
        if total_retries > 0 {
            summary["retries"] = json!(total_retries);
            if let Some(note) = last_retry {
                summary["last_retry"] = json!(note);
            }
        }
        if !g.cache_trace.is_empty() {
            summary["cache_trace"] = Value::Array(g.cache_trace.clone());
        }
        Some(summary)
    }
}

pub struct SpanGuard {
    hub: TelemetryHub,
    turn_gen: u64,
    is_subagent: bool,
    actor: String,
    model: String,
    effort: Option<String>,
    started_ms: u64,
    first_event_ms: Option<u64>,
    retries: u32,
    last_retry: Option<String>,
    pub(super) attempts: Vec<Attempt>,
    pub(super) transport: Option<&'static str>,
    pub(super) codex_timing: Option<Value>,
    pub(super) ws_delta: Option<bool>,
    pub(super) reasoning_tokens: Option<u64>,
    pub(super) cache_row: Option<Value>,
    pub(super) cache_creation_input_tokens: u64,
    finished: bool,
}

impl SpanGuard {
    pub(super) fn network(&self, update: impl FnOnce(&mut NetworkStats)) {
        let mut g = self.hub.inner.lock().unwrap_or_else(|e| e.into_inner());
        if g.turn_gen == self.turn_gen {
            update(&mut g.network);
        }
    }

    pub fn ttft_ms(&self) -> Option<u64> {
        self.first_event_ms
            .map(|ms| ms.saturating_sub(self.started_ms))
    }
    pub fn mark_first_event(&mut self) {
        if self.first_event_ms.is_none() {
            let g = self.hub.inner.lock().unwrap_or_else(|e| e.into_inner());
            if g.turn_gen == self.turn_gen {
                self.first_event_ms = Some(g.origin.elapsed().as_millis() as u64);
            }
        }
    }

    pub fn record_retry(&mut self, note: &str) {
        self.retries = self.retries.saturating_add(1);
        self.last_retry = Some(note.to_owned());
        self.first_event_ms = None;
        self.transport = None;
        self.codex_timing = None;
        self.ws_delta = None;
        self.reasoning_tokens = None;
    }

    pub fn finish(
        mut self,
        input_tokens: u64,
        cached_tokens: u64,
        output_tokens: u64,
        tool_calls: usize,
        succeeded: bool,
    ) {
        self.finished = true;
        let mut g = self.hub.inner.lock().unwrap_or_else(|e| e.into_inner());
        if g.turn_gen != self.turn_gen {
            return;
        }
        g.in_flight = g.in_flight.saturating_sub(1);
        let ended_ms = g.origin.elapsed().as_millis() as u64;
        if let Some(row) = self.cache_row.take() {
            g.cache_trace.push(row);
        }
        g.spans.push(RequestSpan {
            transport: self.transport,
            codex_timing: self.codex_timing.take(),
            ws_delta: self.ws_delta,
            reasoning_tokens: self.reasoning_tokens,
            actor: self.actor.clone(),
            is_subagent: self.is_subagent,
            succeeded,
            model: self.model.clone(),
            effort: self.effort.clone(),
            started_ms: self.started_ms,
            first_event_ms: self.first_event_ms,
            ended_ms,
            input_tokens,
            cached_tokens,
            cache_creation_input_tokens: self.cache_creation_input_tokens,
            output_tokens,
            tool_calls,
            retries: self.retries,
            last_retry: self.last_retry.take(),
            attempts: std::mem::take(&mut self.attempts),
        });
    }
}

impl Drop for SpanGuard {
    fn drop(&mut self) {
        if !self.finished {
            let mut g = self.hub.inner.lock().unwrap_or_else(|e| e.into_inner());
            if g.turn_gen == self.turn_gen {
                g.in_flight = g.in_flight.saturating_sub(1);
                if self.retries > 0 {
                    g.aborted_retries = g.aborted_retries.saturating_add(u64::from(self.retries));
                }
                if let Some(note) = self.last_retry.take() {
                    g.aborted_last_retry = Some(note);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn failed_events_and_backoff_are_excluded_from_success_latency() {
        let hub = TelemetryHub::new();
        for success in [true, false] {
            let mut span = hub.begin_span(false, "root".into(), "mock".into(), None);
            span.attempts.push(Attempt {
                duration_ms: 5030,
                first_event_ms: Some(110),
                error: Some("stream_body"),
                backoff_ms: if success { 750 } else { 0 },
                connections: vec![],
            });
            if success {
                span.record_retry("retry");
                span.attempts.push(Attempt {
                    duration_ms: 615,
                    first_event_ms: Some(225),
                    error: None,
                    backoff_ms: 0,
                    connections: vec![],
                });
            }
            span.finish(0, 0, 0, 0, success);
        }
        let rows = &hub.summary_json().unwrap()["request_spans"];
        let n = &rows[0]["network"];
        assert_eq!(n["success_ttft_ms"], 225);
        assert_eq!(n["generation_ms"], 390);
        assert_eq!(n["failed_attempt_ms"], 5030);
        assert_eq!(n["backoff_ms"], 750);
        assert!(n["connect_ms"].is_null() && n["tls_ms"].is_null());
        assert!(rows[1]["network"]["success_ttft_ms"].is_null());
        assert!(rows[1]["network"]["generation_ms"].is_null());
    }

    #[test]
    fn request_spans_preserve_zero_and_clear_stale_retry_metadata() {
        let hub = TelemetryHub::new();
        for retry in [false, true] {
            let mut s = hub.begin_span(false, "root".into(), "test".into(), None);
            s.transport = Some("ws");
            s.ws_delta = Some(true);
            s.codex_timing = Some(json!({"sent_ms":1}));
            s.reasoning_tokens = Some(0);
            s.mark_first_event();
            if retry {
                s.record_retry("retry");
                s.transport = Some("sse");
            }
            s.finish(10, 0, 2, 1, true);
        }
        let summary = hub.summary_json().unwrap();
        let rows = &summary["request_spans"];
        assert_eq!(rows[0]["codex_timing"]["sent_ms"], 1);
        assert!(rows[1].get("codex_timing").is_none());
        assert_eq!(rows[0]["transport"], "ws");
        assert_eq!(rows[0]["ws_delta"], true);
        assert_eq!(rows[0]["reasoning_tokens"], 0);
        assert!(rows[0]["ttft_ms"].is_number());
        assert_eq!(rows[1]["transport"], "sse");
        for key in ["ws_delta", "ttft_ms", "reasoning_tokens"] {
            assert!(rows[1][key].is_null());
        }
    }

    #[test]
    fn parent_batch_counts_exclude_worker_and_final_answer() {
        let hub = TelemetryHub::new();
        for (actor, calls) in [("root", 1), ("root", 3), ("worker", 1), ("root", 0)] {
            hub.begin_span(actor == "worker", actor.into(), "test".into(), None)
                .finish(0, 0, 0, calls, true);
        }
        let summary = hub.summary_json().unwrap();
        assert_eq!(summary["parent_tool_requests"], 2);
        assert_eq!(summary["parent_solo_requests"], 1);
        assert_eq!(summary["parent_tool_calls"], 4);
    }

    #[test]
    fn edit_error_counts_reset_and_exclude_applied_edits() {
        let hub = TelemetryHub::new();
        for count in [1, 0] {
            hub.begin_span(false, "root".into(), "test".into(), None)
                .finish(1, 0, 1, 1, true);
            if count == 1 {
                hub.record_edit_error(false);
                hub.record_edit_error(true);
                hub.record_edit_error(true);
            }
            let summary = hub.summary_json().unwrap();
            assert_eq!(summary["edit_errors"], count);
            assert_eq!(summary["edit_verify_errors"], count * 2);
            hub.reset_turn();
        }
    }

    #[test]
    fn telemetry_tracks_concurrency_and_aggregates_spans() {
        let hub = TelemetryHub::new();
        let mut s1 = hub.begin_span(
            false,
            "root".into(),
            "gpt-6.2-sol".into(),
            Some("medium".into()),
        );
        let mut s2 = hub.begin_span(
            true,
            "worker-a".into(),
            "gpt-6.2-sol".into(),
            Some("low".into()),
        );
        s1.mark_first_event();
        s2.mark_first_event();
        s1.finish(1000, 500, 200, 1, true);
        s2.finish(800, 400, 300, 2, true);

        let summary = hub.summary_json().unwrap();
        assert_eq!(summary["total_requests"], 2);
        assert_eq!(summary["parent_requests"], 1);
        assert_eq!(summary["subagent_requests"], 1);
        assert_eq!(summary["subagent_input_tokens"], 800);
        assert_eq!(summary["subagent_cached_tokens"], 400);
        assert_eq!(summary["subagent_output_tokens"], 300);
        assert_eq!(summary["total_output_tokens"], 500);
        assert_eq!(summary["peak_concurrent_streams"], 2);
    }

    #[test]
    fn reset_turn_ignores_stale_span_guards_from_prior_turn() {
        let hub = TelemetryHub::new();
        let stale_finish = hub.begin_span(false, "root".into(), "gpt-6.2-sol".into(), None);
        let stale_drop = hub.begin_span(true, "worker-a".into(), "gpt-6.2-sol".into(), None);

        hub.reset_turn();
        let active = hub.begin_span(false, "root".into(), "gpt-6.2-sol".into(), None);

        // Prior-turn guards finishing or dropping must not pollute the new turn.
        stale_finish.finish(999, 0, 999, 5, true);
        drop(stale_drop);

        let concurrent = hub.begin_span(true, "worker-b".into(), "gpt-6.2-sol".into(), None);
        active.finish(100, 50, 40, 1, true);
        concurrent.finish(80, 20, 30, 0, true);

        let summary = hub.summary_json().unwrap();
        assert_eq!(summary["total_requests"], 2);
        assert_eq!(summary["total_output_tokens"], 70);
        assert_eq!(summary["peak_concurrent_streams"], 2);
    }

    #[test]
    fn telemetry_records_retries_and_last_retry_note() {
        let hub = TelemetryHub::new();
        let mut s = hub.begin_span(
            false,
            "root".into(),
            "gpt-6.2-sol".into(),
            Some("high".into()),
        );
        s.mark_first_event();
        s.record_retry("Stream interrupted (Empty model response); retry 1/1 in 500 ms");
        assert_eq!(s.ttft_ms(), None);
        s.finish(1000, 900, 24, 0, true);

        let summary = hub.summary_json().unwrap();
        assert_eq!(summary["retries"], 1);
        assert_eq!(
            summary["last_retry"],
            "Stream interrupted (Empty model response); retry 1/1 in 500 ms"
        );
        assert_eq!(summary["longest_span"]["retries"], 1);
    }

    #[test]
    fn telemetry_preserves_retries_from_aborted_in_flight_spans() {
        let hub = TelemetryHub::new();
        {
            let mut aborted = hub.begin_span(
                false,
                "root".into(),
                "gpt-6.2-sol".into(),
                Some("high".into()),
            );
            aborted.record_retry("Stream interrupted (server_error); retry 1/6 in 995 ms");
            aborted.record_retry("Stream interrupted (server_error); retry 2/6 in 1800 ms");
            // Dropped without calling finish() (simulates user cancel mid-retry).
        }

        let summary = hub
            .summary_json()
            .expect("aborted retries still emit telemetry");
        assert_eq!(summary["total_requests"], 0);
        assert_eq!(summary["retries"], 2);
        assert_eq!(
            summary["last_retry"],
            "Stream interrupted (server_error); retry 2/6 in 1800 ms"
        );
    }
}
