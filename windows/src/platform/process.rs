//! Foreground target capture, focus restoration, elevation checks and key injection.

use std::path::Path;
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
    GetWindowLongPtrW, GetWindowRect, GetWindowTextW, GetWindowThreadProcessId, HWND_TOPMOST,
    IDYES, IsWindow, IsWindowVisible, MB_ICONWARNING, MB_SETFOREGROUND, MB_TOPMOST, MB_YESNO,
    MessageBoxW, SW_HIDE, SW_SHOW, SWP_FRAMECHANGED, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE,
    SWP_NOZORDER, SWP_SHOWWINDOW, SetForegroundWindow, SetWindowLongPtrW, SetWindowPos, ShowWindow,
    SwitchToThisWindow, WS_CAPTION, WS_EX_APPWINDOW, WS_EX_NOACTIVATE, WS_EX_NOREDIRECTIONBITMAP,
    WS_EX_TOOLWINDOW, WS_EX_TRANSPARENT, WS_MAXIMIZEBOX, WS_MINIMIZEBOX, WS_POPUP, WS_SYSMENU,
    WS_THICKFRAME,
};
use windows::core::{BOOL, PCWSTR, PWSTR};
use windows_reactor::ScreenPoint;

use crate::config::TargetSnapshot;

pub fn own_pid() -> u32 {
    unsafe { GetCurrentProcessId() }
}

pub fn foreground_target() -> Option<TargetSnapshot> {
    unsafe {
        let hwnd = GetForegroundWindow();
        if hwnd.0.is_null() {
            return None;
        }
        let mut pid = 0u32;
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
        if pid == 0 || pid == own_pid() {
            return None;
        }
        let exe = process_path(pid);
        let mut title = [0u16; 256];
        let len = GetWindowTextW(hwnd, &mut title);
        let title = String::from_utf16_lossy(&title[..len.max(0) as usize]);
        let mut rect = RECT::default();
        let _ = GetWindowRect(hwnd, &mut rect);
        let name = exe.as_deref().and_then(|path| app_name(Path::new(path)));
        Some(TargetSnapshot {
            pid,
            hwnd: hwnd.0 as isize,
            identity: exe.clone(),
            exe,
            name: name.or((!title.trim().is_empty()).then_some(title)),
            window_rect: Some([rect.left, rect.top, rect.right, rect.bottom]),
        })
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

pub fn app_name(path: &Path) -> Option<String> {
    let zh = crate::platform::time::preferred_chinese();
    let file = path.file_name()?.to_string_lossy().to_ascii_lowercase();
    let friendly = match file.as_str() {
        "excel.exe" => "Excel",
        "winword.exe" => "Word",
        "et.exe" => {
            if zh {
                "WPS 表格"
            } else {
                "WPS Spreadsheets"
            }
        }
        "wps.exe" => "WPS",
        "notepad.exe" => {
            if zh {
                "记事本"
            } else {
                "Notepad"
            }
        }
        "chrome.exe" => "Google Chrome",
        "msedge.exe" => "Microsoft Edge",
        "firefox.exe" => "Firefox",
        "code.exe" => "Visual Studio Code",
        "windowsterminal.exe" | "wt.exe" => "Windows Terminal",
        "explorer.exe" => {
            if zh {
                "文件资源管理器"
            } else {
                "File Explorer"
            }
        }
        "1password.exe" => "1Password",
        "bitwarden.exe" => "Bitwarden",
        _ => return Some(path.file_stem()?.to_string_lossy().to_string()),
    };
    Some(friendly.to_string())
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

pub fn is_alive(target: &TargetSnapshot) -> bool {
    if target.pid == 0 {
        return false;
    }
    unsafe {
        if !IsWindow(Some(HWND(target.hwnd as *mut _))).as_bool() {
            return process_path(target.pid).is_some();
        }
    }
    true
}

pub fn is_foreground(target: &TargetSnapshot) -> bool {
    unsafe {
        let hwnd = GetForegroundWindow();
        if hwnd.0 as isize == target.hwnd {
            return true;
        }
        let mut pid = 0u32;
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
        pid == target.pid
    }
}

pub fn restore_foreground(target: &TargetSnapshot) -> bool {
    unsafe {
        let hwnd = HWND(target.hwnd as *mut _);
        if !IsWindow(Some(hwnd)).as_bool() {
            return false;
        }
        if SetForegroundWindow(hwnd).as_bool() {
            return true;
        }
        let mut pid = 0u32;
        let tid = GetWindowThreadProcessId(hwnd, Some(&mut pid));
        let current = GetCurrentThreadId();
        if tid != 0 && AttachThreadInput(current, tid, true).as_bool() {
            let ok = SetForegroundWindow(hwnd).as_bool();
            let _ = AttachThreadInput(current, tid, false);
            return ok;
        }
        false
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

pub fn make_toast_window(hwnd: isize) {
    make_tool_window(hwnd, true);
    let hwnd = root_hwnd(hwnd);
    if hwnd == 0 {
        return;
    }
    unsafe {
        let hwnd = HWND(hwnd as *mut _);
        let ex = GetWindowLongPtrW(hwnd, GWL_EXSTYLE);
        SetWindowLongPtrW(
            hwnd,
            GWL_EXSTYLE,
            ex | WS_EX_NOACTIVATE.0 as isize
                | WS_EX_TOOLWINDOW.0 as isize
                | WS_EX_TRANSPARENT.0 as isize,
        );
        let _ = SetWindowPos(
            hwnd,
            Some(HWND_TOPMOST),
            0,
            0,
            0,
            0,
            SWP_FRAMECHANGED | SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
        );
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

/// True when the foreground window belongs to this process (panel, preview,
/// OCR, settings or a WinUI popup owned by the app).
pub fn foreground_is_own() -> bool {
    unsafe {
        let hwnd = GetForegroundWindow();
        if hwnd.0.is_null() {
            return false;
        }
        let mut pid = 0u32;
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
        pid == own_pid()
    }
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
        let thread = GetWindowThreadProcessId(foreground, None);
        if thread == 0 {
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
    if unsafe { GetWindowRect(HWND(hwnd as *mut _), &mut rect) }.is_ok() {
        Some([rect.left, rect.top, rect.right, rect.bottom])
    } else {
        None
    }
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
        token_elevated(process)
    }
}

pub fn target_elevated(target: &TargetSnapshot) -> bool {
    unsafe {
        let Ok(process) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, target.pid) else {
            return false;
        };
        let elevated = token_elevated(process);
        let _ = CloseHandle(process);
        elevated
    }
}

unsafe fn token_elevated(process: HANDLE) -> bool {
    unsafe {
        let mut token = HANDLE::default();
        if OpenProcessToken(process, TOKEN_QUERY, &mut token).is_err() {
            return false;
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
        ok && elevation.TokenIsElevated != 0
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
