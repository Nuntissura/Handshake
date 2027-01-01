//! The shortcut table of the code editor, and the conversion of egui's keys to it.

pub use handshake_code_editor_text_input::keymap::*;
use handshake_code_editor_text_input::Key;

/// The chord of one egui key event.
pub fn chord_from_egui(key: egui::Key, modifiers: &egui::Modifiers) -> KeyChord {
    KeyChord {
        key: key_from_egui(key),
        ctrl: modifiers.ctrl,
        alt: modifiers.alt,
        shift: modifiers.shift,
        mac_cmd: modifiers.mac_cmd,
    }
}

fn key_from_egui(key: egui::Key) -> Key {
    macro_rules! same_names {
        ($($name:ident),*) => {
            match key {
                $(egui::Key::$name => Key::$name,)*
                _ => Key::Other,
            }
        };
    }
    same_names!(
        A, B, C, D, E, F, G, H, I, J, K, L, M, N, O, P, Q, R, S, T, U, V, W, X, Y, Z, Num0, Num1, Num2,
        Num3, Num4, Num5, Num6, Num7, Num8, Num9, F1, F2, F3, F4, F5, F6, F7, F8, F9, F10, F11, F12,
        ArrowUp, ArrowDown, ArrowLeft, ArrowRight, Home, End, PageUp, PageDown, Escape, Tab, Enter,
        Backspace, Delete, Space, Insert, OpenBracket, CloseBracket, Slash, Backslash, Comma, Period,
        Semicolon, Quote, Minus, Equals, Backtick, Plus, Colon, Questionmark, Pipe
    )
}
