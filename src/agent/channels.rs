//! Multi-channel ingress event bus (`ChannelHub`) and async worker registry.
//!
//! Aggregates asynchronous world signals across typed ingress channels:
//! - `workers`: non-blocking in-process subagent completions, outlines & merges
//! - `workspace`: external / auto-merged file change notifications
//! - `evidence`: GAP Tier-1 live epistemic status line (zero subprocess cost)
//! - `user`: non-destructive soft-steer notes queued without aborting in-flight waves
//!
//! Signals are folded into a compact delta `<channels>` frame right before
//! each model request. The runner journals it with the accepted response.

use crate::agent::telemetry::TelemetryHub;
use serde_json::{Value, json};
use std::collections::{BTreeMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::{Notify, watch};

const MAX_PENDING_EVENTS: usize = 32;

#[derive(Debug, Clone)]
pub struct PendingMerge {
    pub worker_name: String,
    pub worktree: super::subagent::WorktreeHandle,
    pub head: String,
    pub cancel: watch::Receiver<bool>,
    pub parent_cancel: watch::Receiver<bool>,
    pub changed_files: Vec<String>,
}

#[derive(Debug)]
struct AsyncWorkerSlot {
    id: String,
    name: String,
    mode: String,
    model: String,
    started_at: Instant,
    tool_calls: u64,
    last_activity: String,
    finished: Option<AsyncWorkerOutcome>,
    collected: bool,
    cancel_tx: watch::Sender<bool>,
}

#[derive(Debug, Clone)]
pub struct AsyncWorkerOutcome {
    pub result: Value,
    pub pending_merge: Option<PendingMerge>,
    pub pending_verify: Option<crate::agent::execution_graph::VerificationRecipe>,
    pub elapsed_s: f64,
}

#[derive(Debug, Clone)]
pub struct VerificationOutcome {
    pub command: String,
    pub cwd: String,
    pub is_error: bool,
    pub output: String,
    pub elapsed_s: f64,
}

/// Snapshot of active background `bg_task` jobs for the `[runtime]` channel.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RuntimeStatus<'a> {
    /// At least one active job is running; carries the summary line (including total count).
    Active(&'a str),
    /// Enumeration succeeded and zero active jobs are running.
    Empty,
    /// Enumeration failed; preserve prior committed runtime state without emitting a false close.
    Unknown,
}

#[derive(Debug, Default)]
struct IngressSnapshot {
    running: Vec<String>,
    evidence: String,
    runtime: String,
    delivery: String,
    alerts: BTreeMap<String, String>,
}

#[derive(Debug)]
struct PreparedIngress {
    frame: String,
    snapshot: IngressSnapshot,
    through: u64,
}

#[derive(Debug, Default)]
struct ChannelHubInner {
    prepared: Option<PreparedIngress>,
    sequence: u64,
    committed: IngressSnapshot,
    active_this_turn: bool,
    workers: BTreeMap<String, AsyncWorkerSlot>,
    worker_events: VecDeque<(u64, String)>,
    workspace_events: VecDeque<(u64, String)>,
    verify_alerts: BTreeMap<String, String>,
    verify_generations: BTreeMap<String, u64>,
    delivery_notes: VecDeque<(u64, String)>,
    merged_files: Vec<String>,
}

impl ChannelHubInner {
    fn finish_turn(&mut self) {
        // Keep the pending queues and the session-wide dedup baseline. A new
        // turn (including a job callback) must not inherit a closing edge.
        self.prepared = None;
        self.active_this_turn = false;
    }

    // One watermark across queues: a late producer (even with identical text)
    // cannot be acknowledged by an earlier request. The frozen frame survives
    // eviction from the bounded queues while that request is in flight.
    fn enqueue(&mut self, queue: fn(&mut Self) -> &mut VecDeque<(u64, String)>, text: String) {
        self.sequence += 1;
        let seq = self.sequence;
        let events = queue(self);
        if events.len() >= MAX_PENDING_EVENTS {
            events.pop_front();
        }
        events.push_back((seq, text));
    }
}

/// Shared handle to the session's multi-channel ingress bus, telemetry hub,
/// and async worker registry.
#[derive(Clone, Default)]
pub struct ChannelHub {
    inner: Arc<Mutex<ChannelHubInner>>,
    notify: Arc<Notify>,
    telemetry: TelemetryHub,
}

impl std::fmt::Debug for ChannelHub {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        f.debug_struct("ChannelHub")
            .field("workers", &g.workers.len())
            .field("worker_events", &g.worker_events.len())
            .field("workspace_events", &g.workspace_events.len())
            .finish()
    }
}

impl ChannelHub {
    pub fn new() -> Self {
        Self::default()
    }

    /// Access the shared monotonic-clock telemetry hub for parent + subagent spans.
    pub fn telemetry(&self) -> &TelemetryHub {
        &self.telemetry
    }

    /// Register a newly spawned non-blocking subagent worker and return its cancel receiver.
    pub fn register_worker(
        &self,
        id: String,
        name: String,
        mode: String,
        model: String,
    ) -> watch::Receiver<bool> {
        let (cancel_tx, cancel_rx) = watch::channel(false);
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        g.workers.insert(
            id.clone(),
            AsyncWorkerSlot {
                id,
                name,
                mode,
                model,
                started_at: Instant::now(),
                tool_calls: 0,
                last_activity: "starting".into(),
                finished: None,
                collected: false,
                cancel_tx,
            },
        );
        cancel_rx
    }

    /// Update live in-flight activity telemetry for a running async worker.
    pub fn update_worker_activity(&self, id: &str, tool_calls: u64, activity: String) {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(slot) = g.workers.get_mut(id) {
            slot.tool_calls = tool_calls;
            slot.last_activity = activity;
        }
    }

    /// Cancel specific async workers by ID or name (or all running workers when `ids` is None/empty).
    pub fn cancel_workers(&self, ids: Option<&[String]>) -> Value {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let mut cancelled = Vec::new();
        for slot in g.workers.values_mut() {
            let matches = match ids {
                Some(filter) if !filter.is_empty() => {
                    filter.iter().any(|f| f == &slot.id || f == &slot.name)
                }
                _ => true,
            };
            if matches
                && !slot.collected
                && (slot.finished.is_none()
                    || slot
                        .finished
                        .as_ref()
                        .is_some_and(|o| o.pending_merge.is_some()))
            {
                let _ = slot.cancel_tx.send(true);
                slot.last_activity = "cancelling".into();
                cancelled.push(json!({"id": slot.id, "name": slot.name}));
            }
        }
        json!({
            "cancelled": cancelled.len(),
            "workers": cancelled,
        })
    }

    /// Record completion of an async worker and push a compact notification to the `workers` channel.
    pub fn complete_worker(&self, id: &str, outcome: AsyncWorkerOutcome) {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(slot) = g.workers.get_mut(id) {
            let status = outcome
                .result
                .get("status")
                .and_then(Value::as_str)
                .unwrap_or("completed");
            let file_note = outcome
                .pending_merge
                .as_ref()
                .map(|m| format!(", {} file(s) ready to auto-merge", m.changed_files.len()))
                .unwrap_or_default();
            let line = format!(
                "worker '{}' (id={}) {} in {:.1}s{} — call subagent(action='wait', ids=['{}']) to merge & collect full output",
                slot.name, slot.id, status, outcome.elapsed_s, file_note, slot.id
            );
            slot.finished = Some(outcome);
            g.enqueue(|g| &mut g.worker_events, line);
        }
        drop(g);
        self.notify.notify_waiters();
    }

    /// Push a workspace delta event (e.g., auto-merged files from a worker).
    pub fn push_workspace_event(&self, note: String) {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        g.enqueue(|g| &mut g.workspace_events, note);
    }

    /// Record a background read-only shadow-verification alert keyed by relative file path.
    /// Ignores stale results whose generation no longer matches the latest probe for `rel_path`.
    pub fn set_verify_alert(&self, rel_path: String, generation: u64, detail: String) {
        self.set_verify_alert_formatted(
            rel_path.clone(),
            generation,
            format!("syntax issue in {rel_path}: {detail}"),
        );
    }

    /// Record a background Rust LSP diagnostic alert keyed by relative file path.
    /// Ignores stale results whose generation no longer matches the latest edit for `rel_path`.
    pub fn set_verify_diagnostic(&self, rel_path: String, generation: u64, detail: String) {
        self.set_verify_alert_formatted(
            rel_path.clone(),
            generation,
            format!("rust-lsp in {rel_path}: {detail}"),
        );
    }

    fn set_verify_alert_formatted(&self, rel_path: String, generation: u64, formatted: String) {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let current = g.verify_generations.get(&rel_path).copied().unwrap_or(0);
        if generation == current {
            g.verify_alerts.insert(rel_path, formatted);
        }
    }

    /// Clear any prior verification alert for `rel_path` only when `generation` still
    /// matches the latest edit, without bumping the generation token.
    pub fn clear_verify_alert_for_generation(&self, rel_path: &str, generation: u64) {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let current = g.verify_generations.get(rel_path).copied().unwrap_or(0);
        if generation == current {
            g.verify_alerts.remove(rel_path);
        }
    }

    /// Clear any prior shadow-verification alert for a file before re-checking it,
    /// returning the new monotonic generation token for `rel_path`.
    pub fn clear_verify_alert(&self, rel_path: &str) -> u64 {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        g.verify_alerts.remove(rel_path);
        let generation = g.verify_generations.entry(rel_path.to_owned()).or_insert(0);
        *generation += 1;
        *generation
    }

    /// Whether any async worker is currently running or finished-but-uncollected.
    pub fn has_pending_workers(&self) -> bool {
        let g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        g.workers.values().any(|s| !s.collected)
    }

    /// Count of currently running async workers.
    pub fn running_worker_count(&self) -> usize {
        let g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        g.workers
            .values()
            .filter(|s| s.finished.is_none() && !s.collected)
            .count()
    }

    /// Record workspace-relative paths auto-merged from worker worktrees so the parent's
    /// `EvidenceTracker` immediately tracks them for GAP verification.
    pub fn record_merged_files(&self, files: &[String]) {
        if files.is_empty() {
            return;
        }
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        for f in files {
            if !g.merged_files.contains(f) {
                g.merged_files.push(f.clone());
            }
        }
    }

    /// Drain newly auto-merged file paths to feed into `EvidenceTracker`.
    pub fn drain_merged_files(&self) -> Vec<String> {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        std::mem::take(&mut g.merged_files)
    }

    /// Push a concise delivery snapshot note surfaced in `<channels>` as `[delivery]`.
    pub fn push_delivery_note(&self, note: String) {
        let trimmed = note.trim();
        if trimmed.is_empty() {
            return;
        }
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        // A delivery snapshot can be repeated while the same workers run.
        let previous = g
            .delivery_notes
            .back()
            .map_or(&g.committed.delivery, |(_, note)| note);
        if previous != trimmed {
            g.enqueue(|g| &mut g.delivery_notes, trimmed.to_owned());
        }
    }

    /// Cancel all currently running async workers (e.g. on user abort / shutdown).
    pub fn cancel_all_workers(&self) {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        g.finish_turn();
        for slot in g.workers.values() {
            if !slot.collected {
                let _ = slot.cancel_tx.send(true);
            }
        }
    }

    /// Snapshot current async worker statuses (0ms).
    pub fn worker_status_json(&self, ids: Option<&[String]>) -> Value {
        let g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let mut items = Vec::new();
        for slot in g.workers.values() {
            if let Some(filter) = ids
                && !filter.is_empty()
                && !filter.iter().any(|f| f == &slot.id || f == &slot.name)
            {
                continue;
            }
            let elapsed_s = (slot.started_at.elapsed().as_secs_f64() * 10.0).round() / 10.0;
            let state = match (&slot.finished, slot.collected) {
                (None, false) => "running",
                (None, true) => "collected",
                (Some(o), _) => o
                    .result
                    .get("status")
                    .and_then(Value::as_str)
                    .unwrap_or("completed"),
            };
            items.push(json!({
                "id": slot.id,
                "name": slot.name,
                "mode": slot.mode,
                "model": slot.model,
                "state": state,
                "collected": slot.collected,
                "elapsed_s": elapsed_s,
                "tool_calls": slot.tool_calls,
                "last_activity": slot.last_activity,
            }));
        }
        let running = items.iter().filter(|i| i["state"] == "running").count();
        json!({
            "running": running,
            "total": items.len(),
            "workers": items,
        })
    }

    /// Wait for matching async workers to finish and return their outcomes (marking them collected).
    /// When `wait_all == false`, returns as soon as at least one matching uncollected worker is done.
    pub async fn wait_workers(
        &self,
        ids: Option<&[String]>,
        wait_all: bool,
        timeout_secs: u64,
        cancel_rx: &mut watch::Receiver<bool>,
    ) -> anyhow::Result<(Vec<AsyncWorkerOutcome>, usize)> {
        let deadline = Instant::now() + Duration::from_secs(timeout_secs.clamp(1, 600));
        loop {
            let notified = self.notify.notified();
            {
                let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
                let matched_keys: Vec<String> = g
                    .workers
                    .values()
                    .filter(|slot| match ids {
                        Some(filter) if !filter.is_empty() => {
                            filter.iter().any(|f| f == &slot.id || f == &slot.name)
                        }
                        _ => !slot.collected,
                    })
                    .map(|s| s.id.clone())
                    .collect();

                if matched_keys.is_empty() {
                    return Ok((Vec::new(), 0));
                }

                let finished_keys: Vec<String> = matched_keys
                    .iter()
                    .filter(|k| {
                        g.workers
                            .get(*k)
                            .is_some_and(|s| s.finished.is_some() && !s.collected)
                    })
                    .cloned()
                    .collect();
                let still_running = matched_keys
                    .iter()
                    .filter(|k| {
                        g.workers
                            .get(*k)
                            .is_some_and(|s| s.finished.is_none() && !s.collected)
                    })
                    .count();

                let ready = if wait_all {
                    still_running == 0
                } else {
                    !finished_keys.is_empty() || still_running == 0
                };

                if ready {
                    let mut out = Vec::with_capacity(finished_keys.len());
                    for k in &finished_keys {
                        if let Some(slot) = g.workers.get_mut(k) {
                            slot.collected = true;
                            if let Some(outcome) = slot.finished.take() {
                                out.push(outcome);
                            }
                        }
                    }
                    // Also handle explicitly requested already-collected IDs cleanly if none uncollected.
                    return Ok((out, still_running));
                }
            }

            if *cancel_rx.borrow() {
                anyhow::bail!("Cancelled while waiting for async subagent workers");
            }
            let now = Instant::now();
            if now >= deadline {
                // Return whatever finished so far plus remaining running count.
                let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
                let mut out = Vec::new();
                let mut running = 0usize;
                for slot in g.workers.values_mut() {
                    let matches = match ids {
                        Some(filter) if !filter.is_empty() => {
                            filter.iter().any(|f| f == &slot.id || f == &slot.name)
                        }
                        _ => !slot.collected,
                    };
                    if !matches {
                        continue;
                    }
                    if slot.finished.is_some() && !slot.collected {
                        slot.collected = true;
                        if let Some(outcome) = slot.finished.take() {
                            out.push(outcome);
                        }
                    } else if slot.finished.is_none() && !slot.collected {
                        running += 1;
                    }
                }
                return Ok((out, running));
            }

            let remaining = deadline.saturating_duration_since(now);
            tokio::select! {
                biased;
                _ = crate::agent::shell::cancelled(cancel_rx) => {
                    anyhow::bail!("Cancelled while waiting for async subagent workers");
                }
                _ = tokio::time::sleep(remaining) => {}
                _ = notified => {}
            }
        }
    }

    /// Freeze pending events and changed status lines for a single model request.
    /// Retries reuse the exact frame; producers keep writing to the pending queues.
    pub fn build_ingress_frame(
        &self,
        evidence_line: Option<&str>,
        runtime_status: RuntimeStatus<'_>,
    ) -> Option<String> {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(prepared) = &g.prepared {
            return Some(prepared.frame.clone());
        }
        let runtime_value = match runtime_status {
            RuntimeStatus::Active(line) => line.trim().to_owned(),
            RuntimeStatus::Empty => String::new(),
            RuntimeStatus::Unknown => g.committed.runtime.clone(),
        };
        let mut snapshot = IngressSnapshot {
            running: g
                .workers
                .values()
                .filter(|s| s.finished.is_none() && !s.collected)
                .map(|s| format!("{}(id={})", s.name, s.id))
                .collect(),
            evidence: evidence_line.unwrap_or_default().trim().to_owned(),
            runtime: runtime_value,
            delivery: g.committed.delivery.clone(),
            alerts: BTreeMap::new(),
        };
        let mut lines = Vec::new();
        for (_, ev) in &g.worker_events {
            lines.push(format!("[workers] {ev}"));
        }
        if !snapshot.running.is_empty() && snapshot.running != g.committed.running {
            lines.push(format!(
                "[workers] {} running in background: {}",
                snapshot.running.len(),
                snapshot.running.join(", ")
            ));
        }
        for (_, ev) in &g.workspace_events {
            lines.push(format!("[workspace] {ev}"));
        }
        match runtime_status {
            RuntimeStatus::Active(_) => {
                if !snapshot.runtime.is_empty() && snapshot.runtime != g.committed.runtime {
                    lines.push(format!("[runtime] {}", snapshot.runtime));
                }
                if !snapshot.runtime.is_empty() {
                    g.active_this_turn = true;
                }
            }
            RuntimeStatus::Empty => {
                // Only close a set observed in this turn, never a previous turn's jobs.
                if g.active_this_turn && !g.committed.runtime.is_empty() {
                    lines.push("[runtime] no active bg_tasks".into());
                }
            }
            RuntimeStatus::Unknown => {
                // Enumeration error: preserve committed state without emitting a false close.
            }
        }
        let mut remaining = 6;
        for (path, detail) in &g.verify_alerts {
            if g.committed.alerts.get(path) != Some(detail) {
                if remaining == 0 {
                    continue;
                }
                lines.push(format!("[verify] {detail}"));
                remaining -= 1;
            }
            snapshot.alerts.insert(path.clone(), detail.clone());
        }
        for (_, note) in &g.delivery_notes {
            lines.push(format!("[delivery] {note}"));
            snapshot.delivery.clone_from(note);
        }
        if !snapshot.evidence.is_empty() && snapshot.evidence != g.committed.evidence {
            lines.push(format!("[evidence] {}", snapshot.evidence));
        }
        if lines.is_empty() {
            // Quiet transitions (e.g. cleared alerts) need no acknowledgement.
            g.committed = snapshot;
            return None;
        }
        let frame = format!("<channels>\n{}\n</channels>", lines.join("\n"));
        g.prepared = Some(PreparedIngress {
            frame: frame.clone(),
            snapshot,
            through: g.sequence,
        });
        Some(frame)
    }

    /// Acknowledge only the frozen frame after a successful request.
    pub fn commit_ingress_frame(&self) {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(prepared) = g.prepared.take() {
            let newer = |(seq, _): &(u64, String)| *seq > prepared.through;
            g.worker_events.retain(newer);
            g.workspace_events.retain(newer);
            g.delivery_notes.retain(newer);
            g.committed = prepared.snapshot;
        }
    }

    /// Reset transient per-turn channel queues while preserving active workers if any.
    pub fn clear_idle_workers(&self) {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        g.finish_turn();
        g.workers.retain(|_, s| !s.collected);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn channel_hub_tracks_async_workers_and_builds_compact_ingress_frame() {
        let hub = ChannelHub::new();
        let _rx = hub.register_worker(
            "w1".into(),
            "parser".into(),
            "worker".into(),
            "gpt-6.1-terra".into(),
        );
        let running_frame = hub
            .build_ingress_frame(Some("2 modified files, no check yet"), RuntimeStatus::Empty)
            .unwrap();
        assert!(running_frame.contains("[workers] 1 running in background: parser("));
        assert!(running_frame.contains("[evidence] 2 modified files, no check yet"));

        hub.commit_ingress_frame();
        hub.update_worker_activity("w1", 12, "testing".into());
        assert!(
            hub.build_ingress_frame(Some("2 modified files, no check yet"), RuntimeStatus::Empty)
                .is_none()
        );
        hub.complete_worker(
            "w1",
            AsyncWorkerOutcome {
                result: json!({"name": "parser", "status": "completed"}),
                pending_merge: None,
                pending_verify: None,
                elapsed_s: 4.2,
            },
        );
        let done_frame = hub.build_ingress_frame(None, RuntimeStatus::Empty).unwrap();
        assert!(done_frame.contains("worker 'parser' (id=w1) completed in 4.2s"));

        hub.commit_ingress_frame();
        let (_tx, mut cancel_rx) = watch::channel(false);
        let (collected, remaining) = hub
            .wait_workers(Some(&["w1".into()]), true, 5, &mut cancel_rx)
            .await
            .unwrap();
        assert_eq!(collected.len(), 1);
        assert_eq!(remaining, 0);
        assert_eq!(collected[0].result["name"], "parser");
        assert!(
            hub.build_ingress_frame(None, RuntimeStatus::Empty)
                .is_none()
        );
    }

    #[test]
    fn retry_freezes_frame_and_commit_preserves_concurrent_arrivals() {
        let hub = ChannelHub::new();
        hub.push_workspace_event("first".into());
        let g1 = hub.clear_verify_alert("a");
        hub.set_verify_alert("a".into(), g1, "old".into());
        hub.push_delivery_note("ready".into());
        let first = hub
            .build_ingress_frame(Some("one"), RuntimeStatus::Active("job"))
            .unwrap();
        assert!(first.contains("[workspace] first"));
        let producer = hub.clone();
        std::thread::spawn(move || {
            producer.push_workspace_event("later".into());
            let g2 = producer.clear_verify_alert("a");
            producer.set_verify_alert("a".into(), g2, "new".into());
            producer.push_delivery_note("ready".into());
        })
        .join()
        .unwrap();
        assert_eq!(
            hub.build_ingress_frame(Some("two"), RuntimeStatus::Active("job")),
            Some(first)
        );
        hub.commit_ingress_frame();
        assert_eq!(
            hub.build_ingress_frame(Some("two"), RuntimeStatus::Active("job"))
                .unwrap(),
            "<channels>\n[workspace] later\n[verify] syntax issue in a: new\n[evidence] two\n</channels>"
        );
        hub.commit_ingress_frame();
        assert!(
            hub.build_ingress_frame(Some(" two "), RuntimeStatus::Active("job"))
                .is_none()
        );
        assert_eq!(
            hub.build_ingress_frame(Some("two"), RuntimeStatus::Active("other"))
                .unwrap(),
            "<channels>\n[runtime] other\n</channels>"
        );
    }

    #[test]
    fn alert_overflow_survives_commit() {
        let hub = ChannelHub::new();
        for n in 0..7 {
            let key = n.to_string();
            let generation = hub.clear_verify_alert(&key);
            hub.set_verify_alert(key, generation, "bad".into());
        }
        assert_eq!(
            hub.build_ingress_frame(None, RuntimeStatus::Empty)
                .unwrap()
                .matches("[verify]")
                .count(),
            6
        );
        hub.commit_ingress_frame();
        assert!(
            hub.build_ingress_frame(None, RuntimeStatus::Empty)
                .unwrap()
                .contains("in 6: bad")
        );
        hub.commit_ingress_frame();
        assert!(
            hub.build_ingress_frame(None, RuntimeStatus::Empty)
                .is_none()
        );
    }

    #[test]
    fn stale_verify_alert_generation_is_ignored() {
        let hub = ChannelHub::new();
        let gen1 = hub.clear_verify_alert("foo.py");
        let gen2 = hub.clear_verify_alert("foo.py");
        assert!(gen2 > gen1);
        // Late result from older probe must not overwrite newer clean state.
        hub.set_verify_alert("foo.py".into(), gen1, "stale syntax error".into());
        assert!(
            hub.build_ingress_frame(None, RuntimeStatus::Empty)
                .is_none()
        );
        // Result matching current generation is accepted.
        hub.set_verify_alert("foo.py".into(), gen2, "real syntax error".into());
        let frame = hub.build_ingress_frame(None, RuntimeStatus::Empty).unwrap();
        assert!(frame.contains("real syntax error"));
    }

    #[test]
    fn runtime_close_is_turn_local_but_active_dedup_survives_turns() {
        for cleanup in [
            ChannelHub::cancel_all_workers,
            ChannelHub::clear_idle_workers,
        ] {
            let hub = ChannelHub::new();
            assert!(
                hub.build_ingress_frame(None, RuntimeStatus::Active("job"))
                    .is_some()
            );
            hub.commit_ingress_frame();
            // Transient enumeration failure must preserve committed runtime state.
            assert!(
                hub.build_ingress_frame(None, RuntimeStatus::Unknown)
                    .is_none()
            );
            cleanup(&hub);
            // --stay wakes on completion; no trailing channel after the callback.
            assert!(
                hub.build_ingress_frame(None, RuntimeStatus::Empty)
                    .is_none()
            );
            assert!(
                hub.build_ingress_frame(None, RuntimeStatus::Active("other"))
                    .is_some()
            );
            hub.commit_ingress_frame();
            cleanup(&hub);
            assert!(
                hub.build_ingress_frame(None, RuntimeStatus::Active("other"))
                    .is_none()
            );
            let close = hub.build_ingress_frame(None, RuntimeStatus::Empty).unwrap();
            assert!(close.contains("[runtime] no active bg_tasks"));
            hub.commit_ingress_frame();
            assert!(
                hub.build_ingress_frame(None, RuntimeStatus::Empty)
                    .is_none()
            );
        }
    }

    #[test]
    fn turn_cleanup_unfreezes_prepared_ingress_without_dropping_pending_events() {
        let hub = ChannelHub::new();
        hub.push_workspace_event("merged a.rs".into());
        let frozen = hub
            .build_ingress_frame(Some("stale evidence"), RuntimeStatus::Active("stale job"))
            .unwrap();
        assert!(frozen.contains("stale evidence"));
        assert!(frozen.contains("merged a.rs"));

        // Simulating a cancelled turn unfreezes the stale snapshot without losing queued events.
        hub.cancel_all_workers();
        let rebuilt = hub
            .build_ingress_frame(Some("fresh evidence"), RuntimeStatus::Empty)
            .unwrap();
        assert!(rebuilt.contains("[workspace] merged a.rs"));
        assert!(rebuilt.contains("[evidence] fresh evidence"));
        assert!(!rebuilt.contains("stale evidence"));
        assert!(!rebuilt.contains("stale job"));

        // Ending a non-cancelled turn before commit also unfreezes without dropping events.
        hub.clear_idle_workers();
        let rebuilt_after_clear = hub
            .build_ingress_frame(None, RuntimeStatus::Active("new job"))
            .unwrap();
        assert!(rebuilt_after_clear.contains("[workspace] merged a.rs"));
        assert!(rebuilt_after_clear.contains("[runtime] new job"));
        assert!(!rebuilt_after_clear.contains("fresh evidence"));
    }
}
