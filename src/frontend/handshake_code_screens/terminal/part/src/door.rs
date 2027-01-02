use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock, mpsc};

use handshake_shell_part::PartWaker;
use handshake_terminal_panel::Settings;

/// Where new terminals start.
#[derive(Clone, Debug)]
pub(crate) struct Project {
    pub workspace: String,
    pub folder: PathBuf,
}

pub(crate) enum Order {
    Project(Option<Project>),
    Folders(Vec<PathBuf>),
    Settings(Box<Settings>),
    Run(String),
    RunFile(PathBuf),
    OpenAt(PathBuf),
    /// The sign-in ends: close every terminal and say when that is done.
    CloseAll(mpsc::Sender<()>),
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
    /// The workspace that is open and its first folder. New terminals start there; open ones stay where they are. None
    /// when no folder is open.
    pub fn set_project(&self, project: Option<(String, PathBuf)>) {
        self.order(Order::Project(project.map(|(workspace, folder)| Project { workspace, folder })));
    }

    /// Every folder that is open, also the first one. No shell is started from inside them.
    pub fn set_open_folders(&self, folders: Vec<PathBuf>) {
        self.order(Order::Folders(folders));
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

    /// The message comes when every terminal is closed.
    pub(crate) fn close_all(&self) -> mpsc::Receiver<()> {
        let (done, closed) = mpsc::channel();
        self.order(Order::CloseAll(done));
        closed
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
