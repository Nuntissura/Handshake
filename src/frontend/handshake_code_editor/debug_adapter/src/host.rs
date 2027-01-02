use std::path::PathBuf;

use serde_json::{Map, Value};
use tokio::sync::oneshot;

use crate::{AttachAnswer, AttachQuestion, Endpoint, SessionId};

/// What a debugger asks of the editor.
pub trait DebugHost: Send + Sync {
    /// Whether [`run_in_terminal`](Self::run_in_terminal) works. Without a terminal the output of a program goes to the
    /// console, and it gets no input.
    fn has_terminal(&self) -> bool;

    /// Start the program that will be debugged in a terminal. Hand the request over to the terminal and return at
    /// once; give the answer when the program runs.
    fn run_in_terminal(&self, request: RunInTerminal, answer: TerminalAnswer);

    /// The session wants to connect to a program that runs already. Show the question and return at once. Without a yes of
    /// the person nothing is connected; that is also what happens when the host does not do this.
    fn confirm_attach(&self, _question: AttachQuestion, _answer: AttachAnswer) {}

    /// The debugger found another program to debug, such as a child process. Say how to reach the debugger for it:
    /// `request.proposal`, or the endpoint that a start of `request.configuration` by a person would have.
    fn start_debugging(&self, request: &StartDebugging) -> Result<Endpoint, String> {
        request.proposal.clone().ok_or_else(|| "there is no debugger for this".to_owned())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunInTerminal {
    pub session: SessionId,
    /// The project folder of the session. The person trusts it.
    pub project: PathBuf,
    /// A window of its own instead of a terminal in the editor.
    pub external: bool,
    pub title: Option<String>,
    pub folder: PathBuf,
    /// The program and its arguments. Start it as it is, without a shell in between.
    pub command: Vec<String>,
    /// Added to the environment; `None` takes a variable away.
    pub env: Vec<(String, Option<String>)>,
}

/// Dropping it tells the debugger that the program did not start.
#[derive(Debug)]
pub struct TerminalAnswer(pub(crate) oneshot::Sender<Result<Option<u32>, String>>);

impl TerminalAnswer {
    /// The process id of the program, if it is known.
    pub fn started(self, process: Option<u32>) {
        // The debugger may have ended meanwhile.
        let _ = self.0.send(Ok(process));
    }

    pub fn failed(self, why: impl Into<String>) {
        let _ = self.0.send(Err(why.into()));
    }
}

#[derive(Debug, Clone)]
pub struct StartDebugging {
    pub parent: SessionId,
    pub project: PathBuf,
    pub attach: bool,
    pub configuration: Map<String, Value>,
    /// Where the debugger says it can be reached: the server of the parent, or an address in the configuration.
    pub proposal: Option<Endpoint>,
}
