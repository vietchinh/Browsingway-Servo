//! Translation of the plugin's input messages into Servo input events.
//!
//! Keyboard input arrives as raw Win32 window messages (WM_KEYDOWN/WM_CHAR/... with
//! wParam/lParam), exactly as the game window received them. [`KeyTranslator`] turns
//! them into DOM-style key events: named keys (arrows, Enter, F-keys, ...) are reported
//! on WM_KEYDOWN, printable keys wait for the WM_CHAR that carries the layout-correct
//! character, and Ctrl/Alt shortcuts are reported directly from the virtual key.

use std::collections::HashMap;

use bw_protocol::{Cursor as BwCursor, mouse_mask};
use servo::{Code, Cursor, Key, KeyState, KeyboardEvent, Location, Modifiers, MouseButton, NamedKey};

pub const WM_KEYDOWN: i32 = 0x0100;
pub const WM_KEYUP: i32 = 0x0101;
pub const WM_CHAR: i32 = 0x0102;
pub const WM_SYSKEYDOWN: i32 = 0x0104;
pub const WM_SYSKEYUP: i32 = 0x0105;
pub const WM_SYSCHAR: i32 = 0x0106;

/// Servo mouse buttons contained in a `MouseButton` mask from the protocol.
pub fn mouse_buttons(mask: u32) -> impl Iterator<Item = MouseButton> {
    [
        (mouse_mask::PRIMARY, MouseButton::Primary),
        (mouse_mask::SECONDARY, MouseButton::Secondary),
        (mouse_mask::TERTIARY, MouseButton::Auxiliary),
        (mouse_mask::FOURTH, MouseButton::Back),
        (mouse_mask::FIFTH, MouseButton::Forward),
    ]
    .into_iter()
    .filter(move |(bit, _)| mask & bit != 0)
    .map(|(_, button)| button)
}

/// Wheel notches (ImGui units, positive = away from the user) to pixels.
pub const WHEEL_PIXELS_PER_NOTCH: f64 = 100.0;

pub fn cursor_to_protocol(cursor: Cursor) -> BwCursor {
    match cursor {
        Cursor::None => BwCursor::None,
        Cursor::Default => BwCursor::Default,
        Cursor::Pointer => BwCursor::Pointer,
        Cursor::ContextMenu => BwCursor::ContextMenu,
        Cursor::Help => BwCursor::Help,
        Cursor::Progress => BwCursor::Progress,
        Cursor::Wait => BwCursor::Wait,
        Cursor::Cell => BwCursor::Cell,
        Cursor::Crosshair => BwCursor::Crosshair,
        Cursor::Text => BwCursor::Text,
        Cursor::VerticalText => BwCursor::VerticalText,
        Cursor::Alias => BwCursor::Alias,
        Cursor::Copy => BwCursor::Copy,
        Cursor::Move => BwCursor::Move,
        Cursor::NoDrop => BwCursor::NoDrop,
        Cursor::NotAllowed => BwCursor::NotAllowed,
        Cursor::Grab => BwCursor::Grab,
        Cursor::Grabbing => BwCursor::Grabbing,
        Cursor::EResize => BwCursor::EResize,
        Cursor::NResize => BwCursor::NResize,
        Cursor::NeResize => BwCursor::NeResize,
        Cursor::NwResize => BwCursor::NwResize,
        Cursor::SResize => BwCursor::SResize,
        Cursor::SeResize => BwCursor::SeResize,
        Cursor::SwResize => BwCursor::SwResize,
        Cursor::WResize => BwCursor::WResize,
        Cursor::EwResize => BwCursor::EwResize,
        Cursor::NsResize => BwCursor::NsResize,
        Cursor::NeswResize => BwCursor::NeswResize,
        Cursor::NwseResize => BwCursor::NwseResize,
        Cursor::ColResize => BwCursor::ColResize,
        Cursor::RowResize => BwCursor::RowResize,
        Cursor::AllScroll => BwCursor::AllScroll,
        Cursor::ZoomIn => BwCursor::ZoomIn,
        Cursor::ZoomOut => BwCursor::ZoomOut,
    }
}

/// Stateful Win32 key message -> DOM key event translator (one per overlay).
#[derive(Default)]
pub struct KeyTranslator {
    modifiers: Modifiers,
    /// A printable WM_KEYDOWN waiting for its WM_CHAR: (virtual key, code, repeat).
    pending_down: Option<(u32, Code, bool)>,
    /// Key reported for each held virtual key, so WM_KEYUP reports the same key.
    held: HashMap<u32, (Key, Code)>,
    /// High surrogate of a character split over two WM_CHAR messages.
    high_surrogate: Option<u16>,
}

impl KeyTranslator {
    pub fn translate(&mut self, msg: i32, wparam: i32, lparam: i32) -> Vec<KeyboardEvent> {
        let vk = wparam as u32;
        let lparam = lparam as u32;
        match msg {
            WM_KEYDOWN | WM_SYSKEYDOWN => self.key_down(vk, lparam),
            WM_KEYUP | WM_SYSKEYUP => self.key_up(vk, lparam),
            WM_CHAR | WM_SYSCHAR => self.character(wparam as u32 as u16),
            _ => Vec::new(),
        }
    }

    fn key_down(&mut self, vk: u32, lparam: u32) -> Vec<KeyboardEvent> {
        let code = code_from_lparam(lparam);
        let repeat = lparam & (1 << 30) != 0;
        self.update_modifiers(vk, true);
        let mut events = self.flush_pending();

        if let Some(named) = named_key(vk) {
            self.held.insert(vk, (Key::Named(named), code));
            events.push(self.event(KeyState::Down, Key::Named(named), code, repeat));
            return events;
        }

        let ctrl = self.modifiers.contains(Modifiers::CONTROL);
        let alt = self.modifiers.contains(Modifiers::ALT);
        // Ctrl+key / Alt+key produce control characters (or nothing) in WM_CHAR, so the
        // key is derived from the virtual key. Ctrl+Alt is AltGr on many layouts and
        // produces a real character, so it goes through WM_CHAR like plain typing.
        if (ctrl || alt)
            && !(ctrl && alt)
            && let Some(ch) = shortcut_char(vk, self.modifiers.contains(Modifiers::SHIFT))
        {
            let key = Key::Character(ch.to_string());
            self.held.insert(vk, (key.clone(), code));
            events.push(self.event(KeyState::Down, key, code, repeat));
            return events;
        }

        self.pending_down = Some((vk, code, repeat));
        events
    }

    fn key_up(&mut self, vk: u32, lparam: u32) -> Vec<KeyboardEvent> {
        self.update_modifiers(vk, false);
        let mut events = self.flush_pending();
        let (key, code) = match self.held.remove(&vk) {
            Some(held) => held,
            None => match named_key(vk) {
                Some(named) => (Key::Named(named), code_from_lparam(lparam)),
                None => return events,
            },
        };
        events.push(self.event(KeyState::Up, key, code, false));
        events
    }

    fn character(&mut self, unit: u16) -> Vec<KeyboardEvent> {
        if (0xD800..0xDC00).contains(&unit) {
            self.high_surrogate = Some(unit);
            return Vec::new();
        }
        let units: Vec<u16> = self.high_surrogate.take().into_iter().chain([unit]).collect();
        let text = String::from_utf16_lossy(&units);
        // Control characters belong to keys already reported as named keys/shortcuts.
        if text.chars().all(|c| c.is_control()) {
            return Vec::new();
        }
        let key = Key::Character(text);
        match self.pending_down.take() {
            Some((vk, code, repeat)) => {
                self.held.insert(vk, (key.clone(), code));
                vec![self.event(KeyState::Down, key, code, repeat)]
            }
            // A character without a key (IME, dead key sequences, injected input).
            None => vec![
                self.event(KeyState::Down, key.clone(), Code::Unidentified, false),
                self.event(KeyState::Up, key, Code::Unidentified, false),
            ],
        }
    }

    /// A printable key whose WM_CHAR never came (e.g. a dead key): report it unidentified, and
    /// remember it as held, so its WM_KEYUP reports the matching keyup.
    fn flush_pending(&mut self) -> Vec<KeyboardEvent> {
        let Some((vk, code, repeat)) = self.pending_down.take() else { return Vec::new() };
        let key = Key::Named(NamedKey::Unidentified);
        self.held.insert(vk, (key.clone(), code));
        vec![self.event(KeyState::Down, key, code, repeat)]
    }

    fn update_modifiers(&mut self, vk: u32, down: bool) {
        let flag = match vk {
            0x10 | 0xA0 | 0xA1 => Modifiers::SHIFT,
            0x11 | 0xA2 | 0xA3 => Modifiers::CONTROL,
            0x12 | 0xA4 | 0xA5 => Modifiers::ALT,
            0x5B | 0x5C => Modifiers::META,
            _ => return,
        };
        self.modifiers.set(flag, down);
    }

    fn event(&self, state: KeyState, key: Key, code: Code, repeat: bool) -> KeyboardEvent {
        KeyboardEvent::new_without_event(state, key, code, location(code), self.modifiers, repeat, false)
    }
}

fn shortcut_char(vk: u32, shift: bool) -> Option<char> {
    let ch = match vk {
        0x30..=0x39 => char::from_u32(vk)?,
        0x41..=0x5A => {
            let upper = char::from_u32(vk)?;
            if shift { upper } else { upper.to_ascii_lowercase() }
        }
        0x20 => ' ',
        _ => return None,
    };
    Some(ch)
}

fn named_key(vk: u32) -> Option<NamedKey> {
    Some(match vk {
        0x08 => NamedKey::Backspace,
        0x09 => NamedKey::Tab,
        0x0C => NamedKey::Clear,
        0x0D => NamedKey::Enter,
        0x10 | 0xA0 | 0xA1 => NamedKey::Shift,
        0x11 | 0xA2 | 0xA3 => NamedKey::Control,
        0x12 | 0xA4 | 0xA5 => NamedKey::Alt,
        0x13 => NamedKey::Pause,
        0x14 => NamedKey::CapsLock,
        0x1B => NamedKey::Escape,
        0x21 => NamedKey::PageUp,
        0x22 => NamedKey::PageDown,
        0x23 => NamedKey::End,
        0x24 => NamedKey::Home,
        0x25 => NamedKey::ArrowLeft,
        0x26 => NamedKey::ArrowUp,
        0x27 => NamedKey::ArrowRight,
        0x28 => NamedKey::ArrowDown,
        0x2C => NamedKey::PrintScreen,
        0x2D => NamedKey::Insert,
        0x2E => NamedKey::Delete,
        0x5B | 0x5C => NamedKey::Meta,
        0x5D => NamedKey::ContextMenu,
        0x70 => NamedKey::F1,
        0x71 => NamedKey::F2,
        0x72 => NamedKey::F3,
        0x73 => NamedKey::F4,
        0x74 => NamedKey::F5,
        0x75 => NamedKey::F6,
        0x76 => NamedKey::F7,
        0x77 => NamedKey::F8,
        0x78 => NamedKey::F9,
        0x79 => NamedKey::F10,
        0x7A => NamedKey::F11,
        0x7B => NamedKey::F12,
        0x90 => NamedKey::NumLock,
        0x91 => NamedKey::ScrollLock,
        _ => return None,
    })
}

/// Physical key from the scan code in lParam bits 16-23 (+ extended flag in bit 24).
fn code_from_lparam(lparam: u32) -> Code {
    let scancode = (lparam >> 16) & 0xFF;
    let extended = lparam & (1 << 24) != 0;
    use Code::*;
    match (scancode, extended) {
        (0x01, _) => Escape,
        (0x02, _) => Digit1,
        (0x03, _) => Digit2,
        (0x04, _) => Digit3,
        (0x05, _) => Digit4,
        (0x06, _) => Digit5,
        (0x07, _) => Digit6,
        (0x08, _) => Digit7,
        (0x09, _) => Digit8,
        (0x0A, _) => Digit9,
        (0x0B, _) => Digit0,
        (0x0C, _) => Minus,
        (0x0D, _) => Equal,
        (0x0E, _) => Backspace,
        (0x0F, _) => Tab,
        (0x10, _) => KeyQ,
        (0x11, _) => KeyW,
        (0x12, _) => KeyE,
        (0x13, _) => KeyR,
        (0x14, _) => KeyT,
        (0x15, _) => KeyY,
        (0x16, _) => KeyU,
        (0x17, _) => KeyI,
        (0x18, _) => KeyO,
        (0x19, _) => KeyP,
        (0x1A, _) => BracketLeft,
        (0x1B, _) => BracketRight,
        (0x1C, false) => Enter,
        (0x1C, true) => NumpadEnter,
        (0x1D, false) => ControlLeft,
        (0x1D, true) => ControlRight,
        (0x1E, _) => KeyA,
        (0x1F, _) => KeyS,
        (0x20, _) => KeyD,
        (0x21, _) => KeyF,
        (0x22, _) => KeyG,
        (0x23, _) => KeyH,
        (0x24, _) => KeyJ,
        (0x25, _) => KeyK,
        (0x26, _) => KeyL,
        (0x27, _) => Semicolon,
        (0x28, _) => Quote,
        (0x29, _) => Backquote,
        (0x2A, _) => ShiftLeft,
        (0x2B, _) => Backslash,
        (0x2C, _) => KeyZ,
        (0x2D, _) => KeyX,
        (0x2E, _) => KeyC,
        (0x2F, _) => KeyV,
        (0x30, _) => KeyB,
        (0x31, _) => KeyN,
        (0x32, _) => KeyM,
        (0x33, _) => Comma,
        (0x34, _) => Period,
        (0x35, false) => Slash,
        (0x35, true) => NumpadDivide,
        (0x36, _) => ShiftRight,
        (0x37, false) => NumpadMultiply,
        (0x37, true) => PrintScreen,
        (0x38, false) => AltLeft,
        (0x38, true) => AltRight,
        (0x39, _) => Space,
        (0x3A, _) => CapsLock,
        (0x3B, _) => F1,
        (0x3C, _) => F2,
        (0x3D, _) => F3,
        (0x3E, _) => F4,
        (0x3F, _) => F5,
        (0x40, _) => F6,
        (0x41, _) => F7,
        (0x42, _) => F8,
        (0x43, _) => F9,
        (0x44, _) => F10,
        (0x45, _) => NumLock,
        (0x46, _) => ScrollLock,
        (0x47, false) => Numpad7,
        (0x47, true) => Home,
        (0x48, false) => Numpad8,
        (0x48, true) => ArrowUp,
        (0x49, false) => Numpad9,
        (0x49, true) => PageUp,
        (0x4A, _) => NumpadSubtract,
        (0x4B, false) => Numpad4,
        (0x4B, true) => ArrowLeft,
        (0x4C, _) => Numpad5,
        (0x4D, false) => Numpad6,
        (0x4D, true) => ArrowRight,
        (0x4E, _) => NumpadAdd,
        (0x4F, false) => Numpad1,
        (0x4F, true) => End,
        (0x50, false) => Numpad2,
        (0x50, true) => ArrowDown,
        (0x51, false) => Numpad3,
        (0x51, true) => PageDown,
        (0x52, false) => Numpad0,
        (0x52, true) => Insert,
        (0x53, false) => NumpadDecimal,
        (0x53, true) => Delete,
        (0x56, _) => IntlBackslash,
        (0x57, _) => F11,
        (0x58, _) => F12,
        (0x5B, true) => MetaLeft,
        (0x5C, true) => MetaRight,
        (0x5D, true) => ContextMenu,
        _ => Unidentified,
    }
}

fn location(code: Code) -> Location {
    use Code::*;
    match code {
        ShiftLeft | ControlLeft | AltLeft | MetaLeft => Location::Left,
        ShiftRight | ControlRight | AltRight | MetaRight => Location::Right,
        Numpad0 | Numpad1 | Numpad2 | Numpad3 | Numpad4 | Numpad5 | Numpad6 | Numpad7 | Numpad8 | Numpad9
        | NumpadAdd | NumpadSubtract | NumpadMultiply | NumpadDivide | NumpadDecimal | NumpadEnter => {
            Location::Numpad
        }
        _ => Location::Standard,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// lParam for a key with the given scan code.
    fn lp(scancode: u32, extended: bool, up: bool) -> i32 {
        let mut l = 1 | (scancode << 16);
        if extended {
            l |= 1 << 24;
        }
        if up {
            l |= (1 << 30) | (1 << 31);
        }
        l as i32
    }

    fn summary(events: &[KeyboardEvent]) -> Vec<(KeyState, String, Code)> {
        events.iter().map(|e| (e.event.state, e.event.key.to_string(), e.event.code)).collect()
    }

    #[test]
    fn printable_key_waits_for_wm_char() {
        let mut t = KeyTranslator::default();
        assert!(t.translate(WM_KEYDOWN, 0x41, lp(0x1E, false, false)).is_empty());
        let down = t.translate(WM_CHAR, 'a' as i32, lp(0x1E, false, false));
        assert_eq!(summary(&down), vec![(KeyState::Down, "a".into(), Code::KeyA)]);
        let up = t.translate(WM_KEYUP, 0x41, lp(0x1E, false, true));
        assert_eq!(summary(&up), vec![(KeyState::Up, "a".into(), Code::KeyA)]);
    }

    #[test]
    fn dead_key_without_character_gets_its_keyup() {
        // German layout: ^ (VK_OEM_5, scan code 0x29) is a dead key; WM_CHAR only follows the next key.
        let mut t = KeyTranslator::default();
        assert!(t.translate(WM_KEYDOWN, 0xDC, lp(0x29, false, false)).is_empty());
        let up = t.translate(WM_KEYUP, 0xDC, lp(0x29, false, true));
        assert_eq!(
            summary(&up),
            vec![(KeyState::Down, "Unidentified".into(), Code::Backquote), (KeyState::Up, "Unidentified".into(), Code::Backquote)]
        );
    }

    #[test]
    fn layout_character_wins_over_virtual_key() {
        // German layout: the Z key (scan code 0x15) types 'z' while VK is 'Z' (0x5A).
        let mut t = KeyTranslator::default();
        t.translate(WM_KEYDOWN, 0x5A, lp(0x15, false, false));
        let down = t.translate(WM_CHAR, 'z' as i32, lp(0x15, false, false));
        assert_eq!(summary(&down), vec![(KeyState::Down, "z".into(), Code::KeyY)]);
    }

    #[test]
    fn named_keys_ignore_their_control_characters() {
        let mut t = KeyTranslator::default();
        let down = t.translate(WM_KEYDOWN, 0x0D, lp(0x1C, false, false));
        assert_eq!(summary(&down), vec![(KeyState::Down, "Enter".into(), Code::Enter)]);
        assert!(t.translate(WM_CHAR, '\r' as i32, lp(0x1C, false, false)).is_empty());
        let up = t.translate(WM_KEYUP, 0x0D, lp(0x1C, false, true));
        assert_eq!(summary(&up), vec![(KeyState::Up, "Enter".into(), Code::Enter)]);
    }

    #[test]
    fn ctrl_shortcuts_use_the_virtual_key() {
        let mut t = KeyTranslator::default();
        t.translate(WM_KEYDOWN, 0x11, lp(0x1D, false, false));
        let down = t.translate(WM_KEYDOWN, 0x43, lp(0x2E, false, false));
        assert_eq!(summary(&down), vec![(KeyState::Down, "c".into(), Code::KeyC)]);
        assert!(down[0].event.modifiers.contains(Modifiers::CONTROL));
        // WM_CHAR delivers 0x03 (ETX) for Ctrl+C, which must not produce a second event.
        assert!(t.translate(WM_CHAR, 0x03, lp(0x2E, false, false)).is_empty());
        let up = t.translate(WM_KEYUP, 0x43, lp(0x2E, false, true));
        assert_eq!(summary(&up), vec![(KeyState::Up, "c".into(), Code::KeyC)]);
    }

    #[test]
    fn altgr_characters_come_from_wm_char() {
        let mut t = KeyTranslator::default();
        t.translate(WM_KEYDOWN, 0x11, lp(0x1D, false, false));
        t.translate(WM_KEYDOWN, 0x12, lp(0x38, true, false));
        assert!(t.translate(WM_KEYDOWN, 0x51, lp(0x10, false, false)).is_empty());
        let down = t.translate(WM_CHAR, '@' as i32, lp(0x10, false, false));
        assert_eq!(summary(&down), vec![(KeyState::Down, "@".into(), Code::KeyQ)]);
    }

    #[test]
    fn surrogate_pairs_are_joined() {
        let mut t = KeyTranslator::default();
        let mut units = [0u16; 2];
        '😀'.encode_utf16(&mut units);
        assert!(t.translate(WM_CHAR, units[0] as i32, 0).is_empty());
        let events = t.translate(WM_CHAR, units[1] as i32, 0);
        assert_eq!(events.len(), 2);
        assert_eq!(events[0].event.key, Key::Character("😀".into()));
    }

    #[test]
    fn extended_scancodes_map_to_navigation_keys() {
        assert_eq!(code_from_lparam(lp(0x48, true, false) as u32), Code::ArrowUp);
        assert_eq!(code_from_lparam(lp(0x48, false, false) as u32), Code::Numpad8);
        assert_eq!(location(Code::Numpad8), Location::Numpad);
    }

    #[test]
    fn mouse_masks() {
        let buttons: Vec<_> = mouse_buttons(mouse_mask::PRIMARY | mouse_mask::TERTIARY).collect();
        assert_eq!(buttons, vec![MouseButton::Primary, MouseButton::Auxiliary]);
    }
}
