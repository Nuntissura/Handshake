use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock};

use handshake_shell_part::PartWaker;
use handshake_terminal_panel::Settings;
use handshake_terminal_panel::session::Backend;

/// Where new terminals start.
#[derive(Clone, Debug)]
pub(crate) struct Project {
    pub workspace: String,
    pub folder: PathBuf,
}

pub(crate) enum Order {
    SignIn(Backend),
    SignOut,
    Project(Project),
    Settings(Box<Settings>),
    Run(String),
    RunFile(PathBuf),
    OpenAt(PathBuf),
}

#[derive(Default)]
struct Inbox {
    orders: Mutex<Vec<Order>>,
    waker: OnceLock<PartWaker>,
}

/// The way for the rest of the app to the terminals, from any thread. Clones lead to the same ones.
#[derive(Clone, Default)]
pub struct Door(Arc<Inbox>);

impl Door {
    /// Somebody signed in. Terminals of an earlier sign-in end.
    pub fn sign_in(&self, backend: Backend) {
        self.order(Order::SignIn(backend));
    }

    /// Ends every terminal.
    pub fn sign_out(&self) {
        self.order(Order::SignOut);
    }

    /// The project that is open. New terminals start in its folder; open ones stay where they are.
    pub fn open_project(&self, workspace: impl Into<String>, folder: PathBuf) {
        self.order(Order::Project(Project { workspace: workspace.into(), folder }));
    }

    pub fn set_settings(&self, settings: Settings) {
        self.order(Order::Settings(Box::new(settings)));
    }

    /// Runs text that the person selected, such as in the code editor. Only for what the person asked for, never for a
    /// model. Show the part too, with [`crate::ID`].
    pub fn run(&self, text: String) {
        self.order(Order::Run(text));
    }

    /// Runs the file the person has open. Only for what the person asked for.
    pub fn run_file(&self, file: PathBuf) {
        self.order(Order::RunFile(file));
    }

    /// Opens another terminal in this folder.
    pub fn open_at(&self, folder: PathBuf) {
        self.order(Order::OpenAt(folder));
    }

    fn order(&self, order: Order) {
        self.lock().push(order);
        self.wake();
    }

    pub(crate) fn started(&self, waker: PartWaker) {
        // A part is started once.
        let _ = self.0.waker.set(waker);
    }

    pub(crate) fn wake(&self) {
        if let Some(waker) = self.0.waker.get() {
            waker.wake();
        }
    }

    pub(crate) fn take(&self) -> Vec<Order> {
        std::mem::take(&mut *self.lock())
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Vec<Order>> {
        self.0.orders.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}
