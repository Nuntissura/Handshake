//! Changing the text at several places at once and keeping cursors and closing marks where they belong.

use std::ops::Range;

use handshake_code_editor_highlight::Edit;
use handshake_text_mechanics::buffer::TextBuffer;
use handshake_text_mechanics::cursor::Cursor;

use crate::{Place, Typing};

/// On which side of new text a cursor at its place goes.
#[derive(Clone, Copy, PartialEq)]
enum Side {
    /// A caret goes behind the text; a selection takes it in.
    Usual,
    Before,
    Behind,
}

/// `range` becomes `text`.
pub(crate) struct Replace {
    pub range: Range<usize>,
    pub text: String,
    cursor: Side,
}

impl Replace {
    pub fn new(range: Range<usize>, text: impl Into<String>) -> Self {
        Self {
            range,
            text: text.into(),
            cursor: Side::Usual,
        }
    }

    /// An opening mark: every cursor at `at` goes behind it.
    pub fn opening(at: usize, text: impl Into<String>) -> Self {
        Self {
            cursor: Side::Behind,
            ..Self::new(at..at, text)
        }
    }

    /// A closing mark: every cursor at `at` stays before it.
    pub fn closing(at: usize, text: impl Into<String>) -> Self {
        Self {
            cursor: Side::Before,
            ..Self::new(at..at, text)
        }
    }
}

/// What one cursor does: `range` becomes `text`; `anchor` and `head` count from the start of `text`.
pub(crate) struct Change {
    pub range: Range<usize>,
    pub text: String,
    pub anchor: usize,
    pub head: usize,
}

impl Change {
    /// The caret ends behind the text.
    pub fn typed(range: Range<usize>, text: impl Into<String>) -> Self {
        let text = text.into();
        let end = text.len();
        Self::with_caret(range, text, end)
    }

    pub fn with_caret(range: Range<usize>, text: String, head: usize) -> Self {
        let anchor = head;
        Self {
            range,
            text,
            anchor,
            head,
        }
    }
}

/// Where byte `at` is after `edits`. `behind` says whether it usually goes behind text that is put in at `at`.
pub(crate) fn moved(at: usize, edits: &[Replace], behind: bool) -> usize {
    let mut place = at;
    for Replace {
        range,
        text,
        cursor,
    } in edits
    {
        let goes_behind = match cursor {
            Side::Usual => behind,
            Side::Before => false,
            Side::Behind => true,
        };
        let before = range.end < at || (range.end == at && (goes_behind || !range.is_empty()));
        if before {
            place = place + text.len() - range.len();
        } else if range.start < at {
            // Inside replaced text: as far into the new text.
            return place + range.start + text.len().min(at - range.start) - at;
        } else {
            break;
        }
    }
    place
}

/// The cursor after `edits`. Text put in at the start of a selection becomes part of it; a caret stays behind.
pub(crate) fn moved_cursor(cursor: &Cursor, edits: &[Replace]) -> Cursor {
    let caret = !cursor.is_selection();
    let end = |at: usize| moved(at, edits, caret || at == cursor.max());
    Cursor::selection(end(cursor.anchor), end(cursor.head))
}

impl Typing {
    /// Makes `edits`, which are in the order of the text. Returns how many places changed, or
    /// `None`, with nothing changed, when two of them overlap or one does not fit the text.
    pub(crate) fn replace(&mut self, edits: &[Replace], buffer: &mut TextBuffer) -> Option<usize> {
        let fits = |edit: &Replace| {
            edit.range.start <= edit.range.end
                && buffer.byte_to_char(edit.range.start).is_some()
                && buffer.byte_to_char(edit.range.end).is_some()
        };
        let in_order = edits
            .windows(2)
            .all(|pair| pair[0].range.end <= pair[1].range.start);
        if !in_order || !edits.iter().all(fits) {
            return None;
        }
        let mut places = 0;
        for Replace { range, text, .. } in edits.iter().rev() {
            if range.len() == text.len() && buffer.byte_slice_to_string(range.clone()) == *text {
                continue;
            }
            places += 1;
            self.made.push(Edit {
                start: range.start,
                old_end: range.end,
                new_end: range.start + text.len(),
            });
            // Both ends were checked above, so neither call can fail halfway.
            if !range.is_empty() {
                buffer.delete(range.clone()).ok()?;
            }
            if !text.is_empty() {
                buffer.insert(range.start, text).ok()?;
            }
        }
        self.closers
            .retain(|&closer| !edits.iter().any(|edit| edit.range.contains(&closer)));
        for closer in &mut self.closers {
            *closer = moved(*closer, edits, true);
        }
        self.length = buffer.len_bytes();
        Some(places)
    }

    /// Makes `edits` and moves the cursors along.
    pub(crate) fn replace_and_follow(&mut self, edits: &[Replace], place: &mut Place) -> usize {
        let Some(places) = self.replace(edits, place.buffer) else {
            return 0;
        };
        let old = place.selections.cursors.cursors();
        let cursors = old
            .iter()
            .map(|cursor| moved_cursor(cursor, edits))
            .collect();
        place.selections.cursors.set_cursors(cursors, place.buffer);
        places
    }

    /// Makes one change per cursor, in any order. Returns the number of changed places and where each head is
    /// afterwards, or `None`, with nothing changed, when the changes do not fit together.
    pub(crate) fn change(
        &mut self,
        changes: Vec<Change>,
        place: &mut Place,
    ) -> Option<(usize, Vec<usize>)> {
        let mut order: Vec<usize> = (0..changes.len()).collect();
        order.sort_by_key(|&index| (changes[index].range.start, changes[index].range.end));
        let mut edits: Vec<Replace> = Vec::with_capacity(changes.len());
        let mut cursors = Vec::with_capacity(changes.len());
        let mut heads = vec![0; changes.len()];
        let mut changes: Vec<Option<Change>> = changes.into_iter().map(Some).collect();
        let mut shift = 0isize;
        for index in order {
            let mut change = changes[index].take()?;
            let taken = edits.last().map_or(0, |edit| edit.range.end);
            if change.range.start < taken {
                // Two carets that delete the same text delete it once.
                if !change.text.is_empty() {
                    return None;
                }
                change.range = taken..change.range.end.max(taken);
            }
            let start = change.range.start.checked_add_signed(shift)?;
            heads[index] = start + change.head;
            cursors.push(Cursor::selection(
                start + change.anchor,
                start + change.head,
            ));
            shift += change.text.len() as isize - change.range.len() as isize;
            edits.push(Replace::new(change.range, change.text));
        }
        let places = self.replace(&edits, place.buffer)?;
        place.selections.cursors.set_cursors(cursors, place.buffer);
        Some((places, heads))
    }

    /// Makes one change per cursor and returns the number of changed places.
    pub(crate) fn change_all(&mut self, changes: Vec<Change>, place: &mut Place) -> usize {
        self.change(changes, place).map_or(0, |(places, _)| places)
    }
}
