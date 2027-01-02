//! The comments with a tag such as TODO in the files of a folder. The search itself is a
//! [`FolderSearch`](handshake_code_editor_folder_search::FolderSearch) with the [`query`](Tags::query) of the tags.

use std::path::PathBuf;

use handshake_code_editor_folder_search::{FileFound, Query};

/// What starts a comment. A single `*` counts only at the start of a line.
const COMMENT: &str = r#"(?:(?:^|[^:])//+!?|#+|<!--|/\*+!?|--+|;+|%+|"{3}|'{3}|^[ \t]*(?:\*|@rem|rem|REM))"#;
/// What ends a comment on the same line.
const ENDS: [&str; 5] = ["*/", "-->", "\"\"\"", "'''", "#}"];

/// The words that mark a comment for the list. Capitals count.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Tags(Vec<String>);

impl Default for Tags {
    fn default() -> Self {
        Self::new(["TODO", "FIXME", "BUG", "HACK", "XXX"])
    }
}

/// A comment with a tag.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Todo {
    pub tag: String,
    /// The name in `TODO(name)`; empty without one.
    pub who: String,
    /// The comment after the tag, on the same line.
    pub text: String,
    pub path: PathBuf,
    /// The path inside the folder, with `/`.
    pub name: String,
    /// The line from 0, and the bytes from its start to the tag.
    pub line: usize,
    pub column: usize,
}

impl Tags {
    pub fn new(tags: impl IntoIterator<Item = impl AsRef<str>>) -> Self {
        let mut tags: Vec<String> =
            tags.into_iter().map(|tag| tag.as_ref().trim().to_owned()).filter(|tag| !tag.is_empty()).collect();
        // `TODO-LATER` before `TODO`.
        tags.sort_by(|a, b| b.len().cmp(&a.len()).then_with(|| a.cmp(b)));
        tags.dedup();
        Self(tags)
    }

    /// The tags, the longest first.
    pub fn all(&self) -> &[String] {
        &self.0
    }

    /// What to search for; `None` without a tag.
    pub fn query(&self) -> Option<Query> {
        if self.0.is_empty() {
            return None;
        }
        let tags: Vec<_> = self.0.iter().map(|tag| fancy_regex::escape(tag)).collect();
        let text = format!(r"{COMMENT}[ \t]*(?:{})\b{{end-half}}", tags.join("|"));
        Some(Query { text, case_sensitive: true, whole_word: false, is_regex: true })
    }

    /// The comments in the results of that search.
    pub fn read(&self, found: &[FileFound]) -> Vec<Todo> {
        let places = found.iter().flat_map(|file| file.places.iter().map(move |place| (file, place)));
        places
            .filter_map(|(file, place)| {
                let whole = &place.shown[place.shown_match.clone()];
                let tag = self.0.iter().find(|tag| whole.ends_with(tag.as_str()))?;
                let mut text = &place.shown[place.shown_match.end..];
                let mut who = "";
                if let Some((name, rest)) = text.strip_prefix('(').and_then(|rest| rest.split_once(')')) {
                    (who, text) = (name.trim(), rest);
                }
                let mut text = text.trim_start_matches([':', ' ', '\t']).trim_end();
                for end in ENDS {
                    text = text.strip_suffix(end).unwrap_or(text).trim_end();
                }
                Some(Todo {
                    tag: tag.clone(),
                    who: who.to_owned(),
                    text: text.to_owned(),
                    path: file.path.clone(),
                    name: file.name.clone(),
                    line: place.line,
                    column: place.column + place.range.len() - tag.len(),
                })
            })
            .collect()
    }
}
