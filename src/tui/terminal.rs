//! Taking over the terminal and giving it back: at start and exit, around an
//! external editor, on suspend and when the program panics.
use anyhow::{Context, Result, ensure};
#[cfg(not(windows))]
use crossterm::event::{
    DisableBracketedPaste, DisableFocusChange, EnableBracketedPaste, EnableFocusChange,
};
use crossterm::event::{
    DisableMouseCapture, EnableMouseCapture, KeyboardEnhancementFlags, PopKeyboardEnhancementFlags,
    PushKeyboardEnhancementFlags,
};
use crossterm::execute;
use crossterm::terminal::{
    EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
    supports_keyboard_enhancement,
};
use std::io::{self, IsTerminal, Write};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};

static ACTIVE: AtomicBool = AtomicBool::new(false);
static ENHANCED: OnceLock<bool> = OnceLock::new();

/// Restores the terminal however the scope is left.
pub struct Guard;

impl Guard {
    pub fn new() -> Result<Self> {
        ensure!(
            io::stdin().is_terminal() && io::stdout().is_terminal(),
            "The interactive interface needs a terminal. For scripts use: gap-harness -p \"<prompt>\" (or -p - to read it from stdin)"
        );
        // The message would otherwise vanish with the alternate screen.
        let default_hook = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            leave();
            default_hook(info);
        }));
        enter()?;
        Ok(Self)
    }
}

impl Drop for Guard {
    fn drop(&mut self) {
        leave();
    }
}

pub fn enter() -> Result<()> {
    enable_raw_mode()?;
    ACTIVE.store(true, Ordering::SeqCst);
    let mut out = io::stdout();
    // CSI 22/23 t save and restore the title the user had.
    write!(out, "\x1b[22;0t")?;
    execute!(out, EnterAlternateScreen)?;
    // Windows reads INPUT_RECORDs. VT reports would arrive as literal keystrokes.
    #[cfg(windows)]
    reset_vt_reports(&mut out)?;
    execute!(out, EnableMouseCapture)?;
    #[cfg(not(windows))]
    execute!(out, EnableBracketedPaste, EnableFocusChange)?;
    // Lets terminals that can tell Shift+Enter from Enter do so.
    if *ENHANCED.get_or_init(|| supports_keyboard_enhancement().unwrap_or(false)) {
        execute!(
            out,
            PushKeyboardEnhancementFlags(KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES)
        )?;
    }
    Ok(())
}

#[cfg(windows)]
fn reset_vt_reports(out: &mut impl Write) -> io::Result<()> {
    out.write_all(
        b"\x1b[?1003l\x1b[?1002l\x1b[?1000l\x1b[?1015l\x1b[?1006l\x1b[?1004l\x1b[?2004l",
    )?;
    out.flush()
}

// Console input mode is shared. A child can switch it to VT input while we
// still read Win32 events. Repair on the existing animation tick, even idle.
#[cfg(windows)]
pub fn repair_input_mode() {
    use windows_sys::Win32::System::Console::*;
    let mut mode = 0;
    // SAFETY: borrowed standard handle, valid writable DWORD for GetConsoleMode.
    unsafe {
        let handle = GetStdHandle(STD_INPUT_HANDLE);
        if GetConsoleMode(handle, &mut mode) == 0 {
            return;
        }
        let incompatible = ENABLE_VIRTUAL_TERMINAL_INPUT
            | ENABLE_PROCESSED_INPUT
            | ENABLE_LINE_INPUT
            | ENABLE_ECHO_INPUT
            | ENABLE_QUICK_EDIT_MODE;
        let required = ENABLE_MOUSE_INPUT | ENABLE_WINDOW_INPUT | ENABLE_EXTENDED_FLAGS;
        let native = (mode & !incompatible) | required;
        if native != mode && SetConsoleMode(handle, native) != 0 {
            let _ = reset_vt_reports(&mut io::stdout());
        }
    }
}

pub fn leave() {
    if !ACTIVE.swap(false, Ordering::SeqCst) {
        return;
    }
    let mut out = io::stdout();
    if ENHANCED.get() == Some(&true) {
        let _ = execute!(out, PopKeyboardEnhancementFlags);
    }
    #[cfg(not(windows))]
    let _ = execute!(out, DisableFocusChange, DisableBracketedPaste);
    let _ = execute!(
        out,
        DisableMouseCapture,
        LeaveAlternateScreen,
        crossterm::cursor::Show
    );
    let _ = write!(out, "\x1b[23;0t");
    let _ = out.flush();
    let _ = disable_raw_mode();
}

fn enabled(name: &str) -> bool {
    !std::env::var(name).is_ok_and(|v| matches!(v.trim(), "0" | "false" | "off"))
}

pub fn set_title(title: &str) {
    let title = super::text::one_line(title);
    let mut out = io::stdout();
    let _ = write!(out, "\x1b]0;{title}\x07");
    let _ = out.flush();
}

/// A bell for every terminal, a desktop notification where OSC 9 is known.
pub fn notify(message: &str) {
    if enabled("GAP_NOTIFY") {
        let mut out = io::stdout();
        let _ = write!(out, "\x1b]9;{}\x07\x07", super::text::one_line(message));
        let _ = out.flush();
    }
}

/// Edit `text` in $VISUAL or $EDITOR. Call between `leave` and `enter`.
pub fn edit_externally(text: &str) -> Result<String> {
    let editor = ["VISUAL", "EDITOR"]
        .iter()
        .find_map(|name| std::env::var(name).ok().filter(|v| !v.trim().is_empty()))
        .unwrap_or_else(|| {
            #[cfg(windows)]
            {
                "notepad.exe".into()
            }
            #[cfg(not(windows))]
            {
                "vi".into()
            }
        });
    let path = std::env::temp_dir().join(format!("gap-prompt-{}.md", uuid::Uuid::new_v4()));
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options.open(&path)?.write_all(text.as_bytes())?;
    // Through a shell, because the variable may hold arguments.
    #[cfg(windows)]
    let status = crate::agent::shell_launch::launch(&format!("{editor} \"{}\"", path.display()));
    #[cfg(windows)]
    let status = std::process::Command::new(status.0).args(status.1).status();
    #[cfg(not(windows))]
    let status = std::process::Command::new("sh")
        .arg("-c")
        .arg(format!("{editor} \"$1\""))
        .arg("sh")
        .arg(&path)
        .status();
    let edited = std::fs::read_to_string(&path);
    let _ = std::fs::remove_file(&path);
    let status = status.with_context(|| format!("Cannot start {editor}"))?;
    ensure!(
        status.success(),
        "{editor} ended with {status}; the draft is unchanged"
    );
    Ok(edited?.trim_end_matches('\n').to_owned())
}

/// Ctrl+Z. Returns after the shell has continued the program.
pub fn suspend() {
    #[cfg(windows)]
    {
        // Windows consoles have no SIGTSTP job control; ignore Ctrl+Z here.
    }
    #[cfg(unix)]
    // SAFETY: stops the own process group, as the terminal driver would.
    unsafe {
        libc::kill(0, libc::SIGTSTP);
    }
}
