use serde_json::Value;

use crate::{Kind, Place};

/// Who or what a value is chosen for. A later one counts over an earlier one.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Level {
    /// Everywhere, in the profile of the person.
    Person,
    /// One workspace of the person. It is kept with the account, not with the workspace.
    Workspace,
    /// The `.vscode/settings.json` of a folder on disk. Others can have written it.
    Folder,
}

/// One choice that a part of Handshake offers.
#[derive(Clone, Debug)]
pub struct Setting {
    /// As in VS Code when it has the same setting.
    pub key: &'static str,
    pub place: Place,
    pub kind: Kind,
    pub start: Value,
    pub name: &'static str,
    pub explanation: &'static str,
    /// The code that acts on it, as `crate: item`. Without that code there is no setting.
    pub read_by: &'static str,
    /// The last level at which it can differ.
    pub up_to: Level,
    /// It can differ for a language.
    pub per_language: bool,
    /// What it starts or opens. Only a folder that the person trusts can set it, and importing it is asked first.
    pub danger: Option<&'static str>,
    /// Only few persons need it. The screen can leave it out until it is searched for.
    pub advanced: bool,
    /// Other words that a person may search for.
    pub other_words: &'static str,
}

impl Setting {
    pub fn new(
        key: &'static str,
        place: Place,
        kind: Kind,
        start: Value,
        name: &'static str,
        explanation: &'static str,
        read_by: &'static str,
    ) -> Self {
        Self {
            key,
            place,
            kind,
            start,
            name,
            explanation,
            read_by,
            up_to: Level::Folder,
            per_language: false,
            danger: None,
            advanced: false,
            other_words: "",
        }
    }

    pub fn up_to(self, up_to: Level) -> Self {
        Self { up_to, ..self }
    }

    pub fn per_language(self) -> Self {
        Self { per_language: true, ..self }
    }

    /// `danger` is a full sentence, such as "It starts a program."
    pub fn danger(self, danger: &'static str) -> Self {
        Self { danger: Some(danger), ..self }
    }

    pub fn advanced(self) -> Self {
        Self { advanced: true, ..self }
    }

    pub fn other_words(self, other_words: &'static str) -> Self {
        Self { other_words, ..self }
    }
}
