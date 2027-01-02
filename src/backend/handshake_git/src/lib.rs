//! Git actions for source control.
//!
//! - [`Read`] asks something and changes nothing.
//! - [`Change`] changes the repository in a way that loses no work. Git or this crate refuses it otherwise.
//! - [`Network`] talks to a remote. There is no force push.
//! - [`Risk`] can lose work. [`Repository::prepare`] says what would be lost; [`Repository::perform`] does it only
//!   with the [`Confirmed`] of a person who saw exactly that.
//!
//! A repository can name programs that Git then starts, even while it only looks. In a folder that the person does not
//! trust, all of them are switched off and only reading works; see [`Control::trusted`].
//!
//! Sign-in details stay with Git's credential helper. This crate never asks for them, and removes them from every
//! address and message that it returns or logs.

pub mod lines;
mod types;

#[cfg(feature = "program")]
mod blame;
#[cfg(feature = "program")]
mod conflicts;
#[cfg(feature = "program")]
mod file_changes;
#[cfg(feature = "program")]
mod find;
#[cfg(feature = "program")]
mod history;
#[cfg(feature = "program")]
mod names;
#[cfg(feature = "program")]
mod network;
#[cfg(feature = "program")]
mod refs;
#[cfg(feature = "program")]
mod repository;
#[cfg(feature = "program")]
mod risk;
#[cfg(feature = "program")]
mod run;
#[cfg(feature = "program")]
mod worktrees;

pub use types::*;

#[cfg(feature = "program")]
pub use {
    find::find_repositories,
    network::clone_repository,
    repository::{start_repository, Repository},
    risk::Confirmed,
    run::{without_sign_in, Control, LogLine},
};
