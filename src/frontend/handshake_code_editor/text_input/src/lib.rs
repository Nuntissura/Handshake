//! What the keyboard means for an editor: composed text and keys, without a screen toolkit.

mod composition;

pub use composition::{Composition, Preedit};
pub use handshake_shortcuts::Key;
