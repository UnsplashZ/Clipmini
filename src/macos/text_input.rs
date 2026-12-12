//! IME marked-text detection that must run before panel shortcut handling.

use objc2::runtime::NSObjectProtocol;
use objc2::{msg_send, sel};
use objc2_app_kit::NSResponder;

use super::bridge::guard;

/// Whether the responder (field editor) currently has marked/composing text.
pub fn responder_has_marked_text(responder: Option<&NSResponder>) -> bool {
    let Some(responder) = responder else {
        return false;
    };
    responder.respondsToSelector(sel!(hasMarkedText))
        && guard(|| unsafe { msg_send![responder, hasMarkedText] }).unwrap_or(false)
}
