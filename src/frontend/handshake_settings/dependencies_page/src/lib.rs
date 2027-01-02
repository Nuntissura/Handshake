//! The page Settings > Notes > Dependencies, without drawing code.
//!
//! [`Dependencies`] does the work, away from the window. [`Dependencies::page`] is what stands on the page now: groups
//! with a row for each program, and the buttons. Everything on it has an id that stays the same, a name and a [`Role`],
//! for accessibility and for models. The search of the settings finds a program under the same [`Row::item`].
//!
//! A model may read the page and have programs checked. [`Dependencies::press`] refuses it everything else.

mod page;
mod text;
mod work;

use std::path::PathBuf;
use std::sync::Arc;

use serde::Serialize;

pub use page::{Bar, Button, Group, Page, Role, Row, Tone};
pub use work::Dependencies;

/// Asks the app to call [`Dependencies::update`] soon. It is called on any thread.
pub type Wake = Arc<dyn Fn() + Send + Sync>;

/// What a button does.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Action {
    /// Look at all programs again.
    Look,
    /// Compare every byte of ours with what was installed.
    Check(String),
    /// Fetch everything that is missing and should be there.
    FetchMissing,
    /// Install, repair, update or go on with it, with what it needs itself.
    Fetch(String),
    /// Stop the download. What came so far is kept.
    Stop,
    /// Use the version before this one.
    GoBack(String),
    /// Let the person choose a program file; then press [`Action::UseOwn`] with it.
    ChooseFile(String),
    /// Use this copy, which is not ours.
    UseOwn(String, PathBuf),
    ForgetOwn(String),
    Remove(String),
}
