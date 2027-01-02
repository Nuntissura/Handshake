//! The state behind the find and replace bar.

mod history;
mod replacement;
mod scope;

pub use history::History;

use std::ops::Range;

use handshake_find_replace::{FindEngine, FindQuery, Match, REPLACE_ALL_CAP};
use handshake_text_mechanics::buffer::TextBuffer;

use replacement::Replacement;

/// The matches a capped Replace All started from, and how far it got. It survives the search that follows each
/// batch, so replacing `x` with `xx` goes on with the next original match instead of its own output.
#[derive(Clone, Debug)]
struct ReplaceAllPlan {
    query: FindQuery,
    replacement: String,
    preserve_case: bool,
    matches: Vec<Match>,
    /// What each match becomes.
    texts: Vec<String>,
    next_match: usize,
    byte_delta: i64,
    revision: u64,
}

/// One bounded step of Replace All.
#[derive(Clone, Debug)]
pub struct ReplaceBatch {
    pub matches: Vec<Match>,
    /// The text of the replace field. It is what every match becomes only without `$1`, case changes and the like:
    /// use [`Self::apply`].
    pub replacement: String,
    /// What each match becomes, in the order of `matches`.
    pub texts: Vec<String>,
    next_match: usize,
    byte_delta: i64,
}

impl ReplaceBatch {
    /// Makes the replacements and returns how many were made.
    pub fn apply(&self, buffer: &mut TextBuffer) -> usize {
        let pairs = self.matches.iter().zip(&self.texts).rev();
        pairs
            .filter(|(found, text)| FindEngine::replace_one(buffer, found, text))
            .count()
    }
}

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
    /// The edits that the last batch of Replace All asked for, as the old range and the new length.
    expected: Option<Vec<(Range<usize>, usize)>>,
    /// Whether the replace row is shown.
    pub show_replace: bool,
    /// Why the pattern does not compile, or empty.
    pub error: String,
    /// Matches a capped Replace All has not reached yet.
    pub replace_all_remaining: usize,
    replace_all_plan: Option<ReplaceAllPlan>,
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
        if self.query.pattern != pattern {
            self.query.pattern = pattern;
            self.forget_replace_all();
        }
    }

    pub fn set_toggles(&mut self, case_sensitive: bool, whole_word: bool, is_regex: bool) {
        let query = &mut self.query;
        let toggles = (case_sensitive, whole_word, is_regex);
        if (query.case_sensitive, query.whole_word, query.is_regex) != toggles {
            (query.case_sensitive, query.whole_word, query.is_regex) = toggles;
            self.forget_replace_all();
        }
    }

    pub fn set_replacement(&mut self, text: String) {
        if self.replace_text != text {
            self.replace_text = text;
            self.forget_replace_all();
        }
    }

    pub fn set_preserve_case(&mut self, preserve: bool) {
        if self.preserve_case != preserve {
            self.preserve_case = preserve;
            self.forget_replace_all();
        }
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
        self.forget_replace_all();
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

    pub fn forget_replace_all(&mut self) {
        self.replace_all_plan = None;
        self.replace_all_remaining = 0;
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

    /// The next matches Replace All must replace, at most [`REPLACE_ALL_CAP`], with their ranges shifted by the
    /// earlier batches. Starts over when the query, the replacement or the buffer changed in between.
    pub fn next_replace_batch(&mut self, revision: u64) -> Option<ReplaceBatch> {
        let continues = self.replace_all_plan.as_ref().is_some_and(|plan| {
            plan.query == self.query
                && plan.replacement == self.replace_text
                && plan.preserve_case == self.preserve_case
                && plan.revision == revision
        });
        if !continues {
            self.find_history.remember(&self.query.pattern);
            self.replace_history.remember(&self.replace_text);
            let searched = self.searched.as_ref().filter(|_| !self.matches.is_empty());
            self.replace_all_plan = searched.map(|text| ReplaceAllPlan {
                query: self.query.clone(),
                replacement: self.replace_text.clone(),
                preserve_case: self.preserve_case,
                texts: self.prepared(text).texts_for(&self.matches),
                matches: self.matches.clone(),
                next_match: 0,
                byte_delta: 0,
                revision,
            });
        }
        let batch = self
            .replace_all_plan
            .as_ref()
            .and_then(ReplaceAllPlan::batch);
        match &batch {
            None => self.forget_replace_all(),
            Some(batch) => {
                let edits = batch.matches.iter().zip(&batch.texts);
                let edit =
                    |(found, text): (&Match, &String)| (found.byte_range.clone(), text.len());
                self.expected = Some(edits.map(edit).collect());
            }
        }
        batch
    }

    /// Records the outcome of `batch`. Call it after the search that follows the edit, with the new revision.
    /// Fewer replacements than asked for mean that a range was wrong; the plan is dropped, never retried.
    pub fn finish_replace_batch(&mut self, batch: &ReplaceBatch, applied: usize, revision: u64) {
        let plan = self
            .replace_all_plan
            .as_mut()
            .filter(|plan| applied == batch.matches.len() && batch.next_match < plan.matches.len());
        let Some(plan) = plan else {
            self.forget_replace_all();
            return;
        };
        plan.next_match = batch.next_match;
        plan.byte_delta += batch.byte_delta;
        plan.revision = revision;
        self.replace_all_remaining = plan.matches.len() - batch.next_match;
    }
}

impl ReplaceAllPlan {
    fn batch(&self) -> Option<ReplaceBatch> {
        let next_match = (self.next_match + REPLACE_ALL_CAP).min(self.matches.len());
        let originals = &self.matches[self.next_match..next_match];
        let texts = self.texts[self.next_match..next_match].to_vec();
        let shift =
            |offset: usize| usize::try_from(offset as i128 + i128::from(self.byte_delta)).ok();
        let mut byte_delta = 0;
        let matches = originals
            .iter()
            .zip(&texts)
            .map(|(original, text)| {
                let range = &original.byte_range;
                byte_delta += text.len() as i64 - range.len() as i64;
                Some(Match {
                    byte_range: shift(range.start)?..shift(range.end)?,
                    ..original.clone()
                })
            })
            .collect::<Option<_>>()?;
        Some(ReplaceBatch {
            matches,
            replacement: self.replacement.clone(),
            texts,
            next_match,
            byte_delta,
        })
    }
}
