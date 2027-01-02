//! The list of places at the left, with the field to search in.

use std::cell::RefCell;
use std::rc::Rc;

use handshake_page_view::{Act, Actor, Block, Field, List, Look, Page, Row, Words};
use handshake_settings_registry::Level;

const SEARCH: &str = "settings.search";
const ONLY_CHANGED: &str = "settings.only-changed";

/// What the list, the pages and the part share.
pub(crate) struct Places {
    /// Of each place the name and how far it is moved to the right.
    pub names: Rc<Vec<(&'static str, u8)>>,
    pub chosen: usize,
    /// What is searched for.
    pub typed: String,
    pub only_changed: bool,
    /// For whom the person chooses.
    pub level: Level,
    /// The name of a language in the settings. None: for every language.
    pub language: Option<String>,
}

impl Places {
    /// What was found is shown, and not the chosen place.
    pub fn searches(&self) -> bool {
        self.only_changed || !self.typed.trim().is_empty()
    }

    pub fn go(&mut self, at: usize) {
        (self.chosen, self.only_changed) = (at, false);
        self.typed.clear();
    }
}

pub(crate) struct PlacesPage(pub Rc<RefCell<Places>>);

impl Page for PlacesPage {
    fn blocks(&self) -> Vec<Block> {
        let places = self.0.borrow();
        let names = places.names.clone();
        vec![
            Block::Field(Field {
                id: SEARCH.to_owned(),
                name: "Search the settings".to_owned(),
                value: places.typed.clone(),
                hint: "Search the settings".to_owned(),
                error: None,
            }),
            Block::Switch { id: ONLY_CHANGED.to_owned(), name: "Only what was changed".to_owned(), on: places.only_changed },
            Block::List(List {
                id: "settings.places".to_owned(),
                name: "Places in the settings".to_owned(),
                rows: names.len(),
                selected: (!places.searches()).then_some(places.chosen),
                shown: 0,
                field: None,
                row: Rc::new(move |at| {
                    let (name, level) = names[at];
                    Row { words: vec![Words::new(name, Look::Normal)], level, ..Row::default() }
                }),
            }),
        ]
    }

    fn act(&mut self, act: Act, _: Actor) -> Result<(), String> {
        let mut places = self.0.borrow_mut();
        match act {
            Act::Pick(_, at) | Act::Move(_, at) => places.go(at),
            Act::Type(_, text) => places.typed = text,
            Act::Switch(_, on) => places.only_changed = on,
            _ => {}
        }
        Ok(())
    }
}
