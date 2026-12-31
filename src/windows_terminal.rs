//! Explorer may give an elevated console program a standalone legacy window.
//! Keep that console until our Windows Terminal instance confirms ownership.
use std::{
    env,
    io::IsTerminal,
    os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle},
    path::Path,
    process::Command,
};
use uuid::Uuid;
use windows_sys::Win32::{
    Foundation::{ERROR_TOO_MANY_POSTS, GetLastError, WAIT_OBJECT_0},
    System::{
        Console::{GetConsoleProcessList, GetConsoleWindow},
        Threading::{
            CreateSemaphoreW, OpenSemaphoreW, ReleaseSemaphore, SEMAPHORE_MODIFY_STATE,
            WaitForSingleObject,
        },
    },
    UI::{
        Shell::IsUserAnAdmin,
        WindowsAndMessaging::{GetClassNameW, IsWindowVisible},
    },
};

fn private_console() -> bool {
    let hwnd = unsafe { GetConsoleWindow() };
    let mut pid = 0;
    if hwnd.is_null()
        || unsafe { IsWindowVisible(hwnd) == 0 || GetConsoleProcessList(&mut pid, 1) != 1 }
    {
        return false;
    }
    let mut class = [0u16; 64];
    let n = unsafe { GetClassNameW(hwnd, class.as_mut_ptr(), class.len() as i32) };
    n > 0 && String::from_utf16_lossy(&class[..n as usize]) == "ConsoleWindowClass"
}

fn interactive_admin() -> bool {
    std::io::stdin().is_terminal()
        && std::io::stdout().is_terminal()
        && std::io::stderr().is_terminal()
        && unsafe { IsUserAnAdmin() != 0 }
}

fn name(id: Uuid) -> Vec<u16> {
    format!(r"Local\gap-harness-terminal-{id}")
        .encode_utf16()
        .chain([0])
        .collect()
}

// Only the first participant to post can run the TUI. On timeout the parent
// posts too, so even a child that already opened the handle cannot start late.
fn claim(handle: &OwnedHandle) -> bool {
    unsafe { ReleaseSemaphore(handle.as_raw_handle(), 1, std::ptr::null_mut()) != 0 }
}

fn accept(id: Uuid) -> bool {
    if !interactive_admin() || env::var_os("WT_SESSION").is_none_or(|v| v.is_empty()) {
        return false;
    }
    confirm(id)
}

fn confirm(id: Uuid) -> bool {
    let raw = unsafe { OpenSemaphoreW(SEMAPHORE_MODIFY_STATE, 0, name(id).as_ptr()) };
    !raw.is_null() && claim(&unsafe { OwnedHandle::from_raw_handle(raw) })
}

fn create_ticket(id: Uuid) -> Option<OwnedHandle> {
    let raw = unsafe { CreateSemaphoreW(std::ptr::null(), 0, 1, name(id).as_ptr()) };
    (!raw.is_null()).then(|| unsafe { OwnedHandle::from_raw_handle(raw) })
}

fn terminal_command(wt: &Path, cwd: &Path, exe: &Path, id: Uuid) -> Option<Command> {
    // WT interprets semicolons as command separators, even inside quoted paths.
    if [cwd, exe]
        .iter()
        .any(|p| p.to_string_lossy().contains([';', '"', '\n', '\r']))
    {
        return None;
    }
    // Already elevated. Start the app execution alias directly, without a
    // shell, a second elevation request or a manually quoted command line.
    let mut cmd = Command::new(wt);
    cmd.args(["-w", "new", "new-tab", "-d"])
        .arg(cwd)
        .arg(exe)
        .arg("--terminal-handoff")
        .arg(id.to_string());
    Some(cmd)
}

fn launch(wt: &Path, cwd: &Path, exe: &Path) -> bool {
    let id = Uuid::new_v4();
    let Some(ready) = create_ticket(id) else {
        return false;
    };
    let Some(mut cmd) = terminal_command(wt, cwd, exe, id) else {
        return false;
    };
    if cmd.spawn().is_err() {
        return false;
    }
    child_started(&ready, 5000)
}

fn child_started(ready: &OwnedHandle, timeout_ms: u32) -> bool {
    if unsafe { WaitForSingleObject(ready.as_raw_handle(), timeout_ms) } == WAIT_OBJECT_0 {
        return true;
    }
    !claim(ready) && unsafe { GetLastError() == ERROR_TOO_MANY_POSTS }
}

/// True means this process should exit without starting another TUI.
pub fn handoff(ticket: Option<Uuid>) -> bool {
    if let Some(id) = ticket {
        return !accept(id);
    }
    if env::args_os().len() != 1
        || env::var_os("GAP_WINDOWS_TERMINAL").is_some_and(|v| v == "0")
        || !interactive_admin()
        || !private_console()
    {
        return false;
    }
    let (Some(local), Ok(exe), Ok(cwd)) = (
        env::var_os("LOCALAPPDATA"),
        env::current_exe(),
        env::current_dir(),
    ) else {
        return false;
    };
    let wt = Path::new(&local).join(r"Microsoft\WindowsApps\wt.exe");
    launch(&wt, &cwd, &exe)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths_are_separate_arguments() {
        let wt = Path::new(r"C:\WindowsApps\wt.exe");
        let exe = Path::new(r"C:\gap harness\工具.exe");
        let id = Uuid::new_v4();
        for cwd in [r"C:\", r"C:\代码 & tests"] {
            let cmd = terminal_command(wt, Path::new(cwd), exe, id).unwrap();
            assert_eq!(cmd.get_program(), wt);
            assert_eq!(
                cmd.get_args().collect::<Vec<_>>(),
                [
                    "-w",
                    "new",
                    "new-tab",
                    "-d",
                    cwd,
                    exe.to_str().unwrap(),
                    "--terminal-handoff",
                    &id.to_string()
                ]
            );
        }
        assert!(terminal_command(wt, Path::new("a;b"), exe, id).is_none());
        assert!(terminal_command(wt, exe, Path::new("a;b.exe"), id).is_none());
    }

    #[test]
    fn parent_exits_only_after_confirmation() {
        let id = Uuid::new_v4();
        let ready = create_ticket(id).unwrap();
        assert!(confirm(id));
        assert!(child_started(&ready, 0));
        drop(ready);
        assert!(!confirm(id));
    }

    #[test]
    fn timeout_prevents_a_late_second_interface() {
        let id = Uuid::new_v4();
        let ready = create_ticket(id).unwrap();
        assert!(!child_started(&ready, 0));
        assert!(!confirm(id));
        drop(ready);
        assert!(!confirm(id));
    }
}
