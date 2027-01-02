//! Reads what the health page shows and saves the debug file, all away from the window.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::{mpsc, Arc};
use std::time::Duration;

use handshake_app_state_background::Health;
use handshake_app_state_debug_export::{App, DebugFile, Setting};
use handshake_app_state_health::{read_log, Input, Log, Page, Program, Recent, Watching, Wrong};
use handshake_backend_loom::LoomBackend;
use handshake_dependencies::{default_folder, states, Places, State};
use handshake_health_page::Host;
use handshake_page_view::PartWaker;
use reqwest::Method;
use tokio::runtime::Handle;

const LOG_LINES: usize = 200;
const LIMIT: Duration = Duration::from_secs(10);

/// The workspace whose events may be read, with the sign-in of the person.
pub type Events = (Arc<LoomBackend>, String);

/// Asked at every look, because folders open and close.
pub type Opened = Rc<dyn Fn() -> Vec<PathBuf>>;

/// What the app gives for the page.
pub struct Given {
    pub app: App,
    /// The address of the backend.
    pub backend: String,
    /// The folders that are open now; a program in one of them is never used.
    pub opened: Opened,
    /// `None` while nobody is signed in or no workspace is open.
    pub events: Box<dyn Fn() -> Option<Events>>,
    pub settings: Box<dyn Fn() -> BTreeMap<&'static str, Setting>>,
    pub watching: Box<dyn Fn() -> Option<Watching>>,
}

enum Answer {
    /// With the folders that were open at that look.
    Found(Page, Vec<PathBuf>),
    Saved(Result<Option<PathBuf>, String>),
}

pub struct HealthHost {
    given: Given,
    runtime: Handle,
    waker: Option<PartWaker>,
    sender: mpsc::Sender<Answer>,
    answers: mpsc::Receiver<Answer>,
    /// The folders that were open at the last look.
    looked_with: Option<Vec<PathBuf>>,
    found: Option<Page>,
    saved: Option<Result<Option<PathBuf>, String>>,
}

impl HealthHost {
    pub fn new(given: Given, runtime: Handle) -> Self {
        let (sender, answers) = mpsc::channel();
        Self { given, runtime, waker: None, sender, answers, looked_with: None, found: None, saved: None }
    }

    fn take_answers(&mut self) {
        for answer in self.answers.try_iter() {
            match answer {
                // An answer to an earlier look may count a program in a folder that was opened since.
                Answer::Found(page, opened) => self.found = (self.looked_with.as_ref() == Some(&opened)).then_some(page),
                Answer::Saved(saved) => self.saved = Some(saved),
            }
        }
    }
}

impl Host for HealthHost {
    fn started(&mut self, waker: PartWaker) {
        self.waker = Some(waker);
    }

    fn look(&mut self) {
        let (sender, waker) = (self.sender.clone(), self.waker.clone());
        let (backend, opened, events) = (self.given.backend.clone(), (self.given.opened)(), (self.given.events)());
        let watching = (self.given.watching)();
        self.looked_with = Some(opened.clone());
        self.runtime.spawn(async move {
            let on_disk = tokio::task::spawn_blocking({
                let opened = opened.clone();
                move || (programs(opened), log())
            });
            let health = handshake_backend_health::ask(&backend).await.map_or_else(Health::Failed, Health::Answers);
            let recent = match events {
                Some(events) => recent(events).await,
                None => None,
            };
            let (programs, log) = on_disk.await.map_or((None, None), |(programs, log)| (Some(programs), log));
            let _ = sender.send(Answer::Found(Page::new(Input { health: &health, programs, recent, log, watching }), opened));
            if let Some(waker) = waker {
                waker.wake();
            }
        });
    }

    fn found(&mut self) -> Option<Page> {
        if self.looked_with.as_ref().is_some_and(|folders| *folders != (self.given.opened)()) {
            self.look();
        }
        self.take_answers();
        self.found.take()
    }

    fn app(&self) -> App {
        self.given.app
    }

    fn settings(&self) -> BTreeMap<&'static str, Setting> {
        (self.given.settings)()
    }

    fn save(&mut self, file: DebugFile) {
        let (sender, waker) = (self.sender.clone(), self.waker.clone());
        self.runtime.spawn_blocking(move || {
            let files = ("JSON", "*.json");
            let chosen = handshake_file_dialog::save("Save the debug file", files, "handshake-debug", "json");
            let saved = chosen.and_then(|place| match place {
                // The page lets only a person come here.
                Some(place) => file.save(&place, false).map(|()| Some(place)).map_err(|why| why.to_string()),
                None => Ok(None),
            });
            let _ = sender.send(Answer::Saved(saved));
            if let Some(waker) = waker {
                waker.wake();
            }
        });
    }

    fn saved(&mut self) -> Option<Result<Option<PathBuf>, String>> {
        self.take_answers();
        self.saved.take()
    }
}

/// Every program that is not in order. It looks at many files: not on the thread of a window.
pub fn programs(opened: Vec<PathBuf>) -> Vec<Program> {
    let states = states(&Places::of_this_computer(opened)).into_iter();
    states
        .filter_map(|item| {
            let wrong = match item.state {
                State::Present => return None,
                State::Missing => Wrong::Missing,
                State::Damaged => Wrong::Damaged,
                State::TooOld => Wrong::TooOld,
            };
            Some(Program {
                id: item.id,
                name: item.name,
                needed_for: item.needed_for,
                expected: item.expected,
                wrong,
                advice: item.advice,
            })
        })
        .collect()
}

/// Those that the first installation brings: what the message at the start is about.
pub fn required(programs: Vec<Program>) -> Vec<Program> {
    programs.into_iter().filter(|program| program.expected).collect()
}

fn log() -> Option<Log> {
    read_log(default_folder()?.parent()?, LOG_LINES).ok()
}

async fn recent((backend, workspace): Events) -> Option<Recent> {
    let fill = |request: reqwest::RequestBuilder| request.query(&[("wsid", &workspace)]);
    let (status, body) = backend.reach(Method::GET, "api/flight_recorder", LIMIT, fill).await.ok()?;
    status.is_success().then(|| serde_json::from_slice(&body).ok().map(|answer| Recent::read(&answer)))?
}
