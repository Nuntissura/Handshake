//! Messages for the person and the output of programs, without a screen.
//!
//! [`Messages`] keeps what was said: what is in view now, and the rest to read again. [`Output`] keeps the lines of each
//! program. Both live as long as the app. Whoever writes to them leaves out passwords and keys.

mod messages;
mod output;

pub use messages::{Button, Id, Message, Messages, Quiet, Weight};
pub use output::{Channel, Output};
