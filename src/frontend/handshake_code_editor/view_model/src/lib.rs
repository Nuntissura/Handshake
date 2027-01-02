//! What the code editor shows, as data: find matches, wrapped rows, diffs and the minimap.
//!
//! Searching, folding and wrapping belong to the published `handshake_find_replace`, `handshake_code_structure`
//! and `handshake_text_mechanics`. This crate keeps the editor state built from them. The host owns the locks,
//! the buffer revision, scrolling and painting.

pub mod caret_view;
pub mod diff;
pub mod find;
pub mod folding;
pub mod late;
pub mod merge;
pub mod minimap;
pub mod outline;
pub mod row_moves;
pub mod two_versions;
pub mod visual_rows;
