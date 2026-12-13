//! AppKit glass configuration shared by the native windows.

use objc2::{msg_send, sel, MainThreadOnly};
use objc2_app_kit::{NSAutoresizingMaskOptions, NSGlassEffectView, NSView, NSWindow};
use objc2_foundation::{MainThreadMarker, NSObjectProtocol};

use super::bridge;

/// macOS 27 interactive glass response. The selector is present in the
/// installed SDK header but not in objc2-app-kit 0.3.2's generated bindings.
pub fn set_effect_interactive(glass: &NSGlassEffectView) {
    let _ = bridge::guard(|| {
        if glass.respondsToSelector(sel!(setEffectIsInteractive:)) {
            unsafe {
                let _: () = msg_send![glass, setEffectIsInteractive: true];
            }
        }
    });
}

/// Gives the transparent window backing the same rounded silhouette as its glass.
pub(crate) fn set_rounded_window_content(
    mtm: MainThreadMarker,
    window: &NSWindow,
    glass: &NSGlassEffectView,
) {
    let backing = NSView::initWithFrame(NSView::alloc(mtm), glass.frame());
    backing.setWantsLayer(true);
    if let Some(layer) = backing.layer() {
        // Clipping the window's backing removes the square perimeter from its shadow mask.
        layer.setCornerRadius(glass.cornerRadius());
        layer.setMasksToBounds(true);
    }
    backing.setAutoresizingMask(
        NSAutoresizingMaskOptions::ViewWidthSizable | NSAutoresizingMaskOptions::ViewHeightSizable,
    );
    backing.addSubview(glass);
    window.setContentView(Some(&backing));
    window.invalidateShadow();
}
