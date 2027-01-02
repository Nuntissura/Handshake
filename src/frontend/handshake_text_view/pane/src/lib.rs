//! One view of an open text in an area of a part: [`TextPane`] draws it, scrolls it, and takes typed and composed text,
//! the pointer, commands and what assistive tools ask. The part that holds it opens and saves the file.

mod access;
mod bars;
mod colors;
mod pane;
mod popup;
mod rows;

pub use bars::Bar;
pub use handshake_text_drawing::{Blanks, CaretShape, Look, Numbers};
pub use pane::{actor, TextPane};
