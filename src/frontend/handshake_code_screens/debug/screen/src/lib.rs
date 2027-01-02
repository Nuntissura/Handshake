//! Running and debugging on the screen, as one part of the product window with three areas: what is started and what the
//! program holds, the source with its breakpoints, and the console with the problems and the output of tasks.
//!
//! # Public interface
//!
//! [`part`] makes it. What it does is in `handshake_code_programs`; here is only what is shown and pressed.
//!
//! Keys, as in VS Code: F5 starts or goes on, Ctrl+F5 runs without the debugger, Shift+F5 stops, Ctrl+Shift+F5 starts
//! again, F9 sets a breakpoint, F10 and F11 step, Shift+F11 steps out, Ctrl+Shift+B builds. Ctrl+Page Down and Ctrl+Page
//! Up go to the next and the previous area.

mod area;
mod results;
mod source;
mod state;
mod steer;
mod values;

pub use area::part;
pub use handshake_code_programs::TrustedFolders;
pub use state::Home;
