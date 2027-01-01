//! What a person's keys, mouse and pasted text send to the program in a terminal.

mod keys;
mod mouse;
mod paste;

pub use keys::{key, Key, Mods};
pub use mouse::{mouse, wheel, Button, Mouse, MouseEvent, Wheel};
pub use paste::{asks_first, paste, PasteWarning};
