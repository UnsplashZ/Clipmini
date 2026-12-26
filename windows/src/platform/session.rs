//! Session lock, remote-session and power notifications.
//!
//! [`start`] spawns a dedicated message-only window thread so the UI thread
//! never waits on Win32. Lock, disconnect and suspend independently pause
//! capture. Reopening after the last pause resets the clipboard baseline.

use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::thread;

use windows::Win32::Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::System::DataExchange::{
    AddClipboardFormatListener, RemoveClipboardFormatListener,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Power::{
    RegisterSuspendResumeNotification, UnregisterSuspendResumeNotification,
};
use windows::Win32::System::RemoteDesktop::{
    NOTIFY_FOR_THIS_SESSION, WTSRegisterSessionNotification, WTSUnRegisterSessionNotification,
};
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::WindowsAndMessaging::{
    CREATESTRUCTW, CreateWindowExW, DEVICE_NOTIFY_WINDOW_HANDLE, DefWindowProcW, DestroyWindow,
    DispatchMessageW, GWLP_USERDATA, GetMessageW, GetWindowLongPtrW, HWND_MESSAGE, MSG,
    PBT_APMRESUMEAUTOMATIC, PBT_APMRESUMESUSPEND, PBT_APMSUSPEND, PostQuitMessage,
    PostThreadMessageW, RegisterClassW, SetWindowLongPtrW, TranslateMessage, WINDOW_EX_STYLE,
    WM_CLIPBOARDUPDATE, WM_CLOSE, WM_NCCREATE, WM_POWERBROADCAST, WM_QUIT, WM_WTSSESSION_CHANGE,
    WNDCLASSW, WS_POPUP, WTS_CONSOLE_CONNECT, WTS_CONSOLE_DISCONNECT, WTS_REMOTE_CONNECT,
    WTS_REMOTE_DISCONNECT, WTS_SESSION_LOCK, WTS_SESSION_LOGOFF, WTS_SESSION_LOGON,
    WTS_SESSION_TERMINATE, WTS_SESSION_UNLOCK,
};
use windows::core::PCWSTR;

use crate::runtime::Runtime;

#[derive(Default)]
pub struct Listener {
    id: Option<u32>,
    worker: Option<thread::JoinHandle<()>>,
}

/// Starts session/power observation on a private message-only window thread.
///
/// Safe to call once during startup. The thread lives until shutdown; if the
/// window cannot be created the application simply keeps its initial
/// unlocked/active state.
pub fn start(runtime: Arc<Runtime>) {
    let mut listener = runtime
        .session_thread
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let context = Arc::clone(&runtime);
    match thread::Builder::new()
        .name("clipmini-session".into())
        .spawn(move || run(context))
    {
        Ok(worker) => listener.worker = Some(worker),
        Err(error) => eprintln!("Failed to start session listener: {error}"),
    }
}

pub fn stop(runtime: &Runtime) {
    let mut listener = runtime
        .session_thread
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let worker = listener.worker.take();
    if let Some(id) = listener.id
        && let Err(error) = unsafe { PostThreadMessageW(id, WM_QUIT, WPARAM(0), LPARAM(0)) }
    {
        eprintln!("Failed to wake session listener for shutdown: {error}");
        return;
    }
    drop(listener);
    if let Some(worker) = worker {
        let _ = worker.join();
    }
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
        let wts_registered =
            WTSRegisterSessionNotification(window, NOTIFY_FOR_THIS_SESSION).is_ok();
        // Targeted suspend/resume notifications work for message-only windows
        // where a plain WM_POWERBROADCAST broadcast would not reach us.
        let power_handle =
            RegisterSuspendResumeNotification(window.into(), DEVICE_NOTIFY_WINDOW_HANDLE).ok();

        let listening = AddClipboardFormatListener(window).is_ok();
        runtime
            .clipboard_listener
            .store(listening, Ordering::Release);
        // Publish the thread ID only after CreateWindowExW created the queue.
        runtime
            .session_thread
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .id = Some(GetCurrentThreadId());
        let mut message = MSG::default();
        while !runtime.stopped.load(Ordering::SeqCst) && GetMessageW(&mut message, None, 0, 0).0 > 0
        {
            let _ = TranslateMessage(&message);
            DispatchMessageW(&message);
        }
        runtime
            .session_thread
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .id = None;
        if listening {
            runtime.clipboard_listener.store(false, Ordering::Release);
            let _ = RemoveClipboardFormatListener(window);
            runtime.wake_monitor();
        }
        if let Some(handle) = power_handle {
            let _ = UnregisterSuspendResumeNotification(handle);
        }
        if wts_registered {
            let _ = WTSUnRegisterSessionNotification(window);
        }
        // Clear GWLP_USERDATA and destroy the window before `runtime` drops so
        // WM_DESTROY / WM_NCDESTROY can never dereference a dangling pointer.
        SetWindowLongPtrW(window, GWLP_USERDATA, 0);
        let _ = DestroyWindow(window);
    }
}

unsafe extern "system" fn window_proc(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    unsafe {
        if message == WM_CLOSE {
            PostQuitMessage(0);
            return LRESULT(0);
        }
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
                        PBT_APMSUSPEND => runtime.set_power_active(false),
                        PBT_APMRESUMEAUTOMATIC | PBT_APMRESUMESUSPEND => {
                            runtime.set_power_active(true);
                        }
                        _ => return DefWindowProcW(hwnd, message, wparam, lparam),
                    }
                    super::ticker::wake();
                    return LRESULT(1);
                }
            }
        }
        DefWindowProcW(hwnd, message, wparam, lparam)
    }
}

fn session_changed(runtime: &Runtime, event: u32) {
    match event {
        WTS_SESSION_LOCK => runtime.set_session_state(Some(true), None),
        WTS_SESSION_UNLOCK => runtime.set_session_state(Some(false), None),
        WTS_SESSION_LOGOFF | WTS_SESSION_TERMINATE => {
            runtime.set_session_state(Some(true), Some(false))
        }
        WTS_SESSION_LOGON => runtime.set_session_state(Some(false), Some(true)),
        WTS_REMOTE_DISCONNECT | WTS_CONSOLE_DISCONNECT => {
            runtime.set_session_state(None, Some(false));
        }
        WTS_REMOTE_CONNECT | WTS_CONSOLE_CONNECT => {
            // Reconnecting a console or RDP session does not itself unlock the
            // lock screen; keep `locked` intact until WTS_SESSION_UNLOCK arrives.
            runtime.set_session_state(None, Some(true));
        }
        _ => return,
    }
    super::ticker::wake();
}

fn wide(value: &str) -> Vec<u16> {
    value.encode_utf16().chain(Some(0)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::events::UiSender;

    #[test]
    fn capture_reopens_only_when_unlocked_connected_and_awake() {
        let (sender, _receiver) = std::sync::mpsc::channel();
        let runtime = Runtime::new(Default::default(), UiSender::new(sender));
        let active = || runtime.session_active.load(Ordering::SeqCst);
        let epoch = || runtime.capture_epoch.load(Ordering::SeqCst);
        session_changed(&runtime, WTS_SESSION_LOCK);
        session_changed(&runtime, WTS_REMOTE_DISCONNECT);
        runtime.set_power_active(false);
        runtime.set_power_active(true);
        session_changed(&runtime, WTS_REMOTE_CONNECT);
        assert!(runtime.locked.load(Ordering::SeqCst));
        assert!(!active());
        session_changed(&runtime, WTS_SESSION_UNLOCK);
        assert!(active());
        assert_eq!(epoch(), 2);
        runtime.set_power_active(true);
        assert_eq!(epoch(), 2);

        session_changed(&runtime, WTS_CONSOLE_DISCONNECT);
        runtime.set_power_active(false);
        runtime.set_power_active(true);
        assert!(!active());
        runtime.set_power_active(false);
        session_changed(&runtime, WTS_CONSOLE_CONNECT);
        assert!(!active());
        runtime.set_power_active(true);
        assert!(active());
        assert_eq!(epoch(), 4);
    }
}
