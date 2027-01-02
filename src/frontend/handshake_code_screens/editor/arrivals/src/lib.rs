//! Files that come from outside the window.
//!
//! - [`Arrivals`]: what the command line and later starts of Handshake asked to open, until the window takes it.
//! - [`hand_over`]: a start with files gives them to the window that is open already.
//! - [`page`]: the page of the settings with the button that tells Windows about Handshake. Nothing else writes to the
//!   registry.
//!
//! A link is `handshake://file/C:/folder/name.rs:12:5`, with the line and the column from 1 when they matter.

mod asked;
mod page;
#[cfg(windows)]
mod pipe;
#[cfg(windows)]
mod registry;

use std::path::PathBuf;
use std::sync::{Arc, Mutex};

pub use asked::Arrival;
pub use page::page;

/// What is to be opened. A clone is the same list.
#[derive(Clone, Default)]
pub struct Arrivals(Arc<Mutex<Vec<Arrival>>>);

impl Arrivals {
    /// Of the command line, and from now on of every later start. `wake`, from any thread: there is something to take.
    /// When another window of the same program listens already, that one gets what comes later.
    pub fn listen(arguments: &[String], wake: impl Fn() + Send + 'static) -> Self {
        let this = Self(Arc::new(Mutex::new(asked::of_arguments(arguments))));
        #[cfg(windows)]
        {
            let all = Arc::clone(&this.0);
            pipe::listen(move |mut arrived| {
                all.lock().unwrap_or_else(|error| error.into_inner()).append(&mut arrived);
                wake();
            });
        }
        #[cfg(not(windows))]
        drop(wake);
        this
    }

    /// Once: the path, the line and the column from 1.
    pub fn take(&self) -> Vec<(PathBuf, Option<u32>, Option<u32>)> {
        let all = std::mem::take(&mut *self.0.lock().unwrap_or_else(|error| error.into_inner()));
        all.into_iter().map(|one| (one.path, one.line, one.column)).collect()
    }
}

/// Gives the files of this command line to the window that is open, and brings that to the front. False: there are none,
/// or no window is open, so this start opens one.
pub fn hand_over(arguments: &[String]) -> bool {
    let asked = asked::of_arguments(arguments);
    if asked.is_empty() {
        return false;
    }
    #[cfg(windows)]
    return pipe::send(&asked);
    #[cfg(not(windows))]
    false
}
