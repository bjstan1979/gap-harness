use crate::gap::evidence::{BoundaryEvent, EvidenceTracker};
use serde_json::Value;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

// Legacy session record; retained only to deserialize existing journals.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct ReviewProgress {
    pub calls: usize,
    pub limit: usize,
    pub deadline_ms: u64,
    pub final_only: bool,
    #[serde(default)]
    pub output_tokens: u64,
    #[serde(default)]
    pub output_token_limit: u64,
}

pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

#[derive(Debug)]
pub struct GapGate {
    pub enable_evidence: bool,
    pub tracker: EvidenceTracker,
    pub armed: bool,
}

impl GapGate {
    pub fn from_env() -> Self {
        Self {
            enable_evidence: !is_env_disabled(std::env::var("PI_GAP_EVIDENCE").ok().as_deref()),
            tracker: EvidenceTracker::default(),
            armed: false,
        }
    }

    pub fn disabled() -> Self {
        Self {
            enable_evidence: false,
            tracker: EvidenceTracker::default(),
            armed: false,
        }
    }

    pub fn begin_request(&mut self) {
        self.tracker.reset();
        self.armed = true;
    }

    pub fn status_label(&self, has_goal: bool) -> &'static str {
        if has_goal { "gap: goal" } else { "gap: auto" }
    }

    pub fn on_tool_result(
        &mut self,
        tool_name: &str,
        tool_input: &Value,
        is_error: bool,
        content: &str,
        cwd: &Path,
        process: Option<&crate::gap::evidence::ProcessStatus>,
    ) {
        if !self.armed || !self.enable_evidence {
            return;
        }
        self.tracker
            .record_process(tool_name, tool_input, is_error, content, cwd, process);
    }

    pub fn record_boundary_event(&mut self, event: BoundaryEvent) {
        // Independent of any delivery step: mirror only observed events.
        if let Ok(path) = std::env::var("PI_GAP_TRACE")
            && !path.trim().is_empty()
        {
            use std::io::Write;
            let mut options = std::fs::OpenOptions::new();
            options.create(true).append(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                options.mode(0o600);
            }
            if let Ok(mut file) = options.open(path.trim()) {
                let record = serde_json::json!({"type":"boundary_event", "time":now_ms(),
                    "kind":event.kind, "tool":event.tool, "target":event.target,
                    "detail":event.detail, "eventTimeMs":event.time_ms});
                let _ = writeln!(file, "{record}");
            }
        }
        self.tracker.record_boundary_event(event);
    }
}

fn is_env_disabled(raw: Option<&str>) -> bool {
    matches!(
        raw.map(|s| s.trim().to_ascii_lowercase()).as_deref(),
        Some("0" | "false" | "off" | "no")
    )
}
