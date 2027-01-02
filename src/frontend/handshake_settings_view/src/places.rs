//! The list of places at the left.

use std::cell::RefCell;
use std::rc::Rc;

use handshake_page_view::{Act, Actor, Block, List, Look, Page, Row, Words};

/// What the list and the part share.
pub(crate) struct Places {
    /// Of each place the name and how far it is moved to the right.
    pub names: Rc<Vec<(&'static str, u8)>>,
    pub chosen: usize,
}

pub(crate) struct PlacesPage(pub Rc<RefCell<Places>>);

impl Page for PlacesPage {
    fn blocks(&self) -> Vec<Block> {
        let places = self.0.borrow();
        let names = places.names.clone();
        vec![Block::List(List {
            id: "settings.places".to_owned(),
            name: "Places in the settings".to_owned(),
            rows: names.len(),
            selected: Some(places.chosen),
            shown: 0,
            field: None,
            row: Rc::new(move |at| {
                let (name, level) = names[at];
                Row { words: vec![Words::new(name, Look::Normal)], level, ..Row::default() }
            }),
        })]
    }

    fn act(&mut self, act: Act, _: Actor) -> Result<(), String> {
        if let Act::Pick(_, at) | Act::Move(_, at) = act {
            self.0.borrow_mut().chosen = at;
        }
        Ok(())
    }
}
