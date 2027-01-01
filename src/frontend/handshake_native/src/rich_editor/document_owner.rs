//! The document owner of the rich editor, bound to this shell's account session and view.

pub use handshake_rich_editor_document_state::{
    editable_document, AccountSession, DocumentEditCandidate, DocumentIdentity, DocumentLoadDisposition,
    DocumentOwnerEditError, DocumentOwnerError, DocumentSaveGate, DocumentSaveSnapshot, EditorSaveContext,
    RichDocumentLoadToken,
};

use crate::local_account::AuthenticatedContext;
use crate::rich_editor::renderer::rich_editor_widget::RichEditorState;

pub type DocumentEditOwner =
    handshake_rich_editor_document_state::DocumentEditOwner<std::sync::Mutex<RichEditorState>>;

impl AccountSession for AuthenticatedContext {
    fn is_active(&self) -> bool {
        AuthenticatedContext::is_active(self)
    }
}
