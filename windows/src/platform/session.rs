//! Session lock, remote-session and power notifications.
//!
//! [`start`] spawns a dedicated message-only window thread so the UI thread
//! never waits on Win32. Lock, disconnect and suspend independently pause
//! capture. Reopening after the last pause resets the clipboard baseline.

use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::thread;

use std::time::{Duration, Instant};

use windows::Win32::Foundation::{CloseHandle, HINSTANCE, HWND, LPARAM, LRESULT, WPARAM};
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
use windows::Win32::System::Threading::{
    GetCurrentThreadId, OpenEventW, SYNCHRONIZATION_ACCESS_RIGHTS, WaitForSingleObject,
};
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
use windows::core::{HRESULT, PCWSTR};

use crate::runtime::Runtime;

#[derive(Default)]
pub struct Listener {
    id: Option<u32>,
    worker: Option<thread::JoinHandle<()>>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Notification {
    ListenerFailed,
    ManualPasteExpired(u32),
}

pub fn start_with_notifications(runtime: Arc<Runtime>, tx: std::sync::mpsc::Sender<Notification>) {
    let _ = runtime.session_notifications.set(tx);
    start_listener(runtime)
}

fn notify(runtime: &Runtime, event: Notification) {
    if let Some(tx) = runtime.session_notifications.get() {
        let _ = tx.send(event);
    } else if event == Notification::ListenerFailed {
        runtime.ui.send(crate::events::UiEvent::CaptureProblem(
            crate::config::CaptureProblem::ReadFailed,
        ));
    }
    super::ticker::wake();
}

fn listener_failed(runtime: &Runtime) {
    if !runtime.stopped.load(Ordering::Acquire)
        && !runtime.session_listener_failed.load(Ordering::Acquire)
    {
        runtime.listener_status(false);
        notify(runtime, Notification::ListenerFailed);
    }
}

fn clipboard_changed(runtime: &Runtime, current: impl FnOnce() -> Option<u32>) {
    runtime.wake_monitor();
    let expected = runtime.manual_paste_watch_seq.load(Ordering::Acquire);
    if expected != 0
        && current() != Some(expected as u32)
        && runtime
            .manual_paste_watch_seq
            .compare_exchange(expected, 0, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
    {
        notify(runtime, Notification::ManualPasteExpired(expected as u32));
    }
}

fn start_listener(runtime: Arc<Runtime>) {
    let mut listener = runtime
        .session_thread
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let context = Arc::clone(&runtime);
    match thread::Builder::new()
        .name("clipmini-session".into())
        .spawn(move || {
            run(&context);
            listener_failed(&context);
        }) {
        Ok(worker) => listener.worker = Some(worker),
        Err(error) => {
            eprintln!("Failed to start session listener: {error}");
            listener_failed(&runtime);
        }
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

const RPC_S_INVALID_BINDING: HRESULT = HRESULT(0x8007_06BAu32 as i32);
const TERMSRV_WAIT_BUDGET: Duration = Duration::from_secs(10);
const TERMSRV_WAIT_SLICE_MS: u32 = 200;
const WTS_RETRY_DELAYS_MS: [u64; 5] = [100, 250, 500, 1000, 2000];

fn is_termsrv_not_ready(code: HRESULT) -> bool {
    code == RPC_S_INVALID_BINDING
}

fn wait_for_termsrv_ready(runtime: &Runtime) {
    let name = wide(r"Global\TermSrvReadyEvent");
    let Ok(event) = (unsafe { OpenEventW(SYNCHRONIZATION_ACCESS_RIGHTS(0x0010_0000), false, PCWSTR(name.as_ptr())) }) else {
        return;
    };
    let deadline = Instant::now() + TERMSRV_WAIT_BUDGET;
    while !runtime.stopped.load(Ordering::Acquire) && Instant::now() < deadline {
        // WAIT_OBJECT_0 (0) means TermService is ready; WAIT_TIMEOUT (0x102) keeps waiting.
        let status = unsafe { WaitForSingleObject(event, TERMSRV_WAIT_SLICE_MS) };
        if status.0 == 0 || status.0 != 0x102 {
            break;
        }
    }
    unsafe {
        let _ = CloseHandle(event);
    }
}

fn register_wts_with_retry(window: HWND, runtime: &Runtime) -> bool {
    match unsafe { WTSRegisterSessionNotification(window, NOTIFY_FOR_THIS_SESSION) } {
        Ok(()) => return true,
        Err(error) if is_termsrv_not_ready(error.code()) => {}
        Err(_) => return false,
    }
    wait_for_termsrv_ready(runtime);
    for delay_ms in WTS_RETRY_DELAYS_MS {
        if runtime.stopped.load(Ordering::Acquire) {
            return false;
        }
        match unsafe { WTSRegisterSessionNotification(window, NOTIFY_FOR_THIS_SESSION) } {
            Ok(()) => return true,
            Err(error) if is_termsrv_not_ready(error.code()) => {
                let mut remaining = delay_ms;
                while remaining > 0 && !runtime.stopped.load(Ordering::Acquire) {
                    let step = remaining.min(100);
                    thread::sleep(Duration::from_millis(step));
                    remaining -= step;
                }
            }
            Err(_) => return false,
        }
    }
    unsafe { WTSRegisterSessionNotification(window, NOTIFY_FOR_THIS_SESSION) }.is_ok()
}

fn run(runtime: &Arc<Runtime>) {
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
        let context = Arc::as_ptr(runtime) as *const core::ffi::c_void;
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
        let wts_registered = register_wts_with_retry(window, runtime);
        // Targeted suspend/resume notifications work for message-only windows
        // where a plain WM_POWERBROADCAST broadcast would not reach us.
        let power_handle =
            RegisterSuspendResumeNotification(window.into(), DEVICE_NOTIFY_WINDOW_HANDLE).ok();

        if wts_registered && power_handle.is_some() {
            runtime.listener_status(true);
        } else {
            listener_failed(runtime);
        }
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
                    clipboard_changed(runtime, super::clipboard::sequence);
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
    fn failed_observer_closes_gate_and_manual_expiry_is_independent() {
        let (sender, _receiver) = std::sync::mpsc::channel();
        let runtime = Runtime::new(Default::default(), UiSender::new(sender));
        let (tx, rx) = std::sync::mpsc::channel();
        runtime.session_notifications.set(tx).unwrap();
        runtime.listener_status(true);
        assert!(runtime.undo_allowed(0));
        listener_failed(&runtime);
        assert_eq!(rx.try_recv(), Ok(Notification::ListenerFailed));
        assert!(!runtime.undo_allowed(1));
        runtime.set_power_active(true);
        assert!(!runtime.session_active.load(Ordering::Acquire));
        assert!(!runtime.gate_open());
        runtime.set_capture_enabled(false);
        clipboard_changed(&runtime, || panic!("unwatched clipboard read"));
        runtime.watch_manual_paste(Some(9));
        clipboard_changed(&runtime, || Some(9));
        assert!(rx.try_recv().is_err());
        clipboard_changed(&runtime, || Some(10));
        assert_eq!(rx.try_recv(), Ok(Notification::ManualPasteExpired(9)));
        assert_eq!(runtime.manual_paste_watch_seq.load(Ordering::Acquire), 0);
    }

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
        assert_eq!(runtime.session_epoch.load(Ordering::Acquire), 3);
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

    #[test]
    fn recognizes_rpc_invalid_binding_for_termsrv_retry() {
        assert!(is_termsrv_not_ready(RPC_S_INVALID_BINDING));
        assert!(!is_termsrv_not_ready(HRESULT(0x8007_0005u32 as i32)));
    }
}
