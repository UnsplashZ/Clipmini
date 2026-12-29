//! Hidden message-only window driving the UI event pump.

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::Once;
use std::time::Duration;

use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};

use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, GWLP_USERDATA, GetWindowLongPtrW, KillTimer,
    PostMessageW, RegisterClassW, SetTimer, SetWindowLongPtrW, WM_APP, WM_TIMER, WNDCLASSW,
    WS_EX_TOOLWINDOW, WS_OVERLAPPED,
};
use windows::core::PCWSTR;

type TickCallback = Rc<RefCell<dyn FnMut()>>;

static REGISTER: Once = Once::new();
static WAKE_HWND: AtomicIsize = AtomicIsize::new(0);
static WAKE_PENDING: AtomicBool = AtomicBool::new(false);
static REWAKE_NEEDED: AtomicBool = AtomicBool::new(false);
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
    // Stable address for GWLP_USERDATA even as the ticker itself moves.
    _callback: Box<TickCallback>,
    interval: Duration,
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
            let callback: Box<TickCallback> = Box::new(Rc::new(RefCell::new(callback)));
            let ptr = callback.as_ref() as *const TickCallback as isize;
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, ptr);
            if GetWindowLongPtrW(hwnd, GWLP_USERDATA) != ptr {
                let _ = DestroyWindow(hwnd);
                return None;
            }
            let mut ticker = Self {
                hwnd,
                _callback: callback,
                interval: Duration::ZERO,
            };
            ticker.set_interval(interval);
            if ticker.interval.is_zero() {
                return None;
            }
            WAKE_HWND.store(hwnd.0 as isize, Ordering::SeqCst);
            Some(ticker)
        }
    }

    pub fn set_interval(&mut self, interval: Duration) {
        if self.interval == interval {
            return;
        }
        let millis = interval.as_millis().clamp(10, i32::MAX as u128) as u32;
        if unsafe { SetTimer(Some(self.hwnd), 1, millis, None) } != 0 {
            self.interval = interval;
        }
    }
}

impl Drop for Ticker {
    fn drop(&mut self) {
        unsafe {
            if WAKE_HWND
                .compare_exchange(self.hwnd.0 as isize, 0, Ordering::SeqCst, Ordering::SeqCst)
                .is_ok()
            {
                WAKE_PENDING.store(false, Ordering::SeqCst);
                REWAKE_NEEDED.store(false, Ordering::SeqCst);
            }
            let _ = KillTimer(Some(self.hwnd), 1);
            SetWindowLongPtrW(self.hwnd, GWLP_USERDATA, 0);
            let _ = DestroyWindow(self.hwnd);
        }
    }
}

unsafe extern "system" fn wnd_proc(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if message == WM_TIMER || message == WM_WAKE {
        if message == WM_WAKE {
            WAKE_PENDING.store(false, Ordering::SeqCst);
        }
        let ptr = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *const TickCallback;
        if !ptr.is_null() {
            // A modal message pump can dispatch another tick or drop the ticker.
            let callback = unsafe { Rc::clone(&*ptr) };
            if let Ok(mut tick) = callback.try_borrow_mut() {
                tick();
                drop(tick);
                if REWAKE_NEEDED.swap(false, Ordering::SeqCst) {
                    wake();
                }
            } else {
                REWAKE_NEEDED.store(true, Ordering::SeqCst);
            }
        }
        return LRESULT(0);
    }
    unsafe { DefWindowProcW(hwnd, message, wparam, lparam) }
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
