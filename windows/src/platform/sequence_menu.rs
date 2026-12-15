//! Native Win32 popup menu for interactive sequential paste.

use windows::Win32::Foundation::{HWND, LPARAM, POINT};
use windows::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreatePopupMenu, DestroyMenu, GetCursorPos, MF_GRAYED, MF_SEPARATOR, MF_STRING,
    PostMessageW, SetForegroundWindow, TPM_LEFTALIGN, TPM_NONOTIFY, TPM_RETURNCMD, TPM_TOPALIGN,
    TrackPopupMenuEx, WM_NULL,
};
use windows::core::PCWSTR;

pub struct Entry {
    pub label: String,
    pub enabled: bool,
    /// `None` inserts a separator instead of a command.
    pub command: Option<u32>,
}

pub fn show(hwnd: isize, entries: &[Entry]) -> Option<u32> {
    if hwnd == 0 {
        return None;
    }
    let hwnd = HWND(hwnd as *mut core::ffi::c_void);
    unsafe {
        let menu = CreatePopupMenu().ok()?;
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
        let mut point = POINT::default();
        let _ = GetCursorPos(&mut point);
        let _ = SetForegroundWindow(hwnd);
        let selected = TrackPopupMenuEx(
            menu,
            (TPM_RETURNCMD | TPM_NONOTIFY | TPM_LEFTALIGN | TPM_TOPALIGN).0,
            point.x,
            point.y,
            hwnd,
            None,
        );
        let _ = PostMessageW(Some(hwnd), WM_NULL, windows::Win32::Foundation::WPARAM(0), LPARAM(0));
        let _ = DestroyMenu(menu);
        let command = selected.0 as u32;
        (command != 0).then_some(command)
    }
}
