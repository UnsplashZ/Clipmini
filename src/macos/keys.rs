//! CoreGraphics keyboard state and the paired Command-V event used for
//! automatic paste. No Accessibility/UI scripting is used.

use objc2_core_graphics::{
    CGEvent, CGEventFlags, CGEventSource, CGEventSourceStateID, CGPreflightPostEventAccess,
};

/// Hardware key code for ANSI `V` (Carbon `kVK_ANSI_V`).
const KEY_CODE_V: u16 = 9;

pub fn modifiers_held() -> bool {
    let flags = CGEventSource::flags_state(CGEventSourceStateID::CombinedSessionState);
    flags.intersects(
        CGEventFlags::MaskCommand
            | CGEventFlags::MaskShift
            | CGEventFlags::MaskControl
            | CGEventFlags::MaskAlternate,
    )
}

pub fn can_send_keys() -> bool {
    CGPreflightPostEventAccess()
}

/// Sends a paired Command-V keyboard event to `pid`.
///
/// We deliberately post to the target process rather than the HID tap so a
/// window switch after validation cannot redirect the paste to another app.
/// The caller checks permission, target, and clipboard count immediately
/// before calling this function (and once more between the pair).
pub fn post_command_v(pid: i32) -> bool {
    if !can_send_keys() {
        return false;
    }
    let source = CGEventSource::new(CGEventSourceStateID::CombinedSessionState);
    let down = match CGEvent::new_keyboard_event(source.as_deref(), KEY_CODE_V, true) {
        Some(event) => event,
        None => return false,
    };
    CGEvent::set_flags(Some(&down), CGEventFlags::MaskCommand);
    CGEvent::set_integer_value_field(
        Some(&down),
        objc2_core_graphics::CGEventField::KeyboardEventAutorepeat,
        0,
    );
    CGEvent::post_to_pid(pid, Some(&down));

    let source = CGEventSource::new(CGEventSourceStateID::CombinedSessionState);
    let up = match CGEvent::new_keyboard_event(source.as_deref(), KEY_CODE_V, false) {
        Some(event) => event,
        None => return false,
    };
    CGEvent::set_flags(Some(&up), CGEventFlags::MaskCommand);
    CGEvent::post_to_pid(pid, Some(&up));

    // There is no synchronous acknowledgement from the target application;
    // posting the pair is the end of the supported automatic paste action.
    true
}
