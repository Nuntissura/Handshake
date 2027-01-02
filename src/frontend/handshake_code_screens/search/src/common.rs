//! What the three pages share.

use std::path::{Path, PathBuf};
use std::rc::Rc;

use handshake_code_editor_folder_search::{FileFound, Place, Scope, ALWAYS_HIDDEN, HIDDEN_FROM_SEARCH};
use handshake_code_editor_text_encoding::Encoding;
use handshake_code_editor_todo_comments::Tags;
use handshake_page_view::{Block, Button, Choice, Field, List, Look, Row, Words};
use handshake_shell_part::OpenTarget;

/// What the settings say about a search.
pub struct SearchRules {
    /// Patterns of files that a search passes by.
    pub hidden: Vec<String>,
    /// How a text that is not Unicode is read.
    pub other_encoding: Encoding,
    /// The words that mark a comment for the list.
    pub tags: Tags,
}

/// Gives the settings that count now. Asked at the start of each search.
pub type Rules = Rc<dyn Fn() -> SearchRules>;

impl Default for SearchRules {
    fn default() -> Self {
        let hidden = ALWAYS_HIDDEN.iter().chain(HIDDEN_FROM_SEARCH).map(|hidden| (*hidden).to_owned()).collect();
        Self { hidden, other_encoding: Encoding::default(), tags: Tags::default() }
    }
}

impl SearchRules {
    pub fn scope(self, root: PathBuf) -> Scope {
        Scope { root, hidden: self.hidden, other_encoding: self.other_encoding, ..Scope::default() }
    }
}

pub fn many(count: usize, one: &str, more: &str) -> String {
    format!("{count} {}", if count == 1 { one } else { more })
}

/// On one line.
fn flat(text: &str) -> String {
    text.replace("\r\n", "\u{23ce}").replace('\n', "\u{23ce}").replace('\t', "    ")
}

/// The number of the line and its text, with the match marked and what comes instead of it.
pub fn match_words(place: &Place, new: Option<&str>) -> Vec<Words> {
    let (before, rest) = place.shown.split_at(place.shown_match.start);
    let (matched, after) = rest.split_at(place.shown_match.len());
    let mut words = vec![
        Words::new(format!("{}  ", place.line + 1), Look::Quiet),
        Words::new(flat(before.trim_start()), Look::Code),
        Words::new(flat(matched), if new.is_some() { Look::Old } else { Look::Found }),
    ];
    words.extend(new.map(|new| Words::new(flat(new), Look::New)));
    words.push(Words::new(flat(after.trim_end()), Look::Code));
    words
}

/// A file, at a place in it.
pub fn target(file: &FileFound, place: Option<&Place>) -> OpenTarget {
    let line = place.and_then(|place| u32::try_from(place.line + 1).ok());
    let column = place.and_then(|place| {
        // Of a long line the start is not there, and then only its bytes are known.
        let before = place.shown.get(..place.shown_match.start).filter(|before| before.len() == place.column);
        u32::try_from(before.map_or(place.column, |before| before.chars().count()) + 1).ok()
    });
    OpenTarget::File { path: file.path.clone(), line, column }
}

pub fn button(id: &str, label: &str, disabled: Option<&str>) -> Button {
    Button {
        id: id.to_owned(),
        label: label.to_owned(),
        name: label.to_owned(),
        ask: None,
        disabled: disabled.map(str::to_owned),
        on: None,
    }
}

pub fn toggle(id: &str, label: &str, name: &str, on: bool) -> Button {
    Button { name: name.to_owned(), on: Some(on), ..button(id, label, None) }
}

pub fn field(id: &str, name: &str, value: &str, hint: &str) -> Block {
    Block::Field(Field {
        id: id.to_owned(),
        name: name.to_owned(),
        value: value.to_owned(),
        hint: hint.to_owned(),
        error: None,
    })
}

pub fn list(id: &str, name: &str, rows: Rc<Vec<Row>>, selected: Option<usize>, shown: usize) -> Block {
    Block::List(List {
        id: id.to_owned(),
        name: name.to_owned(),
        rows: rows.len(),
        selected,
        shown,
        field: None,
        row: Rc::new(move |row| rows.get(row).cloned().unwrap_or_default()),
    })
}

fn folder_name(folder: &Path) -> String {
    folder.file_name().map_or_else(|| folder.display().to_string(), |name| name.to_string_lossy().into_owned())
}

/// Which of several opened folders; nothing when there is one.
pub fn folder_choice(id: &str, folders: &[PathBuf], chosen: usize) -> Option<Block> {
    (folders.len() > 1).then(|| {
        Block::Choice(Choice {
            id: id.to_owned(),
            name: "Folder".to_owned(),
            options: folders.iter().map(|folder| folder_name(folder)).collect(),
            chosen: chosen.min(folders.len() - 1),
        })
    })
}
