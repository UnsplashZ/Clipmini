//! Session lock, remote-session and power notifications.
//!
//! [`start`] spawns a dedicated message-only window thread so the UI thread
//! never waits on Win32. Locking or disconnecting the session sets
//! `locked = true`, `session_active = false`, invalidates in-flight capture
//! work and resets the clipboard baseline so nothing is captured later.
//! Unlocking or resuming does the reverse; the baseline is reset so copies
//! made while away are not replayed into the history.

use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::thread;

use windows::Win32::Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::System::DataExchange::{
    AddClipboardFormatListener, RemoveClipboardFormatListener,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Power::RegisterSuspendResumeNotification;
use windows::Win32::System::RemoteDesktop::{
    NOTIFY_FOR_THIS_SESSION, WTSRegisterSessionNotification,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CREATESTRUCTW, CreateWindowExW, DEVICE_NOTIFY_WINDOW_HANDLE, DefWindowProcW, DispatchMessageW,
    GWLP_USERDATA, GetMessageW, GetWindowLongPtrW, HWND_MESSAGE, MSG, PBT_APMRESUMEAUTOMATIC,
    PBT_APMRESUMESUSPEND, PBT_APMSUSPEND, RegisterClassW, SetWindowLongPtrW, TranslateMessage,
    WINDOW_EX_STYLE, WM_CLIPBOARDUPDATE, WM_NCCREATE, WM_POWERBROADCAST, WM_WTSSESSION_CHANGE,
    WNDCLASSW, WS_POPUP, WTS_CONSOLE_CONNECT, WTS_CONSOLE_DISCONNECT, WTS_REMOTE_CONNECT,
    WTS_REMOTE_DISCONNECT, WTS_SESSION_LOCK, WTS_SESSION_LOGOFF, WTS_SESSION_LOGON,
    WTS_SESSION_TERMINATE, WTS_SESSION_UNLOCK,
};
use windows::core::PCWSTR;

use crate::runtime::Runtime;

/// Starts session/power observation on a private message-only window thread.
///
/// Safe to call once during startup. The thread lives for the process; if the
/// window cannot be created the application simply keeps its initial
/// unlocked/active state.
pub fn start(runtime: Arc<Runtime>) {
    let _ = thread::Builder::new()
        .name("clipmini-session".into())
        .spawn(move || run(runtime));
}

fn run(runtime: Arc<Runtime>) {
    unsafe {
        let Ok(module) = GetModuleHandleW(PCWSTR::null()) else {
            return;
        };
        let hinstance = HINSTANCE::from(module);
        let class_name = wide("ClipminiSessionNotifications");
        let window_name = wide("Clipmini session notifications");
        let window_class = WNDCLASSW {
            lpfnWndProc: Some(window_proc),
            hInstance: hinstance,
            lpszClassName: PCWSTR(class_name.as_ptr()),
            ..Default::default()
        };
        // A duplicate registration (a second start in this process) is fine:
        // CreateWindowExW still finds the class by name.
        let _ = RegisterClassW(&window_class);
        let context = Arc::as_ptr(&runtime) as *const core::ffi::c_void;
        let Ok(window) = CreateWindowExW(
            WINDOW_EX_STYLE(0),
            PCWSTR(class_name.as_ptr()),
            PCWSTR(window_name.as_ptr()),
            WS_POPUP,
            0,
            0,
            0,
            0,
            Some(HWND_MESSAGE),
            None,
            Some(hinstance),
            Some(context),
        ) else {
            return;
        };
        // Non-fatal: lock notifications are a privacy improvement, not a
        // prerequisite for capture.
        let _ = WTSRegisterSessionNotification(window, NOTIFY_FOR_THIS_SESSION);
        // Targeted suspend/resume notifications work for message-only windows
        // where a plain WM_POWERBROADCAST broadcast would not reach us.
        let _ = RegisterSuspendResumeNotification(window.into(), DEVICE_NOTIFY_WINDOW_HANDLE);

        let listening = AddClipboardFormatListener(window).is_ok();
        runtime
            .clipboard_listener
            .store(listening, Ordering::Release);
        let mut message = MSG::default();
        while GetMessageW(&mut message, None, 0, 0).0 > 0 {
            let _ = TranslateMessage(&message);
            DispatchMessageW(&message);
        }
        if listening {
            runtime.clipboard_listener.store(false, Ordering::Release);
            let _ = RemoveClipboardFormatListener(window);
            runtime.wake_monitor();
        }
    }
}

unsafe extern "system" fn window_proc(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    unsafe {
        if message == WM_NCCREATE {
            let create = &*(lparam.0 as *const CREATESTRUCTW);
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, create.lpCreateParams as isize);
        } else {
            let context = GetWindowLongPtrW(hwnd, GWLP_USERDATA);
            if context != 0 {
                let runtime = &*(context as *const Runtime);
                if message == WM_CLIPBOARDUPDATE {
                    runtime.wake_monitor();
                    return LRESULT(0);
                } else if message == WM_WTSSESSION_CHANGE {
                    session_changed(runtime, wparam.0 as u32);
                } else if message == WM_POWERBROADCAST {
                    match wparam.0 as u32 {
                        PBT_APMSUSPEND => set_power_active(runtime, false),
                        PBT_APMRESUMEAUTOMATIC | PBT_APMRESUMESUSPEND => {
                            set_power_active(runtime, true);
                        }
                        _ => {}
                    }
                }
            }
        }
        DefWindowProcW(hwnd, message, wparam, lparam)
    }
}

fn session_changed(runtime: &Runtime, event: u32) {
    match event {
        WTS_SESSION_LOCK
        | WTS_SESSION_LOGOFF
        | WTS_SESSION_TERMINATE
        | WTS_REMOTE_DISCONNECT
        | WTS_CONSOLE_DISCONNECT => set_state(runtime, true, false),
        WTS_SESSION_UNLOCK | WTS_SESSION_LOGON | WTS_REMOTE_CONNECT | WTS_CONSOLE_CONNECT => {
            set_state(runtime, false, true);
        }
        _ => {}
    }
}

fn set_state(runtime: &Runtime, locked: bool, active: bool) {
    runtime.locked.store(locked, Ordering::SeqCst);
    runtime.session_active.store(active, Ordering::SeqCst);
    if !active && let Some(history) = runtime.history() {
        history.discard_undo();
    }
    runtime.reset_baseline();
    super::ticker::wake();
}

/// Sleep closes capture without touching `locked`: if the machine resumes on
/// the lock screen, the pending WTS unlock notification is what reopens it,
/// and a resume after a remote disconnect stays paused as well.
fn set_power_active(runtime: &Runtime, active: bool) {
    runtime.session_active.store(active, Ordering::SeqCst);
    if !active && let Some(history) = runtime.history() {
        history.discard_undo();
    }
    runtime.reset_baseline();
    super::ticker::wake();
}

fn wide(value: &str) -> Vec<u16> {
    value.encode_utf16().chain(Some(0)).collect()
}
