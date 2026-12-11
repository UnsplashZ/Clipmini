//! The single global shortcut binding: native chord recording, persistence
//! help, and the one owner that registers/unregisters with global-hotkey.

use global_hotkey::hotkey::{Code, HotKey, Modifiers};
use global_hotkey::GlobalHotKeyManager;
use objc2_app_kit::{NSEvent, NSEventModifierFlags};

/// Default binding: Command-Shift-V.
pub fn default_hotkey() -> HotKey {
    HotKey::new(Some(Modifiers::META | Modifiers::SHIFT), Code::KeyV)
}

pub fn register(hotkey: HotKey) -> Result<(GlobalHotKeyManager, u32), String> {
    let manager = GlobalHotKeyManager::new().map_err(|error| error.to_string())?;
    manager
        .register(hotkey)
        .map_err(|error| error.to_string())?;
    Ok((manager, hotkey.id()))
}

/// A recorded chord that cannot become a global shortcut.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HotkeyInputError {
    /// No Command, Option, or Control modifier was held.
    Unmodified,
    /// The key is outside the supported native set (media keys, etc.).
    Unsupported,
}

/// Reads a modified non-media key chord from a native key-down event.
///
/// Shift alone is not enough; the recorder requires Command, Option, or
/// Control so ordinary typing cannot replace the global shortcut.
pub fn from_event(event: &NSEvent) -> Result<HotKey, HotkeyInputError> {
    let modifiers = modifiers_from_flags(event.modifierFlags());
    if !modifiers.intersects(Modifiers::META | Modifiers::ALT | Modifiers::CONTROL) {
        return Err(HotkeyInputError::Unmodified);
    }
    let key = code_from_key_code(event.keyCode()).ok_or(HotkeyInputError::Unsupported)?;
    Ok(HotKey::new(Some(modifiers), key))
}

fn modifiers_from_flags(flags: NSEventModifierFlags) -> Modifiers {
    let mut modifiers = Modifiers::empty();
    if flags.contains(NSEventModifierFlags::Command) {
        modifiers |= Modifiers::META;
    }
    if flags.contains(NSEventModifierFlags::Control) {
        modifiers |= Modifiers::CONTROL;
    }
    if flags.contains(NSEventModifierFlags::Option) {
        modifiers |= Modifiers::ALT;
    }
    if flags.contains(NSEventModifierFlags::Shift) {
        modifiers |= Modifiers::SHIFT;
    }
    modifiers
}

fn code_from_key_code(key_code: u16) -> Option<Code> {
    let code = match key_code {
        0 => Code::KeyA,
        1 => Code::KeyS,
        2 => Code::KeyD,
        3 => Code::KeyF,
        4 => Code::KeyH,
        5 => Code::KeyG,
        6 => Code::KeyZ,
        7 => Code::KeyX,
        8 => Code::KeyC,
        9 => Code::KeyV,
        11 => Code::KeyB,
        12 => Code::KeyQ,
        13 => Code::KeyW,
        14 => Code::KeyE,
        15 => Code::KeyR,
        16 => Code::KeyY,
        17 => Code::KeyT,
        18 => Code::Digit1,
        19 => Code::Digit2,
        20 => Code::Digit3,
        21 => Code::Digit4,
        22 => Code::Digit6,
        23 => Code::Digit5,
        24 => Code::Equal,
        25 => Code::Digit9,
        26 => Code::Digit7,
        27 => Code::Minus,
        28 => Code::Digit8,
        29 => Code::Digit0,
        30 => Code::BracketRight,
        31 => Code::KeyO,
        32 => Code::KeyU,
        33 => Code::BracketLeft,
        34 => Code::KeyI,
        35 => Code::KeyP,
        36 => Code::Enter,
        37 => Code::KeyL,
        38 => Code::KeyJ,
        39 => Code::Quote,
        40 => Code::KeyK,
        41 => Code::Semicolon,
        42 => Code::Backslash,
        43 => Code::Comma,
        44 => Code::Slash,
        45 => Code::KeyN,
        46 => Code::KeyM,
        47 => Code::Period,
        48 => Code::Tab,
        49 => Code::Space,
        50 => Code::Backquote,
        51 => Code::Backspace,
        53 => Code::Escape,
        65 => Code::NumpadDecimal,
        67 => Code::NumpadMultiply,
        69 => Code::NumpadAdd,
        75 => Code::NumpadDivide,
        76 => Code::NumpadEnter,
        78 => Code::NumpadSubtract,
        82 => Code::Numpad0,
        83 => Code::Numpad1,
        84 => Code::Numpad2,
        85 => Code::Numpad3,
        86 => Code::Numpad4,
        87 => Code::Numpad5,
        88 => Code::Numpad6,
        89 => Code::Numpad7,
        91 => Code::Numpad8,
        92 => Code::Numpad9,
        96 => Code::F5,
        97 => Code::F6,
        98 => Code::F7,
        99 => Code::F3,
        100 => Code::F8,
        101 => Code::F9,
        103 => Code::F11,
        109 => Code::F10,
        111 => Code::F12,
        114 => Code::Help,
        115 => Code::Home,
        116 => Code::PageUp,
        117 => Code::Delete,
        118 => Code::F4,
        119 => Code::End,
        120 => Code::F2,
        121 => Code::PageDown,
        122 => Code::F1,
        123 => Code::ArrowLeft,
        124 => Code::ArrowRight,
        125 => Code::ArrowDown,
        126 => Code::ArrowUp,
        _ => return None,
    };
    Some(code)
}

fn modifier_prefix(modifiers: Modifiers) -> String {
    let mut prefix = String::new();
    if modifiers.contains(Modifiers::META) {
        prefix.push('⌘');
    }
    if modifiers.contains(Modifiers::CONTROL) {
        prefix.push('⌃');
    }
    if modifiers.contains(Modifiers::ALT) {
        prefix.push('⌥');
    }
    if modifiers.contains(Modifiers::SHIFT) {
        prefix.push('⇧');
    }
    prefix
}

/// User-facing chord text such as `⌘⇧V`.
pub fn display(hotkey: &HotKey) -> String {
    format!("{}{}", modifier_prefix(hotkey.mods), key_label(hotkey.key))
}

fn key_label(code: Code) -> String {
    let label = match code {
        Code::KeyA => "A",
        Code::KeyB => "B",
        Code::KeyC => "C",
        Code::KeyD => "D",
        Code::KeyE => "E",
        Code::KeyF => "F",
        Code::KeyG => "G",
        Code::KeyH => "H",
        Code::KeyI => "I",
        Code::KeyJ => "J",
        Code::KeyK => "K",
        Code::KeyL => "L",
        Code::KeyM => "M",
        Code::KeyN => "N",
        Code::KeyO => "O",
        Code::KeyP => "P",
        Code::KeyQ => "Q",
        Code::KeyR => "R",
        Code::KeyS => "S",
        Code::KeyT => "T",
        Code::KeyU => "U",
        Code::KeyV => "V",
        Code::KeyW => "W",
        Code::KeyX => "X",
        Code::KeyY => "Y",
        Code::KeyZ => "Z",
        Code::Digit0 => "0",
        Code::Digit1 => "1",
        Code::Digit2 => "2",
        Code::Digit3 => "3",
        Code::Digit4 => "4",
        Code::Digit5 => "5",
        Code::Digit6 => "6",
        Code::Digit7 => "7",
        Code::Digit8 => "8",
        Code::Digit9 => "9",
        Code::Minus => "-",
        Code::Equal => "=",
        Code::BracketLeft => "[",
        Code::BracketRight => "]",
        Code::Backslash => "\\",
        Code::Semicolon => ";",
        Code::Quote => "'",
        Code::Comma => ",",
        Code::Period => ".",
        Code::Slash => "/",
        Code::Backquote => "`",
        Code::Space => "Space",
        Code::Tab => "⇥",
        Code::Enter | Code::NumpadEnter => "↩",
        Code::Backspace => "⌫",
        Code::Delete => "⌦",
        Code::Escape => "⎋",
        Code::Help => "Help",
        Code::Home => "↖",
        Code::End => "↘",
        Code::PageUp => "⇞",
        Code::PageDown => "⇟",
        Code::ArrowLeft => "←",
        Code::ArrowRight => "→",
        Code::ArrowUp => "↑",
        Code::ArrowDown => "↓",
        Code::F1 => "F1",
        Code::F2 => "F2",
        Code::F3 => "F3",
        Code::F4 => "F4",
        Code::F5 => "F5",
        Code::F6 => "F6",
        Code::F7 => "F7",
        Code::F8 => "F8",
        Code::F9 => "F9",
        Code::F10 => "F10",
        Code::F11 => "F11",
        Code::F12 => "F12",
        Code::Numpad0 => "Num0",
        Code::Numpad1 => "Num1",
        Code::Numpad2 => "Num2",
        Code::Numpad3 => "Num3",
        Code::Numpad4 => "Num4",
        Code::Numpad5 => "Num5",
        Code::Numpad6 => "Num6",
        Code::Numpad7 => "Num7",
        Code::Numpad8 => "Num8",
        Code::Numpad9 => "Num9",
        Code::NumpadDecimal => "Num.",
        Code::NumpadMultiply => "Num*",
        Code::NumpadAdd => "Num+",
        Code::NumpadSubtract => "Num-",
        Code::NumpadDivide => "Num/",
        Code::NumpadEqual => "Num=",
        _ => return code.to_string(),
    };
    label.to_owned()
}

/// Character and modifier mask for a status-menu key equivalent. AppKit draws
/// its own right-aligned chord, so the display stays native.
pub fn menu_key_equivalent(hotkey: &HotKey) -> Option<(String, NSEventModifierFlags)> {
    let character = match hotkey.key {
        Code::KeyA => "a",
        Code::KeyB => "b",
        Code::KeyC => "c",
        Code::KeyD => "d",
        Code::KeyE => "e",
        Code::KeyF => "f",
        Code::KeyG => "g",
        Code::KeyH => "h",
        Code::KeyI => "i",
        Code::KeyJ => "j",
        Code::KeyK => "k",
        Code::KeyL => "l",
        Code::KeyM => "m",
        Code::KeyN => "n",
        Code::KeyO => "o",
        Code::KeyP => "p",
        Code::KeyQ => "q",
        Code::KeyR => "r",
        Code::KeyS => "s",
        Code::KeyT => "t",
        Code::KeyU => "u",
        Code::KeyV => "v",
        Code::KeyW => "w",
        Code::KeyX => "x",
        Code::KeyY => "y",
        Code::KeyZ => "z",
        Code::Digit0 | Code::Numpad0 => "0",
        Code::Digit1 | Code::Numpad1 => "1",
        Code::Digit2 | Code::Numpad2 => "2",
        Code::Digit3 | Code::Numpad3 => "3",
        Code::Digit4 | Code::Numpad4 => "4",
        Code::Digit5 | Code::Numpad5 => "5",
        Code::Digit6 | Code::Numpad6 => "6",
        Code::Digit7 | Code::Numpad7 => "7",
        Code::Digit8 | Code::Numpad8 => "8",
        Code::Digit9 | Code::Numpad9 => "9",
        Code::Minus | Code::NumpadSubtract => "-",
        Code::Equal | Code::NumpadEqual => "=",
        Code::BracketLeft => "[",
        Code::BracketRight => "]",
        Code::Backslash => "\\",
        Code::Semicolon => ";",
        Code::Quote => "'",
        Code::Comma | Code::NumpadDecimal => ",",
        Code::Period => ".",
        Code::Slash | Code::NumpadDivide => "/",
        Code::Backquote => "`",
        Code::NumpadMultiply => "*",
        Code::NumpadAdd => "+",
        Code::Space => " ",
        Code::Tab => "\t",
        Code::Enter | Code::NumpadEnter => "\r",
        Code::Backspace => "\u{8}",
        Code::Delete => "\u{F728}",
        Code::Escape => "\u{1b}",
        Code::Help => "\u{F746}",
        Code::Home => "\u{F729}",
        Code::End => "\u{F72B}",
        Code::PageUp => "\u{F72C}",
        Code::PageDown => "\u{F72D}",
        Code::ArrowLeft => "\u{F702}",
        Code::ArrowRight => "\u{F703}",
        Code::ArrowUp => "\u{F700}",
        Code::ArrowDown => "\u{F701}",
        Code::F1 => "\u{F704}",
        Code::F2 => "\u{F705}",
        Code::F3 => "\u{F706}",
        Code::F4 => "\u{F707}",
        Code::F5 => "\u{F708}",
        Code::F6 => "\u{F709}",
        Code::F7 => "\u{F70A}",
        Code::F8 => "\u{F70B}",
        Code::F9 => "\u{F70C}",
        Code::F10 => "\u{F70D}",
        Code::F11 => "\u{F70E}",
        Code::F12 => "\u{F70F}",
        _ => return None,
    };
    let mut mask = NSEventModifierFlags::empty();
    if hotkey.mods.contains(Modifiers::META) {
        mask |= NSEventModifierFlags::Command;
    }
    if hotkey.mods.contains(Modifiers::CONTROL) {
        mask |= NSEventModifierFlags::Control;
    }
    if hotkey.mods.contains(Modifiers::ALT) {
        mask |= NSEventModifierFlags::Option;
    }
    if hotkey.mods.contains(Modifiers::SHIFT) {
        mask |= NSEventModifierFlags::Shift;
    }
    Some((character.to_owned(), mask))
}
