//! Which command a key belongs to, for the whole app, without a screen toolkit.
//!
//! [`Shortcuts`] holds the start keys (those of VS Code on Windows, and those of Obsidian in a note) and over them the
//! person's own keys, written as VS Code's `keybindings.json`. [`Keyboard`] takes the pressed keys of one window and says
//! which command to run. A menu takes its key text from [`Shortcuts::label`], which only gives a key that works there.

mod chord;
mod commands;
mod context;
mod double_use;
mod file;
mod key;
mod keyboard;
mod recording;
mod rule;
mod shortcuts;
mod start_keys;
mod when;

pub use chord::{Chord, Keys};
pub use commands::{Command, COMMANDS};
pub use context::{Context, Value, NAMES};
pub use file::Problem;
pub use key::Key;
pub use keyboard::{Keyboard, Outcome, Press};
pub use recording::{Recorded, Recording};
pub use rule::{Row, Source};
pub use shortcuts::{Old, Refused, Shortcuts};
pub use when::When;
