//! What the servers tell or ask the editor.

use std::path::PathBuf;

use lsp_types::WorkspaceEdit;
use tokio::sync::oneshot;

/// The port to the host. Called on a task of the runtime; it must return at once.
pub trait EditorHost: Send + Sync {
    fn event(&self, event: ServerEvent);

    /// Whether the editor can also do edits that create, rename or delete files: it shows all steps first and does them
    /// with `handshake_code_editor_workspace_edit`. Otherwise such an edit is refused, for its text alone is half of it.
    fn changes_files(&self) -> bool {
        false
    }
}

/// The answer without a connected host: nothing is shown and every proposed edit is refused.
#[derive(Debug, Clone, Copy, Default)]
pub struct NoHost;

impl EditorHost for NoHost {
    fn event(&self, _event: ServerEvent) {}
}

/// A server and the folder it works for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServerName {
    pub name: String,
    pub root: PathBuf,
}

#[derive(Debug)]
pub enum ServerEvent {
    Started(ServerName),
    /// It ended without being asked to. The next use of a document starts it again, unless it crashed too often.
    Ended(ServerName),
    /// A server wants to change files, mostly after a command of a quick fix.
    EditProposed(EditProposal),
    Progress(Progress),
    Message { server: ServerName, level: MessageLevel, text: String },
    /// What was shown may be outdated; ask again.
    Refresh(Refresh),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refresh {
    SemanticTokens,
    InlayHints,
    CodeCounts,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MessageLevel {
    Error,
    Warning,
    Info,
    /// For a log, not for a notice.
    Log,
}

/// Long work of a server, such as reading the project.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Progress {
    pub server: ServerName,
    /// The same for all reports about one piece of work.
    pub token: String,
    /// Only in the first report.
    pub title: Option<String>,
    pub message: Option<String>,
    pub percentage: Option<u32>,
    pub done: bool,
}

/// An edit that a server asks for. Nothing has changed yet. Apply it like a rename: with a preview, and only while the
/// open documents still have these versions. Dropping it refuses it.
#[derive(Debug)]
pub struct EditProposal {
    pub server: ServerName,
    pub label: Option<String>,
    pub edit: WorkspaceEdit,
    /// The open documents that it changes, by address, with the version that it was made for.
    pub versions: Vec<(String, i64)>,
    pub(crate) answer: oneshot::Sender<Result<(), String>>,
}

impl EditProposal {
    /// It has been applied as a whole.
    pub fn applied(self) {
        let _ = self.answer.send(Ok(()));
    }

    pub fn refused(self, why: impl Into<String>) {
        let _ = self.answer.send(Err(why.into()));
    }
}
