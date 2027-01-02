//! What the three pages share.

use std::path::{Path, PathBuf};
use std::rc::Rc;

use handshake_code_editor_folder_search::{Choices, FileFound, Place, Scope, ALWAYS_HIDDEN, HIDDEN_FROM_SEARCH};
use handshake_code_editor_text_encoding::Encoding;
use handshake_code_editor_todo_comments::Tags;
use handshake_page_view::{Block, Choice, Words};
use handshake_search_rows::match_words;
use handshake_shell_part::OpenTarget;

/// What the settings say about a search.
pub struct SearchRules {
    /// Patterns of files that a search passes by.
    pub hidden: Vec<String>,
    /// How a text that is not Unicode is read.
    pub other_encoding: Encoding,
    /// The words that mark a comment for the list.
    pub tags: Tags,
    pub choices: Choices,
}

/// Gives the settings that count now. Asked at the start of each search.
pub type Rules = Rc<dyn Fn() -> SearchRules>;

impl Default for SearchRules {
    fn default() -> Self {
        let hidden = ALWAYS_HIDDEN.iter().chain(HIDDEN_FROM_SEARCH).map(|hidden| (*hidden).to_owned()).collect();
        Self { hidden, other_encoding: Encoding::default(), tags: Tags::default(), choices: Choices::default() }
    }
}

impl SearchRules {
    pub fn scope(self, root: PathBuf) -> Scope {
        let Choices { walk, most, .. } = self.choices;
        Scope { root, hidden: self.hidden, other_encoding: self.other_encoding, walk, most: Some(most), ..Scope::default() }
    }
}

/// A place in a file, as a row of a list shows it.
pub fn place_words(place: &Place, new: Option<&str>, numbered: bool) -> Vec<Words> {
    match_words(numbered.then_some(place.line + 1), &place.shown, place.shown_match.clone(), new)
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
