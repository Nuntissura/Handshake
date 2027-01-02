//! The settings of a workspace, without a screen toolkit and without a connection.
//!
//! [`model`] says what the settings are, [`preferences`] how the editor preferences are named and written, and
//! [`Settings`] reads and stores both: it holds what the person changed until the backend has it.

pub mod edit;
pub mod model;
pub mod preferences;
mod problem;
mod saving;
pub mod shortcut;
mod window;

pub use edit::{Edit, Edited, TakeOver};
pub use problem::{Operation, Problem};
pub use saving::{Answer, NotStored, Notice, Request, SaveError, Settings, Update, Waiting, Wake, WakeReason, SAVE_DELAY};
pub use window::Window;
