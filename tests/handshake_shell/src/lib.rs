//! The shell crate for the checks: the product's own source files, all but one. `authority` is the checks' own, so that
//! the product has no authority but the kernel issuer's, and what runs here is the real `run_program`.

pub mod authority;
#[path = "../../../src/frontend/handshake_shell/shell/src/argus.rs"]
mod argus;
#[path = "../../../src/frontend/handshake_shell/shell/src/gpu_diagnostics.rs"]
mod gpu_diagnostics;
#[path = "../../../src/frontend/handshake_shell/shell/src/heartbeat.rs"]
pub mod heartbeat;
#[path = "../../../src/frontend/handshake_shell/shell/src/outcome.rs"]
pub mod outcome;
#[path = "../../../src/frontend/handshake_shell/shell/src/palmistry.rs"]
pub mod palmistry;
#[path = "../../../src/frontend/handshake_shell/shell/src/program.rs"]
pub mod program;
#[path = "../../../src/frontend/handshake_shell/shell/src/quota.rs"]
mod quota;
#[path = "../../../src/frontend/handshake_shell/shell/src/shutdown.rs"]
pub mod shutdown;
#[path = "../../../src/frontend/handshake_shell/shell/src/unavailable.rs"]
pub mod unavailable;
#[path = "../../../src/frontend/handshake_shell/shell/src/watches.rs"]
mod watches;
#[path = "../../../src/frontend/handshake_shell/shell/src/windows.rs"]
pub mod windows;

pub use argus::{Argus, ArgusContent};
pub use authority::IssuedAuthority;
pub use heartbeat::{OpenRefused, ShellHeartbeat};
pub use outcome::{conclude, may_acknowledge, shutdown_settled, ExitKind};
pub use palmistry::{watcher_ack, OwnedWatcher, PalmistryWatcher};
pub use program::{run_program, ContentInstaller, EndAfter, ProgramConfig, ProgramOutcome, ProgramReport};
pub use shutdown::{NoWatcher, ShutdownWatcher, WatcherAck};
pub use unavailable::{unavailable_after, Cause, UnavailableState, When, HEADLINE};
pub use watches::{WatchRefused, MAX_WATCHED_WINDOWS};
pub use windows::{Action, DetachedSpec, KindCounts, WindowKind};
