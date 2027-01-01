//! Symbols and colours by meaning.

use lsp_types::{
    DocumentSymbol, DocumentSymbolResponse, Location, OneOf, Position, Range, SemanticTokens, SemanticTokensLegend,
    SymbolInformation, SymbolKind, Url, WorkspaceSymbolResponse,
};
use serde_json::json;

use crate::features::{join_all, read};
use crate::limits::time_limit;
use crate::LspClient;

/// A symbol of a document with what is inside it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Symbol {
    pub name: String,
    pub detail: Option<String>,
    pub kind: SymbolKind,
    /// All of it.
    pub range: Range,
    /// Its name.
    pub name_range: Range,
    pub children: Vec<Symbol>,
}

/// A symbol somewhere in a project.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectSymbol {
    pub name: String,
    pub kind: SymbolKind,
    /// What it is in.
    pub container: Option<String>,
    pub uri: Url,
    /// Some servers tell only the file.
    pub range: Option<Range>,
}

/// A piece of text and what it means, such as `variable` with `readonly`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SemanticToken {
    pub range: Range,
    pub kind: String,
    pub modifiers: Vec<String>,
}

impl LspClient {
    /// The symbols of a document, from the first server that has any.
    pub async fn document_symbols(&self, uri: &str) -> Vec<Symbol> {
        let params = json!({ "textDocument": { "uri": uri } });
        let work = self.ask_all::<DocumentSymbolResponse>(uri, "textDocument/documentSymbol", params);
        let answers = self.newest_only("symbols", uri, work).await;
        let mut all = answers.into_iter().map(|(_, answer)| match answer {
            DocumentSymbolResponse::Nested(symbols) => symbols.into_iter().map(nested).collect::<Vec<_>>(),
            DocumentSymbolResponse::Flat(symbols) => symbols.into_iter().map(flat).collect(),
        });
        all.find(|symbols| !symbols.is_empty()).unwrap_or_default()
    }

    /// Symbols whose name fits `query`, in the projects of all open documents.
    pub async fn project_symbols(&self, query: &str) -> Vec<ProjectSymbol> {
        let method = "workspace/symbol";
        let asked: Vec<_> = self
            .running()
            .into_iter()
            .filter(|(_, session)| session.offers(method).is_some())
            .map(|(_, session)| async move {
                let answer = session.connection.request(method, json!({ "query": query }), time_limit(method)).await;
                read::<Option<WorkspaceSymbolResponse>>(answer.ok()?).ok().flatten()
            })
            .collect();
        let mut all: Vec<ProjectSymbol> = Vec::new();
        for answer in join_all(asked).await.into_iter().flatten() {
            let symbols: Vec<ProjectSymbol> = match answer {
                WorkspaceSymbolResponse::Flat(symbols) => symbols.into_iter().map(from_information).collect(),
                WorkspaceSymbolResponse::Nested(symbols) => symbols
                    .into_iter()
                    .map(|symbol| {
                        let (uri, range) = match symbol.location {
                            OneOf::Left(Location { uri, range }) => (uri, Some(range)),
                            OneOf::Right(file) => (file.uri, None),
                        };
                        let (name, kind, container) = (symbol.name, symbol.kind, symbol.container_name);
                        ProjectSymbol { name, kind, container, uri, range }
                    })
                    .collect(),
            };
            for mut symbol in symbols {
                symbol.uri = self.shared.documents.spelling(&symbol.uri);
                if !all.contains(&symbol) {
                    all.push(symbol);
                }
            }
        }
        all
    }

    /// The colours by meaning of a document, or only of `range` when the server can do that. They lie over the colours
    /// of the grammar. From the first server that has any.
    pub async fn semantic_tokens(&self, uri: &str, range: Option<Range>) -> Vec<SemanticToken> {
        let work = async {
            for ready in self.ready(uri, "textDocument/semanticTokens") {
                let options = ready.session.offers("textDocument/semanticTokens").unwrap_or_default();
                let Ok(legend) = read::<SemanticTokensLegend>(options["legend"].clone()) else { continue };
                let offers = |way: &str| !options[way].is_null() && options[way] != json!(false);
                let document = json!({ "uri": uri });
                let (method, params) = match range.filter(|_| offers("range")) {
                    Some(range) => {
                        ("textDocument/semanticTokens/range", json!({ "textDocument": document, "range": range }))
                    }
                    None if offers("full") => {
                        ("textDocument/semanticTokens/full", json!({ "textDocument": document }))
                    }
                    None => continue,
                };
                let answer = ready.request(method, params).await.and_then(read::<Option<SemanticTokens>>);
                let Ok(Some(tokens)) = answer else { continue };
                if !tokens.data.is_empty() {
                    return if self.is_current(&ready) { decode(&tokens, &legend) } else { Vec::new() };
                }
            }
            Vec::new()
        };
        self.newest_only("colours", uri, work).await
    }
}

/// Each token is given relative to the one before it, with its kind and modifiers as numbers.
fn decode(tokens: &SemanticTokens, legend: &SemanticTokensLegend) -> Vec<SemanticToken> {
    let mut at = Position::default();
    let mut all = Vec::with_capacity(tokens.data.len());
    for token in &tokens.data {
        if token.delta_line > 0 {
            at = Position::new(at.line.saturating_add(token.delta_line), token.delta_start);
        } else {
            at.character = at.character.saturating_add(token.delta_start);
        }
        let Some(kind) = legend.token_types.get(token.token_type as usize) else { continue };
        let modifiers = legend.token_modifiers.iter().take(32).enumerate();
        let modifiers = modifiers.filter(|(bit, _)| token.token_modifiers_bitset & (1 << bit) != 0);
        all.push(SemanticToken {
            range: Range::new(at, Position::new(at.line, at.character.saturating_add(token.length))),
            kind: kind.as_str().to_owned(),
            modifiers: modifiers.map(|(_, modifier)| modifier.as_str().to_owned()).collect(),
        });
    }
    all
}

fn nested(symbol: DocumentSymbol) -> Symbol {
    Symbol {
        name: symbol.name,
        detail: symbol.detail,
        kind: symbol.kind,
        range: symbol.range,
        name_range: symbol.selection_range,
        children: symbol.children.unwrap_or_default().into_iter().map(nested).collect(),
    }
}

fn flat(symbol: SymbolInformation) -> Symbol {
    Symbol {
        name: symbol.name,
        detail: symbol.container_name,
        kind: symbol.kind,
        range: symbol.location.range,
        name_range: symbol.location.range,
        children: Vec::new(),
    }
}

fn from_information(symbol: SymbolInformation) -> ProjectSymbol {
    ProjectSymbol {
        name: symbol.name,
        kind: symbol.kind,
        container: symbol.container_name,
        uri: symbol.location.uri,
        range: Some(symbol.location.range),
    }
}
