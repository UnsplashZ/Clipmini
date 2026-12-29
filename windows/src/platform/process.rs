//! Foreground target capture, focus restoration, elevation checks and key injection.

use std::path::Path;
use std::sync::atomic::{AtomicIsize, Ordering};
use std::sync::{Mutex, Once};
use std::thread;
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{
    CloseHandle, ERROR_ACCESS_DENIED, HANDLE, HWND, LPARAM, POINT, RECT, WPARAM,
};
use windows::Win32::Graphics::Dwm::{
    DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_ROUND, DwmSetWindowAttribute,
};
use windows::Win32::Graphics::Gdi::{
    GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITOR_DEFAULTTONULL, MONITOR_DEFAULTTOPRIMARY,
    MONITORINFO, MonitorFromPoint, MonitorFromWindow,
};
use windows::Win32::Security::{
    GetSidSubAuthority, GetSidSubAuthorityCount, GetTokenInformation, TOKEN_MANDATORY_LABEL,
    TOKEN_QUERY, TokenIntegrityLevel, TokenUIAccess,
};
use windows::Win32::System::Com::{
    CLSCTX_ALL, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx, CoUninitialize,
};
use windows::Win32::System::Threading::{
    AttachThreadInput, GetCurrentProcessId, GetCurrentThreadId, OpenProcess, OpenProcessToken,
    PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW,
};
use windows::Win32::UI::Accessibility::{HWINEVENTHOOK, SetWinEventHook, UnhookWinEvent};
use windows::Win32::UI::HiDpi::{GetDpiForMonitor, GetDpiForWindow, MDT_EFFECTIVE_DPI};
use windows::Win32::UI::Input::Ime::{
    GCS_COMPSTR, ImmGetCompositionStringW, ImmGetContext, ImmReleaseContext,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, INPUT, INPUT_0, INPUT_KEYBOARD, IsWindowEnabled, KEYBD_EVENT_FLAGS,
    KEYBDINPUT, KEYEVENTF_KEYUP, SendInput, SetFocus, VIRTUAL_KEY, VK_CONTROL, VK_LBUTTON, VK_LWIN,
    VK_MENU, VK_RBUTTON, VK_RWIN, VK_SHIFT, VK_V,
};
use windows::Win32::UI::Shell::ITaskbarList;
use windows::Win32::UI::WindowsAndMessaging::{
    BringWindowToTop, DispatchMessageW, EVENT_SYSTEM_FOREGROUND, EnumChildWindows,
    EnumThreadWindows, GA_ROOT, GUI_INMENUMODE, GUITHREADINFO, GWL_EXSTYLE, GWL_STYLE, GetAncestor,
    GetClassNameW, GetCursorPos, GetForegroundWindow, GetGUIThreadInfo, GetMessageW,
    GetSystemMetrics, GetWindowLongPtrW, GetWindowRect, GetWindowThreadProcessId, HWND_TOPMOST,
    IDYES, IsIconic, IsWindow, IsWindowVisible, MB_ICONWARNING, MB_SETFOREGROUND, MB_TOPMOST,
    MB_YESNO, MSG, MessageBoxW, PM_NOREMOVE, PeekMessageW, SM_SWAPBUTTON, SMTO_ABORTIFHUNG,
    SMTO_ERRORONEXIT, SW_HIDE, SW_RESTORE, SW_SHOW, SWP_FRAMECHANGED, SWP_NOACTIVATE, SWP_NOMOVE,
    SWP_NOSIZE, SWP_NOZORDER, SWP_SHOWWINDOW, SendMessageTimeoutW, SetForegroundWindow,
    SetWindowLongPtrW, SetWindowPos, ShowWindow, ShowWindowAsync, TranslateMessage,
    WINEVENT_OUTOFCONTEXT, WINEVENT_SKIPOWNPROCESS, WM_CANCELMODE, WM_NULL, WS_CAPTION,
    WS_EX_APPWINDOW, WS_EX_NOACTIVATE, WS_EX_NOREDIRECTIONBITMAP, WS_EX_TOOLWINDOW, WS_MAXIMIZEBOX,
    WS_MINIMIZEBOX, WS_POPUP, WS_SYSMENU, WS_THICKFRAME,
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

fn is_application_frame_host(path: &str) -> bool {
    Path::new(path)
        .file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| name.eq_ignore_ascii_case("applicationframehost.exe"))
}

struct HostedChildSearch {
    host_pid: u32,
    core_pid: Option<u32>,
    fallback_pid: Option<u32>,
}

unsafe extern "system" fn find_hosted_child(child: HWND, lparam: LPARAM) -> BOOL {
    let state = unsafe { &mut *(lparam.0 as *mut HostedChildSearch) };
    let mut child_pid = 0u32;
    unsafe { GetWindowThreadProcessId(child, Some(&mut child_pid)) };
    if child_pid != 0 && child_pid != state.host_pid {
        if window_class(child).as_deref() == Some("Windows.UI.Core.CoreWindow") {
            state.core_pid = Some(child_pid);
            return BOOL(0);
        }
        if state.fallback_pid.is_none() {
            state.fallback_pid = Some(child_pid);
        }
    }
    BOOL(1)
}

fn hosted_uwp_pid(hwnd: HWND, host_pid: u32) -> Option<u32> {
    let mut search = HostedChildSearch {
        host_pid,
        core_pid: None,
        fallback_pid: None,
    };
    unsafe {
        let _ = EnumChildWindows(
            Some(hwnd),
            Some(find_hosted_child),
            LPARAM(&mut search as *mut _ as isize),
        );
    }
    search.core_pid.or(search.fallback_pid)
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
    let mut exe = process_path(pid);
    if (class == "ApplicationFrameWindow" || exe.as_deref().is_some_and(is_application_frame_host))
        && let Some(child_pid) = hosted_uwp_pid(hwnd, pid)
    {
        exe = process_path(child_pid);
    }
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

fn focused_child(hwnd: HWND, pid: u32) -> isize {
    let mut owner_pid = 0u32;
    let thread = unsafe { GetWindowThreadProcessId(hwnd, Some(&mut owner_pid)) };
    if thread == 0 || owner_pid != pid {
        return 0;
    }
    let mut info = GUITHREADINFO {
        cbSize: std::mem::size_of::<GUITHREADINFO>() as u32,
        ..Default::default()
    };
    if unsafe { GetGUIThreadInfo(thread, &mut info) }.is_err() {
        return 0;
    }
    let focus = info.hwndFocus;
    if focus.0.is_null() {
        return 0;
    }
    if unsafe { GetAncestor(focus, GA_ROOT) } == hwnd {
        focus.0 as isize
    } else {
        0
    }
}

fn snapshot(hwnd: HWND, pid: u32, exe: Option<String>) -> TargetSnapshot {
    let mut rect = RECT::default();
    let rect = unsafe { GetWindowRect(hwnd, &mut rect) }
        .ok()
        .and_then(|()| valid_rect(rect));
    let name = exe.as_deref().and_then(|path| app_name(Path::new(path)));
    let focus_hwnd = focused_child(hwnd, pid);
    TargetSnapshot {
        pid,
        hwnd: hwnd.0 as isize,
        focus_hwnd,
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
            *slot = Some(Remembered { target: snapshot() });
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

fn watch_hwnd_changed(last: &mut isize, current: isize) -> bool {
    if current == 0 {
        *last = 0;
        return false;
    }
    if *last == current {
        return false;
    }
    *last = current;
    true
}

static LAST_INSPECTED_HWND: AtomicIsize = AtomicIsize::new(0);

fn handle_foreground_event(hwnd: HWND) {
    let raw = hwnd.0 as isize;
    if raw == 0 {
        LAST_INSPECTED_HWND.store(0, Ordering::Release);
        return;
    }
    LAST_INSPECTED_HWND.store(raw, Ordering::Release);
    let mut slot = lock_remembered();
    let Inspected { kind, pid, exe } = inspect_window(hwnd);
    record_watch(&mut slot, kind, || snapshot(hwnd, pid, exe));
}

unsafe extern "system" fn foreground_event_proc(
    _hook: HWINEVENTHOOK,
    event: u32,
    hwnd: HWND,
    _id_object: i32,
    _id_child: i32,
    _id_event_thread: u32,
    _event_time: u32,
) {
    if event == EVENT_SYSTEM_FOREGROUND {
        handle_foreground_event(hwnd);
    }
}

/// Watches foreground changes using an out-of-context `EVENT_SYSTEM_FOREGROUND`
/// WinEvent hook so the remembered external application stays fresh with zero
/// idle polling. Falls back to bounded polling only if hook installation fails.
fn watch_foreground() {
    let hook = unsafe {
        SetWinEventHook(
            EVENT_SYSTEM_FOREGROUND,
            EVENT_SYSTEM_FOREGROUND,
            None,
            Some(foreground_event_proc),
            0,
            0,
            WINEVENT_OUTOFCONTEXT | WINEVENT_SKIPOWNPROCESS,
        )
    };
    if !hook.0.is_null() {
        let mut msg = MSG::default();
        while unsafe { GetMessageW(&mut msg, None, 0, 0) }.0 > 0 {
            let _ = unsafe { TranslateMessage(&msg) };
            unsafe { DispatchMessageW(&msg) };
        }
        unsafe {
            let _ = UnhookWinEvent(hook);
        }
        return;
    }
    let mut last_hwnd = 0isize;
    loop {
        thread::sleep(FOREGROUND_POLL_INTERVAL);
        let hwnd = unsafe { GetForegroundWindow() };
        if !watch_hwnd_changed(&mut last_hwnd, hwnd.0 as isize) {
            continue;
        }
        handle_foreground_event(hwnd);
    }
}

/// Resolves the current external foreground target and updates the remembered
/// slot when one is found. Short-circuits when the foreground HWND has not
/// changed to avoid `OpenProcess` / `QueryFullProcessImageNameW` on every tick.
pub fn remember_external_foreground() -> Option<TargetSnapshot> {
    start_foreground_watch();
    let hwnd = unsafe { GetForegroundWindow() };
    let raw = hwnd.0 as isize;
    if raw == 0 {
        LAST_INSPECTED_HWND.store(0, Ordering::Release);
        return None;
    }
    if LAST_INSPECTED_HWND.load(Ordering::Acquire) == raw {
        let slot = lock_remembered();
        return slot
            .as_ref()
            .filter(|remembered| remembered.target.hwnd == raw && is_alive(&remembered.target))
            .map(|remembered| remembered.target.clone());
    }
    let target = foreground_target();
    LAST_INSPECTED_HWND.store(raw, Ordering::Release);
    target
}

/// Target for a panel opened from the current foreground state. External
/// windows update the remembered slot, tray surfaces and an active own menu
/// fall back to the last remembered external window, plain own windows
/// preserve the remembered slot and return `None`, and desktop/shell surfaces
/// clear it.
pub fn panel_target() -> Option<TargetSnapshot> {
    panel_target_with_own_fallback(false)
}

/// Target for a panel opened from the system tray icon or tray menu.
/// When no standalone Clipmini window is open, a residual own foreground
/// window (such as the closed tray menu host) still falls back to the last
/// remembered external application.
pub fn panel_target_from_tray(allow_own_fallback: bool) -> Option<TargetSnapshot> {
    panel_target_with_own_fallback(allow_own_fallback)
}

fn panel_target_with_own_fallback(allow_own_fallback: bool) -> Option<TargetSnapshot> {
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
            if menu_active() || allow_own_fallback {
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

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ProcessIdentity {
    Verified(FrontmostApp),
    NoOwner,
    Indeterminate,
}

pub fn process_identity(pid: Option<u32>) -> ProcessIdentity {
    let Some(pid) = pid else {
        return ProcessIdentity::NoOwner;
    };
    let Some(exe) = (pid != 0).then(|| process_path(pid)).flatten() else {
        return ProcessIdentity::Indeterminate;
    };
    ProcessIdentity::Verified(FrontmostApp {
        pid,
        name: app_name(Path::new(&exe)),
        identity: Some(exe.clone()),
        exe: Some(exe),
    })
}

pub fn process_path(pid: u32) -> Option<String> {
    unsafe {
        let process = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
        let result = query_path(|buffer, size| {
            QueryFullProcessImageNameW(
                process,
                PROCESS_NAME_WIN32,
                PWSTR(buffer.as_mut_ptr()),
                size,
            )
            .map_err(|error| error.code())
        });
        let _ = CloseHandle(process);
        result
    }
}

fn query_path(
    mut query: impl FnMut(&mut [u16], &mut u32) -> Result<(), windows::core::HRESULT>,
) -> Option<String> {
    let mut initial = [0u16; 1024];
    let mut expanded = Vec::new();
    let mut buffer: &mut [u16] = &mut initial;
    loop {
        let mut size = buffer.len() as u32;
        match query(buffer, &mut size) {
            Ok(()) if size > 0 => return String::from_utf16(buffer.get(..size as usize)?).ok(),
            Err(code)
                if code == windows::Win32::Foundation::ERROR_INSUFFICIENT_BUFFER.to_hresult()
                    && buffer.len() < 32768 =>
            {
                let capacity = buffer.len() * 2;
                expanded.resize(capacity, 0);
                buffer = &mut expanded;
            }
            _ => return None,
        }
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

fn normalized_path(value: &str) -> Option<String> {
    let value = value.replace('/', "\\").to_lowercase();
    let value = if let Some(unc) = value.strip_prefix(r"\\?\unc\") {
        format!(r"\\{unc}")
    } else {
        value.strip_prefix(r"\\?\").unwrap_or(&value).to_owned()
    };
    let path = Path::new(&value);
    if !path.is_absolute()
        || value.ends_with('\\')
        || value.starts_with(r"\\.\")
        || value.contains(['"', '<', '>', '|', '?', '*'])
        || value.chars().any(char::is_control)
        || value.get(2..)?.contains(':')
    {
        return None;
    }
    let mut result = std::path::PathBuf::new();
    for component in path.components() {
        match component {
            std::path::Component::ParentDir => {
                if !result.pop() {
                    return None;
                }
            }
            _ => result.push(component),
        }
    }
    result.to_str().map(str::to_owned)
}

/// Bare historical values may be old window titles. Never infer a filename
/// from a title, relative path or the last words of a string.
pub fn matches_source(rule: &str, source: &str) -> bool {
    let rule = rule.trim();
    if rule.is_empty() {
        return false;
    }
    if rule.contains(['/', '\\', ':']) {
        return normalized_path(rule)
            .is_some_and(|path| normalized_path(source).as_ref() == Some(&path));
    }
    if !source.contains(['/', '\\', ':']) {
        return rule.to_lowercase() == source.to_lowercase();
    }
    let Some(path) = normalized_path(source) else {
        return false;
    };
    let path = Path::new(&path);
    let Some(file) = path.file_name().and_then(|s| s.to_str()) else {
        return false;
    };
    let rule = rule.to_lowercase();
    file == rule
        || file.strip_suffix(".exe") == Some(rule.as_str())
        || app_names(file)
            .iter()
            .any(|name| name.to_lowercase() == rule)
}

// Share exactly the same display-name folding as the search parser.
pub fn normalize_source_candidates(sources: &[String]) -> Vec<String> {
    crate::core::filters::normalize_source_candidates(sources)
}

/// Live identities may be filenames supplied by a process snapshot. The
/// historical matcher above deliberately treats bare values more cautiously.
pub fn matches_app(rule: &str, identity: &str) -> bool {
    if identity.contains(['/', '\\', ':']) {
        return matches_source(rule, identity);
    }
    let rule = rule.trim();
    if rule.is_empty() || rule.contains(['/', '\\', ':']) {
        return false;
    }
    let name = identity.to_lowercase();
    let rule = rule.to_lowercase();
    name == rule
        || name.strip_suffix(".exe") == Some(rule.as_str())
        || app_names(&name)
            .iter()
            .any(|alias| alias.to_lowercase() == rule)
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

const TARGET_FOCUS_SETTLE: Duration = Duration::from_millis(45);
const CHILD_FOCUS_SETTLE: Duration = Duration::from_millis(25);
const MOUSE_BUTTON_RELEASE_TIMEOUT: Duration = Duration::from_millis(300);
const FOCUS_POLL_TIMEOUT: Duration = Duration::from_millis(60);
const FOCUS_POLL_INTERVAL: Duration = Duration::from_millis(15);
const MENU_MASK_VK: VIRTUAL_KEY = VIRTUAL_KEY(0xE8);

fn send_target_message(hwnd: HWND, message: u32, timeout_ms: u32) -> bool {
    unsafe {
        SendMessageTimeoutW(
            hwnd,
            message,
            WPARAM(0),
            LPARAM(0),
            SMTO_ABORTIFHUNG | SMTO_ERRORONEXIT,
            timeout_ms,
            None,
        )
        .0 != 0
    }
}

fn needs_child_focus_restore(current_focus: isize, top_hwnd: isize, saved_focus: isize) -> bool {
    if saved_focus == 0 || current_focus == saved_focus {
        return false;
    }
    current_focus == 0 || (current_focus == top_hwnd && saved_focus != top_hwnd)
}

fn restore_child_focus_if_lost(target: &TargetSnapshot) -> bool {
    let own = own_pid();
    if target.pid == own || !is_foreground(target) {
        return false;
    }
    let top_hwnd = HWND(target.hwnd as *mut _);
    let mut pid = 0u32;
    let target_tid = unsafe { GetWindowThreadProcessId(top_hwnd, Some(&mut pid)) };
    if target_tid == 0 || pid != target.pid || pid == own {
        return false;
    }
    let mut info = GUITHREADINFO {
        cbSize: std::mem::size_of::<GUITHREADINFO>() as u32,
        ..Default::default()
    };
    if unsafe { GetGUIThreadInfo(target_tid, &mut info) }.is_err() {
        return false;
    }
    let mut adjusted = false;
    if info.flags.0 & GUI_INMENUMODE.0 != 0 {
        if !is_foreground(target) || !send_target_message(top_hwnd, WM_CANCELMODE, 100) {
            return false;
        }
        adjusted = true;
        if unsafe { GetGUIThreadInfo(target_tid, &mut info) }.is_err()
            || info.flags.0 & GUI_INMENUMODE.0 != 0
        {
            return adjusted;
        }
    }
    if !needs_child_focus_restore(info.hwndFocus.0 as isize, target.hwnd, target.focus_hwnd) {
        return adjusted;
    }
    let saved = HWND(target.focus_hwnd as *mut _);
    let valid_child = unsafe {
        let mut child_pid = 0u32;
        let child_tid = GetWindowThreadProcessId(saved, Some(&mut child_pid));
        IsWindow(Some(saved)).as_bool()
            && IsWindowVisible(saved).as_bool()
            && IsWindowEnabled(saved).as_bool()
            && child_pid == target.pid
            && child_tid == target_tid
            && GetAncestor(saved, GA_ROOT) == top_hwnd
    };
    if !valid_child {
        return adjusted;
    }
    unsafe {
        let mut msg = MSG::default();
        let _ = PeekMessageW(&mut msg, None, 0, 0, PM_NOREMOVE);
        let current = GetCurrentThreadId();
        if current != target_tid && AttachThreadInput(current, target_tid, true).as_bool() {
            if is_foreground(target) && GetAncestor(saved, GA_ROOT) == top_hwnd {
                let _ = SetFocus(Some(saved));
                adjusted = true;
            }
            let _ = AttachThreadInput(current, target_tid, false);
        }
    }
    adjusted
}

fn target_focus_ready(
    in_menu_mode: bool,
    current_active: isize,
    current_focus: isize,
    focus_root: isize,
    top_hwnd: isize,
    saved_focus: isize,
) -> bool {
    if in_menu_mode {
        return false;
    }
    // For apps where we captured a Win32 focus HWND inside the top-level window
    // (Win32, Chromium, Electron, Office, WPS, etc.), require focus to remain
    // inside that window before sending Ctrl+V.
    if saved_focus != 0 {
        return current_active == top_hwnd && current_focus != 0 && focus_root == top_hwnd;
    }
    // For hosts without a same-thread Win32 focus HWND (e.g. UWP /
    // ApplicationFrameWindow such as Windows 11 Notepad, or legacy consoles),
    // foreground ownership without menu mode is sufficient.
    true
}

fn primary_mouse_button_vk(swapped: bool) -> VIRTUAL_KEY {
    if swapped { VK_RBUTTON } else { VK_LBUTTON }
}

pub fn primary_mouse_button_down() -> bool {
    let swapped = unsafe { GetSystemMetrics(SM_SWAPBUTTON) != 0 };
    let vk = primary_mouse_button_vk(swapped);
    unsafe { GetAsyncKeyState(vk.0 as i32) as u16 & 0x8000 != 0 }
}

/// Waits for the target window's UI thread to process activation, clears any
/// stray menu mode, and restores child input focus if the target lost it.
pub fn wait_target_ready_for_paste(target: &TargetSnapshot) -> bool {
    if !is_foreground(target) {
        return false;
    }
    let started = Instant::now();
    loop {
        let primary_down = primary_mouse_button_down();
        if !primary_down {
            break;
        }
        if started.elapsed() >= MOUSE_BUTTON_RELEASE_TIMEOUT || !is_foreground(target) {
            return false;
        }
        thread::sleep(Duration::from_millis(10));
    }
    let top_hwnd = HWND(target.hwnd as *mut _);
    if !send_target_message(top_hwnd, WM_NULL, 120) {
        return false;
    }
    thread::sleep(TARGET_FOCUS_SETTLE);
    if !is_foreground(target) {
        return false;
    }
    if restore_child_focus_if_lost(target) {
        if !send_target_message(top_hwnd, WM_NULL, 80) {
            return false;
        }
        thread::sleep(CHILD_FOCUS_SETTLE);
    }
    let target_tid = unsafe { GetWindowThreadProcessId(top_hwnd, None) };
    if target_tid == 0 {
        return false;
    }
    let mut info = GUITHREADINFO {
        cbSize: std::mem::size_of::<GUITHREADINFO>() as u32,
        ..Default::default()
    };
    let deadline = Instant::now() + FOCUS_POLL_TIMEOUT;
    loop {
        if !is_foreground(target) || unsafe { GetGUIThreadInfo(target_tid, &mut info) }.is_err() {
            return false;
        }
        let in_menu_mode = info.flags.0 & GUI_INMENUMODE.0 != 0;
        let focus_root = if info.hwndFocus.0.is_null() {
            0
        } else {
            unsafe { GetAncestor(info.hwndFocus, GA_ROOT) }.0 as isize
        };
        if target_focus_ready(
            in_menu_mode,
            info.hwndActive.0 as isize,
            info.hwndFocus.0 as isize,
            focus_root,
            target.hwnd,
            target.focus_hwnd,
        ) {
            return is_foreground(target);
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if in_menu_mode || remaining.is_zero() {
            return false;
        }
        thread::sleep(FOCUS_POLL_INTERVAL.min(remaining));
    }
}

/// Sends a harmless unassigned virtual key while Alt or Win is held on global
/// hotkey activation so releasing Alt/Win cannot trigger the target app's menu
/// bar or Start Menu and steal focus from the active input box.
pub fn mask_hotkey_modifiers() {
    unsafe {
        let alt_or_win = GetAsyncKeyState(VK_MENU.0 as i32) as u16 & 0x8000 != 0
            || GetAsyncKeyState(VK_LWIN.0 as i32) as u16 & 0x8000 != 0
            || GetAsyncKeyState(VK_RWIN.0 as i32) as u16 & 0x8000 != 0;
        if !alt_or_win {
            return;
        }
        let inputs = [
            key_input(MENU_MASK_VK, KEYBD_EVENT_FLAGS(0)),
            key_input(MENU_MASK_VK, KEYEVENTF_KEYUP),
        ];
        let size = std::mem::size_of::<INPUT>() as i32;
        if SendInput(&inputs, size) == 1 {
            let _ = SendInput(&inputs[1..], size);
        }
    }
}

/// Transfers OS foreground ownership to `target` without blocking on the target
/// thread's message queue. Call this *before* hiding our own foreground window
/// so Clipmini hands off its foreground lock cleanly, then call
/// [`settle_restored_focus`] after hiding.
pub fn hand_off_foreground(target: &TargetSnapshot) -> bool {
    if target.pid == own_pid() {
        return false;
    }
    let hwnd = HWND(target.hwnd as *mut _);
    for attempt in 0..FOREGROUND_RESTORE_ATTEMPTS {
        if attempt > 0 {
            thread::sleep(FOREGROUND_RESTORE_DELAY);
        }
        if !is_alive(target) {
            return false;
        }
        let foreground = foreground_hwnd();
        if foreground == target.hwnd {
            return true;
        }
        // Never borrow the foreground queue of an app the user switched to.
        if !hwnd_is_own(foreground) {
            return false;
        }
        unsafe {
            if IsIconic(hwnd).as_bool() {
                let _ = ShowWindowAsync(hwnd, SW_RESTORE);
            }
            let _ = SetForegroundWindow(hwnd);
        }
        if is_foreground(target) {
            return true;
        }
    }
    false
}

/// Synchronizes with the restored target window and re-focuses its saved child
/// input control if activation left focus missing or on the outer frame.
pub fn settle_restored_focus(target: &TargetSnapshot) {
    if is_foreground(target) && send_target_message(HWND(target.hwnd as *mut _), WM_NULL, 60) {
        let _ = restore_child_focus_if_lost(target);
    }
}

thread_local! {
    static TASKBAR: std::cell::RefCell<Option<std::mem::ManuallyDrop<ITaskbarList>>> =
        const { std::cell::RefCell::new(None) };
}

const CLSID_TASKBAR_LIST: windows::core::GUID =
    windows::core::GUID::from_u128(0x56fdf344_fd6d_11d0_958a_006097c9a090);

/// Explicitly releases the thread-local `ITaskbarList` COM object while COM is
/// still initialized on the UI thread.
pub fn release_taskbar_list() {
    TASKBAR.with(|slot| {
        if let Some(mut taskbar) = slot.borrow_mut().take() {
            unsafe { std::mem::ManuallyDrop::drop(&mut taskbar) };
        }
    });
}

/// Removes the taskbar button even if the runtime rewrites the tool-window
/// extended style after activation. `DeleteTab` is idempotent.
pub fn hide_from_taskbar(hwnd: isize) {
    let hwnd = root_hwnd(hwnd);
    if hwnd == 0 {
        return;
    }
    let target = HWND(hwnd as *mut _);
    TASKBAR.with(|slot| {
        let mut slot = slot.borrow_mut();
        if slot.is_none() {
            unsafe {
                match CoCreateInstance::<_, ITaskbarList>(&CLSID_TASKBAR_LIST, None, CLSCTX_ALL) {
                    Ok(taskbar) if taskbar.HrInit().is_ok() => {
                        *slot = Some(std::mem::ManuallyDrop::new(taskbar));
                    }
                    Err(error)
                        if error.code() == windows::Win32::Foundation::CO_E_NOTINITIALIZED =>
                    {
                        // Initialize COM only when the calling thread has none,
                        // and balance it immediately without caching the pointer.
                        if CoInitializeEx(None, COINIT_APARTMENTTHREADED).is_ok() {
                            if let Ok(taskbar) = CoCreateInstance::<_, ITaskbarList>(
                                &CLSID_TASKBAR_LIST,
                                None,
                                CLSCTX_ALL,
                            ) && taskbar.HrInit().is_ok()
                            {
                                let _ = taskbar.DeleteTab(target);
                                drop(taskbar);
                            }
                            CoUninitialize();
                        }
                        return;
                    }
                    _ => return,
                }
            }
        }
        if let Some(taskbar) = slot.as_ref() {
            let _ = unsafe { taskbar.DeleteTab(target) };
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
        if !hwnd_is_own(hwnd.0 as isize) {
            return false;
        }
        make_tool_window(hwnd.0 as isize, true);
        if GetForegroundWindow() == hwnd {
            let _ = SetWindowPos(
                hwnd,
                Some(HWND_TOPMOST),
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
            );
            return true;
        }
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
        // Try normal activation first without attaching to the target thread so
        // the target app receives a standard WM_ACTIVATE(WA_INACTIVE) and keeps
        // its saved focused input control intact.
        if SetForegroundWindow(hwnd).as_bool() && GetForegroundWindow() == hwnd {
            return true;
        }
        let foreground = GetForegroundWindow();
        let foreground_thread = if foreground.0.is_null() {
            0
        } else {
            GetWindowThreadProcessId(foreground, None)
        };
        let current_thread = GetCurrentThreadId();
        // Only borrow foreground rights via AttachThreadInput when Windows'
        // foreground lock blocks direct activation, and never call SetFocus
        // while attached to the foreign thread (which clears its hwndFocus).
        if foreground_thread != 0
            && foreground_thread != current_thread
            && AttachThreadInput(current_thread, foreground_thread, true).as_bool()
        {
            let _ = BringWindowToTop(hwnd);
            let _ = SetForegroundWindow(hwnd);
            let _ = AttachThreadInput(current_thread, foreground_thread, false);
        }
        GetForegroundWindow() == hwnd
    }
}

/// Keep the hover preview out of the taskbar and prevent click activation.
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

/// Exclude passive surfaces such as hover previews and notification windows.
pub fn foreground_is_interactive_own(passive_windows: &[isize]) -> bool {
    let hwnd = foreground_hwnd();
    !passive_windows.contains(&hwnd) && hwnd_is_own(hwnd)
}

pub fn foreground_is_own() -> bool {
    foreground_is_interactive_own(&[])
}

/// True when the foreground window is a system tray or taskbar popup surface.
pub fn foreground_is_tray() -> bool {
    let hwnd = unsafe { GetForegroundWindow() };
    !hwnd.0.is_null() && window_class(hwnd).as_deref().is_some_and(tray_class)
}

const fn utf16_ascii<const N: usize>(bytes: &[u8; N]) -> [u16; N] {
    let mut out = [0u16; N];
    let mut i = 0;
    while i < N {
        out[i] = bytes[i] as u16;
        i += 1;
    }
    out
}

const POPUP_BRIDGE_CLASS: [u16; 42] =
    utf16_ascii(b"Microsoft.UI.Content.PopupWindowSiteBridge");

struct PopupSearch {
    found: bool,
}

unsafe extern "system" fn find_popup(hwnd: HWND, lparam: LPARAM) -> BOOL {
    let state = unsafe { &mut *(lparam.0 as *mut PopupSearch) };
    if unsafe { IsWindowVisible(hwnd) }.as_bool() {
        let mut buffer = [0u16; 64];
        let len = unsafe { GetClassNameW(hwnd, &mut buffer) };
        if len > 0 && &buffer[..len as usize] == POPUP_BRIDGE_CLASS.as_slice() {
            state.found = true;
            return BOOL(0);
        }
    }
    BOOL(1)
}

pub fn menu_active() -> bool {
    let active = unsafe {
        let mut state = PopupSearch { found: false };
        let panel = crate::platform::panel_keys::panel_hwnd();
        let ui_thread = if panel != 0 {
            GetWindowThreadProcessId(HWND(panel as *mut _), None)
        } else {
            GetCurrentThreadId()
        };
        if ui_thread != 0 {
            let _ = EnumThreadWindows(
                ui_thread,
                Some(find_popup),
                LPARAM(&mut state as *mut _ as isize),
            );
        }
        if state.found {
            true
        } else {
            let foreground = GetForegroundWindow();
            if foreground.0.is_null() {
                false
            } else {
                let mut pid = 0;
                let thread = GetWindowThreadProcessId(foreground, Some(&mut pid));
                if thread == 0 || pid != own_pid() {
                    false
                } else {
                    let mut info = GUITHREADINFO {
                        cbSize: std::mem::size_of::<GUITHREADINFO>() as u32,
                        ..Default::default()
                    };
                    GetGUIThreadInfo(thread, &mut info).is_ok()
                        && info.flags.0 & GUI_INMENUMODE.0 != 0
                }
            }
        }
    };
    crate::platform::panel_keys::set_menu_active(active);
    active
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
    if !hwnd_is_own(hwnd) {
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
            let mut dpi_x = 96u32;
            let mut dpi_y = 96u32;
            let dpi =
                if GetDpiForMonitor(monitor, MDT_EFFECTIVE_DPI, &mut dpi_x, &mut dpi_y).is_ok() {
                    dpi_x.max(96)
                } else {
                    target
                        .map(|target| GetDpiForWindow(HWND(target.hwnd as *mut _)))
                        .unwrap_or(96)
                        .max(96)
                };
            return (
                [
                    info.rcWork.left,
                    info.rcWork.top,
                    info.rcWork.right - info.rcWork.left,
                    info.rcWork.bottom - info.rcWork.top,
                ],
                dpi,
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

fn modifier_down() -> bool {
    [VK_CONTROL, VK_SHIFT, VK_MENU, VK_LWIN, VK_RWIN]
        .into_iter()
        .any(|key| unsafe { GetAsyncKeyState(key.0 as i32) < 0 })
}

pub fn wait_modifiers_released() -> bool {
    let started = Instant::now();
    while started.elapsed() < crate::config::MODIFIER_RELEASE_TIMEOUT {
        if !modifier_down() {
            return true;
        }
        thread::sleep(crate::config::MODIFIER_POLL_INTERVAL);
    }
    false
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct InputPrivilege {
    integrity_rid: u32,
    ui_access: bool,
}

fn blocks_input(source: InputPrivilege, target: InputPrivilege) -> bool {
    if target.integrity_rid > source.integrity_rid {
        return true;
    }
    target.integrity_rid == source.integrity_rid && target.ui_access && !source.ui_access
}

/// Returns `Some(true)` when UIPI blocks Clipmini from injecting input into
/// `target` (higher integrity level, same integrity with `UIAccess`, or an
/// alive target whose process token denies `PROCESS_QUERY_LIMITED_INFORMATION`),
/// `Some(false)` when input is permitted, or `None` when the target could not
/// be queried for another reason.
pub fn target_blocks_input(target: &TargetSnapshot) -> Option<bool> {
    let own = unsafe {
        let process = windows::Win32::System::Threading::GetCurrentProcess();
        token_privilege(process).ok()?
    };
    let check_pid = {
        let hwnd = HWND(target.hwnd as *mut _);
        let class = window_class(hwnd);
        if class.as_deref() == Some("ApplicationFrameWindow")
            || target.exe.as_deref().is_some_and(is_application_frame_host)
        {
            hosted_uwp_pid(hwnd, target.pid).unwrap_or(target.pid)
        } else {
            target.pid
        }
    };
    let result = unsafe {
        OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, check_pid).and_then(|process| {
            let result = token_privilege(process);
            let _ = CloseHandle(process);
            result
        })
    };
    match result {
        Ok(target_priv) => Some(blocks_input(own, target_priv)),
        Err(error) if error.code() == ERROR_ACCESS_DENIED.into() && is_alive(target) => Some(true),
        Err(_) => None,
    }
}

unsafe fn token_privilege(process: HANDLE) -> windows::core::Result<InputPrivilege> {
    unsafe {
        let mut token = HANDLE::default();
        OpenProcessToken(process, TOKEN_QUERY, &mut token)?;
        let result = (|| {
            let mut size = 0u32;
            let _ = GetTokenInformation(token, TokenIntegrityLevel, None, 0, &mut size);
            let mut buf = vec![0u64; (size as usize).div_ceil(size_of::<u64>()).max(1)];
            GetTokenInformation(
                token,
                TokenIntegrityLevel,
                Some(buf.as_mut_ptr().cast()),
                (buf.len() * size_of::<u64>()) as u32,
                &mut size,
            )?;
            let label = &*(buf.as_ptr() as *const TOKEN_MANDATORY_LABEL);
            let count = *GetSidSubAuthorityCount(label.Label.Sid);
            let integrity_rid = if count > 0 {
                *GetSidSubAuthority(label.Label.Sid, u32::from(count - 1))
            } else {
                0
            };
            let mut ui_access_raw = 0u32;
            let mut ui_size = 0u32;
            let ui_access = GetTokenInformation(
                token,
                TokenUIAccess,
                Some((&mut ui_access_raw as *mut u32).cast()),
                size_of::<u32>() as u32,
                &mut ui_size,
            )
            .is_ok()
                && ui_access_raw != 0;
            Ok(InputPrivilege {
                integrity_rid,
                ui_access,
            })
        })();
        let _ = CloseHandle(token);
        result
    }
}

fn key_input(vk: VIRTUAL_KEY, flags: KEYBD_EVENT_FLAGS) -> INPUT {
    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: vk,
                dwFlags: flags,
                ..Default::default()
            },
        },
    }
}

// Complete only the releases for key-down events Windows accepted. Never
// retry a V down, which could paste the same clipboard contents twice.
fn pending_keyups(sent: usize) -> std::ops::Range<usize> {
    match sent {
        1 | 3 => 3..4,
        2 => 2..4,
        _ => 4..4,
    }
}

pub fn send_paste() -> bool {
    if modifier_down() || primary_mouse_button_down() {
        return false;
    }
    let inputs = [
        key_input(VK_CONTROL, KEYBD_EVENT_FLAGS(0)),
        key_input(VK_V, KEYBD_EVENT_FLAGS(0)),
        key_input(VK_V, KEYEVENTF_KEYUP),
        key_input(VK_CONTROL, KEYEVENTF_KEYUP),
    ];
    let size = std::mem::size_of::<INPUT>() as i32;
    // One batch prevents physical input from interleaving with Ctrl+V.
    let sent = unsafe { SendInput(&inputs, size) } as usize;
    let releases = &inputs[pending_keyups(sent)];
    if releases.is_empty() {
        return sent == inputs.len();
    }
    let released = unsafe { SendInput(releases, size) } as usize;
    sent >= 2 && released == releases.len()
}

#[cfg(test)]
mod tests {
    #[test]
    fn exact_source_names_paths_and_aliases() {
        for rule in [
            "Google Chrome",
            "Chrome.exe",
            "CHROME",
            "c:/Apps/CHROME.exe",
        ] {
            assert!(matches_source(rule, r"C:\Apps\chrome.exe"));
        }
        assert!(matches_source("记事本", r"C:\Windows\notepad.exe"));
        assert!(matches_source("Word", r"C:\Office\winword.exe"));
        assert!(!matches_source("code", r"C:\Apps\xcode.exe"));
        assert!(!matches_source("code", "code.exe"));
        assert!(matches_app("code", "Code.exe"));
        assert!(matches_app("记事本", "notepad.exe"));
        assert!(!matches_app("code", "xcode.exe"));
        assert!(!matches_source("Word", "report - Word"));
        assert!(!matches_source("code", r"C:\Apps\code.exe - report"));
        assert!(!matches_source("Word", r"Document\winword.exe"));
        assert!(!matches_source(r"C:\Apps\code.exe", r"D:\Apps\code.exe"));
        assert!(matches_source("Word", "word"));
        assert_eq!(
            normalize_source_candidates(&["Éditeur Pro".into(), r"D:\éditeur PRO.exe".into()]),
            ["Éditeur Pro"]
        );
    }

    #[test]
    fn query_path_retries_only_insufficient_buffer_and_is_bounded() {
        let mut sizes = vec![];
        let small = windows::Win32::Foundation::ERROR_INSUFFICIENT_BUFFER.to_hresult();
        let path = query_path(|buffer, n| {
            sizes.push(buffer.len());
            if buffer.len() < 1056 {
                return Err(small);
            }
            buffer[..1056].fill(65);
            *n = 1056;
            Ok(())
        });
        assert_eq!(sizes, [1024, 2048]);
        assert_eq!(path.unwrap().len(), 1056);
        assert!(
            query_path(|buffer, _| {
                sizes.push(buffer.len());
                Err(small)
            })
            .is_none()
        );
        assert_eq!(sizes.last(), Some(&32768));
        assert!(query_path(|_, _| Err(ERROR_ACCESS_DENIED.to_hresult())).is_none());
        assert_eq!(process_identity(Some(0)), ProcessIdentity::Indeterminate);
    }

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
            assert!(
                !desktop_class(class),
                "{class} should not be a desktop class"
            );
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
            assert!(
                !desktop_class(class),
                "{class} should not be a desktop class"
            );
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
            assert!(
                !desktop_class(class),
                "{class} should not be a desktop class"
            );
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
            assert!(
                !shell_block_process(path),
                "{path} should not be a shell host"
            );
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
            focus_hwnd: 0,
            exe: Some(r"C:\Windows\explorer.exe".into()),
            name: None,
            window_rect: None,
            identity: None,
        }
    }

    #[test]
    fn partial_paste_releases_only_keys_still_down() {
        assert!(pending_keyups(0).is_empty());
        assert_eq!(pending_keyups(1), 3..4);
        assert_eq!(pending_keyups(2), 2..4);
        assert_eq!(pending_keyups(3), 3..4);
        assert!(pending_keyups(4).is_empty());
    }

    #[test]
    fn child_focus_restore_only_triggers_when_focus_is_missing_or_on_top_frame() {
        assert!(!needs_child_focus_restore(0, 100, 0));
        assert!(!needs_child_focus_restore(200, 100, 200));
        assert!(needs_child_focus_restore(0, 100, 200));
        assert!(needs_child_focus_restore(0, 100, 100));
        assert!(needs_child_focus_restore(100, 100, 200));
        assert!(!needs_child_focus_restore(100, 100, 100));
        assert!(!needs_child_focus_restore(300, 100, 200));
    }

    #[test]
    fn target_focus_ready_allows_uwp_or_console_hosts_without_saved_child_focus() {
        // Menu mode always blocks Ctrl+V.
        assert!(!target_focus_ready(true, 100, 200, 100, 100, 200));
        assert!(!target_focus_ready(true, 0, 0, 0, 100, 0));
        // Standard Win32/Electron app with saved focus requires focus inside top_hwnd.
        assert!(target_focus_ready(false, 100, 200, 100, 100, 200));
        assert!(!target_focus_ready(false, 100, 0, 0, 100, 200));
        assert!(!target_focus_ready(false, 999, 200, 100, 100, 200));
        assert!(!target_focus_ready(false, 100, 200, 999, 100, 200));
        // UWP / ApplicationFrameWindow / console without same-thread focus HWND.
        assert!(target_focus_ready(false, 555, 0, 0, 100, 0));
        assert!(target_focus_ready(false, 555, 666, 555, 100, 0));
    }

    #[test]
    fn handoff_rejects_own_and_destroyed_windows() {
        assert!(!hand_off_foreground(&test_target(1234, own_pid())));
        let destroyed = TargetSnapshot {
            pid: own_pid().wrapping_add(1),
            hwnd: 0,
            ..test_target(0, 0)
        };
        assert!(!hand_off_foreground(&destroyed));
    }

    #[test]
    fn primary_mouse_button_respects_swap_setting() {
        assert_eq!(primary_mouse_button_vk(false), VK_LBUTTON);
        assert_eq!(primary_mouse_button_vk(true), VK_RBUTTON);
    }

    #[test]
    fn watch_hwnd_short_circuits_unchanged_and_resets_on_null() {
        let mut last = 0isize;
        assert!(!watch_hwnd_changed(&mut last, 0));
        assert!(watch_hwnd_changed(&mut last, 100));
        assert!(!watch_hwnd_changed(&mut last, 100));
        assert!(watch_hwnd_changed(&mut last, 200));
        assert!(!watch_hwnd_changed(&mut last, 0));
        assert_eq!(last, 0);
        assert!(watch_hwnd_changed(&mut last, 200));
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

        record_watch(&mut slot, WindowKind::External, || TargetSnapshot {
            name: Some("refreshed".into()),
            ..test_target(10, 100)
        });
        let refreshed = slot.as_ref().expect("external target should be updated");
        assert_eq!(refreshed.target.name.as_deref(), Some("refreshed"));

        record_watch(&mut slot, WindowKind::External, || test_target(20, 200));
        let replaced = slot
            .as_ref()
            .expect("new external target should be remembered");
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

    #[test]
    fn uipi_compares_integrity_level_and_ui_access() {
        let low = InputPrivilege {
            integrity_rid: 0x1000,
            ui_access: false,
        };
        let medium = InputPrivilege {
            integrity_rid: 0x2000,
            ui_access: false,
        };
        let medium_ui = InputPrivilege {
            integrity_rid: 0x2000,
            ui_access: true,
        };
        let high = InputPrivilege {
            integrity_rid: 0x3000,
            ui_access: false,
        };
        assert!(!blocks_input(medium, low));
        assert!(!blocks_input(medium, medium));
        assert!(blocks_input(medium, medium_ui));
        assert!(!blocks_input(medium_ui, medium_ui));
        assert!(blocks_input(medium, high));
        assert!(blocks_input(medium_ui, high));
        assert!(!blocks_input(high, medium_ui));
    }

    #[test]
    fn detects_application_frame_host_exe() {
        assert!(is_application_frame_host(
            r"C:\Windows\System32\ApplicationFrameHost.exe"
        ));
        assert!(!is_application_frame_host(r"C:\Windows\explorer.exe"));
    }
}
