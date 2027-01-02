//! The lists after `[[` and `#` while a note is written, for any pane that takes an
//! [`Assist`](handshake_text_view_session::Assist): the notes of the window and the quick note alike.
//!
//! ```ignore
//! let source = Source { finder: Rc::new(move || finder_of_the_open_workspace()), choices, wake };
//! pane.set_assist(Box::new(LinkTyping::new(Rc::new(move || Some(id.clone())), source.clone())));
//! ```
//!
//! Enter or Tab takes an entry. `#`, `^` and `|` take the name that is chosen and go on with a heading, a block or the
//! text to show. Ctrl+Space opens the list again.

mod entries;
mod typing;

use std::rc::Rc;
use std::sync::Arc;

use handshake_note_link_finding::Finder;
use handshake_note_links::Style;

pub use typing::{LinkTyping, Whose};

/// What the person chose in the settings.
#[derive(Clone, Debug, Default)]
pub struct Choices {
    /// How new links are written.
    pub style: Style,
    /// The notes that are left out.
    pub excluded: Vec<String>,
}

/// What every view needs; one for the whole window.
#[derive(Clone)]
pub struct Source {
    /// For the open workspace. None: nobody is signed in, or no workspace is open.
    pub finder: Rc<dyn Fn() -> Option<Arc<Finder>>>,
    pub choices: Rc<dyn Fn() -> Choices>,
    /// Asks for a frame, from any thread.
    pub wake: Arc<dyn Fn() + Send + Sync>,
}
