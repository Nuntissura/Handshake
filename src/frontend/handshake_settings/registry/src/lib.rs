//! The settings of Handshake as data.
//!
//! A part of Handshake makes a [`Setting`] for each choice it offers and adds them to the [`Registry`]. The settings
//! screen, the search field, the JSON editor and models all read that one list, under the same names. Keys that VS Code
//! has too are the same here, so that its `settings.json` can be taken over.
//!
//! Passwords and keys are no settings. They belong in the key store of the account.

mod kind;
mod place;
mod registry;
mod setting;

pub use kind::{Fault, Field, Kind, Step};
pub use place::Place;
pub use registry::{Item, Registry};
pub use setting::{Level, Setting};
