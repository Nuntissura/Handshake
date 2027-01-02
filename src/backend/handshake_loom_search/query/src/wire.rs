//! What goes over the route `POST /workspaces/:workspace/notes/search`.

use std::ops::Range;

use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum Sort {
    #[default]
    Relevance,
    NameUp,
    NameDown,
    ChangedNewest,
    ChangedOldest,
    MadeNewest,
    MadeOldest,
}

/// Without words the backend only gets the notes ready, so that the first search is quick.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Ask {
    pub typed: String,
    pub match_case: bool,
    pub sort: Sort,
    /// Show also the lines around each place.
    pub more_context: bool,
    /// The list of excluded notes, see `Excluded`.
    pub excluded: Vec<String>,
    /// The first note to give, and how many.
    pub from: usize,
    pub notes: usize,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Answer {
    /// What is looked for, in words.
    pub explained: Vec<Line>,
    pub hits: Vec<Hit>,
    /// All notes that fit, also those that are not in `hits`.
    pub notes: usize,
    /// All places in them.
    pub places: usize,
    /// The notes are still being read, so there may be more: ask again.
    pub loading: bool,
    /// Looking took too long and was ended, so there may be more.
    pub cut_short: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Line {
    pub depth: usize,
    pub text: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Hit {
    pub note: String,
    /// `folder/title.md`, and where the words are in it.
    pub path: String,
    pub path_marks: Vec<Range<usize>>,
    /// Milliseconds since 1970, UTC.
    pub made_at: i64,
    pub changed_at: i64,
    /// How many places there are in the text. `excerpts` has the first ones.
    pub places: usize,
    pub excerpts: Vec<Excerpt>,
}

/// One or more places in a line, or close together.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Excerpt {
    /// The line of the first place, from 0.
    pub line: usize,
    /// The first place in the text, in bytes.
    pub at: Range<usize>,
    /// One line, or with more context also the ones around it.
    pub shown: String,
    /// The places in `shown`, in bytes.
    pub marks: Vec<Range<usize>>,
}
