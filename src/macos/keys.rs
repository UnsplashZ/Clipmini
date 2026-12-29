//! CoreGraphics keyboard state and the paired Command-V event used for
//! automatic paste. No Accessibility/UI scripting is used.

use std::ptr::NonNull;
use std::sync::atomic::{AtomicU16, Ordering};
use std::time::Duration;

use objc2_core_foundation::{CFData, CFRetained, CFString, CFType};
use objc2_core_graphics::{
    CGEvent, CGEventFlags, CGEventSource, CGEventSourceStateID, CGPreflightPostEventAccess,
};
use objc2_foundation::{MainThreadMarker, NSNotificationName};

/// Hardware key code for ANSI `V` (Carbon `kVK_ANSI_V`).
const KEY_CODE_V: u16 = 9;
static PASTE_KEY: AtomicU16 = AtomicU16::new(KEY_CODE_V);

#[link(name = "Carbon", kind = "framework")]
unsafe extern "C" {
    static kTISPropertyUnicodeKeyLayoutData: &'static CFString;
    static kTISNotifySelectedKeyboardInputSourceChanged: &'static CFString;
    fn TISCopyCurrentASCIICapableKeyboardLayoutInputSource() -> *mut CFType;
    fn TISGetInputSourceProperty(source: &CFType, property: &CFString) -> *const CFData;
    fn LMGetKbdType() -> u8;
    fn UCKeyTranslate(
        layout: *const u8,
        key_code: u16,
        action: u16,
        modifiers: u32,
        keyboard_type: u32,
        options: u32,
        dead_key: *mut u32,
        capacity: usize,
        length: *mut usize,
        characters: *mut u16,
    ) -> i32;
}

pub(super) fn input_source_changed() -> &'static NSNotificationName {
    unsafe { kTISNotifySelectedKeyboardInputSourceChanged.as_ref() }
}

fn find_paste_key(translate: impl Fn(u16) -> Option<u16>) -> u16 {
    (0..128)
        .find(|&code| translate(code).is_some_and(|c| c == u16::from(b'v') || c == u16::from(b'V')))
        .unwrap_or(KEY_CODE_V)
}

// HIToolbox requires both TIS and LMGetKbdType on the main thread. Only the
// resolved key crosses to the paste worker, never the borrowed layout bytes.
pub(super) fn refresh_paste_key(mtm: MainThreadMarker) {
    let key = current_paste_key(mtm).unwrap_or(KEY_CODE_V);
    PASTE_KEY.store(key, Ordering::Relaxed);
}

fn current_paste_key(_mtm: MainThreadMarker) -> Option<u16> {
    let source = NonNull::new(unsafe { TISCopyCurrentASCIICapableKeyboardLayoutInputSource() })?;
    // The Copy result owns the property for the duration of the translation.
    let source = unsafe { CFRetained::from_raw(source) };
    let data =
        unsafe { TISGetInputSourceProperty(&source, kTISPropertyUnicodeKeyLayoutData).as_ref() }?;
    let layout = data.byte_ptr();
    if data.length() <= 0 || layout.is_null() {
        return None;
    }
    let keyboard_type = u32::from(unsafe { LMGetKbdType() });
    // Carbon's modifier state is shifted by eight bits. Include Command for
    // layouts with a separate shortcut map, such as Dvorak - QWERTY Command.
    const COMMAND: u32 = 1;
    const NO_DEAD_KEYS: u32 = 1;
    Some(find_paste_key(|code| {
        let mut dead_key = 0;
        let mut length = 0;
        let mut chars = [0u16; 4];
        let status = unsafe {
            UCKeyTranslate(
                layout,
                code,
                0,
                COMMAND,
                keyboard_type,
                NO_DEAD_KEYS,
                &mut dead_key,
                chars.len(),
                &mut length,
                chars.as_mut_ptr(),
            )
        };
        (status == 0 && length == 1).then_some(chars[0])
    }))
}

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

fn command_events(key: u16) -> Option<(CFRetained<CGEvent>, CFRetained<CGEvent>)> {
    let source = CGEventSource::new(CGEventSourceStateID::CombinedSessionState);
    let down = CGEvent::new_keyboard_event(source.as_deref(), key, true)?;
    let up = CGEvent::new_keyboard_event(source.as_deref(), key, false)?;
    CGEvent::set_flags(Some(&down), CGEventFlags::MaskCommand);
    CGEvent::set_flags(Some(&up), CGEventFlags::MaskCommand);
    CGEvent::set_integer_value_field(
        Some(&down),
        objc2_core_graphics::CGEventField::KeyboardEventAutorepeat,
        0,
    );
    Some((down, up))
}

/// Sends a paired Command-V keyboard event to `pid`.
///
/// We deliberately post to the target process rather than the HID tap so a
/// window switch after validation cannot redirect the paste to another app.
/// The caller checks permission, target, and clipboard count immediately
/// before calling this function.
pub fn post_command_v(pid: i32) -> bool {
    if !can_send_keys() {
        return false;
    }
    let Some((down, up)) = command_events(PASTE_KEY.load(Ordering::Relaxed)) else {
        return false;
    };
    CGEvent::post_to_pid(pid, Some(&down));
    std::thread::sleep(Duration::from_millis(10));
    CGEvent::post_to_pid(pid, Some(&up));

    // There is no synchronous acknowledgement from the target application;
    // posting the pair is the end of the supported automatic paste action.
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use objc2_core_graphics::{CGEventField, CGEventType};

    #[test]
    fn creates_matching_command_events_without_posting_them() {
        let (down, up) = command_events(47).unwrap();
        for (event, kind) in [(&*down, CGEventType::KeyDown), (&*up, CGEventType::KeyUp)] {
            assert_eq!(CGEvent::r#type(Some(event)), kind);
            assert_eq!(CGEvent::flags(Some(event)), CGEventFlags::MaskCommand);
            assert_eq!(
                CGEvent::integer_value_field(Some(event), CGEventField::KeyboardEventKeycode),
                47
            );
        }
    }

    #[test]
    fn paste_follows_translated_character_with_ansi_fallback() {
        assert_eq!(
            find_paste_key(|key| match key {
                9 => Some('k' as u16),
                47 => Some('v' as u16),
                _ => None,
            }),
            47
        );
        assert_eq!(find_paste_key(|key| (key == 7).then_some('V' as u16)), 7);
        assert_eq!(find_paste_key(|_| None), KEY_CODE_V);
    }
}
