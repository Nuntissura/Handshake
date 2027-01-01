//! The connection of a terminal to the backend, where the shell runs.
//!
//! [`OwnTerminal`] is a shell of the signed-in person. [`ModelTerminal`] is the terminal of a model, which the person
//! watches and may take over. Both read the output into a [`Screen`] in the background. What is typed and shown is
//! private: nothing here logs it or puts it in an error. Recording is the task of the backend.

mod link;
mod model;
mod own;
mod reader;

use std::sync::{Arc, Mutex, MutexGuard};

use handshake_terminal_screen::Screen;

pub use link::Backend;
pub use model::{model_terminals, ModelTerminal, ModelTerminalInfo};
pub use own::{Opening, OwnTerminal};

/// Called when something to show has changed. It may not wait, and does not bring a window forward.
pub type Changed = Arc<dyn Fn() + Send + Sync>;

/// A close that is under way. The app waits for it before it ends, so that no shell stays behind.
pub type Closing = tokio::task::JoinHandle<()>;

#[derive(Debug)]
pub struct State {
    pub screen: Screen,
    /// The shell runs on the backend. Typing before that is kept for it.
    pub started: bool,
    /// Set once the shell has ended.
    pub exit_code: Option<i64>,
    /// Another program than the shell is running.
    pub busy: bool,
    /// Why the terminal does not work, in words for the person.
    pub problem: Option<String>,
    /// Part of the output came faster than it could be kept, and is not shown.
    pub skipped: bool,
}

#[derive(Clone)]
struct Shared(Arc<Mutex<State>>);

impl Shared {
    fn new(screen: Screen, started: bool) -> Self {
        let state = State { screen, started, exit_code: None, busy: false, problem: None, skipped: false };
        Self(Arc::new(Mutex::new(state)))
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.0.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}
