use crate::gap::prompt::GapState;
use crate::provider::types::ChatMessage;
use anyhow::{Context, Result, anyhow, ensure};
use chrono::{DateTime, Local, Utc};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

pub const HISTORY_REF_PAGE_CHARS: usize = 20_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunStatus {
    Running,
    Completed,
    Cancelled,
    Interrupted,
    Failed,
    BudgetExhausted,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum SessionPayload {
    UserConstraints {
        changes: Vec<super::constraints::Change>,
    },
    WorkerChanges {
        paths: Vec<String>,
    },
    /// Recovery-only snapshot; never included in the model transcript.
    AsyncWorkers {
        pending: bool,
    },
    AutoVerify {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        process: Option<crate::gap::evidence::ProcessStatus>,
        command: String,
        cwd: String,
        is_error: bool,
        output: String,
    },
    TurnBudget {
        budget: crate::agent::runner::TurnBudget,
    },
    Review {
        progress: crate::gap::gate::ReviewProgress,
    },
    Run {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        turn_id: Option<String>,
        status: RunStatus,
        provider: crate::provider::types::ProviderKind,
        model: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        telemetry: Option<serde_json::Value>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        line_stamps: Vec<String>,
    },
    Message {
        message: ChatMessage,
    },
    GapState {
        state: Option<GapState>,
    },
    Compaction {
        summary: String,
        kept_from_index: usize,
        source_map: String,
    },
    /// Legacy checkpoint record kept deserializable for older sessions.
    Checkpoint {
        label: String,
        #[serde(default)]
        auto: bool,
    },
    /// Legacy file mutation record kept deserializable for older sessions.
    FileMutation {
        path: PathBuf,
        #[serde(default)]
        before_hash: Option<String>,
        #[serde(default)]
        before_mode: Option<u32>,
        #[serde(default)]
        after_hash: Option<String>,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        deleted: bool,
    },
    /// Alarms the agent set, and what became of them.
    Alarm {
        // Nested: an alarm's `id` must not collide with the record's own.
        event: crate::agent::schedule::AlarmEvent,
    },
    /// Legacy shell coverage record kept deserializable for older sessions.
    Shell {
        #[serde(default)]
        tool_call_id: String,
        #[serde(flatten)]
        extra: serde_json::Map<String, serde_json::Value>,
    },
    /// Working plan updated by `update_plan` (survives compaction and rolls back with checkpoints).
    Plan {
        plan: crate::agent::plan::PlanState,
    },
    /// Machine-observed boundary crossing recorded automatically in-flight (observe-only).
    BoundaryEvent {
        event: crate::gap::evidence::BoundaryEvent,
    },
    /// Discretionary boundary escalation declared during review (survives recovery and rolls back with checkpoints).
    Escalation {
        escalation: crate::gap::evidence::BoundaryEscalation,
    },
    /// Plugin-persisted metadata/state; never enters LLM context, survives compaction and resume.
    PluginEntry {
        // RPC identity is independent of the surrounding journal row (e_N).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        plugin_entry_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        plugin_timestamp: Option<String>,
        plugin_id: String,
        kind: String,
        data: serde_json::Value,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionEntry {
    pub id: String,
    pub timestamp: String,
    #[serde(flatten)]
    pub payload: SessionPayload,
}

/// Bind a receipt to its own tool batch. Call IDs may repeat across requests.
pub(super) fn receipt_args(
    before: &[SessionEntry],
    name: &str,
    id: &str,
) -> Option<serde_json::Value> {
    for entry in before.iter().rev() {
        match &entry.payload {
            SessionPayload::Message {
                message: ChatMessage::Assistant { tool_calls, .. },
            } => {
                let call = tool_calls.iter().find(|c| c.name == name && c.id == id)?;
                return serde_json::from_str(&call.arguments).ok();
            }
            SessionPayload::Message {
                message: ChatMessage::User { .. },
            }
            | SessionPayload::Compaction { .. }
            | SessionPayload::Run { .. } => break,
            _ => {}
        }
    }
    None
}

// Keep one ordinary entry per line for external readers. Only multi-row
// appends need framing; an absent marker means a legacy or standalone row.
#[derive(Serialize, Deserialize)]
struct DiskRow<T> {
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "read_marker"
    )]
    _batch: Option<BatchMarker>,
    #[serde(flatten)]
    entry: T,
}

#[derive(Clone, Copy, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct BatchMarker {
    first: u64,
    index: usize,
    count: usize,
}

// Explicit null is corruption, not an unmarked row.
fn read_marker<'de, D: serde::Deserializer<'de>>(de: D) -> Result<Option<BatchMarker>, D::Error> {
    BatchMarker::deserialize(de).map(Some)
}

#[derive(Debug, Clone)]
pub struct SessionSummary {
    pub session_id: String,
    pub path: PathBuf,
    pub workspace_label: String,
    pub updated_at: String,
    pub modified: SystemTime,
    pub message_count: usize,
    pub checkpoint_count: usize,
    pub first_prompt: String,
}

// Per-frontend cache for display metadata only. Opening a session always
// replays the journal independently, including corruption and batch checks.
#[derive(Default)]
pub struct SessionListCache {
    entries: HashMap<PathBuf, CachedSessionDetails>,
}

struct CachedSessionDetails {
    modified: SystemTime,
    len: u64,
    details: SessionDetails,
}

#[derive(Clone, Default)]
struct SessionDetails {
    message_count: usize,
    checkpoint_count: usize,
    first_prompt: String,
}

#[derive(Debug)]
pub struct SessionStore {
    pub session_id: String,
    pub path: PathBuf,
    pub entries: Vec<SessionEntry>,
    // Keep a separate lock across renames, including the file restoration phase of rollback.
    // Do not unlink the sidecar or share its handle with spawned commands.
    writer: Option<fs::File>,
    pub(super) turn_id: uuid::Uuid,
    opened_digest: [u8; 32],
    needs_newline: bool,
    next_id: u64,
    write_failed: bool,
    // Length of the intact prefix when a crash cut the final record short.
    torn_at: Option<u64>,
}

// A concurrent probe or a fork before exec can briefly retain a lock.
// Never wait indefinitely for a session that may itself need our lock.
pub(super) fn retry_lock(
    acquire: impl Fn() -> Result<(), fs::TryLockError>,
) -> Result<(), fs::TryLockError> {
    for _ in 0..5 {
        match acquire() {
            Err(fs::TryLockError::WouldBlock) => {
                std::thread::sleep(std::time::Duration::from_millis(5))
            }
            result => return result,
        }
    }
    acquire()
}

impl SessionStore {
    pub fn create_new(cwd: &Path) -> Result<Self> {
        let dir = default_sessions_dir(cwd)?;
        loop {
            let stamp = Local::now().format("%y%m%d-%H%M%S").to_string();
            let random = uuid::Uuid::new_v4().simple().to_string();
            let path = dir.join(format!("{stamp}-{}.jsonl", &random[..6]));
            match private(OpenOptions::new().write(true).create_new(true)).open(&path) {
                Ok(_) => return Self::open_at(path),
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(e.into()),
            }
        }
    }

    pub fn open_by_id(cwd: &Path, id: &str) -> Result<Self> {
        let path = match Self::find_by_id_or_prefix(cwd, id)? {
            Some(p) => p,
            None => default_sessions_dir(cwd)?.join(format!("{id}.jsonl")),
        };
        Self::open_at(path)
    }

    pub fn find_by_id_or_prefix(cwd: &Path, query: &str) -> Result<Option<PathBuf>> {
        ensure!(
            !query.is_empty()
                && query
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_')),
            "Invalid session id '{query}'"
        );
        let current = default_sessions_dir(cwd)?;
        let local = current.join(format!("{query}.jsonl"));
        if local.is_file() {
            return Ok(Some(local));
        }
        // A subagent is assigned a workspace and an exact ID; keep its session
        // lookup workspace-local so it never silently redirects to another worktree.
        if std::env::var_os(super::cancel_chain::SUBAGENT).is_some() {
            let cwd = super::canonical_cwd(cwd)?;
            if let Some(dir) = legacy_dir(&cwd)? {
                let path = dir.join(format!("{query}.jsonl"));
                if path.is_file() && read_workspace(&path)?.as_deref() == Some(cwd.as_path()) {
                    return Ok(Some(path));
                }
            }
            return Ok(None);
        }
        let mut exact = Vec::new();
        let mut prefixes = Vec::new();
        let root = sessions_root_dir()?;
        if !root.try_exists()? {
            return Ok(None);
        }
        for dir in fs::read_dir(root)? {
            let dir = dir?.path();
            if !dir.is_dir() {
                continue;
            }
            for file in fs::read_dir(dir)? {
                let path = file?.path();
                if path.extension().and_then(|e| e.to_str()) != Some("jsonl") {
                    continue;
                }
                let id = path.file_stem().unwrap().to_string_lossy();
                if id == query {
                    exact.push(path);
                } else if id.starts_with(query) {
                    prefixes.push(path);
                }
            }
        }
        let mut matches = if exact.is_empty() { prefixes } else { exact };
        ensure!(
            matches.len() <= 1,
            "Ambiguous session '{query}'. Select it from /resume."
        );
        Ok(matches.pop())
    }

    pub fn stats(&self) -> (usize, usize, usize, usize) {
        let active_msgs = self.active_messages_with_ids().len();
        let total_entries = self.entries.len();
        let mut checkpoints = 0usize;
        let mut compactions = 0usize;
        for e in &self.entries {
            match e.payload {
                SessionPayload::Checkpoint { .. } => checkpoints += 1,
                SessionPayload::Compaction { .. } => compactions += 1,
                _ => {}
            }
        }
        (active_msgs, total_entries, checkpoints, compactions)
    }

    pub fn open_at(path: PathBuf) -> Result<Self> {
        let session_id = path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("session")
            .to_string();
        let bytes = read_log(&path)?;
        // Records end with a newline. Only an incomplete JSON value at EOF
        // is a torn append; damage anywhere else still refuses to load.
        let tail_at = bytes.iter().rposition(|b| *b == b'\n').map_or(0, |i| i + 1);
        let torn = !bytes[tail_at..].trim_ascii().is_empty()
            && serde_json::from_slice::<serde::de::IgnoredAny>(&bytes[tail_at..])
                .is_err_and(|error| error.is_eof());
        let intact = if torn { &bytes[..tail_at] } else { &bytes[..] };
        let text = std::str::from_utf8(intact)
            .with_context(|| format!("Invalid UTF-8 in {}", path.display()))?;
        let mut entries = Vec::new();
        let mut ids = std::collections::HashSet::new();
        let mut highest = 0u64;
        let mut pending = None;
        let mut offset = 0;
        for (i, line) in text.split_inclusive('\n').enumerate() {
            let start = offset;
            offset += line.len();
            if line.trim().is_empty() {
                continue;
            }
            let DiskRow {
                _batch: marker,
                entry,
            }: DiskRow<SessionEntry> = serde_json::from_str(line).with_context(|| {
                format!(
                    "Invalid session record at {}:{}; file left unchanged",
                    path.display(),
                    i + 1
                )
            })?;
            ensure!(
                ids.insert(entry.id.clone()),
                "Duplicate entry {} at {}:{}",
                entry.id,
                path.display(),
                i + 1
            );
            // Validate even rows that may later be discarded: only a valid
            // batch prefix ending at EOF is eligible for crash repair.
            if let Some(m) = marker {
                let (first, count, base, _, _) =
                    *pending.get_or_insert((m.first, m.count, entries.len(), start, highest));
                ensure!(
                    count >= 2
                        && m.first == first
                        && m.count == count
                        && m.index == entries.len() - base
                        && m.index < count
                        && first
                            .checked_add(m.index as u64)
                            .is_some_and(|id| entry.id == format!("e_{id}")),
                    "Invalid session batch at {}:{}",
                    path.display(),
                    i + 1
                );
                if m.index + 1 == count {
                    pending = None;
                }
            } else {
                ensure!(
                    pending.is_none(),
                    "Interrupted session batch at {}:{}",
                    path.display(),
                    i + 1
                );
            }
            if let Some(n) = entry
                .id
                .strip_prefix("e_")
                .and_then(|s| s.parse::<u64>().ok())
            {
                highest = highest.max(n);
            }
            entries.push(entry);
        }
        let mut torn_at = torn.then_some(tail_at as u64);
        if let Some((_, _, base, start, previous)) = pending {
            entries.truncate(base);
            highest = previous;
            torn_at = Some(start as u64);
        }
        Ok(Self {
            session_id,
            path,
            entries,
            writer: None,
            turn_id: uuid::Uuid::new_v4(),
            opened_digest: Sha256::digest(&bytes).into(),
            needs_newline: torn_at.is_none() && !intact.is_empty() && !intact.ends_with(b"\n"),
            next_id: highest.checked_add(1).context("Session ID overflow")?,
            write_failed: false,
            torn_at,
        })
    }

    /// The last append was cut short by a crash; the fragment is not in `entries`.
    pub fn is_torn(&self) -> bool {
        self.torn_at.is_some()
    }

    pub fn is_write_failed(&self) -> bool {
        self.write_failed
    }

    /// Every front end shows this when opening a session. Damage is tolerated
    /// here but never silent.
    pub fn torn_notice(&self) -> Option<String> {
        self.torn_at?;
        Some(format!(
            "{}:{}: last append was cut off by a crash and is ignored; the first write moves it to a .torn-* file next to the log",
            self.path.file_name()?.to_string_lossy(),
            self.entries.len() + 1
        ))
    }

    pub fn latest_for_cwd(cwd: &Path) -> Result<Option<Self>> {
        // Continuing a single session should not deserialize the whole workspace.
        let cwd = super::canonical_cwd(cwd)?;
        let current = default_sessions_dir(&cwd)?;
        let mut latest = None;
        let legacy = legacy_dir(&cwd)?;
        for dir in std::iter::once(&current).chain(legacy.iter()) {
            if !dir.try_exists()? {
                continue;
            }
            for item in fs::read_dir(dir)? {
                let item = item?;
                let path = item.path();
                if path.extension().and_then(|s| s.to_str()) != Some("jsonl")
                    || (dir != &current && read_workspace(&path)?.as_ref() != Some(&cwd))
                {
                    continue;
                }
                let meta = item.metadata()?;
                if !meta.is_file() || meta.len() == 0 {
                    continue;
                }
                let time = meta.modified()?;
                if latest.as_ref().is_none_or(|(last, _)| time > *last) {
                    latest = Some((time, path));
                }
            }
        }
        latest.map(|(_, path)| Self::open_at(path)).transpose()
    }

    /// Provider and model of the latest run.
    pub fn last_model(&self) -> Option<(crate::provider::types::ProviderKind, &str)> {
        self.entries.iter().rev().find_map(|e| match &e.payload {
            SessionPayload::Run {
                provider, model, ..
            } if !model.is_empty() => Some((*provider, model.as_str())),
            _ => None,
        })
    }

    pub fn workspace(&self, cwd: &Path) -> Result<PathBuf> {
        if let Some(saved) = read_workspace(&self.path)? {
            ensure!(
                // The stored path is canonical for the platform it was written
                // on; on Windows that form carries the verbatim prefix.
                saved.is_dir()
                    && (saved.canonicalize()? == saved || super::canonical_cwd(&saved)? == saved),
                "Session workspace unavailable: {}",
                saved.display()
            );
            return Ok(saved);
        }
        // Legacy files stored only a lossy folder name. Never infer their path from that name.
        let cwd = super::canonical_cwd(cwd)?;
        ensure!(
            legacy_dir(&cwd)?.is_some_and(|dir| self.path.parent() == Some(&dir)),
            "Legacy session has no recorded path. Open it explicitly from its original workspace."
        );
        ensure!(
            bind_workspace(&self.path.with_extension("cwd"), &cwd)?,
            "Workspace mismatch for {}",
            self.path.display()
        );
        Ok(cwd)
    }

    /// Delete only the selected journal; leave independent job logs and lock sidecars alone.
    pub fn delete_history(selected: &SessionSummary, current: &Path) -> Result<()> {
        Self::delete_history_in(&sessions_root_dir()?, selected, current)
    }

    fn delete_history_in(root: &Path, selected: &SessionSummary, current: &Path) -> Result<()> {
        let path = &selected.path;
        ensure!(path != current, "Cannot delete the current session");
        let root = root.canonicalize()?;
        let parent = path.parent().context("Missing session directory")?;
        ensure!(
            path.extension().is_some_and(|ext| ext == "jsonl")
                && parent.canonicalize()?.parent() == Some(root.as_path())
                && fs::symlink_metadata(parent)?.is_dir(),
            "Not a session history file"
        );
        if let Ok(current) = current.canonicalize() {
            ensure!(
                path.canonicalize()? != current,
                "Cannot delete the current session"
            );
        }
        let _lock =
            Self::lock_writer(path).context("Cannot delete a session that may still be in use")?;
        let meta = fs::symlink_metadata(path)?;
        ensure!(meta.is_file(), "Not a regular session history file");
        ensure!(
            meta.modified()? == selected.modified,
            "Session changed on disk; reopen /resume and try again"
        );
        ensure!(
            !super::jobs::list(&path.with_extension("jobs"))?
                .iter()
                .any(super::jobs::active),
            "Cannot delete a session with active background jobs"
        );
        super::shell::output::delete_archives(path)?;
        fs::remove_file(path)?;
        crate::agent::edit::sync_parent(path);
        Ok(())
    }

    fn lock_writer(path: &Path) -> Result<fs::File> {
        let lock = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .open(path.with_extension("lock"))?;
        retry_lock(|| lock.try_lock())
            .context("Session has another writer. Close it and try again.")?;
        Ok(lock)
    }

    pub fn begin_write(&mut self) -> Result<()> {
        ensure!(
            !self.write_failed,
            "Previous write failed. Reopen the session before continuing."
        );
        if self.writer.is_some() {
            return Ok(());
        }
        let lock = Self::lock_writer(&self.path)?;
        ensure!(
            self.opened_digest == <[u8; 32]>::from(Sha256::digest(read_log(&self.path)?)),
            "Session changed on disk. Reopen it before writing."
        );
        self.repair_torn_tail()?;
        super::shell::output::clear_staging(&self.path);
        self.writer = Some(lock);
        Ok(())
    }

    // Runs under the writer lock. The fragment is copied aside before removal.
    fn repair_torn_tail(&mut self) -> Result<()> {
        let Some(at) = self.torn_at else {
            return Ok(());
        };
        let bytes = read_log(&self.path)?;
        let aside = self.path.with_extension(format!(
            "torn-{}-{}",
            Utc::now().timestamp_millis(),
            uuid::Uuid::new_v4()
        ));
        let mut copy = private(OpenOptions::new().write(true).create_new(true)).open(&aside)?;
        copy.write_all(&bytes[at as usize..])?;
        copy.sync_all()?;
        crate::agent::edit::sync_parent(&aside);
        let log = OpenOptions::new().write(true).open(&self.path)?;
        log.set_len(at)?;
        log.sync_all()?;
        self.torn_at = None;
        Ok(())
    }

    pub fn latest_compaction_summary(&self) -> Option<&str> {
        for e in self.entries.iter().rev() {
            if let SessionPayload::Compaction { summary, .. } = &e.payload {
                return Some(summary.as_str());
            }
        }
        None
    }

    pub fn latest_plan(&self) -> Option<crate::agent::plan::PlanState> {
        for e in self.entries.iter().rev() {
            if let SessionPayload::Plan { plan } = &e.payload {
                return Some(plan.clone());
            }
        }
        None
    }

    pub fn find_tool_call_entry_id(&self, tool_name: &str, tool_call_id: &str) -> Option<String> {
        self.entries.iter().rev().find_map(|entry| {
            let SessionPayload::Message {
                message: ChatMessage::Assistant { tool_calls, .. },
            } = &entry.payload
            else {
                return None;
            };
            tool_calls
                .iter()
                .any(|call| call.name == tool_name && call.id == tool_call_id)
                .then(|| entry.id.clone())
        })
    }

    // The model also sees a synthetic summary. Never replay that as user input.
    pub fn transcript_messages(&self) -> impl Iterator<Item = ChatMessage> + '_ {
        self.entries[self.active_start_index()..]
            .iter()
            .filter_map(|entry| {
                if let SessionPayload::Message { message } = &entry.payload {
                    Some(message.clone())
                } else {
                    None
                }
            })
    }

    pub fn active_start_index(&self) -> usize {
        for e in self.entries.iter().rev() {
            if let SessionPayload::Compaction {
                kept_from_index, ..
            } = &e.payload
            {
                return (*kept_from_index).min(self.entries.len());
            }
        }
        0
    }

    pub fn append(&mut self, payload: SessionPayload) -> Result<SessionEntry> {
        self.append_all(vec![payload])?;
        Ok(self.entries.last().context("Nothing appended")?.clone())
    }

    /// One sync; replay admits a framed append only after its last row.
    pub fn append_all(&mut self, payloads: Vec<SessionPayload>) -> Result<()> {
        if payloads.is_empty() {
            return Ok(());
        }
        if let Some(parent) = self.path.parent() {
            fs::create_dir_all(parent)?;
        }
        self.begin_write()?;
        let timestamp = Utc::now().to_rfc3339();
        let mut next = self.next_id;
        let mut added = Vec::with_capacity(payloads.len());
        let mut buffer = String::from(if self.needs_newline { "\n" } else { "" });
        let count = payloads.len();
        for (index, mut payload) in payloads.into_iter().enumerate() {
            if let SessionPayload::Message {
                message: ChatMessage::Tool { content, .. },
            } = &mut payload
            {
                super::secrets::redact(content);
            }
            let entry = SessionEntry {
                id: format!("e_{next}"),
                timestamp: timestamp.clone(),
                payload,
            };
            next = next.checked_add(1).context("Session ID overflow")?;
            buffer.push_str(&serde_json::to_string(&DiskRow {
                _batch: (count > 1).then_some(BatchMarker {
                    first: self.next_id,
                    index,
                    count,
                }),
                entry: &entry,
            })?);
            buffer.push('\n');
            added.push(entry);
        }
        let mut file = private(OpenOptions::new().create(true).append(true)).open(&self.path)?;
        let before = file.metadata()?.len();
        self.write_failed = true;
        if let Err(error) = file.write_all(buffer.as_bytes()) {
            // A full disk leaves a fragment. Remove it so the log stays usable.
            if file.set_len(before).and_then(|_| file.sync_data()).is_ok() {
                self.write_failed = false;
            }
            return Err(error).context("Cannot append to session log");
        }
        file.sync_data()?;
        if before == 0 {
            crate::agent::edit::sync_parent(&self.path);
        }
        self.write_failed = false;
        self.needs_newline = false;
        self.next_id = next;
        self.entries.extend(added);
        Ok(())
    }

    #[cfg(test)]
    pub fn truncate_to(&mut self, len: usize) -> Result<()> {
        self.begin_write()?;
        let clamped = len.min(self.entries.len());
        if let Some(parent) = self.path.parent() {
            fs::create_dir_all(parent)?;
        }
        let tmp = self
            .path
            .with_extension(format!("jsonl.{}.tmp", std::process::id()));
        {
            let mut file =
                private(OpenOptions::new().write(true).create(true).truncate(true)).open(&tmp)?;
            for entry in &self.entries[..clamped] {
                let line = serde_json::to_string(entry)?;
                writeln!(file, "{line}")?;
            }
            file.sync_all()?;
        }
        fs::rename(&tmp, &self.path)?;
        crate::agent::edit::sync_parent(&self.path);
        self.entries.truncate(clamped);
        self.needs_newline = false;
        Ok(())
    }

    /// Number of `Message` entries appended strictly after the latest `Compaction`
    /// entry, or `None` if this session has not been compacted yet.
    pub fn messages_since_last_compaction(&self) -> Option<usize> {
        let comp_idx = self
            .entries
            .iter()
            .rposition(|e| matches!(e.payload, SessionPayload::Compaction { .. }))?;
        Some(
            self.entries[comp_idx + 1..]
                .iter()
                .filter(|e| matches!(e.payload, SessionPayload::Message { .. }))
                .count(),
        )
    }

    pub(super) fn model_messages_with_ids(&self) -> Vec<(String, ChatMessage)> {
        let mut items = self.active_messages_with_ids();
        super::exploration::project(&mut items);
        super::edit::receipt::project(&mut items);
        items
    }

    pub fn active_messages_with_ids(&self) -> Vec<(String, ChatMessage)> {
        let last_compaction = self.entries.iter().enumerate().rev().find_map(|(idx, e)| {
            if let SessionPayload::Compaction {
                summary,
                kept_from_index,
                ..
            } = &e.payload
            {
                Some((idx, summary, *kept_from_index))
            } else {
                None
            }
        });

        let mut out = Vec::new();
        let start = if let Some((comp_idx, summary, kept_from)) = last_compaction {
            out.push((
                self.entries[comp_idx].id.clone(),
                ChatMessage::user(format!("[Compacted Session Summary]\n{summary}")),
            ));
            kept_from.min(self.entries.len())
        } else {
            0
        };

        // Older compactions could split an assistant/tool batch. Recover the
        // complete batch from the journal when reopening one of those sessions.
        let mut start = start;
        if matches!(self.entries.get(start).map(|e| &e.payload),
            Some(SessionPayload::Message { message: ChatMessage::Tool { .. } }))
            && let Some(owner) = self.entries[..start].iter().rposition(|e|
                matches!(&e.payload, SessionPayload::Message { message: ChatMessage::Assistant { tool_calls,.. } } if !tool_calls.is_empty()))
        {
            start = owner;
        }
        for e in &self.entries[start..] {
            if let SessionPayload::Message { message } = &e.payload {
                out.push((e.id.clone(), message.clone()));
            }
        }
        out
    }

    pub fn latest_gap_state(&self) -> Option<GapState> {
        for e in self.entries.iter().rev() {
            if let SessionPayload::GapState { state } = &e.payload {
                return state.clone();
            }
        }
        None
    }

    fn resolve_history_ref_text(
        &self,
        entry_id: &str,
        tool_call_id: Option<&str>,
    ) -> Result<std::borrow::Cow<'_, str>> {
        let entry = self
            .entries
            .iter()
            .find(|e| e.id == entry_id)
            .ok_or_else(|| {
                anyhow!("not_found: entry '{entry_id}' does not exist in active session")
            })?;

        match &entry.payload {
            SessionPayload::Message {
                message:
                    ChatMessage::Tool {
                        tool_call_id: actual_id,
                        content,
                        ..
                    },
            } => {
                if let Some(expected) = tool_call_id
                    && expected != actual_id
                {
                    return Err(anyhow!(
                        "not_found: toolCallId mismatch for entry '{entry_id}'"
                    ));
                }
                // Stubs exist only in requests, never in the log, so output that
                // merely mentions one is ordinary output.
                Ok(std::borrow::Cow::Borrowed(content.as_str()))
            }
            SessionPayload::Message {
                message:
                    ChatMessage::Assistant {
                        content,
                        tool_calls,
                        ..
                    },
            } => match tool_call_id {
                None => {
                    if content.trim().is_empty() && !tool_calls.is_empty() {
                        let calls = tool_calls
                            .iter()
                            .map(|c| format!("{} ({})", c.id, c.name))
                            .collect::<Vec<_>>()
                            .join(", ");
                        Ok(std::borrow::Cow::Owned(format!(
                            "[Assistant entry {entry_id} has no text content; tool calls: {calls}. Pass toolCallId to history_ref to inspect arguments.]"
                        )))
                    } else {
                        Ok(std::borrow::Cow::Borrowed(content.as_str()))
                    }
                }
                Some(id) => tool_calls
                    .iter()
                    .find(|call| call.id == id)
                    .map(|call| std::borrow::Cow::Borrowed(call.arguments.as_str()))
                    .ok_or_else(|| {
                        anyhow!("not_found: toolCallId mismatch for entry '{entry_id}'")
                    }),
            },
            SessionPayload::Message {
                message: ChatMessage::User { content, .. },
            } if tool_call_id.is_none() => Ok(std::borrow::Cow::Borrowed(content.as_str())),
            SessionPayload::Compaction { summary, .. } if tool_call_id.is_none() => {
                Ok(std::borrow::Cow::Borrowed(summary.as_str()))
            }
            _ => Err(anyhow!(
                "not_found: entry '{entry_id}' is not a recoverable message, tool output or compaction"
            )),
        }
    }

    /// Mechanically dereferences a historical entry by entryId: a tool output, a
    /// message, a compaction summary or, with toolCallId, the arguments of a call.
    pub fn deref_history_ref(
        &self,
        entry_id: &str,
        tool_call_id: Option<&str>,
        offset: usize,
    ) -> Result<String> {
        let full_text = self.resolve_history_ref_text(entry_id, tool_call_id)?;
        let chars: Vec<char> = full_text.chars().collect();
        let total = chars.len();
        if offset > total {
            return Err(anyhow!(
                "not_found: offset {offset} exceeds entry length {total}"
            ));
        }
        let end = (offset + HISTORY_REF_PAGE_CHARS).min(total);
        let slice: String = chars[offset..end].iter().collect();
        if end < total {
            Ok(format!(
                "{slice}\n\n[history_ref page {offset}..{end}/{total}; call history_ref with offset={end} for more]"
            ))
        } else {
            Ok(slice)
        }
    }

    /// Search a historical session entry by regex (with literal fallback) and
    /// return matching lines with optional context and char-offset pagination.
    pub fn search_history_ref(
        &self,
        entry_id: &str,
        tool_call_id: Option<&str>,
        pattern: &str,
        offset: usize,
        context: usize,
    ) -> Result<String> {
        let full_text = self.resolve_history_ref_text(entry_id, tool_call_id)?;
        let total = full_text.chars().count();
        if offset > total {
            return Err(anyhow!(
                "not_found: offset {offset} exceeds entry length {total}"
            ));
        }
        let byte_start = full_text
            .char_indices()
            .nth(offset)
            .map(|(idx, _)| idx)
            .unwrap_or(full_text.len());
        let slice = &full_text[byte_start..];
        let result =
            crate::agent::shell::output::search_text_lines(slice, pattern, offset, false, context)?;
        if result.match_count == 0 {
            return Ok(format!(
                "[history_ref search {pattern:?} in chars {offset}..{total}/{total}: 0 matches]"
            ));
        }
        let header = if let Some(next) = result.next_offset {
            format!(
                "[history_ref search {pattern:?} in chars {offset}..{total}/{total}: showing {} of {} matching line(s); call history_ref with offset={next} and same pattern for more]",
                result.shown_matches, result.match_count
            )
        } else {
            format!(
                "[history_ref search {pattern:?} in chars {offset}..{total}/{total}: {} matching line(s)]",
                result.match_count
            )
        };
        Ok(format!("{header}\n{}", result.body))
    }
}

/// Logs hold everything the tools returned, credentials included.
fn private(options: &mut OpenOptions) -> &mut OpenOptions {
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(options, 0o600);
    options
}

/// Closing the common root also covers logs written by earlier versions.
fn restrict(dir: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if fs::metadata(dir).is_ok_and(|m| m.permissions().mode() & 0o077 != 0) {
            let _ = fs::set_permissions(dir, fs::Permissions::from_mode(0o700));
        }
    }
    #[cfg(not(unix))]
    let _ = dir;
}

fn sessions_root_dir() -> Result<PathBuf> {
    let home =
        crate::agent::home_dir().ok_or_else(|| anyhow!("Could not determine home directory"))?;
    Ok(home.join(".gap-harness").join("sessions"))
}

fn read_log(path: &Path) -> Result<Vec<u8>> {
    match fs::read(path) {
        Ok(bytes) => Ok(bytes),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(e) => Err(e).with_context(|| format!("Cannot read {}", path.display())),
    }
}

// Compare and claim under one lock, including when two workspaces share a prefix.
fn bind_workspace(file: &Path, cwd: &Path) -> Result<bool> {
    let lock = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(file.with_extension("binding-lock"))?;
    lock.lock()?;
    if file.try_exists()? {
        return Ok(fs::read_to_string(file)? == cwd.to_str().context("Non-UTF8 workspace")?);
    } else {
        let tmp = file.with_extension("binding-tmp");
        fs::write(&tmp, cwd.to_str().context("Non-UTF8 workspace")?)?;
        fs::rename(tmp, file)?;
    }
    Ok(true)
}

fn read_workspace(path: &Path) -> Result<Option<PathBuf>> {
    let dir = path.parent().context("Missing session directory")?;
    let mut file = dir.join(".cwd");
    if !file.try_exists()? {
        file = path.with_extension("cwd");
    }
    if !file.try_exists()? {
        return Ok(None);
    }
    Ok(Some(PathBuf::from(fs::read_to_string(file)?)))
}

fn default_sessions_dir(cwd: &Path) -> Result<PathBuf> {
    let cwd = super::canonical_cwd(cwd)?;
    ensure!(
        cwd.is_dir(),
        "Workspace is not a directory: {}",
        cwd.display()
    );
    let root = sessions_root_dir()?;
    fs::create_dir_all(&root)?;
    restrict(&root);
    let name: String = cwd
        .file_name()
        .unwrap_or_default()
        .to_string_lossy()
        .chars()
        .take(24)
        .map(|c| {
            if c.is_alphanumeric() || c == '_' {
                c
            } else {
                '-'
            }
        })
        .collect();
    let name = name.trim_matches('-');
    let name = if name.is_empty() { "workspace" } else { name };
    let hash = crate::agent::edit::sha256_hex(cwd.as_os_str().as_encoded_bytes());
    for len in (8..=hash.len()).step_by(4) {
        let dir = root.join(format!("{name}-{}", &hash[..len]));
        fs::create_dir_all(&dir)?;
        if bind_workspace(&dir.join(".cwd"), &cwd)? {
            return Ok(dir);
        }
    }
    anyhow::bail!(
        "Unable to allocate a session directory for {}",
        cwd.display()
    )
}

fn legacy_dir(cwd: &Path) -> Result<Option<PathBuf>> {
    let root = sessions_root_dir()?;
    let slug: String = cwd
        .to_string_lossy()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
        .collect();
    let trimmed = slug.trim_matches('_');
    let folder = if trimmed.is_empty() { "root" } else { trimmed };
    // A legacy directory name could not exceed a single filesystem component.
    Ok((folder.len() <= 255).then(|| root.join(folder)))
}

impl SessionListCache {
    pub fn forget(&mut self, path: &Path) {
        self.entries.remove(path);
    }

    pub fn list_for_cwd(&mut self, cwd: &Path) -> Result<Vec<SessionSummary>> {
        let cwd = super::canonical_cwd(cwd)?;
        let mut items = self.list_in_dir(&default_sessions_dir(&cwd)?, None)?;
        if let Some(dir) = legacy_dir(&cwd)? {
            items.extend(self.list_in_dir(&dir, Some(&cwd))?);
        }
        items.sort_by_key(|s| std::cmp::Reverse(s.modified));
        Ok(items)
    }

    pub fn list_all(&mut self) -> Result<Vec<SessionSummary>> {
        let root = sessions_root_dir()?;
        if !root.exists() {
            return Ok(Vec::new());
        }
        let mut all = Vec::new();
        for entry in fs::read_dir(&root)? {
            let p = entry?.path();
            if p.is_dir() {
                all.extend(self.list_in_dir(&p, None)?);
            }
        }
        all.sort_by_key(|s| std::cmp::Reverse(s.modified));
        Ok(all)
    }

    fn details(&mut self, path: &Path, meta: &fs::Metadata) -> SessionDetails {
        let modified = meta.modified().ok();
        let len = meta.len();
        if let Some(cached) = self.entries.get(path) {
            if Some(cached.modified) == modified && cached.len == len {
                return cached.details.clone();
            }
            self.entries.remove(path);
        }
        let Ok(store) = SessionStore::open_at(path.to_path_buf()) else {
            return SessionDetails {
                first_prompt: "[Unreadable session – select for details]".into(),
                ..Default::default()
            };
        };
        let mut details = SessionDetails::default();
        for entry in &store.entries {
            match &entry.payload {
                SessionPayload::Message { message } => {
                    details.message_count += 1;
                    if details.first_prompt.is_empty()
                        && let ChatMessage::User { content, .. } = message
                    {
                        let one_line = content.split_whitespace().collect::<Vec<_>>().join(" ");
                        details.first_prompt = one_line.chars().take(80).collect();
                    }
                }
                SessionPayload::Checkpoint { .. } => details.checkpoint_count += 1,
                _ => {}
            }
        }
        if details.first_prompt.is_empty() {
            details.first_prompt = "(empty)".into();
        }
        if let Some(modified) = modified
            && !store.is_torn()
            && self.entries.len() < 4096
            && fs::metadata(path)
                .is_ok_and(|after| after.len() == len && after.modified().ok() == Some(modified))
        {
            self.entries.insert(
                path.to_path_buf(),
                CachedSessionDetails {
                    modified,
                    len,
                    details: details.clone(),
                },
            );
        }
        details
    }

    fn list_in_dir(&mut self, dir: &Path, expected: Option<&Path>) -> Result<Vec<SessionSummary>> {
        if !dir.exists() {
            return Ok(Vec::new());
        }
        let ws_label = dir
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("workspace")
            .to_string();
        let mut out = Vec::new();
        for entry in fs::read_dir(dir)?.flatten() {
            let p = entry.path();
            if p.extension().and_then(|s| s.to_str()) != Some("jsonl") {
                continue;
            }
            let workspace = read_workspace(&p)?;
            if expected.is_some() && workspace.as_deref() != expected {
                continue;
            }
            let Ok(meta) = entry.metadata() else { continue };
            if meta.len() == 0 {
                continue;
            }
            let modified = meta.modified().unwrap_or(SystemTime::UNIX_EPOCH);
            let dt: DateTime<Local> = DateTime::<Local>::from(modified);
            let updated_at = dt.format("%Y-%m-%d %H:%M").to_string();

            let details = self.details(&p, &meta);
            out.push(SessionSummary {
                session_id: p.file_stem().unwrap().to_string_lossy().into_owned(),
                path: p.clone(),
                workspace_label: workspace
                    .map(|p| p.display().to_string())
                    .unwrap_or_else(|| format!("legacy: {ws_label}")),
                updated_at,
                modified,
                message_count: details.message_count,
                checkpoint_count: details.checkpoint_count,
                first_prompt: details.first_prompt,
            });
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn session_list_cache_refreshes_after_append_and_never_caches_corruption() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("test.jsonl");
        let mut store = SessionStore::open_at(path.clone())?;
        store.append(SessionPayload::Message {
            message: ChatMessage::user("first prompt".to_string()),
        })?;
        let mut cache = SessionListCache::default();
        let first = cache.list_in_dir(dir.path(), None)?;
        assert_eq!(first[0].first_prompt, "first prompt");
        assert_eq!(first[0].message_count, 1);
        assert_eq!(cache.entries.len(), 1);
        assert_eq!(cache.list_in_dir(dir.path(), None)?[0].message_count, 1);

        store.append(checkpoint())?;
        assert_eq!(cache.list_in_dir(dir.path(), None)?[0].checkpoint_count, 1);
        drop(store);
        fs::write(&path, "{invalid-json}\n")?;
        let corrupt = cache.list_in_dir(dir.path(), None)?;
        assert!(corrupt[0].first_prompt.contains("Unreadable session"));
        assert!(cache.entries.is_empty());
        assert!(SessionStore::open_at(path).is_err());
        Ok(())
    }

    #[test]
    fn delete_history_rejects_current_locked_and_changed_sessions() -> Result<()> {
        let root = tempfile::tempdir()?;
        let folder = root.path().join("workspace");
        fs::create_dir(&folder)?;
        let path = folder.join("old.jsonl");
        let mut store = SessionStore::open_at(path.clone())?;
        store.append(checkpoint())?;
        let mut cache = SessionListCache::default();
        let selected = cache.list_in_dir(&folder, None)?.remove(0);
        let other = folder.join("other.jsonl");
        let delete =
            |current: &Path| SessionStore::delete_history_in(root.path(), &selected, current);
        assert!(
            delete(&path)
                .unwrap_err()
                .to_string()
                .contains("current session")
        );
        assert!(format!("{:#}", delete(&other).unwrap_err()).contains("another writer"));
        assert!(path.is_file());
        drop(store);

        let mut stale = selected.clone();
        stale.modified -= std::time::Duration::from_secs(1);
        assert!(
            SessionStore::delete_history_in(root.path(), &stale, &other)
                .unwrap_err()
                .to_string()
                .contains("changed on disk")
        );
        assert!(path.is_file());
        let jobs = path.with_extension("jobs");
        let archive = folder.join("old.jsonl.bash-output-00");
        let staging = folder.join("old.jsonl.bash-staging-31");
        fs::write(&archive, "output")?;
        fs::write(&staging, "partial")?;
        let job = jobs.join(uuid::Uuid::new_v4().to_string());
        fs::create_dir_all(&job)?;
        fs::write(job.join("status.json"), r#"{"status":"starting"}"#)?;
        assert!(
            delete(&other)
                .unwrap_err()
                .to_string()
                .contains("active background jobs")
        );
        assert!(path.is_file());
        fs::write(job.join("status.json"), r#"{"status":"completed"}"#)?;
        assert!(archive.exists() && staging.exists());
        delete(&other)?;
        assert!(!archive.exists() && !staging.exists());
        assert!(job.join("status.json").is_file());
        assert!(!path.exists());
        assert!(path.with_extension("lock").exists());
        assert!(path.with_extension("jobs").is_dir());
        assert!(cache.list_in_dir(&folder, None)?.is_empty());
        Ok(())
    }

    fn checkpoint() -> SessionPayload {
        SessionPayload::Checkpoint {
            label: "test".into(),
            auto: false,
        }
    }

    #[test]
    fn fresh_home_opens_named_session() -> Result<()> {
        const CHILD: &str = "GAP_TEST_FRESH_HOME_CHILD";
        if std::env::var_os(CHILD).is_some() {
            let cwd = crate::agent::home_dir().unwrap();
            assert!(!sessions_root_dir()?.exists());
            let project = cwd.join("flux raider");
            fs::create_dir(&project)?;
            let first = SessionStore::create_new(&project)?;
            let dir = first.path.parent().unwrap();
            let name = dir.file_name().unwrap().to_string_lossy();
            assert!(regex::Regex::new(r"^flux-raider-[a-f0-9]{8}$")?.is_match(&name));
            assert!(regex::Regex::new(r"^\d{6}-\d{6}-[a-f0-9]{6}$")?.is_match(&first.session_id));
            assert!(first.path.is_file());
            assert_eq!(
                first.workspace(&cwd)?,
                super::super::canonical_cwd(&project)?
            );
            assert_ne!(first.path, SessionStore::create_new(&project)?.path);
            fs::write(dir.join(".cwd"), cwd.to_string_lossy().as_bytes())?;
            let extended = default_sessions_dir(&project)?;
            assert_eq!(extended.file_name().unwrap().len(), name.len() + 4);
            assert_eq!(extended, default_sessions_dir(&project)?);
            let mut session = SessionStore::open_by_id(&cwd, "first")?;
            session.append(checkpoint())?;
            assert_eq!(SessionStore::open_by_id(&cwd, "first")?.entries.len(), 1);
        } else {
            let dir = tempfile::tempdir()?;
            assert!(
                std::process::Command::new(std::env::current_exe()?)
                    .arg("fresh_home_opens_named_session")
                    .env(CHILD, "1")
                    .env("GAP_HOME", dir.path())
                    .env_remove(super::super::cancel_chain::SUBAGENT)
                    .status()?
                    .success()
            );
        }
        Ok(())
    }

    #[test]
    fn randomized_batch_crash_replays_only_complete_commits() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("日志.jsonl");
        let open = || SessionStore::open_at(path.clone());
        let mut store = open()?;
        store.append(checkpoint())?;
        let base = fs::read(&path)?;
        store.append_all(
            (0..4)
                .map(|i| SessionPayload::Checkpoint {
                    label: format!("约束🦀 {i}\n\t\0\\\""),
                    auto: true,
                })
                .collect(),
        )?;
        drop(store);
        let log = fs::read(&path)?;
        let mut seed = 0x57ab_37c1_u32;
        for i in 0..192 {
            seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
            let cut = match i {
                0..=2 => log.len() - i,
                _ => base.len() + seed as usize % (log.len() - base.len()),
            };
            fs::write(&path, &log[..cut])?;
            let expected = if cut >= log.len() - 1 { 5 } else { 1 };
            let mut recovered = open().with_context(|| format!("cut={cut}"))?;
            assert_eq!(recovered.entries.len(), expected, "cut={cut}");
            assert_eq!(fs::read(&path)?, log[..cut]);
            if i < 3 || i % 16 == 0 {
                let id = recovered.append(checkpoint())?.id;
                assert_eq!(id, format!("e_{}", expected + 1));
                drop(recovered);
                assert_eq!(open()?.entries.len(), expected + 1);
                assert!(fs::read(&path)?.starts_with(&base));
            }
        }
        Ok(())
    }

    #[test]
    fn batch_replay_repairs_from_first_row_and_rejects_corruption() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("log.jsonl");
        let open = || SessionStore::open_at(path.clone());
        let mut store = open()?;
        store.append(checkpoint())?;
        let prefix = fs::read_to_string(&path)?;
        store.append_all(vec![
            SessionPayload::WorkerChanges {
                paths: vec!["file".into()],
            },
            SessionPayload::AutoVerify {
                process: None,
                command: "test".into(),
                cwd: ".".into(),
                is_error: false,
                output: "ok".into(),
            },
        ])?;
        drop(store);
        let log = fs::read_to_string(&path)?;
        assert_eq!(open()?.entries.len(), 3);
        let rows = log
            .lines()
            .map(serde_json::from_str::<serde_json::Value>)
            .collect::<Result<Vec<_>, _>>()?;
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[1]["type"], "worker_changes");
        assert_eq!(rows[2]["type"], "auto_verify");
        for bad in [
            log.replace("\"index\":1", "\"index\":0"),
            log.replace("auto_verify", "unknown"),
            log.replace("e_3", "e_1"),
        ] {
            fs::write(&path, &bad)?;
            assert!(open().is_err());
            assert_eq!(fs::read_to_string(&path)?, bad);
        }
        let boundary = log.trim_end().rfind('\n').unwrap() + 1;
        for cut in [boundary - 1, boundary + 8, boundary] {
            fs::write(&path, &log[..cut])?;
            let session = open()?;
            assert!(session.is_torn());
            assert_eq!(session.entries.len(), 1);
            assert_eq!(fs::read_to_string(&path)?, &log[..cut]);
        }
        assert_eq!(open()?.append(checkpoint())?.id, "e_2");
        assert_eq!(open()?.entries.len(), 2);
        let saved = fs::read_dir(dir.path())?
            .flatten()
            .map(|e| e.path())
            .find(|p| p.to_string_lossy().contains(".torn-"))
            .unwrap();
        assert_eq!(fs::read_to_string(saved)?, &log[prefix.len()..boundary]);
        Ok(())
    }

    #[test]
    fn killed_session_writer_releases_lock_with_live_descendant() -> Result<()> {
        use crate::agent::edit::lock_test::{self, TestChild, command, mark, until_mark};

        const TEST: &str = concat!(
            module_path!(),
            "::killed_session_writer_releases_lock_with_live_descendant"
        );
        if let Some(role) = lock_test::role() {
            let cwd = std::env::current_dir()?;
            let path = cwd.join("crash.jsonl");
            match role.as_str() {
                "descendant" => return lock_test::descendant(&cwd),
                "holder" => {
                    let mut writer = SessionStore::open_at(path)?;
                    assert_eq!(writer.append(checkpoint())?.id, "e_1");
                    let _descendant = TestChild::spawn(&mut command(&cwd, TEST, "descendant")?)?;
                    mark(&cwd, "holder-ready")?;
                    until_mark(&cwd, "holder-stop")?;
                    drop(writer);
                }
                "contender" => {
                    let mut store = SessionStore::open_at(path)?;
                    assert_eq!(store.entries.len(), 1);
                    let error = store.append(checkpoint()).unwrap_err();
                    assert!(
                        matches!(
                            error.downcast_ref::<fs::TryLockError>(),
                            Some(fs::TryLockError::WouldBlock)
                        ),
                        "{error:#}"
                    );
                }
                "recovery" => {
                    let mut store = SessionStore::open_at(path)?;
                    assert_eq!(store.entries.len(), 1);
                    assert_eq!(store.append(checkpoint())?.id, "e_2");
                }
                _ => anyhow::bail!("unknown crash-lock role: {role}"),
            }
            return Ok(());
        }

        let dir = tempfile::tempdir()?;
        let cwd = dir.path();
        let mut holder = TestChild::spawn(&mut command(cwd, TEST, "holder")?)?;
        until_mark(cwd, "holder-ready")?;
        until_mark(cwd, "descendant-ready")?;
        assert!(
            TestChild::spawn(&mut command(cwd, TEST, "contender")?)?
                .wait()?
                .success()
        );
        let path = cwd.join("crash.jsonl");
        let original = fs::read(&path)?;
        holder.kill_holder()?;
        assert!(
            TestChild::spawn(&mut command(cwd, TEST, "recovery")?)?
                .wait()?
                .success()
        );
        assert_eq!(SessionStore::open_at(path.clone())?.entries.len(), 2);
        assert!(fs::read(path)?.starts_with(&original));
        mark(cwd, "descendant-stop")?;
        until_mark(cwd, "descendant-done")?;
        Ok(())
    }

    #[test]
    fn writers_reject_contention_and_stale_snapshots() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("log.jsonl");
        let mut a = SessionStore::open_at(path.clone()).unwrap();
        let mut b = SessionStore::open_at(path.clone()).unwrap();
        a.append(checkpoint()).unwrap();
        assert!(
            b.append(checkpoint())
                .unwrap_err()
                .to_string()
                .contains("another writer")
        );
        drop(a);
        assert!(
            b.truncate_to(0)
                .unwrap_err()
                .to_string()
                .contains("changed on disk")
        );
        let mut fresh = SessionStore::open_at(path).unwrap();
        assert_eq!(fresh.append(checkpoint()).unwrap().id, "e_2");
    }

    #[test]
    fn invalid_and_duplicate_records_leave_source_untouched() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("log.jsonl");
        let row = r#"{"id":"e_3","timestamp":"now","type":"checkpoint","label":"ok","auto":false}"#;
        for data in [
            format!("{row}\n{{\n"),
            format!("{row}\n{{}}"),
            format!("{row}\ninvalid"),
            format!("{row}\ninvalid\n{row}"),
            format!("{row}\n{row}"),
        ] {
            fs::write(&path, &data).unwrap();
            assert!(
                SessionStore::open_at(path.clone())
                    .unwrap_err()
                    .to_string()
                    .contains(":2")
            );
            assert_eq!(fs::read_to_string(&path).unwrap(), data);
        }
        fs::write(&path, row).unwrap();
        let mut session = SessionStore::open_at(path.clone()).unwrap();
        assert_eq!(session.append(checkpoint()).unwrap().id, "e_4");
        assert_eq!(SessionStore::open_at(path).unwrap().entries.len(), 2);
    }

    #[test]
    fn torn_final_append_is_set_aside_on_first_write_only() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("log.jsonl");
        SessionStore::open_at(path.clone())
            .unwrap()
            .append(checkpoint())
            .unwrap();
        let whole = fs::read(&path).unwrap();
        // A cut inside a multi-byte character must not matter either.
        let torn = [&whole[..], b"{\"id\":\"e_2\",\"label\":\"\xe4\xbd"].concat();
        fs::write(&path, &torn).unwrap();
        let mut session = SessionStore::open_at(path.clone()).unwrap();
        assert!(session.is_torn() && session.entries.len() == 1);
        assert_eq!(
            fs::read(&path).unwrap(),
            torn,
            "opening must stay read-only"
        );
        assert_eq!(session.append(checkpoint()).unwrap().id, "e_2");
        assert!(fs::read(&path).unwrap().starts_with(&whole));
        assert_eq!(SessionStore::open_at(path).unwrap().entries.len(), 2);
        let aside = fs::read_dir(dir.path())
            .unwrap()
            .filter(|e| {
                e.as_ref()
                    .unwrap()
                    .file_name()
                    .to_string_lossy()
                    .contains("torn-")
            })
            .count();
        assert_eq!(aside, 1);
    }

    #[test]
    fn roundtrips_jsonl_and_derefs_history_ref() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test.jsonl");
        let mut store = SessionStore::open_at(path.clone()).unwrap();
        let big = "a".repeat(25_000);
        let entry = store
            .append(SessionPayload::Message {
                message: ChatMessage::Tool {
                    process: None,
                    tool_call_id: "tc_1".into(),
                    tool_name: "read".into(),
                    content: big,
                    is_error: false,
                    images: Vec::new(),
                },
            })
            .unwrap();

        let reloaded = SessionStore::open_at(path).unwrap();
        let page1 = reloaded
            .deref_history_ref(&entry.id, Some("tc_1"), 0)
            .unwrap();
        assert!(page1.contains("offset=20000"));
        let page2 = reloaded
            .deref_history_ref(&entry.id, Some("tc_1"), 20_000)
            .unwrap();
        assert_eq!(page2.len(), 5_000);
        assert!(
            reloaded
                .deref_history_ref(&entry.id, Some("wrong"), 0)
                .is_err()
        );
    }

    #[test]
    fn search_history_ref_matches_regex_literal_and_paginates() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("search.jsonl");
        let mut store = SessionStore::open_at(path).unwrap();
        let mut body = String::new();
        for i in 0..35 {
            body.push_str(&format!("entry line {i:02} {}\n", "z".repeat(500)));
        }
        let entry = store
            .append(SessionPayload::Message {
                message: ChatMessage::Tool {
                    process: None,
                    tool_call_id: "tc_s".into(),
                    tool_name: "read".into(),
                    content: body,
                    is_error: false,
                    images: Vec::new(),
                },
            })
            .unwrap();

        let miss = store
            .search_history_ref(&entry.id, Some("tc_s"), "missing_token", 0, 1)
            .unwrap();
        assert!(miss.contains("0 matches"), "{miss}");

        let p1 = store
            .search_history_ref(&entry.id, Some("tc_s"), r"entry line \d\d", 0, 0)
            .unwrap();
        assert!(
            p1.contains("showing ") && p1.contains(" of 35 matching line(s)"),
            "{p1}"
        );
        let next_off: usize = p1
            .split("offset=")
            .nth(1)
            .unwrap()
            .split(' ')
            .next()
            .unwrap()
            .parse()
            .unwrap();
        let p2 = store
            .search_history_ref(&entry.id, Some("tc_s"), r"entry line \d\d", next_off, 0)
            .unwrap();
        assert!(!p2.contains("entry line 00"), "{p2}");
    }

    #[test]
    fn everything_a_reduced_request_points_at_can_be_recovered() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = SessionStore::open_at(dir.path().join("test.jsonl")).unwrap();
        let arguments = format!(r#"{{"command":"{}"}}"#, "x".repeat(9_000));
        let messages = [
            ChatMessage::user("the request"),
            ChatMessage::Assistant {
                content: "the plan".into(),
                thinking: String::new(),
                tool_calls: vec![crate::provider::types::ToolCall {
                    id: "tc".into(),
                    name: "bash".into(),
                    arguments: arguments.clone(),
                }],
                anthropic: None,
                responses: None,
            },
            ChatMessage::Tool {
                process: None,
                tool_call_id: "tc".into(),
                tool_name: "bash".into(),
                content: "source of the pruner: [pruned via history_ref: ...]".into(),
                is_error: false,
                images: Vec::new(),
            },
        ];
        let ids: Vec<String> = messages
            .into_iter()
            .map(|message| {
                store
                    .append(SessionPayload::Message { message })
                    .unwrap()
                    .id
            })
            .collect();
        let get = |i: usize, call| store.deref_history_ref(&ids[i], call, 0);
        assert_eq!(get(0, None).unwrap(), "the request");
        assert_eq!(get(1, None).unwrap(), "the plan");
        assert_eq!(get(1, Some("tc")).unwrap(), arguments);
        assert!(get(1, Some("other")).is_err());
        assert!(get(2, Some("tc")).unwrap().contains("source of the pruner"));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode =
                |s: &SessionStore| fs::metadata(&s.path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode(&store), 0o600);
            store.truncate_to(1).unwrap();
            assert_eq!(mode(&store), 0o600);
        }
    }
}
