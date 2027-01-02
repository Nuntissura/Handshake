//! The symbols of a file, as rows of a tree that move along with the text.

use std::ops::Range;
use std::rc::Rc;
use std::sync::{Arc, Weak};

use handshake_code_editor_language_server::Symbol;
use handshake_code_language::{range, Languages};
use handshake_text_view_session::{Edit, Icon, TextBuffer, TextDocument};
use lsp_types::SymbolKind;

use crate::ask::Ask;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Entry {
    pub name: String,
    pub detail: String,
    pub icon: Icon,
    /// The kind in words.
    pub kind: &'static str,
    pub level: u8,
    /// All of it, and its name, in bytes.
    pub range: Range<usize>,
    pub at: Range<usize>,
}

/// Brings places of an older text to where they are now. `false`: the text is another one.
pub fn follow(document: &TextDocument, revision: &mut u64, mut edited: impl FnMut(&Edit)) -> bool {
    if document.revision() == *revision {
        return true;
    }
    let Some(changes) = document.changes_since(*revision) else { return false };
    for change in changes {
        change.edits.iter().for_each(&mut edited);
        *revision = change.revision;
    }
    true
}

pub(crate) fn kind(kind: SymbolKind) -> (Icon, &'static str) {
    match kind {
        SymbolKind::FILE => (Icon::File, "file"),
        SymbolKind::MODULE => (Icon::Module, "module"),
        SymbolKind::NAMESPACE => (Icon::Module, "namespace"),
        SymbolKind::PACKAGE => (Icon::Module, "package"),
        SymbolKind::CLASS => (Icon::Class, "class"),
        SymbolKind::METHOD => (Icon::Function, "method"),
        SymbolKind::PROPERTY => (Icon::Field, "property"),
        SymbolKind::FIELD => (Icon::Field, "field"),
        SymbolKind::CONSTRUCTOR => (Icon::Function, "constructor"),
        SymbolKind::ENUM => (Icon::Enum, "enum"),
        SymbolKind::INTERFACE => (Icon::Interface, "interface"),
        SymbolKind::FUNCTION => (Icon::Function, "function"),
        SymbolKind::VARIABLE => (Icon::Variable, "variable"),
        SymbolKind::CONSTANT => (Icon::Constant, "constant"),
        SymbolKind::STRING => (Icon::Constant, "string"),
        SymbolKind::NUMBER => (Icon::Constant, "number"),
        SymbolKind::BOOLEAN => (Icon::Constant, "boolean"),
        SymbolKind::ARRAY => (Icon::Field, "array"),
        SymbolKind::OBJECT => (Icon::Struct, "object"),
        SymbolKind::KEY => (Icon::Field, "key"),
        SymbolKind::NULL => (Icon::Constant, "null"),
        SymbolKind::ENUM_MEMBER => (Icon::Enum, "enum member"),
        SymbolKind::STRUCT => (Icon::Struct, "struct"),
        SymbolKind::EVENT => (Icon::Field, "event"),
        SymbolKind::OPERATOR => (Icon::Function, "operator"),
        SymbolKind::TYPE_PARAMETER => (Icon::Class, "type parameter"),
        _ => (Icon::Other, "symbol"),
    }
}

fn flatten(symbols: Vec<Symbol>, level: u8, text: &TextBuffer, rows: &mut Vec<Entry>) {
    for symbol in symbols {
        let (icon, words) = kind(symbol.kind);
        rows.push(Entry {
            name: symbol.name,
            detail: symbol.detail.unwrap_or_default(),
            icon,
            kind: words,
            level,
            range: range(text, symbol.range),
            at: range(text, symbol.name_range),
        });
        flatten(symbol.children, level.saturating_add(1), text, rows);
    }
}

struct Outline {
    document: Weak<TextDocument>,
    /// Of the text that the rows are in, and of the one that the server was asked about.
    revision: u64,
    asked: Option<u64>,
    /// How often servers had said that what they told may be old.
    refreshes: u64,
    rows: Rc<Vec<Entry>>,
    ask: Ask<(u64, Vec<Symbol>)>,
}

/// Of the files that were looked at, as long as they are open.
#[derive(Default)]
pub(crate) struct Outlines(Vec<Outline>);

impl Outlines {
    /// The symbols as far as they are known. Asks the server when the text is another one than it was asked about.
    pub fn of(&mut self, languages: &Languages, document: &Arc<TextDocument>) -> Rc<Vec<Entry>> {
        self.0.retain(|outline| outline.document.strong_count() > 0);
        let known = self.0.iter().position(|outline| outline.document.as_ptr() == Arc::as_ptr(document));
        let at = known.unwrap_or_else(|| {
            self.0.push(Outline {
                document: Arc::downgrade(document),
                revision: document.revision(),
                asked: None,
                refreshes: 0,
                rows: Rc::default(),
                ask: Ask::default(),
            });
            self.0.len() - 1
        });
        let outline = &mut self.0[at];
        let (text, revision) = document.text();
        if let Some((answered, symbols)) = outline.ask.take() {
            if answered == revision {
                let mut rows = Vec::new();
                flatten(symbols, 0, &text, &mut rows);
                (outline.rows, outline.revision) = (Rc::new(rows), revision);
            } else {
                outline.asked = None;
            }
        }
        if outline.revision != revision {
            let mut rows = (*outline.rows).clone();
            let known = follow(document, &mut outline.revision, |edit| {
                for row in &mut rows {
                    row.range = edit.moved(&row.range);
                    row.at = edit.moved(&row.at);
                }
            });
            outline.rows = Rc::new(if known { rows } else { Vec::new() });
            outline.revision = revision;
        }
        let refreshes = languages.refreshes();
        if (outline.asked != Some(revision) || outline.refreshes != refreshes) && !outline.ask.is_running() {
            if let Some(served) = languages.place(document) {
                (outline.asked, outline.refreshes) = (Some(revision), refreshes);
                outline.ask.begin(languages, async move { (revision, served.client.document_symbols(&served.uri).await) });
            }
        }
        Rc::clone(&outline.rows)
    }
}

/// The symbols around a byte, from the outer one to the inner one.
pub(crate) fn around(rows: &[Entry], at: usize) -> Vec<usize> {
    let mut path: Vec<usize> = Vec::new();
    for (index, row) in rows.iter().enumerate() {
        if row.level as usize == path.len() && row.range.start <= at && at <= row.range.end {
            path.push(index);
        } else if path.last().is_some_and(|last| row.level < rows[*last].level) {
            break;
        }
    }
    path
}
