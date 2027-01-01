//! Hover: when to ask about the word at the caret and what to show.

use std::time::{Duration, Instant};

use lsp_types::Position;

use crate::locations::{location_of_symbol, CodeNavigationLocation};
use crate::symbols::{
    markdown_for_symbol, preferred_symbol_for_identifier_in_file, symbol_file_path,
    CodeSymbolNavProjection,
};
use crate::{CodeNavigation, LanguageServer, RequestIdentity, Sender};

/// How long the caret rests before the editor asks.
pub const HOVER_DWELL_MS: u64 = 500;

/// Says once per place that the caret rested there.
#[derive(Debug, Default)]
pub struct HoverDwell {
    resting: Option<(usize, Instant, bool)>,
}

impl HoverDwell {
    pub fn rested(&mut self, cursor: usize) -> bool {
        match &mut self.resting {
            Some((at, since, said)) if *at == cursor => {
                let now = !*said && since.elapsed() >= Duration::from_millis(HOVER_DWELL_MS);
                *said |= now;
                now
            }
            _ => {
                self.resting = Some((cursor, Instant::now(), false));
                false
            }
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct HoverState<Anchor> {
    pub markdown: String,
    pub display_name: String,
    /// Where it was asked.
    pub anchor: Anchor,
    pub definition_target: Option<CodeNavigationLocation>,
}

#[derive(Debug)]
pub struct HoverReply<Anchor> {
    pub hover: Option<HoverState<Anchor>>,
    /// What the code index answered, when it was asked.
    pub symbols: Option<Vec<CodeSymbolNavProjection>>,
}

/// The language server comes first; the code index answers when it has nothing. The text of the server is sent
/// at once and again with the definition, so a slow definition does not hold it back.
pub async fn resolve<Anchor: Clone>(
    server: Option<&impl LanguageServer>,
    index: &impl CodeNavigation,
    request: RequestIdentity,
    position: Position,
    anchor: Anchor,
    current_file_path: &str,
    replies: Sender<HoverReply<Anchor>>,
) {
    if let Some((server, uri)) = server.zip(request.document_uri.as_deref()) {
        if let Some(markdown) = server.hover(uri, position).await {
            let mut hover = HoverState {
                markdown,
                display_name: request.query.clone(),
                anchor,
                definition_target: None,
            };
            let reply = |hover| HoverReply {
                hover: Some(hover),
                symbols: None,
            };
            replies.send(request.clone(), reply(hover.clone()));
            hover.definition_target = server.definition(uri, position).await;
            if hover.definition_target.is_some() {
                replies.send(request, reply(hover));
            }
            return;
        }
    }
    let reply = if request.workspace_id.is_empty() {
        HoverReply {
            hover: None,
            symbols: None,
        }
    } else {
        from_index(index, &request, anchor, current_file_path).await
    };
    replies.send(request, reply);
}

async fn from_index<Anchor>(
    index: &impl CodeNavigation,
    request: &RequestIdentity,
    anchor: Anchor,
    current_file_path: &str,
) -> HoverReply<Anchor> {
    let symbols = index
        .lookup_symbols(&request.workspace_id, &request.query, 5)
        .await
        .unwrap_or_default();
    let found =
        preferred_symbol_for_identifier_in_file(symbols.clone(), &request.query, current_file_path);
    let hover = match found {
        Some(found) => {
            let full = if found.symbol_entity_id.is_empty() {
                None
            } else {
                index.symbol(&found.symbol_entity_id).await.ok()
            };
            let symbol = full
                .filter(|full| !full.symbol_entity_id.is_empty() || !full.display_name.is_empty())
                .unwrap_or(found);
            let doc = documentation(index, &request.workspace_id, &symbol).await;
            Some(HoverState {
                markdown: markdown_for_symbol(&symbol, doc.as_deref()),
                display_name: symbol.display_name.clone(),
                anchor,
                definition_target: location_of_symbol(&symbol, current_file_path),
            })
        }
        None => None,
    };
    HoverReply {
        hover,
        symbols: Some(symbols),
    }
}

async fn documentation(
    index: &impl CodeNavigation,
    workspace_id: &str,
    symbol: &CodeSymbolNavProjection,
) -> Option<String> {
    let path = symbol_file_path(&symbol.symbol_key)?;
    let indexed = symbol.staleness.as_ref()?;
    let hash = indexed.indexed_content_hash.as_deref()?;
    let parser_version = indexed.indexed_parser_version.as_deref()?;
    let lens = index
        .file_lens(workspace_id, &path, hash, parser_version)
        .await
        .ok()?;
    lens.entries
        .into_iter()
        .find(|entry| entry.symbol_entity_id == symbol.symbol_entity_id)?
        .doc
}
