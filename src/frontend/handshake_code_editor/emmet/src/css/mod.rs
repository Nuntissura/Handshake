//! Abbreviations for style sheets: `m10-auto`, `bd1-s#f.5`, `p0+m0!`.

mod read;
mod resolve;
mod write;

pub(crate) use read::read;
pub use resolve::Place;
pub(crate) use resolve::{Resolver, Snippets};
pub(crate) use write::{signs, write};
