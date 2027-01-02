//! Draws the rows of a text, and says what stands at a point.
//!
//! [`Surface`] takes the rows in view as plain data ([`Row`]), with the carets and selections as bytes of the document.
//! Each row is one paragraph of Kumihimo, so drawing, the caret, the selection, the pointer and the text for a screen
//! reader agree, also from right to left. It knows no document: what is typed, folded, coloured or hidden is decided by
//! who gives the rows. [`Heights`] places rows of different height and leaves room between them, which its owner fills.

mod heights;
mod paint;
mod row;
mod surface;

pub use heights::{Heights, Special};
pub use row::{Instead, Mark, MarkLook, Row, Sign};
pub use surface::{Blanks, Caret, CaretShape, Hit, Look, Numbers, Shot, Surface, Zone};
