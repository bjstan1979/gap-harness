use super::{SessionPayload, SessionStore};
use anyhow::{Context, Result};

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

fn limit(key: &str) -> Result<u64> {
    match std::env::var(key) {
        Ok(value) => value
            .trim()
            .parse()
            .with_context(|| format!("Invalid {key}")),
        Err(std::env::VarError::NotPresent) => Ok(0),
        Err(e) => Err(e.into()),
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
        state.max_calls = tighter(state.max_calls, limit("GAP_MAX_TURN_TOOL_CALLS")?);
        state.max_requests = tighter(state.max_requests, limit("GAP_MAX_TURN_REQUESTS")?);
        let seconds = i64::try_from(limit("GAP_MAX_TURN_SECS")?)?;
        if seconds > 0 {
            state.deadline = tighter(
                state.deadline,
                chrono::Utc::now().timestamp().saturating_add(seconds),
            );
        }
        Ok(state)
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
