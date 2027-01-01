use super::{SessionPayload, SessionStore};
use crate::config::TurnLimits;
use anyhow::Result;

/// Dispatch reservations survive worker replacement. Zero means unlimited.
#[derive(Clone, Debug, Default, serde::Serialize, serde::Deserialize)]
pub(crate) struct TurnBudget {
    pub(super) calls: u64,
    pub(super) requests: u64,
    max_calls: u64,
    max_requests: u64,
    deadline: i64,
    #[serde(default)]
    pub(super) final_only: bool,
}

fn tighter<T: Ord + Default>(old: T, new: T) -> T {
    if old == T::default() || new == T::default() {
        old.max(new)
    } else {
        old.min(new)
    }
}

impl TurnBudget {
    pub(super) fn load(session: &SessionStore, resume: Option<usize>) -> Result<Self> {
        let mut state = resume
            .and_then(|i| {
                session.entries[i..].iter().rev().find_map(|e| {
                    if let SessionPayload::TurnBudget { budget } = &e.payload {
                        Some(budget.clone())
                    } else {
                        None
                    }
                })
            })
            .unwrap_or_default();
        state.apply_limits(TurnLimits::from_env()?, chrono::Utc::now().timestamp());
        Ok(state)
    }

    fn apply_limits(&mut self, limits: TurnLimits, now: i64) {
        self.max_calls = tighter(self.max_calls, limits.calls);
        self.max_requests = tighter(self.max_requests, limits.requests);
        if limits.seconds > 0 {
            self.deadline = tighter(self.deadline, now.saturating_add(limits.seconds));
        }
    }

    pub(super) fn with_max_calls(mut self, max_calls: Option<u64>) -> Self {
        if let Some(cap) = max_calls.filter(|&n| n > 0) {
            self.max_calls = tighter(self.max_calls, cap);
        }
        self
    }

    pub(super) fn with_max_requests(mut self, max_requests: Option<u64>) -> Self {
        if let Some(cap) = max_requests.filter(|&n| n > 0) {
            self.max_requests = tighter(self.max_requests, cap);
        }
        self
    }

    pub(super) fn requests_exhausted(&self) -> bool {
        self.max_requests > 0 && self.requests >= self.max_requests
    }

    pub(super) fn remaining_calls(&self) -> u64 {
        if self.max_calls == 0 {
            u64::MAX
        } else {
            self.max_calls.saturating_sub(self.calls)
        }
    }

    pub(super) fn call_budget(&self) -> Option<crate::agent::channels::CallBudget> {
        (self.max_calls > 0).then(|| crate::agent::channels::CallBudget {
            remaining: self.remaining_calls(),
            limit: self.max_calls,
        })
    }

    pub(super) fn spent(&self) -> bool {
        (self.max_calls > 0 && self.calls >= self.max_calls)
            || (self.deadline > 0 && chrono::Utc::now().timestamp() >= self.deadline)
    }

    /// Remaining wall-clock seconds before the turn deadline, capped at `default_secs`.
    /// Returns `None` once the deadline has expired.
    pub(super) fn wait_timeout_secs(&self, default_secs: u64) -> Option<u64> {
        if self.deadline <= 0 {
            return Some(default_secs);
        }
        let rem = self.deadline.saturating_sub(chrono::Utc::now().timestamp());
        if rem <= 0 {
            None
        } else {
            Some((rem as u64).min(default_secs))
        }
    }

    pub(super) fn save(&self, session: &mut SessionStore) -> Result<()> {
        if self.max_calls != 0 || self.max_requests != 0 || self.deadline != 0 {
            session.append(SessionPayload::TurnBudget {
                budget: self.clone(),
            })?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resumed_limits_cannot_restore_spent_calls_or_extend_deadlines() {
        let mut state = TurnBudget {
            calls: 3,
            requests: 2,
            max_calls: 5,
            max_requests: 10,
            deadline: 120,
            ..Default::default()
        };
        state.apply_limits(
            TurnLimits {
                calls: 0,
                requests: 7,
                seconds: 50,
            },
            100,
        );
        assert_eq!(
            (state.remaining_calls(), state.max_requests, state.deadline),
            (2, 7, 120)
        );
        let mut state = state.with_max_calls(Some(4)).with_max_requests(Some(20));
        state.apply_limits(
            TurnLimits {
                calls: 100,
                requests: 0,
                seconds: 3,
            },
            110,
        );
        assert_eq!(
            (state.remaining_calls(), state.max_requests, state.deadline),
            (1, 7, 113)
        );
        assert_eq!((state.calls, state.requests), (3, 2));
    }

    #[test]
    fn wait_timeout_secs_caps_by_deadline_and_stops_when_spent() {
        let unlimited = TurnBudget::default();
        assert_eq!(unlimited.wait_timeout_secs(300), Some(300));
        assert!(!unlimited.spent());

        let now = chrono::Utc::now().timestamp();
        let short = TurnBudget {
            deadline: now + 15,
            ..TurnBudget::default()
        };
        let capped = short.wait_timeout_secs(300).expect("remaining time");
        assert!(
            (1..=15).contains(&capped),
            "expected capped timeout in 1..=15, got {capped}"
        );
        assert!(!short.spent());

        let expired = TurnBudget {
            deadline: now - 1,
            ..TurnBudget::default()
        };
        assert_eq!(expired.wait_timeout_secs(300), None);
        assert!(expired.spent());

        let calls_exhausted = TurnBudget {
            calls: 3,
            max_calls: 3,
            ..TurnBudget::default()
        };
        assert!(calls_exhausted.spent());
    }
}
