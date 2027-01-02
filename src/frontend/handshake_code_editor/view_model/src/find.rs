//! The state behind the find and replace bar.

mod history;
mod replacement;
mod scope;

pub use history::History;

use std::ops::Range;

use handshake_find_replace::{FindEngine, FindQuery, Match};
use handshake_text_mechanics::buffer::TextBuffer;

use replacement::Replacement;

#[derive(Clone, Debug, Default)]
pub struct FindState {
    pub query: FindQuery,
    /// Every match of `query`, ascending. Valid for the revision of the last [`Self::search`].
    pub matches: Vec<Match>,
    matches_revision: u64,
    /// The match that Replace acts on and the host scrolls to. Below `matches.len()` unless that is 0.
    pub current_match: usize,
    pub replace_text: String,
    /// A replacement takes over the capitals of what it replaces.
    pub preserve_case: bool,
    /// Find in selection: only matches inside these ranges count. They follow the edits of the text.
    scope: Option<Vec<Range<usize>>>,
    pub find_history: History,
    pub replace_history: History,
    /// The text of the last search.
    searched: Option<TextBuffer>,
    /// The edits of the last replacement, as the old range and the new length.
    expected: Option<Vec<(Range<usize>, usize)>>,
    /// Whether the replace row is shown.
    pub show_replace: bool,
    /// Why the pattern does not compile, or empty.
    pub error: String,
    /// Where the text goes on behind what was replaced last.
    go_on_at: Option<usize>,
}

impl FindState {
    pub fn current(&self) -> Option<&Match> {
        self.matches.get(self.current_match)
    }

    /// "2 of 5" for the find bar, or "0 of 0".
    pub fn counter_label(&self) -> String {
        if self.matches.is_empty() {
            "0 of 0".to_owned()
        } else {
            format!("{} of {}", self.current_match + 1, self.matches.len())
        }
    }

    /// Opens or re-opens the bar. A selection on one line becomes the pattern.
    pub fn open(&mut self, show_replace: bool, selection: Option<&str>) {
        self.show_replace = show_replace;
        if let Some(text) = selection.filter(|text| !text.is_empty() && !text.contains('\n')) {
            self.query.pattern = text.to_owned();
        }
    }

    pub fn set_pattern(&mut self, pattern: String) {
        self.query.pattern = pattern;
    }

    pub fn set_toggles(&mut self, case_sensitive: bool, whole_word: bool, is_regex: bool) {
        let query = &mut self.query;
        query.case_sensitive = case_sensitive;
        query.whole_word = whole_word;
        query.is_regex = is_regex;
    }

    pub fn set_replacement(&mut self, text: String) {
        self.replace_text = text;
    }

    pub fn set_preserve_case(&mut self, preserve: bool) {
        self.preserve_case = preserve;
    }

    /// Searches only in the selected texts, or everywhere with `None` or without selected text. Search again
    /// afterwards.
    pub fn set_scope(&mut self, selections: Option<Vec<Range<usize>>>) {
        self.scope = selections
            .map(|mut ranges| {
                ranges.retain(|range| !range.is_empty());
                ranges
            })
            .filter(|ranges| !ranges.is_empty());
    }

    /// The ranges that are searched, for a mark behind the text. `None` for the whole text.
    pub fn scope(&self) -> Option<&[Range<usize>]> {
        self.scope.as_deref()
    }

    /// What match `index` of the last search becomes: `$1`, `$&`, `\n`, `\t` and `\u \l \U \L` count with a
    /// regular expression, and the capitals of the match count with [`Self::preserve_case`].
    pub fn replacement(&self, index: usize) -> Option<String> {
        let found = self.matches.get(index)?;
        let text = self.searched.as_ref()?;
        Some(self.prepared(text).text_for(&found.byte_range))
    }

    fn prepared(&self, text: &TextBuffer) -> Replacement {
        let regex = self.query.is_regex.then(|| self.effective(text));
        Replacement::new(&self.replace_text, regex.as_ref(), self.preserve_case, text)
    }

    /// The query as the search understands it: `^` and `$` count for every line, and a line break is the one of the
    /// text.
    fn effective(&self, buffer: &TextBuffer) -> FindQuery {
        let mut query = self.query.clone();
        let text_breaks = replacement::line_break(buffer);
        if query.is_regex {
            query.pattern = format!("(?mR){}", replacement::any_line_break(&query.pattern));
        } else if query.pattern.contains('\n') {
            let unix = query.pattern.replace("\r\n", "\n");
            query.pattern = unix.replace('\n', text_breaks);
        }
        query
    }

    /// Whether the buffer changed since the last search, so the byte ranges may be wrong.
    pub fn is_stale(&self, revision: u64) -> bool {
        self.matches_revision != revision
    }

    /// Searches `buffer`, which is at `revision`, and keeps the current match in range.
    pub fn search(&mut self, buffer: &TextBuffer, revision: u64) {
        let expected = self.expected.take();
        if let (Some(ranges), Some(old)) = (&mut self.scope, &self.searched) {
            scope::follow(ranges, old, buffer, expected);
        }
        if self.scope.as_ref().is_some_and(Vec::is_empty) {
            self.scope = None;
        }
        let query = self.effective(buffer);
        self.matches = FindEngine::search(&query, buffer);
        if let Some(ranges) = &self.scope {
            let inside = |found: &Range<usize>| {
                ranges
                    .iter()
                    .any(|range| range.start <= found.start && found.end <= range.end)
            };
            self.matches.retain(|found| inside(&found.byte_range));
        }
        self.matches_revision = revision;
        self.searched = Some(buffer.clone());
        // The pattern as it was written gives the better message.
        self.error = FindEngine::compile_error(&self.query)
            .or_else(|| FindEngine::compile_error(&query))
            .unwrap_or_default();
        if let Some(at) = self.go_on_at.take() {
            let behind = |found: &Match| found.byte_range.start < at;
            self.current_match = self.matches.partition_point(behind) % self.matches.len().max(1);
        }
        self.current_match = self.current_match.min(self.matches.len().saturating_sub(1));
    }

    /// Goes to the next or previous match, around the ends, and returns it.
    pub fn step(&mut self, forward: bool) -> Option<&Match> {
        self.find_history.remember(&self.query.pattern);
        let count = self.matches.len();
        if count == 0 {
            return None;
        }
        let distance = if forward { 1 } else { count - 1 };
        self.current_match = (self.current_match + distance) % count;
        self.current()
    }

    /// Replaces the current match in `buffer`, which is at `revision`, and says whether it did. Search again
    /// afterwards: the match behind the new text is then the current one.
    pub fn replace_current(&mut self, buffer: &mut TextBuffer, revision: u64) -> bool {
        let at = self.current_match..self.matches.len().min(self.current_match + 1);
        let Some(edit) = self.replace(at, buffer, revision).pop() else {
            return false;
        };
        self.go_on_at = Some(edit.0.start + edit.1);
        true
    }

    /// Replaces every match of the last search in `buffer`, which is at `revision`, and returns how many. It is one
    /// change: all of them or, when one does not fit the text, none.
    pub fn replace_all(&mut self, buffer: &mut TextBuffer, revision: u64) -> usize {
        self.replace(0..self.matches.len(), buffer, revision).len()
    }

    /// The edits made, as the old range and the new length. None when the last search was of another text.
    fn replace(
        &mut self,
        which: Range<usize>,
        buffer: &mut TextBuffer,
        revision: u64,
    ) -> Vec<(Range<usize>, usize)> {
        let searched = self.searched.as_ref().filter(|_| !self.is_stale(revision));
        let Some(searched) = searched.filter(|_| !which.is_empty()) else {
            return Vec::new();
        };
        let matches = &self.matches[which];
        let texts = self.prepared(searched).texts_for(matches);
        let mut changed = buffer.clone();
        for (found, text) in matches.iter().zip(&texts).rev() {
            if !FindEngine::replace_one(&mut changed, found, text) {
                return Vec::new();
            }
        }
        *buffer = changed;
        let edit = |(found, text): (&Match, &String)| (found.byte_range.clone(), text.len());
        let edits: Vec<_> = matches.iter().zip(&texts).map(edit).collect();
        self.find_history.remember(&self.query.pattern);
        self.replace_history.remember(&self.replace_text);
        self.expected = Some(edits.clone());
        edits
    }
}
