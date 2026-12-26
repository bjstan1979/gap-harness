//! Session-local jobs. A detached worker owns the process group and its output.
//! Cancellation uses a file rather than trusting a persisted PID after a restart.
use super::{edit::atomic_write_checked, session::SessionStore};
use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use std::{
    collections::VecDeque,
    fs,
    io::{Read, Write},
    path::{Path, PathBuf},
    process::Stdio,
    time::{Duration, Instant},
};
use tokio::{io::AsyncReadExt, sync::watch};

const TAIL: usize = 24_000;
const LOG: &str = "output.log";
const MAX_LOG_BYTES: u64 = 256 * 1024 * 1024;
const DEFAULT_TIMEOUT_SECS: u64 = 86_400;
const MAX_TIMEOUT_SECS: u64 = 604_800;
const MAX_LISTED: usize = 30;
/// Between asking a job to stop and killing it. Shorter than what `cancel` waits.
const STOP_GRACE: Duration = Duration::from_millis(1500);

pub fn root(session: &SessionStore) -> PathBuf {
    session.path.with_extension("jobs")
}

/// All output goes to a plain file the agent can read and search. The end of it
/// is also kept at hand for the status record.
#[derive(Default)]
struct Output {
    tail: VecDeque<u8>,
    total: u64,
    file: Option<fs::File>,
    saved: u64,
    write_errors: u8,
    stop_reason: Option<String>,
}

impl Output {
    fn create(path: &Path) -> Self {
        Self {
            file: fs::File::create_new(path.join(LOG)).ok(),
            ..Self::default()
        }
    }

    /// A full disk or a runaway job costs the rest of the log, not the job.
    /// Tolerates transient single write errors before giving up on the log file.
    fn push(&mut self, bytes: &[u8], limit: u64) {
        self.total += bytes.len() as u64;
        self.tail.extend(bytes);
        self.tail.drain(..self.tail.len().saturating_sub(TAIL));
        if let Some(file) = &mut self.file {
            let room = usize::try_from(limit.saturating_sub(self.saved)).unwrap_or(usize::MAX);
            if room == 0 {
                self.file = None;
                self.stop_reason
                    .get_or_insert_with(|| format!("reached log size limit ({limit} bytes)"));
                return;
            }
            let part = &bytes[..bytes.len().min(room)];
            match file.write_all(part) {
                Ok(()) => {
                    self.saved += part.len() as u64;
                    self.write_errors = 0;
                    if part.len() < bytes.len() {
                        self.file = None;
                        self.stop_reason.get_or_insert_with(|| {
                            format!("reached log size limit ({limit} bytes)")
                        });
                    }
                }
                Err(e) => {
                    self.write_errors = self.write_errors.saturating_add(1);
                    let fatal_space = e.kind() == std::io::ErrorKind::StorageFull || {
                        #[cfg(unix)]
                        {
                            e.raw_os_error() == Some(libc::ENOSPC)
                        }
                        #[cfg(not(unix))]
                        {
                            false
                        }
                    };
                    if fatal_space {
                        self.file = None;
                        self.stop_reason
                            .get_or_insert_with(|| "disk full (ENOSPC)".to_string());
                    } else if self.write_errors >= 3 {
                        self.file = None;
                        self.stop_reason
                            .get_or_insert_with(|| format!("write error: {e}"));
                    }
                }
            }
        }
    }
}

fn save(path: &Path, state: &str, code: Option<i32>, output: &mut Output) -> Result<()> {
    let tail_raw = output.tail.make_contiguous();
    let tail_slice = if output.total > tail_raw.len() as u64 {
        super::shell::trim_utf8_start(tail_raw)
    } else {
        tail_raw
    };
    let mut body = json!({
        "id": path.file_name().unwrap().to_string_lossy(),
        "status": state, "exit_code": code, "output_bytes": output.total,
        "tail": super::shell::decode_shell_bytes(tail_slice)
    });
    if output.saved > 0 {
        body["log"] = json!(path.join(LOG).to_string_lossy());
    }
    if output.saved < output.total {
        body["log_missing_bytes"] = json!(output.total - output.saved);
        if let Some(reason) = &output.stop_reason {
            body["log_stop_reason"] = json!(reason);
        }
    }
    atomic_write_checked(
        &path.join("status.json"),
        &serde_json::to_vec(&body)?,
        || Ok(()),
    )
}

#[cfg(target_os = "linux")]
fn boot_id() -> Option<String> {
    let id = fs::read_to_string("/proc/sys/kernel/random/boot_id").ok()?;
    Some(id.trim().to_owned())
}

// A child may close inherited descriptors. The worker starts a fresh POSIX
// session before launching Bash. Probe membership only; never signal a saved PID.
#[cfg(target_os = "linux")]
fn session_member_pids(path: &Path) -> Result<Vec<libc::pid_t>> {
    let sid = path.join("sid");
    if !sid.try_exists()? {
        return Ok(Vec::new());
    }
    let saved = fs::read_to_string(sid)?;
    let mut saved = saved.split_whitespace();
    let sid = saved.next().context("Empty session record")?.to_owned();
    // After a reboot the number belongs to somebody else.
    if saved
        .next()
        .is_some_and(|boot| Some(boot) != boot_id().as_deref())
    {
        return Ok(Vec::new());
    }
    // When called inside the session leader, count only its descendants.
    let own_pid = std::process::id().to_string();
    let mut members = Vec::new();
    for entry in fs::read_dir("/proc")? {
        let entry = entry?;
        if entry.file_name() == own_pid.as_str() {
            continue;
        }
        if !entry
            .file_name()
            .as_encoded_bytes()
            .iter()
            .all(u8::is_ascii_digit)
        {
            continue;
        }
        let stat = match fs::read(entry.path().join("stat")) {
            Ok(stat) => stat,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => continue,
            Err(e) => return Err(e.into()),
        };
        // comm may contain spaces, parentheses and non-UTF8 bytes.
        let fields = stat.rsplitn(2, |b| *b == b')').next().unwrap_or_default();
        let mut fields = fields
            .split(|b| b.is_ascii_whitespace())
            .filter(|f| !f.is_empty());
        let state = fields.next();
        if fields.nth(2) == Some(sid.as_bytes())
            && !matches!(state, Some(b"Z" | b"X"))
            && let Ok(pid) = entry.file_name().to_string_lossy().parse::<libc::pid_t>()
        {
            members.push(pid);
        }
    }
    Ok(members)
}

#[cfg(target_os = "linux")]
fn session_has_live_members(path: &Path) -> Result<bool> {
    Ok(!session_member_pids(path)?.is_empty())
}

#[cfg(target_os = "linux")]
fn signal_session_members(path: &Path, sig: libc::c_int) {
    if let Ok(pids) = session_member_pids(path) {
        for pid in pids {
            // SAFETY: pid belongs to this worker's private POSIX session verified by boot_id.
            unsafe {
                libc::kill(pid, sig);
            }
        }
    }
}

#[cfg(target_os = "linux")]
async fn end_session_members(path: &Path, until: tokio::time::Instant) {
    while session_has_live_members(path).unwrap_or(false) {
        if tokio::time::Instant::now() >= until {
            for _ in 0..5 {
                let Ok(pids) = session_member_pids(path) else {
                    break;
                };
                if pids.is_empty() {
                    break;
                }
                for pid in pids {
                    // SAFETY: pid belongs to this worker's private POSIX session verified by boot_id.
                    unsafe {
                        libc::kill(pid, libc::SIGKILL);
                    }
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// Like `status`, but damage stays with the job it happened to: the others must
/// remain visible, and rollback must not be blocked for good.
fn describe(path: &Path) -> Value {
    let error = match status(path) {
        Ok(record) => return record,
        Err(error) => error,
    };
    let mut record = json!({
        "id": path.file_name().unwrap_or_default().to_string_lossy(),
        // Whether anything still runs can be told without the status file.
        "status": if is_quiet(path).unwrap_or(false) { "unreadable" } else { "draining" },
        "exit_code": null,
        "needs_attention": true,
        "error": format!("{error:#}"),
    });
    if let Ok(raw) = fs::read(path.join("meta.json"))
        && let Ok(Value::Object(meta)) = serde_json::from_slice(&raw)
        && let Some(record) = record.as_object_mut()
    {
        record.extend(meta);
    }
    record
}

fn is_quiet(path: &Path) -> Result<bool> {
    for name in ["lease", "execution"] {
        match fs::File::open(path.join(name)) {
            Ok(file) if file.try_lock().is_err() => return Ok(false),
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e.into()),
            _ => {}
        }
    }
    #[cfg(target_os = "linux")]
    return Ok(!session_has_live_members(path)?);
    #[cfg(not(target_os = "linux"))]
    Ok(true)
}

/// State plus what the job is. An ID alone means nothing once the call that
/// created it has left the context.
fn status(path: &Path) -> Result<Value> {
    let mut record = state(path)?;
    // Jobs created by older versions have no description.
    if let Ok(raw) = fs::read(path.join("meta.json"))
        && let Ok(Value::Object(meta)) = serde_json::from_slice(&raw)
        && let Some(record) = record.as_object_mut()
    {
        record.extend(meta);
    }
    let age = fs::metadata(path.join("status.json"))?
        .modified()?
        .elapsed()
        .unwrap_or_default()
        .as_secs();
    if active(&record) {
        record["quiet_seconds"] = json!(age);
        record["stalled"] = json!(age >= 300);
        if path.join("cancel").exists() || path.with_extension("cancel").exists() {
            record["cancelling"] = json!(true);
        }
    }
    if matches!(
        record["status"].as_str(),
        Some("failed" | "timed_out" | "interrupted")
    ) {
        record["needs_attention"] = json!(true);
    }
    if let Ok(error) = fs::read_to_string(path.join("worker-error")) {
        record["worker_error"] = json!(error);
    }
    Ok(record)
}

fn state(path: &Path) -> Result<Value> {
    let mut record: Value = serde_json::from_slice(&fs::read(path.join("status.json"))?)?;
    ensure!(record.is_object(), "Invalid job status");
    if matches!(record["status"].as_str(), Some("running" | "starting")) {
        let lease_path = path.join("lease");
        let lease = match fs::File::open(&lease_path) {
            Ok(file) => file,
            // The job was rolled back or removed between the reads.
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(record),
            Err(e) => return Err(e.into()),
        };
        // Do not race the short hand-off between launcher and worker.
        if record["status"] == "starting"
            && fs::metadata(path.join("status.json"))?
                .modified()?
                .elapsed()
                .unwrap_or_default()
                < Duration::from_secs(3)
        {
            return Ok(record);
        }
        if lease.try_lock().is_ok() {
            // Re-read after locking in case the worker finished between reads.
            record = serde_json::from_slice(&fs::read(path.join("status.json"))?)?;
            ensure!(record.is_object(), "Invalid job status");
            if matches!(record["status"].as_str(), Some("running" | "starting")) {
                record["status"] = json!("interrupted");
                // Invalidate an unclaimed start under the lock. A delayed worker
                // must not start a command after rollback has been admitted.
                atomic_write_checked(
                    &path.join("status.json"),
                    &serde_json::to_vec(&record)?,
                    || Ok(()),
                )?;
            }
        }
    }
    // The worker may die while the shell or one of its children is still alive.
    // The inherited open file description remains locked until the final close.
    let execution = path.join("execution");
    if execution.try_exists()? && !active(&record) {
        let guard = fs::File::open(execution)?;
        match guard.try_lock() {
            Ok(()) => {}
            Err(fs::TryLockError::WouldBlock) => record["status"] = json!("draining"),
            Err(fs::TryLockError::Error(e)) => return Err(e.into()),
        }
    }
    #[cfg(target_os = "linux")]
    if !active(&record) && session_has_live_members(path)? {
        record["status"] = json!("draining");
    }
    Ok(record)
}

pub fn list(root: &Path) -> Result<Vec<Value>> {
    scan(root, false)
}

/// Keep the bounded output snapshots local to the interactive monitor.
pub(crate) fn monitor(root: &Path) -> Result<Vec<Value>> {
    scan(root, true)
}

fn scan(root: &Path, with_output: bool) -> Result<Vec<Value>> {
    if !root.try_exists()? {
        return Ok(Vec::new());
    }
    let mut records = vec![];
    for entry in fs::read_dir(root)? {
        let entry = entry?;
        if !entry.file_type()?.is_dir()
            || uuid::Uuid::parse_str(&entry.file_name().to_string_lossy()).is_err()
        {
            continue;
        }
        let path = entry.path();
        if !path.join("status.json").try_exists()? {
            continue;
        }
        let mut record = describe(&path);
        if !with_output && let Some(record) = record.as_object_mut() {
            record.remove("tail");
            record.remove("log");
        }
        records.push(record);
    }
    records.sort_by_key(|r| r["started_at"].as_str().unwrap_or_default().to_owned());
    Ok(records)
}

pub fn active(record: &Value) -> bool {
    matches!(
        record["status"].as_str(),
        Some("starting" | "running" | "draining")
    )
}

/// True only when the job directory has a readable terminal status and no live
/// worker or draining descendants.
pub(crate) fn is_inactive_dir(path: &Path) -> Result<bool> {
    let status_path = path.join("status.json");
    let meta = fs::symlink_metadata(&status_path)?;
    ensure!(meta.is_file(), "Invalid job status file");
    let record = state(path)?;
    Ok(!active(&record))
}

pub fn start(args: &Value, cwd: &Path, session: &SessionStore) -> Result<PathBuf> {
    // Ignoring one would do something else than asked: a command meant for
    // another host would run on this one.
    for (key, value) in args.as_object().context("Expected an object")? {
        ensure!(
            value.is_null()
                || ["action", "id", "command", "cwd", "timeout", "lifecycle"]
                    .contains(&key.as_str()),
            "Unknown parameter '{key}'; nothing was started. Write it into command, e.g. ssh host 'make test' or VAR=1 ./run"
        );
    }
    let lifecycle = match &args["lifecycle"] {
        Value::Null => "detached",
        Value::String(s) if matches!(s.as_str(), "linked" | "detached") => s,
        _ => anyhow::bail!("lifecycle must be linked or detached"),
    };
    let mut chain = if lifecycle == "linked" {
        super::cancel_chain::chain(session)?
    } else {
        Vec::new()
    };
    let command = args["command"]
        .as_str()
        .filter(|s| !s.trim().is_empty() && !s.contains('\0'))
        .context("Missing command")?;
    let timeout = match &args["timeout"] {
        Value::Null => DEFAULT_TIMEOUT_SECS,
        value => match value.as_u64() {
            Some(0) => DEFAULT_TIMEOUT_SECS,
            Some(v) if (1..=MAX_TIMEOUT_SECS).contains(&v) => v,
            _ => anyhow::bail!("timeout must be an integer in 1..={MAX_TIMEOUT_SECS}"),
        },
    };
    let dir = args["cwd"]
        .as_str()
        .filter(|s| !s.trim().is_empty())
        .map(|p| super::tools::resolve_path(cwd, p))
        .unwrap_or_else(|| cwd.to_owned());
    ensure!(
        dir.is_dir(),
        "Working directory does not exist: {}",
        dir.display()
    );
    let id = uuid::Uuid::new_v4().to_string();
    let path = root(session).join(&id);
    let mut builder = fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.recursive(true).create(&path)?;
    let lease = fs::File::create_new(path.join("lease"))?;
    lease.lock()?;
    atomic_write_checked(
        &path.join("meta.json"),
        &serde_json::to_vec(&json!({
            "command": command,
            "callback": true,
            "lifecycle": lifecycle,
            "timeout": timeout,
            "cwd": dir.to_string_lossy(),
            "started_at": chrono::Local::now().to_rfc3339_opts(chrono::SecondsFormat::Micros, false),
        }))?,
        || Ok(()),
    )?;
    save(&path, "starting", None, &mut Output::default())?;
    let mut process = std::process::Command::new(super::self_exe_for_spawn()?);
    #[cfg(windows)]
    let worker_path = super::win32_job::strip_verbatim_prefix(path.canonicalize()?);
    #[cfg(not(windows))]
    let worker_path = path.canonicalize()?;
    process.arg("--job-worker").arg(worker_path);
    #[cfg(windows)]
    process
        .arg("--job-worker-cmd")
        .arg(command)
        .arg("--job-worker-timeout")
        .arg(timeout.to_string())
        .arg("--job-worker-root")
        .arg(cwd.to_string_lossy().into_owned());
    process
        .current_dir(&dir)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    #[cfg(unix)]
    unsafe {
        use std::os::unix::process::CommandExt;
        process.pre_exec(|| {
            if libc::setsid() < 0 {
                Err(std::io::Error::last_os_error())
            } else {
                Ok(())
            }
        });
    }
    // Jobs outlive the tool call, so they must not carry an outer call's marker.
    process.env_remove(super::shell::CALL_ENV);
    // Explicitly cancelling this job still reaches its own linked descendants.
    // Keep the signal visible even after /jobs clear removes the job directory.
    chain.push(std::path::absolute(path.with_extension("cancel"))?);
    process
        .env(super::cancel_chain::CANCEL, serde_json::to_string(&chain)?)
        .env(super::cancel_chain::SUBAGENT, "1");
    process.env("TOKIO_WORKER_THREADS", "1");
    #[cfg(windows)]
    super::win32_job::spawn_worker(&mut process).context("Cannot start detached job worker")?;
    #[cfg(not(windows))]
    {
        let mut child = process
            .spawn()
            .with_context(|| format!("Cannot start background worker in {}", dir.display()))?;
        let mut input = child.stdin.take().context("Missing worker pipe")?;
        std::thread::spawn(move || {
            let _ = child.wait();
        });
        input.write_all(&serde_json::to_vec(&json!({
            "command": command,
            "timeout": timeout,
        }))?)?;
        drop(input);
    }
    drop(lease);
    Ok(path)
}

pub async fn await_start(path: &Path) -> Result<String> {
    let id = path.file_name().unwrap_or_default().to_string_lossy();
    // Establish worker ownership before returning an ID (up to 5s under load).
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(20)).await;
        if let Ok(bytes) = fs::read(path.join("status.json"))
            && let Ok(record) = serde_json::from_slice::<Value>(&bytes)
            && record["status"] != "starting"
        {
            let mut rec = status(path)?;
            if active(&rec) && !super::schedule::will_wake() {
                rec["warning"] = json!(
                    "This process ends with the current turn and will not wake you on completion. Use bg_task wait in this turn if the result is needed now."
                );
            }
            return Ok(rec.to_string());
        }
    }
    anyhow::bail!("Job {id}: launch unconfirmed after 5s, inspect list before retrying")
}

/// For the user, through /jobs. Finished jobs otherwise expire by themselves.
pub fn clear(root: &Path, id: &str) -> Result<()> {
    let path = root.join(uuid::Uuid::parse_str(id)?.to_string());
    ensure!(
        fs::symlink_metadata(&path)?.is_dir(),
        "Invalid job directory"
    );
    ensure!(!active(&describe(&path)), "Cannot clear active job");
    fs::remove_dir_all(&path)?;
    Ok(())
}

/// Accept the short id displayed in the monitor, but never guess a cancel target.
fn resolve_id(root: &Path, raw: &str) -> Result<String> {
    let id = raw.trim();
    if let Ok(uuid) = uuid::Uuid::parse_str(id) {
        return Ok(uuid.to_string());
    }
    ensure!(
        (8..36).contains(&id.len()) && id.bytes().all(|b| b.is_ascii_hexdigit() || b == b'-'),
        "Use the id from bg_task list (full UUID or at least 8 leading characters)"
    );
    let prefix = id.to_ascii_lowercase();
    let mut found = None;
    if root.try_exists()? {
        for entry in fs::read_dir(root)? {
            let entry = entry?;
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.starts_with(&prefix)
                && uuid::Uuid::parse_str(&name).is_ok()
                && entry.file_type()?.is_dir()
                && entry.path().join("status.json").try_exists()?
            {
                ensure!(
                    found.is_none(),
                    "Ambiguous job id; use the full id from bg_task list"
                );
                found = Some(name);
            }
        }
    }
    found.context("No matching job in this session; use bg_task list")
}

pub async fn inspect(
    root: &Path,
    args: &Value,
    cancel: &mut watch::Receiver<bool>,
) -> Result<String> {
    let action = args["action"].as_str().context("Missing action")?;
    // Older sessions show calls that no longer exist.
    ensure!(
        action != "watch",
        "'watch' is gone; nothing was started. Use start with a loop: until <check>; do sleep 30; done"
    );
    if action == "list" {
        // Newest first. What still runs is listed however old it is.
        let jobs = list(root)?;
        let shown: Vec<Value> = jobs
            .into_iter()
            .rev()
            .enumerate()
            .filter(|(i, job)| *i < MAX_LISTED || active(job))
            .map(|(_, job)| job)
            .collect();
        return Ok(serde_json::to_string(&shown)?);
    }
    ensure!(
        matches!(action, "status" | "wait" | "cancel"),
        "Unknown job action '{action}'. Use start, list, status, wait or cancel"
    );
    let id = resolve_id(
        root,
        args["id"]
            .as_str()
            .context("Missing job id; use bg_task list")?,
    )?;
    let path = root.join(&id);
    ensure!(
        fs::symlink_metadata(&path).is_ok_and(|meta| meta.is_dir())
            && path.join("status.json").try_exists()?,
        "No matching job in this session; use bg_task list"
    );
    if action == "cancel" && active(&describe(&path)) {
        fs::write(path.with_extension("cancel"), [])?;
        // Workers started by older binaries only watch the local file.
        fs::write(path.join("cancel"), [])?;
    }
    let deadline = Instant::now()
        + Duration::from_secs(match action {
            "wait" => args["timeout"]
                .as_u64()
                .filter(|&v| v > 0)
                .unwrap_or(30)
                .min(600),
            "cancel" => 3,
            _ => 0,
        });
    loop {
        let record = describe(&path);
        if !active(&record) || Instant::now() >= deadline {
            return Ok(record.to_string());
        }
        tokio::select! {
            _ = tokio::time::sleep(Duration::from_millis(200)) => {}
            _ = super::shell::cancelled(cancel) => anyhow::bail!("Stopped waiting for job {id}; check bg_task status."),
        }
    }
}

pub async fn worker(
    path: &Path,
    #[cfg(windows)] inline_args: Option<String>,
    #[cfg(windows)] inline_value: Option<Value>,
) -> Result<()> {
    #[cfg(windows)]
    let args: Value = match (inline_value, inline_args) {
        (Some(v), _) => v,
        (None, Some(raw)) => serde_json::from_str(&raw)?,
        (None, None) => {
            let mut data = Vec::new();
            std::io::stdin().read_to_end(&mut data)?;
            serde_json::from_slice(&data)?
        }
    };
    #[cfg(not(windows))]
    let args: Value = {
        let mut data = Vec::new();
        std::io::stdin().read_to_end(&mut data)?;
        serde_json::from_slice(&data)?
    };
    let lease = fs::File::open(path.join("lease"))?;
    lease.lock()?;
    let initial: Value = serde_json::from_slice(&fs::read(path.join("status.json"))?)?;
    ensure!(initial["status"] == "starting", "Job already started");
    let mut output = Output::create(path);
    let result = run(path, &args, &mut output).await;
    // Close any inherited pipe writers before shutting down Tokio.
    #[cfg(windows)]
    super::win32_job::release_all_active();
    let (state, code) = result.unwrap_or_else(|e| {
        let _ = fs::write(path.join("worker-error"), format!("{e:#}"));
        ("failed", None)
    });
    save(path, state, code, &mut output)
}

/// Windows worker entry point: carries its arguments on the command line
/// instead of an inherited stdin pipe, which CreateProcessW does not provide
/// for a detached job.
#[cfg(windows)]
pub async fn worker_inline(
    path: &Path,
    command: String,
    timeout: u64,
    _workspace_root: String,
) -> Result<()> {
    worker(
        path,
        None,
        Some(json!({
            "command": command,
            "timeout": timeout,
        })),
    )
    .await
}

async fn run(
    path: &Path,
    args: &Value,
    output: &mut Output,
) -> Result<(&'static str, Option<i32>)> {
    let until =
        Instant::now() + Duration::from_secs(args["timeout"].as_u64().context("Missing timeout")?);
    let chain = super::cancel_chain::inherited()?;
    let cancelled = || path.join("cancel").exists() || chain.iter().any(|p| p.exists());
    if cancelled() {
        return Ok(("cancelled", None));
    }
    let mut cmd =
        super::shell_launch::command(args["command"].as_str().context("missing command")?);
    cmd.env_remove("TOKIO_WORKER_THREADS");
    if let Some(path) = super::shell::search_path() {
        cmd.env("PATH", path);
    }
    cmd.kill_on_drop(true).stdin(Stdio::null());
    // Share one pipe between stdout and stderr so both streams arrive in true
    // order and continuous stdout cannot starve stderr.
    let mut pipe = MergedPipe::attach(&mut cmd)?;
    let job_name = format!(
        "job-{}",
        path.file_name().unwrap_or_default().to_string_lossy()
    );
    #[cfg(windows)]
    let execution = {
        let file = fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(path.join("execution"))?;
        file.try_lock().context("Job already has live processes")?;
        file
    };
    #[cfg(unix)]
    let execution = {
        use std::os::fd::AsRawFd;
        let file = fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(path.join("execution"))?;
        file.try_lock().context("Job already has live processes")?;
        let fd = file.as_raw_fd();
        #[cfg(target_os = "linux")]
        let parent = std::process::id() as libc::pid_t;
        cmd.process_group(0);
        // SAFETY: only async-signal-safe syscalls in the forked child. Keep
        // the FD alive through spawn; do not change CLOEXEC in the parent.
        unsafe {
            cmd.pre_exec(move || {
                if libc::fcntl(fd, libc::F_SETFD, 0) < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                #[cfg(target_os = "linux")]
                {
                    if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL) < 0 {
                        return Err(std::io::Error::last_os_error());
                    }
                    if libc::getppid() != parent {
                        return Err(std::io::Error::from_raw_os_error(libc::ESRCH));
                    }
                }
                Ok(())
            });
        }
        file
    };
    #[cfg(target_os = "linux")]
    {
        let sid = unsafe { libc::getsid(0) };
        ensure!(
            sid == std::process::id() as i32,
            "Job worker has no private session"
        );
        let owner = format!("{sid} {}", boot_id().unwrap_or_default());
        atomic_write_checked(&path.join("sid"), owner.trim().as_bytes(), || Ok(()))?;
    }
    #[cfg(windows)]
    let mut child = {
        let child = super::win32_job::spawn_in_job(&mut cmd, &job_name)?;
        // Drop `cmd` so our copies of the shared pipe write ends close immediately.
        drop(cmd);
        child
    };
    #[cfg(not(windows))]
    let mut child = {
        let child = cmd.spawn()?;
        // Drop `cmd` so our copies of the shared pipe write ends close immediately.
        drop(cmd);
        child
    };
    #[cfg(any(unix, windows))]
    drop(execution);
    let pid = child.id();
    let mut buf = [0u8; 8192];
    let mut open = true;
    let mut tick = tokio::time::interval(Duration::from_millis(200));
    let mut exit = None;
    let mut drain = None;
    let mut saved = None;
    let mut ending: Option<(&'static str, Instant)> = None;
    let state = loop {
        let done = ending.map_or("exited", |(state, _)| state);
        // A launcher can exit while a child still writes workspace files, even
        // after closing stdout, stderr and the inherited execution lock. Keep
        // ownership and the rollback baseline until the child finishes.
        if exit.is_some() && (!open || drain.is_some_and(|t| Instant::now() >= t)) {
            #[cfg(target_os = "linux")]
            let live = session_has_live_members(path)?;
            #[cfg(windows)]
            let live = super::win32_job::job_alive(&job_name);
            #[cfg(not(any(target_os = "linux", windows)))]
            let live = false;
            if !live {
                break done;
            }
            drain = Some(Instant::now() + Duration::from_millis(200));
        }
        let chunk = tokio::select! {
            biased;
            _ = tick.tick() => {
                let now = Instant::now();
                if ending.is_none() {
                    let reason = if cancelled() {
                        Some("cancelled")
                    } else {
                        (now >= until).then_some("timed_out")
                    };
                    if let Some(reason) = reason {
                        // Linked descendants also stop on a local timeout.
                        let _ = fs::write(path.with_extension("cancel"), []);

                        // Servers and test runners remove locks and children on SIGTERM.
                        signal_group(pid, Stop::Ask);
                        #[cfg(target_os = "linux")]
                        signal_session_members(path, libc::SIGTERM);
                        #[cfg(windows)]
                        super::win32_job::terminate_named_job(&job_name);
                        ending = Some((reason, now + STOP_GRACE));
                    }
                }
                if ending.is_some_and(|(_, t)| now >= t) {
                    break done;
                }
                if saved != Some(output.total) {
                    save(path, "running", None, output)?;
                    saved = Some(output.total);
                }
                continue;
            }
            result = child.wait(), if exit.is_none() => {
                exit = Some(result?);
                drain = Some(Instant::now()+Duration::from_secs(2));
                continue;
            }
            n = pipe.read(&mut buf), if open => {
                let n = n?;
                open = n > 0;
                &buf[..n]
            }
        };
        output.push(chunk, MAX_LOG_BYTES);
    };
    if exit.is_none() || open {
        signal_group(pid, Stop::Force);
        #[cfg(windows)]
        super::win32_job::terminate_named_job(&job_name);
        if exit.is_none() {
            let _ = child.kill().await;
        }
    }
    // Bash obeys at once. A process it started may ignore the request and,
    // with its output redirected, would go unnoticed.
    #[cfg(windows)]
    if let Some((_, until)) = ending {
        let deadline = until.into();
        while super::win32_job::job_alive(&job_name) {
            if tokio::time::Instant::now() >= deadline {
                super::win32_job::terminate_named_job(&job_name);
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }
    #[cfg(unix)]
    if let Some((_, until)) = ending {
        if let Some(pid) = pid {
            super::shell::end_group(pid, &job_name, until.into()).await;
        }
        #[cfg(target_os = "linux")]
        end_session_members(path, until.into()).await;
    }
    #[cfg(not(any(unix, windows)))]
    let _ = (ending, pid);
    let code = exit.and_then(|s| s.code());
    let state = match (state, code) {
        ("exited", Some(0)) => "completed",
        ("exited", _) => "failed",
        (state, _) => state,
    };
    Ok((state, code))
}

#[cfg(unix)]
struct MergedPipe(tokio::net::unix::pipe::Receiver);

#[cfg(unix)]
impl MergedPipe {
    fn attach(cmd: &mut tokio::process::Command) -> Result<Self> {
        use std::os::fd::{AsRawFd, OwnedFd};
        let (reader, writer) = std::io::pipe()?;
        let writer_err = writer.try_clone()?;
        cmd.stdout(Stdio::from(writer))
            .stderr(Stdio::from(writer_err));
        let fd: OwnedFd = reader.into();
        // SAFETY: setting O_NONBLOCK on our own pipe read end before registering with tokio.
        unsafe {
            let flags = libc::fcntl(fd.as_raw_fd(), libc::F_GETFL);
            ensure!(flags >= 0, "Cannot inspect pipe flags");
            ensure!(
                libc::fcntl(fd.as_raw_fd(), libc::F_SETFL, flags | libc::O_NONBLOCK) >= 0,
                "Cannot set pipe non-blocking"
            );
        }
        Ok(Self(tokio::net::unix::pipe::Receiver::from_owned_fd(fd)?))
    }

    async fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        self.0.read(buf).await
    }
}

#[cfg(windows)]
struct MergedPipe(tokio::fs::File);

#[cfg(windows)]
impl MergedPipe {
    fn attach(cmd: &mut tokio::process::Command) -> std::io::Result<Self> {
        use std::os::windows::io::OwnedHandle;
        // One kernel pipe preserves write order even when both streams are ready.
        let (reader, writer) = std::io::pipe()?;
        cmd.stderr(Stdio::from(writer.try_clone()?))
            .stdout(Stdio::from(writer));
        let file = fs::File::from(OwnedHandle::from(reader));
        Ok(Self(tokio::fs::File::from_std(file)))
    }

    async fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        self.0.read(buf).await
    }
}

enum Stop {
    Ask,
    Force,
}

fn signal_group(pid: Option<u32>, how: Stop) {
    #[cfg(unix)]
    if let Some(pid) = pid {
        let signal = match how {
            Stop::Ask => libc::SIGTERM,
            Stop::Force => libc::SIGKILL,
        };
        // SAFETY: a plain signal to the process group this worker created.
        unsafe {
            libc::kill(-(pid as i32), signal);
        }
    }
    #[cfg(windows)]
    {
        let _ = pid;
        let _ = how;
        // The worker is inside a kill-on-close job owned by the job directory;
        // cancellation closes the job via `execution` / `cancel` handling below.
    }
    #[cfg(not(any(unix, windows)))]
    let _ = (pid, how);
}

pub const NOTICE: &str = "[Background task update]";

/// Session entries are the delivery receipts for background job completions.
pub fn pending(session: &SessionStore, jobs: &[Value]) -> Option<String> {
    use super::session::SessionPayload;
    use crate::provider::types::ChatMessage;
    use std::collections::HashSet;
    let mut ids: HashSet<_> = jobs
        .iter()
        .filter(|job| job["callback"] == true && !active(job))
        .filter_map(|j| j["id"].as_str())
        .collect();
    if ids.is_empty() {
        return None;
    }
    let mut launched = HashSet::new();
    for entry in session.entries.iter().rev() {
        match &entry.payload {
            SessionPayload::Message {
                message: ChatMessage::User { content, .. },
            } if content.starts_with(NOTICE) => {
                for word in content.split_whitespace() {
                    ids.remove(word);
                }
            }
            SessionPayload::Message {
                message:
                    ChatMessage::Tool {
                        tool_name,
                        content,
                        is_error: false,
                        ..
                    },
            } if tool_name == "bg_task" => {
                if let Some(Ok(result)) = serde_json::Deserializer::from_str(content)
                    .into_iter::<Value>()
                    .next()
                {
                    // A list also reports terminal states. Do not wake the model
                    // again for a completion it has already received.
                    let records = match &result {
                        Value::Array(items) => items.as_slice(),
                        one => std::slice::from_ref(one),
                    };
                    for job in records {
                        if let Some(id) = job["id"].as_str()
                            && ids.contains(id)
                            && job["status"].is_string()
                        {
                            if !active(job) {
                                ids.remove(id);
                            } else if !result.is_array() {
                                launched.insert(id.to_owned());
                            }
                        }
                    }
                }
            }
            _ => {}
        }
        if ids.is_empty() {
            return None;
        }
    }
    let mut lines = Vec::new();
    for job in jobs {
        let id = job["id"].as_str()?;
        if ids.contains(id) && launched.contains(id) {
            let state = job["status"].as_str()?;
            let command = job["command"].as_str().unwrap_or_default();
            let command = crate::gap::evidence::display_sanitized(command, 80);
            lines.push(format!(
                "{id} {state} exit={} · {command}",
                job["exit_code"]
            ));
        }
    }
    (!lines.is_empty()).then(|| {
        format!(
            "{NOTICE} Session events, not a new user request. Use bg_task status for output.\n{}",
            lines.join("\n")
        )
    })
}

pub fn summary(jobs: &[Value]) -> String {
    jobs.iter()
        .map(|j| {
            let mut state = j["status"].as_str().unwrap_or("unknown").to_owned();
            if j["lifecycle"] == "linked" {
                state.push_str(" [linked]");
            }
            for (key, label) in [("stalled", "quiet"), ("needs_attention", "attention")] {
                if j[key] == true {
                    state.push_str(&format!(" [{label}]"));
                }
            }
            let name = j["command"].as_str().unwrap_or("");
            format!(
                "{} {state} {}",
                j["id"].as_str().unwrap_or("?"),
                name.chars().take(120).collect::<String>()
            )
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn log_stops_at_its_limit_while_the_tail_goes_on() {
        let dir = tempfile::tempdir().unwrap();
        let mut output = Output::create(dir.path());
        for part in ["12345", "6789", "abc", "end"] {
            output.push(part.as_bytes(), 10);
        }
        assert_eq!(
            fs::read_to_string(dir.path().join(LOG)).unwrap(),
            "123456789a"
        );
        assert_eq!((output.total, output.saved), (15, 10));
        assert!(String::from_utf8_lossy(output.tail.make_contiguous()).ends_with("abcend"));
    }

    #[test]
    fn cancelling_marker_and_draining_session_members_are_reported() {
        let dir = tempfile::tempdir().unwrap();
        let job_path = dir.path().join(uuid::Uuid::new_v4().to_string());
        fs::create_dir_all(&job_path).unwrap();
        let lease = fs::File::create(job_path.join("lease")).unwrap();
        lease.lock().unwrap();
        fs::write(
            job_path.join("status.json"),
            r#"{"id":"x","status":"running"}"#,
        )
        .unwrap();
        fs::write(job_path.join("cancel"), b"").unwrap();
        let rec = status(&job_path).unwrap();
        assert_eq!(rec["status"], "running");
        assert_eq!(rec["cancelling"], true);
        drop(lease);

        #[cfg(target_os = "linux")]
        {
            fs::write(
                job_path.join("status.json"),
                r#"{"id":"x","status":"cancelled"}"#,
            )
            .unwrap();
            let mut child = std::process::Command::new("sleep")
                .arg("5")
                .spawn()
                .unwrap();
            let sid = unsafe { libc::getsid(child.id() as libc::pid_t) };
            let owner = format!("{sid} {}", boot_id().unwrap_or_default());
            fs::write(job_path.join("sid"), owner.trim()).unwrap();
            let drained = state(&job_path).unwrap();
            let _ = child.kill();
            let _ = child.wait();
            assert_eq!(drained["status"], "draining");
        }
    }
}
