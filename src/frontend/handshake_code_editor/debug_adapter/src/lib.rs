//! Running and debugging programs, without a screen. A client of the Debug Adapter Protocol.
//!
//! # Public interface
//!
//! - [`Debugger`]: one for the editor. It holds the breakpoints, the watches and the sessions, and tells through
//!   `changes()` when to draw again. `saved()` is what to keep for the next run of Handshake.
//! - [`Session`]: one program. `read(|state| ..)` gives the [`SessionState`] to draw: threads, call stack, values,
//!   console. Its other functions are the buttons: `resume`, `step`, `pause`, `stop`, `restart`, `focus`, `open`.
//!   `jump_targets` and `jump` move the program to another line, `step_targets` and `step_into` choose the call to step
//!   into. `load_modules`, `show_disassembly` and `read_memory` are for the views with these names;
//!   [`Capabilities`] says what the debugger has of this.
//! - [`Breakpoints`]: all breakpoints of the person, with and without a running debugger.
//! - [`adapters_for`], [`find`], [`prepare`]: which debugger takes a launch configuration, where it is on this computer,
//!   and the configuration in its words. Together they fill a [`StartRequest`].
//! - [`DebugHost`]: the port for what a debugger asks of the editor. [`FolderTrust`] of the helper programs is the other:
//!   no session starts for a folder that the person does not trust.
//! - To stop at the first line of a program, put `"stopOnEntry": true` in its configuration; all debuggers here have it.
//! - [`AttachQuestion`]: what the person must allow before a debugger connects to a program that runs already.
//!   [`RunningProcess::of_this_account`] lists the programs to choose from.
//! - [`expression_at`]: what to evaluate under the mouse.
//!
//! # What always holds
//!
//! - Lines and columns start at 0, as in the editor.
//! - No function waits for the debugger, except the `async` ones.
//! - An answer about an earlier stop is never shown at a later one.
//! - A debugger connects only to a program of this Windows account on this computer, and only after the person allowed
//!   exactly that one. What cannot be told apart beforehand, such as a program on another computer, is refused.
//! - The debugger, and a program that it started, end with the session and with Handshake.

mod adapters;
mod attach;
mod breakpoints;
mod connection;
mod debugger;
mod events;
mod expression;
mod host;
mod inspect;
mod line_map;
mod protocol;
mod session;
mod state;
mod values;

pub use adapters::{adapters_for, find, prepare, Adapter, Found, ADAPTERS};
pub use attach::{AttachAnswer, AttachQuestion};
pub use breakpoints::{
    same_file, Bound, BreakpointId, Breakpoints, DataBreakpoint, ExceptionFilter, FunctionBreakpoint,
    InstructionBreakpoint, LineBreakpoint, Mark, Rule,
};
pub use connection::Endpoint;
pub use debugger::{Debugger, SavedDebug, Watch};
pub use expression::expression_at;
pub use handshake_code_editor_helper_process::{FolderTrust, Hidden, RunningProcess};
pub use handshake_dependencies::Places;
pub use host::{DebugHost, RunInTerminal, StartDebugging, TerminalAnswer};
pub use inspect::{Disassembly, Instruction, Memory};
pub use protocol::{Capabilities, Completion, ExceptionDetails, ExceptionFilterInfo, ExceptionInfo, Module, Source, Target};
pub use session::{Session, SessionId, StartRequest, Step};
pub use state::{Console, Entry, EntryKind, Focus, Frame, Phase, Process, Progress, SessionState, Stop, Thread};
pub use values::{Children, Node, NodeId, Values};

/// The id of a watch in the values of a session.
pub fn watch_node(id: u64) -> NodeId {
    format!("watch/{id}")
}

fn lock<T>(mutex: &std::sync::Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}
