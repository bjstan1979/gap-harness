//! Stay invisible during ordinary work, including clearly reported failures.
//! Prefer the originating tool reply. Only surface a still-relevant fact the
//! model would otherwise miss that could change its next decision.
//! Never let rendering or a rejected request consume an observation.
use super::{EvidenceTracker, ProcessStatus, display_sanitized};
use serde_json::Value;
use std::collections::BTreeSet;
use std::hash::{DefaultHasher, Hash, Hasher};

#[derive(Debug, Default)]
pub(super) struct Feedback {
    pub(super) uncertain: BTreeSet<u64>,
    boundaries: usize,
    reported_boundaries: BTreeSet<(String, String, String)>,
    pub(super) invalidated: BTreeSet<u64>,
    recent: Vec<u64>,
    repeating: bool,
    repeat: Option<usize>,
}

impl Feedback {
    pub(super) fn reset_sequence(&mut self) {
        self.recent.clear();
        self.repeating = false;
        self.repeat = None;
    }

    // Bounded fingerprints of tool inputs and observed results only. No
    // prompts, command bodies or output excerpts are copied into the notice.
    pub(super) fn shell(&mut self, args: &Value, text: &str, error: bool, status: &ProcessStatus) {
        const MAX_PERIOD: usize = 4;
        let mut h = DefaultHasher::new();
        (args, text, error, status).hash(&mut h);
        if self.recent.len() == MAX_PERIOD * 3 {
            self.recent.remove(0);
        }
        self.recent.push(h.finish());
        let period = (1..=MAX_PERIOD).find(|&n| {
            let Some(start) = self.recent.len().checked_sub(3 * n) else {
                return false;
            };
            let tail = &self.recent[start..];
            tail[..2 * n] == tail[n..]
        });
        self.repeat = period.filter(|_| !self.repeating || self.repeat.is_some());
        self.repeating = period.is_some();
    }
}

impl EvidenceTracker {
    pub(crate) fn commit_feedback(&mut self) {
        self.feedback.uncertain.clear();
        for event in self.boundary_events.iter().skip(self.feedback.boundaries) {
            self.feedback.reported_boundaries.insert((
                event.kind.clone(),
                event.tool.clone(),
                event.target.clone(),
            ));
        }
        self.feedback.boundaries = self.boundary_events.len();
        self.feedback.invalidated.clear();
        self.feedback.repeat = None;
        self.delivery_pending = false;
    }

    pub fn live_status_line(&self) -> Option<String> {
        let mut parts = Vec::new();
        let mut seen_this_frame = BTreeSet::new();
        for event in self.boundary_events.iter().skip(self.feedback.boundaries) {
            let key = (event.kind.clone(), event.tool.clone(), event.target.clone());
            if self.feedback.reported_boundaries.contains(&key) || !seen_this_frame.insert(key) {
                continue;
            }
            if parts.len() >= 3 {
                break;
            }
            if event.kind == "possible_outside_cwd_write" {
                parts.push(format!(
                    "Possible shell write outside session cwd: {}. Check task constraints.",
                    display_sanitized(&event.target, 120)
                ));
                continue;
            }
            parts.push(format!(
                "{} outside session cwd: {}",
                event.tool,
                display_sanitized(&event.target, 72)
            ));
        }
        if let Some(n) = self.feedback.repeat {
            parts.push(format!("The last {n} bash call(s) and their visible results repeated for 3 consecutive cycles."));
        }
        let mut changes = self
            .checks
            .values()
            .filter(|r| {
                self.feedback.invalidated.contains(&r.seq)
                    || self.feedback.uncertain.contains(&r.seq)
            })
            .collect::<Vec<_>>();
        changes.sort_by_key(|r| std::cmp::Reverse(r.seq));
        for run in changes.iter().take(4) {
            if self.feedback.invalidated.contains(&run.seq) {
                parts.push(format!(
                    "Earlier pass for {}: {:?} ({})",
                    run.cmd,
                    run.validity,
                    run.reason.as_deref().unwrap_or("workspace changed")
                ));
            } else if let Some(reason) = &run.reason {
                parts.push(format!(
                    "{}: current applicability unknown: {reason}",
                    run.cmd
                ));
            }
        }
        if changes.len() > 4 {
            parts.push(format!("{} more check updates omitted", changes.len() - 4));
        }
        (!parts.is_empty()).then(|| parts.join(" | "))
    }
}
