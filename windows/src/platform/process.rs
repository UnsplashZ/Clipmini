//! Foreground target capture, focus restoration, elevation checks and key injection.

use std::path::Path;
use std::sync::{Mutex, Once};
use std::thread;
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{CloseHandle, HANDLE, HWND, LPARAM, POINT, RECT};
use windows::Win32::Graphics::Dwm::{
    DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_ROUND, DwmSetWindowAttribute,
};
use windows::Win32::Graphics::Gdi::{
    GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITOR_DEFAULTTONULL, MONITOR_DEFAULTTOPRIMARY,
    MONITORINFO, MonitorFromPoint, MonitorFromWindow,
};
use windows::Win32::Security::{GetTokenInformation, TOKEN_ELEVATION, TOKEN_QUERY, TokenElevation};
use windows::Win32::System::Com::{
    CLSCTX_ALL, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx,
};
use windows::Win32::System::Threading::{
    AttachThreadInput, GetCurrentProcessId, GetCurrentThreadId, OpenProcess, OpenProcessToken,
    PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW,
};
use windows::Win32::UI::HiDpi::{GetDpiForMonitor, GetDpiForWindow, MDT_EFFECTIVE_DPI};
use windows::Win32::UI::Input::Ime::{
    GCS_COMPSTR, ImmGetCompositionStringW, ImmGetContext, ImmReleaseContext,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, INPUT, INPUT_0, INPUT_KEYBOARD, KEYBD_EVENT_FLAGS, KEYBDINPUT,
    KEYEVENTF_KEYUP, SendInput, SetActiveWindow, SetFocus, VK_CONTROL, VK_LWIN, VK_MENU, VK_RWIN,
    VK_SHIFT, VK_V,
};
use windows::Win32::UI::Shell::ITaskbarList;
use windows::Win32::UI::WindowsAndMessaging::{
    BringWindowToTop, EnumWindows, GA_ROOT, GUI_INMENUMODE, GUITHREADINFO, GWL_EXSTYLE, GWL_STYLE,
    GetAncestor, GetClassNameW, GetCursorPos, GetForegroundWindow, GetGUIThreadInfo,
    GetWindowLongPtrW, GetWindowRect, GetWindowThreadProcessId, HWND_TOPMOST, IDYES, IsIconic,
    IsWindow, IsWindowVisible, MB_ICONWARNING, MB_SETFOREGROUND, MB_TOPMOST, MB_YESNO, MSG,
    MessageBoxW, PM_NOREMOVE, PeekMessageW, SW_HIDE,
    SW_RESTORE, SW_SHOW, SWP_FRAMECHANGED, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SWP_NOZORDER,
    SWP_SHOWWINDOW, SetForegroundWindow, SetWindowLongPtrW, SetWindowPos, ShowWindow,
    SwitchToThisWindow, WS_CAPTION, WS_EX_APPWINDOW, WS_EX_NOACTIVATE, WS_EX_NOREDIRECTIONBITMAP,
    WS_EX_TOOLWINDOW, WS_MAXIMIZEBOX, WS_MINIMIZEBOX, WS_POPUP, WS_SYSMENU, WS_THICKFRAME,
};
use windows::core::{BOOL, PCWSTR, PWSTR};
use windows_reactor::ScreenPoint;

use crate::config::{FrontmostApp, TargetSnapshot};

impl From<&TargetSnapshot> for FrontmostApp {
    fn from(target: &TargetSnapshot) -> Self {
        Self {
            pid: target.pid,
            identity: target.identity.clone(),
            exe: target.exe.clone(),
            name: target.name.clone(),
        }
    }
}

pub fn own_pid() -> u32 {
    unsafe { GetCurrentProcessId() }
}

const FOREGROUND_POLL_INTERVAL: Duration = Duration::from_millis(250);

#[derive(Clone)]
struct Remembered {
    target: TargetSnapshot,
}

static LAST_EXTERNAL_FOREGROUND: Mutex<Option<Remembered>> = Mutex::new(None);
static WATCH: Once = Once::new();

/// Desktop shell classes: switching here must not let a tray-opened panel paste
/// into the previously focused application.
fn desktop_class(name: &str) -> bool {
    matches!(name, "Progman" | "WorkerW")
}

/// Tray and popup-menu classes: a panel opened from the tray may fall back to
/// the last external application, without replacing it in the remembered slot.
fn tray_class(name: &str) -> bool {
    matches!(
        name,
        "Shell_TrayWnd"
            | "Shell_SecondaryTrayWnd"
            | "NotifyIconOverflowWindow"
            | "TopLevelWindowForOverflowXamlIsland"
            | "#32768"
    )
}

/// Shell surfaces that must not be used or remembered as paste targets
/// (Start/Search, lock screen, UAC consent, input UI, task switcher).
fn shell_block_class(name: &str) -> bool {
    matches!(
        name,
        "XamlExplorerHostIslandWindow"
            | "ForegroundStaging"
            | "MultitaskingViewFrame"
            | "TaskListThumbnailWnd"
    )
}

/// Shell-host processes: their windows are shell surfaces even when the window
/// class is not recognized (Start/Search, lock screen, UAC consent, input UI).
fn shell_block_process(path: &str) -> bool {
    let Some(name) = Path::new(path).file_name().and_then(|name| name.to_str()) else {
        return false;
    };
    matches!(
        name.to_ascii_lowercase().as_str(),
        "startmenuexperiencehost.exe"
            | "searchhost.exe"
            | "shellexperiencehost.exe"
            | "textinputhost.exe"
            | "lockapp.exe"
            | "consent.exe"
            | "searchapp.exe"
            | "searchui.exe"
            | "windowsinternal.composableshell.experiences.textinput.inputapp.exe"
            | "tabtip.exe"
            | "cortana.exe"
    )
}

fn window_class(hwnd: HWND) -> Option<String> {
    let mut buffer = [0u16; 128];
    let len = unsafe { GetClassNameW(hwnd, &mut buffer) };
    if len <= 0 {
        return None;
    }
    Some(String::from_utf16_lossy(&buffer[..len as usize]))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum WindowKind {
    Desktop,
    Tray,
    ShellBlock,
    Own,
    External,
}

struct Inspected {
    kind: WindowKind,
    pid: u32,
    exe: Option<String>,
}

fn inspect_window(hwnd: HWND) -> Inspected {
    let mut pid = 0u32;
    unsafe { GetWindowThreadProcessId(hwnd, Some(&mut pid)) };
    if pid != 0 && pid == own_pid() {
        return Inspected {
            kind: WindowKind::Own,
            pid,
            exe: None,
        };
    }
    let Some(class) = window_class(hwnd) else {
        return Inspected {
            kind: WindowKind::ShellBlock,
            pid: 0,
            exe: None,
        };
    };
    if desktop_class(&class) {
        return Inspected {
            kind: WindowKind::Desktop,
            pid: 0,
            exe: None,
        };
    }
    if tray_class(&class) {
        return Inspected {
            kind: WindowKind::Tray,
            pid: 0,
            exe: None,
        };
    }
    if shell_block_class(&class) {
        return Inspected {
            kind: WindowKind::ShellBlock,
            pid: 0,
            exe: None,
        };
    }
    if pid == 0 {
        return Inspected {
            kind: WindowKind::ShellBlock,
            pid: 0,
            exe: None,
        };
    }
    let exe = process_path(pid);
    if exe.as_deref().is_some_and(shell_block_process) {
        return Inspected {
            kind: WindowKind::ShellBlock,
            pid,
            exe: None,
        };
    }
    Inspected {
        kind: WindowKind::External,
        pid,
        exe,
    }
}

fn valid_rect(rect: RECT) -> Option<[i32; 4]> {
    let width = rect.right.checked_sub(rect.left)?;
    let height = rect.bottom.checked_sub(rect.top)?;
    (width > 0 && height > 0).then_some([rect.left, rect.top, rect.right, rect.bottom])
}

fn snapshot(hwnd: HWND, pid: u32, exe: Option<String>) -> TargetSnapshot {
    let mut rect = RECT::default();
    let rect = unsafe { GetWindowRect(hwnd, &mut rect) }
        .ok()
        .and_then(|()| valid_rect(rect));
    let name = exe.as_deref().and_then(|path| app_name(Path::new(path)));
    TargetSnapshot {
        pid,
        hwnd: hwnd.0 as isize,
        identity: exe.clone(),
        exe,
        name,
        window_rect: rect,
    }
}

fn lock_remembered() -> std::sync::MutexGuard<'static, Option<Remembered>> {
    LAST_EXTERNAL_FOREGROUND
        .lock()
        .unwrap_or_else(|e| e.into_inner())
}

fn take_valid_remembered(slot: &mut Option<Remembered>) -> Option<TargetSnapshot> {
    let valid = slot
        .as_ref()
        .is_some_and(|remembered| is_alive(&remembered.target));
    if valid {
        slot.as_ref().map(|remembered| remembered.target.clone())
    } else {
        *slot = None;
        None
    }
}

fn record_watch(
    slot: &mut Option<Remembered>,
    kind: WindowKind,
    snapshot: impl FnOnce() -> TargetSnapshot,
) {
    match kind {
        WindowKind::External => {
            *slot = Some(Remembered {
                target: snapshot(),
            });
        }
        WindowKind::Tray | WindowKind::Own => {}
        WindowKind::Desktop | WindowKind::ShellBlock => {
            *slot = None;
        }
    }
}

fn start_foreground_watch() {
    WATCH.call_once(|| {
        let _ = thread::Builder::new()
            .name("clipmini-foreground".into())
            .spawn(watch_foreground);
    });
}

/// Polls the foreground window so the remembered external application stays
/// fresh while it remains focused and is cleared once focus moves to a desktop
/// or blocked shell surface. The thread lives until process exit.
fn watch_foreground() {
    loop {
        thread::sleep(FOREGROUND_POLL_INTERVAL);
        let mut slot = lock_remembered();
        let hwnd = unsafe { GetForegroundWindow() };
        if hwnd.0.is_null() {
            continue;
        }
        let Inspected { kind, pid, exe } = inspect_window(hwnd);
        record_watch(&mut slot, kind, || snapshot(hwnd, pid, exe));
    }
}

/// Resolves the current external foreground target and updates the remembered
/// slot when one is found. Called from the UI tick so tray-opened panels can
/// fall back to the last real application window.
pub fn remember_external_foreground() -> Option<TargetSnapshot> {
    foreground_target()
}

/// Target for a panel opened from the current foreground state. External
/// windows update the remembered slot, tray surfaces and an active own menu
/// fall back to the last remembered external window, plain own windows
/// preserve the remembered slot and return `None`, and desktop/shell surfaces
/// clear it.
pub fn panel_target() -> Option<TargetSnapshot> {
    start_foreground_watch();
    let mut slot = lock_remembered();
    let hwnd = unsafe { GetForegroundWindow() };
    if hwnd.0.is_null() {
        return None;
    }
    let Inspected { kind, pid, exe } = inspect_window(hwnd);
    match kind {
        WindowKind::External => {
            let target = snapshot(hwnd, pid, exe);
            *slot = Some(Remembered {
                target: target.clone(),
            });
            Some(target)
        }
        WindowKind::Tray => take_valid_remembered(&mut slot),
        WindowKind::Own => {
            if menu_active() {
                take_valid_remembered(&mut slot)
            } else {
                None
            }
        }
        WindowKind::Desktop | WindowKind::ShellBlock => {
            *slot = None;
            None
        }
    }
}

pub fn foreground_target() -> Option<TargetSnapshot> {
    start_foreground_watch();
    let mut slot = lock_remembered();
    let hwnd = unsafe { GetForegroundWindow() };
    if hwnd.0.is_null() {
        return None;
    }
    let Inspected { kind, pid, exe } = inspect_window(hwnd);
    match kind {
        WindowKind::External => {
            let target = snapshot(hwnd, pid, exe);
            *slot = Some(Remembered {
                target: target.clone(),
            });
            Some(target)
        }
        WindowKind::Tray | WindowKind::Own => None,
        WindowKind::Desktop | WindowKind::ShellBlock => {
            *slot = None;
            None
        }
    }
}

pub fn process_path(pid: u32) -> Option<String> {
    unsafe {
        let process = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
        let mut buffer = [0u16; 1024];
        let mut size = buffer.len() as u32;
        let result = QueryFullProcessImageNameW(
            process,
            PROCESS_NAME_WIN32,
            PWSTR(buffer.as_mut_ptr()),
            &mut size,
        );
        let _ = CloseHandle(process);
        result.ok()?;
        Some(String::from_utf16_lossy(&buffer[..size as usize]))
    }
}

// English first, with the Chinese display name where it differs.
const APP_NAMES: &[(&str, &[&str])] = &[
    ("excel.exe", &["Excel"]),
    ("winword.exe", &["Word"]),
    ("et.exe", &["WPS Spreadsheets", "WPS 表格"]),
    ("wps.exe", &["WPS"]),
    ("notepad.exe", &["Notepad", "记事本"]),
    ("chrome.exe", &["Google Chrome"]),
    ("msedge.exe", &["Microsoft Edge"]),
    ("firefox.exe", &["Firefox"]),
    ("code.exe", &["Visual Studio Code"]),
    ("windowsterminal.exe", &["Windows Terminal"]),
    ("wt.exe", &["Windows Terminal"]),
    ("explorer.exe", &["File Explorer", "文件资源管理器"]),
    ("1password.exe", &["1Password"]),
    ("bitwarden.exe", &["Bitwarden"]),
];

pub fn known_app_names() -> impl Iterator<Item = &'static str> {
    APP_NAMES
        .iter()
        .flat_map(|(_, names)| names.iter().copied())
}

pub fn app_names(file: &str) -> &'static [&'static str] {
    APP_NAMES
        .iter()
        .find(|(exe, _)| exe.eq_ignore_ascii_case(file))
        .map_or(&[], |(_, names)| *names)
}

pub fn app_name(path: &Path) -> Option<String> {
    let names = app_names(&path.file_name()?.to_string_lossy());
    match names {
        [] => Some(path.file_stem()?.to_string_lossy().into_owned()),
        [_, zh] if crate::platform::time::preferred_chinese() => Some((*zh).to_owned()),
        [name, ..] => Some((*name).to_owned()),
    }
}

pub fn confirm_dialog(title: &str, message: &str) -> bool {
    let title: Vec<u16> = title.encode_utf16().chain(Some(0)).collect();
    let message: Vec<u16> = message.encode_utf16().chain(Some(0)).collect();
    unsafe {
        MessageBoxW(
            None,
            PCWSTR(message.as_ptr()),
            PCWSTR(title.as_ptr()),
            MB_YESNO | MB_ICONWARNING | MB_SETFOREGROUND | MB_TOPMOST,
        ) == IDYES
    }
}

pub fn window_pid(hwnd: isize) -> u32 {
    let mut pid = 0;
    unsafe { GetWindowThreadProcessId(HWND(hwnd as *mut _), Some(&mut pid)) };
    pid
}

pub fn is_alive(target: &TargetSnapshot) -> bool {
    target.pid != 0
        && target.hwnd != 0
        && unsafe { IsWindow(Some(HWND(target.hwnd as *mut _))).as_bool() }
        && window_pid(target.hwnd) == target.pid
}

pub fn is_foreground(target: &TargetSnapshot) -> bool {
    foreground_hwnd() == target.hwnd && is_alive(target)
}

pub fn visible(hwnd: isize) -> bool {
    hwnd_is_own(hwnd) && unsafe { IsWindowVisible(HWND(hwnd as *mut _)) }.as_bool()
}

const FOREGROUND_RESTORE_ATTEMPTS: usize = 3;
const FOREGROUND_RESTORE_DELAY: Duration = Duration::from_millis(15);

pub fn restore_foreground(target: &TargetSnapshot) -> bool {
    let own = own_pid();
    if target.pid == own || !is_alive(target) {
        return false;
    }
    unsafe {
        // AttachThreadInput requires the calling thread to own a message queue;
        // paste workers have not touched the Win32 UI queue yet.
        let mut msg = MSG::default();
        let _ = PeekMessageW(&mut msg, None, 0, 0, PM_NOREMOVE);
    }
    let hwnd = HWND(target.hwnd as *mut _);
    for attempt in 0..FOREGROUND_RESTORE_ATTEMPTS {
        if attempt > 0 {
            thread::sleep(FOREGROUND_RESTORE_DELAY);
        }
        if !is_alive(target) || window_pid(target.hwnd) == own {
            return false;
        }
        unsafe {
            if IsIconic(hwnd).as_bool() {
                let _ = ShowWindow(hwnd, SW_RESTORE);
            }
        }
        if unsafe { try_restore_foreground(target, own) } {
            return true;
        }
    }
    false
}

unsafe fn try_restore_foreground(target: &TargetSnapshot, own: u32) -> bool {
    unsafe {
        let hwnd = HWND(target.hwnd as *mut _);
        if !is_alive(target) {
            return false;
        }
        if foreground_hwnd() == target.hwnd {
            return true;
        }
        if SetForegroundWindow(hwnd).as_bool() && GetForegroundWindow() == hwnd {
            return true;
        }
        let current = GetCurrentThreadId();
        // Lend foreground rights by attaching to the thread that currently owns
        // the foreground queue; attaching to the target's thread does not grant
        // the foreground process permission to call SetForegroundWindow.
        let foreground = GetForegroundWindow();
        let foreground_thread = if foreground.0.is_null() {
            0
        } else {
            GetWindowThreadProcessId(foreground, None)
        };
        if foreground_thread != 0
            && foreground_thread != current
            && AttachThreadInput(current, foreground_thread, true).as_bool()
        {
            let ok = SetForegroundWindow(hwnd).as_bool();
            let _ = AttachThreadInput(current, foreground_thread, false);
            if ok && GetForegroundWindow() == hwnd {
                return true;
            }
        }
        // Last resort: attach to the target window's thread.
        let mut pid = 0u32;
        let tid = GetWindowThreadProcessId(hwnd, Some(&mut pid));
        if tid != 0
            && tid != current
            && tid != foreground_thread
            && pid == target.pid
            && pid != own
            && AttachThreadInput(current, tid, true).as_bool()
        {
            let ok = SetForegroundWindow(hwnd).as_bool();
            let _ = AttachThreadInput(current, tid, false);
            return ok && GetForegroundWindow() == hwnd;
        }
        GetForegroundWindow() == hwnd
    }
}

thread_local! {
    static TASKBAR: std::cell::RefCell<Option<ITaskbarList>> = const { std::cell::RefCell::new(None) };
}

/// Removes the taskbar button even if the runtime rewrites the tool-window
/// extended style after activation. `DeleteTab` is idempotent.
pub fn hide_from_taskbar(hwnd: isize) {
    let hwnd = root_hwnd(hwnd);
    if hwnd == 0 {
        return;
    }
    TASKBAR.with(|slot| {
        let mut slot = slot.borrow_mut();
        if slot.is_none() {
            unsafe {
                let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
                let class = windows::core::GUID::from_u128(0x56fdf344_fd6d_11d0_958a_006097c9a090);
                if let Ok(taskbar) = CoCreateInstance::<_, ITaskbarList>(&class, None, CLSCTX_ALL)
                    && taskbar.HrInit().is_ok()
                {
                    *slot = Some(taskbar);
                }
            }
        }
        if let Some(taskbar) = slot.as_ref() {
            let _ = unsafe { taskbar.DeleteTab(HWND(hwnd as *mut _)) };
        }
    });
}

pub fn root_hwnd(hwnd: isize) -> isize {
    if hwnd == 0 {
        return 0;
    }
    unsafe { GetAncestor(HWND(hwnd as *mut _), GA_ROOT).0 as isize }
}

pub fn activate_window(hwnd: isize) -> bool {
    let hwnd = root_hwnd(hwnd);
    unsafe {
        let hwnd = HWND(hwnd as *mut _);
        if hwnd.0.is_null() {
            return false;
        }
        make_tool_window(hwnd.0 as isize, true);
        let foreground = GetForegroundWindow();
        let foreground_thread = GetWindowThreadProcessId(foreground, None);
        let current_thread = GetCurrentThreadId();
        // A clipboard panel opened from a global hotkey does not own the foreground
        // queue; attach to it so Windows permits the activation and focus change.
        let attached = foreground_thread != 0
            && foreground_thread != current_thread
            && AttachThreadInput(current_thread, foreground_thread, true).as_bool();
        let _ = ShowWindow(hwnd, SW_SHOW);
        let _ = SetWindowPos(
            hwnd,
            Some(HWND_TOPMOST),
            0,
            0,
            0,
            0,
            SWP_NOMOVE | SWP_NOSIZE | SWP_SHOWWINDOW,
        );
        let _ = BringWindowToTop(hwnd);
        SwitchToThisWindow(hwnd, true);
        let _ = SetForegroundWindow(hwnd);
        let _ = SetActiveWindow(hwnd);
        let _ = SetFocus(Some(hwnd));
        let activated = GetForegroundWindow() == hwnd;
        if attached {
            let _ = AttachThreadInput(current_thread, foreground_thread, false);
        }
        activated
    }
}

/// Styles the floating Quick Look preview: a borderless, rounded tool window
/// owned by the clipboard panel so it stays above it and out of the taskbar.
/// It remains click-activatable (for find), but is initially shown without
/// stealing focus from the panel.
pub fn make_preview_window(hwnd: isize) {
    make_tool_window(hwnd, true);
    let hwnd = root_hwnd(hwnd);
    if hwnd == 0 {
        return;
    }
    unsafe {
        let hwnd = HWND(hwnd as *mut _);
        let ex = GetWindowLongPtrW(hwnd, GWL_EXSTYLE);
        SetWindowLongPtrW(hwnd, GWL_EXSTYLE, ex | WS_EX_NOACTIVATE.0 as isize);
    }
}

/// Quick Look is a rounded, always-on-top tool window that can take keyboard
/// focus for find, text selection, table navigation and image picking while
/// the history panel stays visible.
pub fn make_quicklook_window(hwnd: isize) {
    make_tool_window(hwnd, true);
    let hwnd = root_hwnd(hwnd);
    if hwnd == 0 {
        return;
    }
    unsafe {
        let hwnd = HWND(hwnd as *mut _);
        let ex = GetWindowLongPtrW(hwnd, GWL_EXSTYLE);
        SetWindowLongPtrW(hwnd, GWL_EXSTYLE, ex & !(WS_EX_NOACTIVATE.0 as isize));
    }
}

/// Position helper for a floating window centered over the monitor's work
/// area with a small top margin.
pub fn centered_top_position(width: f64, height: f64, work: [i32; 4], dpi: u32) -> ScreenPoint {
    let scale = dpi as f64 / 96.0;
    let physical_width = (width * scale).round() as i32;
    let physical_height = (height * scale).round() as i32;
    let margin = (40.0 * scale).round() as i32;
    let min_x = work[0] + 8;
    let max_x = (work[0] + work[2] - physical_width - 8).max(min_x);
    let min_y = work[1] + 8;
    let max_y = (work[1] + work[3] - physical_height - 8).max(min_y);
    let x = (work[0] + (work[2] - physical_width) / 2).clamp(min_x, max_x);
    let y = (work[1] + margin).clamp(min_y, max_y);
    ScreenPoint::new(x, y)
}

pub fn foreground_hwnd() -> isize {
    unsafe { GetForegroundWindow().0 as isize }
}

/// True when `hwnd` is a valid window owned by this process.
pub fn hwnd_is_own(hwnd: isize) -> bool {
    hwnd != 0 && window_pid(hwnd) == own_pid()
}

/// True when the foreground window belongs to this process (panel, preview,
/// OCR, settings or a WinUI popup owned by the app).
pub fn foreground_is_own() -> bool {
    hwnd_is_own(foreground_hwnd())
}

struct PopupSearch {
    pid: u32,
    found: bool,
}

unsafe extern "system" fn find_popup(hwnd: HWND, lparam: LPARAM) -> BOOL {
    let state = unsafe { &mut *(lparam.0 as *mut PopupSearch) };
    if unsafe { IsWindowVisible(hwnd) }.as_bool() {
        let mut pid = 0u32;
        unsafe { GetWindowThreadProcessId(hwnd, Some(&mut pid)) };
        if pid == state.pid {
            let mut buffer = [0u16; 64];
            let len = unsafe { GetClassNameW(hwnd, &mut buffer) };
            if len > 0 {
                let class = String::from_utf16_lossy(&buffer[..len as usize]);
                if class == "Microsoft.UI.Content.PopupWindowSiteBridge" {
                    state.found = true;
                    return BOOL(0);
                }
            }
        }
    }
    BOOL(1)
}

pub fn menu_active() -> bool {
    unsafe {
        let mut state = PopupSearch {
            pid: own_pid(),
            found: false,
        };
        let _ = EnumWindows(Some(find_popup), LPARAM(&mut state as *mut _ as isize));
        if state.found {
            return true;
        }
        let foreground = GetForegroundWindow();
        if foreground.0.is_null() {
            return false;
        }
        let mut pid = 0;
        let thread = GetWindowThreadProcessId(foreground, Some(&mut pid));
        if thread == 0 || pid != own_pid() {
            return false;
        }
        let mut info = GUITHREADINFO {
            cbSize: std::mem::size_of::<GUITHREADINFO>() as u32,
            ..Default::default()
        };
        if GetGUIThreadInfo(thread, &mut info).is_ok() {
            return info.flags.0 & GUI_INMENUMODE.0 != 0;
        }
    }
    false
}

pub fn cursor_point() -> Option<(i32, i32)> {
    let mut point = POINT::default();
    unsafe { GetCursorPos(&mut point).ok()? };
    Some((point.x, point.y))
}

pub fn point_in_window(hwnd: isize, x: i32, y: i32) -> bool {
    let Some([left, top, right, bottom]) = window_rect(hwnd) else {
        return false;
    };
    x >= left && x < right && y >= top && y < bottom
}

pub fn hide_window(hwnd: isize) {
    let hwnd = root_hwnd(hwnd);
    if hwnd == 0 {
        return;
    }
    unsafe {
        let _ = ShowWindow(HWND(hwnd as *mut _), SW_HIDE);
    }
}

pub fn move_window(hwnd: isize, point: ScreenPoint) {
    let hwnd = root_hwnd(hwnd);
    if hwnd == 0 {
        return;
    }
    unsafe {
        let _ = SetWindowPos(
            HWND(hwnd as *mut _),
            None,
            point.x,
            point.y,
            0,
            0,
            SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
        );
    }
}

pub fn window_rect(hwnd: isize) -> Option<[i32; 4]> {
    let hwnd = root_hwnd(hwnd);
    if hwnd == 0 {
        return None;
    }
    let mut rect = RECT::default();
    unsafe { GetWindowRect(HWND(hwnd as *mut _), &mut rect) }
        .ok()
        .and_then(|()| valid_rect(rect))
}

/// Work area and effective DPI of the monitor that owns a window.
pub fn window_work_area(hwnd: isize) -> Option<([i32; 4], u32)> {
    let hwnd = root_hwnd(hwnd);
    if hwnd == 0 {
        return None;
    }
    unsafe {
        let window = HWND(hwnd as *mut _);
        let monitor = MonitorFromWindow(window, MONITOR_DEFAULTTONEAREST);
        let mut info = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        if !GetMonitorInfoW(monitor, &mut info).as_bool() {
            return None;
        }
        Some((
            [
                info.rcWork.left,
                info.rcWork.top,
                info.rcWork.right - info.rcWork.left,
                info.rcWork.bottom - info.rcWork.top,
            ],
            GetDpiForWindow(window).max(96),
        ))
    }
}

pub fn make_tool_window(hwnd: isize, borderless: bool) {
    let hwnd = root_hwnd(hwnd);
    if hwnd == 0 {
        return;
    }
    unsafe {
        let hwnd = HWND(hwnd as *mut _);
        let ex = GetWindowLongPtrW(hwnd, GWL_EXSTYLE);
        let ex = (ex | WS_EX_TOOLWINDOW.0 as isize | WS_EX_NOREDIRECTIONBITMAP.0 as isize)
            & !(WS_EX_APPWINDOW.0 as isize);
        SetWindowLongPtrW(hwnd, GWL_EXSTYLE, ex);
        if borderless {
            let style = GetWindowLongPtrW(hwnd, GWL_STYLE);
            let style = (style
                & !(WS_CAPTION.0 as isize
                    | WS_THICKFRAME.0 as isize
                    | WS_SYSMENU.0 as isize
                    | WS_MINIMIZEBOX.0 as isize
                    | WS_MAXIMIZEBOX.0 as isize))
                | WS_POPUP.0 as isize;
            SetWindowLongPtrW(hwnd, GWL_STYLE, style);
        }
        let _ = SetWindowPos(
            hwnd,
            None,
            0,
            0,
            0,
            0,
            SWP_FRAMECHANGED | SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
        );
        let preference = DWMWCP_ROUND;
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_WINDOW_CORNER_PREFERENCE,
            &preference as *const _ as *const _,
            std::mem::size_of_val(&preference) as u32,
        );
    }
}

/// Resizes a borderless window to the requested client size. Reactor's
/// initial AppWindow.Resize includes the native caption/border before the
/// panel strips them, leaving extra empty client area.
pub fn set_client_size(hwnd: isize, width: f64, height: f64) {
    let hwnd = root_hwnd(hwnd);
    if hwnd == 0 {
        return;
    }
    unsafe {
        let hwnd = HWND(hwnd as *mut _);
        let dpi = GetDpiForWindow(hwnd).max(96) as f64;
        let width = (width * dpi / 96.0).round() as i32;
        let height = (height * dpi / 96.0).round() as i32;
        let _ = SetWindowPos(
            hwnd,
            None,
            0,
            0,
            width,
            height,
            SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE,
        );
    }
}

/// True while the window's IME has an in-progress composition string.
pub fn ime_composing(hwnd: isize) -> bool {
    let hwnd = root_hwnd(hwnd);
    if hwnd == 0 {
        return false;
    }
    unsafe {
        let hwnd = HWND(hwnd as *mut _);
        let context = ImmGetContext(hwnd);
        if context.0.is_null() {
            return false;
        }
        let active = ImmGetCompositionStringW(context, GCS_COMPSTR, None, 0) > 0;
        let _ = ImmReleaseContext(hwnd, context);
        active
    }
}

/// Keeps the panel out of the taskbar and Alt+Tab. Reactor applies its own
/// extended styles after showing/activating a window, so the panel reasserts
/// the tool-window bits each tick. Style-only; no frame/show call, which would
/// let the runtime reset them again.
pub fn enforce_tool_window(hwnd: isize) {
    let hwnd = root_hwnd(hwnd);
    if hwnd == 0 {
        return;
    }
    unsafe {
        let hwnd = HWND(hwnd as *mut _);
        let ex = GetWindowLongPtrW(hwnd, GWL_EXSTYLE);
        let desired = (ex | WS_EX_TOOLWINDOW.0 as isize | WS_EX_NOREDIRECTIONBITMAP.0 as isize)
            & !(WS_EX_APPWINDOW.0 as isize);
        if desired != ex {
            SetWindowLongPtrW(hwnd, GWL_EXSTYLE, desired);
        }
    }
}

pub fn work_area(target: Option<&TargetSnapshot>) -> ([i32; 4], u32) {
    unsafe {
        let monitor = target
            .map(|target| MonitorFromWindow(HWND(target.hwnd as *mut _), MONITOR_DEFAULTTONEAREST))
            .unwrap_or_else(|| MonitorFromPoint(POINT { x: 0, y: 0 }, MONITOR_DEFAULTTOPRIMARY));
        let mut info = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        if GetMonitorInfoW(monitor, &mut info).as_bool() {
            let dpi = target
                .map(|target| GetDpiForWindow(HWND(target.hwnd as *mut _)))
                .unwrap_or(96);
            return (
                [
                    info.rcWork.left,
                    info.rcWork.top,
                    info.rcWork.right - info.rcWork.left,
                    info.rcWork.bottom - info.rcWork.top,
                ],
                dpi.max(96),
            );
        }
    }
    ([0, 0, 1280, 720], 96)
}

/// Work area and effective DPI of the monitor containing a physical screen
/// point, or `None` when the point is on no monitor.
pub fn monitor_work_at(x: i32, y: i32) -> Option<([i32; 4], u32)> {
    unsafe {
        let monitor = MonitorFromPoint(POINT { x, y }, MONITOR_DEFAULTTONULL);
        if monitor.0.is_null() {
            return None;
        }
        let mut info = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        if !GetMonitorInfoW(monitor, &mut info).as_bool() {
            return None;
        }
        let mut dpi_x = 96u32;
        let mut dpi_y = 96u32;
        let dpi = if GetDpiForMonitor(monitor, MDT_EFFECTIVE_DPI, &mut dpi_x, &mut dpi_y).is_ok() {
            dpi_x.max(96)
        } else {
            96
        };
        Some((
            [
                info.rcWork.left,
                info.rcWork.top,
                info.rcWork.right - info.rcWork.left,
                info.rcWork.bottom - info.rcWork.top,
            ],
            dpi,
        ))
    }
}

pub fn wait_modifiers_released() -> bool {
    let started = Instant::now();
    while started.elapsed() < crate::config::MODIFIER_RELEASE_TIMEOUT {
        let down = unsafe {
            GetAsyncKeyState(VK_CONTROL.0 as i32) as u16 & 0x8000 != 0
                || GetAsyncKeyState(VK_SHIFT.0 as i32) as u16 & 0x8000 != 0
                || GetAsyncKeyState(VK_MENU.0 as i32) as u16 & 0x8000 != 0
                || GetAsyncKeyState(VK_LWIN.0 as i32) as u16 & 0x8000 != 0
                || GetAsyncKeyState(VK_RWIN.0 as i32) as u16 & 0x8000 != 0
        };
        if !down {
            return true;
        }
        thread::sleep(crate::config::MODIFIER_POLL_INTERVAL);
    }
    false
}

pub fn own_elevated() -> bool {
    unsafe {
        let process = windows::Win32::System::Threading::GetCurrentProcess();
        token_elevated(process).unwrap_or(false)
    }
}

/// Returns `Some(true)` for an elevated target, `Some(false)` for a normal
/// one, or `None` when the token cannot be queried (for example a protected
/// or higher-integrity process), so callers can let `SendInput` decide.
pub fn target_elevated(target: &TargetSnapshot) -> Option<bool> {
    unsafe {
        let process = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, target.pid).ok()?;
        let elevated = token_elevated(process);
        let _ = CloseHandle(process);
        elevated
    }
}

unsafe fn token_elevated(process: HANDLE) -> Option<bool> {
    unsafe {
        let mut token = HANDLE::default();
        if OpenProcessToken(process, TOKEN_QUERY, &mut token).is_err() {
            return None;
        }
        let mut elevation = TOKEN_ELEVATION::default();
        let mut size = 0u32;
        let ok = GetTokenInformation(
            token,
            TokenElevation,
            Some(&mut elevation as *mut _ as *mut _),
            std::mem::size_of::<TOKEN_ELEVATION>() as u32,
            &mut size,
        )
        .is_ok();
        let _ = CloseHandle(token);
        if !ok {
            return None;
        }
        Some(elevation.TokenIsElevated != 0)
    }
}

pub fn send_paste() -> bool {
    unsafe {
        let mut inputs = [INPUT::default(); 4];
        inputs[0].r#type = INPUT_KEYBOARD;
        inputs[0].Anonymous = INPUT_0 {
            ki: KEYBDINPUT {
                wVk: VK_CONTROL,
                dwFlags: KEYBD_EVENT_FLAGS(0),
                ..Default::default()
            },
        };
        inputs[1].r#type = INPUT_KEYBOARD;
        inputs[1].Anonymous = INPUT_0 {
            ki: KEYBDINPUT {
                wVk: VK_V,
                dwFlags: KEYBD_EVENT_FLAGS(0),
                ..Default::default()
            },
        };
        inputs[2].r#type = INPUT_KEYBOARD;
        inputs[2].Anonymous = INPUT_0 {
            ki: KEYBDINPUT {
                wVk: VK_V,
                dwFlags: KEYEVENTF_KEYUP,
                ..Default::default()
            },
        };
        inputs[3].r#type = INPUT_KEYBOARD;
        inputs[3].Anonymous = INPUT_0 {
            ki: KEYBDINPUT {
                wVk: VK_CONTROL,
                dwFlags: KEYEVENTF_KEYUP,
                ..Default::default()
            },
        };
        SendInput(&inputs, std::mem::size_of::<INPUT>() as i32) == inputs.len() as u32
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn desktop_classes_are_recognized() {
        assert!(desktop_class("Progman"));
        assert!(desktop_class("WorkerW"));
        assert!(!desktop_class("Shell_TrayWnd"));
        assert!(!desktop_class("CabinetWClass"));
    }

    #[test]
    fn tray_classes_cover_taskbar_overflow_and_popup_menus() {
        for class in [
            "Shell_TrayWnd",
            "Shell_SecondaryTrayWnd",
            "NotifyIconOverflowWindow",
            "TopLevelWindowForOverflowXamlIsland",
            "#32768",
        ] {
            assert!(tray_class(class), "{class} should be a tray class");
            assert!(!desktop_class(class), "{class} should not be a desktop class");
            assert!(
                !shell_block_class(class),
                "{class} should not be a shell-block class"
            );
        }
    }

    #[test]
    fn shell_block_classes_cover_start_task_switcher_and_staging() {
        for class in [
            "XamlExplorerHostIslandWindow",
            "ForegroundStaging",
            "MultitaskingViewFrame",
            "TaskListThumbnailWnd",
        ] {
            assert!(
                shell_block_class(class),
                "{class} should be a shell-block class"
            );
            assert!(!desktop_class(class), "{class} should not be a desktop class");
            assert!(!tray_class(class), "{class} should not be a tray class");
        }
    }

    #[test]
    fn application_window_classes_are_not_shell() {
        for class in [
            "CabinetWClass",
            "ApplicationFrameWindow",
            "Chrome_WidgetWin_1",
            "Notepad",
            "ConsoleWindowClass",
            "CASCADIA_HOSTING_WINDOW_CLASS",
        ] {
            assert!(!desktop_class(class), "{class} should not be a desktop class");
            assert!(!tray_class(class), "{class} should not be a tray class");
            assert!(
                !shell_block_class(class),
                "{class} should not be a shell-block class"
            );
        }
    }

    #[test]
    fn shell_block_processes_are_filtered_and_explorer_is_kept() {
        for path in [
            r"C:\Windows\System32\StartMenuExperienceHost.exe",
            r"C:\Windows\System32\SearchHost.exe",
            r"C:\Windows\System32\ShellExperienceHost.exe",
            r"C:\Windows\System32\TextInputHost.exe",
            r"C:\Windows\System32\LockApp.exe",
            r"C:\Windows\System32\consent.exe",
            r"C:\Windows\System32\SearchApp.exe",
            r"C:\Windows\System32\SearchUI.exe",
            r"C:\Windows\System32\TabTip.exe",
            r"C:\Windows\System32\Cortana.exe",
            r"C:\Windows\System32\WindowsInternal.ComposableShell.Experiences.TextInput.InputApp.exe",
        ] {
            assert!(shell_block_process(path), "{path} should be a shell host");
        }
        for path in [
            r"C:\Windows\explorer.exe",
            r"C:\Windows\System32\ApplicationFrameHost.exe",
            r"C:\Program Files\Notepad++\notepad++.exe",
            "",
        ] {
            assert!(!shell_block_process(path), "{path} should not be a shell host");
        }
    }

    #[test]
    fn invalid_rects_are_rejected_without_overflow() {
        assert_eq!(
            valid_rect(RECT {
                left: -10,
                top: 0,
                right: 20,
                bottom: 30
            }),
            Some([-10, 0, 20, 30])
        );
        assert_eq!(valid_rect(RECT::default()), None);
        assert_eq!(
            valid_rect(RECT {
                left: 10,
                top: 0,
                right: 10,
                bottom: 30
            }),
            None
        );
        assert_eq!(
            valid_rect(RECT {
                left: i32::MAX,
                top: 0,
                right: i32::MIN,
                bottom: 30
            }),
            None
        );
    }

    fn test_target(hwnd: isize, pid: u32) -> TargetSnapshot {
        TargetSnapshot {
            pid,
            hwnd,
            exe: Some(r"C:\Windows\explorer.exe".into()),
            name: None,
            window_rect: None,
            identity: None,
        }
    }

    #[test]
    fn restore_foreground_rejects_own_and_destroyed_windows() {
        assert!(!restore_foreground(&test_target(1234, own_pid())));
        let destroyed = TargetSnapshot {
            pid: own_pid().wrapping_add(1),
            hwnd: 0,
            ..test_target(0, 0)
        };
        assert!(!restore_foreground(&destroyed));
    }

    #[test]
    fn watcher_updates_external_preserves_tray_and_own_and_clears_shell_targets() {
        let mut slot = None;
        record_watch(&mut slot, WindowKind::External, || test_target(10, 100));
        let first = slot.as_ref().expect("external target should be remembered");
        assert_eq!((first.target.hwnd, first.target.pid), (10, 100));

        for kind in [WindowKind::Tray, WindowKind::Own] {
            record_watch(&mut slot, kind, || {
                panic!("tray and own windows must not overwrite the remembered target")
            });
            let remembered = slot.as_ref().expect("surface should keep the target");
            assert_eq!((remembered.target.hwnd, remembered.target.pid), (10, 100));
        }

        record_watch(&mut slot, WindowKind::External, || {
            TargetSnapshot {
                name: Some("refreshed".into()),
                ..test_target(10, 100)
            }
        });
        let refreshed = slot.as_ref().expect("external target should be updated");
        assert_eq!(refreshed.target.name.as_deref(), Some("refreshed"));

        record_watch(&mut slot, WindowKind::External, || test_target(20, 200));
        let replaced = slot.as_ref().expect("new external target should be remembered");
        assert_eq!((replaced.target.hwnd, replaced.target.pid), (20, 200));

        for kind in [WindowKind::Desktop, WindowKind::ShellBlock] {
            slot = Some(Remembered {
                target: test_target(30, 300),
            });
            record_watch(&mut slot, kind, || {
                panic!("shell surfaces must not snapshot")
            });
            assert!(slot.is_none(), "{kind:?} should clear remembered target");
        }
    }
}
