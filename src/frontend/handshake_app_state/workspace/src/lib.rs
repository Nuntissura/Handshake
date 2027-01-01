//! The workspaces of the signed-in person, without a screen toolkit and without a network library.
//!
//! * [`list`]: the workspaces the backend knows, the chosen one, and the folder of each on this computer.
//! * [`opening`]: the steps until the backend confirms that a workspace is open. Only then may the shell use it.
//! * [`choice`]: what the window says while none is open.

pub mod choice;
pub mod list;
pub mod opening;

pub use list::{FetchState, ProjectItem, WorkspaceList, WorkspaceRoot, WorkspaceRootError};
pub use opening::{Answer, Ask, Binding, Choice, Conditions, Effect, Opening, Seen, Unseen};
