//! Windows-only process-tree control via Win32 Job Objects.
//!
//! A job with `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE` owns ordinary descendants of a
//! shell command, so cancelling or timing out cannot leave a live process behind
//! even when the direct child dies first. The job is named per call so a worker
//! can re-open it after the spawning process exits.
#![cfg(windows)]

use anyhow::{Result, ensure};
use std::collections::HashMap;
use std::ffi::{OsStr, OsString};
use std::os::windows::ffi::OsStrExt;
use std::os::windows::io::{FromRawHandle, OwnedHandle};
use std::ptr;
use std::sync::{LazyLock, Mutex};
use windows_sys::Win32::Foundation::{CloseHandle, GetLastError, HANDLE, INVALID_HANDLE_VALUE};
use windows_sys::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_BREAKAWAY_OK,
    JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE, JOBOBJECT_BASIC_ACCOUNTING_INFORMATION,
    JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectBasicAccountingInformation,
    JobObjectExtendedLimitInformation, OpenJobObjectW, QueryInformationJobObject,
    SetInformationJobObject, TerminateJobObject,
};
use windows_sys::Win32::System::SystemServices::{
    JOB_OBJECT_ASSIGN_PROCESS, JOB_OBJECT_QUERY, JOB_OBJECT_TERMINATE,
};
use windows_sys::Win32::System::Threading::{
    CREATE_BREAKAWAY_FROM_JOB, CREATE_NEW_PROCESS_GROUP, CreateProcessW, PROCESS_INFORMATION,
    ResumeThread, STARTUPINFOW,
};

const JOB_ACCESS: u32 = JOB_OBJECT_ASSIGN_PROCESS | JOB_OBJECT_QUERY | JOB_OBJECT_TERMINATE;
const CREATE_SUSPENDED: u32 = 0x00000004;
const CREATE_UNICODE_ENVIRONMENT_FLAG: u32 = 0x00000400;
const CREATE_NO_WINDOW: u32 = 0x08000000;

fn to_wide(s: &OsStr) -> Vec<u16> {
    s.encode_wide().chain(std::iter::once(0)).collect()
}

/// Raw Win32 handle wrapper.
pub struct JobHandle(HANDLE);
// SAFETY: Win32 handles are thread-safe for the operations used here.
unsafe impl Send for JobHandle {}
unsafe impl Sync for JobHandle {}

impl JobHandle {
    fn is_valid(&self) -> bool {
        !self.0.is_null() && self.0 != INVALID_HANDLE_VALUE
    }
}

impl Drop for JobHandle {
    fn drop(&mut self) {
        if self.is_valid() {
            unsafe { CloseHandle(self.0) };
        }
    }
}

/// Keep each live command's job alive by its unique marker so concurrent calls
/// (e.g. parallel tests or sessions) never close each other's job handles.
static ACTIVE_JOBS: LazyLock<Mutex<HashMap<String, JobHandle>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

fn job_name(marker: &str) -> Vec<u16> {
    to_wide(OsStr::new(&format!("Local\\gap-harness-{}", marker)))
}

/// Reuse an existing named job or create one for this process.
fn create_job(marker: &str, kill_on_close: bool) -> Result<JobHandle> {
    // An existing job may have been opened without permission to set limits.
    let existing = open_job(marker);
    let is_new = existing.is_none();
    let job = existing.unwrap_or_else(|| {
        // SAFETY: job_name returns a NUL-terminated wide string.
        JobHandle(unsafe { CreateJobObjectW(ptr::null(), job_name(marker).as_ptr()) })
    });
    ensure!(job.is_valid(), "CreateJobObjectW failed: {}", unsafe {
        GetLastError()
    });
    if is_new {
        set_limits(&job, kill_on_close, false)?;
    }
    Ok(job)
}

fn set_limits(job: &JobHandle, kill_on_close: bool, allow_worker: bool) -> Result<()> {
    let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = unsafe { std::mem::zeroed() };
    let mut flags = 0u32;
    if kill_on_close {
        flags |= JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
    }
    if allow_worker {
        flags |= JOB_OBJECT_LIMIT_BREAKAWAY_OK;
    }
    info.BasicLimitInformation.LimitFlags = flags;
    // SAFETY: valid job handle and correctly laid out extended limit struct.
    let ok = unsafe {
        SetInformationJobObject(
            job.0,
            JobObjectExtendedLimitInformation,
            &info as *const _ as *const _,
            std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
        )
    };
    ensure!(ok != 0, "SetInformationJobObject failed: {}", unsafe {
        GetLastError()
    });
    Ok(())
}

// Git Bash itself requests breakaway for ordinary commands. Never leave this
// enabled for a job's lifetime. Serialize sibling launches, open only our own
// enclosing jobs and reset the limits immediately after CreateProcessW.
struct WorkerLaunch {
    jobs: Vec<(JobHandle, bool)>,
    mutex: JobHandle,
}

impl WorkerLaunch {
    fn begin() -> Result<Option<Self>> {
        use windows_sys::Win32::{
            Foundation::{WAIT_ABANDONED, WAIT_OBJECT_0},
            System::{
                JobObjects::IsProcessInJob,
                SystemServices::JOB_OBJECT_SET_ATTRIBUTES,
                Threading::{CreateMutexW, GetCurrentProcess, WaitForSingleObject},
            },
        };
        let outer = std::env::var("GAP_WORKER_JOB").unwrap_or_default();
        let calls = std::env::var(super::shell::CALL_ENV).unwrap_or_default();
        let mut names = std::iter::once((outer.as_str(), true))
            .chain(calls.split(',').map(|s| (s, false)))
            .filter(|(s, _)| !s.is_empty())
            .peekable();
        let Some((first, _)) = names.peek().copied() else {
            return Ok(None);
        };
        let name = job_name(&format!("launch-{first}"));
        // SAFETY: NUL-terminated name, default security and no initial owner.
        let mutex = JobHandle(unsafe { CreateMutexW(ptr::null(), 0, name.as_ptr()) });
        ensure!(
            mutex.is_valid()
                && matches!(
                    unsafe { WaitForSingleObject(mutex.0, 5000) },
                    WAIT_ABANDONED | WAIT_OBJECT_0
                ),
            "Cannot serialize nested worker launch"
        );
        let mut launch = Self {
            jobs: vec![],
            mutex,
        };
        for (marker, kill_on_close) in names {
            let job = JobHandle(unsafe {
                OpenJobObjectW(
                    JOB_OBJECT_QUERY | JOB_OBJECT_SET_ATTRIBUTES,
                    0,
                    job_name(marker).as_ptr(),
                )
            });
            let mut member = 0;
            ensure!(
                job.is_valid()
                    && unsafe { IsProcessInJob(GetCurrentProcess(), job.0, &mut member) } != 0
                    && member != 0,
                "Cannot verify enclosing shell job"
            );
            set_limits(&job, kill_on_close, true)?;
            launch.jobs.push((job, kill_on_close));
        }
        Ok(Some(launch))
    }
}

impl Drop for WorkerLaunch {
    fn drop(&mut self) {
        for (job, kill_on_close) in self.jobs.iter().rev() {
            if let Err(err) = set_limits(job, *kill_on_close, false) {
                crate::headless::note(&format!("Cannot restore shell job limits: {err}"));
            }
        }
        // SAFETY: synchronous launch on the thread that acquired this mutex.
        unsafe { windows_sys::Win32::System::Threading::ReleaseMutex(self.mutex.0) };
    }
}

/// Attach the suspended child and keep its job alive in the calling process.
pub fn attach_child_pid(pid: u32, marker: &str, kill_on_close: bool) -> Result<()> {
    use windows_sys::Win32::System::Threading::{
        OpenProcess, PROCESS_SET_QUOTA, PROCESS_TERMINATE,
    };
    // SAFETY: open our own suspended child with the rights needed to assign it
    // to a job object.
    let process = unsafe { OpenProcess(PROCESS_SET_QUOTA | PROCESS_TERMINATE, 0, pid) };
    ensure!(
        !process.is_null(),
        "OpenProcess({pid}) failed: {}",
        unsafe { GetLastError() }
    );
    struct OwnedProcess(HANDLE);
    impl Drop for OwnedProcess {
        fn drop(&mut self) {
            unsafe { CloseHandle(self.0) };
        }
    }
    let process = OwnedProcess(process);
    let job = create_job(marker, kill_on_close)?;
    // SAFETY: valid job handle and process handle from our own child.
    let ok = unsafe { AssignProcessToJobObject(job.0, process.0) };
    ensure!(ok != 0, "AssignProcessToJobObject failed: {}", unsafe {
        GetLastError()
    });
    ACTIVE_JOBS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(marker.to_owned(), job);
    Ok(())
}

/// Open a named job belonging to a foreground tool call.
fn open_job(marker: &str) -> Option<JobHandle> {
    let raw = unsafe { OpenJobObjectW(JOB_ACCESS, 0, job_name(marker).as_ptr()) };
    let job = JobHandle(raw);
    job.is_valid().then_some(job)
}

/// Returns the number of active processes in a job via fixed-size accounting info
/// (never fails with ERROR_MORE_DATA when a job holds multiple processes).
fn active_process_count(job: &JobHandle) -> usize {
    let mut info: JOBOBJECT_BASIC_ACCOUNTING_INFORMATION = unsafe { std::mem::zeroed() };
    // SAFETY: valid job handle and fixed-size accounting struct.
    let ok = unsafe {
        QueryInformationJobObject(
            job.0,
            JobObjectBasicAccountingInformation,
            &mut info as *mut _ as *mut _,
            std::mem::size_of::<JOBOBJECT_BASIC_ACCOUNTING_INFORMATION>() as u32,
            ptr::null_mut(),
        )
    };
    if ok != 0 {
        info.ActiveProcesses as usize
    } else {
        0
    }
}

/// Returns true if the job still has live processes.
pub fn job_alive(marker: &str) -> bool {
    let Some(job) = open_job(marker) else {
        return false;
    };
    active_process_count(&job) > 0
}

/// Terminate every process in the named job.
pub fn terminate_named_job(marker: &str) {
    if let Some(job) = open_job(marker) {
        unsafe { TerminateJobObject(job.0, 1) };
    }
}

/// Terminate all processes in the job. `graceful` is ignored: Windows has no
/// portable SIGTERM for an arbitrary process tree; a direct job termination is
/// deterministic and cannot leave descendants alive.
pub fn terminate_job(marker: &str, graceful: bool) -> usize {
    let _ = graceful;
    let Some(job) = open_job(marker) else {
        return 0;
    };
    let count = active_process_count(&job);
    // SAFETY: valid job handle; exit code 1 distinguishes termination.
    unsafe { TerminateJobObject(job.0, 1) };
    count
}

/// Stop any processes left by an interrupted call that carry `marker`.
pub fn stop_orphans(marker: &str) -> usize {
    terminate_job(marker, false)
}

/// Clear one foreground job reference after a normal return.
pub fn release_active(marker: &str) {
    ACTIVE_JOBS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(marker);
}

/// Clear all job references owned by a worker process before exit.
pub fn release_all_active() {
    ACTIVE_JOBS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clear();
}

/// Quote one argument for the Windows command-line parser.
fn quote_arg(arg: &str) -> String {
    let mut out = String::with_capacity(arg.len() + 2);
    let mut backslashes = 0usize;
    let needs_quotes = arg.is_empty() || arg.contains([' ', '\t', '"']);
    for c in arg.chars() {
        match c {
            '\\' => backslashes += 1,
            '"' => {
                out.push_str(&"\\".repeat(backslashes * 2 + 1));
                out.push('"');
                backslashes = 0;
            }
            other => {
                out.push_str(&"\\".repeat(backslashes));
                out.push(other);
                backslashes = 0;
            }
        }
    }
    if needs_quotes {
        out.push_str(&"\\".repeat(backslashes * 2));
        format!("\"{out}\"")
    } else {
        out.push_str(&"\\".repeat(backslashes));
        out
    }
}

/// Launch a detached background worker. The worker is *not* placed in a job
/// here: a job's kill-on-close flag is tied to the lifetime of its handle, and
/// the launcher exits right after returning, which would take the worker with
/// it. The worker creates its own named job when it starts the shell, and the
/// `execution` file lock plus the job name let `cancel` reach it.
pub fn spawn_worker(cmd: &mut std::process::Command) -> Result<u32> {
    // `CreateProcessW` takes one command line string and re-parses it. The
    // program name must always be quoted: an unquoted path that contains a
    // space would otherwise split into several arguments.
    let exe = cmd.get_program().to_string_lossy().into_owned();
    let mut line = format!("\"{}\"", exe.replace('"', "\\\""));
    for arg in cmd.get_args() {
        line.push(' ');
        line.push_str(&quote_arg(&arg.to_string_lossy()));
    }
    // NUL-terminated UTF-16, as CreateProcessW requires a mutable buffer.
    let mut command_line: Vec<u16> = line.encode_utf16().chain(std::iter::once(0)).collect();
    // Build a UTF-16 environment block from the command's env settings.
    let mut vars: Vec<(OsString, OsString)> = std::env::vars_os().collect();
    for (k, v) in cmd.get_envs() {
        let key_lower = k.to_string_lossy().to_lowercase();
        vars.retain(|(key, _)| key.to_string_lossy().to_lowercase() != key_lower);
        if let Some(v) = v {
            vars.push((k.to_os_string(), v.to_os_string()));
        }
    }
    vars.sort_by(|(a, _), (b, _)| {
        a.to_string_lossy()
            .to_lowercase()
            .cmp(&b.to_string_lossy().to_lowercase())
    });
    let env_block = environment_block(&vars);
    let cwd = cmd.get_current_dir().map(|d| to_wide(d.as_os_str()));
    let mut startup: STARTUPINFOW = unsafe { std::mem::zeroed() };
    startup.cb = std::mem::size_of::<STARTUPINFOW>() as u32;
    let mut pi: PROCESS_INFORMATION = unsafe { std::mem::zeroed() };
    let mut flags = CREATE_UNICODE_ENVIRONMENT_FLAG | CREATE_NEW_PROCESS_GROUP | CREATE_NO_WINDOW;
    let launch = WorkerLaunch::begin()?;
    if launch.is_some() {
        flags |= CREATE_BREAKAWAY_FROM_JOB;
    }
    // SAFETY: CreateProcessW with valid mutable command line, startup info, and
    // process info. The worker starts running immediately and is not bound to
    // the launcher's lifetime.
    let ok = unsafe {
        CreateProcessW(
            ptr::null(),
            command_line.as_mut_ptr(),
            ptr::null(),
            ptr::null(),
            0,
            flags,
            env_block.as_ptr() as *const _,
            cwd.as_ref().map_or(ptr::null(), |c| c.as_ptr()),
            &startup,
            &mut pi,
        )
    };
    let error = unsafe { GetLastError() };
    drop(launch);
    ensure!(ok != 0, "CreateProcessW failed: {error}");
    // SAFETY: handles returned by CreateProcessW.
    let process = unsafe { OwnedHandle::from_raw_handle(pi.hProcess as _) };
    let thread = unsafe { OwnedHandle::from_raw_handle(pi.hThread as _) };
    drop(thread);
    drop(process);
    Ok(pi.dwProcessId)
}

/// Assign the suspended shell to the worker's job before resuming it.
pub fn spawn_in_job(
    cmd: &mut tokio::process::Command,
    marker: &str,
) -> Result<tokio::process::Child> {
    cmd.env("GAP_WORKER_JOB", marker);
    cmd.creation_flags(CREATE_SUSPENDED | CREATE_NEW_PROCESS_GROUP | CREATE_NO_WINDOW);
    let mut child = cmd.spawn()?;
    let pid = child
        .id()
        .ok_or_else(|| anyhow::anyhow!("Missing child pid"))?;
    if let Err(e) = attach_child_pid(pid, marker, true) {
        let _ = child.start_kill();
        let _ = child.try_wait();
        return Err(e);
    }
    if let Err(e) = resume_threads(pid, ResumeScope::All) {
        let _ = child.start_kill();
        terminate_job(marker, false);
        release_active(marker);
        let _ = child.try_wait();
        return Err(e);
    }
    Ok(child)
}

pub(super) enum ResumeScope {
    First,
    All,
}

/// Foreground shells stop at the first match. Workers resume all matching threads.
pub(super) fn resume_threads(pid: u32, scope: ResumeScope) -> Result<()> {
    use windows_sys::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, TH32CS_SNAPTHREAD, THREADENTRY32, Thread32First, Thread32Next,
    };
    // SAFETY: snapshot of the system thread list.
    let snap = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0) };
    if snap.is_null() || snap == INVALID_HANDLE_VALUE {
        anyhow::bail!("CreateToolhelp32Snapshot failed: {}", unsafe {
            GetLastError()
        });
    }
    let mut entry: THREADENTRY32 = unsafe { std::mem::zeroed() };
    entry.dwSize = std::mem::size_of::<THREADENTRY32>() as u32;
    let mut ok = unsafe { Thread32First(snap, &mut entry) };
    let mut resumed = false;
    let mut open_err: Option<u32> = None;
    while ok != 0 {
        if entry.th32OwnerProcessID == pid {
            use windows_sys::Win32::System::Threading::{OpenThread, THREAD_SUSPEND_RESUME};
            let thread = unsafe { OpenThread(THREAD_SUSPEND_RESUME, 0, entry.th32ThreadID) };
            if !thread.is_null() {
                let prev = unsafe { ResumeThread(thread) };
                let err = if prev == u32::MAX {
                    Some(unsafe { GetLastError() })
                } else {
                    None
                };
                unsafe { CloseHandle(thread) };
                if let Some(code) = err {
                    unsafe { CloseHandle(snap) };
                    anyhow::bail!(
                        "ResumeThread failed for process {pid} thread {}: {code}",
                        entry.th32ThreadID
                    );
                }
                resumed = true;
            } else if open_err.is_none() {
                open_err = Some(unsafe { GetLastError() });
            }
            if matches!(scope, ResumeScope::First) && resumed {
                break;
            }
        }
        ok = unsafe { Thread32Next(snap, &mut entry) };
    }
    unsafe { CloseHandle(snap) };
    if !resumed {
        if let Some(code) = open_err {
            anyhow::bail!("OpenThread failed for process {pid}: {code}");
        }
        anyhow::bail!("No thread found to resume for process {pid}");
    }
    Ok(())
}

/// Convert a Windows `PATH` (semicolon-separated) into normalized directories.
pub fn split_path_var(value: &str) -> Vec<std::path::PathBuf> {
    super::shell::split_windows_path_entries(value)
}

/// Construct a UTF-16 environment block for CreateProcessW.
pub fn environment_block(vars: &[(OsString, OsString)]) -> Vec<u16> {
    let mut block = Vec::new();
    for (k, v) in vars {
        block.extend(k.encode_wide());
        block.push('=' as u16);
        block.extend(v.encode_wide());
        block.push(0);
    }
    block.push(0);
    block
}

/// Strip the `\\?\` verbatim prefix Windows adds in `canonicalize()` /
/// `current_dir()` so paths shown to the model and stored in sessions are
/// ordinary Win32 paths.
#[cfg(windows)]
pub fn strip_verbatim_prefix(path: std::path::PathBuf) -> std::path::PathBuf {
    let text = path.to_string_lossy();
    if let Some(rest) = text.strip_prefix("\\\\?\\UNC\\") {
        // A verbatim UNC path without its prefix is written with backslashes
        // only; dropping the prefix entirely would lose the share.
        std::path::PathBuf::from(format!("\\\\{rest}"))
    } else if let Some(rest) = text.strip_prefix("\\\\?\\") {
        std::path::PathBuf::from(rest)
    } else {
        path
    }
}

pub(super) fn activity(
    marker: &str,
) -> Option<(
    windows_sys::Win32::System::JobObjects::JOBOBJECT_BASIC_AND_IO_ACCOUNTING_INFORMATION,
    Option<usize>,
)> {
    use windows_sys::Win32::System::JobObjects::{
        JOBOBJECT_BASIC_AND_IO_ACCOUNTING_INFORMATION, JobObjectBasicAndIoAccountingInformation,
    };
    let job = open_job(marker)?;
    let mut info = JOBOBJECT_BASIC_AND_IO_ACCOUNTING_INFORMATION::default();
    let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
    // SAFETY: both outputs are fixed-size structures matching their query classes.
    unsafe {
        if QueryInformationJobObject(
            job.0,
            JobObjectBasicAndIoAccountingInformation,
            ptr::from_mut(&mut info).cast(),
            std::mem::size_of_val(&info) as u32,
            ptr::null_mut(),
        ) == 0
        {
            return None;
        }
        let ok = QueryInformationJobObject(
            job.0,
            JobObjectExtendedLimitInformation,
            ptr::from_mut(&mut limits).cast(),
            std::mem::size_of_val(&limits) as u32,
            ptr::null_mut(),
        );
        Some((info, (ok != 0).then_some(limits.PeakJobMemoryUsed)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quote_arg_wraps_spaces_and_quotes() {
        assert_eq!(quote_arg("echo"), "echo");
        assert_eq!(quote_arg("echo hi"), "\"echo hi\"");
        assert_eq!(quote_arg("a\"b"), "\"a\\\"b\"");
        assert_eq!(quote_arg(""), "\"\"");
    }

    #[test]
    fn quote_arg_preserves_trailing_backslashes_without_quotes() {
        assert_eq!(quote_arg(r"C:\work\"), r"C:\work\");
        assert_eq!(quote_arg(r"C:\work\\"), r"C:\work\\");
        assert_eq!(quote_arg(r"C:\my work\"), "\"C:\\my work\\\\\"");
        assert_eq!(quote_arg("a\\\"b\\"), "\"a\\\\\\\"b\\\\\"");
    }

    #[test]
    fn split_path_var_normalizes_entries() {
        let parts = split_path_var(r"C:\a;C:\b/c;/d/tools");
        assert_eq!(
            parts,
            vec![
                std::path::PathBuf::from(r"C:\a"),
                std::path::PathBuf::from(r"C:\b\c"),
                std::path::PathBuf::from(r"D:\tools"),
            ]
        );
    }

    #[test]
    fn strip_verbatim_prefix_removes_only_the_prefix() {
        let p = std::path::PathBuf::from(r"\\?\C:\work\repo");
        assert_eq!(
            strip_verbatim_prefix(p),
            std::path::PathBuf::from(r"C:\work\repo")
        );
        let plain = std::path::PathBuf::from(r"C:\work\repo");
        assert_eq!(strip_verbatim_prefix(plain.clone()), plain);
        let unc = std::path::PathBuf::from(r"\\?\UNC\server\share\repo");
        assert_eq!(
            strip_verbatim_prefix(unc),
            std::path::PathBuf::from(r"\\server\share\repo")
        );
    }
}
