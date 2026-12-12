//! While a restore runs, Konak asks Windows to hold a logoff or shutdown and says why: a restore cut
//! there is rolled back at the next start, but the person loses the run. Windows still lets the
//! person shut down anyway, and it holds nothing for an app with no visible window (Konak in the
//! tray); both end in that rollback.

use std::sync::atomic::{AtomicUsize, Ordering};

/// Holds alive now (a count, so two never undo each other).
static HOLDS: AtomicUsize = AtomicUsize::new(0);

/// The reply to `WM_QUERYENDSESSION`: `Some(0)` (FALSE, do not end the session yet) while a hold is
/// alive, `None` to pass the message on.
pub fn query_end_session() -> Option<isize> {
    (HOLDS.load(Ordering::SeqCst) > 0).then_some(0)
}

/// A logoff or shutdown is held while this lives. `show` is told `true` at the start and `false` at
/// the end, to set and clear the reason Windows shows (`reason_on_window`).
pub struct Hold(Box<dyn Fn(bool) + Send>);

impl Hold {
    pub fn new(show: impl Fn(bool) + Send + 'static) -> Hold {
        HOLDS.fetch_add(1, Ordering::SeqCst);
        show(true);
        Hold(Box::new(show))
    }
}

impl Drop for Hold {
    fn drop(&mut self) {
        HOLDS.fetch_sub(1, Ordering::SeqCst);
        (self.0)(false);
    }
}

/// Lets the window answer `WM_QUERYENDSESSION` with `query_end_session`. Call on the window's thread.
pub fn install(hwnd: isize) {
    use windows_sys::Win32::UI::Shell::SetWindowSubclass;
    // SAFETY: a live window of this process, on its own thread; the procedure is a plain function.
    unsafe { SetWindowSubclass(hwnd as _, Some(subclass), 1, 0) };
}

unsafe extern "system" fn subclass(hwnd: windows_sys::Win32::Foundation::HWND, msg: u32, wparam: usize, lparam: isize, _id: usize, _data: usize) -> isize {
    use windows_sys::Win32::UI::{Shell::DefSubclassProc, WindowsAndMessaging::WM_QUERYENDSESSION};
    if msg == WM_QUERYENDSESSION {
        if let Some(reply) = query_end_session() {
            return reply;
        }
    }
    // SAFETY: the arguments Windows passed in, for the next procedure in the chain.
    unsafe { DefSubclassProc(hwnd, msg, wparam, lparam) }
}

/// Sets (`Some`) or clears (`None`) the reason Windows shows for the hold. Call on the window's thread.
pub fn reason_on_window(hwnd: isize, reason: Option<&str>) {
    use windows_sys::Win32::System::Shutdown::{ShutdownBlockReasonCreate, ShutdownBlockReasonDestroy};
    match reason {
        Some(text) => {
            let wide: Vec<u16> = text.encode_utf16().chain(std::iter::once(0)).collect();
            // SAFETY: a live window of this process, on its own thread; `wide` ends with a NUL.
            unsafe { ShutdownBlockReasonCreate(hwnd as _, wide.as_ptr()) };
        }
        // SAFETY: as above; nothing happens when no reason was set.
        None => unsafe {
            ShutdownBlockReasonDestroy(hwnd as _);
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    #[test]
    fn a_hold_blocks_the_end_of_the_session_until_it_is_dropped() {
        let seen = Arc::new(Mutex::new(vec![]));
        let s = seen.clone();
        assert_eq!(query_end_session(), None);
        let hold = Hold::new(move |on| s.lock().unwrap().push(on));
        assert_eq!(query_end_session(), Some(0), "FALSE: the session does not end yet");
        drop(hold);
        assert_eq!(query_end_session(), None, "passed on to the default handling");
        assert_eq!(*seen.lock().unwrap(), [true, false]);
    }
}
