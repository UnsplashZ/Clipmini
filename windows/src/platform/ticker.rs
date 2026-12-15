//! Hidden message-only window driving the UI event pump.

use std::sync::Once;
use std::time::Duration;

use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};

use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, KillTimer, PostMessageW,
    RegisterClassW, SetTimer, TranslateMessage, WM_APP, WM_TIMER, WNDCLASSW, WS_EX_TOOLWINDOW,
    WS_OVERLAPPED,
};
use windows::core::PCWSTR;

type TickCallback = Box<dyn FnMut()>;

static REGISTER: Once = Once::new();
static WAKE_HWND: AtomicIsize = AtomicIsize::new(0);
static WAKE_PENDING: AtomicBool = AtomicBool::new(false);
const WM_WAKE: u32 = WM_APP + 1;

/// Wakes the event pump from any thread. Safe before the ticker exists: the
/// regular timer will drain events once it starts.
pub fn wake() {
    let hwnd = WAKE_HWND.load(Ordering::SeqCst);
    if hwnd == 0 || WAKE_PENDING.swap(true, Ordering::SeqCst) {
        return;
    }
    let posted = unsafe {
        PostMessageW(
            Some(HWND(hwnd as *mut core::ffi::c_void)),
            WM_WAKE,
            WPARAM(0),
            LPARAM(0),
        )
        .is_ok()
    };
    if !posted {
        WAKE_PENDING.store(false, Ordering::SeqCst);
    }
}

pub struct Ticker {
    hwnd: HWND,
}

impl Ticker {
    pub fn new(interval: Duration, callback: impl FnMut() + 'static) -> Option<Self> {
        unsafe {
            let instance = GetModuleHandleW(None).ok()?;
            REGISTER.call_once(|| {
                let class = WNDCLASSW {
                    lpfnWndProc: Some(wnd_proc),
                    hInstance: instance.into(),
                    lpszClassName: PCWSTR(NAME.as_ptr()),
                    ..Default::default()
                };
                RegisterClassW(&class);
            });
            let Ok(hwnd) = CreateWindowExW(
                WS_EX_TOOLWINDOW,
                PCWSTR(NAME.as_ptr()),
                PCWSTR(NAME.as_ptr()),
                WS_OVERLAPPED,
                0,
                0,
                0,
                0,
                None,
                None,
                Some(instance.into()),
                None,
            ) else {
                return None;
            };
            if hwnd.0.is_null() {
                return None;
            }
            let boxed: Box<TickCallback> = Box::new(Box::new(callback) as TickCallback);
            let callback: *mut TickCallback = Box::into_raw(boxed);
            windows::Win32::UI::WindowsAndMessaging::SetWindowLongPtrW(
                hwnd,
                windows::Win32::UI::WindowsAndMessaging::GWLP_USERDATA,
                callback as isize,
            );
            SetTimer(Some(hwnd), 1, interval.as_millis().max(10) as u32, None);
            WAKE_HWND.store(hwnd.0 as isize, Ordering::SeqCst);
            Some(Self { hwnd })
        }
    }
}

impl Drop for Ticker {
    fn drop(&mut self) {
        unsafe {
            if WAKE_HWND.swap(0, Ordering::SeqCst) == self.hwnd.0 as isize {
                WAKE_PENDING.store(false, Ordering::SeqCst);
            }
            KillTimer(Some(self.hwnd), 1);
            let ptr = windows::Win32::UI::WindowsAndMessaging::GetWindowLongPtrW(
                self.hwnd,
                windows::Win32::UI::WindowsAndMessaging::GWLP_USERDATA,
            ) as *mut TickCallback;
            if !ptr.is_null() {
                drop(Box::from_raw(ptr));
            }
            DestroyWindow(self.hwnd);
        }
    }
}

unsafe extern "system" fn wnd_proc(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    unsafe {
        if message == WM_TIMER || message == WM_WAKE {
            if message == WM_WAKE {
                WAKE_PENDING.store(false, Ordering::SeqCst);
            }
            let ptr = unsafe {
                windows::Win32::UI::WindowsAndMessaging::GetWindowLongPtrW(
                    hwnd,
                    windows::Win32::UI::WindowsAndMessaging::GWLP_USERDATA,
                )
            } as *mut TickCallback;
            if !ptr.is_null() {
                unsafe { (*ptr)() };
            }
            return LRESULT(0);
        }
        unsafe { DefWindowProcW(hwnd, message, wparam, lparam) }
    }
}

const NAME: [u16; 22] = [
    b'C' as u16,
    b'l' as u16,
    b'i' as u16,
    b'p' as u16,
    b'm' as u16,
    b'i' as u16,
    b'n' as u16,
    b'i' as u16,
    b'T' as u16,
    b'i' as u16,
    b'c' as u16,
    b'k' as u16,
    0,
    0,
    0,
    0,
    0,
    0,
    0,
    0,
    0,
    0,
];

// Message loop helpers are only used by the updater/driver thread if one is
// introduced; keeping the imports explicit avoids a hidden dependency.
#[allow(dead_code)]
fn pump_once() {
    unsafe {
        let mut message = std::mem::zeroed();
        if windows::Win32::UI::WindowsAndMessaging::PeekMessageW(
            &mut message,
            None,
            0,
            0,
            windows::Win32::UI::WindowsAndMessaging::PM_REMOVE,
        )
        .as_bool()
        {
            let _ = TranslateMessage(&message);
            DispatchMessageW(&message);
        }
    }
}
