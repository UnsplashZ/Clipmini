//! Single-instance mutex and wake-up message.
//!
//! [`acquire`] creates `Local\Clipmini.Singleton`. The first instance owns the
//! mutex and a hidden listener window; later instances broadcast the
//! registered `Clipmini.Open` message and receive `None` so the caller can
//! exit.
//!
//! The listener window runs on its own thread and invokes callbacks there, so
//! callbacks must be short and non-blocking (send an event to the UI thread
//! instead of touching UI objects directly). Messages that arrive before a
//! callback is registered are remembered, and the first
//! [`SingleInstance::on_open`] call runs immediately once.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, LazyLock, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use windows::Win32::Foundation::{
    CloseHandle, ERROR_ALREADY_EXISTS, GetLastError, HINSTANCE, HWND, LPARAM, LRESULT, WPARAM,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::CreateMutexW;
use windows::Win32::UI::WindowsAndMessaging::{
    CREATESTRUCTW, CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GWLP_USERDATA,
    GetMessageW, GetWindowLongPtrW, HWND_BROADCAST, MSG, PostMessageW, PostQuitMessage,
    RegisterClassW, RegisterWindowMessageW, SetWindowLongPtrW, TranslateMessage, WM_CLOSE,
    WM_DESTROY, WM_NCCREATE, WNDCLASSW, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_POPUP,
};
use windows::core::PCWSTR;

const MUTEX_NAME: &str = r"Local\Clipmini.Singleton";
const OPEN_MESSAGE_NAME: &str = "Clipmini.Open";
const WINDOW_CLASS: &str = "Clipmini.SingleInstance";
const WINDOW_TITLE: &str = "Clipmini";

type OpenCallback = Arc<dyn Fn() + Send + Sync>;

/// Guard for the first instance.
///
/// Hold it for the lifetime of the process. Dropping it destroys the listener
/// window and closes the mutex.
#[must_use = "the guard must live for as long as the application runs"]
pub struct SingleInstance {
    mutex: isize,
    window: isize,
    callbacks: Arc<Callbacks>,
    thread: Option<JoinHandle<()>>,
}

impl SingleInstance {
    /// Registers a callback that runs when another Clipmini instance asks this
    /// one to open its history.
    ///
    /// The callback runs on the listener thread, so it must not block or touch
    /// UI state directly (send a `UiEvent` instead). If an open request
    /// arrived before registration, the callback runs immediately.
    pub fn on_open(self: &Arc<Self>, callback: impl Fn() + Send + Sync + 'static) {
        self.callbacks.add(Arc::new(callback));
    }
}

impl Drop for SingleInstance {
    fn drop(&mut self) {
        unsafe {
            let closing = self.window != 0
                && PostMessageW(
                    Some(HWND(self.window as *mut core::ffi::c_void)),
                    WM_CLOSE,
                    WPARAM(0),
                    LPARAM(0),
                )
                .is_ok();
            if closing
                && let Some(listener) = self.thread.take()
                && listener.thread().id() != thread::current().id()
            {
                let _ = listener.join();
            }
            if self.mutex != 0 {
                let _ = CloseHandle(windows::Win32::Foundation::HANDLE(
                    self.mutex as *mut core::ffi::c_void,
                ));
            }
        }
    }
}

/// Acquires the per-user single-instance mutex.
///
/// Returns `Some` guard for the first instance. If another instance is already
/// running, broadcasts `Clipmini.Open` to its hidden listener window and
/// returns `None`; the caller should exit without showing UI.
pub fn acquire() -> Option<SingleInstance> {
    let name = wide(MUTEX_NAME);
    let mutex = unsafe { CreateMutexW(None, false, PCWSTR(name.as_ptr())).ok()? };
    // Read immediately: CreateMutexW is the last call that touches last-error.
    if unsafe { GetLastError() } == ERROR_ALREADY_EXISTS {
        unsafe {
            let _ = CloseHandle(mutex);
        }
        broadcast_open();
        return None;
    }

    let callbacks = Arc::new(Callbacks::default());
    let listener_callbacks = Arc::clone(&callbacks);
    // The listener should only pump messages after the caller accepted the HWND.
    let (sender, receiver) = mpsc::sync_channel(0);
    let listener = thread::Builder::new()
        .name("clipmini-single-instance".into())
        .spawn(move || {
            let Some(window) = create_listener(&listener_callbacks) else {
                return;
            };
            if sender.send(window.0 as isize).is_ok() {
                message_loop();
            } else {
                let _ = unsafe { DestroyWindow(window) };
            }
        });

    match (listener, receiver.recv_timeout(Duration::from_secs(5))) {
        (Ok(listener), Ok(window)) => Some(SingleInstance {
            mutex: mutex.0 as isize,
            window,
            callbacks,
            thread: Some(listener),
        }),
        _ => {
            unsafe {
                let _ = CloseHandle(mutex);
            }
            None
        }
    }
}

fn broadcast_open() {
    let message = open_message();
    if message != 0 {
        unsafe {
            let _ = PostMessageW(Some(HWND_BROADCAST), message, WPARAM(0), LPARAM(0));
        }
    }
}

fn open_message() -> u32 {
    static MESSAGE: LazyLock<u32> = LazyLock::new(|| {
        let name = wide(OPEN_MESSAGE_NAME);
        unsafe { RegisterWindowMessageW(PCWSTR(name.as_ptr())) }
    });
    *MESSAGE
}

fn create_listener(callbacks: &Arc<Callbacks>) -> Option<HWND> {
    unsafe {
        let module = GetModuleHandleW(PCWSTR::null()).ok()?;
        let hinstance = HINSTANCE::from(module);
        let class_name = wide(WINDOW_CLASS);
        let title = wide(WINDOW_TITLE);
        let window_class = WNDCLASSW {
            lpfnWndProc: Some(listener_proc),
            hInstance: hinstance,
            lpszClassName: PCWSTR(class_name.as_ptr()),
            ..Default::default()
        };
        // Ignore ERROR_CLASS_ALREADY_EXISTS on a repeated acquire.
        let _ = RegisterClassW(&window_class);
        CreateWindowExW(
            WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
            PCWSTR(class_name.as_ptr()),
            PCWSTR(title.as_ptr()),
            WS_POPUP,
            0,
            0,
            0,
            0,
            // A top-level (but never shown) window is required: message-only
            // windows are excluded from HWND_BROADCAST.
            None,
            None,
            Some(hinstance),
            Some(Arc::as_ptr(callbacks) as *const core::ffi::c_void),
        )
        .ok()
    }
}

fn message_loop() {
    let mut message = MSG::default();
    unsafe {
        while GetMessageW(&mut message, None, 0, 0).0 > 0 {
            let _ = TranslateMessage(&message);
            DispatchMessageW(&message);
        }
    }
}

unsafe extern "system" fn listener_proc(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    unsafe {
        if message == WM_NCCREATE {
            let create = &*(lparam.0 as *const CREATESTRUCTW);
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, create.lpCreateParams as isize);
        } else if message == open_message() {
            let context = GetWindowLongPtrW(hwnd, GWLP_USERDATA);
            if context != 0 {
                let callbacks = &*(context as *const Callbacks);
                callbacks.invoke();
            }
            return LRESULT(0);
        } else if message == WM_CLOSE {
            let _ = DestroyWindow(hwnd);
            return LRESULT(0);
        } else if message == WM_DESTROY {
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
            PostQuitMessage(0);
            return LRESULT(0);
        }
        DefWindowProcW(hwnd, message, wparam, lparam)
    }
}

#[derive(Default)]
struct Callbacks {
    handlers: Mutex<Vec<OpenCallback>>,
    pending: AtomicBool,
}

impl Callbacks {
    fn add(&self, callback: OpenCallback) {
        let run_now = {
            let mut handlers = self
                .handlers
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            handlers.push(callback);
            self.pending.swap(false, Ordering::SeqCst)
        };
        if run_now {
            self.invoke();
        }
    }

    fn invoke(&self) {
        let handlers = {
            let handlers = self
                .handlers
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            if handlers.is_empty() {
                self.pending.store(true, Ordering::SeqCst);
                return;
            }
            handlers.clone()
        };
        for handler in handlers {
            handler();
        }
    }
}

fn wide(value: &str) -> Vec<u16> {
    value.encode_utf16().chain(Some(0)).collect()
}
