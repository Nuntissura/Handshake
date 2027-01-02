//! The difference between two texts as one change of the protocol.

use lsp_types::{Position, Range};

/// Replaces `range` of the old text by `text`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Change {
    pub range: Range,
    pub text: String,
}

/// The one change that makes `new` out of `old`; `None` when they are equal.
pub fn change_between(old: &str, new: &str) -> Option<Change> {
    if old == new {
        return None;
    }
    let mut start = old.bytes().zip(new.bytes()).take_while(|(old, new)| old == new).count();
    while !splits_cleanly(old, start) || !splits_cleanly(new, start) {
        start -= 1;
    }
    let rest = old.len().min(new.len()) - start;
    let same_end = old.bytes().rev().zip(new.bytes().rev()).take(rest).take_while(|(old, new)| old == new).count();
    let (mut old_end, mut new_end) = (old.len() - same_end, new.len() - same_end);
    while !splits_cleanly(old, old_end) || !splits_cleanly(new, new_end) {
        old_end += 1;
        new_end += 1;
    }
    let from = position_after(Position::default(), &old[..start]);
    let to = position_after(from, &old[start..old_end]);
    Some(Change { range: Range::new(from, to), text: new[start..new_end].to_owned() })
}

/// A character and the two characters of a line end stay together: a position inside them does not exist.
fn splits_cleanly(text: &str, at: usize) -> bool {
    let bytes = text.as_bytes();
    let in_line_end = at > 0 && at < bytes.len() && bytes[at - 1] == b'\r' && bytes[at] == b'\n';
    text.is_char_boundary(at) && !in_line_end
}

/// The place after `text`, when it begins at `from`. Columns count UTF-16 units, as the protocol does.
pub(crate) fn position_after(from: Position, text: &str) -> Position {
    let lines = text.bytes().filter(|byte| *byte == b'\n').count() as u32;
    let last = text.rsplit('\n').next().unwrap_or_default();
    let units = last.encode_utf16().count() as u32;
    let before = if lines == 0 { from.character } else { 0 };
    Position::new(from.line + lines, before + units)
}

/// The protocol counts a lone carriage return as a line end and some servers do not. Such a text is always sent whole.
pub(crate) fn has_lone_carriage_return(text: &str) -> bool {
    let bytes = text.as_bytes();
    (0..bytes.len()).any(|at| bytes[at] == b'\r' && bytes.get(at + 1) != Some(&b'\n'))
}

/// The line `line`, without its line end.
pub(crate) fn line_of(text: &str, line: u32) -> Option<&str> {
    Some(text.split('\n').nth(line as usize)?.trim_end_matches('\r'))
}

/// The byte in `line` at the UTF-16 column `character`.
pub(crate) fn byte_at(line: &str, character: u32) -> usize {
    let mut units = 0;
    for (at, letter) in line.char_indices() {
        if units >= character {
            return at;
        }
        units += letter.len_utf16() as u32;
    }
    line.len()
}
