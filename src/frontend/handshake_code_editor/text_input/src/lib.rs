//! What the keyboard means for an editor: composed text, key names and shortcuts, without a screen toolkit.

mod composition;
mod key;
pub mod keymap;
pub mod keymap_settings;

pub use composition::{Composition, Preedit};
pub use key::Key;
