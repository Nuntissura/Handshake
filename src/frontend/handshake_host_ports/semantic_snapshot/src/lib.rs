//! MT-215 semantic snapshot port: the AccessKit tree a host presented, as [`UiTreeSnapshot`], with the geometry of the
//! real window its bounds belong to.

mod presented;
mod tree;

pub use presented::*;
pub use tree::*;
