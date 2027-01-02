//! What the screen needs from outside.

use std::path::PathBuf;

use handshake_git::{Error, PullHow};
use handshake_shell_part::PartWaker;
use handshake_source_control::{Reply, Request};

/// Asks the backend and brings its answers. Nothing here waits.
pub trait Host {
    /// Called once. Wake it when there is news.
    fn started(&mut self, waker: PartWaker);
    /// Somebody is signed in and has a workspace open. Before that nothing is known about the opened folders.
    fn is_ready(&self) -> bool;
    /// Everything that came since the last call, in its order.
    fn news(&mut self) -> Vec<News>;
    fn send(&mut self, request: Request);
    /// End a request, and its Git with it. It is then answered as stopped.
    fn stop(&mut self, ticket: u64);
    /// Answered by [`News::Made`].
    fn make(&mut self, new: New);
    /// The person trusts this opened folder from now on.
    fn trust(&mut self, folder: PathBuf);
    /// Answered by [`News::Output`].
    fn read_output(&mut self);
    /// Files with text in an editor that is not saved.
    fn unsaved(&self) -> Vec<PathBuf>;
    fn choices(&self) -> Choices;
}

/// From the settings of the person.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Choices {
    /// In seconds; `None` when the person fetches by hand.
    pub fetch_every: Option<i64>,
    pub pull: PullHow,
}

/// A folder that a person opened in the workspace.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Folder {
    pub path: PathBuf,
    pub trusted: bool,
}

/// A repository that is not there yet.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum New {
    Start { root: PathBuf },
    Clone { parent: PathBuf, name: String, url: String },
}

#[derive(Debug)]
pub enum News {
    /// The opened folders and the repositories in them. Both are empty while nobody is signed in.
    Folders { opened: Vec<Folder>, repositories: Vec<PathBuf> },
    Reply(u64, Result<Reply, Error>),
    /// What Git says about a request that runs.
    Said(u64, String),
    /// Something changed on disk.
    Changed(PathBuf),
    Made(Result<PathBuf, String>),
    /// The last commands of Git with what it said.
    Output(Vec<OutputLine>),
    /// Time went by. Only comes when the person wants to fetch by itself.
    Time,
    Trouble(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OutputLine {
    pub text: String,
    pub worked: bool,
}
