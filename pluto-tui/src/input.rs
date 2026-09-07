//! Crossterm input adapter for the application-neutral key vocabulary.

use crate::contract::Key;
use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};

/// Normalize a key press or repeat. Release, lock, media, and modifier-only
/// events have no application key and return `None`.
pub fn translate_key(event: KeyEvent) -> Option<Key> {
    match event.kind {
        KeyEventKind::Release => return None,
        KeyEventKind::Press | KeyEventKind::Repeat => {}
    }
    let control = event.modifiers.contains(KeyModifiers::CONTROL);
    let alt = event.modifiers.contains(KeyModifiers::ALT);
    let shift = event.modifiers.contains(KeyModifiers::SHIFT);
    Some(match event.code {
        KeyCode::Char(c) if control => Key::Ctrl(c),
        KeyCode::Char(c) if alt => Key::Alt(c),
        KeyCode::Char(c) => Key::Char(c),
        KeyCode::Backspace => Key::Backspace,
        KeyCode::Enter => Key::Enter,
        KeyCode::Esc => Key::Esc,
        KeyCode::Tab => Key::Tab,
        KeyCode::BackTab => Key::BackTab,
        KeyCode::Up if shift => Key::ShiftUp,
        KeyCode::Down if shift => Key::ShiftDown,
        KeyCode::Left if shift => Key::ShiftLeft,
        KeyCode::Right if shift => Key::ShiftRight,
        KeyCode::Up => Key::Up,
        KeyCode::Down => Key::Down,
        KeyCode::Left => Key::Left,
        KeyCode::Right => Key::Right,
        KeyCode::Home => Key::Home,
        KeyCode::End => Key::End,
        KeyCode::PageUp => Key::PageUp,
        KeyCode::PageDown => Key::PageDown,
        KeyCode::Delete => Key::Delete,
        KeyCode::Insert => Key::Insert,
        KeyCode::F(number) => Key::Function(number),
        // Locks, media, and modifier-only presses carry no application key.
        // Enumerated rather than caught by `_`: `KeyCode` is not
        // `#[non_exhaustive]`, so a crossterm upgrade that adds a key fails to
        // compile here and has to be classified. Under a catch-all it would
        // instead become silently unreachable, which is the defect this
        // adapter was written to remove.
        KeyCode::Null
        | KeyCode::CapsLock
        | KeyCode::ScrollLock
        | KeyCode::NumLock
        | KeyCode::PrintScreen
        | KeyCode::Pause
        | KeyCode::Menu
        | KeyCode::KeypadBegin
        | KeyCode::Media(_)
        | KeyCode::Modifier(_) => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn navigation_and_function_keys_survive_translation() {
        for (code, key) in [
            (KeyCode::Home, Key::Home),
            (KeyCode::End, Key::End),
            (KeyCode::PageUp, Key::PageUp),
            (KeyCode::PageDown, Key::PageDown),
            (KeyCode::Delete, Key::Delete),
            (KeyCode::Insert, Key::Insert),
            (KeyCode::F(12), Key::Function(12)),
        ] {
            assert_eq!(
                translate_key(KeyEvent::new(code, KeyModifiers::NONE)),
                Some(key)
            );
        }
        assert_eq!(
            translate_key(KeyEvent::new(KeyCode::Left, KeyModifiers::SHIFT)),
            Some(Key::ShiftLeft)
        );
        assert_eq!(
            translate_key(KeyEvent::new(KeyCode::Right, KeyModifiers::SHIFT)),
            Some(Key::ShiftRight)
        );
    }

    #[test]
    fn all_control_characters_preserve_the_modifier() {
        for character in 'a'..='z' {
            assert_eq!(
                translate_key(KeyEvent::new(
                    KeyCode::Char(character),
                    KeyModifiers::CONTROL
                )),
                Some(Key::Ctrl(character))
            );
        }
    }

    #[test]
    fn releases_and_unsupported_hardware_events_have_no_key() {
        let mut event = KeyEvent::new(KeyCode::Char('x'), KeyModifiers::NONE);
        event.kind = KeyEventKind::Release;
        assert_eq!(translate_key(event), None);
        event.kind = KeyEventKind::Repeat;
        assert_eq!(translate_key(event), Some(Key::Char('x')));
        assert_eq!(
            translate_key(KeyEvent::new(KeyCode::Null, KeyModifiers::NONE)),
            None
        );
    }
}
