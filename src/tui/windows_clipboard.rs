//! Publish the text synchronously so an immediate paste sees this selection.
use std::{io, ptr, time::Duration};
use windows_sys::{
    Win32::{
        Foundation::{GlobalFree, HGLOBAL, HWND},
        System::{
            DataExchange::{
                CloseClipboard, EmptyClipboard, GetClipboardData, OpenClipboard, SetClipboardData,
            },
            Memory::{GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock},
            Ole::CF_UNICODETEXT,
        },
        UI::WindowsAndMessaging::{CreateWindowExW, DestroyWindow, HWND_MESSAGE},
    },
    core::w,
};

struct Owner(HWND);
impl Drop for Owner {
    fn drop(&mut self) {
        unsafe { DestroyWindow(self.0) };
    }
}

struct Block(HGLOBAL);
impl Drop for Block {
    fn drop(&mut self) {
        unsafe { GlobalFree(self.0) };
    }
}

pub(super) fn write(text: &str) -> io::Result<()> {
    if text.contains('\0') {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Text contains NUL",
        ));
    }
    let text = text.replace("\r\n", "\n").replace('\n', "\r\n");
    let wide: Vec<u16> = text.encode_utf16().chain([0]).collect();
    // Allocate before emptying the clipboard. Ownership transfers to Windows
    // only after SetClipboardData succeeds.
    unsafe {
        let mem = GlobalAlloc(GMEM_MOVEABLE, std::mem::size_of_val(wide.as_slice()));
        if mem.is_null() {
            return Err(io::Error::last_os_error());
        }
        let block = Block(mem);
        let dst = GlobalLock(mem);
        if dst.is_null() {
            return Err(io::Error::last_os_error());
        }
        ptr::copy_nonoverlapping(wide.as_ptr(), dst.cast::<u16>(), wide.len());
        GlobalUnlock(mem);

        // A pseudoconsole has no suitable owner HWND. A message-only window
        // belongs to this thread and does not take focus from the terminal.
        let hwnd = CreateWindowExW(
            0,
            w!("STATIC"),
            ptr::null(),
            0,
            0,
            0,
            0,
            0,
            HWND_MESSAGE,
            ptr::null_mut(),
            ptr::null_mut(),
            ptr::null(),
        );
        if hwnd.is_null() {
            return Err(io::Error::last_os_error());
        }
        let _owner = Owner(hwnd);
        // Clipboard history and other apps may hold it briefly.
        for delay in [2, 4, 8, 16, 32, 0] {
            if OpenClipboard(hwnd) != 0 {
                let result = if EmptyClipboard() == 0
                    || SetClipboardData(CF_UNICODETEXT.into(), mem).is_null()
                {
                    Err(io::Error::last_os_error())
                } else {
                    std::mem::forget(block);
                    Ok(())
                };
                if CloseClipboard() == 0 && result.is_ok() {
                    return Err(io::Error::last_os_error());
                }
                return result;
            }
            if delay == 0 {
                break;
            }
            std::thread::sleep(Duration::from_millis(delay));
        }
        Err(io::Error::last_os_error())
    }
}

pub(super) fn read() -> io::Result<Option<String>> {
    unsafe {
        for delay in [2, 4, 8, 16, 32, 0] {
            if OpenClipboard(ptr::null_mut()) != 0 {
                let handle = GetClipboardData(CF_UNICODETEXT.into());
                let text = if handle.is_null() {
                    None
                } else {
                    let bytes = GlobalSize(handle);
                    let ptr = GlobalLock(handle);
                    let out = if ptr.is_null() || bytes < 2 {
                        None
                    } else {
                        let units = std::slice::from_raw_parts(ptr.cast::<u16>(), bytes / 2);
                        let len = units.iter().position(|&c| c == 0).unwrap_or(units.len());
                        Some(String::from_utf16_lossy(&units[..len]))
                    };
                    if !ptr.is_null() {
                        GlobalUnlock(handle);
                    }
                    out
                };
                CloseClipboard();
                return Ok(text);
            }
            if delay == 0 {
                break;
            }
            std::thread::sleep(Duration::from_millis(delay));
        }
        Err(io::Error::last_os_error())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn embedded_nul_is_not_silently_truncated() {
        assert_eq!(
            write("before\0after").unwrap_err().kind(),
            io::ErrorKind::InvalidInput
        );
    }

    #[test]
    #[ignore = "replaces the Windows clipboard; run only in a disposable test session"]
    fn unicode_survives_owner_window_destruction() {
        write("first\n中文 🙂\r\nlast").unwrap();
        let expected: Vec<u16> = "first\r\n中文 🙂\r\nlast\0".encode_utf16().collect();
        unsafe {
            assert_ne!(OpenClipboard(ptr::null_mut()), 0);
            let handle = GetClipboardData(CF_UNICODETEXT.into());
            assert!(!handle.is_null());
            let size = windows_sys::Win32::System::Memory::GlobalSize(handle);
            assert!(size >= expected.len() * 2);
            let data = GlobalLock(handle);
            assert!(!data.is_null());
            let actual = std::slice::from_raw_parts(data.cast::<u16>(), expected.len()).to_vec();
            GlobalUnlock(handle);
            CloseClipboard();
            assert_eq!(actual, expected);
        }
    }
}
