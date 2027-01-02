//! The window layout of a workspace, without a screen toolkit: when it is loaded and when it is stored.

mod reset;
mod saving;

pub use reset::Reset;
pub use saving::{Answer, Inputs, LayoutSaving, Request, SaveError, Stored, Update, Wake, WakeReason, SAVE_DELAY};
