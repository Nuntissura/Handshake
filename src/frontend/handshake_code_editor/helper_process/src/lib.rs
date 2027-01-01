//! Starts, watches and stops a helper program: a language server, a debug adapter, a formatter or a checker.
//!
//! # Public interface
//!
//! - [`Program`]: what to start. `Program::for_project(path, project)` or `Program::without_project(path)`, then set
//!   `args`, `env`, `folder`. The path must be absolute; nothing is searched on the PATH here.
//! - [`FolderTrust`]: the port that says whether the person trusts a project folder. Without a yes, nothing that works
//!   for that project starts. [`NoFolderTrusted`] is the answer of a host that has not connected this port.
//! - [`Helper::start`]`(&program, &limits, &trust)` gives the running [`Helper`] and its [`Messages`]. Call it on a tokio
//!   runtime.
//!   - `helper.send(bytes)`: one message, without waiting. Messages arrive whole and in the order of the calls.
//!   - `messages.next().await`: the next message of the program; `None` when its output has ended.
//!   - `helper.stop(grace).await`: closes its input, waits for its own end, then ends it. Say goodbye in the protocol first.
//!   - `helper.kill()`: at once. Dropping the [`Helper`] does the same.
//!   - `helper.ended().await`, `helper.end()`: why it ended, its exit code and the last text it wrote to stderr.
//! - [`Supervisor`]: the same start, for a program that may be started again after a crash. It waits longer after each
//!   crash and refuses after too many. `supervisor.allow_again()` is for a person who asks to try again.
//! - [`run_to_end`]: starts a program, gives it its input and returns its output, within a time limit.
//! - [`Limits`], [`Framing`]: sizes, time limits, and whether a message is a `Content-Length` frame (language servers and
//!   debug adapters) or a line of text.
//!
//! # What always holds
//!
//! - Every process that the program starts ends with it, also when Handshake itself crashes (Windows job object).
//! - No console window, no crash dialog, no focus.
//! - A program that stops reading its input, or writes a broken frame, is ended and does not hang the caller.

mod framing;
mod once;
mod program;
mod running;
mod supervisor;
mod tree;
mod trust;

pub use framing::Framing;
pub use once::{run_to_end, Output, RunError, RunLimits};
pub use program::{Limits, Program, StartError};
pub use running::{End, EndReason, Helper, Messages, SendError};
pub use supervisor::{RestartPolicy, Supervisor};
pub use trust::{FolderTrust, NoFolderTrusted};
