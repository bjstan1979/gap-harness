//! Session-local jobs. A detached worker owns the process group and its output.
//! Cancellation uses a file rather than trusting a persisted PID after a restart.
use super::session::SessionStore;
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

mod progress;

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
    process: Option<crate::gap::evidence::ProcessStatus>,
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

/// Atomic write without `sync_all()` / parent directory `fsync`, suitable for
/// ephemeral job metadata whose liveness is tracked by OS file locks.
fn atomic_write_ephemeral(path: &Path, bytes: &[u8]) -> Result<()> {
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent)?;
    let raw_name = path.file_name().and_then(|s| s.to_str()).unwrap_or("job");
    let mut end = raw_name.len().min(64);
    while !raw_name.is_char_boundary(end) {
        end -= 1;
    }
    let tmp = parent.join(format!(
        ".{}.tmp.{}",
        &raw_name[..end],
        uuid::Uuid::new_v4().simple()
    ));
    let mut f = fs::File::create_new(&tmp)?;
    let result = (|| -> Result<()> {
        f.write_all(bytes)?;
        drop(f);
        fs::rename(&tmp, path)?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result
}

fn save(
    path: &Path,
    state: &str,
    code: Option<i32>,
    signal: Option<i32>,
    output: &mut Output,
) -> Result<()> {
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
    if let Some(process) = &output.process {
        body["process"] = json!(process);
    }
    if let Some(sig) = signal {
        body["signal"] = json!(sig);
    }
    if output.saved > 0 {
        body["log"] = json!(path.join(LOG).to_string_lossy());
    }
    if output.saved < output.total {
        body["log_missing_bytes"] = json!(output.total - output.saved);
        if let Some(reason) = &output.stop_reason {
            body["log_stop_reason"] = json!(reason);
        }
    }
    atomic_write_ephemeral(&path.join("status.json"), &serde_json::to_vec(&body)?)
}

#[cfg(target_os = "linux")]
fn boot_id() -> Option<String> {
    let id = fs::read_to_string("/proc/sys/kernel/random/boot_id").ok()?;
    Some(id.trim().to_owned())
}

// A child may close inherited descriptors. The worker starts a fresh POSIX
// session before launching Bash. Probe membership only; never signal a saved PID.
#[cfg(target_os = "linux")]
fn saved_session(path: &Path) -> Result<Option<String>> {
    let sid = path.join("sid");
    if !sid.try_exists()? {
        return Ok(None);
    }
    let saved = fs::read_to_string(sid)?;
    let mut saved = saved.split_whitespace();
    let sid = saved.next().context("Empty session record")?.to_owned();
    // After a reboot the number belongs to somebody else.
    if saved
        .next()
        .is_some_and(|boot| Some(boot) != boot_id().as_deref())
    {
        return Ok(None);
    }
    Ok(Some(sid))
}

#[cfg(target_os = "linux")]
fn session_member_pids(path: &Path) -> Result<Vec<libc::pid_t>> {
    let Some(sid) = saved_session(path)? else {
        return Ok(Vec::new());
    };
    let mut members = Vec::new();
    visit_processes(|session, pid| {
        if session == sid.as_bytes() {
            members.push(pid);
        }
    })?;
    Ok(members)
}

#[cfg(target_os = "linux")]
fn visit_processes(mut visit: impl FnMut(&[u8], libc::pid_t)) -> Result<()> {
    // When called inside the session leader, count only its descendants.
    let own_pid = std::process::id().to_string();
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
        if let Some(session) = fields.nth(2)
            && !matches!(state, Some(b"Z" | b"X"))
            && let Ok(pid) = entry.file_name().to_string_lossy().parse::<libc::pid_t>()
        {
            visit(session, pid);
        }
    }
    Ok(())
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
    describe_result(path, status(path))
}

fn describe_result(path: &Path, result: Result<Value>) -> Value {
    let error = match result {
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
    enrich_status(path, state(path)?)
}

fn enrich_status(path: &Path, mut record: Value) -> Result<Value> {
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
        record["quiet"] = json!(age >= 300);
        if path.join("cancel").exists() || path.with_extension("cancel").exists() {
            record["cancelling"] = json!(true);
        }
    }
    if matches!(
        record["status"].as_str(),
        Some("failed" | "timed_out" | "interrupted")
    ) || record["process"]["verification"] == "failed"
    {
        record["needs_attention"] = json!(true);
    }
    if let Ok(error) = fs::read_to_string(path.join("worker-error")) {
        record["worker_error"] = json!(error);
    }
    Ok(record)
}

fn lease_state(path: &Path) -> Result<Value> {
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
                atomic_write_ephemeral(&path.join("status.json"), &serde_json::to_vec(&record)?)?;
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
    Ok(record)
}

fn state(path: &Path) -> Result<Value> {
    #[cfg(not(target_os = "linux"))]
    return lease_state(path);
    #[cfg(target_os = "linux")]
    let mut record = lease_state(path)?;
    #[cfg(target_os = "linux")]
    if !active(&record) && session_has_live_members(path)? {
        record["status"] = json!("draining");
    }
    #[cfg(target_os = "linux")]
    Ok(record)
}

pub fn list(root: &Path) -> Result<Vec<Value>> {
    scan(root, false)
}

/// Include bounded output snapshots for the monitor and completion notices.
pub(crate) fn monitor(root: &Path) -> Result<Vec<Value>> {
    scan(root, true)
}

fn scan(root: &Path, with_output: bool) -> Result<Vec<Value>> {
    if !root.try_exists()? {
        return Ok(Vec::new());
    }
    let mut pending = Vec::new();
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
        let record = lease_state(&path);
        pending.push((path, record));
    }
    // Obtain the snapshot only after the lease checks. A newly started job
    // must never be declared quiet using a snapshot taken before it started.
    #[cfg(target_os = "linux")]
    let sessions = std::cell::OnceCell::new();
    let mut records = Vec::with_capacity(pending.len());
    for (path, result) in pending {
        #[cfg(target_os = "linux")]
        let result = result.and_then(|mut record| {
            if !active(&record)
                && let Some(sid) = saved_session(&path)?
            {
                let live = sessions.get_or_init(|| {
                    let mut set = std::collections::HashSet::new();
                    visit_processes(|session, _| {
                        set.insert(session.to_vec());
                    })
                    .map(|_| set)
                });
                match live {
                    Ok(set) if set.contains(sid.as_bytes()) => record["status"] = json!("draining"),
                    Ok(_) => {}
                    Err(_) => return state(&path),
                }
            }
            Ok(record)
        });
        let mut record = describe_result(&path, result.and_then(|r| enrich_status(&path, r)));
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
                || [
                    "action",
                    "id",
                    "command",
                    "cwd",
                    "timeout",
                    "hard_timeout",
                    "lifecycle",
                    "callback",
                    "yield_ms"
                ]
                .contains(&key.as_str()),
            "Unknown parameter '{key}'; nothing was started. Write it into command, e.g. ssh host 'make test' or VAR=1 ./run"
        );
    }
    ensure!(
        args["yield_ms"].is_null() || args["yield_ms"].as_u64().is_some_and(|ms| ms <= 600_000),
        "yield_ms must be an integer in 0..=600000"
    );
    let lifecycle = match &args["lifecycle"] {
        Value::Null => "detached",
        Value::String(s) if matches!(s.as_str(), "linked" | "detached") => s,
        _ => anyhow::bail!("lifecycle must be linked or detached"),
    };
    let callback = match &args["callback"] {
        Value::Null => true,
        Value::Bool(b) => *b,
        _ => anyhow::bail!("callback must be a boolean"),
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
    // A host limit is independent of the model providing hard_timeout.
    let ceiling = match std::env::var_os("GAP_BG_TASK_MAX_SECS") {
        None => MAX_TIMEOUT_SECS,
        Some(raw) => raw
            .to_string_lossy()
            .parse::<u64>()
            .ok()
            .filter(|n| (1..=MAX_TIMEOUT_SECS).contains(n))
            .context("GAP_BG_TASK_MAX_SECS must be 1..=604800")?,
    };
    let hard_timeout = match &args["hard_timeout"] {
        Value::Null => ceiling,
        n => seconds(n, "hard_timeout")?.min(ceiling),
    };
    let timeout = match &args["timeout"] {
        n if n.is_null() || n.as_u64() == Some(0) => super::shell::network_timeout(command)
            .unwrap_or(DEFAULT_TIMEOUT_SECS)
            .min(hard_timeout),
        n => seconds(n, "timeout")?,
    };
    ensure!(
        timeout <= hard_timeout,
        "timeout exceeds hard_timeout ({hard_timeout}s)"
    );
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
    atomic_write_ephemeral(
        &path.join("meta.json"),
        &serde_json::to_vec(&json!({
            "command": command,
            "callback": callback,
            "lifecycle": lifecycle,
            "timeout": timeout,
            "hard_timeout": hard_timeout,
            "cwd": dir.to_string_lossy(),
            "started_at": chrono::Local::now().to_rfc3339_opts(chrono::SecondsFormat::Micros, false),
        }))?,
    )?;
    save(&path, "starting", None, None, &mut Output::default())?;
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
    if let Some(root) = crate::agent::sandbox::root() {
        process.env("GAP_SHELL_WRITE_ROOT", root);
    }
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

// Match the existing automatic network yield. Only a trailing root check
// is eligible, so no later tool in this batch can depend on its completion.
const CHECK_WAIT_MS: u64 = 10_000;

pub(super) fn can_yield_check(args: &Value) -> bool {
    let Some(command) = args["command"].as_str() else {
        return false;
    };
    if !args["yield_ms"].is_null()
        || args.get("action").is_some()
        || !(args["background"].is_null() || args["background"] == false)
        || !crate::gap::evidence::is_check(command)
    {
        return false;
    }
    let timeout = super::shell::foreground_timeout(command, args["timeout"].as_u64());
    timeout * 1000 > CHECK_WAIT_MS
        && std::env::var_os("GAP_BG_TASK_MAX_SECS").is_none_or(|v| {
            v.to_string_lossy()
                .parse::<u64>()
                .is_ok_and(|cap| (timeout..=MAX_TIMEOUT_SECS).contains(&cap))
        })
}

pub(super) async fn run_check(
    args: &Value,
    cwd: &Path,
    session: &SessionStore,
    mut cancel: watch::Receiver<bool>,
    progress: impl Fn(&str),
) -> super::tools::ToolOutput {
    use super::tools::ToolOutput;
    let command = args["command"].as_str().unwrap();
    let timeout = super::shell::foreground_timeout(command, args["timeout"].as_u64());
    let request = json!({"command":command, "cwd":args["cwd"], "timeout":timeout,
                         "hard_timeout":timeout, "lifecycle":"linked", "callback":true});
    let result: Result<_> = async {
        ensure!(!*cancel.borrow(), "Command aborted before it started");
        let path = start(&request, cwd, session)?;
        let mut record = wait_record(&path, CHECK_WAIT_MS, &mut cancel, progress).await?;
        if active(&record) {
            if *cancel.borrow() {
                fs::write(path.with_extension("cancel"), [])?;
            }
            record["next"] = json!("Check still running. Use bg_task status, wait or cancel with this id. Do not restart or assume success.");
            return Ok((record.to_string(), None));
        }
        let process: crate::gap::evidence::ProcessStatus =
            serde_json::from_value(record["process"].take()).with_context(|| {
                format!("Check {} without process result: {}", record["status"], record["worker_error"])
            })?;
        let mut output = record["tail"].as_str().unwrap_or_default().to_owned();
        let size = record["output_bytes"].as_u64().unwrap_or_default();
        let mut complete = size <= TAIL as u64;
        if !complete && size <= 8 * 1024 * 1024
            && let Ok(bytes) = fs::read(path.join(LOG))
            && bytes.len() as u64 == size
        {
            output = super::shell::decode_shell_bytes(&bytes);
            complete = true;
        }
        if complete
            && (output.len() <= super::shell::BASH_INLINE_ABSORB_LIMIT
                || super::shell::bound_bash_output(
                    &session.path,
                    super::shell::BASH_INLINE_MAX_BYTES,
                    8000,
                    &mut output,
                )
                .await)
        {
            let _ = clear(&root(session), record["id"].as_str().unwrap_or_default());
        } else {
            output = format!("[partial output; log: {}; missing bytes: {}]\n{output}",
                record["log"], record["log_missing_bytes"].as_u64().unwrap_or_default());
        }
        if output.is_empty() && !process.failed() {
            output.push_str("(no output)");
        }
        Ok((process.annotate(output), Some(process)))
    }.await;
    match result {
        Ok((content, process)) => ToolOutput {
            is_error: process.as_ref().is_some_and(|p| p.exit_code.is_none()),
            content,
            process,
            images: Vec::new(),
        },
        Err(e) => ToolOutput {
            is_error: true,
            content: format!("Error: {e:#}"),
            process: None,
            images: Vec::new(),
        },
    }
}

pub async fn await_start(
    path: &Path,
    yield_ms: u64,
    cancel: &mut watch::Receiver<bool>,
) -> Result<String> {
    Ok(wait_record(path, yield_ms, cancel, |_| {})
        .await?
        .to_string())
}

async fn wait_record(
    path: &Path,
    yield_ms: u64,
    cancel: &mut watch::Receiver<bool>,
    progress: impl Fn(&str),
) -> Result<Value> {
    let started = Instant::now();
    let yield_at = started + Duration::from_millis(yield_ms);
    let id = path.file_name().unwrap_or_default().to_string_lossy();
    // Establish worker ownership before returning an ID (up to 5s under load).
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(20)).await;
        if let Ok(bytes) = fs::read(path.join("status.json"))
            && let Ok(record) = serde_json::from_slice::<Value>(&bytes)
            && record["status"] != "starting"
        {
            // Wait locally without model polls. A terminal tool result is already
            // a completion receipt, so pending() will not send it a second time.
            let mut rec = status(path)?;
            let mut reported = 0;
            while active(&rec) && Instant::now() < yield_at {
                if let Some(n) = rec["output_bytes"].as_u64().filter(|&n| n != reported) {
                    reported = n;
                    progress(rec["tail"].as_str().unwrap_or_default());
                }
                let poll = if started.elapsed() < Duration::from_secs(1) {
                    20
                } else {
                    100
                };
                let left = yield_at.saturating_duration_since(Instant::now());
                tokio::select! {
                    _ = tokio::time::sleep(left.min(Duration::from_millis(poll))) => {}
                    _ = super::shell::cancelled(cancel) => break,
                }
                rec = status(path)?;
            }
            if yield_ms > 0 && active(&rec) {
                rec["yielded"] = json!(true);
            }
            if active(&rec) && rec["callback"] == true && !super::schedule::will_wake() {
                rec["warning"] = json!(
                    "This process ends with the current turn and will not wake you on completion. Use bg_task wait in this turn if the result is needed now."
                );
            }
            return Ok(rec);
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
    let _ = fs::remove_dir(root);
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

fn seconds(value: &Value, field: &str) -> Result<u64> {
    value
        .as_u64()
        .filter(|n| (1..=MAX_TIMEOUT_SECS).contains(n))
        .with_context(|| format!("{field} must be an integer in 1..={MAX_TIMEOUT_SECS}"))
}

// Only the running worker updates meta.json. Wait for its acknowledgement, not
// just a successful file write. Keep status.json mtime reserved for output.
async fn extend(path: &Path, args: &Value, cancel: &mut watch::Receiver<bool>) -> Result<String> {
    ensure!(
        args["hard_timeout"].is_null(),
        "hard_timeout is immutable after start"
    );
    let requested = seconds(&args["timeout"], "timeout")?;
    let lock = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(path.join("extend.lock"))?;
    lock.try_lock()
        .context("Another extension is in progress; check status")?;
    let record = status(path)?;
    ensure!(
        record["status"] == "running" && record["cancelling"] != true,
        "Only a running job can be extended"
    );
    let cap = record["hard_timeout"]
        .as_u64()
        .context("This older job cannot be extended")?;
    ensure!(requested <= cap, "Cannot exceed hard_timeout ({cap}s)");
    ensure!(
        requested > record["timeout"].as_u64().context("Missing timeout")?,
        "New timeout must exceed the current total timeout"
    );
    let request = path.join("extend");
    atomic_write_ephemeral(&request, requested.to_string().as_bytes())?;
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        tokio::select! {
            _ = super::shell::cancelled(cancel) => anyhow::bail!("Stopped waiting for extension; check status"),
            _ = tokio::time::sleep(Duration::from_millis(50)) => {}
        }
        let record = status(path)?;
        if record["timeout"] == requested {
            return Ok(record.to_string());
        }
        ensure!(
            record["status"] == "running" && record["cancelling"] != true,
            "Job stopped before extension; check status"
        );
        ensure!(
            Instant::now() < deadline,
            "Extension unconfirmed; check status"
        );
    }
}

fn accept_extension(
    request: &Path,
    meta_file: &Path,
    meta: &mut Value,
    timeout: &mut u64,
    cap: u64,
) {
    // Consume before acknowledging so a subsequent extension cannot be lost.
    let Ok(raw) = fs::read_to_string(request) else {
        return;
    };
    if fs::remove_file(request).is_err() {
        return;
    }
    let Ok(next) = raw.parse::<u64>() else { return };
    if next <= *timeout || next > cap {
        return;
    }
    meta["timeout"] = json!(next);
    if atomic_write_ephemeral(meta_file, meta.to_string().as_bytes()).is_ok() {
        *timeout = next;
    }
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
        matches!(action, "status" | "wait" | "extend" | "cancel"),
        "Unknown job action '{action}'. Use start, list, status, wait, extend or cancel"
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
    if action == "extend" {
        return extend(&path, args, cancel).await;
    }
    if action == "cancel" && active(&describe(&path)) {
        fs::write(path.with_extension("cancel"), [])?;
        // Workers started by older binaries only watch the local file.
        fs::write(path.join("cancel"), [])?;
        #[cfg(target_os = "linux")]
        if state(&path)?["status"] == "draining"
            && let Some(sid)=saved_session(&path)?
            && let Ok(sid)=sid.parse::<libc::pid_t>()
            // A live leader may be a reused session number. Never signal our own session.
            && sid>1 && sid!=unsafe { libc::getsid(0) }
            && !session_member_pids(&path)?.contains(&sid)
        {
            signal_session_members(&path, libc::SIGTERM);
            end_session_members(
                &path,
                tokio::time::Instant::now() + Duration::from_millis(500),
            )
            .await;
        }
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
        let mut record = describe(&path);
        if !active(&record) || Instant::now() >= deadline {
            if action == "status" && record["status"] == "running" {
                let sample = progress::sample(&path, cancel).await?;
                record = describe(&path);
                if record["status"] == "running" {
                    record["activity"] = sample;
                    if let Some(started) = record["started_at"]
                        .as_str()
                        .and_then(|v| chrono::DateTime::parse_from_rfc3339(v).ok())
                    {
                        let elapsed = chrono::Utc::now()
                            .signed_duration_since(started)
                            .num_seconds()
                            .max(0);
                        record["elapsed_seconds"] = json!(elapsed);
                    }
                }
            }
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
    let (state, code, signal) = result.unwrap_or_else(|e| {
        let _ = fs::write(path.join("worker-error"), format!("{e:#}"));
        ("failed", None, None)
    });
    save(path, state, code, signal, &mut output)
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
) -> Result<(&'static str, Option<i32>, Option<i32>)> {
    let started = Instant::now();
    let mut timeout = seconds(&args["timeout"], "timeout")?;
    // Keep the original ceiling in the worker, independent of subsequent requests.
    let meta_file = path.join("meta.json");
    let mut meta: Value = serde_json::from_slice(&fs::read(&meta_file)?)?;
    let hard_timeout = meta["hard_timeout"]
        .as_u64()
        .unwrap_or(timeout)
        .min(MAX_TIMEOUT_SECS);
    ensure!(timeout <= hard_timeout, "timeout exceeds job ceiling");
    let request = path.join("extend");
    let chain = super::cancel_chain::inherited()?;
    let cancelled = || path.join("cancel").exists() || chain.iter().any(|p| p.exists());
    if cancelled() {
        return Ok(("cancelled", None, None));
    }
    let script = args["command"].as_str().context("missing command")?;
    let (mut cmd, probe) = super::pipeline::Probe::launch(script)?;
    // Worker path is <session>.jobs/<job-id>, independent of the job's cwd.
    let session = path
        .parent()
        .context("Missing jobs directory")?
        .with_extension("jsonl");
    super::shell::session_env(&mut cmd, &session)?;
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
        atomic_write_ephemeral(&path.join("sid"), owner.trim().as_bytes())?;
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
    let mut filter = super::secrets::Filter::new();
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
                    } else if now.duration_since(started) >= Duration::from_secs(timeout) {
                        Some("timed_out")
                    } else {
                        if timeout < hard_timeout && request.exists() {
                            accept_extension(&request, &meta_file, &mut meta, &mut timeout, hard_timeout);
                        }
                        None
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
                    save(path, "running", None, None, output)?;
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
        output.push(&filter.push(chunk, !open), MAX_LOG_BYTES);
    };
    output.push(&filter.push(&[], true), MAX_LOG_BYTES);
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
    #[cfg(unix)]
    let signal = {
        use std::os::unix::process::ExitStatusExt as _;
        exit.and_then(|s| s.signal())
    };
    #[cfg(not(unix))]
    let signal: Option<i32> = None;
    let state = match (state, code) {
        ("exited", Some(0)) => "completed",
        ("exited", _) => "failed",
        (state, _) => state,
    };
    let interrupted = (!matches!(state, "completed" | "failed")).then_some(state);
    output.process = Some(crate::gap::evidence::ProcessStatus::new(
        script,
        code,
        signal,
        interrupted,
        probe.finish(),
        &super::shell::decode_shell_bytes(output.tail.make_contiguous()),
    ));
    Ok((state, code, signal))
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
                        process,
                        is_error: false,
                        ..
                    },
            } if tool_name == "bg_task"
                || (tool_name == "bash"
                    && process.is_none()
                    && content.contains("\"yielded\":true")) =>
            {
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
            let exit_label = if let Some(sig) = job["signal"].as_i64() {
                format!("signal={sig}")
            } else {
                format!("exit={}", job["exit_code"])
            };
            let info = if job["process"]["verification"].is_string()
                || job["process"]["pipelines"].is_array()
            {
                format!(" [process {}]", job["process"])
            } else {
                String::new()
            };
            lines.push(format!("{id} {state} {exit_label}{info} · {command}"));
            if let Some(tail) = job["tail"].as_str() {
                let preview = compact_notice_tail(tail, 15, 1_200);
                if !preview.is_empty() {
                    for tail_line in preview.lines() {
                        lines.push(format!("  | {tail_line}"));
                    }
                }
            }
        }
    }
    (!lines.is_empty()).then(|| {
        format!(
            "{NOTICE} Session events, not a new user request. Tail output included below (use bg_task status only if full output is needed).\n{}",
            lines.join("\n")
        )
    })
}

fn compact_notice_tail(raw: &str, max_lines: usize, max_chars: usize) -> String {
    let non_empty: Vec<&str> = raw
        .lines()
        .map(str::trim_end)
        .filter(|l| !l.trim().is_empty())
        .collect();
    if non_empty.is_empty() {
        return String::new();
    }
    let start = non_empty.len().saturating_sub(max_lines);
    let mut joined = non_empty[start..].join("\n");
    if joined.chars().count() > max_chars {
        let mut kept: String = joined
            .chars()
            .rev()
            .take(max_chars.saturating_sub(3))
            .collect();
        kept = kept.chars().rev().collect();
        joined = format!("...{kept}");
    }
    joined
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
            let old = dir.path().join(uuid::Uuid::new_v4().to_string());
            fs::create_dir(&old).unwrap();
            fs::write(
                old.join("status.json"),
                r#"{"id":"old","status":"completed"}"#,
            )
            .unwrap();
            fs::write(old.join("sid"), format!("{sid} previous-boot")).unwrap();
            let listed = list(dir.path()).unwrap();
            let _ = child.kill();
            let _ = child.wait();
            assert!(
                listed
                    .iter()
                    .any(|r| r["id"] == "old" && r["status"] == "completed")
            );
            assert!(
                listed
                    .iter()
                    .any(|r| r["id"] == "x" && r["status"] == "draining")
            );
            assert_eq!(drained["status"], "draining");
        }
    }

    #[test]
    fn automatic_check_yield_respects_explicit_wait_and_deadlines() {
        for args in [
            json!({"command":"pytest -q","yield_ms":0}),
            json!({"command":"pytest -q","timeout":10}),
            json!({"command":"cargo test","background":true}),
            json!({"command":"cat test.py"}),
        ] {
            assert!(!can_yield_check(&args));
        }
    }

    #[test]
    fn yielded_bash_receipt_wakes_once_after_reopen() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("yield.jsonl");
        let mut session = SessionStore::open_at(path.clone()).unwrap();
        session
            .append(crate::agent::session::SessionPayload::Message {
                message: crate::provider::types::ChatMessage::Tool {
                    process: None,
                    tool_call_id: "check".into(),
                    tool_name: "bash".into(),
                    content: json!({"id":"abc12345","status":"running","yielded":true}).to_string(),
                    is_error: false,
                    images: vec![],
                },
            })
            .unwrap();
        drop(session);
        let mut session = SessionStore::open_at(path).unwrap();
        let jobs = vec![json!({"id":"abc12345","status":"failed","exit_code":7,
            "command":"pytest", "callback":true, "tail":"failure detail"})];
        let notice = pending(&session, &jobs).unwrap();
        assert!(notice.contains("failed exit=7") && notice.contains("failure detail"));
        session
            .append(crate::agent::session::SessionPayload::Message {
                message: crate::provider::types::ChatMessage::user(notice),
            })
            .unwrap();
        assert!(pending(&session, &jobs).is_none());
    }

    #[test]
    fn pending_notice_inlines_tail_output_and_deduplicates_once_delivered() {
        let dir = tempfile::tempdir().unwrap();
        let mut session = SessionStore::open_at(dir.path().join("jobs-notice.jsonl")).unwrap();
        session
            .append(crate::agent::session::SessionPayload::Message {
                message: crate::provider::types::ChatMessage::Tool {
                    process: None,
                    tool_call_id: "c1".into(),
                    tool_name: "bg_task".into(),
                    content: r#"{"id":"abc12345","status":"running"}"#.into(),
                    is_error: false,
                    images: vec![],
                },
            })
            .unwrap();

        let jobs = vec![json!({
            "id": "abc12345",
            "status": "completed",
            "exit_code": 0,
            "callback": true,
            "command": "cargo test --locked -q",
            "tail": "running 10 tests\n..........\ntest result: ok. 10 passed; 0 failed;\n"
        })];

        let notice = pending(&session, &jobs).expect("expected pending notice");
        assert!(notice.contains("abc12345 completed exit=0"), "{notice}");
        assert!(
            notice.contains("  | test result: ok. 10 passed; 0 failed;"),
            "{notice}"
        );

        session
            .append(crate::agent::session::SessionPayload::Message {
                message: crate::provider::types::ChatMessage::user(notice),
            })
            .unwrap();
        assert!(pending(&session, &jobs).is_none());

        let silent_jobs = vec![json!({
            "id": "abc12345",
            "status": "completed",
            "exit_code": 0,
            "callback": false,
            "command": "godot --path ."
        })];
        let mut session2 = SessionStore::open_at(dir.path().join("jobs-silent.jsonl")).unwrap();
        session2
            .append(crate::agent::session::SessionPayload::Message {
                message: crate::provider::types::ChatMessage::Tool {
                    process: None,
                    tool_call_id: "c2".into(),
                    tool_name: "bg_task".into(),
                    content: r#"{"id":"abc12345","status":"running","callback":false}"#.into(),
                    is_error: false,
                    images: vec![],
                },
            })
            .unwrap();
        assert!(pending(&session2, &silent_jobs).is_none());
    }

    #[test]
    fn clear_removes_empty_jobs_root_only_when_empty() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("session.jobs");
        let id1 = uuid::Uuid::new_v4().to_string();
        let id2 = uuid::Uuid::new_v4().to_string();
        let j1 = root.join(&id1);
        let j2 = root.join(&id2);
        fs::create_dir_all(&j1).unwrap();
        fs::create_dir_all(&j2).unwrap();
        let done = json!({"id": id1, "status": "completed", "exit_code": 0});
        atomic_write_ephemeral(&j1.join("status.json"), &serde_json::to_vec(&done).unwrap())
            .unwrap();
        let done2 = json!({"id": id2, "status": "completed", "exit_code": 0});
        atomic_write_ephemeral(
            &j2.join("status.json"),
            &serde_json::to_vec(&done2).unwrap(),
        )
        .unwrap();

        clear(&root, &id1).unwrap();
        assert!(root.is_dir(), "root must remain while second job exists");
        clear(&root, &id2).unwrap();
        assert!(!root.exists(), "empty jobs root should be removed");
    }
}
