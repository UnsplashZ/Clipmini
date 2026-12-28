//! Native Win32 popup menu for interactive sequential paste.

use windows::Win32::Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreatePopupMenu, CreateWindowExW, DefWindowProcW, DestroyMenu, DestroyWindow,
    GetCursorPos, GetForegroundWindow, MF_GRAYED, MF_SEPARATOR, MF_STRING, PostMessageW,
    RegisterClassW, SetForegroundWindow, TPM_LEFTALIGN, TPM_NONOTIFY, TPM_RETURNCMD, TPM_TOPALIGN,
    TrackPopupMenuEx, WM_NULL, WNDCLASSW, WS_EX_TOOLWINDOW, WS_POPUP,
};
use windows::core::PCWSTR;

use crate::config::TargetSnapshot;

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
            WS_EX_TOOLWINDOW,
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

/// Called synchronously with true before entering the modal loop and false
/// on return, including cancellation. Re-check the clipboard before restoring
/// any suspended HUD or tray guidance.
pub fn show_with_visibility(
    entries: &[Entry],
    target: &TargetSnapshot,
    mut visible: impl FnMut(bool),
) -> Option<u32> {
    unsafe {
        let mut point = POINT::default();
        let _ = GetCursorPos(&mut point);
        let owner = create_menu_owner(point.x, point.y)?;
        let menu = match CreatePopupMenu() {
            Ok(menu) => menu,
            Err(_) => {
                let _ = DestroyWindow(owner);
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
                    let _ = AppendMenuW(menu, flags, command as usize, PCWSTR(wide.as_ptr()));
                }
            }
        }
        visible(true);
        let _ = SetForegroundWindow(owner);
        let selected = TrackPopupMenuEx(
            menu,
            (TPM_RETURNCMD | TPM_NONOTIFY | TPM_LEFTALIGN | TPM_TOPALIGN).0,
            point.x,
            point.y,
            owner,
            None,
        );
        visible(false);
        let _ = PostMessageW(Some(owner), WM_NULL, WPARAM(0), LPARAM(0));
        let _ = DestroyMenu(menu);
        // A click outside the menu can activate another app. Only the menu
        // owner may return foreground to the saved target on dismissal.
        let restored =
            GetForegroundWindow() == owner && crate::platform::process::hand_off_foreground(target);
        let _ = DestroyWindow(owner);
        if restored {
            crate::platform::process::settle_restored_focus(target);
        }
        let command = selected.0 as u32;
        (command != 0).then_some(command)
    }
}
