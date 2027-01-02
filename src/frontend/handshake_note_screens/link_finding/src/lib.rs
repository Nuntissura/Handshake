//! What fits after `[[` and `#` in a note, for every screen in which a note is written.
//!
//! [`wanted`] reads from the line what is being typed, [`Finder::find`] looks in the notes of the workspace for what
//! fits, and [`Offers::text`] is what a choice writes. Nothing here knows a screen.

mod find;
mod fits;
mod wanted;

pub use find::{why, Answer, Finder, Offer, Offers, Question};
pub use wanted::{wanted, Wanted, What};
