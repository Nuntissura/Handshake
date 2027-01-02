//! Starts, watches and stops a helper program: a language server, a debug adapter, a formatter or a checker.
//!
//! # Public interface
//!
//! - [`Program`]: what to start. `Program::for_project(path, project)` or `Program::without_project(path)`, then set
//!   `args`, `env`, `folder`. The path must be absolute; nothing is searched on the PATH here. `program.unquoted(text)`
//!   is only for `cmd /d /s /c "<command line>"`, with a line from a task of a trusted folder or from the person; it
//!   always needs trust.
//! - [`FolderTrust`]: the port that says whether the person trusts a project folder. Without a yes, nothing that works
//!   for that project starts. [`NoFolderTrusted`] is the answer of a host that has not connected this port.
//! - [`Helper::start`]`(&program, &limits, &trust)` gives the running [`Helper`] and its [`Messages`]. Call it on a tokio
//!   runtime.
//!   - `helper.send(bytes)`: one message, without waiting. Messages arrive whole and in the order of the calls.
//!   - `messages.next().await`: the next message of the program; `None` when its output has ended.
//!   - `messages.next_marked().await`: the same with its [`Stream`]. With `Limits::live_stderr` the lines of stderr come
//!     here too, in the order of arrival.
//!   - `helper.stop(grace).await`: closes its input, waits for its own end, then ends it. Say goodbye in the protocol first.
//!   - `helper.kill()`: at once. Dropping the [`Helper`] does the same. `helper.end_stuck()`: at once, and counted as a
//!     crash, for a program that does not answer any more.
//!   - `helper.ended().await`, `helper.end()`: why it ended, its exit code and the last text it wrote to stderr.
//!   - `helper.running()`: the id, start time and path of everything that runs in its tree now, for a list that outlives a
//!     crash.
//! - [`RunningProcess`]: a process by id, start time and path, so that a used-again id is never taken for it.
//!   `process.still_runs()` tells later whether it is the same one, and `process.end()` ends only that one. `find(id)`,
//!   `of_this_account()` and `listening_on(port)` look for one that Handshake did not start; they give only processes of
//!   this Windows account. None of this asks the person: that is for the caller, before it connects to one or ends it.
//! - [`Supervisor`]: the same start, for a program that may be started again after a crash. It waits longer after each
//!   crash and refuses after too many. `supervisor.allow_again()` is for a person who asks to try again.
//! - [`run_to_end`]: starts a program, gives it its input and returns its output, within a time limit.
//! - [`Hidden`]: puts dots in place of the hidden answers of the person in a text that is shown or kept.
//! - [`Limits`], [`Framing`]: sizes, time limits, and whether a message is a `Content-Length` frame (language servers and
//!   debug adapters) or a line of text.
//!
//! # What always holds
//!
//! - Every process that the program starts ends with it, also when Handshake itself crashes (Windows job object). One
//!   exception: a program of the Microsoft Store is never started here, but a shell can start one, and Windows takes it out
//!   of the job. A stop finds it through its parents and ends it too. It goes on when Handshake crashes, or when a program
//!   of the Store between it and the shell had already ended.
//! - No console window, no crash dialog, no focus.
//! - A program that stops reading its input, or writes a broken frame, is ended and does not hang the caller.

mod framing;
mod hidden;
mod once;
mod processes;
mod program;
mod running;
mod supervisor;
mod tree;
mod trust;

pub use framing::Framing;
pub use hidden::Hidden;
pub use once::{run_to_end, Output, RunError, RunLimits};
pub use processes::RunningProcess;
pub use program::{Limits, Program, StartError};
pub use running::{End, EndReason, Helper, Messages, SendError, Stream};
pub use supervisor::{RestartPolicy, Supervisor};
pub use trust::{FolderTrust, NoFolderTrusted};
