use std::fmt::Display;
use std::future::Future;

use lsp_types::{Position, SignatureHelp};

use crate::completion::CompletionItem;
use crate::locations::CodeNavigationLocation;
use crate::notes::LookupFailure;
use crate::symbols::{CodeFileLensResponse, CodeSymbolNavProjection, CodeSymbolReferencesResponse};

/// Answers for the document as it was last sent to the server; nothing when the server cannot answer.
pub trait LanguageServer: Send + Sync + 'static {
    fn completion(
        &self,
        uri: &str,
        position: Position,
    ) -> impl Future<Output = Vec<CompletionItem>> + Send;

    /// The text of the hover.
    fn hover(&self, uri: &str, position: Position) -> impl Future<Output = Option<String>> + Send;

    fn definition(
        &self,
        uri: &str,
        position: Position,
    ) -> impl Future<Output = Option<CodeNavigationLocation>> + Send;

    fn references(
        &self,
        uri: &str,
        position: Position,
    ) -> impl Future<Output = Vec<CodeNavigationLocation>> + Send;

    fn signature_help(
        &self,
        uri: &str,
        position: Position,
    ) -> impl Future<Output = Option<SignatureHelp>> + Send;
}

/// The code index.
pub trait CodeNavigation: Clone + Send + Sync + 'static {
    type Error: Display + Send;

    /// Symbols whose name begins with `prefix`.
    fn lookup_symbols(
        &self,
        workspace_id: &str,
        prefix: &str,
        limit: usize,
    ) -> impl Future<Output = Result<Vec<CodeSymbolNavProjection>, Self::Error>> + Send;

    fn symbol(
        &self,
        entity_id: &str,
    ) -> impl Future<Output = Result<CodeSymbolNavProjection, Self::Error>> + Send;

    fn references(
        &self,
        entity_id: &str,
    ) -> impl Future<Output = Result<CodeSymbolReferencesResponse, Self::Error>> + Send;

    fn file_lens(
        &self,
        workspace_id: &str,
        path: &str,
        content_hash: &str,
        parser_version: &str,
    ) -> impl Future<Output = Result<CodeFileLensResponse, Self::Error>> + Send;
}

/// Finds the notes that link to a symbol.
pub trait NoteSearch: Send + Sync + 'static {
    type Note: Clone + Send + 'static;
    type Error: Clone + From<LookupFailure> + Send + 'static;

    fn notes_for(
        &self,
        symbol: &CodeSymbolNavProjection,
        workspace_id: &str,
    ) -> impl Future<Output = Result<Vec<Self::Note>, Self::Error>> + Send;
}
