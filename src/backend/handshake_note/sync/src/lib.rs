//! How the changes of several people to one note come together. Both sides use it: the window and the backend.

pub mod document;
pub mod place;
pub mod wire;

pub use document::{Document, Fault, SharedText, Splice};
pub use place::Piece;
