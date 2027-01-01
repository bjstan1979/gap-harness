//! Shell launch strategy shared by foreground shell and background jobs.
//!
//! On Unix (and Git Bash on Windows), the user's login environment (`PATH`,
//! toolchains, etc.) is probed once at startup and cached, while every command
//! runs via fast non-login `bash -c` to avoid per-call `.bash_profile` overhead.
//! Set `GAP_LOGIN_SHELL=1` to force `bash -lc` on every command.
//! When Git Bash is unavailable on Windows, fall back to PowerShell 5.1 with a
//! UTF-8 console setup. Set `GAP_WINDOWS_SHELL=git-bash|powershell|cmd` to pin.

use std::collections::HashMap;
use std::ffi::OsString;
use std::sync::OnceLock;

static LOGIN_ENV: OnceLock<HashMap<OsString, OsString>> = OnceLock::new();

fn use_login_shell_every_call() -> bool {
    crate::config::ExecutionConfig::from_env().login_shell
}

/// Probe login-shell environment variables once per process so `bash -c` inherits
/// the user's toolchain PATH without paying login-profile startup on every call.
fn cached_login_env(bash_program: &OsString) -> &'static HashMap<OsString, OsString> {
    LOGIN_ENV.get_or_init(|| {
        let mut probe = std::process::Command::new(bash_program);
        super::secrets::strip(&mut probe);
        // On Windows Git Bash, `env -0` prints PATH in MSYS POSIX format (`:`-separated).
        // Emit a trailing `PATH=...` converted to native Win32 `;`-separated paths via
        // `cygpath -wp` so it overrides the POSIX entry without touching env lookup.
        #[cfg(windows)]
        let probe_script =
            r#"printf '\0GAP_ENV\0'; env -0; if command -v cygpath >/dev/null 2>&1; then printf 'PATH=%s\0' "$(cygpath -wp "$PATH")"; fi"#;
        #[cfg(not(windows))]
        let probe_script = "printf '\\0GAP_ENV\\0'; env -0";
        probe
            .args(["-lc", probe_script])
            .stdin(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt as _;
            probe.creation_flags(0x08000000); // CREATE_NO_WINDOW
            if let Some(home) = std::env::var_os("HOME")
                && let Some(win_home) =
                    super::tools::try_posix_to_windows_path(&home.to_string_lossy())
            {
                probe.env("HOME", win_home);
            }
        }
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt as _;
            // Detach from any controlling terminal so login profiles touching /dev/tty
            // cannot stop the probe with SIGTTIN/SIGTTOU.
            unsafe {
                probe.pre_exec(|| {
                    let _ = libc::setsid();
                    Ok(())
                });
            }
        }
        let Ok(out) = probe.output() else {
            return HashMap::new();
        };
        if !out.status.success() {
            return HashMap::new();
        }
        let marker=b"\0GAP_ENV\0";
        let Some(start)=out.stdout.windows(marker.len()).position(|w|w==marker) else {return HashMap::new()};
        parse_login_env_output(&out.stdout[start+marker.len()..], cfg!(windows), |key| {
            std::env::var_os(key).is_some()
        })
    })
}

/// Filter `env -0` output from a login shell probe.
///
/// On Windows, MSYS2/Git Bash synthesizes POSIX-path variables (`HOME=/c/...`,
/// `TMPDIR=/tmp`, `ORIGINAL_PATH`, `MSYSTEM*`, `DISPLAY=needs-to-be-defined`,
/// etc.) that break native Win32 children if copied into the Win32 environment.
fn parse_login_env_output(
    stdout: &[u8],
    is_windows: bool,
    has_parent_var: impl Fn(&str) -> bool,
) -> HashMap<OsString, OsString> {
    const SKIP: &[&str] = &[
        "PWD",
        "OLDPWD",
        "SHLVL",
        "_",
        "PPID",
        "BASH_EXECUTION_STRING",
        "PS1",
        "PS2",
        "PROMPT_COMMAND",
    ];
    const SKIP_WINDOWS_MSYS: &[&str] = &[
        "HOME",
        "TMP",
        "TEMP",
        "TMPDIR",
        "ORIGINAL_TMP",
        "ORIGINAL_TEMP",
        "ORIGINAL_PATH",
        "SHELL",
        "HOSTNAME",
        "EXEPATH",
        "TERM",
        "TERM_PROGRAM",
        "MSYSTEM",
        "MSYSTEM_PREFIX",
        "MSYSTEM_CARCH",
        "MSYSTEM_CHOST",
        "MINGW_PREFIX",
        "MINGW_CHOST",
        "MINGW_PACKAGE_PREFIX",
        "INFOPATH",
        "MANPATH",
        "ACLOCAL_PATH",
        "PKG_CONFIG_PATH",
        "PKG_CONFIG_SYSTEM_INCLUDE_PATH",
        "PKG_CONFIG_SYSTEM_LIBRARY_PATH",
        "CONFIG_SITE",
        "SSH_ASKPASS",
        "PLINK_PROTOCOL",
    ];
    let mut map = HashMap::new();
    for entry in stdout.split(|&b| b == 0) {
        let Some(eq) = entry.iter().position(|&b| b == b'=') else {
            continue;
        };
        let Ok(key) = std::str::from_utf8(&entry[..eq]) else {
            continue;
        };
        if key.is_empty() || SKIP.contains(&key) {
            continue;
        }
        if is_windows
            && (key.starts_with('!')
                || key.starts_with('=')
                || SKIP_WINDOWS_MSYS
                    .iter()
                    .any(|s| s.eq_ignore_ascii_case(key)))
        {
            continue;
        }
        let Ok(val) = std::str::from_utf8(&entry[eq + 1..]) else {
            continue;
        };
        if is_windows && key.eq_ignore_ascii_case("DISPLAY") && val.trim() == "needs-to-be-defined"
        {
            continue;
        }
        let is_path = if is_windows {
            key.eq_ignore_ascii_case("PATH")
        } else {
            key == "PATH"
        };
        // Keep only keys that are new or extend PATH; let explicit
        // caller env overrides (like GAP_HOME / test vars) win later.
        if is_path {
            #[cfg(any(windows, test))]
            let normalized = if is_windows {
                let dirs = super::shell::split_windows_path_entries(val);
                let Some(joined) = super::shell::join_windows_path_entries(&dirs) else {
                    continue;
                };
                joined
            } else {
                OsString::from(val)
            };
            #[cfg(not(any(windows, test)))]
            let normalized = OsString::from(val);
            map.insert(OsString::from("PATH"), normalized);
        } else if !has_parent_var(key) {
            map.insert(OsString::from(key), OsString::from(val));
        }
    }
    map
}

/// Cached login-shell `PATH` (when available), merged by `shell::search_path`.
pub(super) fn login_path() -> Option<&'static OsString> {
    LOGIN_ENV.get()?.get(std::ffi::OsStr::new("PATH"))
}

#[cfg(windows)]
pub fn launch(command: &str) -> (OsString, Vec<OsString>) {
    let chosen = std::env::var("GAP_WINDOWS_SHELL")
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    match chosen.as_str() {
        "cmd" => cmd_launch(command),
        "powershell" | "pwsh" => powershell_launch(command),
        "git-bash" => git_bash_launch(command).unwrap_or_else(|| powershell_launch(command)),
        _ => git_bash_launch(command).unwrap_or_else(|| powershell_launch(command)),
    }
}

#[cfg(not(windows))]
pub fn launch(command: &str) -> (OsString, Vec<OsString>) {
    let flag = if use_login_shell_every_call() {
        "-lc"
    } else {
        "-c"
    };
    (
        OsString::from("bash"),
        vec![OsString::from(flag), OsString::from(command)],
    )
}

pub(super) fn child(
    program: &std::ffi::OsStr,
    root: Option<&std::path::Path>,
) -> tokio::process::Command {
    let mut cmd = if let Some(dir) = root {
        // Keep argv separate. Never retry an unsuccessful sandbox launch on the host.
        let mut wrapper = tokio::process::Command::new("/usr/bin/bwrap");
        wrapper
            .args([
                "--die-with-parent",
                "--ro-bind",
                "/",
                "/",
                "--dev",
                "/dev",
                "--bind",
            ])
            .arg(dir)
            .arg(dir)
            .args(["--setenv", "TMPDIR"])
            .arg(dir)
            .arg("--")
            .arg(program);
        wrapper
    } else {
        tokio::process::Command::new(program)
    };
    super::secrets::strip(cmd.as_std_mut());
    cmd
}

/// cmd.exe parses a command string itself. CRT escaping would insert literal
/// backslashes before every quote in e.g. type "some file.txt".
pub fn command(script: &str, root: Option<&std::path::Path>) -> tokio::process::Command {
    let (program, args) = launch(script);
    let mut cmd = child(&program, root);
    if root.is_none()
        && !use_login_shell_every_call()
        && program
            .to_string_lossy()
            .to_ascii_lowercase()
            .contains("bash")
    {
        for (k, v) in cached_login_env(&program) {
            // Never clobber an explicit environment variable already set in this
            // process except PATH (which shell.rs merges with home_bin_dirs).
            let is_path = if cfg!(windows) {
                k.to_string_lossy().eq_ignore_ascii_case("PATH")
            } else {
                k == "PATH"
            };
            if is_path || std::env::var_os(k).is_none() {
                cmd.env(k, v);
            }
        }
    }
    #[cfg(windows)]
    if let Some(home) = std::env::var_os("HOME")
        && let Some(win_home) = super::tools::try_posix_to_windows_path(&home.to_string_lossy())
    {
        cmd.env("HOME", win_home);
    }
    // Remove protected names a login profile may have added back.
    super::secrets::strip(cmd.as_std_mut());
    // /proc/self/exe would identify the shell once the command starts. Pass
    // our path as data so spaces and quotes never become shell syntax.
    if let Ok(exe) = std::env::current_exe() {
        #[cfg(windows)]
        let exe = super::win32_job::strip_verbatim_prefix(exe);
        cmd.env("GAP_HARNESS_EXE", exe);
    } else {
        cmd.env_remove("GAP_HARNESS_EXE");
    }
    #[cfg(windows)]
    if program == "cmd.exe" {
        cmd.args(&args[..args.len() - 1])
            .raw_arg(format!(r#""{script}""#));
        return cmd;
    }
    cmd.args(args);
    cmd
}

/// Short human-readable name of the active shell, for prompts and tool specs.
#[cfg(windows)]
pub fn name() -> &'static str {
    match launch("true")
        .0
        .to_string_lossy()
        .to_ascii_lowercase()
        .as_str()
    {
        s if s.contains("bash") => "Git Bash",
        s if s.contains("cmd") => "cmd.exe",
        _ => "PowerShell",
    }
}

#[cfg(not(windows))]
pub fn name() -> &'static str {
    "bash"
}

#[cfg(windows)]
fn git_bash_launch(command: &str) -> Option<(std::ffi::OsString, Vec<std::ffi::OsString>)> {
    use std::ffi::OsString;
    use std::path::PathBuf;
    let mut candidates: Vec<PathBuf> = Vec::new();
    if let Ok(p) = std::env::var("GAP_GIT_BASH")
        && !p.trim().is_empty()
    {
        candidates.push(PathBuf::from(p.trim()));
    }
    for root in [
        "C:\\Program Files\\Git\\bin\\bash.exe",
        "C:\\Program Files (x86)\\Git\\bin\\bash.exe",
    ] {
        candidates.push(PathBuf::from(root));
    }
    if let Some(home) = crate::agent::host_home_dir() {
        candidates.push(home.join("AppData\\Local\\Programs\\Git\\bin\\bash.exe"));
    }
    if let Some(path) = std::env::var_os("PATH") {
        for dir in crate::agent::win32_job::split_path_var(&path.to_string_lossy()) {
            let candidate = dir.join("bash.exe");
            if !is_wsl_bash_shim(&candidate) {
                candidates.push(candidate);
            }
        }
    }
    let found = candidates.into_iter().find(|p| p.is_file())?;
    let flag = if use_login_shell_every_call() {
        "-lc"
    } else {
        "-c"
    };
    Some((
        OsString::from(found),
        vec![OsString::from(flag), OsString::from(command)],
    ))
}

#[cfg(windows)]
fn powershell_launch(command: &str) -> (std::ffi::OsString, Vec<std::ffi::OsString>) {
    use std::ffi::OsString;
    let exe = std::env::var("GAP_POWERSHELL")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .map(OsString::from)
        .unwrap_or_else(|| OsString::from("powershell.exe"));
    // Force UTF-8 output and non-interactive, non-profile startup. Errors become
    // non-zero exit codes so the harness can tell failure from success.
    let prefix = "[Console]::OutputEncoding=[System.Text.Encoding]::UTF8;$OutputEncoding=[System.Text.Encoding]::UTF8;$ProgressPreference='SilentlyContinue';$ErrorActionPreference='Stop';$global:LASTEXITCODE=0;";
    let wrapped = format!(
        "{prefix}{command}\nif (-not $?) {{ if ($LASTEXITCODE) {{ exit $LASTEXITCODE }} else {{ exit 1 }} }}"
    );
    let encoded = base64::Engine::encode(
        &base64::engine::general_purpose::STANDARD,
        utf16le(&wrapped),
    );
    (
        exe,
        vec![
            OsString::from("-NoLogo"),
            OsString::from("-NoProfile"),
            OsString::from("-NonInteractive"),
            OsString::from("-OutputFormat"),
            OsString::from("Text"),
            OsString::from("-EncodedCommand"),
            OsString::from(encoded),
        ],
    )
}

#[cfg(windows)]
fn cmd_launch(command: &str) -> (std::ffi::OsString, Vec<std::ffi::OsString>) {
    use std::ffi::OsString;
    (
        OsString::from("cmd.exe"),
        vec![
            OsString::from("/D"),
            OsString::from("/S"),
            OsString::from("/C"),
            OsString::from(command),
        ],
    )
}

#[cfg(windows)]
fn utf16le(text: &str) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(text.len() * 2);
    for unit in text.encode_utf16() {
        bytes.extend_from_slice(&unit.to_le_bytes());
    }
    bytes
}

/// Reject Windows' built-in WSL launcher (`System32\bash.exe`, `SysWOW64\bash.exe`,
/// `WindowsApps\bash.exe`) when scanning `PATH` for Git Bash.
#[cfg(any(windows, test))]
fn is_wsl_bash_shim(path: &std::path::Path) -> bool {
    let normalized = path
        .to_string_lossy()
        .replace('/', "\\")
        .to_ascii_lowercase();
    normalized.ends_with("\\windows\\system32\\bash.exe")
        || normalized.ends_with("\\windows\\syswow64\\bash.exe")
        || normalized.contains("\\microsoft\\windowsapps\\bash.exe")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_windows_wsl_bash_shims() {
        assert!(is_wsl_bash_shim(std::path::Path::new(
            r"C:\Windows\System32\bash.exe"
        )));
        assert!(is_wsl_bash_shim(std::path::Path::new(
            r"C:\WINDOWS\SysWOW64\bash.exe"
        )));
        assert!(is_wsl_bash_shim(std::path::Path::new(
            r"C:\Users\stan\AppData\Local\Microsoft\WindowsApps\bash.exe"
        )));
        assert!(!is_wsl_bash_shim(std::path::Path::new(
            r"C:\Program Files\Git\bin\bash.exe"
        )));
        assert!(!is_wsl_bash_shim(std::path::Path::new(
            r"D:\Scoop\apps\git\current\bin\bash.exe"
        )));
    }

    #[test]
    fn windows_login_env_filters_msys_posix_vars_and_uses_cygpath_path() {
        let mut raw = Vec::new();
        for entry in [
            "!ExitCode=00000000",
            "=C:=C:\\work",
            "HOME=/c/Users/Administrator",
            "TMPDIR=/tmp",
            "ORIGINAL_PATH=/ucrt64/bin:/c/Windows/system32",
            "MSYSTEM=UCRT64",
            "SHELL=/usr/bin/bash",
            "DISPLAY=needs-to-be-defined",
            "PS1=$ ",
            "LANG=zh_CN.UTF-8",
            "CUSTOM_API_KEY=secret-123",
            "EXISTING_VAR=from-login",
            "PATH=/c/Users/Administrator/bin:/ucrt64/bin:/c/usr/local",
            // Trailing cygpath -wp override emitted by the Windows probe
            "PATH=C:\\Users\\Administrator\\bin;C:\\Program Files\\Git\\ucrt64\\bin;C:\\usr\\local",
        ] {
            raw.extend_from_slice(entry.as_bytes());
            raw.push(0);
        }
        let map = parse_login_env_output(&raw, true, |k| k.eq_ignore_ascii_case("EXISTING_VAR"));
        for banned in [
            "!ExitCode",
            "=C:",
            "HOME",
            "TMPDIR",
            "ORIGINAL_PATH",
            "MSYSTEM",
            "SHELL",
            "DISPLAY",
            "PS1",
            "EXISTING_VAR",
        ] {
            assert!(
                !map.contains_key(std::ffi::OsStr::new(banned)),
                "unexpected leaked var {banned}"
            );
        }
        assert_eq!(
            map.get(std::ffi::OsStr::new("LANG")).unwrap(),
            "zh_CN.UTF-8"
        );
        assert_eq!(
            map.get(std::ffi::OsStr::new("CUSTOM_API_KEY")).unwrap(),
            "secret-123"
        );
        assert_eq!(
            map.get(std::ffi::OsStr::new("PATH")).unwrap(),
            r"C:\Users\Administrator\bin;C:\Program Files\Git\ucrt64\bin;C:\usr\local"
        );
    }

    #[test]
    fn windows_login_env_falls_back_cleanly_without_cygpath() {
        let raw = b"PATH=/c/Users/Admin/bin:/ucrt64/bin:/d/tools/bin\0DISPLAY=:0\0";
        let map = parse_login_env_output(raw, true, |_| false);
        assert_eq!(
            map.get(std::ffi::OsStr::new("PATH")).unwrap(),
            r"C:\Users\Admin\bin;D:\tools\bin"
        );
        // Real DISPLAY values (not the MSYS placeholder) are preserved.
        assert_eq!(map.get(std::ffi::OsStr::new("DISPLAY")).unwrap(), ":0");
    }

    #[test]
    fn unix_launch_uses_fast_bash_c_by_default() {
        #[cfg(not(windows))]
        {
            let (exe, args) = launch("echo hi");
            assert_eq!(exe, "bash");
            if use_login_shell_every_call() {
                assert_eq!(args, vec!["-lc", "echo hi"]);
            } else {
                assert_eq!(args, vec!["-c", "echo hi"]);
            }
        }
        assert!(!name().is_empty());
    }

    #[cfg(windows)]
    #[test]
    fn powershell_command_is_utf16le_base64() {
        let (exe, args) = powershell_launch("Write-Output '你好'");
        assert_eq!(exe, "powershell.exe");
        assert!(args.iter().any(|a| a == "-EncodedCommand"));
    }

    #[cfg(windows)]
    #[test]
    fn cmd_uses_safe_flags() {
        let (exe, args) = cmd_launch("echo hi");
        assert_eq!(exe, "cmd.exe");
        assert_eq!(args, vec!["/D", "/S", "/C", "echo hi"]);
    }
}
