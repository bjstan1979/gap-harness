mod cancel_chain;
pub mod channels;
pub mod constraints;
pub mod context;
pub mod context_broker;
pub mod edit;
pub(crate) mod edit_retry;
pub mod execution_graph;
mod exploration;
pub mod fs_tools;
pub mod image;
pub mod jobs;
pub mod mcp_hub;
mod pipeline;
pub mod plan;
pub(crate) mod plugins;
pub mod runner;
pub mod sandbox;
pub mod schedule;
pub mod script_tools;
pub(crate) mod secrets;
pub mod session;
pub mod shell;
pub mod shell_launch;
pub mod skill_tools;
pub mod storage;
pub mod subagent;
pub mod telemetry;
pub mod tool;
pub mod tool_face;
pub mod tools;
pub mod undo;
pub mod web_tools;
#[cfg(windows)]
pub mod win32_job;

/// Application data root. Windows initializes this before parsing arguments.
pub fn home_dir() -> Option<std::path::PathBuf> {
    #[cfg(windows)]
    if let Some(root) = crate::windows_portable::ROOT.get() {
        return Some(root.clone());
    }
    host_home_dir()
}

/// Keep shell discovery and tilde expansion independent of the executable.
pub fn host_home_dir() -> Option<std::path::PathBuf> {
    for key in ["GAP_HOME", "HOME"] {
        if let Some(home) = std::env::var_os(key)
            && !home.is_empty()
        {
            #[cfg(windows)]
            if let Some(win) = tools::try_posix_to_windows_path(&home.to_string_lossy()) {
                return Some(win);
            }
            return Some(std::path::PathBuf::from(home));
        }
    }
    dirs::home_dir()
}

fn canonical_cwd(path: &std::path::Path) -> anyhow::Result<std::path::PathBuf> {
    let cwd = path.canonicalize()?;
    #[cfg(windows)]
    let cwd = win32_job::strip_verbatim_prefix(cwd);
    Ok(cwd)
}

/// Executable path suitable for re-execing this process (`--job-worker`, `--supervise`).
///
/// On Linux, `std::env::current_exe()` calls `readlink("/proc/self/exe")`, which
/// appends ` (deleted)` once the binary on disk is replaced (for example by
/// `cargo build`) or removed, causing `Command::new` to fail with `ENOENT`.
/// Passing `/proc/self/exe` directly executes the live in-memory inode without
/// depending on the filesystem path.
pub fn self_exe_for_spawn() -> anyhow::Result<std::path::PathBuf> {
    #[cfg(target_os = "linux")]
    {
        let proc_exe = std::path::PathBuf::from("/proc/self/exe");
        if proc_exe.exists() {
            return Ok(proc_exe);
        }
    }
    Ok(std::env::current_exe()?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn self_exe_for_spawn_is_executable() {
        let exe = self_exe_for_spawn().expect("resolve self exe");
        #[cfg(target_os = "linux")]
        assert_eq!(exe, std::path::Path::new("/proc/self/exe"));
        let status = std::process::Command::new(&exe)
            .arg("--list")
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .expect("spawn self exe");
        assert!(status.success());
    }
}
