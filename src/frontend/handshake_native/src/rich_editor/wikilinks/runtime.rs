//! The shell's side of the link runtime: the invalidation log in egui's shared data and the note-create transport.

pub use handshake_rich_editor_links::runtime::*;

fn backlinks_log_id() -> egui::Id {
    egui::Id::new("handshake.backlinks-invalidation")
}

/// Tell every mounted editor that a note was saved, so an open backlinks panel loads again. A warning says
/// that the save could not be indexed.
pub fn publish_backlinks_invalidation(
    ctx: &egui::Context,
    workspace_id: impl Into<String>,
    source_document_id: impl Into<String>,
    warning: Option<String>,
) -> u64 {
    let (workspace_id, source_document_id) = (workspace_id.into(), source_document_id.into());
    ctx.data_mut(|data| {
        data.get_temp_mut_or_default::<BacklinksInvalidationLog>(backlinks_log_id())
            .publish(workspace_id, source_document_id, warning)
    })
}

pub fn backlinks_log(ctx: &egui::Context) -> BacklinksInvalidationLog {
    ctx.data(|data| data.get_temp(backlinks_log_id())).unwrap_or_default()
}

/// Changes with every saved note of the workspace, so that a page made of links and tags knows when to load again.
pub fn backlinks_revision(ctx: &egui::Context, workspace_id: &str) -> u64 {
    backlinks_log(ctx).workspace_revision(workspace_id)
}

/// The production [`CreateNoteBackend`]: wraps the MT-037 [`KnowledgeDocumentsClient`] and calls its
/// EXISTING `create_document` route (`POST /knowledge/documents`). Read-through to the one create
/// binding — adds NO endpoint and introduces NO SQLite (AC-007 / MC-006). The session run id is folded
/// into the operator identity headers so each create is attributable (HBR-SWARM).
pub struct KnowledgeCreateNoteBackend {
    client: crate::backend::knowledge_documents::KnowledgeDocumentsClient,
    session_run_id: String,
}

impl KnowledgeCreateNoteBackend {
    pub fn with_authenticated_context(
        mut self,
        context: Option<std::sync::Arc<crate::local_account::AuthenticatedContext>>,
    ) -> Self {
        self.client = self.client.with_optional_authenticated_context(context);
        self
    }

    /// Build the production create backend (shares the process-wide HTTP pool via the MT-037 client's
    /// `production()` constructor — NO second reqwest stack).
    pub fn production(session_run_id: impl Into<String>) -> Self {
        Self {
            client: crate::backend::knowledge_documents::KnowledgeDocumentsClient::production(),
            session_run_id: session_run_id.into(),
        }
    }

    /// Build the same production create adapter against an explicitly selected Handshake backend.
    /// Managed-runtime proofs use this to keep the canonical create path aligned with the backend URL
    /// selected by the fixture; the adapter still delegates to the one MT-037 document client and the
    /// real `POST /knowledge/documents` route.
    pub fn with_base_url(base_url: impl Into<String>, session_run_id: impl Into<String>) -> Self {
        Self {
            client: crate::backend::knowledge_documents::KnowledgeDocumentsClient::with_base_url(
                base_url,
            ),
            session_run_id: session_run_id.into(),
        }
    }
}

impl CreateNoteBackend for KnowledgeCreateNoteBackend {
    fn create_note<'a>(
        &'a self,
        workspace_id: &'a str,
        title: &'a str,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<CreateNoteWrite, String>> + Send + 'a>,
    > {
        use crate::backend::knowledge_documents::{CreateDocumentRequest, HskDocumentHeaders};
        let workspace_id = workspace_id.to_owned();
        let title = title.to_owned();
        let session_run_id = self.session_run_id.clone();
        let client = self.client.clone();
        Box::pin(async move {
            // A create is a WRITE -> the operator identity (with actor_kind) is required (a missing
            // kind 403s a write). The document id is unknown pre-create, so the task-run id folds the
            // title slug for attributability.
            let headers = HskDocumentHeaders::for_operator(session_run_id, &slugify(&title));
            let body = CreateDocumentRequest {
                workspace_id,
                title: title.clone(),
                create_if_title_absent: true,
                content_json: None, // empty body — the MT contract: "with the title and an empty body"
                schema_version: None,
                project_ref: None,
                folder_ref: None,
            };
            match client.create_document(&headers, &body).await {
                Ok(resp) => extract_document_id(&resp.document)
                    .map(|document_id| CreateNoteWrite {
                        document_id,
                        created: resp.created,
                    })
                    .ok_or_else(|| {
                        "create succeeded but the response carried no document id".to_owned()
                    }),
                Err(e) => Err(e.to_string()),
            }
        })
    }
}

/// Pull the new document's id out of the MT-037 create response `document` JSON value (the backend
/// `KnowledgeRichDocument`; the id field is `rich_document_id`, falling back to `id`).
fn extract_document_id(document: &serde_json::Value) -> Option<String> {
    document
        .get("rich_document_id")
        .or_else(|| document.get("id"))
        .and_then(|v| v.as_str())
        .map(str::to_owned)
}

/// A filesystem-safe slug of a title (for the attributable task-run id only — NOT a persisted name).
fn slugify(title: &str) -> String {
    let s: String = title
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() {
                c.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .collect();
    let trimmed = s.trim_matches('-');
    if trimmed.is_empty() {
        "untitled".to_owned()
    } else {
        trimmed.to_owned()
    }
}
