//! The code index of a workspace: whether there is one, the run that makes it, and how that ended.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const ASK_AGAIN: Duration = Duration::from_secs(30);
/// While a run goes on its seconds are shown.
const SECOND: Duration = Duration::from_secs(1);

/// What symbols, references and code search say while there is no index.
pub const NO_INDEX_NOTE: &str =
    "No code index yet: symbols, references and code search need \"Index this folder\" (left rail).";

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Indexed {
    pub symbols: u64,
    pub files: u64,
    pub unchanged: u64,
    pub failed: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum End {
    /// The workspace's index is of this other folder; the person decides before it is replaced.
    OtherFolder(String),
    Finished(Indexed),
    /// What was indexed up to then is kept.
    Stopped,
    /// Stop was pressed before the backend was asked to index.
    NotStarted,
}

/// What a run and the screen tell each other while it goes on.
#[derive(Debug, Default)]
pub struct Signals {
    stop: AtomicBool,
    /// Files done and files in all, once the backend says so.
    progress: Mutex<Option<(u64, Option<u64>)>>,
}

impl Signals {
    pub fn is_stopped(&self) -> bool {
        self.stop.load(Ordering::SeqCst)
    }

    pub fn report(&self, done: u64, total: Option<u64>) {
        *self.progress.lock().unwrap_or_else(|error| error.into_inner()) = Some((done, total));
    }

    fn progress(&self) -> Option<(u64, Option<u64>)> {
        *self.progress.lock().unwrap_or_else(|error| error.into_inner())
    }
}

#[derive(Debug, Clone)]
pub enum Act {
    /// The folder as a person writes it.
    Index(PathBuf),
    Stop,
    /// The answer to [`CodeIndex::question`].
    Replace(bool),
}

#[derive(Debug, Clone)]
pub enum Ask {
    Present { workspace: String },
    Run { workspace: String, folder: PathBuf, replace: bool, signals: Arc<Signals> },
}

#[derive(Debug)]
pub enum Answer {
    Present { workspace: String, answer: Result<bool, String> },
    Ended { signals: Arc<Signals>, result: Result<End, String> },
}

pub struct Inputs<'a> {
    pub workspace: &'a str,
    /// Code is on the screen and the backend takes questions.
    pub wants_to_know: bool,
}

#[derive(Debug, Default)]
pub struct Update {
    pub asks: Vec<Ask>,
    /// For the status line.
    pub says: Option<String>,
    pub changed: bool,
    pub wake: Option<Duration>,
}

#[derive(Debug)]
struct Running {
    workspace: String,
    folder: PathBuf,
    since: Instant,
    signals: Arc<Signals>,
}

/// A folder to index while the workspace's index is of another one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Question {
    workspace: String,
    pub folder: PathBuf,
    pub other: String,
}

/// The index line of the folder panel.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Line {
    pub running: bool,
    pub text: Option<String>,
}

#[derive(Debug, Default)]
pub struct CodeIndex {
    /// Whether a workspace has an index, once that is known.
    present: HashMap<String, bool>,
    asked: HashMap<String, Instant>,
    running: Option<Running>,
    question: Option<Question>,
    /// What the last run did, and for which workspace.
    last: Option<(String, String)>,
}

impl CodeIndex {
    pub fn is_absent(&self, workspace: &str) -> bool {
        self.present.get(workspace) == Some(&false)
    }

    pub fn question(&self, workspace: &str) -> Option<&Question> {
        self.question.as_ref().filter(|question| question.workspace == workspace)
    }

    pub fn line(&self, now: Instant, workspace: &str) -> Line {
        if let Some(running) = self.running.as_ref().filter(|running| running.workspace == workspace) {
            let seconds = now.saturating_duration_since(running.since).as_secs();
            let text = match running.signals.progress() {
                _ if running.signals.is_stopped() => "Stopping…".to_owned(),
                Some((done, Some(total))) => format!("Indexing… {done} of {total} files, {seconds} s"),
                _ => format!("Reading the folder… {seconds} s"),
            };
            return Line { running: true, text: Some(text) };
        }
        let last = self.last.as_ref().filter(|(of, _)| of == workspace).map(|(_, text)| text.clone());
        Line { running: false, text: last.or_else(|| self.is_absent(workspace).then(|| NO_INDEX_NOTE.to_owned())) }
    }

    pub fn update(&mut self, now: Instant, acts: Vec<Act>, answers: Vec<Answer>, inputs: &Inputs) -> Update {
        let mut update = Update { changed: !acts.is_empty() || !answers.is_empty(), ..Update::default() };
        for answer in answers {
            self.take(answer, &mut update);
        }
        for act in acts {
            match act {
                Act::Index(folder) => self.run(now, inputs.workspace, folder, false, &mut update),
                Act::Stop => {
                    if let Some(running) = &self.running {
                        running.signals.stop.store(true, Ordering::SeqCst);
                    }
                }
                Act::Replace(yes) => {
                    if let Some(question) = self.question.take().filter(|_| yes) {
                        self.run(now, &question.workspace, question.folder, true, &mut update);
                    }
                }
            }
        }
        let workspace = inputs.workspace;
        let asked_lately = self.asked.get(workspace).is_some_and(|at| now.saturating_duration_since(*at) < ASK_AGAIN);
        if inputs.wants_to_know && !self.present.contains_key(workspace) && !asked_lately {
            self.asked.insert(workspace.to_owned(), now);
            update.asks.push(Ask::Present { workspace: workspace.to_owned() });
        }
        update.wake = self.running.is_some().then_some(SECOND);
        update
    }

    fn run(&mut self, now: Instant, workspace: &str, folder: PathBuf, replace: bool, update: &mut Update) {
        if self.running.is_some() {
            update.says = Some("A folder is already being indexed. Stop it first.".to_owned());
            return;
        }
        let signals = Arc::<Signals>::default();
        self.last = None;
        self.question = None;
        self.running = Some(Running {
            workspace: workspace.to_owned(),
            folder: folder.clone(),
            since: now,
            signals: Arc::clone(&signals),
        });
        update.asks.push(Ask::Run { workspace: workspace.to_owned(), folder, replace, signals });
    }

    fn take(&mut self, answer: Answer, update: &mut Update) {
        let (signals, result) = match answer {
            Answer::Present { workspace, answer: Ok(present) } => {
                self.present.insert(workspace, present);
                return;
            }
            // Asked again later.
            Answer::Present { answer: Err(_), .. } => return,
            Answer::Ended { signals, result } => (signals, result),
        };
        let Some(run) = self.running.take_if(|running| Arc::ptr_eq(&running.signals, &signals)) else { return };
        let text = match result {
            Ok(End::OtherFolder(other)) => {
                self.present.insert(run.workspace.clone(), true);
                self.question = Some(Question { workspace: run.workspace, folder: run.folder, other });
                return;
            }
            Ok(End::Finished(found)) => {
                self.present.insert(run.workspace.clone(), true);
                format!(
                    "Indexed {} symbols in {} files ({} unchanged, {} failed).",
                    found.symbols, found.files, found.unchanged, found.failed
                )
            }
            Ok(End::Stopped) => {
                // A run that was stopped early may have left an index or none.
                self.present.remove(&run.workspace);
                self.asked.remove(&run.workspace);
                "Stopped. The files indexed so far are kept.".to_owned()
            }
            Ok(End::NotStarted) => "Indexing was stopped before it began.".to_owned(),
            Err(error) => format!("Indexing failed: {error}"),
        };
        update.says = Some(text.clone());
        self.last = Some((run.workspace, text));
    }
}
