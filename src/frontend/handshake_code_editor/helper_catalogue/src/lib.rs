//! What serves each language, as data.
//!
//! - [`LANGUAGES`], [`language`]: for each language who completes, checks, formats and debugs. The ids are those of the
//!   language table of the `highlight` crate, which recognises files.
//! - [`HELPERS`], [`helper`]: each language server: how it starts and which folder is its project. Its version, licence and
//!   download stand in the fixed list of `handshake_dependencies`.
//! - [`find`]: a server on this computer, as `handshake_dependencies` finds it. It starts nothing. [`servers_for`]: those for
//!   a language.

mod find;
mod helpers;
mod languages;

pub use find::{find, servers_for, Found};
pub use helpers::{helper, Helper, Launch, RootMarker, HELPERS};
pub use languages::{language, Language, Route, LANGUAGES};
