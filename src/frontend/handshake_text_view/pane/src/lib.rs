//! One view of an open text in an area of a part: [`TextPane`] draws it, scrolls it, and takes typed and composed text,
//! the pointer, commands and what assistive tools ask. The part that holds it opens and saves the file.

mod access;
mod around;
mod bars;
mod colors;
mod inset;
mod markdown;
mod pane;
mod peek;
mod popup;
mod rows;

pub use bars::Bar;
pub use colors::code_color;
pub use handshake_text_drawing::Sign;
pub use handshake_text_look::Options;
pub use inset::Inset;
pub use pane::{actor, TextPane};
pub use popup::Popup;
pub use rows::LineLook;
