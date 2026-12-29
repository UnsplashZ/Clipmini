//! Passive feedback window. Only the message thread owns the window and GDI
//! objects. No caller-provided pointer is ever dereferenced by the wndproc.

use std::cell::Cell;
use std::sync::Mutex;
use std::sync::atomic::{AtomicIsize, Ordering};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{
    COLORREF, ERROR_CLASS_ALREADY_EXISTS, GetLastError, HINSTANCE, HWND, LPARAM, LRESULT, POINT,
    RECT, SIZE, WPARAM,
};
use windows::Win32::Graphics::Gdi::*;
#[cfg(not(test))]
use windows::Win32::System::DataExchange::{
    AddClipboardFormatListener, RemoveClipboardFormatListener,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::HiDpi::{
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetThreadDpiAwarenessContext,
    SystemParametersInfoForDpi,
};
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{PCWSTR, w};

pub struct ToastSpec {
    pub text: String,
    /// Physical pixels [left, top, width, height] from process::work_area.
    pub monitor_work_area: [i32; 4],
    pub dpi: u32,
    pub dark: bool,
    pub high_contrast: bool,
    pub duration_ms: u32,
    pub expected_sequence: Option<u32>,
}

static THREAD: Mutex<Option<JoinHandle<()>>> = Mutex::new(None);
static WINDOW: AtomicIsize = AtomicIsize::new(0);
static PENDING: Mutex<Option<ToastSpec>> = Mutex::new(None);
const SHOW: u32 = WM_APP + 1;
const HIDE: u32 = WM_APP + 2;
const TIMER: usize = 1;

#[derive(Clone, Copy)]
struct Active {
    deadline: Instant,
    sequence: Option<u32>,
}

impl Active {
    fn expired_with(self, now: Instant, matches: impl FnOnce(u32) -> bool) -> bool {
        now >= self.deadline || self.sequence.is_some_and(|expected| !matches(expected))
    }

    #[cfg(test)]
    fn expired(self, now: Instant, sequence: u32) -> bool {
        self.expired_with(now, |expected| expected == sequence)
    }
}

fn sequence_matches_or_unavailable(
    expected: u32,
    current: Option<u32>,
    matches: impl FnOnce(u32) -> bool,
) -> bool {
    current.is_none() || matches(expected)
}

fn clipboard_sequence_valid(expected: u32) -> bool {
    sequence_matches_or_unavailable(
        expected,
        super::clipboard::sequence(),
        super::clipboard::sequence_matches,
    )
}

thread_local! {
    static ACTIVE: Cell<Option<Active>> = const { Cell::new(None) };
}

pub fn high_contrast() -> bool {
    use windows::Win32::UI::Accessibility::{HCF_HIGHCONTRASTON, HIGHCONTRASTW};
    let mut contrast = HIGHCONTRASTW {
        cbSize: size_of::<HIGHCONTRASTW>() as u32,
        ..Default::default()
    };
    (unsafe {
        SystemParametersInfoW(
            SPI_GETHIGHCONTRAST,
            contrast.cbSize,
            Some((&raw mut contrast).cast()),
            Default::default(),
        )
        .is_ok()
    }) && contrast.dwFlags.contains(HCF_HIGHCONTRASTON)
}

pub fn hwnd() -> Option<isize> {
    let raw = WINDOW.load(Ordering::Acquire);
    (raw != 0).then_some(raw)
}

/// Enqueue feedback on the toast thread without blocking the UI thread.
pub fn show(spec: ToastSpec) -> Result<(), &'static str> {
    let mut worker = THREAD.lock().unwrap_or_else(|e| e.into_inner());
    if hwnd().is_none() {
        let (tx, rx) = std::sync::mpsc::channel();
        *worker = Some(
            thread::Builder::new()
                .name("clipmini-toast".into())
                .spawn(move || pump(tx))
                .map_err(|_| "Cannot start feedback thread")?,
        );
        rx.recv().map_err(|_| "Cannot initialize feedback window")?;
    }
    let window = HWND(hwnd().ok_or("Feedback window closed")? as *mut _);
    *PENDING.lock().unwrap_or_else(|e| e.into_inner()) = Some(spec);
    if unsafe { PostMessageW(Some(window), SHOW, WPARAM(0), LPARAM(0)) }.is_err() {
        PENDING.lock().unwrap_or_else(|e| e.into_inner()).take();
        return Err("Cannot display feedback");
    }
    Ok(())
}

pub fn hide() {
    let _guard = THREAD.lock().unwrap_or_else(|e| e.into_inner());
    PENDING.lock().unwrap_or_else(|e| e.into_inner()).take();
    if let Some(raw) = hwnd() {
        let _ = unsafe { PostMessageW(Some(HWND(raw as *mut _)), HIDE, WPARAM(0), LPARAM(0)) };
    }
}

pub fn shutdown() {
    let mut worker = THREAD.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(raw) = hwnd() {
        unsafe { SendMessageW(HWND(raw as *mut _), WM_CLOSE, None, None) };
    }
    if let Some(handle) = worker.take() {
        let _ = handle.join();
    }
}

fn pump(ready: std::sync::mpsc::Sender<()>) {
    unsafe {
        if SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2)
            .0
            .is_null()
        {
            return;
        }
        let Ok(module) = GetModuleHandleW(PCWSTR::null()) else {
            return;
        };
        let class = WNDCLASSW {
            hInstance: HINSTANCE::from(module),
            lpfnWndProc: Some(window_proc),
            lpszClassName: w!("ClipminiPassiveToast"),
            ..Default::default()
        };
        if RegisterClassW(&class) == 0 && GetLastError() != ERROR_CLASS_ALREADY_EXISTS {
            return;
        }
        let Ok(window) = CreateWindowExW(
            WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW | WS_EX_TOPMOST | WS_EX_TRANSPARENT | WS_EX_LAYERED,
            class.lpszClassName,
            PCWSTR::null(),
            WS_POPUP,
            0,
            0,
            0,
            0,
            None,
            None,
            Some(class.hInstance),
            None,
        ) else {
            return;
        };
        #[cfg(not(test))]
        if AddClipboardFormatListener(window).is_err() {
            let _ = DestroyWindow(window);
            return;
        }
        WINDOW.store(window.0 as isize, Ordering::Release);
        if ready.send(()).is_ok() {
            let mut msg = MSG::default();
            while GetMessageW(&mut msg, None, 0, 0).0 > 0 {
                DispatchMessageW(&msg);
            }
        }
        if WINDOW.load(Ordering::Acquire) == window.0 as isize {
            let _ = DestroyWindow(window);
        }
    }
}

fn dismiss(window: HWND) {
    if ACTIVE.take().is_some() {
        unsafe {
            let _ = KillTimer(Some(window), TIMER);
            let _ = ShowWindow(window, SW_HIDE);
        }
    }
}

unsafe extern "system" fn window_proc(window: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    unsafe {
        match msg {
            SHOW => {
                let spec = PENDING.lock().unwrap_or_else(|e| e.into_inner()).take();
                let Some(spec) = spec else { return LRESULT(0) };
                dismiss(window);
                if render(window, &spec).is_err() {
                    return LRESULT(0);
                }
                let active = Active {
                    deadline: Instant::now() + Duration::from_millis(spec.duration_ms.into()),
                    sequence: spec.expected_sequence,
                };
                // A clipboard change while painting must not flash stale instructions.
                if active.expired_with(Instant::now(), clipboard_sequence_valid) {
                    return LRESULT(1);
                }
                if SetTimer(Some(window), TIMER, spec.duration_ms, None) == 0 {
                    return LRESULT(0);
                }
                ACTIVE.set(Some(active));
                let _ = ShowWindow(window, SW_SHOWNOACTIVATE);
                return LRESULT(1);
            }
            HIDE => dismiss(window),
            WM_TIMER | WM_CLIPBOARDUPDATE => {
                if let Some(active) = ACTIVE.get() {
                    let now = Instant::now();
                    if active.expired_with(now, clipboard_sequence_valid) {
                        dismiss(window);
                    } else if msg == WM_TIMER {
                        // An old queued timer may arrive after replacement.
                        let ms = (active.deadline - now).as_millis().max(1) as u32;
                        if SetTimer(Some(window), TIMER, ms, None) == 0 {
                            dismiss(window);
                        }
                    }
                }
            }
            WM_NCHITTEST => return LRESULT(HTTRANSPARENT as isize),
            WM_MOUSEACTIVATE => return LRESULT(MA_NOACTIVATE as isize),
            WM_DESTROY => {
                WINDOW.store(0, Ordering::Release);
                #[cfg(not(test))]
                let _ = RemoveClipboardFormatListener(window);
                PostQuitMessage(0);
            }
            _ => return DefWindowProcW(window, msg, wp, lp),
        }
        LRESULT(0)
    }
}

fn scale(dip: i32, dpi: u32) -> i32 {
    (dip * dpi.clamp(96, 768) as i32 + 48) / 96
}

struct Layout {
    origin: POINT,
    size: SIZE,
    text: RECT,
    radius: i32,
}

fn layout([left, top, width, height]: [i32; 4], dpi: u32, measured: SIZE) -> Option<Layout> {
    let px = |dip| scale(dip, dpi);
    if width < px(96) || height < px(64) || measured.cx <= 0 || measured.cy <= 0 {
        return None;
    }
    let cx = (measured.cx.saturating_add(px(40)))
        .min(px(560))
        .min(width - px(24));
    let cy = measured.cy.checked_add(px(24))?;
    if cy > px(160).min(height - px(16)) {
        return None;
    }
    Some(Layout {
        origin: POINT {
            x: left.checked_add((width - cx) / 2)?,
            y: top.checked_add((height - cy - px(48)).max(px(8)))?,
        },
        size: SIZE { cx, cy },
        text: RECT {
            left: px(20),
            top: 0,
            right: cx - px(20),
            bottom: cy,
        },
        radius: px(12),
    })
}

// Delete the memory DC first to deselect both owned objects on every exit.
struct Surface {
    dc: HDC,
    font: HFONT,
    bitmap: HBITMAP,
}

impl Drop for Surface {
    fn drop(&mut self) {
        unsafe {
            let _ = DeleteDC(self.dc);
            let _ = DeleteObject(self.font.into());
            let _ = DeleteObject(self.bitmap.into());
        }
    }
}

// A COLORREF stores red in the low byte, a 32-bit DIB stores blue there.
fn rgb(color: u32) -> u32 {
    (color & 0xff00) | ((color & 0xff) << 16) | ((color >> 16) & 0xff)
}

fn finish_card(pixels: &mut [u32], layout: &Layout, border: u32) {
    let SIZE { cx, cy } = layout.size;
    let r = layout.radius;
    for (y, row) in pixels.chunks_exact_mut(cx as usize).enumerate() {
        let dy = (y as i32).min(cy - 1 - y as i32);
        for (x, pixel) in row.iter_mut().enumerate() {
            let dx = (x as i32).min(cx - 1 - x as i32);
            let d2 = (r - dx).max(0).pow(2) + (r - dy).max(0).pow(2);
            // GDI doesn't preserve alpha. Opaque interior and transparent
            // black exterior are already premultiplied.
            *pixel = if d2 > r * r {
                0
            } else if d2 > (r - 1) * (r - 1) {
                0xff000000 | border
            } else {
                0xff000000 | *pixel
            };
        }
    }
}

fn render(window: HWND, spec: &ToastSpec) -> Result<(), ()> {
    let dpi = spec.dpi.clamp(96, 768);
    let mut text: Vec<_> = spec.text.encode_utf16().take(2048).collect();
    if text.is_empty() {
        return Err(());
    }
    unsafe {
        let mut metrics = NONCLIENTMETRICSW {
            cbSize: size_of::<NONCLIENTMETRICSW>() as u32,
            ..Default::default()
        };
        SystemParametersInfoForDpi(
            SPI_GETNONCLIENTMETRICS.0,
            metrics.cbSize,
            Some((&mut metrics as *mut NONCLIENTMETRICSW).cast()),
            0,
            dpi,
        )
        .map_err(|_| ())?;
        let mut surface = Surface {
            dc: CreateCompatibleDC(None),
            font: CreateFontIndirectW(&metrics.lfMessageFont),
            bitmap: HBITMAP::default(),
        };
        let dc = surface.dc;
        if dc.is_invalid()
            || surface.font.is_invalid()
            || SelectObject(dc, surface.font.into()).is_invalid()
        {
            return Err(());
        }
        let flags = DT_SINGLELINE | DT_NOPREFIX;
        let mut bounds = RECT::default();
        if DrawTextW(dc, &mut text, &mut bounds, flags | DT_CALCRECT) == 0 {
            return Err(());
        }
        let layout = layout(
            spec.monitor_work_area,
            dpi,
            SIZE {
                cx: bounds.right,
                cy: bounds.bottom,
            },
        )
        .ok_or(())?;
        let SIZE { cx, cy } = layout.size;
        let info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: cx,
                biHeight: -cy,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut bits = std::ptr::null_mut();
        surface.bitmap = CreateDIBSection(Some(dc), &info, DIB_RGB_COLORS, &mut bits, None, 0)
            .map_err(|_| ())?;
        if bits.is_null() || SelectObject(dc, surface.bitmap.into()).is_invalid() {
            return Err(());
        }
        let (bg, fg, border) = if spec.high_contrast {
            let fg = GetSysColor(COLOR_WINDOWTEXT);
            (GetSysColor(COLOR_WINDOW), fg, fg)
        } else if spec.dark {
            (0x292929, 0xfafafa, 0x585858)
        } else {
            (0xfafafa, 0x202020, 0xc8c8c8)
        };
        let count = (cx * cy) as usize;
        std::slice::from_raw_parts_mut(bits.cast::<u32>(), count).fill(rgb(bg));
        let mut rect = layout.text;
        if SetBkMode(dc, TRANSPARENT) == 0
            || SetTextColor(dc, COLORREF(fg)).0 == CLR_INVALID
            || DrawTextW(
                dc,
                &mut text,
                &mut rect,
                flags | DT_CENTER | DT_VCENTER | DT_END_ELLIPSIS,
            ) == 0
            || !GdiFlush().as_bool()
        {
            return Err(());
        }
        let pixels = std::slice::from_raw_parts_mut(bits.cast::<u32>(), count);
        finish_card(pixels, &layout, rgb(border));
        let blend = BLENDFUNCTION {
            BlendOp: AC_SRC_OVER as u8,
            BlendFlags: 0,
            SourceConstantAlpha: 255,
            AlphaFormat: AC_SRC_ALPHA as u8,
        };
        UpdateLayeredWindow(
            window,
            None,
            Some(&layout.origin),
            Some(&layout.size),
            Some(dc),
            Some(&POINT::default()),
            COLORREF(0),
            Some(&blend),
            ULW_ALPHA,
        )
        .map_err(|_| ())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn expired_frame_exercises_the_hidden_window_and_shutdown() {
        // Zero duration still renders to the layered window but never shows it.
        for high_contrast in [false, true] {
            show(ToastSpec {
                text: "按 Ctrl+V 粘贴".into(),
                monitor_work_area: [0, 0, 1280, 720],
                dpi: 144,
                dark: true,
                high_contrast,
                duration_ms: 0,
                expected_sequence: None,
            })
            .unwrap();
            let window = HWND(hwnd().unwrap() as *mut _);
            let deadline = Instant::now() + Duration::from_secs(2);
            while PENDING.lock().unwrap_or_else(|e| e.into_inner()).is_some()
                && Instant::now() < deadline
            {
                thread::sleep(Duration::from_millis(5));
            }
            let style = unsafe { GetWindowLongW(window, GWL_EXSTYLE) } as u32;
            let required = WS_EX_NOACTIVATE
                | WS_EX_TOOLWINDOW
                | WS_EX_TOPMOST
                | WS_EX_TRANSPARENT
                | WS_EX_LAYERED;
            assert_eq!(style & required.0, required.0);
            assert!(!unsafe { IsWindowVisible(window) }.as_bool());
            hide();
            shutdown();
            assert!(hwnd().is_none());
        }
    }

    #[test]
    fn scales_and_centers_on_negative_monitors_without_overflow() {
        let a = layout([-1920, -120, 1920, 1080], 96, SIZE { cx: 160, cy: 20 }).unwrap();
        assert_eq!((a.origin.x, a.origin.y), (-1060, 868));
        let b = layout([0, 0, 3840, 2160], 192, SIZE { cx: 320, cy: 40 }).unwrap();
        assert_eq!((b.size.cx, b.size.cy), (2 * a.size.cx, 2 * a.size.cy));
        assert_eq!((b.radius, b.text.left), (24, 40));
        let c = layout([12, 25, 320, 64], 96, SIZE { cx: 3000, cy: 20 }).unwrap();
        assert_eq!((c.origin.x, c.origin.y, c.size.cx), (24, 33, 296));
        assert!(layout([0, 0, 1, 1], 96, SIZE::default()).is_none());
    }

    #[test]
    fn card_has_transparent_corners_and_opaque_text() {
        let l = layout([0, 0, 800, 600], 96, SIZE { cx: 60, cy: 16 }).unwrap();
        let mut pixels = vec![0x00010203; (l.size.cx * l.size.cy) as usize];
        finish_card(&mut pixels, &l, 0x040506);
        assert_eq!(pixels[0], 0);
        assert_eq!(pixels[50], 0xff040506);
        assert_eq!(pixels[2050], 0xff010203);
    }

    #[test]
    fn stale_timer_and_clipboard_messages_check_current_toast() {
        let now = Instant::now();
        let manual = Active {
            deadline: now + Duration::from_secs(1),
            sequence: Some(9),
        };
        assert!(!manual.expired(now, 9));
        assert!(manual.expired(manual.deadline, 9));
        assert!(manual.expired(now, 10));
        assert!(
            !Active {
                sequence: None,
                ..manual
            }
            .expired(now, 10)
        );
        assert!(sequence_matches_or_unavailable(9, None, |_| false));
        assert!(sequence_matches_or_unavailable(9, Some(10), |_| true));
        assert!(!sequence_matches_or_unavailable(9, Some(10), |_| false));
        assert!(!manual.expired_with(now, |expected| {
            sequence_matches_or_unavailable(expected, None, |_| false)
        }));
        assert!(!manual.expired_with(now, |expected| {
            sequence_matches_or_unavailable(expected, Some(10), |s| s == 9)
        }));
    }
}
