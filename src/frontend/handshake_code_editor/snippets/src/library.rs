//! The snippets to choose from: those of the editor and those of the person.

use std::collections::BTreeMap;

use serde::Deserialize;

use crate::expand::{expand, Inserted, Layout};
use crate::parse::parse;
use crate::variables::Facts;

const BUILT_IN: &[&str] = &[
    include_str!("../builtin/javascript.code-snippets"),
    include_str!("../builtin/python.code-snippets"),
    include_str!("../builtin/rust.code-snippets"),
    include_str!("../builtin/web.code-snippets"),
];

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Snippet {
    pub name: String,
    /// What the person types to get it.
    pub prefixes: Vec<String>,
    pub body: String,
    pub description: String,
    /// Language names of VS Code, such as `typescriptreact`. Empty: every language.
    pub languages: Vec<String>,
    /// Offered for the whole of a new file.
    pub is_file_template: bool,
}

/// One text or several. Several lines of a body are one text.
#[derive(Deserialize)]
#[serde(untagged)]
enum Texts {
    One(String),
    Several(Vec<String>),
}

impl Texts {
    fn list(self) -> Vec<String> {
        match self {
            Self::One(text) => vec![text],
            Self::Several(texts) => texts,
        }
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Entry {
    prefix: Option<Texts>,
    body: Texts,
    description: Option<Texts>,
    scope: Option<String>,
    #[serde(default)]
    is_file_template: bool,
}

fn read(text: &str, language: Option<&str>) -> Result<Vec<Snippet>, String> {
    let entries: BTreeMap<String, Entry> =
        jsonc_parser::parse_to_serde_value(text.trim_start_matches('\u{feff}'), &Default::default())
            .map_err(|error| format!("These snippets cannot be read: {error}"))?;
    Ok(entries
        .into_iter()
        .map(|(name, entry)| Snippet {
            name,
            prefixes: entry.prefix.map_or_else(Vec::new, Texts::list),
            body: entry.body.list().join("\n"),
            description: entry.description.map_or_else(String::new, |text| text.list().join("\n")),
            languages: match language {
                Some(language) => vec![language.to_owned()],
                None => entry
                    .scope
                    .iter()
                    .flat_map(|scope| scope.split(','))
                    .map(|language| language.trim().to_owned())
                    .filter(|language| !language.is_empty())
                    .collect(),
            },
            is_file_template: entry.is_file_template,
        })
        .collect())
}

impl Snippet {
    pub fn is_for(&self, language: &str) -> bool {
        self.languages.is_empty() || self.languages.iter().any(|own| own == language)
    }

    /// The text to insert, with its stops.
    pub fn insert(&self, facts: &Facts<'_>, layout: Layout<'_>) -> Inserted {
        expand(&parse(&self.body), facts, layout)
    }
}

/// Files of snippets by a name that the host gives them.
#[derive(Debug, Clone, Default)]
pub struct Library(BTreeMap<String, Vec<Snippet>>);

impl Library {
    /// With the snippets that come with the editor.
    pub fn with_built_in() -> Self {
        let mut library = Self::default();
        for (index, text) in BUILT_IN.iter().enumerate() {
            library.0.insert(format!("built-in/{index}"), read(text, None).unwrap_or_default());
        }
        library
    }

    /// Reads a file of snippets in the place of an earlier one with the same name. `language` is that of a
    /// file such as `rust.json`; a `.code-snippets` file has none and names the languages itself. The error is
    /// a sentence for the person, and then the earlier file stays.
    pub fn set(&mut self, name: &str, text: &str, language: Option<&str>) -> Result<(), String> {
        self.0.insert(name.to_owned(), read(text, language)?);
        Ok(())
    }

    pub fn remove(&mut self, name: &str) {
        self.0.remove(name);
    }

    pub fn for_language<'a>(&'a self, language: &'a str) -> impl Iterator<Item = &'a Snippet> {
        self.0.values().flatten().filter(move |snippet| snippet.is_for(language))
    }

    /// The snippets whose prefix is right before the cursor, with the length of that prefix. The longest prefix
    /// comes first. For Tab, and for prefixes that are no words.
    pub fn typed<'a>(&'a self, language: &'a str, before_cursor: &str) -> Vec<(&'a Snippet, usize)> {
        let is_word = |ch: char| ch.is_alphanumeric() || ch == '_';
        let fits = |prefix: &&String| {
            before_cursor.strip_suffix(prefix.as_str()).is_some_and(|rest| {
                !prefix.is_empty() && !(prefix.starts_with(is_word) && rest.ends_with(is_word))
            })
        };
        let mut found: Vec<_> = self
            .for_language(language)
            .filter_map(|snippet| Some((snippet, snippet.prefixes.iter().filter(fits).map(String::len).max()?)))
            .collect();
        found.sort_by_key(|(_, length)| std::cmp::Reverse(*length));
        found
    }
}
