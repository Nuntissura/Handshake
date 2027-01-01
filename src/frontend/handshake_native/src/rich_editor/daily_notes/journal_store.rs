//! The HTTP transport of the daily notes.

use std::sync::Arc;

pub use handshake_rich_editor_daily_notes::journal_store::*;

/// The production [`JournalBackend`]: a thin wrapper over the verified Loom journal endpoint plus the
/// consolidated knowledge-documents client for linked document load/create. The Loom route intentionally
/// sends no identity headers (verified in `backend::loom`), while every `/knowledge/documents/*` request
/// goes through [`crate::backend::knowledge_documents::KnowledgeDocumentsClient`] so the required
/// `x-hsk-*` identity headers are attached. Read/write of the EXISTING APIs only; no backend code is
/// touched.
#[derive(Clone)]
pub struct ReqwestJournalBackend {
    client: reqwest::Client,
    document_client: crate::backend::knowledge_documents::KnowledgeDocumentsClient,
    authenticated_context: Option<Arc<crate::local_account::AuthenticatedContext>>,
    base_url: String,
    session_run_id: String,
}

impl ReqwestJournalBackend {
    pub fn with_authenticated_context(
        mut self,
        context: Option<std::sync::Arc<crate::local_account::AuthenticatedContext>>,
    ) -> Self {
        self.document_client = self
            .document_client
            .with_optional_authenticated_context(context.clone());
        self.authenticated_context = context;
        self
    }

    /// Build a backend client against `base_url` (e.g. `backend_client::BACKEND_BASE_URL`).
    pub fn new(base_url: impl Into<String>) -> Self {
        let base_url = base_url.into();
        let client = handshake_backend_connection::shared_client();
        Self {
            authenticated_context: None,
            document_client:
                crate::backend::knowledge_documents::KnowledgeDocumentsClient::with_client(
                    client.clone(),
                    base_url.clone(),
                ),
            client,
            base_url,
            session_run_id: crate::rich_editor::save::save_manager::new_session_run_id(),
        }
    }

    /// The production client against the hardcoded backend base URL.
    pub fn production() -> Self {
        let base_url = crate::backend_client::BACKEND_BASE_URL.to_owned();
        let client = handshake_backend_connection::shared_client();
        Self {
            authenticated_context: None,
            document_client:
                crate::backend::knowledge_documents::KnowledgeDocumentsClient::with_client(
                    client.clone(),
                    base_url.clone(),
                ),
            client,
            base_url,
            session_run_id: crate::rich_editor::save::save_manager::new_session_run_id(),
        }
    }

    /// The REST base this client talks to.
    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    fn journal_url(&self, workspace_id: &str, journal_date: &str) -> String {
        format!(
            "{}/workspaces/{}/loom/journals/{}",
            self.base_url, workspace_id, journal_date
        )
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

/// Map a non-success HTTP status to a short `"HTTP {code}"` reason carried by the typed error.
fn status_reason(status: u16, what: &str) -> String {
    format!("{what} returned HTTP {status}")
}

fn document_client_error_to_journal_error(
    error: crate::backend::knowledge_documents::KnowledgeDocumentsError,
    operation: &str,
) -> JournalError {
    use crate::backend::knowledge_documents::KnowledgeDocumentsError as Error;
    let msg = error.to_string();
    let refused = match &error {
        Error::SaveConflict { .. } => return JournalError::SaveConflict(msg),
        Error::BadRequest(_) | Error::Forbidden(_) | Error::NotFound(_) => true,
        // Login, timeout, too early and too many requests can be answered otherwise a moment later.
        Error::UnexpectedStatus { status, .. } => {
            (400..500).contains(status) && !matches!(*status, 401 | 408 | 425 | 429)
        }
        _ => false,
    };
    match operation {
        "save" if refused => JournalError::SaveRefused(msg),
        "load" => JournalError::DocLoadFailed(msg),
        "create" => JournalError::CreateFailed(msg),
        "save" => JournalError::SaveFailed(msg),
        _ => JournalError::OpenFailed(msg),
    }
}

fn parse_loaded_document(value: serde_json::Value) -> Result<RichDocumentBody, JournalError> {
    serde_json::from_value(value)
        .map_err(|e| JournalError::DocLoadFailed(format!("load body invalid: {e}")))
}

fn parse_created_document(value: serde_json::Value) -> Result<RichDocumentBody, JournalError> {
    serde_json::from_value(value)
        .map_err(|e| JournalError::CreateFailed(format!("create body invalid: {e}")))
}

impl JournalBackend for ReqwestJournalBackend {
    fn open_daily_journal<'a>(
        &'a self,
        workspace_id: &'a str,
        journal_date: &'a str,
    ) -> JournalFuture<'a, JournalBlock> {
        let url = self.journal_url(workspace_id, journal_date);
        let client = self.client.clone();
        let account = self.authenticated_context.clone();
        let date = journal_date.to_owned();
        Box::pin(async move {
            let response = handshake_backend_connection::AuthenticatedRequest::new(
                client.clone(),
                account,
                client.put(&url).timeout(std::time::Duration::from_secs(5)),
            )
            .send()
            .await
            .map_err(|e| JournalError::OpenTransient(format!("open {date} failed: {e}")))?;
            let status = response.status();
            if !status.is_success() {
                let reason = status_reason(status.as_u16(), "open daily journal");
                if matches!(status.as_u16(), 408 | 425 | 429 | 500..=599) {
                    return Err(JournalError::OpenTransient(reason));
                }
                return Err(JournalError::OpenFailed(reason));
            }
            let block: JournalBlock = response
                .json()
                .await
                .map_err(|e| JournalError::OpenFailed(format!("journal body invalid: {e}")))?;
            Ok(block)
        })
    }

    fn load_document<'a>(&'a self, document_id: &'a str) -> JournalFuture<'a, JournalDocLoad> {
        let client = self.document_client.clone();
        let headers = self.read_headers(document_id);
        let document_id = document_id.to_owned();
        Box::pin(async move {
            let parsed = client
                .load_document(&headers, &document_id)
                .await
                .map_err(|e| document_client_error_to_journal_error(e, "load"))?;
            Ok(JournalDocLoad {
                body: parse_loaded_document(parsed.document)?,
            })
        })
    }

    fn create_document<'a>(
        &'a self,
        workspace_id: &'a str,
        title: &'a str,
    ) -> JournalFuture<'a, JournalDocLoad> {
        let client = self.document_client.clone();
        let workspace_id = workspace_id.to_owned();
        let title = title.to_owned();
        let headers = self.write_headers("journal-create");
        Box::pin(async move {
            let body = crate::backend::knowledge_documents::CreateDocumentRequest {
                workspace_id,
                title,
                create_if_title_absent: true,
                content_json: Some(serde_json::Value::Null),
                schema_version: None,
                project_ref: None,
                folder_ref: None,
            };
            let parsed = client
                .create_document(&headers, &body)
                .await
                .map_err(|e| document_client_error_to_journal_error(e, "create"))?;
            Ok(JournalDocLoad {
                body: parse_created_document(parsed.document)?,
            })
        })
    }

    fn list_documents<'a>(
        &'a self,
        workspace_id: &'a str,
    ) -> JournalFuture<'a, Vec<NoteTitle>> {
        let client = self.document_client.clone();
        let headers = self.read_headers("journal-list");
        let workspace_id = workspace_id.to_owned();
        Box::pin(async move {
            client
                .list_documents(&headers, &workspace_id)
                .await
                .map_err(|e| document_client_error_to_journal_error(e, "load"))
                .map(|documents| documents.into_iter().map(note_title).collect())
        })
    }
}

/// The production save seam: `PUT /knowledge/documents/{id}/save` with `{ expected_version,
/// content_json }` (the VERIFIED `saveRichDocument` body, api.ts lines 3245-3263). Reuses the
/// consolidated knowledge-documents client so required `x-hsk-*` headers and the one conflict semantic
/// are not forked.
#[derive(Clone)]
pub struct ReqwestSaveSeam {
    client: crate::backend::knowledge_documents::KnowledgeDocumentsClient,
    base_url: String,
    session_run_id: String,
}

impl ReqwestSaveSeam {
    pub fn with_authenticated_context(
        mut self,
        context: Option<std::sync::Arc<crate::local_account::AuthenticatedContext>>,
    ) -> Self {
        self.client = self.client.with_optional_authenticated_context(context);
        self
    }

    /// Build a save seam against `base_url`.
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

    /// The production save seam against the hardcoded backend base URL.
    pub fn production() -> Self {
        Self {
            client: crate::backend::knowledge_documents::KnowledgeDocumentsClient::production(),
            base_url: crate::backend_client::BACKEND_BASE_URL.to_owned(),
            session_run_id: crate::rich_editor::save::save_manager::new_session_run_id(),
        }
    }

    /// The REST base this seam talks to.
    pub fn base_url(&self) -> &str {
        &self.base_url
    }
}

impl JournalSaveSeam for ReqwestSaveSeam {
    fn save<'a>(
        &'a self,
        document_id: &'a str,
        expected_version: u64,
        content_json: serde_json::Value,
    ) -> JournalFuture<'a, u64> {
        let client = self.client.clone();
        let headers = crate::backend::knowledge_documents::HskDocumentHeaders::for_operator(
            self.session_run_id.clone(),
            document_id,
        );
        let document_id = document_id.to_owned();
        Box::pin(async move {
            let body = crate::backend::knowledge_documents::SaveDocumentRequest {
                expected_version: i64::try_from(expected_version).unwrap_or(i64::MAX),
                content_json,
                crdt_document_id: None,
                crdt_snapshot_id: None,
                promotion_receipt_event_id: None,
            };
            let response = client
                .save_document(&headers, &document_id, &body)
                .await
                .map_err(|e| document_client_error_to_journal_error(e, "save"))?;
            let new_version = response
                .document
                .get("doc_version")
                .and_then(|x| x.as_u64())
                .unwrap_or(expected_version.saturating_add(1));
            Ok(new_version)
        })
    }
}

fn note_title(summary: crate::backend::knowledge_documents::RichDocumentSummary) -> NoteTitle {
    NoteTitle { rich_document_id: summary.rich_document_id, title: summary.title }
}

/// The daily notes of a workspace, read and written as the signed-in account.
pub fn production_with_account(
    workspace_id: impl Into<String>,
    runtime: tokio::runtime::Handle,
    base: &str,
    account: Option<std::sync::Arc<crate::local_account::AuthenticatedContext>>,
) -> JournalStore {
    JournalStore::connected(
        workspace_id,
        std::sync::Arc::new(ReqwestJournalBackend::new(base).with_authenticated_context(account.clone())),
        std::sync::Arc::new(ReqwestSaveSeam::new(base).with_authenticated_context(account)),
        runtime,
    )
}
