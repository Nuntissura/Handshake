//! What can be found in the search bar.

use handpick::{DeliveryStatus, ResultCategory};
use handshake_page_view::{Actor, Row, Wish};
use handshake_shell_part::PartWaker;

/// What to look for.
#[derive(Clone, Copy, Debug)]
pub struct Query<'t> {
    /// The id of the list, one of [`Source::lists`].
    pub list: &'t str,
    /// What was typed, without the letters that chose the list.
    pub text: &'t str,
    /// Only settings are wanted: `type:settings`.
    pub settings_only: bool,
}

/// One result. What the bar knows of it stays the same when the order changes.
#[derive(Clone, Debug)]
pub struct Item {
    /// Its lasting name within the source: a path, or the name of a command.
    pub key: String,
    /// How it looks. Its button comes back as [`Source::press`].
    pub row: Row,
}

pub struct Found {
    /// The best first.
    pub items: Vec<Item>,
    pub category: ResultCategory,
    /// `Partial` or `Pending` while more can come.
    pub status: DeliveryStatus,
    /// For the person, when there is nothing or something went wrong.
    pub say: String,
}

pub trait Source {
    /// The ids of the lists that it fills, of `handshake_code_editor_quick_open::Lists::standard`.
    fn lists(&self) -> &[&'static str];

    /// The commands that open the bar at one of its lists, with the id of the list.
    fn commands(&self) -> &[(&'static str, &'static str)] {
        &[]
    }

    /// The command of another part that shows this list by itself. The bar makes room for it at once.
    fn elsewhere(&self, _list: &str) -> Option<&'static str> {
        None
    }

    /// Called once, before the first search. The waker asks for a drawing from any thread.
    fn started(&mut self, _waker: PartWaker) {}

    /// The bar opened at this list. Gives the text that stands there already.
    fn opened(&mut self, _list: &str) -> String {
        String::new()
    }

    /// The person left: nothing that was typed or found here may stay.
    fn person_left(&mut self) {}

    /// Called for every change of the text, and after [`Source::changed`] said so.
    fn find(&mut self, query: Query<'_>) -> Found;

    /// Takes in what came from elsewhere. True: the results of this list are others now.
    fn changed(&mut self, _list: &str) -> bool {
        false
    }

    /// This result was chosen. The bar hides itself before the wishes are carried out.
    ///
    /// # Errors
    ///
    /// What the person has to know. The wishes that were added before are carried out all the same.
    fn pick(&mut self, key: &str, query: Query<'_>, by: Actor, wishes: &mut Vec<Wish>) -> Result<(), String>;

    /// Whether the results of this list also open to the side, with Ctrl+Enter.
    fn goes_beside(&self, _list: &str) -> bool {
        false
    }

    /// As [`Source::pick`], in the side next to the one where the person works.
    ///
    /// # Errors
    ///
    /// What the person has to know.
    fn pick_beside(&mut self, _key: &str, _query: Query<'_>, _by: Actor, _wishes: &mut Vec<Wish>) -> Result<(), String> {
        Ok(())
    }

    /// The button of this result was pressed. The bar stays.
    ///
    /// # Errors
    ///
    /// What the person has to know.
    fn press(&mut self, _key: &str, _by: Actor) -> Result<(), String> {
        Ok(())
    }
}
