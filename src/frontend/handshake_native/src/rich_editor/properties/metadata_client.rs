//! The HTTP transport of the document metadata and the clipboard of this shell.

pub use handshake_rich_editor_properties::metadata_client::*;

/// The production [`KnowledgeMetadataBackend`]: a thin wrapper over the consolidated
/// [`crate::backend::knowledge_documents::KnowledgeDocumentsClient`] against the verified backend
/// endpoints, mapping typed document-client errors to the panel's [`MetadataError`] vocabulary. REUSES
/// the existing reqwest 0.12 + rustls stack and the required `x-hsk-*` identity headers from
/// `backend_client` / `backend::knowledge_documents` — NO new HTTP crate and NO duplicate header path.
/// Read/write of the EXISTING knowledge-document API only; no backend code is touched.
#[derive(Clone)]
pub struct ReqwestMetadataBackend {
    client: crate::backend::knowledge_documents::KnowledgeDocumentsClient,
    base_url: String,
    session_run_id: String,
}

impl ReqwestMetadataBackend {
    pub fn with_authenticated_context(
        mut self,
        context: Option<std::sync::Arc<crate::local_account::AuthenticatedContext>>,
    ) -> Self {
        self.client = self.client.with_optional_authenticated_context(context);
        self
    }

    /// Build a backend client against `base_url` (e.g. `backend_client::BACKEND_BASE_URL`).
    pub fn new(base_url: impl Into<String>) -> Self {
        let base_url = base_url.into();
        Self {
            client: crate::backend::knowledge_documents::KnowledgeDocumentsClient::with_base_url(
                base_url.clone(),
            ),
            base_url,
            session_run_id: crate::rich_editor::save::save_manager::new_session_run_id(),
        }
    }

    /// The production client against the hardcoded backend base URL.
    pub fn production() -> Self {
        Self {
            client: crate::backend::knowledge_documents::KnowledgeDocumentsClient::production(),
            base_url: crate::backend_client::BACKEND_BASE_URL.to_owned(),
            session_run_id: crate::rich_editor::save::save_manager::new_session_run_id(),
        }
    }

    /// The REST base this client talks to.
    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    fn read_headers(
        &self,
        document_id: &str,
    ) -> crate::backend::knowledge_documents::HskDocumentHeaders {
        crate::backend::knowledge_documents::HskDocumentHeaders::for_read(
            self.session_run_id.clone(),
            document_id,
        )
    }

    fn write_headers(
        &self,
        document_id: &str,
    ) -> crate::backend::knowledge_documents::HskDocumentHeaders {
        crate::backend::knowledge_documents::HskDocumentHeaders::for_operator(
            self.session_run_id.clone(),
            document_id,
        )
    }
}

fn document_client_error_to_metadata_error(
    error: crate::backend::knowledge_documents::KnowledgeDocumentsError,
) -> MetadataError {
    use crate::backend::knowledge_documents::KnowledgeDocumentsError;
    match error {
        KnowledgeDocumentsError::NotFound(detail) => MetadataError::NotFound(detail),
        KnowledgeDocumentsError::Forbidden(reason) => MetadataError::Forbidden(reason),
        KnowledgeDocumentsError::Transport(e) => MetadataError::NetworkError(e),
        KnowledgeDocumentsError::BadRequest(detail) => MetadataError::ServerError(detail),
        KnowledgeDocumentsError::Server(detail) => MetadataError::ServerError(detail),
        KnowledgeDocumentsError::UnexpectedStatus { status, body } => {
            MetadataError::ServerError(format!("unexpected HTTP {status}: {body}"))
        }
        KnowledgeDocumentsError::Parse(e) => MetadataError::ServerError(e),
        KnowledgeDocumentsError::SaveConflict { server_version } => MetadataError::ServerError(
            format!("metadata write conflicted (server_version={server_version:?})"),
        ),
        KnowledgeDocumentsError::TitleAmbiguous { detail } => {
            MetadataError::ServerError(format!("ambiguous title: {detail}"))
        }
        KnowledgeDocumentsError::BatchTooLarge { len, max } => {
            MetadataError::ServerError(format!("batch too large: {len} > {max}"))
        }
        KnowledgeDocumentsError::BatchEmpty => MetadataError::ServerError("batch empty".into()),
    }
}

fn doc_metadata_from_value(
    value: serde_json::Value,
    what: &str,
) -> Result<DocMetadata, MetadataError> {
    serde_json::from_value(value)
        .map_err(|e| MetadataError::ServerError(format!("{what} body invalid: {e}")))
}

impl KnowledgeMetadataBackend for ReqwestMetadataBackend {
    fn rename<'a>(
        &'a self,
        document_id: &'a str,
        title: &'a str,
    ) -> MetadataFuture<'a, DocMetadata> {
        let client = self.client.clone();
        let headers = self.write_headers(document_id);
        let document_id = document_id.to_owned();
        let title = title.trim().to_owned();
        Box::pin(async move {
            if title.is_empty() {
                return Err(MetadataError::EmptyTitle);
            }
            let body = crate::backend::knowledge_documents::RenameDocumentRequest {
                title,
                expected_updated_at: None,
            };
            let response = client
                .rename_document(&headers, &document_id, &body)
                .await
                .map_err(document_client_error_to_metadata_error)?;
            doc_metadata_from_value(response.document, "rename")
        })
    }

    fn move_doc<'a>(
        &'a self,
        document_id: &'a str,
        project_ref: Option<Option<String>>,
        folder_ref: Option<Option<String>>,
    ) -> MetadataFuture<'a, DocMetadata> {
        let client = self.client.clone();
        let headers = self.write_headers(document_id);
        let document_id = document_id.to_owned();
        Box::pin(async move {
            let body = crate::backend::knowledge_documents::MoveDocumentRequest {
                project_ref,
                folder_ref,
            };
            let response = client
                .move_document(&headers, &document_id, &body)
                .await
                .map_err(document_client_error_to_metadata_error)?;
            doc_metadata_from_value(response.document, "move")
        })
    }

    fn load<'a>(&'a self, document_id: &'a str) -> MetadataFuture<'a, DocMetadata> {
        let client = self.client.clone();
        let headers = self.read_headers(document_id);
        let document_id = document_id.to_owned();
        Box::pin(async move {
            let response = client
                .load_document(&headers, &document_id)
                .await
                .map_err(document_client_error_to_metadata_error)?;
            doc_metadata_from_value(response.document, "load")
        })
    }

    fn backlinks_count<'a>(&'a self, document_id: &'a str) -> MetadataFuture<'a, usize> {
        let client = self.client.clone();
        let headers = self.read_headers(document_id);
        let document_id = document_id.to_owned();
        Box::pin(async move {
            let response = client
                .list_backlinks(&headers, &document_id)
                .await
                .map_err(document_client_error_to_metadata_error)?;
            match response.backlinks {
                serde_json::Value::Array(rows) => Ok(rows.len()),
                serde_json::Value::Null => Ok(0),
                other => Err(MetadataError::ServerError(format!(
                    "backlinks-count body invalid: expected array, got {other}"
                ))),
            }
        })
    }
}

/// The production clipboard sink: copies through the egui context (the same `ctx.copy_text` call the
/// rest of the app uses). Holds the context by value (egui `Context` is a cheap `Arc` clone).
pub struct EguiClipboard {
    ctx: egui::Context,
}

impl EguiClipboard {
    /// Wrap an egui context as a clipboard sink.
    pub fn new(ctx: egui::Context) -> Self {
        Self { ctx }
    }
}

impl ClipboardSink for EguiClipboard {
    fn copy(&self, text: &str) {
        self.ctx.copy_text(text.to_owned());
    }
}
