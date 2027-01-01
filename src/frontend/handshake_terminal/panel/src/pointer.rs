use handshake_terminal_input::{mouse, wheel, Button, Mods, Mouse, MouseEvent, Wheel};
use handshake_terminal_screen::{Pick, Place};

use crate::{TerminalId, Terminals};

/// The mouse over a terminal. Rows count from the first line shown.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Pointer {
    pub event: MouseEvent,
    pub row: usize,
    pub column: usize,
    /// On the right half of the cell.
    pub right_half: bool,
    /// 2 for a double click and so on.
    pub clicks: u8,
    pub mods: Mods,
}

impl Terminals {
    /// Sends the mouse to a program that asked for it, or selects text: cells, words with a double click, lines with a
    /// triple one, a rectangle with Alt. Returns text to put on the clipboard when the settings copy a selection.
    pub fn pointer(&mut self, id: TerminalId, pointer: Pointer) -> Option<String> {
        let copy = self.settings.copy_on_select;
        let terminal = self.open.get_mut(&id)?;
        let may_type = terminal.may_type();
        let (modes, place, at_end) = {
            let screen = &terminal.state().screen;
            let place = Place { line: screen.view_top() + pointer.row as u64, column: pointer.column };
            (screen.modes(), place, screen.at_end())
        };
        if may_type && at_end && !terminal.selecting {
            let event = Mouse { event: pointer.event, row: pointer.row, column: pointer.column, mods: pointer.mods };
            if let Some(text) = mouse(event, modes) {
                terminal.send(text);
                return None;
            }
        }
        match pointer.event {
            MouseEvent::Press(Button::Left) => {
                terminal.selecting = true;
                let mut state = terminal.state();
                let screen = &mut state.screen;
                if pointer.mods.shift && screen.selected().is_some() {
                    screen.select_to(place, pointer.right_half);
                } else {
                    let pick = match pointer.clicks {
                        0 | 1 if pointer.mods.alt => Pick::Block,
                        0 | 1 => Pick::Text,
                        2 => Pick::Word,
                        _ => Pick::Line,
                    };
                    screen.select(pick, place, pointer.right_half);
                }
                None
            }
            MouseEvent::Move(Some(Button::Left)) if terminal.selecting => {
                terminal.state().screen.select_to(place, pointer.right_half);
                None
            }
            MouseEvent::Release(Button::Left) if terminal.selecting => {
                terminal.selecting = false;
                let state = terminal.state();
                copy.then(|| state.screen.selected_text()).flatten()
            }
            _ => None,
        }
    }

    /// The wheel by lines; negative is up. Scrolls, or goes to a full-screen program.
    pub fn wheel(&self, id: TerminalId, lines: i64, row: usize, column: usize, mods: Mods) {
        let Some(terminal) = self.open.get(&id) else {
            return;
        };
        let modes = terminal.state().screen.modes();
        match wheel(lines, row, column, mods, modes) {
            Wheel::Send(text) => drop(terminal.send(text)),
            Wheel::Scroll(lines) => terminal.state().screen.scroll(lines),
        }
    }

    /// The selected text, for copying.
    pub fn selected_text(&self, id: TerminalId) -> Option<String> {
        self.with_screen(id, |screen| screen.selected_text()).flatten()
    }
}
