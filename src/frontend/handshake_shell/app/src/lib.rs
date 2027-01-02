//! The state behind the product window: the workspaces, and the settings and the layout of the open one.
//!
//! [`App`] runs the state crates on a thread of its own. The window tells it what happened with [`App::act`] and shows
//! [`App::seen`]; neither waits. The thread sleeps until an act, an answer of the backend, or the time that one of the
//! state crates asked for, and wakes the window only when something that it shows changed.

mod layout;
mod seen;
mod work;
mod workspaces;

use std::sync::{mpsc, Arc, Mutex};

use handshake_app_state_session::AuthenticatedContext;

pub use handshake_app_state_motion::MotionPreference;
pub use handshake_app_state_settings::model::WorkspaceSettingsState;
pub use handshake_app_state_settings::Edit;
pub use layout::Arrangement;
pub use seen::{Seen, Waiting, Workspace};

/// Something that happened.
pub enum Act {
    /// Who is signed in from now on. Nothing of the one before stays.
    Account(Option<Arc<AuthenticatedContext>>),
    /// The backend went away, or answers again.
    Backend { down: bool },
    OpenWorkspace(String),
    /// Reads the list of workspaces again.
    ReadWorkspaces,
    /// Asks anew for the workspace that did not open.
    TryAgain,
    ChangeSetting(Edit),
    /// Which parts stand in the window now.
    Arranged(Arrangement),
}

/// Asks the window for a frame, from any thread.
type Waker = Box<dyn Fn() + Send>;

/// Its thread ends with it.
pub struct App {
    to_work: mpsc::Sender<work::Message>,
    seen: Arc<Mutex<Arc<Seen>>>,
}

impl App {
    /// `backend` is the address of the person's backend.
    ///
    /// # Errors
    ///
    /// When Windows gives no thread.
    pub fn start(backend: String) -> std::io::Result<Self> {
        let (to_work, messages) = mpsc::channel();
        let seen = Arc::new(Mutex::new(Arc::new(Seen::default())));
        let runtime = tokio::runtime::Builder::new_multi_thread().worker_threads(1).enable_all().build()?;
        let work = work::Work::new(backend, runtime, to_work.clone(), Arc::clone(&seen));
        std::thread::Builder::new().name("handshake-app-state".to_owned()).spawn(move || work.run(&messages))?;
        Ok(Self { to_work, seen })
    }

    /// `wake` is called, from any thread, when [`App::seen`] changed.
    pub fn wake_with(&self, wake: impl Fn() + Send + 'static) {
        let _ = self.to_work.send(work::Message::Waker(Box::new(wake)));
    }

    pub fn act(&self, act: Act) {
        let _ = self.to_work.send(work::Message::Act(act));
    }

    /// What there is to show now.
    pub fn seen(&self) -> Arc<Seen> {
        Arc::clone(&self.seen.lock().unwrap_or_else(|error| error.into_inner()))
    }

    /// Stores the settings and the layout that wait, before the session or the program ends. The message comes when
    /// that is done; do not wait for it on the window's thread.
    pub fn store_now(&self) -> mpsc::Receiver<()> {
        let (done, stored) = mpsc::channel();
        let _ = self.to_work.send(work::Message::Store(done));
        stored
    }
}

impl Drop for App {
    fn drop(&mut self) {
        let _ = self.to_work.send(work::Message::End);
    }
}
