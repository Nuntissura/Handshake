//! What can be chosen while typing.

use std::ops::Range;

use handshake_code_editor_quick_open::best;
use handshake_code_editor_snippets::{Kind, Library, Snippet, Suggestions};

use crate::Editor;

/// More than a person looks at.
const MOST: usize = 100;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ItemKind {
    Snippet,
    Folder,
    File,
    Package,
    /// A module that the language has itself.
    BuiltIn,
    /// One of the values that a snippet lets choose.
    Value,
}

#[derive(Debug, Clone)]
pub(crate) enum Inserts {
    Snippet(Snippet),
    Text(String),
}

#[derive(Debug, Clone)]
pub struct Item {
    pub label: String,
    /// What it is, in a few words.
    pub detail: String,
    pub kind: ItemKind,
    pub(crate) inserts: Inserts,
}

/// The list under the cursor.
#[derive(Debug, Clone)]
pub struct Offered {
    pub items: Vec<Item>,
    pub selected: usize,
    /// What the chosen one replaces, from the start of the text to its end.
    pub(crate) replace: Vec<Range<usize>>,
}

impl Offered {
    /// The chosen one is a snippet with the text of the clipboard in it.
    pub fn uses_clipboard(&self) -> bool {
        let chosen = self.items.get(self.selected).map(|item| &item.inserts);
        matches!(chosen, Some(Inserts::Snippet(snippet)) if snippet.body.contains("CLIPBOARD"))
    }

    pub(crate) fn new(items: Vec<Item>, replace: Vec<Range<usize>>) -> Option<Self> {
        (!items.is_empty()).then_some(Self { items, selected: 0, replace })
    }

    /// Where the list stands: the start of what it replaces at the last cursor.
    pub fn at(&self) -> usize {
        self.replace.last().map_or(0, |range| range.start)
    }

    pub(crate) fn step(&mut self, rows: isize) {
        let last = self.items.len() - 1;
        self.selected = match rows {
            1 if self.selected == last => 0,
            -1 if self.selected == 0 => last,
            _ => self.selected.saturating_add_signed(rows).min(last),
        };
    }
}

fn snippet_item(snippet: &Snippet, prefix: &str) -> Item {
    let detail = if snippet.description.is_empty() { &snippet.name } else { &snippet.description };
    Item {
        label: prefix.to_owned(),
        detail: detail.clone(),
        kind: ItemKind::Snippet,
        inserts: Inserts::Snippet(snippet.clone()),
    }
}

/// The same text before every cursor is replaced; where it is not, the snippet only comes in.
pub(crate) fn before_cursors(editor: &dyn Editor, selections: &[Range<usize>], typed: &str) -> Vec<Range<usize>> {
    let replaced = |selection: &Range<usize>| {
        let (_, line) = editor.line(selection.start);
        let before = editor.text(line.start..selection.start);
        if before.ends_with(typed) { selection.start - typed.len()..selection.end } else { selection.clone() }
    };
    selections.iter().map(replaced).collect()
}

/// The snippets that fit what is typed before the last cursor. Without anything typed: all of them when the person
/// `asked`, and otherwise none.
pub(crate) fn snippets(editor: &dyn Editor, library: &Library, asked: bool) -> Option<Offered> {
    let selections = editor.selections();
    let at = selections.last()?.start;
    if !asked && editor.is_quiet(at) {
        return None;
    }
    let language = editor.language(at);
    let (_, line) = editor.line(at);
    let before = editor.text(line.start..at);
    let word = &before[before.trim_end_matches(|ch: char| ch.is_alphanumeric() || ch == '_').len()..];
    if word.is_empty() {
        // A prefix such as `#!` or `///`.
        let exact = library.typed(&language, &before);
        let length = exact.first().map_or(0, |(_, length)| *length);
        if length > 0 {
            let typed = &before[before.len() - length..];
            let same = exact.iter().filter(|(_, own)| *own == length);
            let items = same.map(|(snippet, _)| snippet_item(snippet, typed)).collect();
            return Offered::new(items, before_cursors(editor, &selections, typed));
        }
        if !asked {
            return None;
        }
    }
    let all: Vec<(&Snippet, &str)> = library
        .for_language(&language)
        .flat_map(|snippet| snippet.prefixes.iter().map(move |prefix| (snippet, prefix.as_str())))
        .collect();
    let prefixes: Vec<&str> = all.iter().map(|(_, prefix)| *prefix).collect();
    let fitting = best(&prefixes, |prefix| 0..prefix.len(), word, MOST);
    let items = fitting.iter().map(|found| snippet_item(all[found.index].0, all[found.index].1)).collect();
    Offered::new(items, before_cursors(editor, &selections, word))
}

/// `line` is where the line starts, `typed` what is there of the last name.
pub(crate) fn paths(found: Suggestions, line: usize, typed: &str) -> Option<Offered> {
    let labels: Vec<&str> = found.items.iter().map(|item| item.label.as_str()).collect();
    let fitting = best(&labels, |label| 0..label.len(), typed, MOST);
    let item = |index: usize| {
        let item = &found.items[index];
        let (kind, detail) = match item.kind {
            Kind::Folder => (ItemKind::Folder, "folder"),
            Kind::File => (ItemKind::File, "file"),
            Kind::Package => (ItemKind::Package, "package"),
            Kind::BuiltIn => (ItemKind::BuiltIn, "module of Node.js"),
        };
        let inserts = Inserts::Text(item.insert.clone());
        Item { label: item.label.clone(), detail: detail.to_owned(), kind, inserts }
    };
    let replace = line + found.replace.start..line + found.replace.end;
    Offered::new(fitting.iter().map(|found| item(found.index)).collect(), vec![replace])
}

pub(crate) fn values(choices: &[String], replace: Vec<Range<usize>>) -> Option<Offered> {
    let item = |choice: &String| Item {
        label: choice.clone(),
        detail: String::new(),
        kind: ItemKind::Value,
        inserts: Inserts::Text(choice.clone()),
    };
    Offered::new(choices.iter().map(item).collect(), replace)
}
