//! The language servers of the code editor, and what Handshake checks and formats itself, behind one client for each
//! language.
//!
//! - [`LspServerConfig::for_language`]: what is installed for a language. [`LspClient::with_host`]: the client, with the
//!   trust of the person and the editor as ports. Without trust for the project folder no server starts.
//! - The host gives every open document with [`LspClient::sync_document_generation`], again after each change, and says
//!   when it is saved or closed. The client starts a server for each project folder, sends only what changed, and after
//!   a crash starts it again with the same documents.
//! - Requests ask all servers of a document and put the answers together. A newer request of the same kind cancels the
//!   older one, and so does dropping the future. Each kind has its own time limit; a slow answer does not end a server.
//! - What a server wants by itself comes as [`ServerEvent`]: an edit to preview and apply, progress, messages. Nothing
//!   here changes a text or a file.

mod capabilities;
mod client;
mod connection;
mod documents;
mod features;
mod features_more;
mod host;
mod limits;
mod outline;
mod port;
mod reports;
mod schemas;
mod server;
mod spec;
mod text;
mod watch;

use std::time::Duration;

pub use client::{LspClient, LspError, ServerStatus};
pub use features::{rank, Completion, Completions, PlaceKind};
pub use features_more::{Calls, CodeCount, Family, RelatedItem};
pub use handshake_dependencies::Places;
pub use handshake_code_editor_helper_process::{FolderTrust, NoFolderTrusted};
pub use handshake_code_editor_panels_model::formatting::{FormattingOptions, LspPosition, LspRange, LspTextEdit};
pub use handshake_lsp_wire::framing::MAX_LSP_CONTENT_BYTES;
pub use handshake_lsp_wire::protocol::{
    published_diagnostics_from_lsp, HoverResult, LspCompletionItem, LspDiagnostic, PublishedDiagnostics,
};
pub use host::{
    EditProposal, EditorHost, MessageLevel, NoHost, Progress, Refresh, ServerEvent, ServerName,
};
pub use outline::{ProjectSymbol, SemanticToken, Symbol};
pub use server::ServerState;
pub use spec::{discover_lsp_server, LspServerConfig, LspServerDiscovery, ServerSpec};
pub use text::{change_between, Change};

/// How long a server gets for its goodbye.
pub const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(2);

/// The longest wait for an answer that the person waits for. Each kind of request has its own limit.
pub const REQUEST_TIMEOUT: Duration = Duration::from_secs(60);
