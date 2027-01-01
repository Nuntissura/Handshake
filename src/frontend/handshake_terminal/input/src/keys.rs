use handshake_terminal_screen::Modes;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Mods {
    pub shift: bool,
    pub alt: bool,
    pub ctrl: bool,
}

impl Mods {
    /// As xterm numbers them, from 1.
    fn number(self) -> u8 {
        1 + u8::from(self.shift) + 2 * u8::from(self.alt) + 4 * u8::from(self.ctrl)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Key {
    Enter,
    Backspace,
    Tab,
    Escape,
    Up,
    Down,
    Left,
    Right,
    Home,
    End,
    Insert,
    Delete,
    PageUp,
    PageDown,
    /// F1 to F24.
    Function(u8),
    /// The character of the key without Ctrl and Alt. Only for combinations; ordinary typing arrives as text.
    Char(char),
}

/// What a key press sends. `None` for a key that sends nothing or whose character arrives as text, such as with AltGr,
/// which Windows reports as Ctrl and Alt together.
pub fn key(key: Key, mods: Mods, modes: Modes) -> Option<String> {
    let number = mods.number();
    let letter = |letter: char| {
        if number > 1 {
            format!("\x1b[1;{number}{letter}")
        } else if modes.application_cursor {
            format!("\x1bO{letter}")
        } else {
            format!("\x1b[{letter}")
        }
    };
    let numbered = |code: u8| {
        if number > 1 {
            format!("\x1b[{code};{number}~")
        } else {
            format!("\x1b[{code}~")
        }
    };
    let alt = if mods.alt { "\x1b" } else { "" };
    Some(match key {
        Key::Enter => format!("{alt}\r"),
        Key::Backspace => format!("{alt}{}", if mods.ctrl { '\x08' } else { '\x7f' }),
        Key::Tab if mods.shift => "\x1b[Z".to_owned(),
        Key::Tab => "\t".to_owned(),
        Key::Escape => format!("{alt}\x1b"),
        Key::Up => letter('A'),
        Key::Down => letter('B'),
        Key::Right => letter('C'),
        Key::Left => letter('D'),
        Key::Home => letter('H'),
        Key::End => letter('F'),
        Key::Insert => numbered(2),
        Key::Delete => numbered(3),
        Key::PageUp => numbered(5),
        Key::PageDown => numbered(6),
        Key::Function(at @ 1..=4) => {
            let letter = char::from(b'P' + at - 1);
            if number > 1 {
                format!("\x1b[1;{number}{letter}")
            } else {
                format!("\x1bO{letter}")
            }
        }
        Key::Function(at @ 5..=24) => {
            const CODES: [u8; 20] = [15, 17, 18, 19, 20, 21, 23, 24, 25, 26, 28, 29, 31, 32, 33, 34, 42, 43, 44, 45];
            numbered(CODES[usize::from(at - 5)])
        }
        Key::Function(_) => return None,
        Key::Char(_) if mods.ctrl && mods.alt => return None,
        Key::Char(ch) if mods.ctrl => control(ch)?.to_string(),
        Key::Char(ch) if mods.alt => {
            let ch = if mods.shift { ch.to_ascii_uppercase() } else { ch };
            format!("\x1b{ch}")
        }
        Key::Char(_) => return None,
    })
}

/// The control character of Ctrl with a key.
fn control(ch: char) -> Option<char> {
    Some(match ch.to_ascii_lowercase() {
        letter @ 'a'..='z' => char::from(letter as u8 - b'a' + 1),
        ' ' | '2' | '@' => '\0',
        '[' | '3' => '\x1b',
        '\\' | '4' => '\x1c',
        ']' | '5' => '\x1d',
        '^' | '6' => '\x1e',
        '_' | '-' | '/' | '7' => '\x1f',
        '8' => '\x7f',
        _ => return None,
    })
}
