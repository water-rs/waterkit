//! Pure-Rust key and modifier translation tables for Carbon (`kVK_*`),
//! Win32 (`VK_*`), X11 (`XK_*`), and XDG `GlobalShortcuts` trigger specs.
//!
//! Kept platform-independent so unit tests exercise every platform's mapping
//! table on every host.

#![cfg_attr(
    not(all(target_os = "macos", target_os = "windows", target_os = "linux")),
    allow(dead_code)
)]

use keyboard_types::{Code, Key, NamedKey};

use crate::{Hotkey, HotkeyError, HotkeyKey, Modifiers};

/// Carbon `Events.h` modifier mask (`cmdKey`, `shiftKey`, `optionKey`, `controlKey`).
pub const fn macos_modifiers(mods: Modifiers) -> u32 {
    let mut mask = 0_u32;
    if mods.contains(Modifiers::SUPER) {
        mask |= 1 << 8; // cmdKey
    }
    if mods.contains(Modifiers::SHIFT) {
        mask |= 1 << 9; // shiftKey
    }
    if mods.contains(Modifiers::ALT) {
        mask |= 1 << 11; // optionKey
    }
    if mods.contains(Modifiers::CONTROL) {
        mask |= 1 << 12; // controlKey
    }
    mask
}

/// Carbon `HIToolbox/Events.h` virtual keycode (`kVK_*`).
pub fn macos_virtual_key(key: &HotkeyKey) -> Result<u32, HotkeyError> {
    match key {
        HotkeyKey::Physical(code) => macos_code(*code)
            .ok_or_else(|| HotkeyError::UnmappableKey(format!("physical key {code:?}"))),
        HotkeyKey::Logical(Key::Named(named)) => macos_named(*named)
            .ok_or_else(|| HotkeyError::UnmappableKey(format!("named key {named:?}"))),
        HotkeyKey::Logical(Key::Character(text)) => {
            let mut chars = text.chars();
            let (Some(ch), None) = (chars.next(), chars.next()) else {
                return Err(HotkeyError::UnmappableKey(format!(
                    "multi-codepoint key {text:?}"
                )));
            };
            macos_ascii_char(ch.to_ascii_lowercase())
                .ok_or_else(|| HotkeyError::UnmappableKey(format!("character {text:?}")))
        }
    }
}

const fn macos_ascii_char(ch: char) -> Option<u32> {
    Some(match ch {
        'a' => 0x00,
        's' => 0x01,
        'd' => 0x02,
        'f' => 0x03,
        'h' => 0x04,
        'g' => 0x05,
        'z' => 0x06,
        'x' => 0x07,
        'c' => 0x08,
        'v' => 0x09,
        'b' => 0x0B,
        'q' => 0x0C,
        'w' => 0x0D,
        'e' => 0x0E,
        'r' => 0x0F,
        'y' => 0x10,
        't' => 0x11,
        '1' => 0x12,
        '2' => 0x13,
        '3' => 0x14,
        '4' => 0x15,
        '6' => 0x16,
        '5' => 0x17,
        '=' => 0x18,
        '9' => 0x19,
        '7' => 0x1A,
        '-' => 0x1B,
        '8' => 0x1C,
        '0' => 0x1D,
        ']' => 0x1E,
        'o' => 0x1F,
        'u' => 0x20,
        '[' => 0x21,
        'i' => 0x22,
        'p' => 0x23,
        'l' => 0x25,
        'j' => 0x26,
        '\'' => 0x27,
        'k' => 0x28,
        ';' => 0x29,
        '\\' => 0x2A,
        ',' => 0x2B,
        '/' => 0x2C,
        'n' => 0x2D,
        'm' => 0x2E,
        '.' => 0x2F,
        ' ' => 0x31,
        '`' => 0x32,
        _ => return None,
    })
}

const fn macos_named(named: NamedKey) -> Option<u32> {
    Some(match named {
        NamedKey::Enter => 0x24,
        NamedKey::Tab => 0x30,
        NamedKey::Backspace => 0x33,
        NamedKey::Escape => 0x35,
        NamedKey::F1 => 0x7A,
        NamedKey::F2 => 0x78,
        NamedKey::F3 => 0x63,
        NamedKey::F4 => 0x76,
        NamedKey::F5 => 0x60,
        NamedKey::F6 => 0x61,
        NamedKey::F7 => 0x62,
        NamedKey::F8 => 0x64,
        NamedKey::F9 => 0x65,
        NamedKey::F10 => 0x6D,
        NamedKey::F11 => 0x67,
        NamedKey::F12 => 0x6F,
        NamedKey::F13 => 0x69,
        NamedKey::F14 => 0x6B,
        NamedKey::F15 => 0x71,
        NamedKey::F16 => 0x6A,
        NamedKey::F17 => 0x40,
        NamedKey::F18 => 0x4F,
        NamedKey::F19 => 0x50,
        NamedKey::F20 => 0x5A,
        NamedKey::Home => 0x73,
        NamedKey::PageUp => 0x74,
        NamedKey::Delete => 0x75,
        NamedKey::End => 0x77,
        NamedKey::PageDown => 0x79,
        NamedKey::ArrowLeft => 0x7B,
        NamedKey::ArrowRight => 0x7C,
        NamedKey::ArrowDown => 0x7D,
        NamedKey::ArrowUp => 0x7E,
        NamedKey::Insert => 0x72, // kVK_Help on Apple keyboards
        _ => return None,
    })
}

const fn macos_code(code: Code) -> Option<u32> {
    Some(match code {
        Code::KeyA => 0x00,
        Code::KeyS => 0x01,
        Code::KeyD => 0x02,
        Code::KeyF => 0x03,
        Code::KeyH => 0x04,
        Code::KeyG => 0x05,
        Code::KeyZ => 0x06,
        Code::KeyX => 0x07,
        Code::KeyC => 0x08,
        Code::KeyV => 0x09,
        Code::KeyB => 0x0B,
        Code::KeyQ => 0x0C,
        Code::KeyW => 0x0D,
        Code::KeyE => 0x0E,
        Code::KeyR => 0x0F,
        Code::KeyY => 0x10,
        Code::KeyT => 0x11,
        Code::Digit1 => 0x12,
        Code::Digit2 => 0x13,
        Code::Digit3 => 0x14,
        Code::Digit4 => 0x15,
        Code::Digit6 => 0x16,
        Code::Digit5 => 0x17,
        Code::Equal => 0x18,
        Code::Digit9 => 0x19,
        Code::Digit7 => 0x1A,
        Code::Minus => 0x1B,
        Code::Digit8 => 0x1C,
        Code::Digit0 => 0x1D,
        Code::BracketRight => 0x1E,
        Code::KeyO => 0x1F,
        Code::KeyU => 0x20,
        Code::BracketLeft => 0x21,
        Code::KeyI => 0x22,
        Code::KeyP => 0x23,
        Code::Enter => 0x24,
        Code::KeyL => 0x25,
        Code::KeyJ => 0x26,
        Code::Quote => 0x27,
        Code::KeyK => 0x28,
        Code::Semicolon => 0x29,
        Code::Backslash => 0x2A,
        Code::Comma => 0x2B,
        Code::Slash => 0x2C,
        Code::KeyN => 0x2D,
        Code::KeyM => 0x2E,
        Code::Period => 0x2F,
        Code::Tab => 0x30,
        Code::Space => 0x31,
        Code::Backquote => 0x32,
        Code::Backspace => 0x33,
        Code::Escape => 0x35,
        Code::F1 => 0x7A,
        Code::F2 => 0x78,
        Code::F3 => 0x63,
        Code::F4 => 0x76,
        Code::F5 => 0x60,
        Code::F6 => 0x61,
        Code::F7 => 0x62,
        Code::F8 => 0x64,
        Code::F9 => 0x65,
        Code::F10 => 0x6D,
        Code::F11 => 0x67,
        Code::F12 => 0x6F,
        Code::F13 => 0x69,
        Code::F14 => 0x6B,
        Code::F15 => 0x71,
        Code::F16 => 0x6A,
        Code::F17 => 0x40,
        Code::F18 => 0x4F,
        Code::F19 => 0x50,
        Code::F20 => 0x5A,
        Code::Home => 0x73,
        Code::PageUp => 0x74,
        Code::Delete => 0x75,
        Code::End => 0x77,
        Code::PageDown => 0x79,
        Code::ArrowLeft => 0x7B,
        Code::ArrowRight => 0x7C,
        Code::ArrowDown => 0x7D,
        Code::ArrowUp => 0x7E,
        Code::Insert => 0x72,
        _ => return None,
    })
}

/// Win32 `RegisterHotKey` virtual-key code (`VK_*`).
pub fn windows_virtual_key(key: &HotkeyKey) -> Result<u32, HotkeyError> {
    match key {
        HotkeyKey::Physical(code) => windows_code(*code)
            .ok_or_else(|| HotkeyError::UnmappableKey(format!("physical key {code:?}"))),
        HotkeyKey::Logical(Key::Named(named)) => windows_named(*named)
            .ok_or_else(|| HotkeyError::UnmappableKey(format!("named key {named:?}"))),
        HotkeyKey::Logical(Key::Character(text)) => {
            let mut chars = text.chars();
            let (Some(ch), None) = (chars.next(), chars.next()) else {
                return Err(HotkeyError::UnmappableKey(format!(
                    "multi-codepoint key {text:?}"
                )));
            };
            windows_ascii_char(ch.to_ascii_lowercase())
                .ok_or_else(|| HotkeyError::UnmappableKey(format!("character {text:?}")))
        }
    }
}

const fn windows_ascii_char(ch: char) -> Option<u32> {
    Some(match ch {
        'a'..='z' => (ch as u32) - ('a' as u32) + 0x41,
        '0'..='9' => ch as u32,
        ' ' => 0x20,
        ';' => 0xBA,
        '=' => 0xBB,
        ',' => 0xBC,
        '-' => 0xBD,
        '.' => 0xBE,
        '/' => 0xBF,
        '`' => 0xC0,
        '[' => 0xDB,
        '\\' => 0xDC,
        ']' => 0xDD,
        '\'' => 0xDE,
        _ => return None,
    })
}

const fn windows_named(named: NamedKey) -> Option<u32> {
    Some(match named {
        NamedKey::Backspace => 0x08,
        NamedKey::Tab => 0x09,
        NamedKey::Enter => 0x0D,
        NamedKey::Escape => 0x1B,
        NamedKey::PageUp => 0x21,
        NamedKey::PageDown => 0x22,
        NamedKey::End => 0x23,
        NamedKey::Home => 0x24,
        NamedKey::ArrowLeft => 0x25,
        NamedKey::ArrowUp => 0x26,
        NamedKey::ArrowRight => 0x27,
        NamedKey::ArrowDown => 0x28,
        NamedKey::Insert => 0x2D,
        NamedKey::Delete => 0x2E,
        NamedKey::F1 => 0x70,
        NamedKey::F2 => 0x71,
        NamedKey::F3 => 0x72,
        NamedKey::F4 => 0x73,
        NamedKey::F5 => 0x74,
        NamedKey::F6 => 0x75,
        NamedKey::F7 => 0x76,
        NamedKey::F8 => 0x77,
        NamedKey::F9 => 0x78,
        NamedKey::F10 => 0x79,
        NamedKey::F11 => 0x7A,
        NamedKey::F12 => 0x7B,
        NamedKey::F13 => 0x7C,
        NamedKey::F14 => 0x7D,
        NamedKey::F15 => 0x7E,
        NamedKey::F16 => 0x7F,
        NamedKey::F17 => 0x80,
        NamedKey::F18 => 0x81,
        NamedKey::F19 => 0x82,
        NamedKey::F20 => 0x83,
        NamedKey::F21 => 0x84,
        NamedKey::F22 => 0x85,
        NamedKey::F23 => 0x86,
        NamedKey::F24 => 0x87,
        _ => return None,
    })
}

const fn windows_code(code: Code) -> Option<u32> {
    Some(match code {
        Code::KeyA => 0x41,
        Code::KeyB => 0x42,
        Code::KeyC => 0x43,
        Code::KeyD => 0x44,
        Code::KeyE => 0x45,
        Code::KeyF => 0x46,
        Code::KeyG => 0x47,
        Code::KeyH => 0x48,
        Code::KeyI => 0x49,
        Code::KeyJ => 0x4A,
        Code::KeyK => 0x4B,
        Code::KeyL => 0x4C,
        Code::KeyM => 0x4D,
        Code::KeyN => 0x4E,
        Code::KeyO => 0x4F,
        Code::KeyP => 0x50,
        Code::KeyQ => 0x51,
        Code::KeyR => 0x52,
        Code::KeyS => 0x53,
        Code::KeyT => 0x54,
        Code::KeyU => 0x55,
        Code::KeyV => 0x56,
        Code::KeyW => 0x57,
        Code::KeyX => 0x58,
        Code::KeyY => 0x59,
        Code::KeyZ => 0x5A,
        Code::Digit0 => 0x30,
        Code::Digit1 => 0x31,
        Code::Digit2 => 0x32,
        Code::Digit3 => 0x33,
        Code::Digit4 => 0x34,
        Code::Digit5 => 0x35,
        Code::Digit6 => 0x36,
        Code::Digit7 => 0x37,
        Code::Digit8 => 0x38,
        Code::Digit9 => 0x39,
        Code::Space => 0x20,
        Code::Semicolon => 0xBA,
        Code::Equal => 0xBB,
        Code::Comma => 0xBC,
        Code::Minus => 0xBD,
        Code::Period => 0xBE,
        Code::Slash => 0xBF,
        Code::Backquote => 0xC0,
        Code::BracketLeft => 0xDB,
        Code::Backslash => 0xDC,
        Code::BracketRight => 0xDD,
        Code::Quote => 0xDE,
        Code::Backspace => 0x08,
        Code::Tab => 0x09,
        Code::Enter => 0x0D,
        Code::Escape => 0x1B,
        Code::PageUp => 0x21,
        Code::PageDown => 0x22,
        Code::End => 0x23,
        Code::Home => 0x24,
        Code::ArrowLeft => 0x25,
        Code::ArrowUp => 0x26,
        Code::ArrowRight => 0x27,
        Code::ArrowDown => 0x28,
        Code::Insert => 0x2D,
        Code::Delete => 0x2E,
        Code::F1 => 0x70,
        Code::F2 => 0x71,
        Code::F3 => 0x72,
        Code::F4 => 0x73,
        Code::F5 => 0x74,
        Code::F6 => 0x75,
        Code::F7 => 0x76,
        Code::F8 => 0x77,
        Code::F9 => 0x78,
        Code::F10 => 0x79,
        Code::F11 => 0x7A,
        Code::F12 => 0x7B,
        Code::F13 => 0x7C,
        Code::F14 => 0x7D,
        Code::F15 => 0x7E,
        Code::F16 => 0x7F,
        Code::F17 => 0x80,
        Code::F18 => 0x81,
        Code::F19 => 0x82,
        Code::F20 => 0x83,
        Code::F21 => 0x84,
        Code::F22 => 0x85,
        Code::F23 => 0x86,
        Code::F24 => 0x87,
        _ => return None,
    })
}

/// X11 keysym (`XK_*` from `<X11/keysymdef.h>`).
pub fn x11_keysym(key: &HotkeyKey) -> Result<u32, HotkeyError> {
    match key {
        HotkeyKey::Physical(code) => x11_code(*code)
            .ok_or_else(|| HotkeyError::UnmappableKey(format!("physical key {code:?}"))),
        HotkeyKey::Logical(Key::Named(named)) => x11_named(*named)
            .ok_or_else(|| HotkeyError::UnmappableKey(format!("named key {named:?}"))),
        HotkeyKey::Logical(Key::Character(text)) => {
            let mut chars = text.chars();
            let (Some(ch), None) = (chars.next(), chars.next()) else {
                return Err(HotkeyError::UnmappableKey(format!(
                    "multi-codepoint key {text:?}"
                )));
            };
            let lower = ch.to_lowercase().next().unwrap_or(ch);
            let codepoint = u32::from(lower);
            if (0x20..=0x7E).contains(&codepoint) {
                Ok(codepoint)
            } else if codepoint >= 0xA0 {
                // X11 Unicode keysym encoding (`0x01000000 | ucs`).
                Ok(0x0100_0000 | codepoint)
            } else {
                Err(HotkeyError::UnmappableKey(format!("character {text:?}")))
            }
        }
    }
}

const fn x11_named(named: NamedKey) -> Option<u32> {
    Some(match named {
        NamedKey::Backspace => 0xFF08,
        NamedKey::Tab => 0xFF09,
        NamedKey::Enter => 0xFF0D,
        NamedKey::Escape => 0xFF1B,
        NamedKey::Home => 0xFF50,
        NamedKey::ArrowLeft => 0xFF51,
        NamedKey::ArrowUp => 0xFF52,
        NamedKey::ArrowRight => 0xFF53,
        NamedKey::ArrowDown => 0xFF54,
        NamedKey::PageUp => 0xFF55,
        NamedKey::PageDown => 0xFF56,
        NamedKey::End => 0xFF57,
        NamedKey::Insert => 0xFF63,
        NamedKey::Delete => 0xFFFF,
        NamedKey::F1 => 0xFFBE,
        NamedKey::F2 => 0xFFBF,
        NamedKey::F3 => 0xFFC0,
        NamedKey::F4 => 0xFFC1,
        NamedKey::F5 => 0xFFC2,
        NamedKey::F6 => 0xFFC3,
        NamedKey::F7 => 0xFFC4,
        NamedKey::F8 => 0xFFC5,
        NamedKey::F9 => 0xFFC6,
        NamedKey::F10 => 0xFFC7,
        NamedKey::F11 => 0xFFC8,
        NamedKey::F12 => 0xFFC9,
        NamedKey::F13 => 0xFFCA,
        NamedKey::F14 => 0xFFCB,
        NamedKey::F15 => 0xFFCC,
        NamedKey::F16 => 0xFFCD,
        NamedKey::F17 => 0xFFCE,
        NamedKey::F18 => 0xFFCF,
        NamedKey::F19 => 0xFFD0,
        NamedKey::F20 => 0xFFD1,
        NamedKey::F21 => 0xFFD2,
        NamedKey::F22 => 0xFFD3,
        NamedKey::F23 => 0xFFD4,
        NamedKey::F24 => 0xFFD5,
        _ => return None,
    })
}

const fn x11_code(code: Code) -> Option<u32> {
    Some(match code {
        Code::KeyA => b'a' as u32,
        Code::KeyB => b'b' as u32,
        Code::KeyC => b'c' as u32,
        Code::KeyD => b'd' as u32,
        Code::KeyE => b'e' as u32,
        Code::KeyF => b'f' as u32,
        Code::KeyG => b'g' as u32,
        Code::KeyH => b'h' as u32,
        Code::KeyI => b'i' as u32,
        Code::KeyJ => b'j' as u32,
        Code::KeyK => b'k' as u32,
        Code::KeyL => b'l' as u32,
        Code::KeyM => b'm' as u32,
        Code::KeyN => b'n' as u32,
        Code::KeyO => b'o' as u32,
        Code::KeyP => b'p' as u32,
        Code::KeyQ => b'q' as u32,
        Code::KeyR => b'r' as u32,
        Code::KeyS => b's' as u32,
        Code::KeyT => b't' as u32,
        Code::KeyU => b'u' as u32,
        Code::KeyV => b'v' as u32,
        Code::KeyW => b'w' as u32,
        Code::KeyX => b'x' as u32,
        Code::KeyY => b'y' as u32,
        Code::KeyZ => b'z' as u32,
        Code::Digit0 => b'0' as u32,
        Code::Digit1 => b'1' as u32,
        Code::Digit2 => b'2' as u32,
        Code::Digit3 => b'3' as u32,
        Code::Digit4 => b'4' as u32,
        Code::Digit5 => b'5' as u32,
        Code::Digit6 => b'6' as u32,
        Code::Digit7 => b'7' as u32,
        Code::Digit8 => b'8' as u32,
        Code::Digit9 => b'9' as u32,
        Code::Space => 0x20,
        Code::Semicolon => b';' as u32,
        Code::Equal => b'=' as u32,
        Code::Comma => b',' as u32,
        Code::Minus => b'-' as u32,
        Code::Period => b'.' as u32,
        Code::Slash => b'/' as u32,
        Code::Backquote => b'`' as u32,
        Code::BracketLeft => b'[' as u32,
        Code::Backslash => b'\\' as u32,
        Code::BracketRight => b']' as u32,
        Code::Quote => b'\'' as u32,
        Code::Backspace => 0xFF08,
        Code::Tab => 0xFF09,
        Code::Enter => 0xFF0D,
        Code::Escape => 0xFF1B,
        Code::Home => 0xFF50,
        Code::ArrowLeft => 0xFF51,
        Code::ArrowUp => 0xFF52,
        Code::ArrowRight => 0xFF53,
        Code::ArrowDown => 0xFF54,
        Code::PageUp => 0xFF55,
        Code::PageDown => 0xFF56,
        Code::End => 0xFF57,
        Code::Insert => 0xFF63,
        Code::Delete => 0xFFFF,
        Code::F1 => 0xFFBE,
        Code::F2 => 0xFFBF,
        Code::F3 => 0xFFC0,
        Code::F4 => 0xFFC1,
        Code::F5 => 0xFFC2,
        Code::F6 => 0xFFC3,
        Code::F7 => 0xFFC4,
        Code::F8 => 0xFFC5,
        Code::F9 => 0xFFC6,
        Code::F10 => 0xFFC7,
        Code::F11 => 0xFFC8,
        Code::F12 => 0xFFC9,
        Code::F13 => 0xFFCA,
        Code::F14 => 0xFFCB,
        Code::F15 => 0xFFCC,
        Code::F16 => 0xFFCD,
        Code::F17 => 0xFFCE,
        Code::F18 => 0xFFCF,
        Code::F19 => 0xFFD0,
        Code::F20 => 0xFFD1,
        Code::F21 => 0xFFD2,
        Code::F22 => 0xFFD3,
        Code::F23 => 0xFFD4,
        Code::F24 => 0xFFD5,
        _ => return None,
    })
}

/// XDG `org.freedesktop.portal.GlobalShortcuts` `preferred_trigger` format
/// (`xdg-shortcuts` specification: `CTRL+ALT+SHIFT+LOGO+<xkb-keysym-name>`).
pub fn portal_trigger(hotkey: &Hotkey) -> Result<String, HotkeyError> {
    let key_name = portal_key_name(hotkey.key())?;
    let mut parts: Vec<&str> = Vec::with_capacity(5);
    let mods = hotkey.modifiers();
    if mods.contains(Modifiers::CONTROL) {
        parts.push("CTRL");
    }
    if mods.contains(Modifiers::ALT) {
        parts.push("ALT");
    }
    if mods.contains(Modifiers::SHIFT) {
        parts.push("SHIFT");
    }
    if mods.contains(Modifiers::SUPER) {
        parts.push("LOGO");
    }
    parts.push(&key_name);
    Ok(parts.join("+"))
}

fn portal_key_name(key: &HotkeyKey) -> Result<String, HotkeyError> {
    let keysym = x11_keysym(key)?;
    if let Some(ch) = char::from_u32(keysym) {
        let named_punct = match ch {
            ' ' => Some("space"),
            '!' => Some("exclam"),
            '\'' => Some("apostrophe"),
            ',' => Some("comma"),
            '-' => Some("minus"),
            '.' => Some("period"),
            '/' => Some("slash"),
            ';' => Some("semicolon"),
            '=' => Some("equal"),
            '[' => Some("bracketleft"),
            '\\' => Some("backslash"),
            ']' => Some("bracketright"),
            '`' => Some("grave"),
            _ => None,
        };
        if let Some(name) = named_punct {
            return Ok(name.to_owned());
        }
        if ch.is_ascii_digit() || ch.is_ascii_lowercase() {
            return Ok(ch.to_string());
        }
    }
    Ok(match keysym {
        0xFF08 => "BackSpace".to_owned(),
        0xFF09 => "Tab".to_owned(),
        0xFF0D => "Return".to_owned(),
        0xFF1B => "Escape".to_owned(),
        0xFF50 => "Home".to_owned(),
        0xFF51 => "Left".to_owned(),
        0xFF52 => "Up".to_owned(),
        0xFF53 => "Right".to_owned(),
        0xFF54 => "Down".to_owned(),
        0xFF55 => "Prior".to_owned(),
        0xFF56 => "Next".to_owned(),
        0xFF57 => "End".to_owned(),
        0xFF63 => "Insert".to_owned(),
        0xFFFF => "Delete".to_owned(),
        sym if (0xFFBE..=0xFFD5).contains(&sym) => format!("F{}", sym - 0xFFBD),
        other => {
            return Err(HotkeyError::UnmappableKey(format!(
                "keysym {other:#x} has no XDG shortcut trigger name"
            )));
        }
    })
}
