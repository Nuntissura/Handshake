//! A key of a Handshake window as a key of `handshake_shortcuts`.

use handshake_shell_input::{KeyInput, KeyPhase};
use handshake_shell_window::{KeyCode, LogicalKey, Modifiers, NamedKey};
use handshake_shortcuts::{Chord, Key, Press};

/// `None` for a release, a modifier alone and a key that only came along with the focus.
pub fn press(input: &KeyInput, held: Modifiers) -> Option<Press> {
    if input.phase == KeyPhase::Release || input.focus_sync {
        return None;
    }
    let key = match &input.logical {
        LogicalKey::Named(name) => named(*name)?,
        LogicalKey::Text(text) => written(text.as_str(), input.physical.code, held.shift),
        _ => at(input.physical.code),
    };
    let chord = Chord { ctrl: held.control, shift: held.shift, alt: held.alt, meta: held.logo, key };
    Some(Press { chord, writes: writes(input) })
}

/// Whether the key types a character that is not just its own letter, as AltGr does.
fn writes(input: &KeyInput) -> bool {
    match &input.logical {
        LogicalKey::Dead(_) => true,
        LogicalKey::Text(text) => {
            let text = text.as_str();
            let own = text.len() == 1 && text.as_bytes()[0].is_ascii_alphanumeric()
                || sign(text, false).is_some_and(|key| key == at(input.physical.code));
            !own
        }
        _ => false,
    }
}

/// Letters and signs by what the layout makes of them, digits by their place: on a French keyboard they need Shift.
fn written(text: &str, place: KeyCode, shift: bool) -> Key {
    let by_place = at(place);
    if place.name().starts_with("Digit") || place.name().starts_with("Numpad") {
        return by_place;
    }
    if text.len() == 1 && text.as_bytes()[0].is_ascii_alphabetic() {
        return Key::from_name(text).unwrap_or(by_place);
    }
    sign(text, shift).unwrap_or(by_place)
}

fn sign(text: &str, shift: bool) -> Option<Key> {
    Some(match text {
        "[" => Key::OpenBracket,
        "]" => Key::CloseBracket,
        "/" => Key::Slash,
        "\\" => Key::Backslash,
        "," => Key::Comma,
        "." => Key::Period,
        ";" => Key::Semicolon,
        "'" => Key::Quote,
        "-" => Key::Minus,
        "=" | "+" => Key::Equals,
        "`" => Key::Backtick,
        " " => Key::Space,
        "{" if shift => Key::OpenBracket,
        "}" if shift => Key::CloseBracket,
        "?" if shift => Key::Slash,
        "|" if shift => Key::Backslash,
        "<" if shift => Key::Comma,
        ">" if shift => Key::Period,
        ":" if shift => Key::Semicolon,
        "\"" if shift => Key::Quote,
        "_" if shift => Key::Minus,
        "~" if shift => Key::Backtick,
        _ => return None,
    })
}

/// `None` for a modifier.
fn named(name: NamedKey) -> Option<Key> {
    Some(match name {
        NamedKey::Alt
        | NamedKey::AltGraph
        | NamedKey::CapsLock
        | NamedKey::Control
        | NamedKey::Fn
        | NamedKey::FnLock
        | NamedKey::NumLock
        | NamedKey::ScrollLock
        | NamedKey::Shift
        | NamedKey::Super => return None,
        NamedKey::Pause => Key::PauseBreak,
        name => Key::from_name(name.name()).unwrap_or(Key::Other),
    })
}

/// What a US keyboard has at this place.
fn at(place: KeyCode) -> Key {
    let name = place.name();
    let name = name.strip_prefix("Key").or_else(|| name.strip_prefix("Digit")).unwrap_or(name);
    match name {
        "BracketLeft" => Key::OpenBracket,
        "BracketRight" => Key::CloseBracket,
        "Equal" => Key::Equals,
        "Backquote" => Key::Backtick,
        "NumpadEnter" => Key::Enter,
        name => Key::from_name(name).unwrap_or(Key::Other),
    }
}
