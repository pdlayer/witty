//! Translate winit key events into bytes for the PTY.

use winit::event::KeyEvent;
use winit::keyboard::{Key, KeyCode, ModifiersState, NamedKey, PhysicalKey};

/// A terminal shortcut that never reaches the child process.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Shortcut {
    Copy,
    Paste,
    Search,
    ZoomIn,
    ZoomOut,
    ZoomReset,
}

/// Match shortcuts against the physical key, not the produced character.
///
/// On a non-Latin layout (or any layout where Shift changes the character)
/// `Ctrl+Shift+C` yields `Key::Character("С")`, so matching the logical key
/// silently breaks copy and paste. The physical key code is layout
/// independent.
pub fn shortcut(physical_key: PhysicalKey, modifiers: ModifiersState) -> Option<Shortcut> {
    if !modifiers.control_key() || !modifiers.shift_key() {
        return None;
    }
    let PhysicalKey::Code(code) = physical_key else {
        return None;
    };
    match code {
        KeyCode::KeyC => Some(Shortcut::Copy),
        KeyCode::KeyV => Some(Shortcut::Paste),
        KeyCode::KeyF => Some(Shortcut::Search),
        KeyCode::Equal | KeyCode::NumpadAdd => Some(Shortcut::ZoomIn),
        KeyCode::Minus | KeyCode::NumpadSubtract => Some(Shortcut::ZoomOut),
        KeyCode::Digit0 | KeyCode::Numpad0 => Some(Shortcut::ZoomReset),
        _ => None,
    }
}

pub fn encode_key(
    event: &KeyEvent,
    modifiers: ModifiersState,
    application_cursor: bool,
) -> Option<Vec<u8>> {
    let ctrl = modifiers.control_key();
    let alt = modifiers.alt_key();
    let shift = modifiers.shift_key();
    let param = modifier_param(modifiers);

    match &event.logical_key {
        Key::Named(named) => encode_named(*named, ctrl, alt, shift, param, application_cursor),
        Key::Character(text) => encode_text(text.as_str(), ctrl, alt, shift, param, event),
        Key::Dead(_) => None,
        _ => event.text.as_ref().map(|text| text.as_bytes().to_vec()),
    }
}

fn encode_named(
    named: NamedKey,
    ctrl: bool,
    alt: bool,
    shift: bool,
    param: u8,
    application_cursor: bool,
) -> Option<Vec<u8>> {
    let sequence = match named {
        NamedKey::Enter => "\r".to_string(),
        NamedKey::Backspace => {
            if ctrl {
                "\u{8}".to_string()
            } else {
                "\u{7f}".to_string()
            }
        }
        NamedKey::Tab => {
            if shift {
                "\x1b[Z".to_string()
            } else {
                "\t".to_string()
            }
        }
        NamedKey::Escape => "\x1b".to_string(),
        NamedKey::Space => {
            if ctrl {
                "\0".to_string()
            } else {
                " ".to_string()
            }
        }
        NamedKey::ArrowUp => cursor_key('A', param, application_cursor),
        NamedKey::ArrowDown => cursor_key('B', param, application_cursor),
        NamedKey::ArrowRight => cursor_key('C', param, application_cursor),
        NamedKey::ArrowLeft => cursor_key('D', param, application_cursor),
        NamedKey::Home => cursor_key('H', param, false),
        NamedKey::End => cursor_key('F', param, false),
        NamedKey::Insert => tilde_key(2, param),
        NamedKey::Delete => tilde_key(3, param),
        NamedKey::PageUp => tilde_key(5, param),
        NamedKey::PageDown => tilde_key(6, param),
        NamedKey::F1 => function_key('P', param),
        NamedKey::F2 => function_key('Q', param),
        NamedKey::F3 => function_key('R', param),
        NamedKey::F4 => function_key('S', param),
        NamedKey::F5 => tilde_key(15, param),
        NamedKey::F6 => tilde_key(17, param),
        NamedKey::F7 => tilde_key(18, param),
        NamedKey::F8 => tilde_key(19, param),
        NamedKey::F9 => tilde_key(20, param),
        NamedKey::F10 => tilde_key(21, param),
        NamedKey::F11 => tilde_key(23, param),
        NamedKey::F12 => tilde_key(24, param),
        _ => return None,
    };
    Some(with_alt(sequence, alt))
}

fn encode_text(
    text: &str,
    ctrl: bool,
    alt: bool,
    _shift: bool,
    _param: u8,
    event: &KeyEvent,
) -> Option<Vec<u8>> {
    // AltGr is reported as Ctrl+Alt on Linux; prefer the produced text then.
    if ctrl
        && alt
        && let Some(text) = event.text.as_ref()
        && !text.chars().any(|c| c.is_control())
    {
        return Some(text.as_bytes().to_vec());
    }

    if ctrl
        && let Some(byte) = control_byte(text).or_else(|| physical_control_byte(event.physical_key))
    {
        return Some(with_alt_bytes(vec![byte], alt));
    }

    if let Some(text) = event.text.as_ref()
        && !text.is_empty()
    {
        return Some(with_alt_bytes(text.as_bytes().to_vec(), alt));
    }

    if !text.is_empty() && !text.chars().any(|c| c.is_control()) {
        return Some(with_alt_bytes(text.as_bytes().to_vec(), alt));
    }

    None
}

fn control_byte(text: &str) -> Option<u8> {
    let mut chars = text.chars();
    let ch = chars.next()?;
    if chars.next().is_some() {
        return None;
    }
    control_byte_of(ch)
}

fn control_byte_of(ch: char) -> Option<u8> {
    let lower = ch.to_ascii_lowercase();
    if lower.is_ascii_lowercase() {
        return Some(lower as u8 - b'a' + 1);
    }
    match ch {
        '@' | '2' => Some(0),
        '[' | '3' => Some(27),
        '\\' | '4' => Some(28),
        ']' | '5' => Some(29),
        '^' | '6' => Some(30),
        '_' | '7' | '/' => Some(31),
        '?' | '8' => Some(127),
        ' ' => Some(0),
        _ => None,
    }
}

/// Control code for a Latin letter key regardless of the active layout.
///
/// On a Cyrillic layout `Ctrl+C` produces `Key::Character("с")`, which has no
/// ASCII control equivalent. The physical key still identifies the letter the
/// user pressed, so `Ctrl+C` can send `0x03` like it does on a US layout.
fn physical_control_byte(physical: PhysicalKey) -> Option<u8> {
    let PhysicalKey::Code(code) = physical else {
        return None;
    };
    let letter = match code {
        KeyCode::KeyA => 'a',
        KeyCode::KeyB => 'b',
        KeyCode::KeyC => 'c',
        KeyCode::KeyD => 'd',
        KeyCode::KeyE => 'e',
        KeyCode::KeyF => 'f',
        KeyCode::KeyG => 'g',
        KeyCode::KeyH => 'h',
        KeyCode::KeyI => 'i',
        KeyCode::KeyJ => 'j',
        KeyCode::KeyK => 'k',
        KeyCode::KeyL => 'l',
        KeyCode::KeyM => 'm',
        KeyCode::KeyN => 'n',
        KeyCode::KeyO => 'o',
        KeyCode::KeyP => 'p',
        KeyCode::KeyQ => 'q',
        KeyCode::KeyR => 'r',
        KeyCode::KeyS => 's',
        KeyCode::KeyT => 't',
        KeyCode::KeyU => 'u',
        KeyCode::KeyV => 'v',
        KeyCode::KeyW => 'w',
        KeyCode::KeyX => 'x',
        KeyCode::KeyY => 'y',
        KeyCode::KeyZ => 'z',
        _ => return None,
    };
    control_byte_of(letter)
}

fn modifier_param(modifiers: ModifiersState) -> u8 {
    1 + modifiers.shift_key() as u8
        + 2 * modifiers.alt_key() as u8
        + 4 * modifiers.control_key() as u8
}

fn cursor_key(final_char: char, param: u8, application_cursor: bool) -> String {
    if param == 1 {
        if application_cursor {
            format!("\x1bO{final_char}")
        } else {
            format!("\x1b[{final_char}")
        }
    } else {
        format!("\x1b[1;{param}{final_char}")
    }
}

fn tilde_key(number: u8, param: u8) -> String {
    if param == 1 {
        format!("\x1b[{number}~")
    } else {
        format!("\x1b[{number};{param}~")
    }
}

fn function_key(final_char: char, param: u8) -> String {
    if param == 1 {
        format!("\x1bO{final_char}")
    } else {
        format!("\x1b[1;{param}{final_char}")
    }
}

fn with_alt(sequence: String, alt: bool) -> Vec<u8> {
    with_alt_bytes(sequence.into_bytes(), alt)
}

fn with_alt_bytes(bytes: Vec<u8>, alt: bool) -> Vec<u8> {
    if alt {
        let mut out = Vec::with_capacity(bytes.len() + 1);
        out.push(0x1b);
        out.extend_from_slice(&bytes);
        out
    } else {
        bytes
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const CTRL_SHIFT: ModifiersState = ModifiersState::CONTROL.union(ModifiersState::SHIFT);

    #[test]
    fn shortcuts_are_matched_by_physical_key() {
        let cases = [
            (KeyCode::KeyC, Shortcut::Copy),
            (KeyCode::KeyV, Shortcut::Paste),
            (KeyCode::KeyF, Shortcut::Search),
            (KeyCode::Equal, Shortcut::ZoomIn),
            (KeyCode::NumpadAdd, Shortcut::ZoomIn),
            (KeyCode::Minus, Shortcut::ZoomOut),
            (KeyCode::NumpadSubtract, Shortcut::ZoomOut),
            (KeyCode::Digit0, Shortcut::ZoomReset),
            (KeyCode::Numpad0, Shortcut::ZoomReset),
        ];
        for (code, expected) in cases {
            assert_eq!(
                shortcut(PhysicalKey::Code(code), CTRL_SHIFT),
                Some(expected)
            );
        }
    }

    #[test]
    fn ctrl_letters_follow_the_physical_key_on_other_layouts() {
        // "с" is the Cyrillic key where "c" sits on a US layout.
        assert_eq!(control_byte("с"), None);
        assert_eq!(
            physical_control_byte(PhysicalKey::Code(KeyCode::KeyC)),
            Some(3)
        );
        assert_eq!(
            physical_control_byte(PhysicalKey::Code(KeyCode::KeyA)),
            Some(1)
        );
        assert_eq!(
            physical_control_byte(PhysicalKey::Code(KeyCode::KeyZ)),
            Some(26)
        );
        assert_eq!(
            physical_control_byte(PhysicalKey::Code(KeyCode::Digit1)),
            None
        );
    }

    #[test]
    fn ctrl_v_reaches_the_child_as_a_raw_byte() {
        // TUIs read images from the clipboard themselves when they see 0x16,
        // so Ctrl+V must not be turned into a paste shortcut.
        assert_eq!(
            shortcut(PhysicalKey::Code(KeyCode::KeyV), ModifiersState::CONTROL),
            None
        );
        assert_eq!(control_byte("v"), Some(0x16));
        assert_eq!(
            physical_control_byte(PhysicalKey::Code(KeyCode::KeyV)),
            Some(0x16)
        );
    }

    #[test]
    fn shortcuts_require_ctrl_and_shift() {
        for modifiers in [
            ModifiersState::CONTROL,
            ModifiersState::SHIFT,
            ModifiersState::ALT,
            ModifiersState::empty(),
        ] {
            assert_eq!(shortcut(PhysicalKey::Code(KeyCode::KeyC), modifiers), None);
        }
    }
}
