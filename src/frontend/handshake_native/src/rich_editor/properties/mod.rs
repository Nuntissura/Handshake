//! The properties panel; its state is in the properties crate.

pub mod fields;
pub mod metadata_client;
pub mod panel;
pub mod tag_editor;

pub use handshake_rich_editor_properties::*;
use metadata_client::DocMetadata;

impl From<&crate::backend_client::RichDocBody> for DocMetadata {
    fn from(doc: &crate::backend_client::RichDocBody) -> Self {
        Self {
            rich_document_id: doc.document_id.clone(),
            workspace_id: doc.workspace_id.clone(),
            title: doc.title.clone(),
            doc_version: doc.doc_version,
            authority_label: doc.authority_label.clone(),
            owner_actor_kind: doc.owner_actor_kind.clone(),
            owner_actor_id: doc.owner_actor_id.clone(),
            project_ref: doc.project_ref.clone(),
            folder_ref: doc.folder_ref.clone(),
            crdt_document_id: doc.crdt_document_id.clone(),
            created_at: doc.created_at.clone(),
            updated_at: doc.updated_at.clone(),
        }
    }
}
