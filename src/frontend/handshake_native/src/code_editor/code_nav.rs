//! The code index of the backend over HTTP, behind [`CodeNavigation`].
//!
//! Requests go through [`code_nav_get_authenticated`], the transport of the other backend clients. What the
//! answers mean is in `handshake_code_editor_intelligence`.

use crate::backend_client::{code_nav_get_authenticated, BACKEND_BASE_URL};
use crate::error::AppError;
use crate::interop::cross_ref::{find_code_ref_notes_with, CrossRefError, FindNotesSearch, NoteRef};

pub use handshake_code_editor_intelligence::completion::{CompletionItem, CompletionKind};
pub use handshake_code_editor_intelligence::symbols::*;
use handshake_code_editor_intelligence::notes::LookupFailure;
use handshake_code_editor_intelligence::{CodeNavigation, NoteSearch};

/// The native code-navigation client. Wraps the four read-only backend code-nav routes through the
/// reused [`crate::backend_client`] transport, returning typed projections. Cheaply cloneable (it
/// holds only a base-URL string); the caller spawns its `async fn`s on the app's tokio runtime and
/// drains the result into a delivery cell (HBR-QUIET).
#[derive(Debug, Clone)]
pub struct CodeNavClient {
    base_url: String,
    authenticated_context: Option<std::sync::Arc<crate::local_account::AuthenticatedContext>>,
}

impl Default for CodeNavClient {
    fn default() -> Self {
        Self::production()
    }
}

impl CodeNavClient {
    /// Build a client against an explicit `base_url` (for tests pointing at a live backend).
    pub fn new(base_url: impl Into<String>) -> Self {
        Self {
            authenticated_context: None,
            base_url: base_url.into(),
        }
    }

    pub fn with_authenticated_context(
        mut self,
        context: Option<std::sync::Arc<crate::local_account::AuthenticatedContext>>,
    ) -> Self {
        self.authenticated_context = context;
        self
    }

    pub fn find_notes_backend(
        &self,
    ) -> std::sync::Arc<dyn crate::interop::cross_ref::FindNotesSearch> {
        std::sync::Arc::new(
            crate::interop::cross_ref::FindNotesHttp::new(self.base_url.clone())
                .with_authenticated_context(self.authenticated_context.clone()),
        )
    }

    /// The production client against the hardcoded backend base URL.
    pub fn production() -> Self {
        Self::new(BACKEND_BASE_URL)
    }

    /// The base URL this client targets (for diagnostics / tests).
    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    /// `GET /knowledge/code/symbols?workspace_id=&prefix=&limit=` — the completion + hover lookup. Ports
    /// `lookupCodeSymbols` (`api.ts:2158`). Returns the matched projections (possibly empty). A backend
    /// error (down / non-2xx / parse) is returned as [`AppError`] so the caller degrades gracefully
    /// (empty completion) rather than panicking.
    pub async fn lookup_symbols(
        &self,
        workspace_id: &str,
        prefix: &str,
        limit: usize,
    ) -> Result<Vec<CodeSymbolNavProjection>, AppError> {
        let url = format!("{}/knowledge/code/symbols", self.base_url);
        let query = vec![
            ("workspace_id".to_owned(), workspace_id.to_owned()),
            ("prefix".to_owned(), prefix.to_owned()),
            ("limit".to_owned(), limit.to_string()),
        ];
        let v = code_nav_get_authenticated(
            &url,
            &query,
            &format!("lookup-{workspace_id}"),
            self.authenticated_context.clone(),
        )
        .await?;
        let parsed: CodeSymbolLookupResponse =
            serde_json::from_value(v).map_err(|e| AppError::Parse(e.to_string()))?;
        Ok(parsed.matches)
    }

    /// `GET /knowledge/code/symbols?workspace_id=&name=&path=&limit=` — exact symbol lookup for
    /// hand-authored `[[code:path#Symbol]]` refs. This reuses the same backend lookup route as
    /// completion, but binds the optional `name` + `path` filters the backend already exposes.
    pub async fn lookup_symbols_by_name_path(
        &self,
        workspace_id: &str,
        name: &str,
        path: &str,
        limit: usize,
    ) -> Result<Vec<CodeSymbolNavProjection>, AppError> {
        let url = format!("{}/knowledge/code/symbols", self.base_url);
        let query = vec![
            ("workspace_id".to_owned(), workspace_id.to_owned()),
            ("name".to_owned(), name.to_owned()),
            ("path".to_owned(), path.to_owned()),
            ("limit".to_owned(), limit.to_string()),
        ];
        let v = code_nav_get_authenticated(
            &url,
            &query,
            &format!("lookup-path-{workspace_id}"),
            self.authenticated_context.clone(),
        )
        .await?;
        let parsed: CodeSymbolLookupResponse =
            serde_json::from_value(v).map_err(|e| AppError::Parse(e.to_string()))?;
        Ok(parsed.matches)
    }

    /// `GET /knowledge/code/symbols/:entity_id` — one symbol's definition + staleness. Ports
    /// `getCodeSymbol` (`api.ts:2152`). Returns `None` when the symbol is absent / the backend errors
    /// (graceful: hover shows nothing rather than crashing).
    pub async fn get_symbol(&self, entity_id: &str) -> Result<CodeSymbolResponse, AppError> {
        let url = format!(
            "{}/knowledge/code/symbols/{}",
            self.base_url,
            urlencode(entity_id)
        );
        let v = code_nav_get_authenticated(
            &url,
            &[],
            &format!("symbol-{entity_id}"),
            self.authenticated_context.clone(),
        )
        .await?;
        serde_json::from_value(v).map_err(|e| AppError::Parse(e.to_string()))
    }

    /// `GET /knowledge/code/symbols/:entity_id/references` — callers + callees. Ports
    /// `getCodeSymbolReferences` (`api.ts:2169`).
    pub async fn get_references(
        &self,
        entity_id: &str,
    ) -> Result<CodeSymbolReferencesResponse, AppError> {
        let url = format!(
            "{}/knowledge/code/symbols/{}/references",
            self.base_url,
            urlencode(entity_id)
        );
        let v = code_nav_get_authenticated(
            &url,
            &[],
            &format!("references-{entity_id}"),
            self.authenticated_context.clone(),
        )
        .await?;
        serde_json::from_value(v).map_err(|e| AppError::Parse(e.to_string()))
    }

    /// `GET /knowledge/code/files/:path/lens?workspace_id=&content_hash=&parser_version=` — the file
    /// lens (per-symbol docs). Ports `getCodeFileLens` (`api.ts:2175`).
    pub async fn get_file_lens(
        &self,
        workspace_id: &str,
        path: &str,
        content_hash: &str,
        parser_version: &str,
    ) -> Result<CodeFileLensResponse, AppError> {
        let url = format!(
            "{}/knowledge/code/files/{}/lens",
            self.base_url,
            urlencode(path)
        );
        let query = vec![
            ("workspace_id".to_owned(), workspace_id.to_owned()),
            ("content_hash".to_owned(), content_hash.to_owned()),
            ("parser_version".to_owned(), parser_version.to_owned()),
        ];
        let v = code_nav_get_authenticated(
            &url,
            &query,
            &format!("lens-{workspace_id}"),
            self.authenticated_context.clone(),
        )
        .await?;
        serde_json::from_value(v).map_err(|e| AppError::Parse(e.to_string()))
    }
}

impl CodeNavigation for CodeNavClient {
    type Error = AppError;

    async fn lookup_symbols(
        &self,
        workspace_id: &str,
        prefix: &str,
        limit: usize,
    ) -> Result<Vec<CodeSymbolNavProjection>, AppError> {
        self.lookup_symbols(workspace_id, prefix, limit).await
    }

    async fn symbol(&self, entity_id: &str) -> Result<CodeSymbolNavProjection, AppError> {
        Ok(self.get_symbol(entity_id).await?.symbol)
    }

    async fn references(&self, entity_id: &str) -> Result<CodeSymbolReferencesResponse, AppError> {
        self.get_references(entity_id).await
    }

    async fn file_lens(
        &self,
        workspace_id: &str,
        path: &str,
        content_hash: &str,
        parser_version: &str,
    ) -> Result<CodeFileLensResponse, AppError> {
        self.get_file_lens(workspace_id, path, content_hash, parser_version)
            .await
    }
}

/// The notes of the workspace, searched through the backend.
pub(crate) struct CodeRefNotes(pub std::sync::Arc<dyn FindNotesSearch>);

impl NoteSearch for CodeRefNotes {
    type Note = NoteRef;
    type Error = CrossRefError;

    async fn notes_for(
        &self,
        symbol: &CodeSymbolNavProjection,
        workspace_id: &str,
    ) -> Result<Vec<NoteRef>, CrossRefError> {
        find_code_ref_notes_with(
            self.0.as_ref(),
            &symbol.symbol_entity_id,
            &symbol.symbol_key,
            workspace_id,
        )
        .await
    }
}

impl From<LookupFailure> for CrossRefError {
    fn from(failure: LookupFailure) -> Self {
        match failure {
            LookupFailure::Backend(reason) => Self::Backend(reason),
            LookupFailure::NotFound(reason) => Self::NotFound(reason),
        }
    }
}

/// Minimal percent-encoding for a path segment (the chars that would break a URL path/query). The
/// backend route matches `:entity_id` / `:path` as a single segment; symbol ids are slug-like but a
/// path may contain `/`, which must be encoded so it stays one segment. Keeps the dependency surface
/// small (no `urlencoding` crate) since only a handful of chars matter here.
fn urlencode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char)
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}
