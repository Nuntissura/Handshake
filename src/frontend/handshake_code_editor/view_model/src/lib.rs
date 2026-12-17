//! What the code editor shows, as data: find matches and wrapped visible rows.
//!
//! Searching, folding and wrapping belong to the published `handshake_find_replace`, `handshake_code_structure`
//! and `handshake_text_mechanics`. This crate keeps the editor state built from them. The host owns the locks,
//! the buffer revision, scrolling and painting.

pub mod find;
pub mod visual_rows;

#[cfg(test)]
mod tests;
