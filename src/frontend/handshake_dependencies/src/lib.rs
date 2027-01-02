//! The programs of others that Handshake uses, in a folder of Handshake. Nothing else of the computer changes: no PATH, no
//! registry, no rights of an administrator. Without any of them the app still works, with less.
//!
//! - [`locate`]: the one way to ask where a program is, by its name. The order: the copy that the person chose, ours, the
//!   PATH; never one from a folder that is open as a project. [`Located::path`] is the PATH to start it with, and
//!   [`shell_path`] the one for a terminal or a command line.
//! - [`LIST`], [`item`]: the fixed list, `list.json`.
//! - [`states`]: what is there and what a person can do about the rest, without a path in it. [`check`] reads every byte.
//! - [`to_do`], [`install_all`]: fetches what is missing, damaged or of another version than the list names. A download
//!   that was cut off goes on where it stopped.
//! - [`roll_back`], [`remove`], [`choose_own`], [`on_this_computer`], [`remove_all`]: what a person can change.
//!
//! That a program is here is no permission to start it for a project: that is the question of trust, for who starts it.

mod choices;
mod download;
mod folder;
mod install;
mod list;
mod places;
mod state;
mod unpack;

pub use choices::{choose_own, forget_own};
pub use folder::Installed;
pub use install::{fetched, install, install_all, install_files, remove, remove_all, roll_back, InstallError, Order, Progress};
pub use list::{item, Archive, Download, Group, Item, Notice, Terms, NamedProgram, LIST};
pub use places::{data_folder, default_folder, locate, on_this_computer, shell_path, Located, Origin, Places, SCHEMAS, WORKSPACES};
pub use state::{check, states, to_do, ItemState, State};
