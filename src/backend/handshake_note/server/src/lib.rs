//! The notes at the backend. A change is safe as soon as it is in the journal; the database follows, and behind it the
//! rows for search, links, tags and properties. Nothing that is only shown on a screen ever comes here.
//!
//! A backend ends by ending: what the database does not have yet is in the journal, and goes into it at the next start.

mod action;
mod anchor;
mod arrange;
mod held;
mod house;
mod index;
mod journal;
mod links;
mod log;
mod note;
mod order;
mod routes;
mod store;

pub use held::Held;
pub use house::House;
pub use links::loom_routes;
pub use routes::{routes, Host};
pub use store::{Binds, Database, NoteNow, NoteState};

/// The tables. They belong to the system: no login has a right to them.
pub const SCHEMA: &str = include_str!("schema.surql");
