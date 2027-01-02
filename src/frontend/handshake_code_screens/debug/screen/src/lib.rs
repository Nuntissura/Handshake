//! Running and debugging on the screen, as one part of the product window with three areas: what is started and what the
//! program holds, the source with its breakpoints, and the console with the problems and the output of tasks.
//!
//! # Public interface
//!
//! [`part`] makes it. What it does is in `handshake_code_programs`; here is only what is shown and pressed.
//!
//! Its keys are commands of `handshake_shortcuts`: F5, F9, F10, F11 and the others of VS Code at the start.

mod area;
mod results;
mod source;
mod state;
mod steer;
mod values;

pub use area::part;
pub use handshake_code_programs::OpenFiles;
pub use handshake_code_trust::AccountTrust;
