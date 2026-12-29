//! CoreGraphics window enumeration for screen selection and target validation.
//!
//! Only window numbering, ownership, layer, alpha, and bounds are read. No
//! window titles, pixel contents, or screen contents are accessed.

use objc2_core_foundation::{CFArray, CFDictionary, CFNumber, CFString, CFType, CGRect};
use objc2_core_graphics::CGRectMakeWithDictionaryRepresentation;
use objc2_core_graphics::{
    kCGNullWindowID, kCGWindowAlpha, kCGWindowBounds, kCGWindowLayer, kCGWindowNumber,
    kCGWindowOwnerPID, CGWindowListCopyWindowInfo, CGWindowListOption,
};

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct WindowInfo {
    pub id: u32,
    pub frame: [f64; 4],
}

fn number(dict: &CFDictionary<CFString, CFType>, key: &CFString) -> Option<i64> {
    let value = dict.get(key)?;
    let number = value.downcast_ref::<CFNumber>()?;
    number.as_i64()
}

fn visible_window(alpha: Option<f64>, rect: CGRect) -> bool {
    alpha.unwrap_or(1.0) > 0.0 && rect.size.width > 1.0 && rect.size.height > 1.0
}

fn windows(pid: i32) -> Option<Vec<WindowInfo>> {
    let options =
        CGWindowListOption::OptionOnScreenOnly | CGWindowListOption::ExcludeDesktopElements;
    let owned = CGWindowListCopyWindowInfo(options, kCGNullWindowID)?;
    let list: &CFArray = owned.as_opaque();
    let typed_list = unsafe { list.cast_unchecked::<CFDictionary>() };
    let mut result = Vec::new();
    for index in 0..typed_list.len() {
        let Some(raw) = typed_list.get(index) else {
            continue;
        };
        let dict: &CFDictionary<CFString, CFType> = unsafe { raw.cast_unchecked() };
        let owner = unsafe { number(dict, kCGWindowOwnerPID) };
        if owner != Some(pid as i64) {
            continue;
        }
        let layer = unsafe { number(dict, kCGWindowLayer) };
        if layer != Some(0) {
            continue;
        }
        let alpha = dict
            .get(unsafe { kCGWindowAlpha })
            .and_then(|value| value.downcast_ref::<CFNumber>()?.as_f64());
        let Some(window_id) = (unsafe { number(dict, kCGWindowNumber) }) else {
            continue;
        };
        let bounds_key = unsafe { kCGWindowBounds };
        let Some(bounds_value) = dict.get(bounds_key) else {
            continue;
        };
        let Some(bounds) = bounds_value.downcast_ref::<CFDictionary>() else {
            continue;
        };
        let mut rect = CGRect::default();
        if !unsafe { CGRectMakeWithDictionaryRepresentation(Some(bounds.as_opaque()), &mut rect) }
            || !visible_window(alpha, rect)
        {
            continue;
        }
        result.push(WindowInfo {
            id: window_id as u32,
            frame: [
                rect.origin.x,
                rect.origin.y,
                rect.size.width,
                rect.size.height,
            ],
        });
    }
    Some(result)
}

/// Frontmost on-screen window owned by `pid`, in front-to-back order.
pub fn front_window(pid: i32) -> Option<WindowInfo> {
    windows(pid)?.into_iter().next()
}

/// Result of inspecting a target process's on-screen windows in a single
/// `CGWindowListCopyWindowInfo` snapshot.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TargetWindowState {
    pub frontmost_id: Option<u32>,
    pub target_exists: bool,
}

/// Inspects `pid`'s on-screen windows in one snapshot, returning the frontmost
/// window id and whether `window_id` is still on screen.
///
/// `None` means enumeration failed, which callers treat as supplemental
/// information rather than proof the target disappeared.
pub fn inspect_target_window(pid: i32, window_id: u32) -> Option<TargetWindowState> {
    let list = windows(pid)?;
    Some(TargetWindowState {
        frontmost_id: list.first().map(|window| window.id),
        target_exists: list.iter().any(|window| window.id == window_id),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use objc2_core_foundation::{CGPoint, CGSize};

    #[test]
    fn fractional_opacity_is_visible_but_empty_windows_are_skipped() {
        let frame = CGRect::new(CGPoint::default(), CGSize::new(100.0, 50.0));
        assert!(visible_window(Some(0.2), frame));
        assert!(visible_window(None, frame));
        assert!(!visible_window(Some(0.0), frame));
        assert!(!visible_window(Some(-0.5), frame));
        for size in [CGSize::new(1.0, 50.0), CGSize::new(100.0, 0.5)] {
            assert!(!visible_window(None, CGRect::new(frame.origin, size)));
        }
    }
}
