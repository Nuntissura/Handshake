use handshake_terminal_screen::Modes;

use crate::{key, Key, Mods};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Button {
    Left,
    Middle,
    Right,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MouseEvent {
    Press(Button),
    Release(Button),
    /// With the button that is held, if any.
    Move(Option<Button>),
}

/// A mouse event at a cell of the screen, counted from 0.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Mouse {
    pub event: MouseEvent,
    pub row: usize,
    pub column: usize,
    pub mods: Mods,
}

/// What the program gets, if it asked for the mouse. `None` leaves the event to the terminal, for selecting text.
/// Shift keeps the mouse for the terminal. A host reports a move only when the cell changed.
pub fn mouse(mouse: Mouse, modes: Modes) -> Option<String> {
    let any = modes.mouse_clicks || modes.mouse_drag || modes.mouse_motion;
    if mouse.mods.shift || !any {
        return None;
    }
    let number = |button| match button {
        Button::Left => 0,
        Button::Middle => 1,
        Button::Right => 2,
    };
    let (code, released) = match mouse.event {
        MouseEvent::Press(button) => (number(button), false),
        MouseEvent::Release(button) => (number(button), true),
        MouseEvent::Move(Some(button)) if modes.mouse_drag || modes.mouse_motion => (32 + number(button), false),
        MouseEvent::Move(None) if modes.mouse_motion => (32 + 3, false),
        // The program has the mouse, but not for this.
        MouseEvent::Move(_) => return Some(String::new()),
    };
    Some(report(code, released, mouse, modes))
}

fn report(code: u8, released: bool, mouse: Mouse, modes: Modes) -> String {
    let code = code + 8 * u8::from(mouse.mods.alt) + 16 * u8::from(mouse.mods.ctrl);
    let (column, row) = (mouse.column + 1, mouse.row + 1);
    if modes.mouse_sgr {
        return format!("\x1b[<{code};{column};{row}{}", if released { 'm' } else { 'M' });
    }
    // The old form has no name for the released button, and one character for a position.
    let code = if released { code | 3 } else { code };
    let most = if modes.mouse_utf8 { 2015 } else { 95 };
    if column > most || row > most {
        return String::new();
    }
    let position = |value: usize| char::from_u32(32 + value as u32).unwrap_or(' ');
    format!("\x1b[M{}{}{}", char::from(32 + code), position(column), position(row))
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Wheel {
    Send(String),
    /// Scroll the terminal by this many lines; negative is up.
    Scroll(i64),
}

/// The wheel over a cell, by lines; negative is up.
pub fn wheel(lines: i64, row: usize, column: usize, mods: Mods, modes: Modes) -> Wheel {
    let steps = lines.unsigned_abs().min(100) as usize;
    let at = Mouse { event: MouseEvent::Move(None), row, column, mods };
    if !mods.shift && (modes.mouse_clicks || modes.mouse_drag || modes.mouse_motion) {
        return Wheel::Send(report(if lines < 0 { 64 } else { 65 }, false, at, modes).repeat(steps));
    }
    if modes.alternate_screen && modes.alternate_scroll {
        let arrow = key(if lines < 0 { Key::Up } else { Key::Down }, Mods::default(), modes).unwrap_or_default();
        return Wheel::Send(arrow.repeat(steps));
    }
    Wheel::Scroll(lines)
}
