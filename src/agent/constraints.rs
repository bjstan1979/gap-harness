//! Explicit user preferences are journal data, not facts inferred by a summarizer.
use super::runner::SubagentMode;
use super::session::{SessionPayload, SessionStore};
use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
enum Scope {
    All,
    Root,
    Worker,
    Explore,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Change {
    scope: Scope,
    turn: Option<String>,
    key: String,
    value: Option<String>,
}

#[derive(Clone, Debug, Default)]
pub struct Rules(BTreeMap<(Scope, bool, String), String>);

impl Rules {
    pub fn replay(session: &SessionStore) -> Self {
        let mut rules = Self::default();
        let turn_id = session.turn_id.to_string();
        for entry in &session.entries {
            if let SessionPayload::UserConstraints { changes } = &entry.payload {
                for change in changes {
                    if change.turn.as_ref().is_none_or(|id| id == &turn_id) {
                        rules.apply(change);
                    }
                }
            }
        }
        rules
    }

    fn apply(&mut self, change: &Change) {
        let slot = (change.scope, change.turn.is_some(), change.key.clone());
        if let Some(value) = &change.value {
            self.0.insert(slot, value.clone());
        } else {
            self.0.remove(&slot);
        }
    }

    // Only the leading directive block of a direct root request is parsed.
    // A missing body must not accidentally launch an unconstrained task.
    pub fn parse(session: &SessionStore, input: &str) -> Result<(Vec<Change>, String)> {
        let mut rest = input;
        let mut changes = Vec::new();
        while let Some(line) = rest.strip_prefix("@constraint ") {
            let (line, tail) = line.split_once('\n').unwrap_or((line, ""));
            let mut fields = line.trim().splitn(4, ' ');
            let turn = match fields.next() {
                Some("session") => None,
                Some("turn") => Some(session.turn_id.to_string()),
                _ => anyhow::bail!("@constraint lifetime must be session or turn"),
            };
            let scope = match fields.next() {
                Some("all") => Scope::All,
                Some("root") => Scope::Root,
                Some("worker") => Scope::Worker,
                Some("explore") => Scope::Explore,
                _ => anyhow::bail!("@constraint scope must be all, root, worker or explore"),
            };
            let key = fields.next().unwrap_or_default();
            let value = fields.next().unwrap_or_default().trim();
            ensure!(
                (1..=48).contains(&key.len())
                    && key
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b"_.-".contains(&b)),
                "Invalid @constraint key"
            );
            ensure!(
                !value.is_empty()
                    && value.chars().count() <= 512
                    && !value.chars().any(char::is_control),
                "Invalid @constraint value (1–512 characters)"
            );
            ensure!(changes.len() < 32, "Too many @constraint directives");
            changes.push(Change {
                scope,
                turn,
                key: key.to_owned(),
                value: (value != "-").then(|| value.to_owned()),
            });
            rest = tail;
        }
        if !changes.is_empty() {
            ensure!(
                !rest.trim().is_empty(),
                "Follow @constraint lines with a task"
            );
            let mut next = Self::replay(session);
            for change in &changes {
                next.apply(change);
            }
            ensure!(
                next.0.len() <= 32
                    && next
                        .0
                        .iter()
                        .map(|((_, _, key), value)| key.len() + value.chars().count())
                        .sum::<usize>()
                        <= 3000,
                "Active user constraints exceed the session budget; remove unused entries first"
            );
        }
        Ok((changes, rest.to_owned()))
    }

    pub fn render(&self, mode: SubagentMode) -> Option<String> {
        let target = match mode {
            SubagentMode::Root => Scope::Root,
            SubagentMode::Worker => Scope::Worker,
            SubagentMode::Explore => Scope::Explore,
        };
        // Specific scope wins over all; within one scope turn wins over session.
        let mut effective = BTreeMap::new();
        for ((scope, temporary, key), value) in &self.0 {
            if *scope != Scope::All && *scope != target {
                continue;
            }
            let rank = (*scope == target, *temporary);
            let slot = effective.entry(key).or_insert((rank, value));
            if rank > slot.0 {
                *slot = (rank, value);
            }
        }
        if effective.is_empty() {
            return None;
        }
        let mut note = String::from(
            "[Active user constraints]\nUser preferences for this assignment only. Prefer these over stale summaries, not higher-level instructions or explicit current user corrections. No additional permissions.\n",
        );
        for (key, ((_, temporary), value)) in effective {
            let lifetime = if temporary { "turn" } else { "session" };
            note.push_str(&format!("{key} ({lifetime}): {value}\n"));
        }
        Some(note)
    }
}
