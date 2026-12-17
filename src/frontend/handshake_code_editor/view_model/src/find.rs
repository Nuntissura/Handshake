//! The state behind the find and replace bar.

use handshake_find_replace::{FindEngine, FindQuery, Match, REPLACE_ALL_CAP};
use handshake_text_mechanics::buffer::TextBuffer;

/// The matches a capped Replace All started from, and how far it got. It survives the search that follows each
/// batch, so replacing `x` with `xx` goes on with the next original match instead of its own output.
#[derive(Clone, Debug)]
struct ReplaceAllPlan {
    query: FindQuery,
    replacement: String,
    matches: Vec<Match>,
    next_match: usize,
    byte_delta: i64,
    revision: u64,
}

/// One bounded step of Replace All.
#[derive(Clone, Debug)]
pub struct ReplaceBatch {
    pub matches: Vec<Match>,
    pub replacement: String,
    next_match: usize,
    byte_delta: i64,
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
        self.matches = FindEngine::search(&self.query, buffer);
        self.matches_revision = revision;
        self.error = FindEngine::compile_error(&self.query).unwrap_or_default();
        self.current_match = self.current_match.min(self.matches.len().saturating_sub(1));
    }

    /// Goes to the next or previous match, around the ends, and returns it.
    pub fn step(&mut self, forward: bool) -> Option<&Match> {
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
                && plan.revision == revision
        });
        if !continues {
            self.replace_all_plan = (!self.matches.is_empty()).then(|| ReplaceAllPlan {
                query: self.query.clone(),
                replacement: self.replace_text.clone(),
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
        if batch.is_none() {
            self.forget_replace_all();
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
        let shift =
            |offset: usize| usize::try_from(offset as i128 + i128::from(self.byte_delta)).ok();
        let mut byte_delta = 0;
        let matches = originals
            .iter()
            .map(|original| {
                let range = &original.byte_range;
                byte_delta += self.replacement.len() as i64 - range.len() as i64;
                Some(Match {
                    byte_range: shift(range.start)?..shift(range.end)?,
                    ..original.clone()
                })
            })
            .collect::<Option<_>>()?;
        Some(ReplaceBatch {
            matches,
            replacement: self.replacement.clone(),
            next_match,
            byte_delta,
        })
    }
}
