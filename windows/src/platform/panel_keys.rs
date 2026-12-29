//! Panel-wide accelerators, outside-click dismissal and IME-safe navigation.
//!
//! Enter, Escape, arrows, Delete and plain Space stay in the XAML key handler
//! so an open IME composition keeps them. Windows' TextBox consumes some
//! Ctrl+key accelerators before routed handlers see them, so a low-level hook
//! scoped to the foreground panel swallows only Ctrl combinations. It never
//! touches Enter/Space/arrows and never sees an IME candidate selection.

use std::cell::Cell;
use std::sync::atomic::{AtomicBool, AtomicIsize, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::Accessibility::{HWINEVENTHOOK, SetWinEventHook, UnhookWinEvent};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, VK_CONTROL, VK_LWIN, VK_MENU, VK_RWIN, VK_SHIFT,
};
use windows::Win32::UI::Shell::{DefSubclassProc, RemoveWindowSubclass, SetWindowSubclass};
use windows::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, EVENT_SYSTEM_MENUPOPUPEND, EVENT_SYSTEM_MENUPOPUPSTART, GetCursorPos,
    GetForegroundWindow, GetMessageW, GetWindowRect, IsWindow, KBDLLHOOKSTRUCT, MSG, PM_NOREMOVE,
    PeekMessageW, PostMessageW, PostThreadMessageW, STYLESTRUCT, SW_HIDE, SWP_NOACTIVATE,
    SWP_NOSIZE, SWP_NOZORDER, SetWindowPos, SetWindowsHookExW, ShowWindow, UnhookWindowsHookEx,
    WH_KEYBOARD_LL, WINEVENT_OUTOFCONTEXT, WM_ACTIVATE, WM_APP, WM_EXITSIZEMOVE,
    WM_IME_ENDCOMPOSITION, WM_IME_STARTCOMPOSITION, WM_KEYDOWN, WM_KEYUP, WM_NCDESTROY, WM_QUIT,
    WM_STYLECHANGING, WM_SYSKEYDOWN, WM_SYSKEYUP,
};
use windows::Win32::UI::WindowsAndMessaging::{
    GWL_EXSTYLE, WS_EX_APPWINDOW, WS_EX_NOREDIRECTIONBITMAP, WS_EX_TOOLWINDOW,
};

use crate::events::{PanelKey, UiEvent, UiSender};

static SENDER: Mutex<Option<UiSender>> = Mutex::new(None);

#[derive(Clone, Debug, Default)]
pub struct PanelKeySnapshot {
    pub panel_generation: u64,
    pub list_generation: u64,
    pub checked_generation: u64,
    pub rows_ready: bool,
    /// Slots in display order, Ctrl+1 through Ctrl+0.
    pub numbered_ids: [Option<i64>; 10],
    pub selected_id: Option<i64>,
    pub checked_ids: Arc<[i64]>,
}

#[derive(Clone, Debug)]
pub struct FrozenPanelKey {
    pub key: PanelKey,
    pub snapshot: Arc<PanelKeySnapshot>,
    /// None for a batch action, which uses snapshot.checked_ids as a whole.
    pub row_id: Option<i64>,
}

type KeySink = Arc<dyn Fn(FrozenPanelKey) -> bool + Send + Sync>;
static KEY_SINK: Mutex<Option<KeySink>> = Mutex::new(None);
static SNAPSHOT: Mutex<Option<Arc<PanelKeySnapshot>>> = Mutex::new(None);

pub fn set_snapshot(snapshot: PanelKeySnapshot) {
    let snapshot = Arc::new(snapshot);
    let mut slot = SNAPSHOT.lock().unwrap_or_else(|e| e.into_inner());
    if current(snapshot.panel_generation) {
        rows_ready(snapshot.rows_ready);
        *slot = Some(snapshot);
    }
}

fn freeze(
    key: PanelKey,
    generation: u64,
    snapshot: Arc<PanelKeySnapshot>,
    ready: bool,
) -> Option<FrozenPanelKey> {
    if snapshot.panel_generation != generation {
        return None;
    }
    let row_id = match key {
        PanelKey::Actions if snapshot.checked_ids.len() >= 2 => None,
        _ if !ready || !snapshot.rows_ready => return None,
        PanelKey::Digit(n @ 1..=10, _) if snapshot.checked_ids.is_empty() => {
            Some(snapshot.numbered_ids[usize::from(n - 1)]?)
        }
        PanelKey::QuickLook | PanelKey::Actions => Some(snapshot.selected_id?),
        _ => return None,
    };
    Some(FrozenPanelKey {
        key,
        snapshot,
        row_id,
    })
}

fn dispatch_key(generation: u64, key: PanelKey, panel: isize) -> bool {
    // Only read lock-free atomics from the WH_KEYBOARD_LL hook thread; never
    // call cross-thread IMM or desktop-wide EnumWindows here.
    let snapshot = SNAPSHOT.lock().unwrap_or_else(|e| e.into_inner()).clone();
    let ready = can_use_rows();
    if composing(panel) || menu_active() || !current(generation) {
        return false;
    }
    let sink = KEY_SINK.lock().unwrap_or_else(|e| e.into_inner()).clone();
    if let Some(sink) = sink
        && matches!(
            key,
            PanelKey::Digit(..) | PanelKey::QuickLook | PanelKey::Actions
        )
    {
        // Never reinterpret an unavailable or stale target as a legacy index.
        return snapshot
            .and_then(|s| freeze(key, generation, s, ready))
            .is_none_or(|event| sink(event));
    }
    (matches!(key, PanelKey::Digit(..)) && !ready)
        || SENDER
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .is_some_and(|sender| sender.send(UiEvent::PanelKey { generation, key }))
}

static PANEL_HWND: AtomicIsize = AtomicIsize::new(0);
static GENERATION: AtomicU64 = AtomicU64::new(0);
static DEACTIVATED: AtomicBool = AtomicBool::new(false);
static DETAILS_OPEN: AtomicBool = AtomicBool::new(false);
static ROWS_READY: AtomicBool = AtomicBool::new(true);
static COMPOSING: AtomicBool = AtomicBool::new(false);
static MENU_ACTIVE: AtomicBool = AtomicBool::new(false);
static MENU_HOOK: AtomicIsize = AtomicIsize::new(0);
static MENU_HOOK_THREAD: AtomicU32 = AtomicU32::new(0);
const SUBCLASS_ID: usize = 0x50414E4C;
static HOOK_THREAD: AtomicU32 = AtomicU32::new(0);
static STOP_HOOK: AtomicBool = AtomicBool::new(false);

const WM_PANEL_DRAG_MOVE: u32 = WM_APP + 0x41;
const WM_PANEL_DRAG_END: u32 = WM_APP + 0x42;
static DRAG_GENERATION: AtomicU64 = AtomicU64::new(0);

thread_local! {
    static READY: Cell<Option<Instant>> = const { Cell::new(None) };
}

pub fn panel_hwnd() -> isize {
    PANEL_HWND.load(Ordering::SeqCst)
}

pub fn set_menu_active(active: bool) {
    MENU_ACTIVE.store(active, Ordering::SeqCst);
}

pub fn menu_active() -> bool {
    MENU_ACTIVE.load(Ordering::SeqCst)
}

pub fn mark_panel_opened(generation: u64) {
    rows_ready(false);
    DEACTIVATED.store(false, Ordering::SeqCst);
    set_details(false);
    COMPOSING.store(false, Ordering::SeqCst);
    MENU_ACTIVE.store(false, Ordering::SeqCst);
    GENERATION.store(generation, Ordering::SeqCst);
}

pub fn rows_ready(value: bool) {
    ROWS_READY.store(value, Ordering::SeqCst);
}

pub fn can_use_rows() -> bool {
    ROWS_READY.load(Ordering::SeqCst)
}

pub fn composing(hwnd: isize) -> bool {
    // Only read the atomic updated by WM_IME_START/ENDCOMPOSITION on the UI
    // thread so callers on the WH_KEYBOARD_LL thread never cross-thread IME.
    hwnd != 0 && hwnd == PANEL_HWND.load(Ordering::SeqCst) && COMPOSING.load(Ordering::SeqCst)
}

pub fn ime_owns_key(hwnd: isize, event: windows_reactor::KeyEventInfo) -> bool {
    const VK_PROCESSKEY: windows_reactor::VirtualKey = windows_reactor::VirtualKey(0xE5);
    event.key == VK_PROCESSKEY
        || event.original_key == VK_PROCESSKEY
        || composing(hwnd)
        || crate::platform::process::ime_composing(hwnd)
}

pub fn set_details(open: bool) {
    DETAILS_OPEN.store(open, Ordering::SeqCst);
}

pub fn ready_for() -> Option<Duration> {
    READY.get().map(|start| start.elapsed())
}

pub fn current(generation: u64) -> bool {
    generation != 0 && GENERATION.load(Ordering::SeqCst) == generation
}

pub fn can_focus(generation: u64) -> bool {
    let hwnd = PANEL_HWND.load(Ordering::SeqCst);
    current(generation)
        && hwnd != 0
        && hwnd == crate::platform::process::foreground_hwnd()
        && !DEACTIVATED.load(Ordering::SeqCst)
        && !DETAILS_OPEN.load(Ordering::SeqCst)
        && !crate::platform::process::menu_active()
}

pub fn detach(generation: u64) {
    if !current(generation) {
        return;
    }
    GENERATION.store(0, Ordering::SeqCst);
    *SNAPSHOT.lock().unwrap_or_else(|e| e.into_inner()) = None;
    rows_ready(false);
    READY.set(None);
    DRAG_GENERATION.fetch_add(1, Ordering::SeqCst);
    MENU_ACTIVE.store(false, Ordering::SeqCst);
    let current_thread = unsafe { GetCurrentThreadId() };
    if MENU_HOOK_THREAD.load(Ordering::SeqCst) == current_thread {
        let hook = MENU_HOOK.swap(0, Ordering::SeqCst);
        MENU_HOOK_THREAD.store(0, Ordering::SeqCst);
        if hook != 0 {
            unsafe {
                let _ = UnhookWinEvent(HWINEVENTHOOK(hook as *mut _));
            }
        }
    }
    let hwnd = PANEL_HWND.swap(0, Ordering::SeqCst);
    if hwnd != 0 {
        unsafe {
            let _ = RemoveWindowSubclass(HWND(hwnd as *mut _), Some(panel_proc), SUBCLASS_ID);
        }
    }
}

/// Begins a press-hold window drag from the routed PointerPressed handler.
/// A short-lived worker polls the cursor and posts moves to the UI thread, so
/// capture changes inside WinUI cannot interrupt a gesture.
pub fn begin_drag(hwnd: isize) {
    let hwnd = crate::platform::process::root_hwnd(hwnd);
    if hwnd == 0 || PANEL_HWND.load(Ordering::SeqCst) != hwnd {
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
                let down = crate::platform::process::primary_mouse_button_down();
                if !down {
                    break;
                }
                let mut cursor = POINT::default();
                if unsafe { GetCursorPos(&mut cursor) }.is_ok() {
                    let x = start_x + (cursor.x - start_cursor.x);
                    let y = start_y + (cursor.y - start_cursor.y);
                    if (x, y) != last {
                        last = (x, y);
                        if unsafe {
                            PostMessageW(
                                Some(window),
                                WM_PANEL_DRAG_MOVE,
                                WPARAM(x as usize),
                                LPARAM(y as isize),
                            )
                        }
                        .is_err()
                        {
                            return;
                        }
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

/// Reactor applies initial_position only when creating the window. The owner
/// recomputes the clamped origin after a drag or a change of panel height.
pub fn apply_position(hwnd: isize, position: windows_reactor::ScreenPoint) {
    if hwnd == 0 || hwnd != PANEL_HWND.load(Ordering::SeqCst) {
        return;
    }
    unsafe {
        let _ = SetWindowPos(
            HWND(hwnd as *mut _),
            None,
            position.x,
            position.y,
            0,
            0,
            SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
        );
    }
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
    STOP_HOOK.store(true, Ordering::SeqCst);
    let thread = HOOK_THREAD.load(Ordering::SeqCst);
    if thread != 0 {
        let _ = unsafe { PostThreadMessageW(thread, WM_QUIT, WPARAM(0), LPARAM(0)) };
    }
    *SENDER.lock().unwrap_or_else(|error| error.into_inner()) = None;
    *KEY_SINK.lock().unwrap_or_else(|e| e.into_inner()) = None;
}

/// The sink runs on the hook thread. Only enqueue the frozen event here.
/// Settings, filters and window notifications still go through sender.
pub fn install_with_snapshot(
    sender: UiSender,
    sink: impl Fn(FrozenPanelKey) -> bool + Send + Sync + 'static,
) {
    *KEY_SINK.lock().unwrap_or_else(|e| e.into_inner()) = Some(Arc::new(sink));
    install(sender);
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
                    let mut message = MSG::default();
                    // Publish the thread only once WM_QUIT can be queued. Shutdown
                    // may have raced startup before this point.
                    let _ = PeekMessageW(&mut message, None, 0, 0, PM_NOREMOVE);
                    HOOK_THREAD.store(GetCurrentThreadId(), Ordering::SeqCst);
                    while !STOP_HOOK.load(Ordering::SeqCst) {
                        if GetMessageW(&mut message, None, 0, 0).0 <= 0 {
                            break;
                        }
                    }
                    HOOK_THREAD.store(0, Ordering::SeqCst);
                    let _ = UnhookWindowsHookEx(hook);
                }
            });
    });
}

pub fn attach(hwnd: isize, generation: u64) {
    if !current(generation) {
        return;
    }
    let hwnd = crate::platform::process::root_hwnd(hwnd);
    PANEL_HWND.store(hwnd, Ordering::SeqCst);
    if hwnd == 0 {
        return;
    }
    READY.set(Some(Instant::now()));
    unsafe {
        let _ = SetWindowSubclass(
            HWND(hwnd as *mut _),
            Some(panel_proc),
            SUBCLASS_ID,
            generation as usize,
        );
        if MENU_HOOK.load(Ordering::SeqCst) == 0 {
            let thread = GetCurrentThreadId();
            let hook = SetWinEventHook(
                EVENT_SYSTEM_MENUPOPUPSTART,
                EVENT_SYSTEM_MENUPOPUPEND,
                None,
                Some(menu_event_proc),
                crate::platform::process::own_pid(),
                thread,
                WINEVENT_OUTOFCONTEXT,
            );
            if !hook.0.is_null() {
                MENU_HOOK_THREAD.store(thread, Ordering::SeqCst);
                MENU_HOOK.store(hook.0 as isize, Ordering::SeqCst);
            }
        }
    }
}

unsafe extern "system" fn menu_event_proc(
    _hook: HWINEVENTHOOK,
    event: u32,
    _hwnd: HWND,
    _id_object: i32,
    _id_child: i32,
    _id_event_thread: u32,
    _event_time: u32,
) {
    match event {
        EVENT_SYSTEM_MENUPOPUPSTART => set_menu_active(true),
        EVENT_SYSTEM_MENUPOPUPEND => {
            let active = crate::platform::process::menu_active();
            set_menu_active(active);
        }
        _ => {}
    }
}

extern "system" fn panel_proc(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
    _id: usize,
    data: usize,
) -> LRESULT {
    let generation = data as u64;
    let raw = hwnd.0 as isize;
    if !current(generation) || PANEL_HWND.load(Ordering::SeqCst) != raw {
        return unsafe { DefSubclassProc(hwnd, message, wparam, lparam) };
    }
    if matches!(message, WM_IME_STARTCOMPOSITION | WM_IME_ENDCOMPOSITION) {
        COMPOSING.store(message == WM_IME_STARTCOMPOSITION, Ordering::SeqCst);
    }
    if message == WM_NCDESTROY {
        detach(generation);
    }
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
    if message == WM_ACTIVATE && (wparam.0 as u32 & 0xffff) != 0 {
        DEACTIVATED.store(false, Ordering::SeqCst);
    }
    if message == WM_ACTIVATE && (wparam.0 as u32 & 0xffff) == 0 {
        COMPOSING.store(false, Ordering::SeqCst);
        DRAG_GENERATION.fetch_add(1, Ordering::SeqCst);
        let activated_own = crate::platform::process::hwnd_is_own(lparam.0);
        DEACTIVATED.store(true, Ordering::SeqCst);
        let settled = ready_for().is_some_and(|age| age >= Duration::from_millis(150));
        let mut hid = false;
        if !activated_own
            && settled
            && !crate::platform::process::foreground_is_own()
            && !crate::platform::process::menu_active()
        {
            // Hide synchronously BEFORE WinUI handles WA_INACTIVE so Desktop
            // Acrylic never paints its opaque white inactive fallback frame.
            unsafe {
                let _ = ShowWindow(hwnd, SW_HIDE);
                hid = !crate::platform::process::visible(raw);
            }
        }
        if let Some(sender) = SENDER
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .as_ref()
        {
            let _ = sender.send(UiEvent::PanelDeactivated {
                hwnd: raw,
                generation,
                hid,
            });
        }
    }
    unsafe { DefSubclassProc(hwnd, message, wparam, lparam) }
}

#[derive(Default)]
struct SwallowedKeys {
    bits: [u64; 4],
    generation: u64,
}

impl SwallowedKeys {
    fn sync(&mut self, generation: u64, active: bool) {
        if !active || self.generation != generation {
            self.bits = [0; 4];
            self.generation = generation;
        }
    }

    fn contains(&self, vk: u32) -> bool {
        if vk >= 256 {
            return false;
        }
        let word = (vk / 64) as usize;
        let bit = 1u64 << (vk % 64);
        self.bits[word] & bit != 0
    }

    fn insert(&mut self, vk: u32) {
        if vk < 256 {
            let word = (vk / 64) as usize;
            let bit = 1u64 << (vk % 64);
            self.bits[word] |= bit;
        }
    }

    fn remove(&mut self, vk: u32) -> bool {
        if vk >= 256 {
            return false;
        }
        let word = (vk / 64) as usize;
        let bit = 1u64 << (vk % 64);
        let was_set = self.bits[word] & bit != 0;
        self.bits[word] &= !bit;
        was_set
    }
}

thread_local! {
    static SWALLOWED_KEYS: std::cell::RefCell<SwallowedKeys> =
        std::cell::RefCell::new(SwallowedKeys::default());
}

unsafe extern "system" fn hook_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    unsafe {
        if code >= 0 {
            let msg = wparam.0 as u32;
            let generation = GENERATION.load(Ordering::Acquire);
            let panel = PANEL_HWND.load(Ordering::Acquire);
            let active = panel != 0 && !DEACTIVATED.load(Ordering::Acquire);
            if matches!(msg, WM_KEYUP | WM_SYSKEYUP) {
                let key = (*(lparam.0 as *const KBDLLHOOKSTRUCT)).vkCode;
                let was_swallowed = SWALLOWED_KEYS.with(|slot| {
                    let mut state = slot.borrow_mut();
                    state.sync(generation, active);
                    state.remove(key)
                });
                if was_swallowed {
                    return LRESULT(1);
                }
            } else if matches!(msg, WM_KEYDOWN | WM_SYSKEYDOWN) {
                if !active {
                    SWALLOWED_KEYS.with(|slot| slot.borrow_mut().sync(generation, false));
                } else {
                    let foreground = GetForegroundWindow().0 as isize;
                    if foreground == panel
                        && IsWindow(Some(HWND(panel as *mut core::ffi::c_void))).as_bool()
                    {
                        let key = (*(lparam.0 as *const KBDLLHOOKSTRUCT)).vkCode;
                        let already_swallowed = SWALLOWED_KEYS.with(|slot| {
                            let mut state = slot.borrow_mut();
                            state.sync(generation, true);
                            state.contains(key)
                        });
                        if already_swallowed {
                            return LRESULT(1);
                        }
                        // Low-level hook runs on its own non-GUI thread; GetAsyncKeyState
                        // reads the real hardware modifier state rather than a thread queue.
                        let shift = (GetAsyncKeyState(VK_SHIFT.0 as i32) as u16 & 0x8000) != 0;
                        let ctrl = (GetAsyncKeyState(VK_CONTROL.0 as i32) as u16 & 0x8000) != 0;
                        let alt = (GetAsyncKeyState(VK_MENU.0 as i32) as u16 & 0x8000) != 0;
                        let win = (GetAsyncKeyState(VK_LWIN.0 as i32) as u16 & 0x8000) != 0
                            || (GetAsyncKeyState(VK_RWIN.0 as i32) as u16 & 0x8000) != 0;
                        if ctrl && !alt && !win {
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
                            if let Some(event) = event
                                && current(generation)
                                && !DETAILS_OPEN.load(Ordering::SeqCst)
                                && dispatch_key(generation, event, panel)
                            {
                                SWALLOWED_KEYS.with(|slot| {
                                    let mut state = slot.borrow_mut();
                                    state.sync(generation, true);
                                    state.insert(key);
                                });
                                return LRESULT(1);
                            }
                        }
                    } else {
                        SWALLOWED_KEYS.with(|slot| slot.borrow_mut().sync(generation, false));
                    }
                }
            }
        }
        CallNextHookEx(None, code, wparam, lparam)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_keep_the_displayed_ids_and_generations() {
        let mut snapshot = Arc::new(PanelKeySnapshot {
            panel_generation: 12,
            list_generation: 14,
            checked_generation: 16,
            rows_ready: true,
            numbered_ids: std::array::from_fn(|i| Some(i as i64 + 30)),
            selected_id: Some(58),
            checked_ids: Arc::from([]),
        });
        let capture = |key| freeze(key, 12, snapshot.clone(), true).unwrap();
        let first = capture(PanelKey::Digit(1, false));
        let last = capture(PanelKey::Digit(10, true));
        let preview = capture(PanelKey::QuickLook);
        let action = capture(PanelKey::Actions);
        Arc::make_mut(&mut snapshot).checked_ids = Arc::from([7, 3, 9]);
        Arc::make_mut(&mut snapshot).rows_ready = false;
        let batch = freeze(PanelKey::Actions, 12, snapshot.clone(), false).unwrap();
        assert!(freeze(PanelKey::Actions, 13, snapshot.clone(), true).is_none());
        assert!(freeze(PanelKey::QuickLook, 12, snapshot.clone(), true).is_none());
        assert!(freeze(PanelKey::Digit(1, false), 12, snapshot.clone(), true).is_none());
        *Arc::make_mut(&mut snapshot) = PanelKeySnapshot::default();
        assert_eq!((first.row_id, last.row_id), (Some(30), Some(39)));
        assert!(matches!(last.key, PanelKey::Digit(10, true)));
        assert_eq!((preview.row_id, action.row_id), (Some(58), Some(58)));
        assert_eq!(first.snapshot.list_generation, 14);
        assert_eq!(batch.snapshot.panel_generation, 12);
        assert_eq!(batch.snapshot.checked_generation, 16);
        assert_eq!(&*batch.snapshot.checked_ids, &[7, 3, 9]);
        assert_eq!(batch.row_id, None);
    }

    #[test]
    fn process_key_is_reserved_before_and_after_translation() {
        use windows_reactor::{KeyEventInfo, VirtualKey};

        let mut event = KeyEventInfo {
            key: VirtualKey::ESCAPE,
            original_key: VirtualKey::ESCAPE,
            status: Default::default(),
            modifiers: Default::default(),
        };
        assert!(!ime_owns_key(0, event));
        event.original_key = VirtualKey(0xE5);
        assert!(ime_owns_key(0, event));
        event.original_key = VirtualKey::ESCAPE;
        event.key = VirtualKey(0xE5);
        assert!(ime_owns_key(0, event));
    }

    #[test]
    fn menu_active_and_composing_are_lock_free_atomics() {
        mark_panel_opened(99);
        assert!(!menu_active());
        assert!(!composing(0));
        set_menu_active(true);
        assert!(menu_active());
        set_menu_active(false);
        assert!(!menu_active());
        COMPOSING.store(true, Ordering::SeqCst);
        PANEL_HWND.store(42, Ordering::SeqCst);
        assert!(composing(42));
        assert!(!composing(43));
        assert!(!composing(0));
        COMPOSING.store(false, Ordering::SeqCst);
        detach(99);
        assert!(!menu_active());
    }

    #[test]
    fn late_detach_cannot_clear_reopened_panel() {
        mark_panel_opened(1);
        set_snapshot(PanelKeySnapshot {
            panel_generation: 1,
            rows_ready: true,
            ..Default::default()
        });
        assert!(can_use_rows());
        detach(1);
        assert!(!can_use_rows());
        mark_panel_opened(2);
        set_snapshot(PanelKeySnapshot {
            panel_generation: 1,
            rows_ready: true,
            ..Default::default()
        });
        assert!(!can_use_rows());
        detach(1);
        assert!(current(2));
        assert!(!current(1));
        DEACTIVATED.store(true, Ordering::SeqCst);
        assert!(!can_focus(2));
        detach(2);
        assert!(!current(2));
        assert_eq!(PANEL_HWND.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn swallowed_key_bitset_suppresses_repeats_and_clears_on_keyup_or_generation_change() {
        let mut keys = SwallowedKeys::default();
        keys.sync(1, true);
        keys.insert(0x46); // Ctrl+F
        keys.insert(0x59); // Ctrl+Y
        keys.insert(0xBC); // Ctrl+,
        assert!(keys.contains(0x46));
        assert!(keys.contains(0x59));
        assert!(keys.contains(0xBC));
        assert!(!keys.contains(0x4B));
        assert!(keys.remove(0x46));
        assert!(!keys.contains(0x46));
        assert!(!keys.remove(0x46));
        keys.sync(2, true);
        assert!(!keys.contains(0x59));
        assert!(!keys.contains(0xBC));
        keys.insert(0x46);
        keys.sync(2, false);
        assert!(!keys.contains(0x46));
    }
}
