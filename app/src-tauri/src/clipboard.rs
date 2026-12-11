//! A secret copied to the Windows clipboard for the person to paste once: kept out of clipboard
//! history, cloud clipboard sync and clipboard monitors, and cleared after `CLEAR_AFTER` if the
//! clipboard still holds it.

use std::time::Duration;
use windows_sys::Win32::Foundation::GlobalFree;
use windows_sys::Win32::System::DataExchange::{CloseClipboard, EmptyClipboard, GetClipboardSequenceNumber, OpenClipboard, RegisterClipboardFormatW, SetClipboardData};
use windows_sys::Win32::System::Memory::{GlobalAlloc, GlobalLock, GlobalUnlock, GMEM_MOVEABLE};
use windows_sys::Win32::System::Ole::CF_UNICODETEXT;

/// How long the secret stays on the clipboard when nothing else was copied meanwhile.
pub const CLEAR_AFTER: Duration = Duration::from_secs(60);

/// Registered formats set next to the text, each with a DWORD 0: Windows' clipboard history and
/// cloud clipboard skip the content, and clipboard monitors are asked to ignore it.
pub const PRIVACY_FORMATS: [&str; 3] = ["ExcludeClipboardContentFromMonitorProcessing", "CanIncludeInClipboardHistory", "CanUploadToCloudClipboard"];

/// Tries to open the clipboard this many times, `OPEN_WAIT` apart: another program may hold it.
const OPEN_TRIES: u32 = 5;
const OPEN_WAIT: Duration = Duration::from_millis(50);

/// Copies `text` with `PRIVACY_FORMATS` and clears it after `CLEAR_AFTER` if the clipboard is
/// unchanged by then. `clipboard_busy` when another program kept the clipboard open, `clipboard_failed`
/// when Windows refused the data, and then the clipboard is emptied: the text never stays on it without
/// the privacy formats. Neither error carries the text.
pub fn copy_secret(text: &str) -> Result<(), String> {
    if !with_retries(OPEN_TRIES, OPEN_WAIT, || unsafe { OpenClipboard(std::ptr::null_mut()) } != 0) {
        return Err("clipboard_busy".into());
    }
    let written = unsafe { fill(text) };
    if written.is_err() {
        unsafe { EmptyClipboard() };
    }
    unsafe { CloseClipboard() };
    written?;
    // Read once the clipboard is closed: Windows may still change it at the close (formats it
    // synthesizes), and only the number after that names the content as other programs see it.
    let sequence = unsafe { GetClipboardSequenceNumber() };
    std::thread::spawn(move || {
        std::thread::sleep(CLEAR_AFTER);
        // Only while the clipboard still holds what Konak wrote: a later copy of the person's stays.
        if unsafe { GetClipboardSequenceNumber() } == sequence && with_retries(OPEN_TRIES, OPEN_WAIT, || unsafe { OpenClipboard(std::ptr::null_mut()) } != 0) {
            if unsafe { GetClipboardSequenceNumber() } == sequence {
                unsafe { EmptyClipboard() };
            }
            unsafe { CloseClipboard() };
        }
    });
    Ok(())
}

/// Empties the open clipboard and puts the text and the privacy formats on it.
unsafe fn fill(text: &str) -> Result<(), String> {
    if EmptyClipboard() == 0 {
        return Err("clipboard_failed".into());
    }
    set(CF_UNICODETEXT as u32, &utf16z(text))?;
    for name in PRIVACY_FORMATS {
        let format = RegisterClipboardFormatW(utf16z(name).as_ptr());
        if format == 0 {
            return Err("clipboard_failed".into());
        }
        set(format, &[0u16, 0u16])?;
    }
    Ok(())
}

/// Hands `data` (UTF-16 units, or a DWORD as two of them) to the clipboard in moveable global memory,
/// which the clipboard owns once `SetClipboardData` succeeds.
unsafe fn set(format: u32, data: &[u16]) -> Result<(), String> {
    let bytes = std::mem::size_of_val(data);
    let memory = GlobalAlloc(GMEM_MOVEABLE, bytes);
    if memory.is_null() {
        return Err("clipboard_failed".into());
    }
    let target = GlobalLock(memory) as *mut u16;
    if target.is_null() {
        GlobalFree(memory);
        return Err("clipboard_failed".into());
    }
    std::ptr::copy_nonoverlapping(data.as_ptr(), target, data.len());
    GlobalUnlock(memory);
    if SetClipboardData(format, memory).is_null() {
        GlobalFree(memory);
        return Err("clipboard_failed".into());
    }
    Ok(())
}

/// `s` as UTF-16 with a terminating 0, as CF_UNICODETEXT and the W functions take it.
fn utf16z(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// Runs `attempt` up to `tries` times, `wait` apart, until it returns true.
fn with_retries(tries: u32, wait: Duration, mut attempt: impl FnMut() -> bool) -> bool {
    for i in 0..tries {
        if attempt() {
            return true;
        }
        if i + 1 < tries {
            std::thread::sleep(wait);
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The three formats Windows reads to keep content out of clipboard history, out of cloud sync,
    /// and away from clipboard monitors; each gets a DWORD 0 (`fill`).
    #[test]
    fn the_privacy_formats_are_the_ones_windows_reads() {
        assert_eq!(PRIVACY_FORMATS, ["ExcludeClipboardContentFromMonitorProcessing", "CanIncludeInClipboardHistory", "CanUploadToCloudClipboard"]);
        assert_eq!(CLEAR_AFTER, Duration::from_secs(60));
    }

    #[test]
    fn text_goes_as_utf16_with_a_terminating_zero() {
        assert_eq!(utf16z("ab"), [97, 98, 0]);
        assert_eq!(utf16z(""), [0]);
        assert_eq!(String::from_utf16(&utf16z("ş1")[..2]).unwrap(), "ş1");
    }

    /// A busy clipboard is tried again, a few times, then given up.
    #[test]
    fn opening_is_retried_a_few_times() {
        let mut calls = 0;
        assert!(with_retries(5, Duration::ZERO, || {
            calls += 1;
            calls == 3
        }));
        assert_eq!(calls, 3, "stops at the first success");
        calls = 0;
        assert!(!with_retries(5, Duration::ZERO, || {
            calls += 1;
            false
        }));
        assert_eq!(calls, 5);
    }
}
