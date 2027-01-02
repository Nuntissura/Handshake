//! The typing settings that the person chose, for everything, for a language and for files by name. The host
//! keeps them: see [`SettingsStore`].

use std::collections::BTreeMap;

use document_state::file_meta::{detect_indent_or, IndentKind, IndentStyle};
use globset::{GlobBuilder, GlobMatcher};
use handshake_code_editor_highlight::Language;
use serde::{Deserialize, Serialize};

use crate::Indent;

/// When an opening mark closes itself.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AutoClose {
    Always,
    /// In front of white space, the end of the line and what closes.
    #[default]
    Usual,
    BeforeSpace,
    Never,
}

/// What is put around a selection when one of its marks is typed.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AutoSurround {
    #[default]
    Usual,
    Quotes,
    Brackets,
    Never,
}

/// The indent of new, moved and pasted lines.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AutoIndent {
    None,
    /// A new line starts where the one above it starts.
    Keep,
    /// A new line follows the code, and moved and pasted lines take the indent of their new place.
    #[default]
    Full,
}

/// How typing behaves.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Rules {
    pub close_brackets: AutoClose,
    pub close_quotes: AutoClose,
    pub surround: AutoSurround,
    pub indent: AutoIndent,
    /// `<b>` gets its `</b>` by itself.
    pub close_tags: bool,
    /// Changing the name of a tag changes the one at the other end.
    pub rename_tags: bool,
}

impl Default for Rules {
    fn default() -> Self {
        Self {
            close_brackets: AutoClose::default(),
            close_quotes: AutoClose::default(),
            surround: AutoSurround::default(),
            indent: AutoIndent::default(),
            close_tags: true,
            rename_tags: true,
        }
    }
}

/// The settings that were chosen at one place. What is `None` comes from a more general place.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Chosen {
    pub tab_size: Option<usize>,
    pub insert_spaces: Option<bool>,
    /// An existing text says itself how it is indented. On unless switched off.
    pub detect_indent: Option<bool>,
    pub close_brackets: Option<AutoClose>,
    pub close_quotes: Option<AutoClose>,
    pub surround: Option<AutoSurround>,
    pub indent: Option<AutoIndent>,
    pub close_tags: Option<bool>,
    pub rename_tags: Option<bool>,
}

impl Chosen {
    /// What `above` chose counts over this.
    fn under(self, above: &Self) -> Self {
        Self {
            tab_size: above.tab_size.or(self.tab_size),
            insert_spaces: above.insert_spaces.or(self.insert_spaces),
            detect_indent: above.detect_indent.or(self.detect_indent),
            close_brackets: above.close_brackets.or(self.close_brackets),
            close_quotes: above.close_quotes.or(self.close_quotes),
            surround: above.surround.or(self.surround),
            indent: above.indent.or(self.indent),
            close_tags: above.close_tags.or(self.close_tags),
            rename_tags: above.rename_tags.or(self.rename_tags),
        }
    }

    pub fn rules(&self) -> Rules {
        let usual = Rules::default();
        Rules {
            close_brackets: self.close_brackets.unwrap_or(usual.close_brackets),
            close_quotes: self.close_quotes.unwrap_or(usual.close_quotes),
            surround: self.surround.unwrap_or(usual.surround),
            indent: self.indent.unwrap_or(usual.indent),
            close_tags: self.close_tags.unwrap_or(usual.close_tags),
            rename_tags: self.rename_tags.unwrap_or(usual.rename_tags),
        }
    }

    /// The indent of a document. `required` comes from an `.editorconfig` file and counts over everything, and what
    /// `text` shows counts over the settings.
    pub fn indent_for(&self, required: Option<IndentStyle>, text: &str) -> Indent {
        let chosen = IndentStyle {
            kind: if self.insert_spaces.unwrap_or(true) {
                IndentKind::Spaces
            } else {
                IndentKind::Tabs
            },
            size: self.tab_size.unwrap_or(IndentStyle::DEFAULT.size).max(1),
        };
        let style = match required {
            Some(style) => style,
            None if self.detect_indent.unwrap_or(true) => detect_indent_or(text, chosen),
            None => chosen,
        };
        Indent {
            width: style.size.max(1),
            spaces: style.kind == IndentKind::Spaces,
        }
    }
}

/// Everything that is kept. A file pattern such as `*.inc` counts for the file name, and one with a `/` for the
/// whole path. Capitals do not count.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct TypingSettings {
    pub everywhere: Chosen,
    /// By the id of a language.
    pub languages: BTreeMap<String, Chosen>,
    /// By file pattern.
    pub files: BTreeMap<String, Chosen>,
    /// The id of the language by file pattern.
    pub associations: BTreeMap<String, String>,
}

/// `None` for a pattern that means nothing.
fn matcher(pattern: &str) -> Option<GlobMatcher> {
    let whole = match pattern.contains('/') {
        true if !pattern.starts_with(['/', '*']) && !pattern.contains(':') => {
            format!("**/{pattern}")
        }
        true => pattern.to_owned(),
        false => format!("**/{pattern}"),
    };
    let mut glob = GlobBuilder::new(&whole);
    glob.case_insensitive(true).literal_separator(true);
    Some(glob.build().ok()?.compile_matcher())
}

/// The entries whose pattern fits `path`, the longest pattern last.
fn fitting<'a, T>(entries: &'a BTreeMap<String, T>, path: &str) -> Vec<&'a T> {
    let path = path.replace('\\', "/");
    let mut found: Vec<(&String, &T)> = entries
        .iter()
        .filter(|(pattern, _)| matcher(pattern).is_some_and(|glob| glob.is_match(&path)))
        .collect();
    found.sort_by_key(|(pattern, _)| pattern.chars().count());
    found.into_iter().map(|(_, entry)| entry).collect()
}

impl TypingSettings {
    /// Whether `pattern` can be used for [`Self::files`] and [`Self::associations`].
    pub fn is_pattern(pattern: &str) -> bool {
        !pattern.trim().is_empty() && matcher(pattern).is_some()
    }

    /// What counts for a document: a file pattern over its language over everything.
    pub fn chosen(&self, language: &Language, path: Option<&str>) -> Chosen {
        let mut chosen = self.everywhere.clone();
        if let Some(own) = self.languages.get(language.id) {
            chosen = chosen.under(own);
        }
        for own in path.map_or_else(Vec::new, |path| fitting(&self.files, path)) {
            chosen = chosen.under(own);
        }
        chosen
    }

    /// The language that the person gave files with this name. It counts over what the name and the text say, and
    /// under a choice for this one document.
    pub fn language_for(&self, path: &str) -> Option<&'static Language> {
        let found = fitting(&self.associations, path);
        found.into_iter().rev().find_map(|id| Language::by_id(id))
    }
}

/// Where the host keeps the settings.
pub trait SettingsStore {
    /// `None` when nothing was saved yet.
    fn load(&self) -> Result<Option<TypingSettings>, String>;
    fn save(&self, settings: &TypingSettings) -> Result<(), String>;
}

/// The settings together with where they are kept.
pub struct SavedSettings<S> {
    settings: TypingSettings,
    store: S,
}

impl<S: SettingsStore> SavedSettings<S> {
    pub fn open(store: S) -> Result<Self, String> {
        let settings = store.load()?.unwrap_or_default();
        Ok(Self { settings, store })
    }

    pub fn get(&self) -> &TypingSettings {
        &self.settings
    }

    /// Makes a change and saves it. When saving fails, the settings stay as they were.
    pub fn change(&mut self, change: impl FnOnce(&mut TypingSettings)) -> Result<(), String> {
        let mut changed = self.settings.clone();
        change(&mut changed);
        if changed != self.settings {
            self.store.save(&changed)?;
            self.settings = changed;
        }
        Ok(())
    }
}
