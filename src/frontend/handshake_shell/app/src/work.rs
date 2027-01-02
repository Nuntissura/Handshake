//! The thread of the state: takes acts and answers, runs one round of the state crates, and sleeps.

use std::future::Future;
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};

use handshake_app_state_background::all_ended;
use handshake_app_state_layout::{Inputs, LayoutSaving, Stored};
use handshake_app_state_motion::MotionPreference;
use handshake_app_state_session::AuthenticatedContext;
use handshake_app_state_settings::{NotStored, Settings};
use handshake_app_state_workspace::ProjectItem;
use handshake_backend_layout::LayoutBackend;
use handshake_backend_settings::SettingsBackend;
use tokio::runtime::Runtime;
use tokio::task::JoinHandle;

use crate::layout::{Arrangement, Document, SCHEMA};
use crate::seen::{Seen, Workspace};
use crate::workspaces::Workspaces;
use crate::{Act, Waker};

/// How long the last settings and the layout may take before another workspace opens or the session ends.
const STORE_LIMIT: Duration = Duration::from_secs(5);

pub(crate) enum Message {
    Act(Act),
    Waker(Waker),
    Store(mpsc::Sender<()>),
    End,
    Workspaces { asked: u64, list: Result<Vec<ProjectItem>, String> },
    Opening(handshake_app_state_workspace::Answer),
    Settings { account: u64, answer: handshake_app_state_settings::Answer },
    SettingsNotStored { account: u64, not_stored: NotStored },
    Layout { account: u64, answer: handshake_app_state_layout::Answer },
}

/// What came in since the last round.
#[derive(Default)]
struct Came {
    opening: Vec<handshake_app_state_workspace::Answer>,
    settings: Vec<handshake_app_state_settings::Answer>,
    layout: Vec<handshake_app_state_layout::Answer>,
    /// Somebody changed the window.
    used: bool,
    end: bool,
}

pub(crate) struct Work {
    pub(crate) backend: String,
    runtime: Runtime,
    to_self: mpsc::Sender<Message>,
    seen: Arc<Mutex<Arc<Seen>>>,
    wake: Option<Waker>,

    pub(crate) account: Option<Arc<AuthenticatedContext>>,
    /// Counts the accounts: an answer for an earlier one is dropped.
    account_number: u64,
    pub(crate) backend_down: bool,
    pub(crate) workspaces: Workspaces,
    settings: Settings,
    settings_backend: SettingsBackend,
    settings_tasks: Vec<JoinHandle<()>>,
    layout: LayoutSaving,
    layout_backend: LayoutBackend,
    layout_tasks: Vec<JoinHandle<()>>,
    document: Document,
    /// What stands in the window.
    arranged: Option<Arrangement>,
    arrange: Option<(u64, Arrangement)>,
    /// Counts the layouts given to the window, over all accounts.
    arranges: u64,
}

impl Work {
    pub(crate) fn new(
        backend: String,
        runtime: Runtime,
        to_self: mpsc::Sender<Message>,
        seen: Arc<Mutex<Arc<Seen>>>,
    ) -> Self {
        Self {
            runtime,
            to_self,
            seen,
            wake: None,
            account: None,
            account_number: 0,
            backend_down: false,
            workspaces: Workspaces::default(),
            settings: Settings::default(),
            settings_backend: SettingsBackend::new(&backend, None),
            settings_tasks: Vec::new(),
            layout: LayoutSaving::default(),
            layout_backend: LayoutBackend::new(&backend, SCHEMA, None),
            layout_tasks: Vec::new(),
            document: Document::new(""),
            arranged: None,
            arrange: None,
            arranges: 0,
            backend,
        }
    }

    pub(crate) fn run(mut self, messages: &mpsc::Receiver<Message>) {
        let mut came = Came::default();
        while !came.end {
            let after = self.round(std::mem::take(&mut came));
            self.show();
            let first = match after {
                Some(after) => messages.recv_timeout(after),
                None => messages.recv().map_err(|_| mpsc::RecvTimeoutError::Disconnected),
            };
            match first {
                Ok(message) => self.take(message, &mut came),
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            }
            while let Ok(message) = messages.try_recv() {
                self.take(message, &mut came);
            }
        }
        self.runtime.shutdown_background();
    }

    /// Sends a request; its answer comes back as a message.
    pub(crate) fn ask(&self, request: impl Future<Output = Message> + Send + 'static) -> JoinHandle<()> {
        let to_self = self.to_self.clone();
        self.runtime.spawn(async move {
            let _ = to_self.send(request.await);
        })
    }

    fn take(&mut self, message: Message, came: &mut Came) {
        match message {
            Message::Act(act) => self.act(act, came),
            Message::Waker(wake) => {
                wake();
                self.wake = Some(wake);
            }
            Message::Store(done) => {
                self.store_waiting();
                let _ = done.send(());
            }
            Message::End => came.end = true,
            Message::Workspaces { asked, list } => self.take_workspaces(asked, list),
            Message::Opening(answer) => came.opening.push(answer),
            Message::Settings { account, answer } if account == self.account_number => came.settings.push(answer),
            Message::SettingsNotStored { account, not_stored } if account == self.account_number => {
                self.settings.not_stored(Instant::now(), not_stored);
            }
            Message::Layout { account, answer } if account == self.account_number => came.layout.push(answer),
            Message::Settings { .. } | Message::SettingsNotStored { .. } | Message::Layout { .. } => {}
        }
    }

    fn act(&mut self, act: Act, came: &mut Came) {
        match act {
            Act::Account(account) => {
                // What came in for the one before is not for this one.
                *came = Came { end: came.end, ..Came::default() };
                self.change_account(account);
            }
            Act::Backend { down } => {
                if down && !self.backend_down {
                    self.workspaces.opening.backend_lost();
                }
                let back = self.backend_down && !down;
                self.backend_down = down;
                if back {
                    self.retry_waiting();
                }
            }
            Act::OpenWorkspace(workspace) => self.open_workspace(&workspace),
            Act::ReadWorkspaces => self.read_workspaces(),
            Act::TryAgain => self.try_again(),
            Act::ChangeSetting(edit) => {
                self.settings.edit(Instant::now(), edit);
            }
            Act::Arranged(now) => {
                came.used = true;
                self.document.arranged(&now);
                self.arranged = Some(now);
            }
        }
    }

    fn change_account(&mut self, account: Option<Arc<AuthenticatedContext>>) {
        self.account_number += 1;
        self.workspaces = Workspaces::following(&self.workspaces);
        self.settings = Settings::default();
        self.settings_backend = SettingsBackend::new(&self.backend, account.clone());
        self.layout = LayoutSaving::default();
        self.layout_backend = LayoutBackend::new(&self.backend, SCHEMA, account.clone());
        self.document = Document::new("");
        self.arrange = None;
        self.account = account;
        if self.account.is_some() {
            self.read_workspaces();
        }
    }

    /// Returns when the next round must come although nothing happens.
    fn round(&mut self, came: Came) -> Option<Duration> {
        let now = Instant::now();
        let workspaces = self.drive_workspaces(now, came.opening);
        let settings = self.drive_settings(now, came.settings);
        let layout = self.drive_layout(now, came.layout, came.used);
        [workspaces, settings, layout].into_iter().flatten().min()
    }

    /// The window shows another workspace from now on, with the parts that it has until the stored layout is here.
    pub(crate) fn show_workspace(&mut self, workspace: &str) {
        if self.workspaces.shown == workspace {
            return;
        }
        self.workspaces.shown = workspace.to_owned();
        self.arrange = None;
        self.document = Document::new(workspace);
        if let Some(now) = &self.arranged {
            self.document.arranged(now);
        }
    }

    fn drive_settings(
        &mut self,
        now: Instant,
        answers: Vec<handshake_app_state_settings::Answer>,
    ) -> Option<Duration> {
        // `shown` is set when the backend confirmed the workspace, so nothing is read before.
        let update = self.settings.update(now, &self.workspaces.shown, true, answers);
        self.settings_tasks.retain(|task| !task.is_finished());
        for request in update.requests {
            let (backend, account) = (self.settings_backend.clone(), self.account_number);
            let task = self.ask(async move { Message::Settings { account, answer: backend.run(request).await } });
            self.settings_tasks.push(task);
        }
        update.wake.map(|wake| wake.after)
    }

    fn drive_layout(
        &mut self,
        now: Instant,
        answers: Vec<handshake_app_state_layout::Answer>,
        in_use: bool,
    ) -> Option<Duration> {
        let workspace = self.workspaces.shown.clone();
        if workspace.is_empty() {
            return None;
        }
        let may_ask = self.workspace_is_open();
        let layout = self.document.value();
        let inputs = Inputs { workspace: &workspace, layout, announced: false, in_use, may_ask };
        let update = self.layout.update(now, inputs, answers);
        if let Some(stored) = update.stored {
            self.take_layout(now, &workspace, stored);
        }
        self.layout_tasks.retain(|task| !task.is_finished());
        if let Some(request) = update.request {
            self.send_layout(request);
        }
        update.wake.map(|wake| wake.after)
    }

    fn send_layout(&mut self, request: handshake_app_state_layout::Request) {
        let (backend, account) = (self.layout_backend.clone(), self.account_number);
        let task = self.ask(async move { Message::Layout { account, answer: backend.run(request).await } });
        self.layout_tasks.push(task);
    }

    fn take_layout(&mut self, now: Instant, workspace: &str, stored: Stored) {
        let mut read = None;
        if let Some(layout) = stored.layout {
            let found = Document::read(workspace, &layout).map(|document| (layout, document)).or_else(|why| {
                let good = self.layout.last_good().ok_or(why)?;
                Document::read(workspace, &good).map(|document| (good, document))
            });
            if let Ok((layout, document)) = found {
                self.document = document;
                read = Some(layout);
                let to_show = self.document.arrangement().filter(|_| !stored.changed);
                if let Some(to_show) = to_show {
                    self.arranges += 1;
                    self.arranged = Some(to_show.clone());
                    self.arrange = Some((self.arranges, to_show));
                } else if let Some(shown) = &self.arranged {
                    // What the person arranged before the answer came is newer.
                    self.document.arranged(shown);
                }
            }
        }
        self.layout.shown(now, self.document.value(), read, stored.changed);
    }

    /// The backend takes again what it refused or never got.
    pub(crate) fn retry_waiting(&mut self) {
        let now = Instant::now();
        self.settings.backend_is_back(now);
        // A layout that was refused meanwhile is not sent again until something marks it changed.
        if self.layout.save_failed() && self.layout.is_known() {
            self.layout.replace_stored(now);
        }
    }

    /// Stores the settings and the layout that wait, and waits for it: what follows makes the backend refuse them.
    pub(crate) fn store_waiting(&mut self) {
        if !self.workspace_is_open() {
            return;
        }
        if let Some(request) = self.layout.take_waiting(self.document.value(), false) {
            self.send_layout(request);
        }
        // What is under way already goes first: a settings save builds on the one before it.
        let mut under_way = std::mem::take(&mut self.settings_tasks);
        under_way.append(&mut self.layout_tasks);
        let waiting = self.settings.take_waiting();
        let (backend, account) = (self.settings_backend.clone(), self.account_number);
        let task = self.ask(async move {
            all_ended(under_way).await;
            Message::SettingsNotStored { account, not_stored: backend.store(waiting).await }
        });
        let _ = self.runtime.block_on(async { tokio::time::timeout(STORE_LIMIT, task).await });
    }

    /// Gives the window what there is to show, and wakes it when that is something else than before.
    fn show(&self) {
        let before = Arc::clone(&self.seen.lock().unwrap_or_else(|error| error.into_inner()));
        let now = self.look(&before);
        if *before != now {
            *self.seen.lock().unwrap_or_else(|error| error.into_inner()) = Arc::new(now);
            if let Some(wake) = &self.wake {
                wake();
            }
        }
    }

    fn look(&self, before: &Seen) -> Seen {
        let (line, details) = self.workspace_line();
        let settings = &self.settings.current;
        let projects = self.workspaces.list.projects().iter();
        Seen {
            workspaces: projects.map(|one| Workspace { id: one.id.clone(), name: one.name.clone() }).collect(),
            workspace: self.workspace_is_open().then(|| self.workspaces.shown.clone()),
            line,
            details,
            waiting: self.waiting(),
            settings: if *before.settings == *settings {
                Arc::clone(&before.settings)
            } else {
                Arc::new(settings.clone())
            },
            settings_problem: self.settings.problem().line(),
            motion: MotionPreference::reduced_if(settings.reduce_motion),
            arrange: self.arrange.clone(),
            layout_problem: self.layout_problem(),
        }
    }

    fn layout_problem(&self) -> Option<&'static str> {
        // Without a backend the window says so already.
        if self.backend_down {
            None
        } else if self.layout.load_failed() {
            Some("The saved window layout could not be loaded. Handshake tries again, and saves no changes of the window until then.")
        } else if self.layout.save_failed() {
            Some("The window layout could not be saved. The last changes may be missing after a restart.")
        } else {
            None
        }
    }
}
