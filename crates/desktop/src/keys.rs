//! Adapted from can1357/oh-my-pi 800b23dd6c35b194ff8529141a265759e7f06b79
//! crates/pi-natives/src/desktop (MIT, see ../LICENSE).
use anyhow::{Result, bail, ensure};
use objc2_core_graphics::CGEventFlags as Flags;
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyName {
    Ctrl,
    Alt,
    Shift,
    Meta,
    Enter,
    Escape,
    Tab,
    Space,
    Backspace,
    Delete,
    Insert,
    Home,
    End,
    PageUp,
    PageDown,
    Up,
    Down,
    Left,
    Right,
    CapsLock,
    NumLock,
    PrintScreen,
    F1,
    F2,
    F3,
    F4,
    F5,
    F6,
    F7,
    F8,
    F9,
    F10,
    F11,
    F12,
    F13,
    F14,
    F15,
    F16,
    F17,
    F18,
    F19,
    F20,
    F21,
    F22,
    F23,
    F24,
    Char(char),
}

pub fn parse_key(value: &str) -> Result<KeyName> {
    let normalized = value.trim().to_ascii_uppercase();
    let key = match normalized.as_str() {
        "CTRL" | "CONTROL" => KeyName::Ctrl,
        "SHIFT" => KeyName::Shift,
        "ALT" | "OPTION" => KeyName::Alt,
        "META" | "CMD" | "COMMAND" | "SUPER" | "WIN" | "WINDOWS" => KeyName::Meta,
        "ENTER" | "RETURN" => KeyName::Enter,
        "ESC" | "ESCAPE" => KeyName::Escape,
        "TAB" => KeyName::Tab,
        "MINUS" => KeyName::Char('-'),
        "EQUAL" => KeyName::Char('='),
        "SLASH" => KeyName::Char('/'),
        "COMMA" => KeyName::Char(','),
        "PERIOD" => KeyName::Char('.'),
        "BRACKETLEFT" => KeyName::Char('['),
        "BRACKETRIGHT" => KeyName::Char(']'),
        "SPACE" => KeyName::Space,
        "BACKSPACE" => KeyName::Backspace,
        "DELETE" | "DEL" => KeyName::Delete,
        "INSERT" => KeyName::Insert,
        "HOME" => KeyName::Home,
        "END" => KeyName::End,
        "PAGEUP" => KeyName::PageUp,
        "PAGEDOWN" => KeyName::PageDown,
        "UP" | "ARROWUP" => KeyName::Up,
        "DOWN" | "ARROWDOWN" => KeyName::Down,
        "LEFT" | "ARROWLEFT" => KeyName::Left,
        "RIGHT" | "ARROWRIGHT" => KeyName::Right,
        "CAPSLOCK" => KeyName::CapsLock,
        "NUMLOCK" => KeyName::NumLock,
        "PRINTSCREEN" | "PRINTSCR" => KeyName::PrintScreen,
        "F1" => KeyName::F1,
        "F2" => KeyName::F2,
        "F3" => KeyName::F3,
        "F4" => KeyName::F4,
        "F5" => KeyName::F5,
        "F6" => KeyName::F6,
        "F7" => KeyName::F7,
        "F8" => KeyName::F8,
        "F9" => KeyName::F9,
        "F10" => KeyName::F10,
        "F11" => KeyName::F11,
        "F12" => KeyName::F12,
        "F13" => KeyName::F13,
        "F14" => KeyName::F14,
        "F15" => KeyName::F15,
        "F16" => KeyName::F16,
        "F17" => KeyName::F17,
        "F18" => KeyName::F18,
        "F19" => KeyName::F19,
        "F20" => KeyName::F20,
        "F21" => KeyName::F21,
        "F22" => KeyName::F22,
        "F23" => KeyName::F23,
        "F24" => KeyName::F24,
        _ => {
            let mut chars = value.trim().chars();
            match (chars.next(), chars.next()) {
                (Some(character), None) => {
                    KeyName::Char(character.to_lowercase().next().unwrap_or(character))
                }
                _ => bail!("unsupported key `{value}`"),
            }
        }
    };
    Ok(key)
}

fn key_code(key: KeyName) -> Result<u16> {
    let code = match key {
        KeyName::Ctrl => 59,
        KeyName::Alt => 58,
        KeyName::Shift => 56,
        KeyName::Meta => 55,
        KeyName::Enter => 36,
        KeyName::Escape => 53,
        KeyName::Tab => 48,
        KeyName::Space => 49,
        KeyName::Backspace => 51,
        KeyName::Delete => 117,
        KeyName::Insert => 114,
        KeyName::Home => 115,
        KeyName::End => 119,
        KeyName::PageUp => 116,
        KeyName::PageDown => 121,
        KeyName::Up => 126,
        KeyName::Down => 125,
        KeyName::Left => 123,
        KeyName::Right => 124,
        KeyName::CapsLock => 57,
        KeyName::NumLock => 71,
        KeyName::PrintScreen => 105,
        KeyName::F1 => 122,
        KeyName::F2 => 120,
        KeyName::F3 => 99,
        KeyName::F4 => 118,
        KeyName::F5 => 96,
        KeyName::F6 => 97,
        KeyName::F7 => 98,
        KeyName::F8 => 100,
        KeyName::F9 => 101,
        KeyName::F10 => 109,
        KeyName::F11 => 103,
        KeyName::F12 => 111,
        KeyName::F13 => 105,
        KeyName::F14 => 107,
        KeyName::F15 => 113,
        KeyName::F16 => 106,
        KeyName::F17 => 64,
        KeyName::F18 => 79,
        KeyName::F19 => 80,
        KeyName::F20 => 90,
        KeyName::F21 => 110,
        KeyName::F22 => 111,
        KeyName::F23 => 112,
        KeyName::F24 => 113,
        KeyName::Char(character) => char_key_code(character)?,
    };
    Ok(code)
}

fn char_key_code(character: char) -> Result<u16> {
    let normalized = character.to_ascii_lowercase();
    let code = match normalized {
        'a' => 0,
        's' => 1,
        'd' => 2,
        'f' => 3,
        'h' => 4,
        'g' => 5,
        'z' => 6,
        'x' => 7,
        'c' => 8,
        'v' => 9,
        'b' => 11,
        'q' => 12,
        'w' => 13,
        'e' => 14,
        'r' => 15,
        'y' => 16,
        't' => 17,
        '1' => 18,
        '2' => 19,
        '3' => 20,
        '4' => 21,
        '6' => 22,
        '5' => 23,
        '=' => 24,
        '9' => 25,
        '7' => 26,
        '-' => 27,
        '8' => 28,
        '0' => 29,
        ']' => 30,
        'o' => 31,
        'u' => 32,
        '[' => 33,
        'i' => 34,
        'p' => 35,
        'l' => 37,
        'j' => 38,
        '\'' => 39,
        'k' => 40,
        ';' => 41,
        '\\' => 42,
        ',' => 43,
        '/' => 44,
        'n' => 45,
        'm' => 46,
        '.' => 47,
        '`' => 50,
        _ => {
            bail!("key '{character}' has no macOS virtual keycode");
        }
    };
    Ok(code)
}

pub fn chord(value: &str) -> Result<(u16, Flags)> {
    let mut parts = value.rsplit('+');
    let code = key_code(parse_key(parts.next().unwrap_or_default())?)?;
    let mut flags = Flags::empty();
    for part in parts {
        let flag = match parse_key(part)? {
            KeyName::Ctrl => Flags::MaskControl,
            KeyName::Shift => Flags::MaskShift,
            KeyName::Meta => Flags::MaskCommand,
            KeyName::Alt => Flags::MaskAlternate,
            _ => bail!("Invalid key modifier"),
        };
        ensure!(!flags.contains(flag), "Duplicate modifier");
        flags |= flag;
    }
    Ok((code, flags))
}
