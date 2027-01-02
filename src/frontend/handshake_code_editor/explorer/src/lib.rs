//! The file tree as in VS Code, without a screen.
//!
//! [`Explorer`] holds the opened folders and gives the [`Row`]s to draw. The app calls [`Explorer::update`] whenever it
//! draws and at the moment that it answers; `wake` asks for a drawing when something came in. What a person does with
//! files is [`Work`]: it runs on a thread of its own and comes back as [`Done`]. [`Marks`] says what is drawn beside a
//! name.
//!
//! Cabinet holds what is open, selected and has the keyboard, and the name that is being typed (`shown`). Reading the
//! disk and the files themselves are ours.
//!
//! Only a person changes files with this. The app refuses a model before it calls [`Explorer::start`].

mod background;
mod choices;
mod filter;
mod marks;
mod picked;
mod place;
mod rows;
mod shown;
mod tree;
mod undo;
mod work;

pub use choices::{Choices, Names, OpenOrder, Order, Separator};
pub use marks::{Mark, Marks};
pub use picked::Keys;
pub use place::{Entry, Place};
pub use rows::{Kind, Row};
pub use shown::Draft;
pub use tree::{Edit, Explorer, Move, View};
pub use undo::Back;
pub use work::{Done, OpenFile, Work};
