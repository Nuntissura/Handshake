//! Selecting the places that read the same: the next one, all of them, or the next one instead of the last.

use std::ops::Range;

use handshake_text_mechanics::buffer::TextBuffer;
use handshake_text_mechanics::cursor::Cursor;

use crate::lines::{is_word, word_around};
use crate::Selections;

/// What is being looked for. It lives as long as the place added last is still selected.
#[derive(Debug, Clone)]
pub(crate) struct Search {
    needle: String,
    /// It began with a bare caret in a word, so parts of longer words do not count.
    whole_word: bool,
    newest: Range<usize>,
}

impl Search {
    fn matches<'t>(&'t self, text: &'t str) -> impl Iterator<Item = Range<usize>> + 't {
        let fits = move |range: &Range<usize>| {
            !self.whole_word
                || (!text[..range.start].chars().next_back().is_some_and(is_word)
                    && !text[range.end..].chars().next().is_some_and(is_word))
        };
        text.match_indices(&self.needle)
            .map(|(at, part)| at..at + part.len())
            .filter(fits)
    }

    /// The first place behind `from` that is not `covered`, going on at the start of the text.
    fn next(&self, text: &str, from: usize, covered: &[Range<usize>]) -> Option<Range<usize>> {
        let free = |range: &Range<usize>| {
            !covered
                .iter()
                .any(|held| held.start < range.end && range.start < held.end)
        };
        let behind = self
            .matches(text)
            .find(|range| range.start >= from && free(range));
        behind.or_else(|| self.matches(text).find(free))
    }
}

/// A longer selection is not looked for elsewhere.
const LONGEST: usize = 200;

/// The nearest place at or before `at` where a character begins.
fn character_at(at: usize, buffer: &TextBuffer) -> usize {
    (0..=at.min(buffer.len_bytes()))
        .rev()
        .find(|at| buffer.byte_to_char(*at).is_some())
        .unwrap_or(0)
}

impl Selections {
    /// The places in `within` that read the same: with a bare caret the word there, also that word itself, and with
    /// selected text the other places of it. Selected text over several lines, or only spaces, has none.
    pub fn same_text(&self, within: Range<usize>, buffer: &TextBuffer) -> Vec<Range<usize>> {
        let primary = self.cursors.primary();
        let whole_word = !primary.is_selection();
        let newest = if whole_word {
            word_around(primary.head, buffer)
        } else {
            primary.range()
        };
        if newest.is_empty() || newest.len() > LONGEST {
            return Vec::new();
        }
        let needle = buffer.byte_slice_to_string(newest.clone());
        if needle.trim().is_empty() || needle.contains(['\n', '\r']) {
            return Vec::new();
        }
        // With the letters beside it, for a place that is cut off at an end, and for where a word ends.
        let more = needle.len() + 4;
        let start = character_at(within.start.saturating_sub(more), buffer);
        let end = character_at(within.end.saturating_add(more), buffer).max(start);
        let search = Search {
            needle,
            whole_word,
            newest,
        };
        let held = self.cursors.cursors();
        let selected = |range: &Range<usize>| {
            let covers = |cursor: &Cursor| cursor.is_selection() && cursor.range() == *range;
            held.iter().any(covers)
        };
        search
            .matches(&buffer.byte_slice_to_string(start..end))
            .map(|range| range.start + start..range.end + start)
            .filter(|range| range.end > within.start && range.start < within.end)
            .filter(|range| !selected(range))
            .collect()
    }

    /// The running search, or one for the primary selection or the word at the primary caret.
    fn search_here(&self, buffer: &TextBuffer) -> Option<Search> {
        let held = self.cursors.cursors();
        if let Some(search) = self.search.as_ref().filter(|search| {
            held.iter().any(|cursor| cursor.range() == search.newest)
                && buffer.byte_slice_to_string(search.newest.clone()) == search.needle
        }) {
            return Some(search.clone());
        }
        let primary = self.cursors.primary();
        let whole_word = !primary.is_selection();
        let newest = if whole_word {
            word_around(primary.head, buffer)
        } else {
            primary.range()
        };
        let needle = buffer.byte_slice_to_string(newest.clone());
        (!needle.is_empty()).then_some(Search {
            needle,
            whole_word,
            newest,
        })
    }

    /// Ctrl+D: selects the word at a bare caret, and from then on adds the next place that reads the same.
    /// Returns whether anything changed.
    pub fn select_next_occurrence(&mut self, buffer: &TextBuffer) -> bool {
        let Some(mut search) = self.search_here(buffer) else {
            return false;
        };
        if !self.cursors.primary().is_selection() {
            let word = Cursor::selection(search.newest.start, search.newest.end);
            self.cursors.set_cursors(vec![word], buffer);
            self.search = Some(search);
            return true;
        }
        let covered: Vec<_> = self.cursors.cursors().iter().map(Cursor::range).collect();
        let Some(next) = search.next(&buffer.to_string(), search.newest.end, &covered) else {
            return false;
        };
        self.cursors.add_selection(next.start, next.end, buffer);
        search.newest = next;
        self.search = Some(search);
        true
    }

    /// Ctrl+K Ctrl+D: the next place instead of the one added last.
    pub fn skip_occurrence(&mut self, buffer: &TextBuffer) -> bool {
        let Some(mut search) = self.search_here(buffer) else {
            return false;
        };
        let covered: Vec<_> = self.cursors.cursors().iter().map(Cursor::range).collect();
        let Some(next) = search.next(&buffer.to_string(), search.newest.end, &covered) else {
            return false;
        };
        let mut cursors: Vec<Cursor> = self.cursors.cursors().to_vec();
        cursors.retain(|cursor| cursor.range() != search.newest && cursor.is_selection());
        cursors.push(Cursor::selection(next.start, next.end));
        self.cursors.set_cursors(cursors, buffer);
        search.newest = next;
        self.search = Some(search);
        true
    }

    /// Ctrl+Shift+L: every place that reads like the selection, or like the word at the caret.
    pub fn select_all_occurrences(&mut self, buffer: &TextBuffer) -> bool {
        let Some(search) = self.search_here(buffer) else {
            return false;
        };
        let text = buffer.to_string();
        let found: Vec<Cursor> = search
            .matches(&text)
            .map(|range| Cursor::selection(range.start, range.end))
            .collect();
        if found.is_empty() {
            return false;
        }
        self.cursors.set_cursors(found, buffer);
        true
    }
}
