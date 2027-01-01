//! What a terminal shows: the bytes a shell writes, turned into numbered lines of cells.
//!
//! The emulation is that of Alacritty. This crate adds what an editor needs around it: line numbers that stay valid
//! while the scrollback is trimmed, the place in the scrollback a person reads, the marks of commands, find, and
//! answers to what programs ask the terminal. It does no input or output and draws nothing.

mod commands;
mod find;
mod row;
mod scan;
mod screen;

pub use commands::{Command, Progress};
pub use find::{step, Hit, Search, MOST_HITS};
pub use row::{Cell, Place, Row, Style, Underline, WholeLine, Width};
pub use screen::{Changes, Cursor, Modes, Notice, Options, Pick, Screen, Selected};
