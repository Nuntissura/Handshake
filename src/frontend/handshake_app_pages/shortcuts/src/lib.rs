//! The page Settings > Shortcuts, without drawing code.
//!
//! A person searches by words or by pressing keys, opens a line, and presses the new keys; Enter takes them and Escape
//! stops. Other commands on the pressed keys are shown before they are taken. A model may search, and nothing more.

mod state;
mod view;

use std::cell::RefCell;
use std::rc::Rc;

use handshake_page_view::{Act, Actor, Block, Chord, Page};
use handshake_shortcuts::{Refused, Shortcuts};

pub use state::Save;
use state::State;

const ID: &str = "settings.shortcuts";

pub struct ShortcutsPage(State);

impl ShortcutsPage {
    /// The shortcuts are those of the whole window, so that a change works at once.
    pub fn new(shortcuts: Rc<RefCell<Shortcuts>>, save: Save) -> Self {
        Self(State::new(shortcuts, save))
    }

    /// `shows`: whether a command with other keys also shows those of the start.
    pub fn with_start_keys(mut self, shows: Box<dyn Fn() -> bool>) -> Self {
        self.0.shows_start = shows;
        self
    }
}

impl Page for ShortcutsPage {
    fn person_left(&mut self) {
        self.0.search(String::new());
    }

    fn blocks(&self) -> Vec<Block> {
        view::blocks(&self.0)
    }

    fn act(&mut self, act: Act, by: Actor) -> Result<(), String> {
        let state = &mut self.0;
        match act {
            Act::Type(id, text) if id == view::SEARCH => {
                state.search(text);
                return Ok(());
            }
            _ if by == Actor::Model => return Err(Refused::ByModel.to_string()),
            _ => {}
        }
        match act {
            Act::Type(id, text) if id == view::WHEN => {
                if let Some(open) = &mut state.open {
                    open.when = text;
                }
                Ok(())
            }
            Act::Enter(id) if id == view::WHEN => state.take_condition(),
            Act::Press(id) => match id.as_str() {
                view::PRESS_TO_SEARCH => {
                    state.press_to_search();
                    Ok(())
                }
                view::CHANGE => {
                    state.press_to_change();
                    Ok(())
                }
                view::ADD => {
                    state.press_to_add();
                    Ok(())
                }
                view::TAKE => state.take_pressed(),
                view::STOP => {
                    state.pressing = None;
                    Ok(())
                }
                view::TAKE_WHEN => state.take_condition(),
                view::REMOVE => state.remove(),
                view::RESET => state.reset(),
                view::CLOSE => {
                    state.close();
                    Ok(())
                }
                _ => {
                    let row = view::ids(&state.rows).position(|row| id == view::opens(&row));
                    if let Some(row) = row.map(|index| state.rows[index].clone()) {
                        state.open(row);
                    }
                    Ok(())
                }
            },
            _ => Ok(()),
        }
    }

    fn update(&mut self) {
        self.0.look_again();
    }

    fn records(&self) -> bool {
        self.0.pressing.is_some()
    }

    fn key(&mut self, chord: Chord, by: Actor) -> Result<(), String> {
        if by == Actor::Model {
            return Err(Refused::ByModel.to_string());
        }
        self.0.key(chord)
    }
}
