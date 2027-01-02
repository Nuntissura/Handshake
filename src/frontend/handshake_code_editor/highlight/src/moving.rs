//! Spans that move along with the edits of the text until new ones are there.

use std::ops::Range;

use crate::{HighlightSpan, SpanWindow};

/// With more edits at different places the spans are moved for good, so that a question stays quick.
const MOST_EDITS: usize = 64;

/// One stretch of a text that was replaced, in bytes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Edit {
    pub start: usize,
    /// The end of the stretch in the old text and in the new one.
    pub old_end: usize,
    pub new_end: usize,
}

impl Edit {
    /// The one stretch in which two texts differ, or `None` for equal texts. The ends are on characters in both.
    pub(crate) fn between(old: &[u8], new: &[u8]) -> Option<Self> {
        let inside = |text: &[u8], at: usize| text.get(at).is_some_and(|byte| byte & 0xC0 == 0x80);
        let mut start = same_start(old, new);
        if start == old.len() && start == new.len() {
            return None;
        }
        while start > 0 && (inside(old, start) || inside(new, start)) {
            start -= 1;
        }
        let mut behind = same_end(&old[start..], &new[start..]);
        while behind > 0 && inside(old, old.len() - behind) {
            behind -= 1;
        }
        Some(Self {
            start,
            old_end: old.len() - behind,
            new_end: new.len() - behind,
        })
    }

    /// This edit and then `next` as one, when they touch.
    fn with(self, next: Edit) -> Option<Self> {
        if next.start > self.new_end || next.old_end < self.start {
            return None;
        }
        let end = self.new_end.max(next.old_end);
        Some(Self {
            start: self.start.min(next.start),
            old_end: self.old_end + (end - self.new_end),
            new_end: next.new_end + (end - next.old_end),
        })
    }

    /// Where a span is after the edit. One that the edit lies in grows or shrinks; the edited text itself has none.
    pub(crate) fn moved(&self, range: &Range<usize>) -> Range<usize> {
        let start = if range.start >= self.old_end {
            range.start - self.old_end + self.new_end
        } else if range.start > self.start {
            self.new_end
        } else {
            range.start
        };
        let end = if range.end >= self.old_end {
            range.end - self.old_end + self.new_end
        } else {
            range.end.min(self.start)
        };
        start..end.max(start)
    }

    /// The stretch of the old text that can have moved into `range`.
    fn before(&self, range: Range<usize>) -> Range<usize> {
        let start = if range.start >= self.new_end {
            range.start - self.new_end + self.old_end
        } else {
            range.start.min(self.start)
        };
        let end = if range.end >= self.new_end {
            range.end - self.new_end + self.old_end
        } else if range.end > self.start {
            self.old_end
        } else {
            range.end
        };
        start..end
    }
}

const BLOCK: usize = 4096;

fn same_start(a: &[u8], b: &[u8]) -> usize {
    let blocks = a.chunks_exact(BLOCK).zip(b.chunks_exact(BLOCK));
    let same = blocks.take_while(|(a, b)| a == b).count() * BLOCK;
    let rest = a[same..].iter().zip(&b[same..]);
    same + rest.take_while(|(a, b)| a == b).count()
}

fn same_end(a: &[u8], b: &[u8]) -> usize {
    let blocks = a.rchunks_exact(BLOCK).zip(b.rchunks_exact(BLOCK));
    let same = blocks.take_while(|(a, b)| a == b).count() * BLOCK;
    let rest = a[..a.len() - same].iter().rev();
    let rest = rest.zip(b[..b.len() - same].iter().rev());
    same + rest.take_while(|(a, b)| a == b).count()
}

/// Spans of an earlier text and the edits since then.
#[derive(Default)]
pub(crate) struct Moving {
    spans: Vec<HighlightSpan>,
    edits: Vec<Edit>,
}

impl Moving {
    pub fn new(spans: Vec<HighlightSpan>) -> Self {
        let edits = Vec::new();
        Self { spans, edits }
    }

    pub fn edit(&mut self, edit: Edit) {
        if let Some(last) = self.edits.last_mut() {
            if let Some(both) = last.with(edit) {
                *last = both;
                return;
            }
        }
        self.edits.push(edit);
        if self.edits.len() > MOST_EDITS {
            self.spans = self.all();
            self.edits.clear();
        }
    }

    pub fn len(&self) -> usize {
        self.spans.len()
    }

    pub fn all(&self) -> Vec<HighlightSpan> {
        self.spans
            .iter()
            .filter_map(|span| self.now(span))
            .collect()
    }

    /// The spans that reach into `range`.
    pub fn window(&self, range: Range<usize>) -> SpanWindow {
        let edits = self.edits.iter().rev();
        let old = edits.fold(range.clone(), |range, edit| edit.before(range));
        let first = self
            .spans
            .partition_point(|span| span.byte_range.end < old.start);
        let held = self.spans[first..].iter();
        let held = held.take_while(|span| span.byte_range.start <= old.end);
        let spans = held
            .filter_map(|span| self.now(span))
            .filter(|span| span.byte_range.start < range.end && span.byte_range.end > range.start);
        SpanWindow::from_spans(spans.collect())
    }

    fn now(&self, span: &HighlightSpan) -> Option<HighlightSpan> {
        let start = span.byte_range.clone();
        let edits = self.edits.iter();
        let byte_range = edits.fold(start, |range, edit| edit.moved(&range));
        let scope = span.scope;
        (!byte_range.is_empty()).then_some(HighlightSpan { byte_range, scope })
    }
}
