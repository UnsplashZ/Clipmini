//! Panel-wide accelerators, outside-click dismissal and IME-safe navigation.
//!
//! Enter, Escape, arrows, Delete and plain Space stay in the XAML key handler
//! so an open IME composition keeps them. Windows' TextBox consumes some
//! Ctrl+key accelerators before routed handlers see them, so a low-level hook
//! scoped to the foreground panel swallows only Ctrl combinations. It never
//! touches Enter/Space/arrows and never sees an IME candidate selection.

use std::sync::Mutex;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicIsize, AtomicU64, Ordering};
use std::time::Duration;

use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, VK_CONTROL, VK_LBUTTON, VK_LWIN, VK_MENU, VK_RWIN, VK_SHIFT,
};
use windows::Win32::UI::Shell::{DefSubclassProc, SetWindowSubclass};
use windows::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, GetCursorPos, GetForegroundWindow, GetMessageW, GetWindowRect, HHOOK, IsWindow,
    KBDLLHOOKSTRUCT, MSG, PostMessageW, STYLESTRUCT, SWP_NOACTIVATE, SWP_NOSIZE, SWP_NOZORDER,
    SetWindowPos, SetWindowsHookExW, UnhookWindowsHookEx, WH_KEYBOARD_LL, WM_ACTIVATE, WM_APP,
    WM_EXITSIZEMOVE, WM_KEYDOWN, WM_STYLECHANGING, WM_SYSKEYDOWN,
};
use windows::Win32::UI::WindowsAndMessaging::{
    GWL_EXSTYLE, WS_EX_APPWINDOW, WS_EX_NOREDIRECTIONBITMAP, WS_EX_TOOLWINDOW,
};

use crate::events::{PanelKey, UiEvent, UiSender};

static SENDER: Mutex<Option<UiSender>> = Mutex::new(None);
static PANEL_HWND: AtomicIsize = AtomicIsize::new(0);
static HOOK: AtomicIsize = AtomicIsize::new(0);

const WM_PANEL_DRAG_MOVE: u32 = WM_APP + 0x41;
const WM_PANEL_DRAG_END: u32 = WM_APP + 0x42;
static DRAG_GENERATION: AtomicU64 = AtomicU64::new(0);

/// Begins a press-hold window drag from the routed PointerPressed handler.
/// A short-lived worker polls the cursor and posts moves to the UI thread, so
/// capture changes inside WinUI cannot interrupt a gesture.
pub fn begin_drag(hwnd: isize) {
    let hwnd = crate::platform::process::root_hwnd(hwnd);
    if hwnd == 0 {
        return;
    }
    let mut cursor = POINT::default();
    let mut rect = RECT::default();
    unsafe {
        if GetCursorPos(&mut cursor).is_err()
            || GetWindowRect(HWND(hwnd as *mut _), &mut rect).is_err()
        {
            return;
        }
    }
    let generation = DRAG_GENERATION.fetch_add(1, Ordering::SeqCst) + 1;
    let start_cursor = cursor;
    let start_x = rect.left;
    let start_y = rect.top;
    let _ = std::thread::Builder::new()
        .name("clipmini-panel-drag".into())
        .spawn(move || {
            let window = HWND(hwnd as *mut _);
            let mut last = (i32::MIN, i32::MIN);
            loop {
                if DRAG_GENERATION.load(Ordering::SeqCst) != generation {
                    return;
                }
                let down = unsafe { GetAsyncKeyState(VK_LBUTTON.0 as i32) as u16 & 0x8000 != 0 };
                if !down {
                    break;
                }
                let mut cursor = POINT::default();
                if unsafe { GetCursorPos(&mut cursor) }.is_ok() {
                    let x = start_x + (cursor.x - start_cursor.x);
                    let y = start_y + (cursor.y - start_cursor.y);
                    if (x, y) != last {
                        last = (x, y);
                        let _ = unsafe {
                            PostMessageW(
                                Some(window),
                                WM_PANEL_DRAG_MOVE,
                                WPARAM(x as usize),
                                LPARAM(y as isize),
                            )
                        };
                    }
                }
                std::thread::sleep(Duration::from_millis(8));
            }
            if DRAG_GENERATION.load(Ordering::SeqCst) == generation {
                let _ =
                    unsafe { PostMessageW(Some(window), WM_PANEL_DRAG_END, WPARAM(0), LPARAM(0)) };
            }
        });
}

fn notify_panel_moved(hwnd: HWND) {
    let mut rect = RECT::default();
    if unsafe { GetWindowRect(hwnd, &mut rect) }.is_ok()
        && let Some(sender) = SENDER
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .as_ref()
    {
        let _ = sender.send(UiEvent::PanelMoved {
            x: rect.left,
            y: rect.top,
        });
    }
}

pub fn uninstall() {
    let raw = HOOK.swap(0, Ordering::SeqCst);
    if raw != 0 {
        unsafe {
            let _ = UnhookWindowsHookEx(HHOOK(raw as *mut core::ffi::c_void));
        }
    }
}

pub fn install(sender: UiSender) {
    *SENDER.lock().unwrap_or_else(|error| error.into_inner()) = Some(sender);
    static STARTED: OnceLock<()> = OnceLock::new();
    STARTED.get_or_init(|| {
        let _ = std::thread::Builder::new()
            .name("clipmini-panel-keys".into())
            .spawn(|| unsafe {
                let hook = SetWindowsHookExW(WH_KEYBOARD_LL, Some(hook_proc), None, 0);
                if let Ok(hook) = hook {
                    HOOK.store(hook.0 as isize, Ordering::SeqCst);
                    let mut message = MSG::default();
                    while GetMessageW(&mut message, None, 0, 0).0 > 0 {}
                }
            });
    });
}

pub fn attach(hwnd: isize) {
    let hwnd = crate::platform::process::root_hwnd(hwnd);
    PANEL_HWND.store(hwnd, Ordering::SeqCst);
    if hwnd == 0 {
        return;
    }
    unsafe {
        let _ = SetWindowSubclass(HWND(hwnd as *mut _), Some(panel_proc), 0x50414E4C, 0);
    }
}

extern "system" fn panel_proc(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
    _id: usize,
    _data: usize,
) -> LRESULT {
    if message == WM_PANEL_DRAG_MOVE {
        let x = wparam.0 as i32;
        let y = lparam.0 as i32;
        unsafe {
            let _ = SetWindowPos(
                hwnd,
                None,
                x,
                y,
                0,
                0,
                SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
            );
        }
        return LRESULT(0);
    }
    if message == WM_PANEL_DRAG_END {
        notify_panel_moved(hwnd);
        return LRESULT(0);
    }
    if message == WM_EXITSIZEMOVE {
        notify_panel_moved(hwnd);
    }
    if message == WM_STYLECHANGING && wparam.0 as i32 == GWL_EXSTYLE.0 {
        // Reactor rewrites window styles when it shows and activates windows.
        // Keep the panel a tool window so Windows never adds a taskbar button.
        let styles = unsafe { &mut *(lparam.0 as *mut STYLESTRUCT) };
        styles.styleNew |= WS_EX_TOOLWINDOW.0 | WS_EX_NOREDIRECTIONBITMAP.0;
        styles.styleNew &= !WS_EX_APPWINDOW.0;
    }
    if message == WM_ACTIVATE
        && (wparam.0 as u32 & 0xffff) == 0
        && let Some(sender) = SENDER
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .as_ref()
    {
        let _ = sender.send(UiEvent::PanelDeactivated);
    }
    unsafe { DefSubclassProc(hwnd, message, wparam, lparam) }
}

unsafe extern "system" fn hook_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    unsafe {
        if code >= 0 && (wparam.0 as u32 == WM_KEYDOWN || wparam.0 as u32 == WM_SYSKEYDOWN) {
            let panel = PANEL_HWND.load(Ordering::SeqCst);
            let foreground = GetForegroundWindow().0 as isize;
            if panel != 0
                && foreground == panel
                && IsWindow(Some(HWND(panel as *mut core::ffi::c_void))).as_bool()
            {
                // Low-level hook runs on its own non-GUI thread; GetAsyncKeyState
                // reads the real hardware modifier state rather than a thread queue.
                let shift = (GetAsyncKeyState(VK_SHIFT.0 as i32) as u16 & 0x8000) != 0;
                let ctrl = (GetAsyncKeyState(VK_CONTROL.0 as i32) as u16 & 0x8000) != 0;
                let alt = (GetAsyncKeyState(VK_MENU.0 as i32) as u16 & 0x8000) != 0;
                let win = (GetAsyncKeyState(VK_LWIN.0 as i32) as u16 & 0x8000) != 0
                    || (GetAsyncKeyState(VK_RWIN.0 as i32) as u16 & 0x8000) != 0;
                if ctrl && !alt && !win {
                    let key = (*(lparam.0 as *const KBDLLHOOKSTRUCT)).vkCode;
                    // Leave Ctrl+C unhandled at the hook level so TextBox and
                    // ContentDialog text selection keep standard clipboard copy.
                    let event = match key {
                        0x31..=0x39 => Some(PanelKey::Digit((key - 0x30) as u8, shift)),
                        0x30 => Some(PanelKey::Digit(10, shift)),
                        0x46 => Some(PanelKey::Filters),
                        0x4B => Some(PanelKey::Actions),
                        0x59 => Some(PanelKey::QuickLook),
                        0xBC => Some(PanelKey::Settings),
                        _ => None,
                    };
                    if let Some(event) = event {
                        if let Some(sender) = SENDER
                            .lock()
                            .unwrap_or_else(|error| error.into_inner())
                            .as_ref()
                        {
                            let _ = sender.send(UiEvent::PanelKey(event));
                        }
                        return LRESULT(1);
                    }
                }
            }
        }
        CallNextHookEx(None, code, wparam, lparam)
    }
}
