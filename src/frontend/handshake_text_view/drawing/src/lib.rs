//! Draws the rows of a text, and says what stands at a point.
//!
//! [`Surface`] takes the rows in view as plain data ([`Row`]), with the carets and selections as bytes of the document.
//! Each row is one paragraph of Kumihimo, so drawing, the caret, the selection, the pointer and the text for a screen
//! reader agree, also from right to left. It knows no document: what is typed, folded, coloured or hidden is decided by
//! who gives the rows. [`LaidRow`] is one row alone, which can wrap inside itself, for a view that places its rows itself.
//! [`Heights`] places rows of different height and leaves room between them, which its owner fills.

mod laid;
mod paint;
mod row;
mod surface;

pub use handshake_text_heights::{Heights, Special};
pub use handshake_text_look::{Blanks, CaretShape, CurrentLine, Numbers};
pub use laid::{LaidRow, RowLook};
pub use row::{recolor, Inlay, Instead, Mark, MarkLook, Row, Sign};
pub use surface::{Caret, Hit, Look, Shot, Surface, Zone};
