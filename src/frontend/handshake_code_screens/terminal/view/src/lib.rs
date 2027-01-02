//! Draws a terminal: its cells in, a Kumihimo display list out, in logical pixels from its own top left corner.
//!
//! Lines, boxes and blocks are drawn as shapes, so that they join from cell to cell in every font.

mod boxes;
mod glyphs;
mod grid;
mod paint;

pub use glyphs::Glyphs;
pub use grid::{CellSize, Grid, Spot};
pub use paint::{Scene, draw};
