//! Completion: when to ask, whom to ask and what to offer.

use std::time::{Duration, Instant};

use lsp_types::Position;

use crate::symbols::{markdown_for_symbol, CodeSymbolNavProjection, SYMBOL_LOOKUP_LIMIT};
use crate::{CodeNavigation, LanguageServer, RequestIdentity};

/// The pause in typing before the editor asks by itself.
pub const COMPLETION_DEBOUNCE_MS: u64 = 200;

/// A shorter word matches too much of the code index.
const MIN_INDEX_PREFIX: usize = 2;

/// The completion-item kind icon, the native port of the React `completionKind` mapping
/// (`app/src/lib/monaco/code_intelligence.ts:106`). The completion popup renders [`CompletionKind::icon`]
/// before the label; nothing about the kind reaches the backend (it is purely presentational).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CompletionKind {
    Class,
    Enum,
    Field,
    Module,
    Variable,
    Function,
}

impl CompletionKind {
    /// Map a backend `symbol_kind` string to a kind, mirroring `completionKind` exactly (the default,
    /// like the React `default:`, is `Function`).
    pub fn from_symbol_kind(kind: &str) -> Self {
        match kind {
            "class" | "struct" => CompletionKind::Class,
            "enum" => CompletionKind::Enum,
            "field" | "property" => CompletionKind::Field,
            "module" | "namespace" => CompletionKind::Module,
            "variable" => CompletionKind::Variable,
            _ => CompletionKind::Function,
        }
    }

    /// A short glyph shown as the completion item's kind icon (a monospace-friendly single char so it
    /// aligns in the popup list — the native analog of Monaco's kind icon).
    pub fn icon(self) -> &'static str {
        match self {
            CompletionKind::Class => "C",
            CompletionKind::Enum => "E",
            CompletionKind::Field => "f",
            CompletionKind::Module => "M",
            CompletionKind::Variable => "v",
            CompletionKind::Function => "\u{0192}", // ƒ
        }
    }
}

/// One completion suggestion shown in the popup. Built from a [`CodeSymbolNavProjection`] exactly the
/// way the React provider maps a match to a Monaco `CompletionItem` (label = display_name, insertText =
/// display_name, detail = symbol_kind, documentation = `markdown_for_symbol`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompletionItem {
    /// The label shown in the list (the symbol's display name).
    pub label: String,
    /// The text inserted at the cursor when the item is accepted.
    pub insert_text: String,
    /// The kind icon/detail (the symbol kind).
    pub kind: CompletionKind,
    /// The raw kind string (the `detail` line in the popup).
    pub detail: String,
    /// The markdown documentation shown alongside (hover body / popup detail line).
    pub documentation: String,
    /// The symbol's entity id, so accepting/inspecting an item can resolve its definition.
    pub symbol_entity_id: String,
}

impl CompletionItem {
    /// Build a completion item from a symbol projection (the React `suggestions.map(...)` body).
    pub fn from_symbol(symbol: &CodeSymbolNavProjection) -> Self {
        Self {
            label: symbol.display_name.clone(),
            insert_text: symbol.display_name.clone(),
            kind: CompletionKind::from_symbol_kind(&symbol.symbol_kind),
            detail: symbol.symbol_kind.clone(),
            documentation: markdown_for_symbol(symbol, None),
            symbol_entity_id: symbol.symbol_entity_id.clone(),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Armed {
    /// A typed character asked for it. It waits for a pause, as long as the caret stays at the typed text.
    Automatic { cursor: usize },
    /// The person asked for it.
    Explicit,
}

/// When to ask for completions.
#[derive(Debug, Default)]
pub struct CompletionTrigger {
    armed: Option<Armed>,
    last_edit: Option<Instant>,
}

impl CompletionTrigger {
    pub fn edited(&mut self) {
        self.last_edit = Some(Instant::now());
    }

    /// Does not replace a request of the person.
    pub fn arm_automatic(&mut self, cursor: usize) {
        if self.armed != Some(Armed::Explicit) {
            self.armed = Some(Armed::Automatic { cursor });
        }
    }

    pub fn arm_explicit(&mut self) {
        self.armed = Some(Armed::Explicit);
    }

    pub fn is_automatic_at(&self, cursor: usize) -> bool {
        self.armed == Some(Armed::Automatic { cursor })
    }

    pub fn cancel_automatic(&mut self) {
        if matches!(self.armed, Some(Armed::Automatic { .. })) {
            self.armed = None;
        }
    }

    pub fn disarm(&mut self) {
        self.armed = None;
    }

    /// Whether to ask now, with the caret at `cursor`. Says so once.
    pub fn take_ready(&mut self, cursor: usize) -> bool {
        let ready = match self.armed {
            None => false,
            Some(Armed::Explicit) => true,
            Some(Armed::Automatic { cursor: at }) if at != cursor => {
                self.armed = None;
                false
            }
            Some(Armed::Automatic { .. }) => self
                .last_edit
                .is_none_or(|at| at.elapsed() >= Duration::from_millis(COMPLETION_DEBOUNCE_MS)),
        };
        if ready {
            self.armed = None;
        }
        ready
    }
}

/// What to offer, at the place where it was asked.
#[derive(Debug)]
pub struct CompletionReply<Anchor> {
    pub anchor: Anchor,
    pub items: Vec<CompletionItem>,
    /// What the code index answered, when it was asked.
    pub symbols: Option<Vec<CodeSymbolNavProjection>>,
}

/// Whether the code index can be asked for `prefix`.
pub fn index_can_complete(workspace_id: &str, prefix: &str) -> bool {
    !workspace_id.is_empty() && prefix.chars().count() >= MIN_INDEX_PREFIX
}

/// The language server comes first, also when `cached` symbols are at hand; the code index answers when it has
/// nothing.
pub async fn resolve<Anchor>(
    server: Option<&impl LanguageServer>,
    index: &impl CodeNavigation,
    request: &RequestIdentity,
    position: Position,
    cached: Option<Vec<CodeSymbolNavProjection>>,
    anchor: Anchor,
) -> CompletionReply<Anchor> {
    if let Some((server, uri)) = server.zip(request.document_uri.as_deref()) {
        let items = server.completion(uri, position).await;
        if !items.is_empty() {
            return CompletionReply {
                anchor,
                items,
                symbols: None,
            };
        }
    }
    let symbols = if !index_can_complete(&request.workspace_id, &request.query) {
        None
    } else if cached.is_some() {
        cached
    } else {
        let found = index
            .lookup_symbols(&request.workspace_id, &request.query, SYMBOL_LOOKUP_LIMIT)
            .await;
        Some(found.unwrap_or_default())
    };
    CompletionReply {
        anchor,
        items: symbols
            .iter()
            .flatten()
            .map(CompletionItem::from_symbol)
            .collect(),
        symbols,
    }
}
