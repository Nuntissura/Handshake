//! Brings the requests of the source control screen to the backend, and tells the screen what changed on disk. All of it
//! runs beside the window.

mod calls;
mod watch;

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{mpsc, Arc, Mutex, PoisonError};
use std::time::{SystemTime, UNIX_EPOCH};

use handshake_backend_loom::LoomBackend;
use handshake_git::{Error, ErrorKind};
use handshake_shell_part::PartWaker;
use handshake_source_control::Request;
use handshake_source_control_screen::{Choices, Host, New, News, OutputLine};
use tokio::runtime::Handle;
use tokio::sync::Notify;
use tokio::task::AbortHandle;

use calls::Place;

/// The workspace that is open, with the sign-in of the person.
pub type Access = (Arc<LoomBackend>, String);

/// What the app gives. Asked anew every time, because people sign out and open other workspaces.
pub struct Given {
    /// `None` while nobody is signed in or no workspace is open.
    pub access: Box<dyn Fn() -> Option<Access>>,
    /// The folders that the person opened in the window for this same account and workspace. The backend reaches only
    /// these. `None` while the window still has the folders of another one.
    pub opened: Box<dyn Fn() -> Option<Vec<PathBuf>>>,
    /// Files with text in an editor that is not saved.
    pub unsaved: Box<dyn Fn() -> Vec<PathBuf>>,
    pub choices: Box<dyn Fn() -> Choices>,
}

/// What the window and the work beside it both use.
struct Shared {
    now: Mutex<Now>,
    /// Look at once, and not only when it is time.
    look: Notify,
    sender: mpsc::Sender<News>,
}

#[derive(Default)]
struct Now {
    place: Option<Place>,
    /// In the window.
    opened: Option<Vec<PathBuf>>,
    /// Somebody fetches by itself and wants to know that time goes by.
    wants_time: bool,
    /// The requests that the backend shows as running, by their name there.
    running: HashMap<String, u64>,
    output: Vec<OutputLine>,
    waker: Option<PartWaker>,
}

impl Shared {
    fn now<T>(&self, with: impl FnOnce(&mut Now) -> T) -> T {
        with(&mut self.now.lock().unwrap_or_else(PoisonError::into_inner))
    }

    fn tell(&self, news: News) {
        let _ = self.sender.send(news);
        if let Some(waker) = self.now(|now| now.waker.clone()) {
            waker.wake();
        }
    }
}

pub struct BackendHost {
    given: Given,
    runtime: Handle,
    shared: Arc<Shared>,
    news: mpsc::Receiver<News>,
    tasks: HashMap<u64, AbortHandle>,
    watch: Option<AbortHandle>,
    /// Makes the names of requests different from those of an earlier start of the app.
    start: u128,
}

impl BackendHost {
    pub fn new(given: Given, runtime: Handle) -> Self {
        let (sender, news) = mpsc::channel();
        let shared = Arc::new(Shared { now: Mutex::default(), look: Notify::new(), sender });
        let start = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |since| since.as_micros());
        Self { given, runtime, shared, news, tasks: HashMap::new(), watch: None, start }
    }

    /// Who is signed in and what is open now. When that is other than before, the work for the old one ends.
    fn place(&mut self) -> Option<Place> {
        let place = (self.given.access)().filter(|(backend, _)| backend.is_signed_in());
        let place = place.map(|(backend, workspace)| Place { backend, workspace });
        let opened = (self.given.opened)();
        let (other, folders) = self.shared.now(|now| {
            let other = now.place != place;
            let folders = now.opened != opened;
            now.opened = opened;
            if other {
                now.output.clear();
                now.running.clear();
            }
            now.place.clone_from(&place);
            (other, folders)
        });
        if other {
            self.tasks.drain().for_each(|(_, task)| task.abort());
        }
        if other || folders {
            self.shared.look.notify_one();
        }
        place
    }
}

impl Host for BackendHost {
    fn started(&mut self, waker: PartWaker) {
        self.shared.now(|now| now.waker = Some(waker));
        self.place();
        if self.watch.is_none() {
            self.watch = Some(self.runtime.spawn(watch::watch(self.shared.clone())).abort_handle());
        }
    }

    fn is_ready(&self) -> bool {
        self.shared.now(|now| now.place.is_some())
    }

    fn news(&mut self) -> Vec<News> {
        self.place();
        let wants_time = (self.given.choices)().fetch_every.is_some();
        self.shared.now(|now| now.wants_time = wants_time);
        let news: Vec<News> = self.news.try_iter().collect();
        for one in &news {
            if let News::Reply(ticket, _) = one {
                self.tasks.remove(ticket);
            }
        }
        news
    }

    fn send(&mut self, request: Request) {
        let ticket = request.ticket;
        let Some(place) = self.place() else {
            let error = Error { kind: ErrorKind::Failed, reason: "Sign in and open a workspace first.".to_owned() };
            return self.shared.tell(News::Reply(ticket, Err(error)));
        };
        let run = format!("{:x}-{ticket}", self.start);
        self.shared.now(|now| now.running.insert(run.clone(), ticket));
        let shared = self.shared.clone();
        let task = self.runtime.spawn(async move {
            let reply = place.ask(request, &run).await;
            shared.now(|now| now.running.remove(&run));
            shared.tell(News::Reply(ticket, reply));
        });
        self.tasks.insert(ticket, task.abort_handle());
        self.shared.look.notify_one();
    }

    fn stop(&mut self, ticket: u64) {
        // The backend ends its Git when nobody waits for the answer any more.
        if let Some(task) = self.tasks.remove(&ticket) {
            task.abort();
            self.shared.now(|now| now.running.retain(|_, one| *one != ticket));
            let error = Error { kind: ErrorKind::Stopped, reason: "Stopped.".to_owned() };
            self.shared.tell(News::Reply(ticket, Err(error)));
        }
    }

    fn make(&mut self, new: New) {
        let Some(place) = self.place() else {
            return self.shared.tell(News::Made(Err("Sign in and open a workspace first.".to_owned())));
        };
        let shared = self.shared.clone();
        self.runtime.spawn(async move {
            let made = place.make(new).await;
            shared.look.notify_one();
            shared.tell(News::Made(made));
        });
    }

    fn trust(&mut self, folder: PathBuf) {
        let Some(place) = self.place() else { return };
        let shared = self.shared.clone();
        self.runtime.spawn(async move {
            match place.trust(&folder).await {
                Ok(()) => shared.look.notify_one(),
                Err(why) => shared.tell(News::Trouble(why)),
            }
        });
    }

    fn read_output(&mut self) {
        let output = self.shared.now(|now| now.output.clone());
        self.shared.tell(News::Output(output));
    }

    fn unsaved(&self) -> Vec<PathBuf> {
        (self.given.unsaved)()
    }

    fn choices(&self) -> Choices {
        (self.given.choices)()
    }
}

impl Drop for BackendHost {
    fn drop(&mut self) {
        self.tasks.values().chain(&self.watch).for_each(AbortHandle::abort);
    }
}
