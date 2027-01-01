//! What serves each language, as data.
//!
//! - [`LANGUAGES`], [`language`]: for each language who completes, checks, formats and debugs. The ids are those of the
//!   language table of the `highlight` crate, which recognises files.
//! - [`HELPERS`], [`helper`]: each helper program: how it starts, which folder is its project, its licence and the one
//!   release that we offer to install.
//! - [`find`]: an installed helper, as an absolute path. It starts nothing. [`servers_for`]: the language servers that are
//!   installed for a language.

mod find;
mod helpers;
mod languages;

pub use find::{find, servers_for, Found, Installed, Origin, Places, INSTALLED_FILE};
pub use helpers::{helper, Archive, Helper, Launch, Release, RootMarker, HELPERS};
pub use languages::{language, Language, Route, LANGUAGES};
