//! Questions to the person, and the work that waits for the answers.

use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use handshake_code_editor_debug_adapter::{
    AttachAnswer, AttachQuestion, DebugHost, RunInTerminal, RunningProcess, TerminalAnswer,
};
use tokio::sync::oneshot;

/// What the person is asked.
#[derive(Debug, Clone)]
pub enum Ask {
    /// Whether programs of this folder may start. It is asked once for a folder.
    Trust(PathBuf),
    /// A text for a launch configuration or a task.
    Text { question: String, start: String, hidden: bool },
    /// One of these: what to show, and the answer that it stands for.
    Choice { question: String, options: Vec<(String, String)> },
    /// Whether the debugger may connect to this program, which runs already.
    Attach(AttachQuestion),
    /// A task before the debugger failed: this is why. Start the debugger all the same?
    StartAnyway(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Answer {
    Yes,
    No,
    Text(String),
}

/// A question that has no answer yet.
#[derive(Debug, Clone)]
pub struct Waiting {
    pub id: u64,
    pub ask: Ask,
}

enum Reply {
    Work(oneshot::Sender<Answer>),
    Attach(AttachAnswer),
}

#[derive(Default)]
struct State {
    last: u64,
    waiting: Vec<(Waiting, Reply)>,
    told: Vec<String>,
}

pub(crate) struct Asks {
    state: Mutex<State>,
    pub wake: Arc<dyn Fn() + Send + Sync>,
}

impl Asks {
    pub fn new(wake: Arc<dyn Fn() + Send + Sync>) -> Self {
        Self { state: Mutex::default(), wake }
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn add(&self, ask: Ask, reply: Reply) {
        {
            let mut state = self.state();
            state.last += 1;
            let id = state.last;
            state.waiting.push((Waiting { id, ask }, reply));
        }
        (self.wake)();
    }

    /// Waits for the person. A question that is taken away counts as no.
    pub async fn ask(&self, ask: Ask) -> Answer {
        let (reply, answer) = oneshot::channel();
        self.add(ask, Reply::Work(reply));
        answer.await.unwrap_or(Answer::No)
    }

    pub fn waiting(&self) -> Vec<Waiting> {
        let mut state = self.state();
        // Work that was stopped meanwhile needs no answer.
        state.waiting.retain(|(_, reply)| !matches!(reply, Reply::Work(reply) if reply.is_closed()));
        state.waiting.iter().map(|(waiting, _)| waiting.clone()).collect()
    }

    pub fn get(&self, id: u64) -> Option<Ask> {
        self.state().waiting.iter().find(|(waiting, _)| waiting.id == id).map(|(waiting, _)| waiting.ask.clone())
    }

    pub fn answer(&self, id: u64, answer: Answer) {
        let found = {
            let mut state = self.state();
            let at = state.waiting.iter().position(|(waiting, _)| waiting.id == id);
            at.map(|at| state.waiting.remove(at).1)
        };
        match found {
            Some(Reply::Work(reply)) => drop(reply.send(answer)),
            Some(Reply::Attach(reply)) if answer == Answer::Yes => reply.allow(),
            // Dropping it is a no.
            Some(Reply::Attach(_)) | None => {}
        }
        (self.wake)();
    }

    pub fn tell(&self, text: impl Into<String>) {
        self.state().told.push(text.into());
        (self.wake)();
    }

    pub fn told(&self) -> Vec<String> {
        self.state().told.clone()
    }

    pub fn clear_told(&self) {
        self.state().told.clear();
    }
}

impl DebugHost for Asks {
    fn has_terminal(&self) -> bool {
        false
    }

    fn run_in_terminal(&self, _request: RunInTerminal, answer: TerminalAnswer) {
        answer.failed("debugged programs write to the debug console");
    }

    fn confirm_attach(&self, question: AttachQuestion, answer: AttachAnswer) {
        self.add(Ask::Attach(question), Reply::Attach(answer));
    }
}

/// The programs to choose from for `${command:pickProcess}`, by name.
pub(crate) fn running_programs() -> Vec<(String, String)> {
    let name = |process: &RunningProcess| {
        let path = process.path.as_ref()?;
        let name = path.file_name()?.to_string_lossy().into_owned();
        Some((format!("{name} ({}) {}", process.id, path.display()), process.id.to_string()))
    };
    let mut all: Vec<_> = RunningProcess::of_this_account().iter().filter_map(name).collect();
    all.sort_by_key(|(name, _)| name.to_lowercase());
    all
}
