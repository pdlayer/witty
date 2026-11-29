//! Translate winit key events into bytes for the PTY.

use winit::event::KeyEvent;
use winit::keyboard::{Key, KeyCode, ModifiersState, NamedKey, PhysicalKey};
use winit::platform::modifier_supplement::KeyEventExtModifierSupplement;

/// A terminal shortcut that never reaches the child process.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Shortcut {
    Copy,
    Paste,
    Search,
    ZoomIn,
    ZoomOut,
    ZoomReset,
    PreviousPrompt,
    NextPrompt,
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
        KeyCode::ArrowUp => Some(Shortcut::PreviousPrompt),
        KeyCode::ArrowDown => Some(Shortcut::NextPrompt),
        _ => None,
    }
}

/// Kitty keyboard protocol flags this terminal implements.
pub const FLAG_DISAMBIGUATE: u16 = 1;
pub const FLAG_EVENT_TYPES: u16 = 2;
pub const FLAG_ALL_KEYS: u16 = 8;
pub const FLAG_TEXT: u16 = 16;

/// Which event the child asked to see.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KeyState {
    Press,
    Repeat,
    Release,
}

pub fn encode_key(
    event: &KeyEvent,
    modifiers: ModifiersState,
    application_cursor: bool,
    flags: u16,
    state: KeyState,
) -> Option<Vec<u8>> {
    if flags & (FLAG_DISAMBIGUATE | FLAG_ALL_KEYS) == 0 {
        return if state == KeyState::Release {
            None
        } else {
            encode_legacy(event, modifiers, application_cursor)
        };
    }

    let all_keys = flags & FLAG_ALL_KEYS != 0;
    // The spec only defines associated text together with all keys.
    let report_text = all_keys && flags & FLAG_TEXT != 0;
    let event_type = (flags & FLAG_EVENT_TYPES != 0).then_some(match state {
        KeyState::Press => 1,
        KeyState::Repeat => 2,
        KeyState::Release => 3,
    });
    // Enter, Tab, Backspace and text keys have no release events unless all
    // keys are reported, so the user can still type `reset` after a crash.
    if state == KeyState::Release
        && !all_keys
        && matches!(
            &event.logical_key,
            Key::Character(_)
                | Key::Named(
                    NamedKey::Enter | NamedKey::Tab | NamedKey::Backspace | NamedKey::Space
                )
        )
    {
        return None;
    }
    // Modifier keys themselves are only reported with all keys.
    if !all_keys
        && let Key::Named(named) = event.logical_key
        && is_modifier(named)
    {
        return None;
    }
    let param = modifier_param(modifiers);

    match &event.logical_key {
        Key::Named(named) => encode_kitty_named(
            *named,
            modifiers,
            application_cursor,
            all_keys,
            event_type,
            param,
        ),
        Key::Character(text) => encode_kitty_text(
            text.as_str(),
            event,
            modifiers,
            all_keys,
            report_text,
            event_type,
            param,
        ),
        Key::Dead(_) => None,
        _ => event.text.as_ref().map(|text| text.as_bytes().to_vec()),
    }
}

fn encode_legacy(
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

/// `CSI unicode-key-code ; modifiers : event-type ; text u`.
fn csi_u(code: u32, param: u8, event: Option<u8>, text: Option<&str>) -> Vec<u8> {
    let mut out = format!("\x1b[{code}");
    if param != 1 || event.is_some() || text.is_some() {
        out.push(';');
        out.push_str(&param.to_string());
        if let Some(event) = event {
            out.push(':');
            out.push_str(&event.to_string());
        }
        if let Some(text) = text {
            out.push(';');
            let points: Vec<String> = text.chars().map(|ch| format!("{:x}", ch as u32)).collect();
            out.push_str(&points.join(":"));
        }
    }
    out.push('u');
    out.into_bytes()
}

/// The key without shift or layout-level modification, which is what the
/// protocol puts in `unicode-key-code`.
fn unshifted_code(event: &KeyEvent, fallback: &str) -> Option<u32> {
    let key = event.key_without_modifiers();
    let text = match &key {
        Key::Character(text) => text.as_str(),
        _ => fallback,
    };
    text.chars().next().map(|ch| ch as u32)
}

fn encode_kitty_named(
    named: NamedKey,
    modifiers: ModifiersState,
    application_cursor: bool,
    all_keys: bool,
    event_type: Option<u8>,
    param: u8,
) -> Option<Vec<u8>> {
    let modified = modifiers.control_key()
        || modifiers.alt_key()
        || modifiers.shift_key()
        || modifiers.super_key();
    match named {
        // These keep their legacy byte when pressed alone, so a shell can
        // still be recovered after a program leaves the mode behind.
        NamedKey::Enter => Some(if all_keys || modified {
            csi_u(13, param, event_type, None)
        } else {
            b"\r".to_vec()
        }),
        NamedKey::Tab => Some(if all_keys || modified {
            csi_u(9, param, event_type, None)
        } else {
            b"\t".to_vec()
        }),
        NamedKey::Backspace => Some(if all_keys || modified {
            csi_u(127, param, event_type, None)
        } else {
            vec![0x7f]
        }),
        NamedKey::Escape => Some(csi_u(27, param, event_type, None)),
        NamedKey::Space => Some(if all_keys || modified {
            csi_u(32, param, event_type, None)
        } else {
            b" ".to_vec()
        }),
        // Functional keys already have unambiguous escape codes; only the
        // event type is added.
        NamedKey::ArrowUp => Some(letter_key('A', param, event_type, application_cursor)),
        NamedKey::ArrowDown => Some(letter_key('B', param, event_type, application_cursor)),
        NamedKey::ArrowRight => Some(letter_key('C', param, event_type, application_cursor)),
        NamedKey::ArrowLeft => Some(letter_key('D', param, event_type, application_cursor)),
        NamedKey::Home => Some(letter_key('H', param, event_type, false)),
        NamedKey::End => Some(letter_key('F', param, event_type, false)),
        NamedKey::Insert => Some(tilde_key_with(2, param, event_type)),
        NamedKey::Delete => Some(tilde_key_with(3, param, event_type)),
        NamedKey::PageUp => Some(tilde_key_with(5, param, event_type)),
        NamedKey::PageDown => Some(tilde_key_with(6, param, event_type)),
        NamedKey::F1 => Some(letter_key('P', param, event_type, false)),
        NamedKey::F2 => Some(letter_key('Q', param, event_type, false)),
        NamedKey::F3 => Some(letter_key('R', param, event_type, false)),
        NamedKey::F4 => Some(letter_key('S', param, event_type, false)),
        NamedKey::F5 => Some(tilde_key_with(15, param, event_type)),
        NamedKey::F6 => Some(tilde_key_with(17, param, event_type)),
        NamedKey::F7 => Some(tilde_key_with(18, param, event_type)),
        NamedKey::F8 => Some(tilde_key_with(19, param, event_type)),
        NamedKey::F9 => Some(tilde_key_with(20, param, event_type)),
        NamedKey::F10 => Some(tilde_key_with(21, param, event_type)),
        NamedKey::F11 => Some(tilde_key_with(23, param, event_type)),
        NamedKey::F12 => Some(tilde_key_with(24, param, event_type)),
        _ => pua_code(named).map(|code| csi_u(code, param, event_type, None)),
    }
}

fn encode_kitty_text(
    text: &str,
    event: &KeyEvent,
    modifiers: ModifiersState,
    all_keys: bool,
    report_text: bool,
    event_type: Option<u8>,
    param: u8,
) -> Option<Vec<u8>> {
    let ctrl = modifiers.control_key();
    let alt = modifiers.alt_key();
    let plain = !ctrl && !alt && !modifiers.super_key();

    // AltGr arrives as ctrl+alt with text; that text is the key the user
    // pressed, not a shortcut.
    if !all_keys
        && ctrl
        && alt
        && let Some(text) = event.text.as_ref()
        && !text.chars().any(char::is_control)
    {
        return Some(text.as_bytes().to_vec());
    }

    if !all_keys && plain {
        return event.text.as_ref().map(|text| text.as_bytes().to_vec());
    }

    let code = unshifted_code(event, text)?;
    let text = report_text
        .then_some(event.text.as_deref())
        .flatten()
        .filter(|text| !text.is_empty() && !text.chars().any(char::is_control));
    Some(csi_u(code, param, event_type, text))
}

/// Functional keys that use the `CSI 1 ; modifiers letter` form.
fn letter_key(final_char: char, param: u8, event: Option<u8>, application_cursor: bool) -> Vec<u8> {
    if param == 1 && event.is_none() {
        if application_cursor {
            format!("\x1bO{final_char}")
        } else {
            format!("\x1b[{final_char}")
        }
        .into_bytes()
    } else {
        format!("\x1b[1;{}{final_char}", param_with_event(param, event)).into_bytes()
    }
}

/// Functional keys that use the `CSI number ; modifiers ~` form.
fn tilde_key_with(number: u8, param: u8, event: Option<u8>) -> Vec<u8> {
    if param == 1 && event.is_none() {
        format!("\x1b[{number}~").into_bytes()
    } else {
        format!("\x1b[{number};{}~", param_with_event(param, event)).into_bytes()
    }
}

fn param_with_event(param: u8, event: Option<u8>) -> String {
    match event {
        Some(event) => format!("{param}:{event}"),
        None => param.to_string(),
    }
}

fn is_modifier(named: NamedKey) -> bool {
    matches!(
        named,
        NamedKey::Shift
            | NamedKey::Control
            | NamedKey::Alt
            | NamedKey::AltGraph
            | NamedKey::Super
            | NamedKey::Meta
            | NamedKey::Hyper
            | NamedKey::CapsLock
            | NamedKey::NumLock
            | NamedKey::ScrollLock
    )
}

/// Private Use Area codes for keys that have no legacy encoding.
fn pua_code(named: NamedKey) -> Option<u32> {
    let code = match named {
        NamedKey::CapsLock => 57358,
        NamedKey::ScrollLock => 57359,
        NamedKey::NumLock => 57360,
        NamedKey::PrintScreen => 57361,
        NamedKey::Pause => 57362,
        NamedKey::ContextMenu => 57363,
        NamedKey::F13 => 57376,
        NamedKey::F14 => 57377,
        NamedKey::F15 => 57378,
        NamedKey::F16 => 57379,
        NamedKey::F17 => 57380,
        NamedKey::F18 => 57381,
        NamedKey::F19 => 57382,
        NamedKey::F20 => 57383,
        NamedKey::F21 => 57384,
        NamedKey::F22 => 57385,
        NamedKey::F23 => 57386,
        NamedKey::F24 => 57387,
        NamedKey::MediaPlay => 57428,
        NamedKey::MediaPause => 57429,
        NamedKey::MediaPlayPause => 57430,
        NamedKey::MediaStop => 57432,
        NamedKey::MediaTrackNext => 57435,
        NamedKey::MediaTrackPrevious => 57436,
        NamedKey::AudioVolumeDown => 57438,
        NamedKey::AudioVolumeUp => 57439,
        NamedKey::AudioVolumeMute => 57440,
        NamedKey::Shift => 57441,
        NamedKey::Control => 57442,
        NamedKey::Alt => 57443,
        NamedKey::Super => 57444,
        NamedKey::Meta => 57446,
        _ => return None,
    };
    Some(code)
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
        + 8 * modifiers.super_key() as u8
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
            (KeyCode::ArrowUp, Shortcut::PreviousPrompt),
            (KeyCode::ArrowDown, Shortcut::NextPrompt),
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

#[test]
fn csi_u_omits_defaults_and_encodes_events_and_text() {
    assert_eq!(csi_u(97, 1, None, None).as_slice(), b"\x1b[97u");
    assert_eq!(csi_u(97, 5, None, None).as_slice(), b"\x1b[97;5u");
    assert_eq!(csi_u(97, 5, Some(3), None).as_slice(), b"\x1b[97;5:3u");
    assert_eq!(csi_u(97, 2, None, Some("A")).as_slice(), b"\x1b[97;2;41u");
    assert_eq!(pua_code(NamedKey::CapsLock), Some(57358));
}
