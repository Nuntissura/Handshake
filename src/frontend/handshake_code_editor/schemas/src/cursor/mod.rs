//! Where the caret stands in a text that may be half written.

pub(crate) mod json;
pub(crate) mod yaml;

use std::ops::Range;

use serde_json::{Map, Value};

use crate::Language;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Step {
    Name(String),
    Item(usize),
}

#[derive(Debug)]
pub(crate) struct Cursor {
    /// To the object that gets a name, or to the value.
    pub path: Vec<Step>,
    /// A name can stand here.
    pub name: bool,
    /// A value can stand here.
    pub value: bool,
    /// The other names in that object, and their simple values.
    pub beside: Map<String, Value>,
    /// What a suggestion replaces.
    pub replace: Range<usize>,
    /// What has been typed of it.
    pub typed: String,
    /// It stands between two quotes, which stay.
    pub quoted: bool,
    /// The colon after a name is there already.
    pub has_colon: bool,
}

pub(crate) fn find(language: Language, text: &str, at: usize) -> Option<Cursor> {
    match language {
        Language::Json => json::find(text, at),
        Language::Yaml => yaml::find(text, at),
    }
}
