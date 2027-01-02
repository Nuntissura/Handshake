//! What the commands of a note do to its exact Markdown text. Each gives the changes and where the selections stand after
//! them; who applies them keeps undo and says who did it. Bytes that a command does not name stay as they are.

mod footnotes;
mod lines;
mod marks;

use std::ops::Range;

pub use footnotes::{insert_footnote, insert_inline_footnote, renumber_footnotes};
pub use lines::{
    change_callout_type, delete_lines, enter, insert_callout, insert_rule, set_code_block, set_heading, shift_item, tick,
    tick_at, toggle_lines, Prefix,
};
pub use marks::{highlight, insert_link, toggle_mark, Mark};

/// One selection: where it began and where its cursor is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Selection {
    pub anchor: usize,
    pub head: usize,
}

impl Selection {
    pub fn caret(at: usize) -> Self {
        Self { anchor: at, head: at }
    }

    pub fn range(self) -> Range<usize> {
        self.anchor.min(self.head)..self.anchor.max(self.head)
    }
}

/// What a command does.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Change {
    /// In the words of the history.
    pub what: &'static str,
    /// In order and without overlap, all in the text before the change.
    pub edits: Vec<(Range<usize>, String)>,
    /// In the text after it. Empty: the selections move along with the text.
    pub selections: Vec<Selection>,
}

impl Change {
    fn new(what: &'static str, mut edits: Vec<(Range<usize>, String)>) -> Option<Self> {
        edits.sort_by_key(|(range, _)| (range.start, range.end));
        edits.dedup();
        (!edits.is_empty()).then_some(Self { what, edits, selections: Vec::new() })
    }

    fn select(mut self, selections: Vec<Selection>) -> Self {
        self.selections = selections;
        self
    }

    /// Where the byte `at` is after the change. `behind`: text that is put in right there comes before it.
    fn after(&self, at: usize, behind: bool) -> usize {
        let (mut more, mut less) = (0, 0);
        for (range, text) in &self.edits {
            if range.end < at || (range.end == at && (behind || range.start < at)) {
                more += text.len();
                less += range.len();
            } else if range.start < at {
                return range.start + more - less + text.len();
            }
        }
        at + more - less
    }

    /// The selections stay on the text that they were on.
    fn keep(self, selections: &[Selection]) -> Self {
        let kept = selections.iter().map(|one| {
            let range = one.range();
            let (start, end) = (self.after(range.start, true), self.after(range.end, range.is_empty()));
            let (start, end) = (start.min(end), end.max(start));
            if one.anchor <= one.head { Selection { anchor: start, head: end } } else { Selection { anchor: end, head: start } }
        });
        let kept = kept.collect();
        self.select(kept)
    }
}
