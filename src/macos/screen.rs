//! Input-method awareness and panel screen selection.

use objc2_app_kit::{NSEvent, NSScreen};
use objc2_foundation::{MainThreadMarker, NSPoint, NSRect, NSSize};

pub fn active_screen(mtm: MainThreadMarker) -> Option<objc2::rc::Retained<NSScreen>> {
    let mouse = NSEvent::mouseLocation();
    let screens = NSScreen::screens(mtm);
    for index in 0..screens.count() {
        let screen = screens.objectAtIndex(index);
        let frame = screen.frame();
        if rect_contains(frame, mouse) {
            return Some(screen);
        }
    }
    NSScreen::mainScreen(mtm).or_else(|| {
        if screens.count() > 0 {
            Some(screens.objectAtIndex(0))
        } else {
            None
        }
    })
}

/// Chooses the screen with the largest overlap with the target window.
///
/// CoreGraphics window bounds use a top-left global display origin; AppKit
/// screen frames use the bottom-left origin of the primary display. The first
/// screen in one `NSScreen::screens` snapshot is the coordinate primary, even
/// when another display has keyboard focus. The same snapshot is used for all
/// intersections.
pub fn screen_for_window_frame(
    mtm: MainThreadMarker,
    window_frame: Option<[f64; 4]>,
) -> Option<objc2::rc::Retained<NSScreen>> {
    let Some(window_frame) = window_frame else {
        return active_screen(mtm);
    };
    let screens = NSScreen::screens(mtm);
    let count = screens.count();
    if count == 0 {
        return active_screen(mtm);
    }
    let mut frames = Vec::with_capacity(count);
    for index in 0..count {
        frames.push(screens.objectAtIndex(index).frame());
    }
    match screen_index_for_window_frame(&frames, window_frame) {
        Some(index) => Some(screens.objectAtIndex(index)),
        None => active_screen(mtm),
    }
}

fn screen_index_for_window_frame(frames: &[NSRect], window_frame: [f64; 4]) -> Option<usize> {
    let primary = frames.first()?;
    let [x, y, width, height] = window_frame;
    let cocoa_y = primary.size.height - (y + height);
    let target = NSRect::new(NSPoint::new(x, cocoa_y), NSSize::new(width, height));
    let mut best: Option<(usize, f64)> = None;
    for (index, frame) in frames.iter().enumerate() {
        let overlap = intersection_area(*frame, target);
        if overlap > 0.0 && best.is_none_or(|(_, area)| overlap > area) {
            best = Some((index, overlap));
        }
    }
    best.map(|(index, _)| index)
}

fn rect_contains(rect: NSRect, point: objc2_foundation::NSPoint) -> bool {
    point.x >= rect.origin.x
        && point.x <= rect.origin.x + rect.size.width
        && point.y >= rect.origin.y
        && point.y <= rect.origin.y + rect.size.height
}

fn intersection_area(a: NSRect, b: NSRect) -> f64 {
    let left = a.origin.x.max(b.origin.x);
    let right = (a.origin.x + a.size.width).min(b.origin.x + b.size.width);
    let bottom = a.origin.y.max(b.origin.y);
    let top = (a.origin.y + a.size.height).min(b.origin.y + b.size.height);
    if right <= left || top <= bottom {
        0.0
    } else {
        (right - left) * (top - bottom)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vertical_screens_use_primary_height_and_one_snapshot() {
        let primary = NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(1_200.0, 1_000.0));
        let below = NSRect::new(NSPoint::new(0.0, -900.0), NSSize::new(1_400.0, 900.0));
        let above = NSRect::new(NSPoint::new(0.0, 1_000.0), NSSize::new(800.0, 700.0));
        let frames = [primary, below, above];

        // A window near the primary display's bottom edge must stay on the
        // primary even when another display has a different active height.
        assert_eq!(
            screen_index_for_window_frame(&frames, [100.0, 850.0, 200.0, 100.0]),
            Some(0)
        );
        // A window below the primary display must still land on that display.
        assert_eq!(
            screen_index_for_window_frame(&frames, [100.0, 1_700.0, 200.0, 100.0]),
            Some(1)
        );
        // A window above the primary display uses the same snapshot.
        assert_eq!(
            screen_index_for_window_frame(&frames, [300.0, -600.0, 300.0, 200.0]),
            Some(2)
        );
        assert_eq!(
            screen_index_for_window_frame(&frames, [100.0, 2_500.0, 200.0, 100.0]),
            None
        );
    }
}
