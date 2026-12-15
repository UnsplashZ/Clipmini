//! Native Win32 popup menu for interactive sequential paste.

use windows::Win32::Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreatePopupMenu, CreateWindowExW, DefWindowProcW, DestroyMenu, DestroyWindow,
    GetCursorPos, IsWindow, MF_GRAYED, MF_SEPARATOR, MF_STRING, PostMessageW, RegisterClassW,
    SetForegroundWindow, TPM_LEFTALIGN, TPM_NONOTIFY, TPM_RETURNCMD, TPM_TOPALIGN,
    TrackPopupMenuEx, WINDOW_EX_STYLE, WM_NULL, WNDCLASSW, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW,
    WS_POPUP,
};
use windows::core::PCWSTR;

pub struct Entry {
    pub label: String,
    pub enabled: bool,
    /// `None` inserts a separator instead of a command.
    pub command: Option<u32>,
}

unsafe extern "system" fn menu_owner_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
}

fn create_menu_owner(x: i32, y: i32) -> Option<HWND> {
    unsafe {
        let module = GetModuleHandleW(PCWSTR::null()).ok()?;
        let hinstance = HINSTANCE::from(module);
        let class_name: Vec<u16> = "ClipminiSequenceMenuOwner\0".encode_utf16().collect();
        let wc = WNDCLASSW {
            lpfnWndProc: Some(menu_owner_wnd_proc),
            hInstance: hinstance,
            lpszClassName: PCWSTR(class_name.as_ptr()),
            ..Default::default()
        };
        let _ = RegisterClassW(&wc);
        CreateWindowExW(
            WINDOW_EX_STYLE(WS_EX_TOOLWINDOW.0 | WS_EX_NOACTIVATE.0),
            PCWSTR(class_name.as_ptr()),
            PCWSTR::null(),
            WS_POPUP,
            x,
            y,
            0,
            0,
            None,
            None,
            Some(hinstance),
            None,
        )
        .ok()
    }
}

pub fn show(hwnd: isize, entries: &[Entry]) -> Option<u32> {
    unsafe {
        let mut point = POINT::default();
        let _ = GetCursorPos(&mut point);
        let existing = if hwnd != 0 {
            let candidate = HWND(hwnd as *mut core::ffi::c_void);
            IsWindow(Some(candidate)).as_bool().then_some(candidate)
        } else {
            None
        };
        let owned = if existing.is_none() {
            create_menu_owner(point.x, point.y)
        } else {
            None
        };
        let owner = existing.or(owned)?;
        let menu = match CreatePopupMenu() {
            Ok(menu) => menu,
            Err(_) => {
                if let Some(temp) = owned {
                    let _ = DestroyWindow(temp);
                }
                return None;
            }
        };
        for entry in entries {
            match entry.command {
                None => {
                    let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
                }
                Some(command) => {
                    let mut wide: Vec<u16> = entry.label.encode_utf16().collect();
                    wide.push(0);
                    let flags = if entry.enabled {
                        MF_STRING
                    } else {
                        MF_STRING | MF_GRAYED
                    };
                    let _ = AppendMenuW(
                        menu,
                        flags,
                        command as usize,
                        PCWSTR(wide.as_ptr()),
                    );
                }
            }
        }
        let _ = SetForegroundWindow(owner);
        let selected = TrackPopupMenuEx(
            menu,
            (TPM_RETURNCMD | TPM_NONOTIFY | TPM_LEFTALIGN | TPM_TOPALIGN).0,
            point.x,
            point.y,
            owner,
            None,
        );
        let _ = PostMessageW(Some(owner), WM_NULL, WPARAM(0), LPARAM(0));
        let _ = DestroyMenu(menu);
        if let Some(temp) = owned {
            let _ = DestroyWindow(temp);
        }
        let command = selected.0 as u32;
        (command != 0).then_some(command)
    }
}
