//! NSGlassEffectView selectors that are newer than the installed objc2 bindings.

use objc2::msg_send;
use objc2_app_kit::NSGlassEffectView;

/// macOS 27 interactive glass response. The selector is present in the
/// installed SDK header but not in objc2-app-kit 0.3.2's generated bindings.
pub fn set_effect_interactive(glass: &NSGlassEffectView) {
    unsafe {
        let _: () = msg_send![glass, setEffectIsInteractive: true];
    }
}
