//! Foreground shell: bounded capture, process-group ownership and cleanup of
//! commands whose harness died before their result was saved.
use anyhow::{Context, Result, bail, ensure};
use sha2::{Digest, Sha256};
use std::collections::VecDeque;
use std::path::Path;
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::AsyncReadExt;
use tokio::sync::watch;
use tokio::task::JoinHandle;

const MAX_OUTPUT_CHARS: usize = 24_000;
/// Between asking a command to stop and killing what is left of it. Halved for
/// every tool call this process itself runs in, see `stop_grace`.
const STOP_GRACE: Duration = Duration::from_secs(1);
/// Searched before PATH by every shell the agent starts, and by the probe that
/// tells the model which programs exist.
pub const HOME_BIN_DIRS: [&str; 3] = [".local/bin", ".cargo/bin", ".npm-global/bin"];
pub const DEFAULT_TIMEOUT_SECS: u64 = 120;
pub const MAX_TIMEOUT_SECS: u64 = 600;

/// Inherited by every process of one tool call. Unlike a saved PID it cannot
/// come to name an unrelated process.
pub const CALL_ENV: &str = "GAP_TOOL_CALL";

pub fn call_marker(session: &Path, call_id: &str) -> String {
    let mut digest = Sha256::new();
    digest.update(session.as_os_str().as_encoded_bytes());
    digest.update([0]);
    digest.update(call_id);
    digest.finalize()[..16]
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

#[derive(Default)]
struct Captured {
    head: Vec<u8>,
    tail: VecDeque<u8>,
    total: usize,
}

pub(super) fn trim_utf8_start(bytes: &[u8]) -> &[u8] {
    let skip = bytes
        .iter()
        .take(3)
        .take_while(|&&b| (b & 0xC0) == 0x80)
        .count();
    &bytes[skip..]
}

fn trim_utf8_end(bytes: &[u8]) -> &[u8] {
    let start = bytes.len().saturating_sub(4);
    let mut pos = start;
    while pos < bytes.len() {
        match std::str::from_utf8(&bytes[pos..]) {
            Ok(_) => return bytes,
            Err(err) if err.error_len().is_none() => return &bytes[..pos + err.valid_up_to()],
            Err(err) => pos += err.valid_up_to() + err.error_len().unwrap_or(1),
        }
    }
    bytes
}

pub(crate) fn decode_shell_bytes(bytes: &[u8]) -> String {
    if let Ok(s) = std::str::from_utf8(bytes) {
        return s.to_owned();
    }
    #[cfg(windows)]
    {
        unsafe extern "system" {
            fn MultiByteToWideChar(
                code_page: u32,
                dw_flags: u32,
                lp_multi_byte_str: *const u8,
                cb_multi_byte: i32,
                lp_wide_char_str: *mut u16,
                cch_wide_char: i32,
            ) -> i32;
        }
        if !bytes.is_empty()
            && let Ok(len) = i32::try_from(bytes.len())
        {
            // SAFETY: CP_ACP (0) converts legacy console/ANSI output to UTF-16.
            let needed =
                unsafe { MultiByteToWideChar(0, 0, bytes.as_ptr(), len, std::ptr::null_mut(), 0) };
            if needed > 0 {
                let mut wide = vec![0u16; needed as usize];
                let written = unsafe {
                    MultiByteToWideChar(0, 0, bytes.as_ptr(), len, wide.as_mut_ptr(), needed)
                };
                if written > 0 {
                    wide.truncate(written as usize);
                    return String::from_utf16_lossy(&wide);
                }
            }
        }
    }
    String::from_utf8_lossy(bytes).into_owned()
}

impl Captured {
    fn push(&mut self, block: &[u8]) {
        self.total += block.len();
        let first = block.len().min(MAX_OUTPUT_CHARS - self.head.len());
        self.head.extend_from_slice(&block[..first]);
        self.tail.extend(&block[first..]);
        let excess = self.tail.len().saturating_sub(MAX_OUTPUT_CHARS);
        self.tail.drain(..excess);
    }

    /// The newest output, for display while the command runs.
    fn recent(&self) -> String {
        const SHOWN: usize = 2_000;
        let mut bytes: Vec<u8> = Vec::new();
        let truncated = self.total > SHOWN;
        if self.tail.len() < SHOWN {
            let from_head = SHOWN - self.tail.len();
            bytes.extend(&self.head[self.head.len().saturating_sub(from_head)..]);
        }
        bytes.extend(self.tail.iter().skip(self.tail.len().saturating_sub(SHOWN)));
        let slice = if truncated {
            trim_utf8_start(&bytes)
        } else {
            &bytes
        };
        decode_shell_bytes(slice)
    }

    fn text(&self) -> String {
        let kept = self.head.len() + self.tail.len();
        if self.total > kept {
            let omitted = self.total - kept;
            let mut out = trim_utf8_end(&self.head).to_vec();
            out.extend_from_slice(
                format!(
                    "\n[output omitted: {omitted} bytes of {} total]\n",
                    self.total
                )
                .as_bytes(),
            );
            let tail_bytes: Vec<u8> = self.tail.iter().copied().collect();
            out.extend_from_slice(trim_utf8_start(&tail_bytes));
            decode_shell_bytes(&out)
        } else {
            let mut out = self.head.clone();
            out.extend(&self.tail);
            decode_shell_bytes(&out)
        }
    }
}

/// Output lives outside the reader task, so stopping the task never loses it.
struct Pipe {
    seen: Arc<Mutex<Captured>>,
    task: JoinHandle<()>,
}

impl Pipe {
    fn new(mut stream: impl tokio::io::AsyncRead + Unpin + Send + 'static) -> Self {
        let seen = Arc::new(Mutex::new(Captured::default()));
        let sink = Arc::clone(&seen);
        let task = tokio::spawn(async move {
            let mut block = [0; 8192];
            while let Ok(n) = stream.read(&mut block).await {
                if n == 0 {
                    break;
                }
                sink.lock().unwrap().push(&block[..n]);
            }
        });
        Self { seen, task }
    }

    /// Returns the text so far and whether the pipe is still held open.
    async fn finish(mut self, wait: Duration, mut cancel: watch::Receiver<bool>) -> (String, bool) {
        // On abort the caller already limits the final flush to 200 ms.
        let interruptible = wait > Duration::from_millis(200);
        let open = tokio::select! {
            biased;
            result = &mut self.task => result.is_err(),
            _ = cancelled(&mut cancel), if interruptible => true,
            _ = tokio::time::sleep(wait) => true,
        };
        self.task.abort();
        let text = self.seen.lock().unwrap().text();
        (text, open)
    }
}

enum Outcome {
    Exited(std::process::ExitStatus),
    Aborted,
    TimedOut,
}

pub async fn run(
    command: &str,
    dir: &Path,
    timeout_secs: u64,
    marker: &str,
    session: &super::session::SessionStore,
    cancel_rx: &mut watch::Receiver<bool>,
    progress: Option<&(dyn Fn(String) + Send + Sync)>,
) -> Result<String> {
    run_for_session(
        command,
        dir,
        timeout_secs,
        marker,
        &session.path,
        session.turn_id,
        cancel_rx,
        progress,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
pub async fn run_for_session(
    command: &str,
    dir: &Path,
    timeout_secs: u64,
    marker: &str,
    session_path: &Path,
    turn_id: uuid::Uuid,
    cancel_rx: &mut watch::Receiver<bool>,
    progress: Option<&(dyn Fn(String) + Send + Sync)>,
) -> Result<String> {
    ensure!(!*cancel_rx.borrow(), "Command aborted before it started");
    ensure!(
        dir.is_dir(),
        "Working directory does not exist: {}",
        dir.display()
    );

    let mut cmd = super::shell_launch::command(command);
    let stop = session_path.with_extension(format!("cancel-{}", uuid::Uuid::new_v4()));
    let mut chain = super::cancel_chain::chain_for(session_path, turn_id)?;
    chain.push(std::path::absolute(&stop)?);
    cmd.env(super::cancel_chain::CANCEL, serde_json::to_string(&chain)?)
        .env(super::cancel_chain::SUBAGENT, "1");
    cmd.current_dir(dir)
        .env(CALL_ENV, nested_marker(marker))
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    #[cfg(unix)]
    {
        // Start a fresh POSIX session (sid == pgid == pid, no controlling terminal)
        // so commands invoking interactive shells or touching /dev/tty (e.g.
        // `bash -ic`, `ssh`) never stop on SIGTTIN/SIGTTOU when gap-harness runs
        // under an interactive TTY/TUI, while keeping process-group signalling intact.
        // SAFETY: `libc::setsid` is async-signal-safe per POSIX.1-2008.
        unsafe {
            cmd.pre_exec(|| {
                if libc::setsid() == -1 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
    }
    #[cfg(windows)]
    {
        cmd.creation_flags(0x00000004 | 0x08000000); // CREATE_SUSPENDED | CREATE_NO_WINDOW
    }
    if let Some(path) = search_path() {
        cmd.env("PATH", path);
    }
    let mut child = {
        #[cfg(windows)]
        {
            use super::win32_job::ResumeScope;
            let mut raw = cmd.spawn().context("Cannot start shell")?;
            let pid = raw.id().context("Missing child pid")?;
            // Foreground commands do NOT set KILL_ON_JOB_CLOSE so intentional
            // detached daemons (e.g. agent-browser Chrome) survive normal exit.
            // Timeout or abort explicitly invokes TerminateJobObject on the tree.
            if let Err(e) = super::win32_job::attach_child_pid(pid, marker, false) {
                // Never resume an unattached process; terminate it while still suspended.
                let _ = raw.start_kill();
                let _ = raw.wait().await;
                return Err(e);
            }
            if let Err(e) = super::win32_job::resume_threads(pid, ResumeScope::First) {
                let _ = raw.start_kill();
                super::win32_job::terminate_job(marker, false);
                super::win32_job::release_active(marker);
                let _ = raw.wait().await;
                return Err(e);
            }
            raw
        }
        #[cfg(not(windows))]
        cmd.spawn().context("Cannot start shell")?
    };
    let pid = child.id();
    let stdout = Pipe::new(child.stdout.take().context("Missing stdout pipe")?);
    let stderr = Pipe::new(child.stderr.take().context("Missing stderr pipe")?);

    let started = tokio::time::Instant::now();
    let deadline = tokio::time::sleep(Duration::from_secs(timeout_secs));
    tokio::pin!(deadline);
    let mut tick = tokio::time::interval(Duration::from_millis(300));
    let mut reported = 0;
    let outcome = loop {
        tokio::select! {
            biased;
            _ = cancelled(cancel_rx) => break Outcome::Aborted,
            _ = &mut deadline => break Outcome::TimedOut,
            status = child.wait() => break Outcome::Exited(status?),
            _ = tick.tick(), if progress.is_some() => {
                let totals = stdout.seen.lock().unwrap().total + stderr.seen.lock().unwrap().total;
                if totals != reported && let Some(report) = progress {
                    reported = totals;
                    let out = stdout.seen.lock().unwrap().recent();
                    let err = stderr.seen.lock().unwrap().recent();
                    report(join_streams(&out, &err));
                }
            }
        }
    };
    let exited = matches!(outcome, Outcome::Exited(_));
    if !exited {
        if let Err(err) = std::fs::write(stop, []) {
            crate::headless::note(&format!("Could not signal linked jobs: {err}"));
        }
        let until =
            tokio::time::Instant::now() + stop_grace(std::env::var(CALL_ENV).ok().as_deref());
        if let Some(pid) = pid {
            signal_group(pid, marker, true);
        }
        if tokio::time::timeout_at(until, child.wait()).await.is_err() {
            if let Some(pid) = pid {
                signal_group(pid, marker, false);
            }
            let _ = child.start_kill();
            let _ = tokio::time::timeout(Duration::from_millis(200), child.wait()).await;
        }
        // Bash itself goes at once; what it started may ignore the request.
        if let Some(pid) = pid {
            end_group(pid, marker, until).await;
        }
    }
    // A short-lived child can still be flushing output after its shell exits.
    // Properly detached daemons close stdio so EOF returns immediately (<1ms).
    let wait = if exited {
        Duration::from_secs(timeout_secs)
            .saturating_sub(started.elapsed())
            .min(Duration::from_secs(3))
    } else {
        Duration::from_millis(200)
    };
    let ((out, out_open), (err, err_open)) = tokio::join!(
        stdout.finish(wait, cancel_rx.clone()),
        stderr.finish(wait, cancel_rx.clone())
    );
    #[cfg(windows)]
    super::win32_job::release_active(marker);
    let mut text = join_streams(&out, &err);
    if exited && (out_open || err_open) {
        text.push_str("\n[note: a background child kept stdout/stderr open after shell exit; later output is not captured]");
    }
    match outcome {
        Outcome::Exited(status) if status.success() => Ok(if text.is_empty() {
            "(no output)".into()
        } else {
            text
        }),
        Outcome::Exited(status) => {
            bail!(
                "Command exited with code {}\n{text}",
                status.code().unwrap_or(-1)
            )
        }
        Outcome::Aborted => {
            let elapsed = started.elapsed().as_secs_f32();
            bail!("Command aborted after {elapsed:.1}s; side effects may be partial.\n{text}")
        }
        Outcome::TimedOut => {
            let hint = if timeout_secs < MAX_TIMEOUT_SECS {
                format!("Foreground bash accepts a longer timeout up to {MAX_TIMEOUT_SECS}s.")
            } else {
                format!(
                    "Foreground limit reached ({MAX_TIMEOUT_SECS}s). For longer runs use bg_task start."
                )
            };
            bail!(
                "Command timed out after {timeout_secs}s and was killed; side effects may be partial. Check partial results before retrying. {hint} Output so far:\n{text}"
            )
        }
    }
}

/// Resolves only on a real cancellation, not when the sender goes away.
pub async fn cancelled(cancel_rx: &mut watch::Receiver<bool>) {
    while !*cancel_rx.borrow() {
        if cancel_rx.changed().await.is_err() {
            std::future::pending::<()>().await;
        }
    }
}

fn join_streams(stdout: &str, stderr: &str) -> String {
    if stderr.is_empty() {
        return truncate_middle(stdout, MAX_OUTPUT_CHARS);
    }
    const HEADER: &str = "[stderr]\n";
    if stdout.is_empty() {
        return format!(
            "{HEADER}{}",
            truncate_middle(stderr, MAX_OUTPUT_CHARS.saturating_sub(HEADER.len()))
        );
    }
    let sep = if stdout.ends_with('\n') {
        HEADER
    } else {
        "\n[stderr]\n"
    };
    let budget = MAX_OUTPUT_CHARS.saturating_sub(sep.len());
    let out_chars = stdout.chars().count();
    let err_chars = stderr.chars().count();
    if out_chars + err_chars <= budget {
        return format!("{stdout}{sep}{stderr}");
    }
    let half = budget / 2;
    let (out_budget, err_budget) = if out_chars <= half {
        (out_chars, budget - out_chars)
    } else if err_chars <= half {
        (budget - err_chars, err_chars)
    } else {
        (half, budget - half)
    };
    let out_part = truncate_middle(stdout, out_budget);
    let err_part = truncate_middle(stderr, err_budget);
    let nl = if out_part.ends_with('\n') { "" } else { "\n" };
    format!("{out_part}{nl}{HEADER}{err_part}")
}

pub fn truncate_middle(text: &str, max_chars: usize) -> String {
    let chars: Vec<char> = text.chars().collect();
    if chars.len() <= max_chars {
        return text.to_string();
    }
    let head = max_chars / 2;
    let tail = max_chars - head;
    let omitted = chars.len() - max_chars;
    let h: String = chars[..head].iter().collect();
    let t: String = chars[chars.len() - tail..].iter().collect();
    format!("{h}\n… [{omitted} chars omitted] …\n{t}")
}

// A sub-agent keeps the outer marker, so stopping the outer call reaches it.
fn nested_marker(marker: &str) -> String {
    match std::env::var(CALL_ENV) {
        Ok(outer) if !outer.is_empty() => format!("{outer},{marker}"),
        _ => marker.to_owned(),
    }
}

/// A sub-agent has to be done with its own commands before the agent above it
/// runs out of patience, or it is killed and leaves them behind.
fn stop_grace(outer_calls: Option<&str>) -> Duration {
    let depth = outer_calls
        .unwrap_or_default()
        .split(',')
        .filter(|m| !m.is_empty())
        .count();
    STOP_GRACE / (1 << depth.min(4))
}

fn signal_group(pid: u32, marker: &str, graceful: bool) {
    #[cfg(unix)]
    // SAFETY: plain signal syscalls on a child that has not been reaped yet.
    unsafe {
        let sig = if graceful {
            libc::SIGTERM
        } else {
            libc::SIGKILL
        };
        if libc::kill(-(pid as libc::pid_t), sig) != 0 {
            let _ = libc::kill(pid as libc::pid_t, sig);
        }
        if graceful {
            let _ = libc::kill(-(pid as libc::pid_t), libc::SIGCONT);
        }
    }
    #[cfg(windows)]
    {
        let _ = pid;
        // The job was named after the marker this call's child inherited.
        super::win32_job::terminate_job(marker, graceful);
    }
    #[cfg(not(any(unix, windows)))]
    let _ = (pid, marker, graceful);
    #[cfg(unix)]
    let _ = marker;
}

/// Waits for the rest of a process group and kills what is still there at
/// `until`. The number cannot be taken over while a member is alive.
pub(super) async fn end_group(pid: u32, marker: &str, until: tokio::time::Instant) {
    #[cfg(unix)]
    {
        // SAFETY: signal 0 only asks whether the group exists.
        let alive = || unsafe { libc::kill(-(pid as libc::pid_t), 0) } == 0;
        while alive() {
            if tokio::time::Instant::now() >= until {
                // SAFETY: a plain signal to a group that was alive just now.
                unsafe { libc::kill(-(pid as libc::pid_t), libc::SIGKILL) };
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }
    #[cfg(windows)]
    {
        let _ = pid;
        while super::win32_job::job_alive(marker) {
            if tokio::time::Instant::now() >= until {
                super::win32_job::terminate_job(marker, false);
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }
    #[cfg(not(any(unix, windows)))]
    let _ = (pid, marker, until);
    #[cfg(unix)]
    let _ = marker;
}

/// PATH with the usual per-user directories in front, plus any extra directories
/// learned from the one-shot login shell probe.
pub(super) fn search_path() -> Option<std::ffi::OsString> {
    let home = crate::agent::home_dir()?;
    let current = std::env::var_os("PATH").unwrap_or_default();
    #[cfg(windows)]
    let mut known = super::win32_job::split_path_var(&current.to_string_lossy());
    #[cfg(not(windows))]
    let mut known: Vec<_> = std::env::split_paths(&current).collect();
    if let Some(login) = super::shell_launch::login_path() {
        #[cfg(windows)]
        let login_dirs = super::win32_job::split_path_var(&login.to_string_lossy());
        #[cfg(not(windows))]
        let login_dirs: Vec<_> = std::env::split_paths(login).collect();
        for dir in login_dirs {
            if !known.contains(&dir) {
                known.push(dir);
            }
        }
    }
    let extra: Vec<_> = HOME_BIN_DIRS
        .iter()
        .map(|dir| home.join(dir))
        .chain(win_user_bin_dirs(&home))
        .filter(|dir| !known.contains(dir))
        .collect();
    #[cfg(windows)]
    return super::win32_job::join_path_var(&extra.into_iter().chain(known).collect::<Vec<_>>());
    #[cfg(not(windows))]
    std::env::join_paths(extra.into_iter().chain(known.iter().cloned())).ok()
}

#[cfg(windows)]
fn win_user_bin_dirs(home: &Path) -> Vec<std::path::PathBuf> {
    [
        home.join("AppData/Local/Programs/Git/cmd"),
        home.join("AppData/Local/Microsoft/WinGet/Links"),
        std::path::PathBuf::from("C:\\Program Files\\Git\\cmd"),
        std::path::PathBuf::from("C:\\Program Files\\Git\\usr\\bin"),
    ]
    .into_iter()
    .filter(|p| p.is_dir())
    .collect()
}

#[cfg(not(windows))]
fn win_user_bin_dirs(_home: &Path) -> Vec<std::path::PathBuf> {
    Vec::new()
}

/// Stop what an interrupted call left running, so the state the model inspects
/// next no longer moves. Returns how many processes were stopped. Processes of
/// calls that did return a result carry other markers and are never touched.
pub fn stop_orphans(marker: &str) -> usize {
    #[cfg(windows)]
    return super::win32_job::stop_orphans(marker);
    #[cfg(not(windows))]
    {
        #[cfg(target_os = "linux")]
        {
            let mut stopped = std::collections::HashSet::new();
            // Repeat: a process may fork between the scan and the signal.
            for _ in 0..20 {
                let live = marked_processes(marker);
                if live.is_empty() {
                    break;
                }
                for pid in live {
                    // SAFETY: the environment was matched immediately before.
                    unsafe { libc::kill(pid, libc::SIGKILL) };
                    stopped.insert(pid);
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            stopped.len()
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = marker;
            0
        }
    }
}

#[cfg(target_os = "linux")]
fn marked_processes(marker: &str) -> Vec<libc::pid_t> {
    let own = std::process::id() as libc::pid_t;
    let Ok(entries) = std::fs::read_dir("/proc") else {
        return Vec::new();
    };
    entries
        .flatten()
        .filter_map(|e| e.file_name().to_str()?.parse::<libc::pid_t>().ok())
        .filter(|pid| *pid != own)
        .filter(|pid| {
            // Zombies have an empty environment and drop out here.
            std::fs::read(format!("/proc/{pid}/environ")).is_ok_and(|env| {
                env.split(|b| *b == 0).any(|var| {
                    std::str::from_utf8(var)
                        .ok()
                        .and_then(|v| v.strip_prefix(CALL_ENV)?.strip_prefix('='))
                        .is_some_and(|v| v.split(',').any(|m| m == marker))
                })
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nested_calls_give_up_before_the_outer_one() {
        let grace = [None, Some(""), Some("a"), Some("a,b"), Some("a,b,c,d,e,f")]
            .map(|m| stop_grace(m).as_millis());
        assert_eq!(grace, [1000, 1000, 500, 250, 62]);
    }

    #[test]
    fn captured_truncation_preserves_utf8_boundaries() {
        let mut cap = Captured::default();
        // 3-byte UTF-8 characters shifted by 1 ASCII byte so both head and tail boundaries land mid-character.
        let mut payload = vec![b'a'];
        for _ in 0..20_000 {
            payload.extend_from_slice("汉".as_bytes());
        }
        cap.push(&payload);
        let text = cap.text();
        assert!(text.contains("[output omitted:"));
        assert!(text.contains("bytes of 60001 total]"));
        assert!(!text.contains('\u{FFFD}'));
        assert!(!cap.recent().contains('\u{FFFD}'));
    }

    #[test]
    fn join_streams_preserves_stdout_tail_separator_and_stderr_tail() {
        let stdout = format!(
            "{}test result: FAILED. 10 passed; 2 failed\n",
            "o".repeat(20_000)
        );
        let stderr = format!("{}stderr-tail-clue\n", "e".repeat(20_000));
        let joined = join_streams(&stdout, &stderr);
        assert!(joined.chars().count() <= MAX_OUTPUT_CHARS + 128);
        assert!(
            joined.contains("10 passed; 2 failed"),
            "missing stdout tail"
        );
        assert!(joined.contains("[stderr]\n"), "missing stderr separator");
        assert!(joined.contains("stderr-tail-clue"), "missing stderr tail");
    }
}
