//! Native macOS bindings used by the app. All Objective-C exception
//! boundaries and CoreGraphics/Carbon calls live under this module.

pub mod bridge;
pub mod defaults;
pub mod glass;
pub mod hotkey;
pub mod image;
pub mod keychain;
pub mod keys;
pub mod login;
pub mod ocr;
pub mod pasteboard;
pub mod screen;
pub mod system;
pub mod text_input;
pub mod window;
