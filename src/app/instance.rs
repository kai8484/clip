//! Single-instance coordination: the `Local\clip.Main` mutex, focusing an already running copy
//! and the named event a second instance signals to make that copy reopen its window.

use std::time::Duration;

use windows::core::PCWSTR;
use windows::Win32::Foundation::{CloseHandle, GetLastError, ERROR_ALREADY_EXISTS, HANDLE};
use windows::Win32::System::Threading::{CreateMutexW, OpenEventW, SetEvent, EVENT_MODIFY_STATE};
use windows::Win32::UI::WindowsAndMessaging::{
    IsIconic, SetForegroundWindow, ShowWindow, SW_RESTORE, SW_SHOW,
};

use crate::app::mode::{Window, TRAY_MUTEX};
use crate::ui_kit::window::find_own_window;

/// Signalled by a second instance so this one reopens its on-demand window.
#[cfg(feature = "dev")]
pub const SHOW_EVENT: PCWSTR = windows::core::w!("Local\\clip-dev.Show");
#[cfg(not(feature = "dev"))]
pub const SHOW_EVENT: PCWSTR = windows::core::w!("Local\\clip.Show");

/// Closes a raw mutex handle stored as `usize` (never a real pointer, so it can live in state).
///
/// # Safety
/// `raw` must come from [`acquire_instance_mutex`] and must not be closed twice.
pub unsafe fn close_instance_mutex(raw: usize) {
    let _ = unsafe { CloseHandle(HANDLE(raw as *mut std::ffi::c_void)) };
}

pub fn acquire_instance_mutex() -> Option<HANDLE> {
    unsafe {
        let handle = CreateMutexW(None, true, TRAY_MUTEX).ok();
        if GetLastError() == ERROR_ALREADY_EXISTS {
            if let Some(h) = handle {
                let _ = CloseHandle(h);
            }
            None
        } else {
            handle
        }
    }
}

/// Acquires the single-instance mutex. The freshly installed copy retries briefly because the
/// downloads copy releases the mutex right after spawning it.
pub fn acquire_instance_mutex_with_retry(handoff: bool) -> Option<HANDLE> {
    // A recorder may still be draining GPU work during an automatic restart.
    let attempts = if handoff { 600 } else { 1 };
    for attempt in 0..attempts {
        if let Some(handle) = acquire_instance_mutex() {
            return Some(handle);
        }
        if attempt + 1 < attempts {
            std::thread::sleep(Duration::from_millis(50));
        }
    }
    None
}

pub fn focus_running_instance() {
    if let Some(hwnd) = find_own_window(Window::Settings.title()) {
        unsafe {
            let _ = ShowWindow(hwnd, SW_SHOW);
            if IsIconic(hwnd).as_bool() {
                let _ = ShowWindow(hwnd, SW_RESTORE);
            }
            let _ = SetForegroundWindow(hwnd);
        }
    }
    // Always ask the running copy to reveal or rebuild its window: its `Ui::show_window`
    // re-applies the latest state, and the HWND found above may be stale or minimized. With no
    // window at all (tray-only launch) the event is the only way to wake it.
    signal_show_event();
}

/// Wakes the `clip-show` thread of this process so it reopens its window.
pub fn signal_show_event() {
    unsafe {
        if let Ok(h) = OpenEventW(EVENT_MODIFY_STATE, false, SHOW_EVENT) {
            let _ = SetEvent(h);
            let _ = CloseHandle(h);
        }
    }
}
