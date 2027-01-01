//! The running server as the editor's source of code intelligence.

use handshake_code_editor_intelligence::completion::{CompletionItem, CompletionKind};
use handshake_code_editor_intelligence::locations::CodeNavigationLocation;
use handshake_code_editor_intelligence::LanguageServer;
use handshake_code_editor_panels_model::path_from_lsp_uri;
use lsp_types::{Location, Position, SignatureHelp};

use crate::{LspClient, LspCompletionItem};

impl LanguageServer for LspClient {
    async fn completion(&self, uri: &str, position: Position) -> Vec<CompletionItem> {
        let items = self.completion_after_sync(uri, position).await;
        items.into_iter().map(completion_item).collect()
    }

    async fn hover(&self, uri: &str, position: Position) -> Option<String> {
        Some(self.hover_after_sync(uri, position).await?.value)
    }

    async fn definition(&self, uri: &str, position: Position) -> Option<CodeNavigationLocation> {
        self.goto_definition_after_sync(uri, position)
            .await
            .map(navigation_location)
    }

    async fn references(&self, uri: &str, position: Position) -> Vec<CodeNavigationLocation> {
        let locations = self.references_after_sync(uri, position).await;
        locations.into_iter().map(navigation_location).collect()
    }

    async fn signature_help(&self, uri: &str, position: Position) -> Option<SignatureHelp> {
        self.signature_help(uri, position).await
    }
}

fn completion_item(item: LspCompletionItem) -> CompletionItem {
    // The numbers are `CompletionItemKind` of the protocol.
    let kind = match item.kind {
        Some(7 | 8 | 22) => CompletionKind::Class,
        Some(13 | 20) => CompletionKind::Enum,
        Some(5 | 10) => CompletionKind::Field,
        Some(9 | 17 | 19) => CompletionKind::Module,
        Some(6 | 11 | 12 | 21) => CompletionKind::Variable,
        _ => CompletionKind::Function,
    };
    let detail = item.detail.unwrap_or_else(|| "LSP".to_owned());
    CompletionItem {
        label: item.label,
        insert_text: item.insert_text,
        kind,
        documentation: detail.clone(),
        detail,
        symbol_entity_id: String::new(),
    }
}

fn navigation_location(location: Location) -> CodeNavigationLocation {
    CodeNavigationLocation {
        path: path_from_lsp_uri(&location.uri).map(|path| path.to_string_lossy().into_owned()),
        uri: location.uri.to_string(),
        range: location.range,
    }
}
