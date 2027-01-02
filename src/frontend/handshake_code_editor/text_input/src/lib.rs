//! What the keyboard means for an editor: composed text and shortcuts, without a screen toolkit.

mod composition;
pub mod keymap;
pub mod keymap_settings;

pub use composition::{Composition, Preedit};
pub use handshake_shortcuts::Key;
