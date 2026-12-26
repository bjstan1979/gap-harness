use crate::agent::session::{SessionPayload, SessionStore};
use anyhow::{Result, bail, ensure};
use serde::{Deserialize, Serialize};
use serde_json::Value;

pub const RESTORED_PLAN_PREFIX: &str = "[Active Plan (restored after compaction)]";

const MAX_STEPS: usize = 128;
const MAX_STEP_TEXT_CHARS: usize = 16_384;
const MAX_FILES_CHANGED: usize = 128;
const MAX_PROGRESS_NOTES: usize = 64;
const MAX_PROGRESS_ITEM_CHARS: usize = 1_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PlanStatus {
    Pending,
    InProgress,
    Completed,
}

impl PlanStatus {
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim() {
            "pending" => Some(Self::Pending),
            "in_progress" => Some(Self::InProgress),
            "completed" => Some(Self::Completed),
            _ => None,
        }
    }

    pub fn icon(self) -> &'static str {
        match self {
            Self::Pending => "[ ]",
            Self::InProgress => "[/]",
            Self::Completed => "[✓]",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlanStep {
    pub id: String,
    pub goal: String,
    pub status: PlanStatus,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlanProgress {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub files_changed: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub verification: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub decisions: Vec<String>,
}

impl PlanProgress {
    pub fn is_empty(&self) -> bool {
        self.files_changed.is_empty() && self.verification.is_empty() && self.decisions.is_empty()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlanState {
    pub tool_call_id: String,
    pub steps: Vec<PlanStep>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub progress: Option<PlanProgress>,
}

impl PlanState {
    pub fn completed_count(&self) -> usize {
        self.steps
            .iter()
            .filter(|s| s.status == PlanStatus::Completed)
            .count()
    }

    pub fn has_incomplete(&self) -> bool {
        self.steps.iter().any(|s| s.status != PlanStatus::Completed)
    }

    pub fn format_lines(&self) -> Vec<String> {
        let mut lines = Vec::with_capacity(self.steps.len() + 1);
        lines.push(format!(
            "Plan ({}/{} completed):",
            self.completed_count(),
            self.steps.len()
        ));
        for step in &self.steps {
            lines.push(format!("{} {}: {}", step.status.icon(), step.id, step.goal));
        }
        lines
    }

    pub fn format_text(&self) -> String {
        self.format_lines().join("\n")
    }

    pub fn restored_context_note(&self) -> String {
        let mut out = format!("{RESTORED_PLAN_PREFIX}\n{}", self.format_text());
        if let Some(progress) = &self.progress
            && !progress.is_empty()
        {
            if !progress.files_changed.is_empty() {
                out.push_str(&format!(
                    "\nFiles changed: {}",
                    progress.files_changed.join(", ")
                ));
            }
            if !progress.verification.is_empty() {
                out.push_str(&format!(
                    "\nVerification: {}",
                    progress.verification.join("; ")
                ));
            }
            if !progress.decisions.is_empty() {
                out.push_str(&format!("\nDecisions: {}", progress.decisions.join("; ")));
            }
        }
        out
    }
}

pub fn execute(call_id: &str, args: &Value, session: &mut SessionStore) -> Result<String> {
    let state = parse_plan_args(call_id, args)?;
    let text = state.format_text();
    session.append(SessionPayload::Plan { plan: state })?;
    Ok(text)
}

fn parse_plan_args(call_id: &str, args: &Value) -> Result<PlanState> {
    let obj = args
        .as_object()
        .ok_or_else(|| anyhow::anyhow!("update_plan arguments must be a JSON object"))?;
    for key in obj.keys() {
        if !matches!(key.as_str(), "steps" | "progress") {
            bail!("Unknown parameter '{key}' for update_plan");
        }
    }

    let raw_steps = obj
        .get("steps")
        .and_then(Value::as_array)
        .ok_or_else(|| anyhow::anyhow!("update_plan requires a non-empty 'steps' array"))?;
    ensure!(
        !raw_steps.is_empty(),
        "update_plan requires at least 1 step in 'steps'"
    );
    ensure!(
        raw_steps.len() <= MAX_STEPS,
        "update_plan supports at most {MAX_STEPS} steps (got {})",
        raw_steps.len()
    );

    let mut steps = Vec::with_capacity(raw_steps.len());
    for (idx, item) in raw_steps.iter().enumerate() {
        let step = item
            .as_object()
            .ok_or_else(|| anyhow::anyhow!("steps[{idx}] must be an object"))?;
        for key in step.keys() {
            if !matches!(key.as_str(), "id" | "goal" | "status") {
                bail!("Unknown property '{key}' in steps[{idx}]");
            }
        }
        let id = parse_step_field(step.get("id"), idx, "id")?;
        let goal = parse_step_field(step.get("goal"), idx, "goal")?;
        let raw_status = step
            .get("status")
            .and_then(Value::as_str)
            .ok_or_else(|| anyhow::anyhow!("steps[{idx}].status must be a string"))?;
        let status = PlanStatus::parse(raw_status).ok_or_else(|| {
            anyhow::anyhow!(
                "Invalid status '{raw_status}' in steps[{idx}]; expected pending, in_progress, or completed"
            )
        })?;
        steps.push(PlanStep { id, goal, status });
    }

    let progress = match obj.get("progress") {
        None | Some(Value::Null) => None,
        Some(raw) => {
            let parsed = parse_progress(raw)?;
            (!parsed.is_empty()).then_some(parsed)
        }
    };

    Ok(PlanState {
        tool_call_id: call_id.to_owned(),
        steps,
        progress,
    })
}

fn parse_step_field(value: Option<&Value>, idx: usize, field: &str) -> Result<String> {
    let text = value
        .and_then(Value::as_str)
        .ok_or_else(|| anyhow::anyhow!("steps[{idx}].{field} must be a non-empty string"))?;
    ensure!(
        !text.trim().is_empty(),
        "steps[{idx}].{field} must not be empty"
    );
    ensure!(
        text.chars().count() <= MAX_STEP_TEXT_CHARS,
        "steps[{idx}].{field} exceeds {MAX_STEP_TEXT_CHARS} characters"
    );
    Ok(text.to_owned())
}

fn parse_progress(raw: &Value) -> Result<PlanProgress> {
    let obj = raw
        .as_object()
        .ok_or_else(|| anyhow::anyhow!("update_plan 'progress' must be an object"))?;
    for key in obj.keys() {
        if !matches!(key.as_str(), "files_changed" | "verification" | "decisions") {
            bail!("Unknown property '{key}' in progress");
        }
    }
    Ok(PlanProgress {
        files_changed: parse_string_list(
            obj.get("files_changed"),
            "files_changed",
            MAX_FILES_CHANGED,
        )?,
        verification: parse_string_list(
            obj.get("verification"),
            "verification",
            MAX_PROGRESS_NOTES,
        )?,
        decisions: parse_string_list(obj.get("decisions"), "decisions", MAX_PROGRESS_NOTES)?,
    })
}

fn parse_string_list(value: Option<&Value>, field: &str, max_items: usize) -> Result<Vec<String>> {
    let Some(val) = value else {
        return Ok(Vec::new());
    };
    if val.is_null() {
        return Ok(Vec::new());
    }
    let arr = val
        .as_array()
        .ok_or_else(|| anyhow::anyhow!("progress.{field} must be an array of strings"))?;
    ensure!(
        arr.len() <= max_items,
        "progress.{field} supports at most {max_items} items (got {})",
        arr.len()
    );
    let mut out = Vec::with_capacity(arr.len());
    for (idx, item) in arr.iter().enumerate() {
        let s = item
            .as_str()
            .ok_or_else(|| anyhow::anyhow!("progress.{field}[{idx}] must be a string"))?;
        ensure!(
            s.chars().count() <= MAX_PROGRESS_ITEM_CHARS,
            "progress.{field}[{idx}] exceeds {MAX_PROGRESS_ITEM_CHARS} characters"
        );
        out.push(s.to_owned());
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn executes_persists_formats_and_validates_plan() {
        let dir = tempfile::tempdir().unwrap();
        let mut session = SessionStore::open_at(dir.path().join("plan.jsonl")).unwrap();
        assert!(session.latest_plan().is_none());

        let out = execute(
            "call_1",
            &json!({
                "steps": [
                    { "id": "s1", "goal": "Inspect code", "status": "completed" },
                    { "id": "s2", "goal": "Implement feature", "status": "in_progress" },
                    { "id": "s3", "goal": "Run tests", "status": "pending" }
                ],
                "progress": {
                    "files_changed": ["src/agent/plan.rs"],
                    "verification": ["cargo test"],
                    "decisions": ["persist as SessionPayload::Plan"]
                }
            }),
            &mut session,
        )
        .unwrap();

        assert_eq!(
            out,
            "Plan (1/3 completed):\n[✓] s1: Inspect code\n[/] s2: Implement feature\n[ ] s3: Run tests"
        );
        let latest = session.latest_plan().unwrap();
        assert_eq!(latest.tool_call_id, "call_1");
        assert!(latest.has_incomplete());
        assert_eq!(
            latest.progress.as_ref().unwrap().files_changed,
            vec!["src/agent/plan.rs"]
        );
        assert!(
            latest
                .restored_context_note()
                .starts_with(RESTORED_PLAN_PREFIX)
        );
        let restored = latest.restored_context_note();
        assert!(
            restored.contains("Files changed: src/agent/plan.rs"),
            "{restored}"
        );
        assert!(restored.contains("Verification: cargo test"), "{restored}");
        assert!(
            restored.contains("Decisions: persist as SessionPayload::Plan"),
            "{restored}"
        );

        // Completing every step clears `has_incomplete`, and strict-model empty/null progress is accepted.
        let done = execute(
            "call_2",
            &json!({
                "steps": [
                    { "id": "s1", "goal": "Inspect code", "status": "completed" },
                    { "id": "s2", "goal": "Implement feature", "status": "completed" },
                    { "id": "s3", "goal": "Run tests", "status": "completed" }
                ],
                "progress": { "files_changed": [], "verification": [], "decisions": [] }
            }),
            &mut session,
        )
        .unwrap();
        assert!(done.starts_with("Plan (3/3 completed):"));
        let latest = session.latest_plan().unwrap();
        assert_eq!(latest.tool_call_id, "call_2");
        assert!(!latest.has_incomplete());
        assert!(latest.progress.is_none());

        // Reloading from disk preserves the latest plan.
        let reloaded = SessionStore::open_at(dir.path().join("plan.jsonl")).unwrap();
        assert_eq!(reloaded.latest_plan(), Some(latest));

        // Rejects empty steps, bad status, unknown fields.
        assert!(execute("call_3", &json!({"steps": []}), &mut session).is_err());
        assert!(
            execute(
                "call_3",
                &json!({"steps": [{"id": "s1", "goal": "x", "status": "done"}]}),
                &mut session
            )
            .is_err()
        );
        assert!(
            execute(
                "call_3",
                &json!({"steps": [{"id": "s1", "goal": "x", "status": "pending"}], "extra": 1}),
                &mut session
            )
            .is_err()
        );
    }
}
