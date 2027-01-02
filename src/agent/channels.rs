//! Multi-channel ingress event bus (`ChannelHub`) and async worker registry.
//!
//! Aggregates asynchronous world signals across typed ingress channels:
//! - `workers`: non-blocking in-process subagent completions, outlines & merges
//! - `workspace`: auto-merged file change notifications from workers
//! - `evidence`: GAP Tier-1 live epistemic status line (zero subprocess cost)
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
const DEFAULT_GROUP_JOIN_TIMEOUT: Duration = Duration::from_secs(30);
const DEFAULT_GROUP_STRAGGLER_TIMEOUT: Duration = Duration::from_secs(15);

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
    group_id: Option<String>,
    started_at: Instant,
    tool_calls: u64,
    last_activity: String,
    finished: Option<AsyncWorkerOutcome>,
    collected: bool,
    cancel_tx: watch::Sender<bool>,
}

#[derive(Debug, Clone)]
struct CompletedGroupMember {
    id: String,
    name: String,
    status: String,
    elapsed_s: f64,
    merge_files: usize,
}

#[derive(Debug)]
struct WorkerGroup {
    member_ids: Vec<String>,
    completed: Vec<CompletedGroupMember>,
    first_pending_at: Option<Instant>,
    delivered_count: usize,
    is_straggler: bool,
}

#[derive(Debug, Clone)]
pub struct AsyncWorkerOutcome {
    pub result: Value,
    pub pending_merge: Option<PendingMerge>,
    pub pending_verify: Option<crate::agent::execution_graph::VerificationRecipe>,
    pub elapsed_s: f64,
}

impl AsyncWorkerOutcome {
    pub(super) fn empty_cancellation(&self) -> bool {
        self.pending_merge.is_none()
            && self.pending_verify.is_none()
            && self.result["status"] == "cancelled"
            && matches!(
                self.result["error"].as_str(),
                Some("cancelled" | "Not started due to cancellation")
            )
            && self.result["result"]
                .as_str()
                .unwrap_or_default()
                .is_empty()
            && ["modified_files", "worktree", "verification", "outlines"]
                .iter()
                .all(|key| self.result.get(key).is_none())
    }
}

#[derive(Debug, Clone)]
pub struct VerificationOutcome {
    pub process: Option<crate::gap::evidence::ProcessStatus>,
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CallBudget {
    pub remaining: u64,
    pub limit: u64,
}

impl CallBudget {
    pub fn low_threshold(self) -> u64 {
        if self.limit <= 4 {
            self.limit.saturating_sub(1).max(1)
        } else {
            (self.limit / 4).clamp(4, 30)
        }
    }

    pub fn critical_threshold(self) -> u64 {
        (self.low_threshold() / 2).clamp(1, 5)
    }

    pub fn is_low(self) -> bool {
        self.remaining < self.limit && self.remaining <= self.low_threshold()
    }

    fn tier(self) -> u8 {
        if !self.is_low() {
            0
        } else if self.remaining <= self.critical_threshold() {
            2
        } else {
            1
        }
    }

    fn should_report(prev: Option<Self>, next: Self) -> bool {
        let next_tier = next.tier();
        if next_tier == 0 {
            return false;
        }
        match prev {
            None => true,
            Some(old) => next_tier > old.tier(),
        }
    }

    fn format_line(next: Self) -> String {
        format!(
            "Tool call budget low: {}/{} remaining (each call in a batch counts). Prioritize critical work and wrap up before the limit.",
            next.remaining, next.limit
        )
    }
}

#[derive(Debug, Default)]
struct IngressSnapshot {
    running: Vec<String>,
    evidence: String,
    remaining: Option<u64>,
    call_budget: Option<CallBudget>,
    runtime: String,
}

#[derive(Debug)]
struct PreparedIngress {
    frame: String,
    evidence_start: usize,
    snapshot: IngressSnapshot,
    through: u64,
    dropped_worker_events: usize,
    dropped_workspace_events: usize,
}

#[derive(Debug)]
struct ChannelHubInner {
    prepared: Option<PreparedIngress>,
    sequence: u64,
    committed: IngressSnapshot,
    active_this_turn: bool,
    workers: BTreeMap<String, AsyncWorkerSlot>,
    groups: BTreeMap<String, WorkerGroup>,
    group_join_timeout: Duration,
    group_straggler_timeout: Duration,
    worker_events: VecDeque<(u64, Vec<String>, String)>,
    workspace_events: VecDeque<(u64, String)>,
    dropped_worker_events: usize,
    dropped_workspace_events: usize,
    merged_files: Vec<String>,
}

impl Default for ChannelHubInner {
    fn default() -> Self {
        Self {
            prepared: None,
            sequence: 0,
            committed: IngressSnapshot::default(),
            active_this_turn: false,
            workers: BTreeMap::new(),
            groups: BTreeMap::new(),
            group_join_timeout: DEFAULT_GROUP_JOIN_TIMEOUT,
            group_straggler_timeout: DEFAULT_GROUP_STRAGGLER_TIMEOUT,
            worker_events: VecDeque::new(),
            workspace_events: VecDeque::new(),
            dropped_worker_events: 0,
            dropped_workspace_events: 0,
            merged_files: Vec::new(),
        }
    }
}

fn append_evidence(
    frame: &mut String,
    delivery: Option<&str>,
    evidence: Option<&str>,
    remaining: Option<u64>,
    call_budget: Option<&str>,
) {
    if let Some(seconds) = remaining {
        frame.push_str(&format!(
            "[budget] Hard timeout in {seconds}s including generation.\n"
        ));
    }
    if let Some(line) = call_budget {
        frame.push_str(&format!("[budget] {line}\n"));
    }
    for (tag, value) in [("delivery", delivery), ("evidence", evidence)] {
        if let Some(text) = value {
            frame.push_str(&format!("[{tag}] {text}\n"));
        }
    }
    frame.push_str("</channels>");
}

impl ChannelHubInner {
    fn finish_turn(&mut self) {
        // Keep the pending queues and the session-wide dedup baseline. A new
        // turn (including a job callback) must not inherit a closing edge.
        self.prepared = None;
        self.active_this_turn = false;
        self.committed.call_budget = None;
    }

    // One watermark across queues: a late producer (even with identical text)
    // cannot be acknowledged by an earlier request. The frozen frame survives
    // eviction from the bounded queues while that request is in flight.
    fn enqueue_worker_event(&mut self, worker_ids: Vec<String>, text: String) -> bool {
        self.sequence += 1;
        let seq = self.sequence;
        let dropped = if self.worker_events.len() >= MAX_PENDING_EVENTS {
            self.worker_events.pop_front();
            true
        } else {
            false
        };
        self.worker_events.push_back((seq, worker_ids, text));
        dropped
    }

    fn format_group_event(
        members: &[&CompletedGroupMember],
        total_done: usize,
        total_members: usize,
        still_running: usize,
    ) -> String {
        let items: Vec<String> = members
            .iter()
            .map(|m| {
                let merge_note = if m.merge_files > 0 {
                    format!(", {} file(s) ready to auto-merge", m.merge_files)
                } else {
                    String::new()
                };
                format!(
                    "{}(id={}, {}, {:.1}s{})",
                    m.name, m.id, m.status, m.elapsed_s, merge_note
                )
            })
            .collect();
        if still_running == 0 {
            format!(
                "group ({total_done}/{total_members} done): {} — call subagent(action='wait') to merge & collect all",
                items.join(", ")
            )
        } else {
            format!(
                "group ({total_done}/{total_members} done, {still_running} still running): {} — call subagent(action='wait') to collect ready or wait for all",
                items.join(", ")
            )
        }
    }

    /// Flush any grouped background completions whose join/straggler window elapsed.
    fn flush_timed_out_groups(&mut self, now: Instant) {
        let join_timeout = self.group_join_timeout;
        let straggler_timeout = self.group_straggler_timeout;
        let group_ids: Vec<String> = self.groups.keys().cloned().collect();
        let mut to_enqueue: Vec<(Vec<String>, String)> = Vec::new();
        let mut to_remove: Vec<String> = Vec::new();

        for gid in group_ids {
            let Some(group) = self.groups.get(&gid) else {
                continue;
            };
            let remaining_running = group
                .member_ids
                .iter()
                .filter(|mid| {
                    self.workers
                        .get(*mid)
                        .is_some_and(|s| s.finished.is_none() && !s.collected)
                })
                .count();
            let pending_slice = &group.completed[group.delivered_count..];
            let uncollected: Vec<&CompletedGroupMember> = pending_slice
                .iter()
                .filter(|m| self.workers.get(&m.id).is_some_and(|s| !s.collected))
                .collect();

            if uncollected.is_empty() {
                if remaining_running == 0 {
                    to_remove.push(gid);
                }
                continue;
            }

            let timeout = if group.is_straggler {
                straggler_timeout
            } else {
                join_timeout
            };
            let timed_out = remaining_running == 0
                || group
                    .first_pending_at
                    .is_some_and(|t| now.saturating_duration_since(t) >= timeout);
            if !timed_out {
                continue;
            }

            let total_members = group.member_ids.len();
            let total_done = group.completed.len();
            let line = Self::format_group_event(
                &uncollected,
                total_done,
                total_members,
                remaining_running,
            );
            let ids: Vec<String> = uncollected.iter().map(|m| m.id.clone()).collect();
            to_enqueue.push((ids, line));

            if let Some(group_mut) = self.groups.get_mut(&gid) {
                group_mut.delivered_count = group_mut.completed.len();
                group_mut.first_pending_at = None;
                group_mut.is_straggler = true;
            }
            if remaining_running == 0 {
                to_remove.push(gid);
            }
        }

        for gid in to_remove {
            self.groups.remove(&gid);
        }
        for (ids, line) in to_enqueue {
            if self.enqueue_worker_event(ids, line) {
                self.dropped_worker_events += 1;
            }
        }
    }

    fn prune_collected_events_and_groups(&mut self) {
        self.worker_events.retain(|(_, wids, _)| {
            wids.iter()
                .any(|wid| self.workers.get(wid).is_some_and(|s| !s.collected))
        });
        let workers = &self.workers;
        self.groups.retain(|_, group| {
            group
                .member_ids
                .iter()
                .any(|mid| workers.get(mid).is_some_and(|s| !s.collected))
        });
    }

    fn enqueue_workspace_event(&mut self, text: String) -> bool {
        self.sequence += 1;
        let seq = self.sequence;
        let dropped = if self.workspace_events.len() >= MAX_PENDING_EVENTS {
            self.workspace_events.pop_front();
            true
        } else {
            false
        };
        self.workspace_events.push_back((seq, text));
        dropped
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
        self.register_worker_in_group(id, name, mode, model, None)
    }

    /// Register a newly spawned non-blocking subagent worker optionally belonging to a sibling group.
    pub fn register_worker_in_group(
        &self,
        id: String,
        name: String,
        mode: String,
        model: String,
        group_id: Option<String>,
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
                group_id,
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

    /// Register a sibling group of 2+ background workers so their completions coalesce into
    /// a single `<channels>` notification (with 30s partial / 15s straggler timeout fallback).
    pub fn register_worker_group(&self, group_id: String, member_ids: Vec<String>) {
        if member_ids.len() < 2 {
            return;
        }
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        for mid in &member_ids {
            if let Some(slot) = g.workers.get_mut(mid) {
                slot.group_id = Some(group_id.clone());
            }
        }
        g.groups.insert(
            group_id,
            WorkerGroup {
                member_ids,
                completed: Vec::new(),
                first_pending_at: None,
                delivered_count: 0,
                is_straggler: false,
            },
        );
    }

    #[cfg(test)]
    pub fn set_group_join_timeouts(&self, initial: Duration, straggler: Duration) {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        g.group_join_timeout = initial;
        g.group_straggler_timeout = straggler;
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
                        .is_some_and(|o| o.pending_merge.is_some() || o.pending_verify.is_some()))
            {
                slot.cancel_tx.send_replace(true);
                if let Some(outcome) = slot.finished.as_mut()
                    && outcome.pending_verify.take().is_some()
                {
                    outcome.result["status"] = json!("cancelled");
                    outcome.result["verification"] = json!({"status":"cancelled"});
                }
                slot.last_activity = "cancelling".into();
                cancelled.push(json!({"id": slot.id, "name": slot.name}));
            }
        }
        json!({
            "cancelled": cancelled.len(),
            "workers": cancelled,
        })
    }

    /// Record completion of an async worker and push (or coalesce by group) a compact
    /// notification to the `workers` channel.
    pub fn complete_worker(&self, id: &str, outcome: AsyncWorkerOutcome) {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(slot) = g.workers.get_mut(id) {
            let status = outcome
                .result
                .get("status")
                .and_then(Value::as_str)
                .unwrap_or("completed")
                .to_owned();
            let merge_files = outcome
                .pending_merge
                .as_ref()
                .map(|m| m.changed_files.len())
                .unwrap_or(0);
            let elapsed_s = outcome.elapsed_s;
            let worker_id = slot.id.clone();
            let worker_name = slot.name.clone();
            let group_id = slot.group_id.clone();
            slot.finished = Some(outcome);

            if let Some(gid) = group_id
                && g.groups.contains_key(&gid)
            {
                let now = Instant::now();
                if let Some(group) = g.groups.get_mut(&gid) {
                    if !group.completed.iter().any(|m| m.id == worker_id) {
                        group.completed.push(CompletedGroupMember {
                            id: worker_id,
                            name: worker_name,
                            status,
                            elapsed_s,
                            merge_files,
                        });
                    }
                    group.first_pending_at.get_or_insert(now);
                }
                // Flush immediately if all members in this group have now completed.
                let remaining_running = g
                    .groups
                    .get(&gid)
                    .map(|group| {
                        group
                            .member_ids
                            .iter()
                            .filter(|mid| {
                                g.workers
                                    .get(*mid)
                                    .is_some_and(|s| s.finished.is_none() && !s.collected)
                            })
                            .count()
                    })
                    .unwrap_or(0);
                if remaining_running == 0 {
                    g.flush_timed_out_groups(now);
                }
            } else {
                let file_note = if merge_files > 0 {
                    format!(", {merge_files} file(s) ready to auto-merge")
                } else {
                    String::new()
                };
                let line = format!(
                    "worker '{}' (id={}) {} in {:.1}s{} — call subagent(action='wait', ids=['{}']) to merge & collect full output",
                    worker_name, worker_id, status, elapsed_s, file_note, worker_id
                );
                if g.enqueue_worker_event(vec![worker_id], line) {
                    g.dropped_worker_events += 1;
                }
            }
        }
        drop(g);
        self.notify.notify_waiters();
    }

    /// Push a workspace delta event (e.g., auto-merged files from a worker).
    pub fn push_workspace_event(&self, note: String) {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if g.enqueue_workspace_event(note) {
            g.dropped_workspace_events += 1;
        }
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

    /// Cancel all currently running async workers (e.g. on user abort / shutdown).
    pub fn cancel_all_workers(&self) {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        g.finish_turn();
        // Drop pending merge handles and retire IDs under the same lock.
        // Late completions must not wake a subsequent unrelated user turn.
        for (_, slot) in std::mem::take(&mut g.workers) {
            if !slot.collected {
                slot.cancel_tx.send_replace(true);
            }
        }
        g.groups.clear();
        g.worker_events.clear();
        g.dropped_worker_events = 0;
        drop(g);
        self.notify.notify_waiters();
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
                    if !finished_keys.is_empty() {
                        g.prune_collected_events_and_groups();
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
                let mut collected_ids = Vec::new();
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
                        collected_ids.push(slot.id.clone());
                        if let Some(outcome) = slot.finished.take() {
                            out.push(outcome);
                        }
                    } else if slot.finished.is_none() && !slot.collected {
                        running += 1;
                    }
                }
                if !collected_ids.is_empty() {
                    g.prune_collected_events_and_groups();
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

    /// Smart coalescing wait for reactive 0-token wakeup when the parent is idle:
    /// - Solo (ungrouped) workers wake immediately on completion.
    /// - Grouped sibling workers hold until the whole group finishes, or until the
    ///   group join/straggler timeout elapses (30s / 15s) to deliver partial results.
    pub async fn wait_workers_coalesced(
        &self,
        timeout_secs: u64,
        cancel_rx: &mut watch::Receiver<bool>,
    ) -> anyhow::Result<(Vec<AsyncWorkerOutcome>, usize)> {
        let deadline = Instant::now() + Duration::from_secs(timeout_secs.clamp(1, 600));
        loop {
            let notified = self.notify.notified();
            let sleep_until: Instant;
            {
                let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
                let matched_keys: Vec<String> = g
                    .workers
                    .values()
                    .filter(|slot| !slot.collected)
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

                let now = Instant::now();
                let has_solo_finished = finished_keys.iter().any(|k| {
                    g.workers.get(k).is_some_and(|s| {
                        s.group_id
                            .as_ref()
                            .is_none_or(|gid| !g.groups.contains_key(gid))
                    })
                });
                let mut next_group_deadline: Option<Instant> = None;
                let mut any_group_ready = false;
                if !finished_keys.is_empty() && still_running > 0 && !has_solo_finished {
                    let join_t = g.group_join_timeout;
                    let straggler_t = g.group_straggler_timeout;
                    for group in g.groups.values() {
                        let group_running = group
                            .member_ids
                            .iter()
                            .filter(|mid| {
                                g.workers
                                    .get(*mid)
                                    .is_some_and(|s| s.finished.is_none() && !s.collected)
                            })
                            .count();
                        let group_has_ready = group.member_ids.iter().any(|mid| {
                            g.workers
                                .get(mid)
                                .is_some_and(|s| s.finished.is_some() && !s.collected)
                        });
                        if !group_has_ready {
                            continue;
                        }
                        if group_running == 0 {
                            any_group_ready = true;
                            break;
                        }
                        let t_dur = if group.is_straggler {
                            straggler_t
                        } else {
                            join_t
                        };
                        if let Some(first_at) = group.first_pending_at {
                            let gd = first_at + t_dur;
                            if now >= gd {
                                any_group_ready = true;
                                break;
                            }
                            next_group_deadline = Some(match next_group_deadline {
                                Some(cur) => cur.min(gd),
                                None => gd,
                            });
                        } else {
                            any_group_ready = true;
                            break;
                        }
                    }
                }

                let ready = still_running == 0
                    || (!finished_keys.is_empty()
                        && (has_solo_finished || any_group_ready || now >= deadline));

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
                    // Advance straggler state for any partially collected group.
                    for group in g.groups.values_mut() {
                        if group.completed.len() > group.delivered_count {
                            group.delivered_count = group.completed.len();
                            group.first_pending_at = None;
                            group.is_straggler = true;
                        }
                    }
                    if !finished_keys.is_empty() {
                        g.prune_collected_events_and_groups();
                    }
                    return Ok((out, still_running));
                }

                sleep_until = next_group_deadline.map_or(deadline, |gd| gd.min(deadline));
            }

            if *cancel_rx.borrow() {
                anyhow::bail!("Cancelled while waiting for async subagent workers");
            }
            let now = Instant::now();
            if now >= deadline {
                return self.wait_workers(None, false, 1, cancel_rx).await;
            }
            let remaining = sleep_until.saturating_duration_since(now);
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
    #[cfg(test)]
    pub fn build_ingress_frame(
        &self,
        evidence_line: Option<&str>,
        runtime_status: RuntimeStatus<'_>,
    ) -> Option<String> {
        self.build_evidence_frame(evidence_line, runtime_status, None, None, None, false)
    }

    pub fn restate_call_budget(&self) {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        g.committed.call_budget = None;
    }

    pub fn build_evidence_frame(
        &self,
        evidence_line: Option<&str>,
        runtime_status: RuntimeStatus<'_>,
        delivery: Option<&str>,
        remaining: Option<u64>,
        call_budget: Option<CallBudget>,
        refreshed: bool,
    ) -> Option<String> {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        g.flush_timed_out_groups(Instant::now());
        let budget = remaining.filter(|&seconds| {
            // Announce the initial limit, crossing a minute boundary, then
            // keep the existing second resolution for the final 30 seconds.
            g.committed
                .remaining
                .is_none_or(|old| seconds != old && (seconds <= 30 || seconds / 60 != old / 60))
        });
        let call_budget_line = call_budget
            .filter(|&next| CallBudget::should_report(g.committed.call_budget, next))
            .map(CallBudget::format_line);
        let evidence_text = evidence_line.unwrap_or_default().trim();
        let evidence = (!evidence_text.is_empty()
            && (delivery.is_some() || evidence_text != g.committed.evidence))
            .then_some(evidence_text);
        if let Some(prepared) = &mut g.prepared {
            // Preserve the exact queued events and watermark on retries. Only
            // refresh the tail when the clock, call budget, or applicability changes.
            if refreshed
                || remaining != prepared.snapshot.remaining
                || call_budget != prepared.snapshot.call_budget
            {
                prepared.snapshot.remaining = remaining;
                prepared.snapshot.call_budget = call_budget;
                prepared.frame.truncate(prepared.evidence_start);
                prepared.snapshot.evidence = evidence_text.to_owned();
                append_evidence(
                    &mut prepared.frame,
                    delivery,
                    evidence,
                    budget,
                    call_budget_line.as_deref(),
                );
            }
            return Some(prepared.frame.clone());
        }
        let runtime_value = match runtime_status {
            RuntimeStatus::Active(line) => line.trim().to_owned(),
            RuntimeStatus::Empty => String::new(),
            RuntimeStatus::Unknown => g.committed.runtime.clone(),
        };
        let snapshot = IngressSnapshot {
            running: g
                .workers
                .values()
                .filter(|s| s.finished.is_none() && !s.collected)
                .map(|s| format!("{}(id={})", s.name, s.id))
                .collect(),
            remaining,
            call_budget,
            evidence: evidence_text.to_owned(),
            runtime: runtime_value,
        };
        let mut lines = Vec::new();
        let dropped_worker = g.dropped_worker_events;
        let dropped_workspace = g.dropped_workspace_events;
        if dropped_worker > 0 {
            lines.push(format!(
                "[workers] ({dropped_worker} older worker event(s) dropped; queue cap={MAX_PENDING_EVENTS})"
            ));
        }
        for (_, _, ev) in &g.worker_events {
            lines.push(format!("[workers] {ev}"));
        }
        if !snapshot.running.is_empty() && snapshot.running != g.committed.running {
            lines.push(format!(
                "[workers] {} running in background: {}",
                snapshot.running.len(),
                snapshot.running.join(", ")
            ));
        }
        if dropped_workspace > 0 {
            lines.push(format!(
                "[workspace] ({dropped_workspace} older workspace event(s) dropped; queue cap={MAX_PENDING_EVENTS})"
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
        if lines.is_empty()
            && evidence.is_none()
            && delivery.is_none()
            && budget.is_none()
            && call_budget_line.is_none()
        {
            // Quiet transitions need no acknowledgement.
            g.committed = snapshot;
            return None;
        }
        let mut frame = String::from("<channels>\n");
        for line in lines {
            frame.push_str(&line);
            frame.push('\n');
        }
        let evidence_start = frame.len();
        append_evidence(
            &mut frame,
            delivery,
            evidence,
            budget,
            call_budget_line.as_deref(),
        );
        g.prepared = Some(PreparedIngress {
            evidence_start,
            frame: frame.clone(),
            snapshot,
            through: g.sequence,
            dropped_worker_events: dropped_worker,
            dropped_workspace_events: dropped_workspace,
        });
        Some(frame)
    }

    /// Acknowledge only the frozen frame after a successful request.
    pub fn commit_ingress_frame(&self) {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(prepared) = g.prepared.take() {
            let through = prepared.through;
            g.worker_events.retain(|(seq, _, _)| *seq > through);
            g.workspace_events.retain(|(seq, _)| *seq > through);
            g.dropped_worker_events = g
                .dropped_worker_events
                .saturating_sub(prepared.dropped_worker_events);
            g.dropped_workspace_events = g
                .dropped_workspace_events
                .saturating_sub(prepared.dropped_workspace_events);
            g.committed = prepared.snapshot;
        }
    }

    /// Reset transient per-turn channel queues while preserving active workers if any.
    pub fn clear_idle_workers(&self) {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        g.finish_turn();
        g.workers.retain(|_, s| !s.collected);
        g.prune_collected_events_and_groups();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn aborted_turn_retires_worker_and_ignores_late_completion() {
        let hub = ChannelHub::new();
        let rx = hub.register_worker("id".into(), "child".into(), "worker".into(), "model".into());
        hub.cancel_all_workers();
        assert!(*rx.borrow());
        hub.complete_worker(
            "id",
            AsyncWorkerOutcome {
                result: json!({"status":"completed"}),
                pending_merge: None,
                pending_verify: None,
                elapsed_s: 1.0,
            },
        );
        assert!(!hub.has_pending_workers());
        assert!(
            hub.build_ingress_frame(None, RuntimeStatus::Empty)
                .is_none()
        );
    }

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

    #[tokio::test]
    async fn wait_workers_clears_stale_completion_notices_for_collected_workers() {
        let hub = ChannelHub::new();
        let _rx1 = hub.register_worker("w1".into(), "alpha".into(), "worker".into(), "m".into());
        let _rx2 = hub.register_worker("w2".into(), "beta".into(), "worker".into(), "m".into());
        // Simulate an in-flight request frame built before workers finished (reactive wait path).
        let _ = hub.build_ingress_frame(None, RuntimeStatus::Empty);

        hub.complete_worker(
            "w1",
            AsyncWorkerOutcome {
                result: json!({"name": "alpha", "status": "completed"}),
                pending_merge: None,
                pending_verify: None,
                elapsed_s: 1.0,
            },
        );
        hub.complete_worker(
            "w2",
            AsyncWorkerOutcome {
                result: json!({"name": "beta", "status": "completed"}),
                pending_merge: None,
                pending_verify: None,
                elapsed_s: 1.5,
            },
        );

        let (_tx, mut cancel_rx) = watch::channel(false);
        let (collected, remaining) = hub
            .wait_workers(Some(&["w1".into()]), true, 5, &mut cancel_rx)
            .await
            .unwrap();
        assert_eq!(collected.len(), 1);
        assert_eq!(remaining, 0);
        hub.commit_ingress_frame();

        // Only uncollected w2 should appear; already-collected w1 must not emit a stale wait hint.
        let frame = hub
            .build_ingress_frame(None, RuntimeStatus::Empty)
            .expect("uncollected w2 notice should remain");
        assert!(!frame.contains("id=w1"), "{frame}");
        assert!(frame.contains("id=w2"), "{frame}");

        let (collected2, _) = hub
            .wait_workers(Some(&["w2".into()]), true, 5, &mut cancel_rx)
            .await
            .unwrap();
        assert_eq!(collected2.len(), 1);
        hub.commit_ingress_frame();
        assert!(
            hub.build_ingress_frame(None, RuntimeStatus::Empty)
                .is_none(),
            "no stale worker notice after all workers collected"
        );
    }

    #[test]
    fn retry_freezes_frame_and_commit_preserves_concurrent_arrivals() {
        let hub = ChannelHub::new();
        hub.push_workspace_event("first".into());
        let first = hub
            .build_ingress_frame(Some("one"), RuntimeStatus::Active("job"))
            .unwrap();
        assert!(first.contains("[workspace] first"));
        let producer = hub.clone();
        std::thread::spawn(move || {
            producer.push_workspace_event("later".into());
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
            "<channels>\n[workspace] later\n[evidence] two\n</channels>"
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
    fn deadline_updates_do_not_repeat_evidence_even_on_rebuild() {
        let hub = ChannelHub::new();
        let frame = |seconds| {
            hub.build_evidence_frame(
                Some("same alert"),
                RuntimeStatus::Empty,
                None,
                Some(seconds),
                None,
                false,
            )
        };
        let first = frame(239).unwrap();
        assert!(first.contains("[budget]") && first.contains("[evidence]"));
        hub.commit_ingress_frame();
        assert!(frame(202).is_none());
        let second = frame(175).unwrap();
        assert!(second.contains("175s") && !second.contains("[evidence]"));
        let retry = frame(174).unwrap();
        assert!(retry.contains("174s") && !retry.contains("[evidence]"));
        hub.commit_ingress_frame();
        assert!(frame(120).is_none());
        assert!(frame(29).unwrap().contains("29s"));
        hub.commit_ingress_frame();
        assert!(frame(28).unwrap().contains("28s"));
    }

    #[test]
    fn invalidated_retry_replaces_verdict_without_consuming_new_events() {
        let hub = ChannelHub::new();
        hub.push_workspace_event("first".into());
        let frame = |state, changed| {
            hub.build_evidence_frame(
                Some(state),
                RuntimeStatus::Empty,
                Some(state),
                None,
                None,
                changed,
            )
            .unwrap()
        };
        assert!(frame("pass", false).contains("[delivery] pass"));
        hub.push_workspace_event("later".into());
        let retry = frame("unknown", true);
        assert!(retry.contains("[workspace] first"));
        assert!(retry.contains("[delivery] unknown"));
        assert!(retry.contains("[evidence] unknown"));
        assert!(!retry.contains("pass") && !retry.contains("later"));
        hub.commit_ingress_frame();
        assert_eq!(
            hub.build_ingress_frame(Some("unknown"), RuntimeStatus::Empty)
                .unwrap(),
            "<channels>\n[workspace] later\n</channels>"
        );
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

    #[test]
    fn call_budget_reports_initial_milestones_low_zone_and_restatement() {
        let hub = ChannelHub::new();
        let frame = |remaining, limit| {
            hub.build_evidence_frame(
                None,
                RuntimeStatus::Empty,
                None,
                None,
                Some(CallBudget { remaining, limit }),
                false,
            )
        };

        // Initial and above-low budgets stay quiet to avoid signaling lax headroom.
        assert!(frame(24, 24).is_none());
        assert!(frame(18, 24).is_none());
        assert!(frame(7, 24).is_none());

        // Entering low zone (<= 6 for limit 24) warns once, stays quiet within tier 1,
        // and warns once more on entering the critical tier (<= 3).
        let low1 = frame(6, 24).expect("low budget warning");
        assert!(
            low1.contains("[budget] Tool call budget low: 6/24 remaining")
                && low1.contains("Prioritize critical work and wrap up"),
            "{low1}"
        );
        // Retry before commit returns the exact frozen frame.
        assert_eq!(frame(6, 24).as_deref(), Some(low1.as_str()));
        hub.commit_ingress_frame();
        assert!(frame(6, 24).is_none());
        assert!(frame(5, 24).is_none());
        assert!(frame(4, 24).is_none());

        let low2 = frame(3, 24).expect("critical low budget warning");
        assert!(low2.contains("3/24 remaining"), "{low2}");
        hub.commit_ingress_frame();
        assert!(frame(2, 24).is_none());

        // Compaction restates current low budget even if remaining did not change.
        hub.restate_call_budget();
        let restated = frame(2, 24).expect("restated after compaction");
        assert!(
            restated.contains("Tool call budget low: 2/24 remaining"),
            "{restated}"
        );
        hub.commit_ingress_frame();

        // Large budget (300) stays quiet until low zone (<= 30).
        hub.clear_idle_workers();
        assert!(frame(300, 300).is_none());
        assert!(frame(145, 300).is_none());
        assert!(frame(70, 300).is_none());
        assert!(frame(40, 300).is_none());
        assert!(
            frame(25, 300)
                .unwrap()
                .contains("Tool call budget low: 25/300")
        );
        hub.commit_ingress_frame();

        // Tight budget (1/1) stays quiet on turn 1 before any call is spent.
        hub.clear_idle_workers();
        assert!(frame(1, 1).is_none());
    }

    #[tokio::test]
    async fn group_join_holds_until_all_complete_then_emits_single_consolidated_notice() {
        let hub = ChannelHub::new();
        let gid = "g-batch".to_owned();
        let _r1 = hub.register_worker_in_group(
            "w1".into(),
            "alpha".into(),
            "explore".into(),
            "m".into(),
            Some(gid.clone()),
        );
        let _r2 = hub.register_worker_in_group(
            "w2".into(),
            "beta".into(),
            "explore".into(),
            "m".into(),
            Some(gid.clone()),
        );
        let _r3 = hub.register_worker_in_group(
            "w3".into(),
            "gamma".into(),
            "worker".into(),
            "m".into(),
            Some(gid.clone()),
        );
        hub.register_worker_group(gid, vec!["w1".into(), "w2".into(), "w3".into()]);
        let _ = hub.build_ingress_frame(None, RuntimeStatus::Empty);
        hub.commit_ingress_frame();

        let mk = |name: &str, elapsed_s: f64| AsyncWorkerOutcome {
            result: json!({"name": name, "status": "completed"}),
            pending_merge: None,
            pending_verify: None,
            elapsed_s,
        };

        // First two complete: individual completion notices are held until the group finishes.
        hub.complete_worker("w1", mk("alpha", 1.2));
        hub.complete_worker("w2", mk("beta", 2.4));
        let mid = hub
            .build_ingress_frame(None, RuntimeStatus::Empty)
            .expect("running set changed");
        assert!(
            !mid.contains("call subagent(action='wait'"),
            "partial completion before timeout must not nudge wait: {mid}"
        );
        assert!(
            mid.contains("1 running in background: gamma(id=w3)"),
            "{mid}"
        );
        hub.commit_ingress_frame();

        // Third completes: single consolidated group notification is emitted.
        hub.complete_worker("w3", mk("gamma", 3.1));
        let done = hub
            .build_ingress_frame(None, RuntimeStatus::Empty)
            .expect("consolidated group completion");
        assert!(done.contains("group (3/3 done):"), "{done}");
        assert!(done.contains("alpha(id=w1, completed, 1.2s)"), "{done}");
        assert!(done.contains("beta(id=w2, completed, 2.4s)"), "{done}");
        assert!(done.contains("gamma(id=w3, completed, 3.1s)"), "{done}");
        hub.commit_ingress_frame();

        // Collecting all workers clears the group cleanly.
        let (_tx, mut cancel_rx) = watch::channel(false);
        let (outcomes, remaining) = hub
            .wait_workers(None, true, 5, &mut cancel_rx)
            .await
            .unwrap();
        assert_eq!(outcomes.len(), 3);
        assert_eq!(remaining, 0);
        assert!(
            hub.build_ingress_frame(None, RuntimeStatus::Empty)
                .is_none()
        );
    }

    #[tokio::test]
    async fn group_join_flushes_partial_after_timeout_and_straggler_later() {
        let hub = ChannelHub::new();
        hub.set_group_join_timeouts(Duration::from_millis(25), Duration::from_millis(15));
        let gid = "g-timeout".to_owned();
        let _r1 = hub.register_worker_in_group(
            "w1".into(),
            "fast".into(),
            "explore".into(),
            "m".into(),
            Some(gid.clone()),
        );
        let _r2 = hub.register_worker_in_group(
            "w2".into(),
            "slow".into(),
            "explore".into(),
            "m".into(),
            Some(gid.clone()),
        );
        hub.register_worker_group(gid, vec!["w1".into(), "w2".into()]);
        let _ = hub.build_ingress_frame(None, RuntimeStatus::Empty);
        hub.commit_ingress_frame();

        hub.complete_worker(
            "w1",
            AsyncWorkerOutcome {
                result: json!({"name": "fast", "status": "completed"}),
                pending_merge: None,
                pending_verify: None,
                elapsed_s: 0.5,
            },
        );
        tokio::time::sleep(Duration::from_millis(35)).await;

        let partial = hub
            .build_ingress_frame(None, RuntimeStatus::Empty)
            .expect("partial group flush after timeout");
        assert!(
            partial.contains("group (1/2 done, 1 still running):"),
            "{partial}"
        );
        assert!(
            partial.contains("fast(id=w1, completed, 0.5s)"),
            "{partial}"
        );
        hub.commit_ingress_frame();

        hub.complete_worker(
            "w2",
            AsyncWorkerOutcome {
                result: json!({"name": "slow", "status": "completed"}),
                pending_merge: None,
                pending_verify: None,
                elapsed_s: 4.0,
            },
        );
        let final_frame = hub
            .build_ingress_frame(None, RuntimeStatus::Empty)
            .expect("final straggler completion");
        assert!(final_frame.contains("group (2/2 done):"), "{final_frame}");
        assert!(
            final_frame.contains("slow(id=w2, completed, 4.0s)"),
            "{final_frame}"
        );
    }

    #[tokio::test]
    async fn wait_workers_coalesced_waits_for_group_completion_in_single_wake() {
        let hub = ChannelHub::new();
        hub.set_group_join_timeouts(Duration::from_secs(5), Duration::from_secs(2));
        let gid = "g-wake".to_owned();
        let _r1 = hub.register_worker_in_group(
            "w1".into(),
            "a".into(),
            "explore".into(),
            "m".into(),
            Some(gid.clone()),
        );
        let _r2 = hub.register_worker_in_group(
            "w2".into(),
            "b".into(),
            "explore".into(),
            "m".into(),
            Some(gid.clone()),
        );
        hub.register_worker_group(gid, vec!["w1".into(), "w2".into()]);

        let hub_bg = hub.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(10)).await;
            hub_bg.complete_worker(
                "w1",
                AsyncWorkerOutcome {
                    result: json!({"name": "a", "status": "completed"}),
                    pending_merge: None,
                    pending_verify: None,
                    elapsed_s: 0.1,
                },
            );
            tokio::time::sleep(Duration::from_millis(25)).await;
            hub_bg.complete_worker(
                "w2",
                AsyncWorkerOutcome {
                    result: json!({"name": "b", "status": "completed"}),
                    pending_merge: None,
                    pending_verify: None,
                    elapsed_s: 0.2,
                },
            );
        });

        let (_tx, mut cancel_rx) = watch::channel(false);
        let (outcomes, remaining) = hub.wait_workers_coalesced(5, &mut cancel_rx).await.unwrap();
        assert_eq!(
            outcomes.len(),
            2,
            "both grouped workers should coalesce into one wake"
        );
        assert_eq!(remaining, 0);
    }
}
