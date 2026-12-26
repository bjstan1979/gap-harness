mod cancel_chain;
pub mod channels;
pub mod constraints;
pub mod context;
pub mod context_broker;
pub mod edit;
pub mod execution_graph;
pub mod fs_tools;
pub mod image;
pub mod jobs;
pub mod lsp_verify;
pub mod plan;
pub mod runner;
pub mod schedule;
pub mod session;
pub mod shadow_verify;
pub mod shell;
pub mod shell_launch;
pub mod storage;
pub mod subagent;
pub mod telemetry;
pub mod tools;
pub mod undo;
#[cfg(windows)]
pub mod win32_job;

/// The user's home directory for this application's data (`~/.gap-harness`).
/// On Windows `dirs::home_dir()` asks the shell for the profile folder; the
/// `HOME` variable wins when it is set, so a caller (a test, a portable setup)
/// can point the harness at another data directory than the login profile.
pub fn home_dir() -> Option<std::path::PathBuf> {
    for key in ["GAP_HOME", "HOME"] {
        if let Some(home) = std::env::var_os(key)
            && !home.is_empty()
        {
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
