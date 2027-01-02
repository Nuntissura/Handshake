//! Running and debugging the programs of one project folder, without a screen.
//!
//! # Public interface
//!
//! - [`Programs`]: one for each open folder. `start(..)` runs or debugs something: a launch configuration, a task or a
//!   file. It asks what has to be asked, runs the tasks that come before, and starts the debugger.
//! - [`Programs::asks`]: the questions that wait for the person, and [`Programs::answer`]. Without a yes nothing happens.
//! - [`Programs::debugger`] and [`Programs::tasks`]: what runs, to draw and to steer.
//! - [`Programs::left`]: programs that outlived a crash of Handshake.
//!
//! # What always holds
//!
//! - Nothing of the project starts before the person trusts its folder, and only a person can say so.
//! - Breakpoints, watches and what was typed in the console are kept for the next run of Handshake.
//! - When a file with breakpoints changes, in the editor or on disk, they go along with its text.
//! - What is not saved is saved before something starts.
//! - Dropping [`Programs`] ends everything that it started.

mod asks;
mod follow;
mod launch;
mod programs;

pub use asks::{Answer, Ask, Waiting};
pub use follow::open_text;
pub use handshake_app_state_language_host::TrustedFolders;
pub use handshake_code_documents::{Actor, OpenFiles};
pub use handshake_code_editor_debug_adapter as debug;
pub use handshake_code_editor_run_tasks as tasks;
pub use handshake_left_running::LeftRunning;
pub use programs::{Offer, Programs, Setup, What};
