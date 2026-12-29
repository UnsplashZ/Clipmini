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
    CloseHandle, ERROR_ACCESS_DENIED, ERROR_ALREADY_EXISTS, GetLastError, HINSTANCE, HWND, LPARAM,
    LRESULT, WPARAM,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::CreateMutexW;
use windows::Win32::UI::WindowsAndMessaging::{
    CREATESTRUCTW, ChangeWindowMessageFilterEx, CreateWindowExW, DefWindowProcW, DestroyWindow,
    DispatchMessageW, GWLP_USERDATA, GetMessageW, GetWindowLongPtrW, HWND_BROADCAST, MSG,
    MSGFLT_ALLOW, PostMessageW, PostQuitMessage, RegisterClassW, RegisterWindowMessageW,
    SetWindowLongPtrW, TranslateMessage, WM_CLOSE, WM_DESTROY, WM_NCCREATE, WNDCLASSW,
    WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_POPUP,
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
    data_lock: Option<std::fs::File>,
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

#[must_use]
pub enum InstanceResult {
    Acquired(SingleInstance),
    AlreadyRunningOtherSession,
    ReadOnlyDataDir(SingleInstance),
    AlreadyRunningHere,
    Unavailable,
}

enum LockError {
    Conflict,
    ReadOnly,
    Other,
}

fn lock_directory(dir: &std::path::Path) -> Result<std::fs::File, LockError> {
    use std::os::windows::io::FromRawHandle;
    use windows::Win32::Foundation::{
        ERROR_ACCESS_DENIED, ERROR_SHARING_VIOLATION, ERROR_WRITE_PROTECT, GENERIC_WRITE,
    };
    use windows::Win32::Storage::FileSystem::{
        CreateFileW, FILE_ATTRIBUTE_NORMAL, FILE_SHARE_MODE, OPEN_ALWAYS,
    };
    std::fs::create_dir_all(dir).map_err(|e| match e.kind() {
        std::io::ErrorKind::PermissionDenied | std::io::ErrorKind::ReadOnlyFilesystem => {
            LockError::ReadOnly
        }
        _ => LockError::Other,
    })?;
    let path = windows::core::HSTRING::from(dir.join(".instance.lock").as_os_str());
    unsafe {
        let handle = CreateFileW(
            &path,
            GENERIC_WRITE.0,
            FILE_SHARE_MODE(0),
            None,
            OPEN_ALWAYS,
            FILE_ATTRIBUTE_NORMAL,
            None,
        )
        .map_err(|error| {
            let code = error.code();
            if code == ERROR_SHARING_VIOLATION.to_hresult() {
                LockError::Conflict
            } else if code == ERROR_ACCESS_DENIED.to_hresult()
                || code == ERROR_WRITE_PROTECT.to_hresult()
            {
                LockError::ReadOnly
            } else {
                LockError::Other
            }
        })?;
        Ok(std::fs::File::from_raw_handle(handle.0))
    }
}

/// WTS provides the session and account SID in one snapshot, including
/// pre-lock versions of Clipmini. Do not compare user display names.
fn is_other_instance(
    session: u32,
    current: u32,
    name: &str,
    same_account: impl FnOnce() -> bool,
) -> bool {
    session != current && name.eq_ignore_ascii_case("clipmini.exe") && same_account()
}

fn same_user_sid(other_is_null: bool, equal: impl FnOnce() -> bool) -> bool {
    !other_is_null && equal()
}

fn other_session_running() -> Option<bool> {
    use windows::Win32::Security::EqualSid;
    use windows::Win32::System::RemoteDesktop::{WTSEnumerateProcessesW, WTSFreeMemory};
    let mut data = std::ptr::null_mut();
    let mut count = 0;
    unsafe {
        WTSEnumerateProcessesW(None, 0, 1, &mut data, &mut count).ok()?;
        if data.is_null() {
            return None;
        }
        let processes = std::slice::from_raw_parts(data, count as usize);
        let result = processes
            .iter()
            .find(|p| p.ProcessId == std::process::id() && !p.pUserSid.0.is_null())
            .map(|current| {
                processes.iter().any(|p| {
                    p.SessionId != current.SessionId
                        && !p.pProcessName.is_null()
                        && p.pProcessName.to_string().is_ok_and(|name| {
                            is_other_instance(p.SessionId, current.SessionId, &name, || {
                                same_user_sid(p.pUserSid.0.is_null(), || {
                                    EqualSid(p.pUserSid, current.pUserSid).is_ok()
                                })
                            })
                        })
                })
            });
        WTSFreeMemory(data.cast());
        result
    }
}

fn should_reject_other_session(result: Option<bool>) -> bool {
    result == Some(true)
}

pub fn acquire_checked() -> InstanceResult {
    let mut instance = match acquire_local() {
        Ok(Some(instance)) => instance,
        Ok(None) => return InstanceResult::AlreadyRunningHere,
        Err(()) => return InstanceResult::Unavailable,
    };
    // Fall back to the directory lock when WTSEnumerateProcessesW is
    // unavailable (for example when TermService is disabled).
    if should_reject_other_session(other_session_running()) {
        return InstanceResult::AlreadyRunningOtherSession;
    }
    let Some(dir) = super::storage::data_dir() else {
        return InstanceResult::Unavailable;
    };
    match lock_directory(&dir) {
        Ok(file) => {
            instance.data_lock = Some(file);
            InstanceResult::Acquired(instance)
        }
        Err(LockError::Conflict) => InstanceResult::AlreadyRunningOtherSession,
        Err(LockError::ReadOnly) => InstanceResult::ReadOnlyDataDir(instance),
        Err(LockError::Other) => InstanceResult::Unavailable,
    }
}

/// Acquires the per-user single-instance mutex.
///
/// Returns `Some` guard for the first instance. If another instance is already
/// running, broadcasts `Clipmini.Open` to its hidden listener window and
/// returns `None`; the caller should exit without showing UI.
fn acquire_local() -> Result<Option<SingleInstance>, ()> {
    let name = wide(MUTEX_NAME);
    let mutex = match unsafe { CreateMutexW(None, false, PCWSTR(name.as_ptr())) } {
        Ok(mutex) => mutex,
        Err(error) if error.code() == ERROR_ACCESS_DENIED.to_hresult() => {
            broadcast_open();
            return Ok(None);
        }
        Err(_) => return Err(()),
    };
    // Read immediately: CreateMutexW is the last call that touches last-error.
    if unsafe { GetLastError() } == ERROR_ALREADY_EXISTS {
        unsafe {
            let _ = CloseHandle(mutex);
        }
        broadcast_open();
        return Ok(None);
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
        (Ok(listener), Ok(window)) => Ok(Some(SingleInstance {
            data_lock: None,
            mutex: mutex.0 as isize,
            window,
            callbacks,
            thread: Some(listener),
        })),
        _ => {
            unsafe {
                let _ = CloseHandle(mutex);
            }
            Err(())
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
        let hwnd = CreateWindowExW(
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
        .ok()?;
        let msg = open_message();
        if msg != 0 {
            let _ = ChangeWindowMessageFilterEx(hwnd, msg, MSGFLT_ALLOW, None);
        }
        Some(hwnd)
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

#[test]
fn exclusive_lock_is_released_by_its_guard() {
    let dir = std::env::temp_dir().join(format!("clipmini-lock-{}", getrandom::u64().unwrap()));
    let lock = lock_directory(&dir).ok().unwrap();
    assert!(matches!(lock_directory(&dir), Err(LockError::Conflict)));
    assert!(!super::storage::inspect_storage_files(&dir).has_data());
    drop(lock);
    drop(lock_directory(&dir).ok().unwrap());
    std::fs::remove_file(dir.join(".instance.lock")).unwrap();
    std::fs::remove_dir(dir).unwrap();
}

#[test]
fn null_sid_is_not_treated_as_same_user_and_wts_failure_falls_back() {
    assert!(!same_user_sid(true, || panic!("must not call EqualSid")));
    assert!(same_user_sid(false, || true));
    assert!(!same_user_sid(false, || false));
    assert!(should_reject_other_session(Some(true)));
    assert!(!should_reject_other_session(Some(false)));
    assert!(!should_reject_other_session(None));
}

#[test]
fn old_instances_require_matching_account_name_and_a_different_session() {
    assert!(is_other_instance(2, 1, "Clipmini.EXE", || true));
    assert!(!is_other_instance(2, 1, "clipmini.exe", || false));
    assert!(!is_other_instance(1, 1, "clipmini.exe", || panic!(
        "same session"
    )));
    assert!(!is_other_instance(2, 1, "clipmini-updater.exe", || panic!(
        "unrelated executable"
    )));
}
