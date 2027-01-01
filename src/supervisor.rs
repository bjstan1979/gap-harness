//! Keeps one headless run going across worker crashes and long outages.
//!
//! Only the worker owns the session lock, and a restarted worker must prove the
//! previous run was unfinished before it may contact the model again. The
//! supervisor only decides whether another attempt is worthwhile, and it judges
//! that by what reached the session log rather than by counting restarts.
mod output;

use crate::agent::session::{RunStatus, SessionPayload, SessionStore};
use crate::headless::{EXIT_CANCELLED, EXIT_INTERRUPTED, EXIT_TIMEOUT, note, terminated};
use crate::provider::types::ChatMessage;
use anyhow::{Context, Result};
use std::path::Path;
use std::process::ExitStatus;
use std::time::{Duration, Instant};
use tokio::process::{Child, Command};

/// Consecutive crashes without any new model output or tool result.
const MAX_IDLE_CRASHES: u32 = 3;
/// Backstop for a run that crashes again after every bit of progress.
const MAX_RESTARTS: u32 = 50;
const MAX_DELAY_SECS: u64 = 300;
const DEFAULT_OUTAGE_SECS: u64 = 7200;

pub struct Job<'a> {
    pub cwd: &'a Path,
    pub provider: &'a str,
    pub model: &'a str,
    pub effort: Option<&'a str>,
    pub json: bool,
    pub result_only: bool,
    pub max_requests: Option<u64>,
    pub timeout: Option<u64>,
    pub session: Option<&'a str>,
    pub goal: Option<&'a str>,
    /// `None` continues an interrupted session from the start, unless `only_wait`.
    pub prompt: Option<&'a str>,
    /// Keep the worker around for alarms and background jobs.
    pub stay: bool,
    /// Start nothing and resume nothing; just be there when an alarm rings.
    pub only_wait: bool,
    pub plugins: &'a [std::path::PathBuf],
    pub no_plugins: bool,
}

#[derive(Debug, PartialEq, Eq)]
enum Next {
    Stop,
    Retry(Duration),
}

/// Pure restart policy; time is passed in.
#[derive(Default)]
struct Policy {
    crashes: u32,
    restarts: u32,
    outages: u32,
    outage: Duration,
}

impl Policy {
    fn next(
        &mut self,
        outage: bool,
        progressed: bool,
        elapsed: Duration,
        patience: Duration,
    ) -> Next {
        if progressed {
            self.crashes = 0;
            self.outages = 0;
            self.outage = Duration::ZERO;
        }
        if self.restarts >= MAX_RESTARTS {
            return Next::Stop;
        }
        let nth = if outage {
            self.outage += elapsed;
            // Short outages keep the old allowance even with patience set to 0.
            if self.outages >= MAX_IDLE_CRASHES && self.outage >= patience {
                return Next::Stop;
            }
            self.outages += 1;
            self.outages
        } else {
            if self.crashes >= MAX_IDLE_CRASHES {
                return Next::Stop;
            }
            self.crashes += 1;
            self.crashes
        };
        self.restarts += 1;
        let delay = Duration::from_secs((1u64 << nth.min(10)).min(MAX_DELAY_SECS));
        if outage {
            self.outage += delay;
        }
        Next::Retry(delay)
    }
}

pub async fn run(job: Job<'_>) -> Result<i32> {
    // Closing the terminal must not end an unattended run. Children inherit this.
    #[cfg(unix)]
    // SAFETY: installs no handler, only ignores the signal.
    unsafe {
        libc::signal(libc::SIGHUP, libc::SIG_IGN);
    }
    // Pin the full ID across restarts, even if a prefix becomes ambiguous later.
    let id = match job.session {
        None => SessionStore::create_new(job.cwd)?.session_id,
        Some(query) => SessionStore::find_by_id_or_prefix(job.cwd, query)?
            .and_then(|path| path.file_stem()?.to_str().map(str::to_owned))
            .unwrap_or_else(|| query.to_owned()),
    };
    note(&format!("[supervisor] session {id}"));
    let mut stream = job
        .json
        .then(|| output::Stream::new(&id, job.result_only, job.stay));
    let code = supervise(&job, &id, &mut stream).await?;
    if let Some(stream) = stream {
        stream.finish(code);
    }
    Ok(code)
}

async fn supervise(job: &Job<'_>, id: &str, stream: &mut Option<output::Stream>) -> Result<i32> {
    let patience = Duration::from_secs(
        std::env::var("GAP_SUPERVISE_OUTAGE_SECS")
            .ok()
            .and_then(|v| v.trim().parse().ok())
            .unwrap_or(DEFAULT_OUTAGE_SECS),
    );
    let stall_limit = std::env::var("GAP_SUPERVISE_STALL_SECS")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .filter(|&s| s > 0)
        .map(Duration::from_secs);
    // One wall clock for every worker, including outage backoff.
    let deadline = job
        .timeout
        .filter(|&s| s > 0)
        .and_then(|s| Instant::now().checked_add(Duration::from_secs(s)));
    let timeout = async {
        match deadline {
            Some(at) => tokio::time::sleep_until(at.into()).await,
            None => std::future::pending::<()>().await,
        }
    };
    tokio::pin!(timeout);
    let mut policy = Policy::default();
    let mut seen = Progress::read(job.cwd, id);
    let run_before = seen.last_run.clone();
    loop {
        let mut cmd = Command::new(crate::agent::self_exe_for_spawn()?);
        if let Some(root) = crate::agent::sandbox::root() {
            cmd.env("GAP_SHELL_WRITE_ROOT", root);
        }
        cmd.current_dir(job.cwd)
            .args(["-P", job.provider, "-m", job.model, "--session", id]);
        if let Some(effort) = job.effort {
            cmd.args(["--effort", effort]);
        }
        if let Some(cap) = job.max_requests {
            // The worker journals reservations and reloads them on --recover.
            cmd.arg(format!("--max-requests={cap}"));
        }
        if let Some(at) = deadline {
            let remaining = at.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Ok(EXIT_TIMEOUT);
            }
            let secs = remaining.as_secs() + u64::from(remaining.subsec_nanos() != 0);
            cmd.arg(format!("--timeout={secs}"));
        }
        // Without a run marker the worker died before contacting the model.
        // Compared by record, not by count: a rollback also removes run markers.
        let nothing_begun = seen.last_run == run_before;
        match job.prompt {
            Some(prompt) if nothing_begun => {
                if let Some(goal) = job.goal {
                    cmd.arg(format!("--gap-goal={goal}"));
                }
                cmd.arg("--literal-prompt")
                    .arg(format!("--prompt={prompt}"));
            }
            // Old unfinished work is not ours to pick up; a turn that began
            // on this watch is.
            None if job.only_wait && nothing_begun => {}
            _ => {
                cmd.arg("--recover");
            }
        }
        if job.stay {
            cmd.arg("--stay");
        }
        if job.json {
            cmd.arg("--json").stdout(std::process::Stdio::piped());
        }
        if job.no_plugins {
            cmd.arg("--no-plugins");
        } else {
            for plugin in job.plugins {
                cmd.arg("--plugin").arg(plugin);
            }
        }
        let started = Instant::now();
        let mut child = cmd.spawn().context("Cannot start worker")?;
        let stdout = child.stdout.take();
        let watch = async {
            let Some(limit) = stall_limit else {
                return std::future::pending::<()>().await;
            };
            let mut last_progress = Instant::now();
            let mut last_results = seen.results;
            let poll = Duration::from_secs(limit.as_secs().clamp(1, 30));
            loop {
                tokio::time::sleep(poll).await;
                let cur = Progress::read(job.cwd, id);
                if cur.results != last_results || !cur.busy {
                    last_results = cur.results;
                    last_progress = Instant::now();
                } else if last_progress.elapsed() >= limit {
                    note(&format!(
                        "[supervisor] worker stalled for {}s without progress; restarting",
                        last_progress.elapsed().as_secs()
                    ));
                    break;
                }
            }
        };
        let wait = async {
            let stop = tokio::select! {
                result = child.wait() => return result.map(|s| (Some(s), None)),
                _ = &mut timeout => Some(EXIT_TIMEOUT),
                _ = tokio::signal::ctrl_c() => Some(EXIT_CANCELLED),
                _ = terminated() => Some(EXIT_INTERRUPTED),
                _ = watch => None,
            };
            stop_worker(&mut child, stop != Some(EXIT_CANCELLED)).await;
            Ok((None, stop))
        };
        // Drain concurrently, including the last events emitted during shutdown.
        let drain = async {
            if let (Some(pipe), Some(out)) = (stdout, stream.as_mut()) {
                out.drain(pipe).await?;
            }
            Ok::<_, std::io::Error>(())
        };
        let (result, drained) = tokio::join!(wait, drain);
        drained?;
        let (status, stop) = result?;
        if let Some(code) = stop {
            return Ok(code);
        }
        let stalled = status.is_none();
        let outage = stalled || status.is_some_and(|s| s.code() == Some(EXIT_INTERRUPTED));
        if !outage && !status.is_some_and(crashed) {
            return Ok(status.and_then(|s| s.code()).unwrap_or(1));
        }
        let now = Progress::read(job.cwd, id);
        // Fewer results mean the agent rolled back, which is progress as well.
        let progressed = now.results != seen.results;
        seen = now;
        let Next::Retry(delay) = policy.next(outage, progressed, started.elapsed(), patience)
        else {
            note(&format!(
                "[supervisor] giving up; continue later with: gap-harness --recover --session {id}"
            ));
            return Ok(status.and_then(|s| s.code()).unwrap_or(EXIT_INTERRUPTED));
        };
        if let Some(out) = stream.as_mut() {
            out.restart(outage, delay);
        }
        note(&format!(
            "[supervisor] {}, resuming in {}s",
            if outage { "interrupted" } else { "worker died" },
            delay.as_secs()
        ));
        tokio::select! {
            _ = &mut timeout => return Ok(EXIT_TIMEOUT),
            _ = tokio::time::sleep(delay) => {}
            _ = tokio::signal::ctrl_c() => return Ok(EXIT_CANCELLED),
            _ = terminated() => return Ok(EXIT_INTERRUPTED),
        }
    }
}

#[cfg(any(windows, test))]
fn is_windows_crash_code(code: u32) -> bool {
    // Native Windows NTSTATUS crash codes; explicitly excludes STATUS_CONTROL_C_EXIT (0xC000_013A).
    matches!(
        code,
        0xC000_0005 // STATUS_ACCESS_VIOLATION
            | 0xC000_0006 // STATUS_IN_PAGE_ERROR
            | 0xC000_001D // STATUS_ILLEGAL_INSTRUCTION
            | 0xC000_00FD // STATUS_STACK_OVERFLOW
            | 0xC000_0374 // STATUS_HEAP_CORRUPTION
            | 0xC000_0409 // STATUS_STACK_BUFFER_OVERRUN
            | 0x4000_0015 // STATUS_FATAL_APP_EXIT
    )
}

fn crashed(status: ExitStatus) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        if matches!(
            status.signal(),
            Some(libc::SIGKILL | libc::SIGSEGV | libc::SIGABRT | libc::SIGBUS)
        ) {
            return true;
        }
    }
    #[cfg(windows)]
    {
        if let Some(code) = status.code().map(|c| c as u32)
            && is_windows_crash_code(code)
        {
            return true;
        }
    }
    status.code() == Some(101) // Rust panic
}

/// Pass the stop on and wait, so no worker outlives its supervisor.
async fn stop_worker(child: &mut Child, recoverable: bool) {
    #[cfg(windows)]
    let _ = recoverable; // Windows uses the same process-tree cleanup for both stop reasons.
    #[cfg(unix)]
    if let Some(pid) = child.id() {
        let signal = if recoverable {
            libc::SIGTERM
        } else {
            libc::SIGINT
        };
        // SAFETY: the child has not been reaped, so the PID is still its own.
        unsafe { libc::kill(pid as i32, signal) };
    }
    #[cfg(windows)]
    if let Some(pid) = child.id() {
        // GenerateConsoleCtrlEvent only reaches console processes sharing our
        // console; taskkill /T reaches the whole tree even when detached.
        let _ = std::process::Command::new("taskkill")
            .args(["/PID", &pid.to_string(), "/F", "/T"])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status();
    }
    if tokio::time::timeout(Duration::from_secs(10), child.wait())
        .await
        .is_err()
    {
        let _ = child.kill().await;
    }
}

#[derive(Default)]
struct Progress {
    /// Entry id and time of the newest run marker.
    last_run: Option<(String, String)>,
    /// A turn is under way, as opposed to waiting for the next one.
    busy: bool,
    results: usize,
}

impl Progress {
    /// Read-only. An unreadable log counts as no progress.
    fn read(cwd: &Path, id: &str) -> Self {
        let store = SessionStore::find_by_id_or_prefix(cwd, id)
            .ok()
            .flatten()
            .and_then(|path| SessionStore::open_at(path).ok());
        let mut progress = Self::default();
        for entry in store.iter().flat_map(|s| &s.entries) {
            match &entry.payload {
                SessionPayload::Run { status, .. } => {
                    progress.last_run = Some((entry.id.clone(), entry.timestamp.clone()));
                    progress.busy = *status == RunStatus::Running;
                }
                SessionPayload::Message { message }
                    if matches!(
                        message,
                        ChatMessage::Assistant { .. } | ChatMessage::Tool { .. }
                    ) =>
                {
                    // Placeholders written by recovery itself are not progress.
                    let placeholder = matches!(message, ChatMessage::Tool { content, .. }
                        if content.starts_with("Interrupted: outcome unknown."));
                    progress.results += usize::from(!placeholder);
                }
                _ => {}
            }
        }
        progress
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const S: Duration = Duration::from_secs(1);

    #[test]
    fn windows_crash_codes_detect_native_faults_but_not_ctrl_c() {
        assert!(is_windows_crash_code(0xC000_0005));
        assert!(is_windows_crash_code(0xC000_00FD));
        assert!(is_windows_crash_code(0xC000_0409));
        assert!(is_windows_crash_code(0x4000_0015));
        assert!(!is_windows_crash_code(0xC000_013A)); // STATUS_CONTROL_C_EXIT
        assert!(!is_windows_crash_code(0));
        assert!(!is_windows_crash_code(1));
    }

    #[test]
    fn crashes_without_progress_stop_after_three_restarts() {
        let mut policy = Policy::default();
        for secs in [2, 4, 8] {
            assert_eq!(policy.next(false, false, S, S), Next::Retry(S * secs));
        }
        assert_eq!(policy.next(false, false, S, S), Next::Stop);
    }

    #[test]
    fn progress_renews_the_allowance_up_to_a_total() {
        let mut policy = Policy::default();
        let mut restarts = 0;
        while policy.next(false, true, S, S) != Next::Stop {
            restarts += 1;
        }
        assert_eq!(restarts, MAX_RESTARTS);
    }

    #[test]
    fn outages_are_bounded_by_time_with_capped_delay() {
        let mut policy = Policy::default();
        let (mut waited, mut longest) = (Duration::ZERO, Duration::ZERO);
        while let Next::Retry(delay) = policy.next(true, false, S, S * 7200) {
            waited += delay + S;
            longest = longest.max(delay);
        }
        assert!(waited >= S * 7200 && waited < S * 7800, "{waited:?}");
        assert_eq!(longest, S * 300);
        let mut old = Policy::default();
        for _ in 0..3 {
            assert!(matches!(
                old.next(true, false, S, Duration::ZERO),
                Next::Retry(_)
            ));
        }
        assert_eq!(old.next(true, false, S, Duration::ZERO), Next::Stop);
    }
}
