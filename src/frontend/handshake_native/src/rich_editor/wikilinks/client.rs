//! The HTTP transport of the link backend.

use std::time::Duration;

pub use handshake_rich_editor_links::client::*;

/// The production [`WikilinkBackend`]: a thin wrapper over a `reqwest::Client` against the verified
/// backend endpoints, mapping HTTP status to the typed [`WikilinkError`] vocabulary. REUSES the
/// existing reqwest 0.12 + rustls stack from `backend_client` — NO new HTTP crate. Read-only; no
/// backend code is touched.
#[derive(Clone)]
pub struct ReqwestWikilinkBackend {
    client: reqwest::Client,
    authenticated_context: Option<std::sync::Arc<crate::local_account::AuthenticatedContext>>,
    base_url: String,
}

impl ReqwestWikilinkBackend {
    pub fn with_authenticated_context(
        mut self,
        context: Option<std::sync::Arc<crate::local_account::AuthenticatedContext>>,
    ) -> Self {
        self.authenticated_context = context;
        self
    }

    /// Build a backend client against `base_url` (e.g. `backend_client::BACKEND_BASE_URL`).
    pub fn new(base_url: impl Into<String>) -> Self {
        Self {
            authenticated_context: None,
            client: handshake_backend_connection::shared_client(),
            base_url: base_url.into(),
        }
    }

    /// The production client against the hardcoded backend base URL.
    pub fn production() -> Self {
        Self::new(crate::backend_client::BACKEND_BASE_URL)
    }

    /// The REST base this client talks to.
    pub fn base_url(&self) -> &str {
        &self.base_url
    }
}

/// Map a non-success HTTP status to the typed [`WikilinkError`] (shared by all three bindings).
fn map_status(status: u16, what: &str) -> WikilinkError {
    match status {
        404 => WikilinkError::NotFound(what.to_owned()),
        401 | 403 => WikilinkError::Forbidden(format!("{what} (HTTP {status})")),
        _ => WikilinkError::ServerError(format!("{what} returned HTTP {status}")),
    }
}

impl WikilinkBackend for ReqwestWikilinkBackend {
    fn search<'a>(
        &'a self,
        workspace_id: &'a str,
        query: &'a str,
        limit: usize,
    ) -> WikilinkFuture<'a, Vec<WikilinkResult>> {
        let url = format!(
            "{}/workspaces/{}/loom/search-v2",
            self.base_url, workspace_id
        );
        let client = self.client.clone();
        let account = self.authenticated_context.clone();
        let query = query.to_owned();
        let ws_empty = workspace_id.trim().is_empty();
        Box::pin(async move {
            if ws_empty {
                return Err(WikilinkError::NoWorkspace);
            }
            let body = serde_json::json!({
                "query": query,
                "tag_ids": [],
                "graph_boost": 0,
                "limit": limit,
                "offset": 0,
            });
            let response = handshake_backend_connection::AuthenticatedRequest::new(
                client.clone(),
                account,
                client.post(&url).json(&body),
            )
            .send()
            .await
            .map_err(|e| WikilinkError::NetworkError(format!("loom search failed: {e}")))?;
            let status = response.status();
            if !status.is_success() {
                return Err(map_status(status.as_u16(), "loom search-v2"));
            }
            let parsed: LoomSearchV2Response = response.json().await.map_err(|e| {
                WikilinkError::ServerError(format!("loom search body invalid: {e}"))
            })?;
            Ok(parsed
                .hits
                .into_iter()
                .map(WikilinkResult::from_hit)
                .collect())
        })
    }

    fn resolve_transclusion<'a>(
        &'a self,
        workspace_id: &'a str,
        ref_value: &'a str,
    ) -> WikilinkFuture<'a, LoomBlockTransclusion> {
        let url = format!(
            "{}/workspaces/{}/loom/blocks/{}/transclusion",
            self.base_url, workspace_id, ref_value
        );
        let client = self.client.clone();
        let account = self.authenticated_context.clone();
        let ws_empty = workspace_id.trim().is_empty();
        let ref_value = ref_value.to_owned();
        Box::pin(async move {
            if ws_empty {
                return Err(WikilinkError::NoWorkspace);
            }
            let response = handshake_backend_connection::AuthenticatedRequest::new(
                client.clone(),
                account,
                client.get(&url),
            )
            .send()
            .await
            .map_err(|e| WikilinkError::NetworkError(format!("transclusion fetch failed: {e}")))?;
            let status = response.status();
            if !status.is_success() {
                return Err(map_status(
                    status.as_u16(),
                    &format!("transclusion '{ref_value}'"),
                ));
            }
            let parsed: LoomBlockTransclusion = response.json().await.map_err(|e| {
                WikilinkError::ServerError(format!("transclusion body invalid: {e}"))
            })?;
            Ok(parsed)
        })
    }

    fn list_backlinks<'a>(&'a self, document_id: &'a str) -> WikilinkFuture<'a, BacklinksResponse> {
        let url = format!(
            "{}/knowledge/documents/{}/backlinks",
            self.base_url, document_id
        );
        let client = self.client.clone();
        let account = self.authenticated_context.clone();
        let document_id = document_id.to_owned();
        Box::pin(async move {
            // HBR-INT-009 Tier 2/3: backlinks are a bounded backend operation. The shared watchdog
            // emits a typed StalledOperation after the progress-gap deadline, and that same event
            // enters the process-global diagnostic ring consumed by Palmistry. The RAII handle
            // completes on every success/error/404 return below.
            let _operation_handle = crate::diagnostics::register_backend_operation();
            let response = handshake_backend_connection::AuthenticatedRequest::new(
                client.clone(),
                account,
                client
                    .get(&url)
                    .header(
                        crate::backend_client::HSK_HEADER_ACTOR_ID,
                        crate::backend_client::DOC_ACTOR_ID,
                    )
                    .header(
                        crate::backend_client::HSK_HEADER_KERNEL_TASK_RUN_ID,
                        format!("native-editor-backlinks-{document_id}"),
                    )
                    .header(
                        crate::backend_client::HSK_HEADER_SESSION_RUN_ID,
                        format!("native-editor-wikilinks-{}", std::process::id()),
                    )
                    .timeout(Duration::from_secs(5)),
            )
            .send()
            .await
            .map_err(|e| WikilinkError::NetworkError(format!("backlinks fetch failed: {e}")))?;
            let status = response.status();
            // A missing/new document has no inbound edges. Treat that read shape as the same empty
            // projection as a 200 with `backlinks: []`; the panel must never turn an empty backlink
            // set into an error banner. Other endpoints retain the typed 404 mapping above.
            if status.as_u16() == 404 {
                return Ok(BacklinksResponse {
                    source_document_id: document_id,
                    backlinks: Vec::new(),
                });
            }
            if !status.is_success() {
                return Err(map_status(
                    status.as_u16(),
                    &format!("backlinks for '{document_id}'"),
                ));
            }
            let parsed: BacklinksResponse = response
                .json()
                .await
                .map_err(|e| WikilinkError::ServerError(format!("backlinks body invalid: {e}")))?;
            Ok(parsed)
        })
    }
}
