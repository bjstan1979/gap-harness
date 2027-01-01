//! Foreground shell: bounded capture, process-group ownership and cleanup of
//! commands whose harness died before their result was saved.
use anyhow::{Context, Result, ensure};
use sha2::{Digest, Sha256};
use std::collections::VecDeque;
use std::path::Path;
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::AsyncReadExt;
use tokio::sync::watch;
use tokio::task::JoinHandle;

#[path = "shell_output.rs"]
pub(super) mod output;

const MAX_OUTPUT_CHARS: usize = 16_000;
pub(super) const SMALL_OVERFLOW_ABSORB_BYTES: usize = 4_096;
pub(super) const BASH_INLINE_MAX_BYTES: usize = 16_000;
pub(super) const BASH_INLINE_ABSORB_LIMIT: usize =
    BASH_INLINE_MAX_BYTES + SMALL_OVERFLOW_ABSORB_BYTES;
pub(super) const RECALL_MARKER: &str = "[bash output recall:";
pub(super) const EDIT_PREVIEW_BYTES: usize = 8192;
const EDIT_PREVIEW_TAIL_BYTES: usize = 2048;
/// Between asking a command to stop and killing what is left of it. Halved for
/// every tool call this process itself runs in, see `stop_grace`.
const STOP_GRACE: Duration = Duration::from_secs(1);
/// Searched before PATH by every shell the agent starts, and by the probe that
/// tells the model which programs exist.
pub fn home_bin_dirs(home: &Path) -> [std::path::PathBuf; 3] {
    [".local", ".cargo", ".npm-global"].map(|dir| home.join(dir).join("bin"))
}
pub const DEFAULT_TIMEOUT_SECS: u64 = 120;
pub const MAX_TIMEOUT_SECS: u64 = 1200;

// Budget common network operations only when the caller omitted the timeout.
// Recognize command heads (including setup; git -C "$work" fetch ...).
pub(super) fn network_timeout(command: &str) -> Option<u64> {
    use regex::Regex;
    use std::sync::LazyLock;
    static TRANSFER: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(concat!(
            r"(?m)(?:^|[;&|])[ \t]*(?:",
            r#"git(?:[ \t]+(?:-C|-c)[ \t]+(?:"[^"]*"|'[^']*'|[^\s;&|]+))*[ \t]+(?:clone|fetch|pull)"#,
            r"|gh[ \t]+(?:repo[ \t]+clone|release[ \t]+download)",
            r"|wget|curl[ \t]+(?:[^;&|\n]*[ \t])?(?:-[a-zA-Z]*[oO]|--output)",
            r")(?:\s|[;&|]|$)"
        )).unwrap()
    });
    static INSTALL: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(concat!(
            r"(?m)(?:^|[;&|])[ \t]*(?:",
            r"(?:npm|pnpm|yarn|bun)[ \t]+(?:ci|i|install|add)",
            r"|(?:python[\d.]*[ \t]+-m[ \t]+|uv[ \t]+)?pip[\d.]*[ \t]+install",
            r"|uv[ \t]+sync|cargo[ \t]+(?:fetch|install)",
            r")(?:\s|[;&|]|$)"
        ))
        .unwrap()
    });
    if TRANSFER.is_match(command) {
        Some(1200)
    } else if INSTALL.is_match(command) {
        Some(600)
    } else {
        None
    }
}

pub(super) fn foreground_timeout(command: &str, timeout: Option<u64>) -> u64 {
    timeout
        .filter(|&n| n > 0)
        .or_else(|| network_timeout(command))
        .unwrap_or(DEFAULT_TIMEOUT_SECS)
        .min(MAX_TIMEOUT_SECS)
}

/// Inherited by every process of one tool call. Unlike a saved PID it cannot
/// come to name an unrelated process.
pub const CALL_ENV: &str = "GAP_TOOL_CALL";

/// Bound both success diffs and failure diagnostics before they are emitted or
/// persisted. Return true only if a usable recall reference was published.
pub(super) async fn bound_edit_output(session: &Path, text: &mut String) -> bool {
    bound_archived_output(
        session,
        "edit",
        output::save_edit,
        EDIT_PREVIEW_BYTES,
        EDIT_PREVIEW_TAIL_BYTES,
        0,
        text,
    )
    .await
}

/// Bound oversized bash check output with small-overflow absorption and archive
/// under `bash-output:` so it matches shell recall references.
pub(super) async fn bound_bash_output(
    session: &Path,
    max_bytes: usize,
    tail_bytes: usize,
    text: &mut String,
) -> bool {
    bound_archived_output(
        session,
        "bash",
        output::save_bash,
        max_bytes,
        tail_bytes,
        SMALL_OVERFLOW_ABSORB_BYTES,
        text,
    )
    .await
}

/// Bound oversized external tool output (MCP / script) with head + tail preview
/// and archive full raw output (up to 8 MiB) for lossless `history_ref` recall.
pub(super) async fn bound_tool_output(
    session: &Path,
    label: &str,
    max_bytes: usize,
    tail_bytes: usize,
    text: &mut String,
) -> bool {
    bound_archived_output(
        session,
        label,
        output::save_tool_output,
        max_bytes,
        tail_bytes,
        SMALL_OVERFLOW_ABSORB_BYTES,
        text,
    )
    .await
}

async fn bound_archived_output(
    session: &Path,
    label: &str,
    save_fn: fn(&Path, &str) -> Result<(String, usize)>,
    max_bytes: usize,
    tail_bytes: usize,
    absorb_bytes: usize,
    text: &mut String,
) -> bool {
    super::secrets::redact(text);
    let total = text.len();
    if total <= max_bytes.saturating_add(absorb_bytes) {
        return false;
    }
    let tail_keep = tail_bytes.min(max_bytes / 2);
    let head = text.floor_char_boundary(max_bytes - tail_keep);
    let tail = text.ceil_char_boundary(total - tail_keep);
    let omitted = tail.saturating_sub(head);
    let preview = format!(
        "{}\n[inline {label} output truncated: {omitted} of {total} bytes omitted ({head}..{tail})]\n{}",
        &text[..head],
        &text[tail..]
    );
    let raw = std::mem::replace(text, preview);
    let session = session.to_path_buf();
    match tokio::task::spawn_blocking(move || save_fn(&session, &raw)).await {
        Ok(Ok((id, saved))) => {
            let suggested_offset = head.min(saved);
            if saved < total {
                text.push_str(&format!(
                    "\n[{label} output recall: omitted bytes {head}..{tail}/{total} (archived 0..{saved}; {} bytes after offset {saved} not archived, 8 MiB limit); history_ref({{\"entryId\":\"{id}\",\"offset\":{suggested_offset}}}) (byte offset or pattern)]",
                    total - saved
                ));
            } else {
                text.push_str(&format!(
                    "\n[{label} output recall: omitted bytes {head}..{tail}/{total}; history_ref({{\"entryId\":\"{id}\",\"offset\":{suggested_offset}}}) (byte offset or pattern)]"
                ));
            }
            true
        }
        _ => {
            text.push_str(&format!(
                "\n[{label} output archive unavailable; omitted bytes cannot be recalled]"
            ));
            false
        }
    }
}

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
    saved: u64,
    archive_error: bool,
    read_error: bool,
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
    archive: Option<output::Archive>,
}

struct PipeResult {
    preview: String,
    captured: usize,
    non_utf8: bool,
    saved: u64,
    archive_error: bool,
    incomplete: bool,
    archive: Option<output::Archive>,
}

impl PipeResult {
    fn recall(self, session: &Path, stream: &str, omitted: Option<(usize, usize)>) -> String {
        let mut note = format!("\n{RECALL_MARKER} {stream}");
        let saved = if self.saved > 0 {
            match self
                .archive
                .and_then(|archive| archive.publish(session, self.saved).ok())
            {
                Some(id) => {
                    match omitted.filter(|(start, end)| start < end) {
                        Some((start, end)) => {
                            let suggested = (start as u64).min(self.saved);
                            if self.saved < self.captured as u64 {
                                note.push_str(&format!(
                                    ", omitted bytes {start}..{end}/{} (archived 0..{}); history_ref({{\"entryId\":\"{id}\",\"offset\":{suggested}}}) (byte offset or pattern)",
                                    self.captured, self.saved
                                ));
                            } else {
                                note.push_str(&format!(
                                    ", omitted bytes {start}..{end}/{}; history_ref({{\"entryId\":\"{id}\",\"offset\":{suggested}}}) (byte offset or pattern)",
                                    self.captured
                                ));
                            }
                        }
                        None => {
                            note.push_str(&format!(
                                ", raw bytes 0..{}; history_ref({{\"entryId\":\"{id}\",\"offset\":0}}) (byte offset or pattern)",
                                self.saved
                            ));
                        }
                    }
                    self.saved
                }
                None => 0,
            }
        } else {
            0
        };
        if saved < self.captured as u64 {
            let reason = if saved == 0 || self.archive_error {
                "archive unavailable or interrupted"
            } else if saved == output::LIMIT {
                "8 MiB per-stream archive limit"
            } else {
                "interrupted archive flush"
            };
            note.push_str(&format!(
                "; {} captured bytes after offset {saved} not archived ({reason}); only the preview may contain some of them",
                self.captured as u64 - saved
            ));
        }
        if self.incomplete {
            note.push_str(
                "; pipe did not reach EOF, so additional bytes may not have been captured at all",
            );
        }
        note.push(']');
        note
    }
}

impl Drop for Pipe {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl Pipe {
    fn new(mut stream: impl tokio::io::AsyncRead + Unpin + Send + 'static, session: &Path) -> Self {
        let (archive, mut writer) = match output::Archive::create(session) {
            Ok((archive, file)) => (Some(archive), Some(file)),
            Err(_) => (None, None),
        };
        let seen = Arc::new(Mutex::new(Captured::default()));
        let sink = Arc::clone(&seen);
        let task = tokio::spawn(async move {
            let mut block = [0; 8192];
            let mut filter = super::secrets::Filter::new();
            let mut saved = 0;
            loop {
                let n = match stream.read(&mut block).await {
                    Ok(n) => n,
                    Err(_) => {
                        sink.lock().unwrap().read_error = true;
                        break;
                    }
                };
                let clean = filter.push(&block[..n], n == 0);
                if clean.is_empty() && n == 0 {
                    break;
                }
                sink.lock().unwrap().push(&clean);
                if let Some(file) = writer.as_mut() {
                    match output::Archive::append(file, &clean, saved).await {
                        Ok(n) => {
                            saved += n as u64;
                            sink.lock().unwrap().saved = saved;
                        }
                        Err(_) => {
                            sink.lock().unwrap().archive_error = true;
                            writer = None;
                        }
                    }
                }
                if n == 0 {
                    break;
                }
            }
        });
        Self {
            seen,
            task,
            archive,
        }
    }

    async fn finish(mut self, wait: Duration, mut cancel: watch::Receiver<bool>) -> PipeResult {
        // On abort the caller already limits the final flush to 200 ms.
        let interruptible = wait > Duration::from_millis(200);
        let open = tokio::select! {
            biased;
            result = &mut self.task => result.is_err(),
            _ = cancelled(&mut cancel), if interruptible => true,
            _ = tokio::time::sleep(wait) => true,
        };
        self.task.abort();
        let mut seen = self.seen.lock().unwrap();
        let non_utf8 = if seen.total == seen.head.len() + seen.tail.len() {
            let mut bytes = seen.head.clone();
            bytes.extend_from_slice(seen.tail.make_contiguous());
            std::str::from_utf8(&bytes).is_err()
        } else {
            let head_bad = match std::str::from_utf8(&seen.head) {
                Ok(_) => false,
                Err(e) => e.error_len().is_some(),
            };
            let tail_slice = trim_utf8_start(seen.tail.make_contiguous());
            let tail_bad = std::str::from_utf8(tail_slice).is_err();
            head_bad || tail_bad
        };
        PipeResult {
            preview: seen.text(),
            captured: seen.total,
            non_utf8,
            saved: seen.saved,
            archive_error: seen.archive_error,
            incomplete: open || seen.read_error,
            archive: self.archive.take(),
        }
    }
}

enum Outcome {
    Exited(std::process::ExitStatus),
    Aborted,
    TimedOut,
}

pub struct ShellResult {
    pub text: String,
    pub process: crate::gap::evidence::ProcessStatus,
}

#[cfg(windows)]
pub(super) async fn spawn_in_job(
    cmd: &mut tokio::process::Command,
    marker: &str,
) -> Result<tokio::process::Child> {
    cmd.creation_flags(0x00000004 | 0x08000000); // CREATE_SUSPENDED | CREATE_NO_WINDOW
    use super::win32_job::ResumeScope;
    let mut raw = cmd.spawn().context("Cannot start process")?;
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
    Ok(raw)
}

pub async fn run(
    command: &str,
    dir: &Path,
    timeout_secs: u64,
    marker: &str,
    session: &super::session::SessionStore,
    cancel_rx: &mut watch::Receiver<bool>,
    progress: Option<&(dyn Fn(String) + Send + Sync)>,
) -> Result<ShellResult> {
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

pub(super) fn session_env(cmd: &mut tokio::process::Command, path: &Path) -> Result<()> {
    let file = std::path::absolute(path)?;
    cmd.env("GAP_SESSION_FILE", &file)
        .env(
            "GAP_SESSION_DIR",
            file.parent().context("Missing session directory")?,
        )
        .env(
            "GAP_SESSION_ID",
            file.file_stem().context("Missing session ID")?,
        );
    Ok(())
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
) -> Result<ShellResult> {
    ensure!(!*cancel_rx.borrow(), "Command aborted before it started");
    ensure!(
        dir.is_dir(),
        "Working directory does not exist: {}",
        dir.display()
    );

    let (mut cmd, probe) = super::pipeline::Probe::launch(command)?;
    session_env(&mut cmd, session_path)?;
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
    if let Some(path) = search_path() {
        cmd.env("PATH", path);
    }
    #[cfg(windows)]
    let mut child = spawn_in_job(&mut cmd, marker).await?;
    #[cfg(not(windows))]
    let mut child = cmd.spawn().context("Cannot start shell")?;
    let pid = child.id();
    let started = tokio::time::Instant::now();
    let deadline = tokio::time::sleep(Duration::from_secs(timeout_secs));
    let stdout = Pipe::new(
        child.stdout.take().context("Missing stdout pipe")?,
        session_path,
    );
    let stderr = Pipe::new(
        child.stderr.take().context("Missing stderr pipe")?,
        session_path,
    );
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
            #[cfg(target_os = "linux")]
            if !marker.is_empty() {
                let marker = marker.to_owned();
                let _ = tokio::task::spawn_blocking(move || stop_orphans(&marker)).await;
            }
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
    let (out, err) = tokio::join!(
        stdout.finish(wait, cancel_rx.clone()),
        stderr.finish(wait, cancel_rx.clone())
    );
    #[cfg(windows)]
    super::win32_job::release_active(marker);
    let (mut text, out_omitted, err_omitted) = join_streams_detailed(
        &out.preview,
        out.captured,
        out.non_utf8,
        &err.preview,
        err.captured,
        err.non_utf8,
    );
    let truncated = out_omitted.is_some()
        || err_omitted.is_some()
        || out.captured > 2 * MAX_OUTPUT_CHARS
        || err.captured > 2 * MAX_OUTPUT_CHARS;
    if truncated {
        text.push_str("\n[inline output is truncated; consult recall ranges below]");
    }
    for (stream, pipe, omitted) in [("stdout", out, out_omitted), ("stderr", err, err_omitted)] {
        if pipe.non_utf8 {
            text.push_str(&format!(
                "\n[{stream} contains non-UTF-8 bytes; inline decoding may be lossy]"
            ));
        }
        if pipe.incomplete || pipe.non_utf8 || (truncated && pipe.captured > 0) {
            text.push_str(&pipe.recall(session_path, stream, omitted));
        }
    }
    let (code, signal, interruption) = match outcome {
        Outcome::Exited(status) => {
            #[cfg(unix)]
            let signal = {
                use std::os::unix::process::ExitStatusExt as _;
                status.signal()
            };
            #[cfg(not(unix))]
            let signal = None;
            if let Some(sig) = signal {
                let name = match sig {
                    2 => " (SIGINT)",
                    6 => " (SIGABRT)",
                    9 => " (SIGKILL)",
                    11 => " (SIGSEGV)",
                    15 => " (SIGTERM)",
                    _ => "",
                };
                text = format!("Error: Command killed by signal {sig}{name}\n{text}");
            } else if text.is_empty() && status.success() {
                text = "(no output)".into();
            }
            (status.code(), signal, None)
        }
        Outcome::Aborted => {
            let elapsed = started.elapsed().as_secs_f32();
            text = format!(
                "Error: Command aborted after {elapsed:.1}s; side effects may be partial.\n{text}"
            );
            (None, None, Some("cancelled"))
        }
        Outcome::TimedOut => {
            let hint = if timeout_secs < MAX_TIMEOUT_SECS {
                format!("Foreground bash accepts a longer timeout up to {MAX_TIMEOUT_SECS}s.")
            } else {
                format!(
                    "Foreground limit reached ({MAX_TIMEOUT_SECS}s). For longer runs use bg_task start."
                )
            };
            text = format!(
                "Error: Command timed out after {timeout_secs}s and was killed; side effects may be partial. Check partial results before retrying. {hint} Output so far:\n{text}"
            );
            (None, None, Some("timed_out"))
        }
    };
    let process = crate::gap::evidence::ProcessStatus::new(
        command,
        code,
        signal,
        interruption,
        probe.finish(),
        &text,
    );
    Ok(ShellResult {
        text: process.annotate(text),
        process,
    })
}

/// Resolves only on a real cancellation, not when the sender goes away.
pub async fn cancelled(cancel_rx: &mut watch::Receiver<bool>) {
    while !*cancel_rx.borrow() {
        if cancel_rx.changed().await.is_err() {
            std::future::pending::<()>().await;
        }
    }
}

fn prefix_bytes_of_n_chars(s: &str, n: usize) -> usize {
    if n == 0 {
        return 0;
    }
    s.char_indices().nth(n).map(|(i, _)| i).unwrap_or(s.len())
}

fn suffix_bytes_of_n_chars(s: &str, n: usize) -> usize {
    if n == 0 {
        return 0;
    }
    s.char_indices()
        .rev()
        .nth(n - 1)
        .map(|(i, _)| s.len() - i)
        .unwrap_or(s.len())
}

fn omitted_byte_range(
    preview: &str,
    captured: usize,
    non_utf8: bool,
    max_chars: usize,
) -> Option<(usize, usize)> {
    if non_utf8 {
        return None;
    }
    if captured > 2 * MAX_OUTPUT_CHARS {
        let (head_part, rest) = preview.split_once("\n[output omitted: ")?;
        let (_, tail_part) = rest.split_once(" total]\n")?;
        let head_budget = max_chars / 2;
        let tail_budget = max_chars - head_budget;
        let shown_head = if preview.chars().count() > max_chars {
            prefix_bytes_of_n_chars(head_part, head_budget)
        } else {
            head_part.len()
        };
        let shown_tail = if preview.chars().count() > max_chars {
            suffix_bytes_of_n_chars(tail_part, tail_budget)
        } else {
            tail_part.len()
        };
        let omitted_end = captured.saturating_sub(shown_tail);
        return (shown_head < omitted_end).then_some((shown_head, omitted_end));
    }
    let total_chars = preview.chars().count();
    if total_chars <= max_chars {
        return None;
    }
    let head_chars = max_chars / 2;
    let tail_chars = max_chars - head_chars;
    let head_bytes = prefix_bytes_of_n_chars(preview, head_chars);
    let tail_bytes = suffix_bytes_of_n_chars(preview, tail_chars);
    let omitted_end = preview.len().saturating_sub(tail_bytes);
    (head_bytes < omitted_end).then_some((head_bytes, omitted_end))
}

fn join_streams(stdout: &str, stderr: &str) -> String {
    join_streams_detailed(stdout, stdout.len(), false, stderr, stderr.len(), false).0
}

type OmittedRange = Option<(usize, usize)>;

fn join_streams_detailed(
    stdout: &str,
    out_captured: usize,
    out_non_utf8: bool,
    stderr: &str,
    err_captured: usize,
    err_non_utf8: bool,
) -> (String, OmittedRange, OmittedRange) {
    let inline_limit = MAX_OUTPUT_CHARS + SMALL_OVERFLOW_ABSORB_BYTES;
    if stderr.is_empty() {
        let omitted = omitted_byte_range(stdout, out_captured, out_non_utf8, inline_limit);
        return (truncate_middle(stdout, inline_limit), omitted, None);
    }
    const HEADER: &str = "[stderr]\n";
    if stdout.is_empty() {
        let err_budget = inline_limit.saturating_sub(HEADER.len());
        let omitted = omitted_byte_range(stderr, err_captured, err_non_utf8, err_budget);
        return (
            format!("{HEADER}{}", truncate_middle(stderr, err_budget)),
            None,
            omitted,
        );
    }
    let sep = if stdout.ends_with('\n') {
        HEADER
    } else {
        "\n[stderr]\n"
    };
    let budget = inline_limit.saturating_sub(sep.len());
    let out_chars = stdout.chars().count();
    let err_chars = stderr.chars().count();
    if out_chars + err_chars <= budget {
        let out_omitted = (out_captured > 2 * MAX_OUTPUT_CHARS)
            .then(|| omitted_byte_range(stdout, out_captured, out_non_utf8, budget))
            .flatten();
        let err_omitted = (err_captured > 2 * MAX_OUTPUT_CHARS)
            .then(|| omitted_byte_range(stderr, err_captured, err_non_utf8, budget))
            .flatten();
        return (format!("{stdout}{sep}{stderr}"), out_omitted, err_omitted);
    }
    let half = budget / 2;
    let (out_budget, err_budget) = if out_chars <= half {
        (out_chars, budget - out_chars)
    } else if err_chars <= half {
        (budget - err_chars, err_chars)
    } else {
        (half, budget - half)
    };
    let out_omitted = omitted_byte_range(stdout, out_captured, out_non_utf8, out_budget);
    let err_omitted = omitted_byte_range(stderr, err_captured, err_non_utf8, err_budget);
    let out_part = truncate_middle(stdout, out_budget);
    let err_part = truncate_middle(stderr, err_budget);
    let nl = if out_part.ends_with('\n') { "" } else { "\n" };
    (
        format!("{out_part}{nl}{HEADER}{err_part}"),
        out_omitted,
        err_omitted,
    )
}

pub fn truncate_middle(text: &str, max_chars: usize) -> String {
    let count = text.chars().count();
    if count <= max_chars {
        return text.to_owned();
    }
    let head = max_chars / 2;
    let tail = max_chars - head;
    let omitted = count - max_chars;
    let h = &text[..text.char_indices().nth(head).unwrap().0];
    let t = &text[text
        .char_indices()
        .nth(count - tail)
        .map_or(text.len(), |(i, _)| i)..];
    format!("{h}\n… [{omitted} chars omitted] …\n{t}")
}

// A sub-agent keeps the outer marker, so stopping the outer call reaches it.
pub(super) fn nested_marker(marker: &str) -> String {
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

/// Parse a Windows `PATH` string into clean Win32 directory entries.
///
/// Normalizes forward slashes to backslashes, converts stray Git Bash / MSYS2
/// drive paths (`/c/Users/foo` -> `C:\Users\foo`), and recovers cleanly if an
/// unconverted colon-separated POSIX `PATH` segment ever slips in.
#[cfg(any(windows, test))]
pub(super) fn split_windows_path_entries(value: &str) -> Vec<std::path::PathBuf> {
    let mut out = Vec::new();
    for raw in value.split(';') {
        let trimmed = raw.trim().trim_matches('"').trim();
        if trimmed.is_empty() {
            continue;
        }
        // Recover from an unconverted MSYS colon-separated PATH segment (e.g.
        // `/c/Users/foo:/ucrt64/bin:/c/usr/local`) without gluing colons into Win32 PATH.
        if trimmed.starts_with('/') && trimmed.contains(":/") {
            for part in trimmed.split(':') {
                if let Some(win) = normalize_windows_path_entry(part, true) {
                    out.push(win);
                }
            }
            continue;
        }
        if let Some(win) = normalize_windows_path_entry(trimmed, false) {
            out.push(win);
        }
    }
    out
}

#[cfg(any(windows, test))]
fn normalize_windows_path_entry(
    raw: &str,
    drop_unmapped_posix: bool,
) -> Option<std::path::PathBuf> {
    let trimmed = raw.trim().trim_matches('"').trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Some((drive, rest)) = super::tools::parse_posix_drive_path(trimmed) {
        let rest = rest.replace('/', "\\");
        let rest = rest.trim_start_matches('\\');
        return Some(if rest.is_empty() {
            std::path::PathBuf::from(format!("{drive}:\\"))
        } else {
            std::path::PathBuf::from(format!("{drive}:\\{rest}"))
        });
    }
    if drop_unmapped_posix && trimmed.starts_with('/') {
        return None;
    }
    Some(std::path::PathBuf::from(trimmed.replace('/', "\\")))
}

#[cfg(any(windows, test))]
fn windows_path_dedup_key(path: &Path) -> String {
    let mut key = path
        .to_string_lossy()
        .replace('/', "\\")
        .to_ascii_lowercase();
    while key.len() > 3 && key.ends_with('\\') {
        key.pop();
    }
    key
}

#[cfg(any(windows, test))]
pub(super) fn join_windows_path_entries(dirs: &[std::path::PathBuf]) -> Option<std::ffi::OsString> {
    let parts: Vec<String> = dirs
        .iter()
        .map(|p| p.to_string_lossy().into_owned())
        .filter(|s| !s.is_empty())
        .collect();
    (!parts.is_empty()).then(|| std::ffi::OsString::from(parts.join(";")))
}

/// Merge `extra` + `current` + `login` into a deduplicated Win32 `;`-separated `PATH`.
#[cfg(any(windows, test))]
fn merge_windows_paths(
    current: &str,
    login: Option<&str>,
    extra: &[std::path::PathBuf],
) -> Option<std::ffi::OsString> {
    let mut seen = std::collections::HashSet::new();
    let mut known = Vec::new();
    for dir in split_windows_path_entries(current) {
        if seen.insert(windows_path_dedup_key(&dir)) {
            known.push(dir);
        }
    }
    if let Some(login) = login {
        for dir in split_windows_path_entries(login) {
            if seen.insert(windows_path_dedup_key(&dir)) {
                known.push(dir);
            }
        }
    }
    let mut prefix = Vec::new();
    for dir in extra {
        let Some(norm) = normalize_windows_path_entry(&dir.to_string_lossy(), false) else {
            continue;
        };
        if seen.insert(windows_path_dedup_key(&norm)) {
            prefix.push(norm);
        }
    }
    let merged: Vec<_> = prefix.into_iter().chain(known).collect();
    join_windows_path_entries(&merged)
}

/// Executable directories owned by the gap-harness installation itself
/// (`.gap-harness/bin` and `.gap-harness/skills/<skill>/bin`), in deterministic
/// precedence order. Only existing directories are returned.
///
/// Scoped to `app_home` (`crate::agent::home_dir()`), never arbitrary workspace
/// repositories, so opening an untrusted repo cannot shadow system commands.
pub(crate) fn app_bin_dirs(app_home: &Path) -> Vec<std::path::PathBuf> {
    let mut out = Vec::new();
    let root = app_home.join(".gap-harness");
    let shared_bin = root.join("bin");
    if shared_bin.is_dir() {
        out.push(shared_bin);
    }
    let skills_dir = root.join("skills");
    if let Ok(entries) = std::fs::read_dir(&skills_dir) {
        let mut skill_dirs: Vec<std::path::PathBuf> = entries
            .flatten()
            .map(|e| e.path())
            .filter(|p| {
                p.is_dir()
                    && p.file_name()
                        .and_then(|n| n.to_str())
                        .is_some_and(|n| !n.starts_with('.'))
            })
            .collect();
        skill_dirs.sort();
        for dir in skill_dirs {
            let bin = dir.join("bin");
            if bin.is_dir() {
                out.push(bin);
            }
        }
    }
    out
}

/// PATH with portable/app bin directories and the usual per-user directories in
/// front, plus any extra directories learned from the one-shot login shell probe.
pub(super) fn search_path() -> Option<std::ffi::OsString> {
    let app_home = crate::agent::home_dir();
    let host_home = crate::agent::host_home_dir();
    if app_home.is_none() && host_home.is_none() {
        return None;
    }
    let current = std::env::var_os("PATH").unwrap_or_default();
    let mut extra: Vec<std::path::PathBuf> =
        app_home.as_deref().map(app_bin_dirs).unwrap_or_default();
    #[cfg(windows)]
    {
        if let Some(home) = host_home.as_deref() {
            extra.extend(home_bin_dirs(home));
            extra.extend(win_user_bin_dirs(home));
        }
        let login = super::shell_launch::login_path().map(|v| v.to_string_lossy());
        merge_windows_paths(&current.to_string_lossy(), login.as_deref(), &extra)
    }
    #[cfg(not(windows))]
    {
        let mut known: Vec<_> = std::env::split_paths(&current).collect();
        if let Some(login) = super::shell_launch::login_path() {
            let login_dirs: Vec<_> = std::env::split_paths(login).collect();
            for dir in login_dirs {
                if !known.contains(&dir) {
                    known.push(dir);
                }
            }
        }
        if let Some(home) = host_home.as_deref() {
            extra.extend(home_bin_dirs(home));
        }
        let prefix: Vec<_> = extra
            .into_iter()
            .filter(|dir| !known.contains(dir))
            .collect();
        std::env::join_paths(prefix.into_iter().chain(known.iter().cloned())).ok()
    }
}

#[cfg(windows)]
fn win_user_bin_dirs(home: &Path) -> Vec<std::path::PathBuf> {
    [
        home.join("AppData\\Local\\Programs\\Git\\cmd"),
        home.join("AppData\\Local\\Microsoft\\WinGet\\Links"),
        std::path::PathBuf::from("C:\\Program Files\\Git\\cmd"),
        std::path::PathBuf::from("C:\\Program Files\\Git\\usr\\bin"),
    ]
    .into_iter()
    .filter(|p| p.is_dir())
    .collect()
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
    fn network_command_budgets() {
        let fetch = r#"set -eu; work=/tmp/x; git -C "$work" fetch --depth=1 upstream"#;
        for cmd in [
            fetch,
            "git clone repo",
            "curl -fsSLo file url",
            "npm ci && git fetch",
        ] {
            assert_eq!(foreground_timeout(cmd, None), 1200, "{cmd}");
        }
        for cmd in [
            "npm install --omit=dev",
            "cd x && npm ci",
            "uv pip install x",
        ] {
            assert_eq!(foreground_timeout(cmd, Some(0)), 600, "{cmd}");
        }
        for cmd in [
            "gh api repos/x/y",
            "git status",
            "echo git fetch",
            "npm test",
        ] {
            assert_eq!(network_timeout(cmd), None);
            assert_eq!(foreground_timeout(cmd, None), 120);
        }
        assert_eq!(foreground_timeout(fetch, Some(9)), 9);
        assert_eq!(foreground_timeout(fetch, Some(u64::MAX)), MAX_TIMEOUT_SECS);
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn timeout_removes_detached_session() {
        let dir = tempfile::tempdir().unwrap();
        let session = dir.path().join("session.jsonl");
        let marker = call_marker(&session, "timeout");
        let (_tx, mut cancel) = watch::channel(false);
        let out = run_for_session(
            "setsid sleep 12 & echo started; wait",
            dir.path(),
            1,
            &marker,
            &session,
            uuid::Uuid::new_v4(),
            &mut cancel,
            None,
        )
        .await
        .unwrap();
        assert!(out.text.contains("started"));
        assert!(marked_processes(&marker).is_empty());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn shell_receives_session_env() {
        let dir = tempfile::tempdir().unwrap();
        let session = dir.path().join("project space/session-1.jsonl");
        let (_tx, mut cancel) = watch::channel(false);
        let out = run_for_session(
            r#"printf '%s\n' "$GAP_SESSION_FILE" "$GAP_SESSION_DIR" "$GAP_SESSION_ID""#,
            dir.path(),
            10,
            &call_marker(&session, "test"),
            &session,
            uuid::Uuid::new_v4(),
            &mut cancel,
            None,
        )
        .await
        .unwrap();
        assert_eq!(
            out.text.trim(),
            format!(
                "{}\n{}\nsession-1",
                session.display(),
                session.parent().unwrap().display()
            )
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn nonzero_exit_keeps_both_streams_recallable() {
        let dir = tempfile::tempdir().unwrap();
        let session = dir.path().join("session.jsonl");
        let (_tx, mut cancel) = watch::channel(false);
        let out = run_for_session(
            "printf '%040000d' 0; printf 'stderr sentinel' >&2; exit 7",
            dir.path(),
            10,
            &call_marker(&session, "test"),
            &session,
            uuid::Uuid::new_v4(),
            &mut cancel,
            None,
        )
        .await
        .unwrap();
        let out = out.text;
        assert!(out.starts_with("Command exited with code 7"));
        assert!(out.contains("inline output is truncated"));
        let refs: Vec<_> = out
            .match_indices(output::PREFIX)
            .map(|(i, _)| out[i..].split('"').next().unwrap())
            .collect();
        assert_eq!(refs.len(), 2);
        assert!(
            output::read_page(&session, refs[0], 39_999)
                .unwrap()
                .ends_with("\n0")
        );
        assert!(
            output::read_page(&session, refs[1], 0)
                .unwrap()
                .ends_with("\nstderr sentinel")
        );
    }

    #[test]
    fn nested_calls_give_up_before_the_outer_one() {
        let grace = [None, Some(""), Some("a"), Some("a,b"), Some("a,b,c,d,e,f")]
            .map(|m| stop_grace(m).as_millis());
        assert_eq!(grace, [1000, 1000, 500, 250, 62]);
    }

    #[tokio::test]
    async fn edit_recall_reports_archive_limit_at_a_utf8_boundary() {
        let dir = tempfile::tempdir().unwrap();
        let session = dir.path().join("session.jsonl");
        let limit = output::LIMIT as usize;
        let mut text = format!("{}界!", "x".repeat(limit - 1));
        let total = text.len();
        assert!(bound_edit_output(&session, &mut text).await);
        let saved = limit - 1;
        let expected_head = EDIT_PREVIEW_BYTES - EDIT_PREVIEW_TAIL_BYTES;
        assert!(text.contains(&format!("omitted bytes {expected_head}..")));
        assert!(text.contains(&format!("/{total}")));
        assert!(text.contains(&format!("archived 0..{saved}")));
        assert!(text.contains(&format!("4 bytes after offset {saved} not archived")));
        assert!(text.contains(&format!("\"offset\":{expected_head}")));
        let reference = text[text.find(output::EDIT_PREFIX).unwrap()..]
            .split('"')
            .next()
            .unwrap();
        let page = output::read_page(&session, reference, (saved - 1) as u64).unwrap();
        assert!(page.ends_with("; encoding=utf-8]\nx"));
        assert!(output::read_page(&session, reference, limit as u64).is_err());
    }

    #[tokio::test]
    async fn bound_bash_output_absorbs_small_overflow_and_uses_bash_prefix() {
        let dir = tempfile::tempdir().unwrap();
        let session = dir.path().join("session.jsonl");
        let mut small = "x".repeat(BASH_INLINE_ABSORB_LIMIT);
        let original = small.clone();
        assert!(!bound_bash_output(&session, BASH_INLINE_MAX_BYTES, 8000, &mut small).await);
        assert_eq!(small, original);
        assert!(std::fs::read_dir(dir.path()).unwrap().next().is_none());

        let mut big = "a".repeat(25_000);
        assert!(bound_bash_output(&session, BASH_INLINE_MAX_BYTES, 8000, &mut big).await);
        assert!(big.contains("omitted bytes 8000..17000/25000"), "{big}");
        assert!(big.contains("\"offset\":8000"), "{big}");
        assert!(big.contains(output::PREFIX), "{big}");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn foreground_shell_absorbs_small_overflow_and_points_to_omitted_offset() {
        let dir = tempfile::tempdir().unwrap();
        let session = dir.path().join("session.jsonl");
        let (_tx, mut cancel) = watch::channel(false);
        let small = run_for_session(
            "printf '%018000d' 0",
            dir.path(),
            10,
            &call_marker(&session, "small"),
            &session,
            uuid::Uuid::new_v4(),
            &mut cancel,
            None,
        )
        .await
        .unwrap();
        assert!(!small.text.contains("inline output is truncated"));
        assert!(!small.text.contains(RECALL_MARKER));

        let big = run_for_session(
            "printf '%040000d' 0",
            dir.path(),
            10,
            &call_marker(&session, "big"),
            &session,
            uuid::Uuid::new_v4(),
            &mut cancel,
            None,
        )
        .await
        .unwrap();
        assert!(big.text.contains("inline output is truncated"));
        assert!(
            big.text.contains("omitted bytes 10048..29952/40000"),
            "{}",
            big.text
        );
        assert!(big.text.contains("\"offset\":10048"), "{}", big.text);
    }

    #[tokio::test]
    async fn edit_output_stays_bounded_when_archive_is_unavailable() {
        let dir = tempfile::tempdir().unwrap();
        let session = dir.path().join("missing").join("session.jsonl");
        let mut text = "界".repeat(5000);
        assert!(!bound_edit_output(&session, &mut text).await);
        assert!(text.len() < 9000);
        assert!(text.contains("inline edit output truncated"));
        assert!(text.contains("archive unavailable; omitted bytes cannot be recalled"));
        assert!(!text.contains(output::EDIT_PREFIX));
    }

    #[tokio::test]
    async fn short_edit_output_is_left_alone() {
        let dir = tempfile::tempdir().unwrap();
        let session = dir.path().join("session.jsonl");
        let original = "x".repeat(EDIT_PREVIEW_BYTES);
        let mut text = original.clone();
        assert!(!bound_edit_output(&session, &mut text).await);
        assert_eq!(text, original);
        assert!(std::fs::read_dir(dir.path()).unwrap().next().is_none());
    }

    #[test]
    fn middle_truncation_preserves_unicode_and_zero_budget() {
        assert_eq!(
            truncate_middle("甲乙丙丁", 3),
            "甲\n… [1 chars omitted] …\n丙丁"
        );
        assert_eq!(truncate_middle("甲", 0), "\n… [1 chars omitted] …\n");
        assert_eq!(truncate_middle("", 0), "");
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
    fn app_bin_dirs_prioritizes_shared_bin_then_sorted_skill_bins() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join(".gap-harness");
        std::fs::create_dir_all(root.join("bin")).unwrap();
        std::fs::create_dir_all(root.join("skills/z-skill/bin")).unwrap();
        std::fs::create_dir_all(root.join("skills/a-skill/bin")).unwrap();
        std::fs::create_dir_all(root.join("skills/no-bin")).unwrap();
        std::fs::create_dir_all(root.join("skills/.hidden/bin")).unwrap();
        assert_eq!(
            app_bin_dirs(dir.path()),
            vec![
                root.join("bin"),
                root.join("skills/a-skill/bin"),
                root.join("skills/z-skill/bin"),
            ]
        );
    }

    #[test]
    fn windows_path_merge_normalizes_slashes_deduplicates_and_rejects_colon_blobs() {
        let current = r"C:\WINDOWS\system32;C:\Windows\system32\;C:\usr\local;/c/Users/Admin\bin";
        let login = "/c/Users/Admin/bin:/ucrt64/bin:/c/usr/local:/d/extra/bin";
        let extra = vec![
            std::path::PathBuf::from(r"C:\Users\Admin\.local/bin"),
            std::path::PathBuf::from(r"C:\Users\Admin\.cargo/bin"),
            std::path::PathBuf::from(r"C:\USR\LOCAL\"),
        ];
        let merged = merge_windows_paths(current, Some(login), &extra)
            .unwrap()
            .into_string()
            .unwrap();
        let parts: Vec<&str> = merged.split(';').collect();
        assert_eq!(
            parts,
            vec![
                r"C:\Users\Admin\.local\bin",
                r"C:\Users\Admin\.cargo\bin",
                r"C:\WINDOWS\system32",
                r"C:\usr\local",
                r"C:\Users\Admin\bin",
                r"D:\extra\bin",
            ]
        );
        // No segment may contain a colon outside the drive prefix (index 1).
        for part in &parts {
            assert!(
                !part[part.len().min(2)..].contains(':'),
                "stray colon in Windows PATH entry: {part}"
            );
            assert!(
                !part.contains('/'),
                "forward slash left in Windows PATH entry: {part}"
            );
        }
    }

    #[test]
    fn join_streams_preserves_stdout_tail_separator_and_stderr_tail() {
        let stdout = format!(
            "{}test result: FAILED. 10 passed; 2 failed\n",
            "o".repeat(20_000)
        );
        let stderr = format!("{}stderr-tail-clue\n", "e".repeat(20_000));
        let joined = join_streams(&stdout, &stderr);
        assert!(joined.chars().count() <= MAX_OUTPUT_CHARS + SMALL_OVERFLOW_ABSORB_BYTES + 128);
        assert!(
            joined.contains("10 passed; 2 failed"),
            "missing stdout tail"
        );
        assert!(joined.contains("[stderr]\n"), "missing stderr separator");
        assert!(joined.contains("stderr-tail-clue"), "missing stderr tail");
    }
}
