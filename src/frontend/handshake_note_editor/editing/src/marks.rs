//! Signs around marked text.

use std::ops::Range;

use handshake_note_structure::{Colour, Piece, Structure, What};

use crate::{Change, Selection};

/// A mark that is a pair of signs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mark {
    Bold,
    Italic,
    Strike,
    Underline,
    Code,
    Highlight,
    Comment,
}

impl Mark {
    fn signs(self) -> (&'static str, &'static str) {
        match self {
            Self::Bold => ("**", "**"),
            Self::Italic => ("*", "*"),
            Self::Strike => ("~~", "~~"),
            Self::Underline => ("<u>", "</u>"),
            Self::Code => ("`", "`"),
            Self::Highlight => ("==", "=="),
            Self::Comment => ("%%", "%%"),
        }
    }

    fn is(self, what: &What) -> bool {
        matches!(
            (self, what),
            (Self::Bold, What::Strong)
                | (Self::Italic, What::Emphasis)
                | (Self::Strike, What::Strike)
                | (Self::Underline, What::Underline)
                | (Self::Code, What::Code)
                | (Self::Highlight, What::Highlight(_))
                | (Self::Comment, What::Comment)
        )
    }

    fn label(self) -> &'static str {
        match self {
            Self::Bold => "Bold",
            Self::Italic => "Italic",
            Self::Strike => "Strikethrough",
            Self::Underline => "Underline",
            Self::Code => "Inline Code",
            Self::Highlight => "Highlight",
            Self::Comment => "Comment",
        }
    }
}

/// The innermost piece of this mark around the whole selection.
fn around<'a>(note: &'a Structure, selection: &Range<usize>, mark: Mark) -> Option<(usize, &'a Piece)> {
    let holds = |(start, piece): &(usize, &Piece)| {
        mark.is(&piece.what) && start + piece.range.start <= selection.start && selection.end <= start + piece.range.end
    };
    note.pieces_at(selection.start).into_iter().rfind(holds)
}

/// The word at a cursor, or the selection without the white space at its ends.
fn target(text: &str, selection: Range<usize>) -> Range<usize> {
    if !selection.is_empty() {
        let own = &text[selection.clone()];
        let start = selection.start + own.len() - own.trim_start().len();
        return start..(start + own.trim().len()).max(start);
    }
    let word = |character: &char| character.is_alphanumeric() || *character == '_';
    let before: usize = text[..selection.start].chars().rev().take_while(word).map(char::len_utf8).sum();
    let behind: usize = text[selection.start..].chars().take_while(word).map(char::len_utf8).sum();
    // At the edge of a word nothing is meant but the place itself.
    if before == 0 || behind == 0 {
        return selection;
    }
    selection.start - before..selection.start + behind
}

/// The parts of a selection in each line: a mark does not go over the end of a paragraph.
fn by_line(text: &str, range: Range<usize>) -> Vec<Range<usize>> {
    let mut at = range.start;
    let parts = text[range.clone()].split('\n').map(|part| {
        let own = at..at + part.len();
        at += part.len() + 1;
        target(text, own)
    });
    let parts: Vec<_> = parts.filter(|part| !part.is_empty()).collect();
    if parts.is_empty() { vec![range] } else { parts }
}

/// Puts a mark around each selection, or takes it away where it is.
pub fn toggle_mark(note: &Structure, selections: &[Selection], mark: Mark) -> Option<Change> {
    wrap(note, selections, mark, None, mark.label())
}

/// Highlights each selection in a colour; None is the usual one. A highlight that is there gets the colour.
pub fn highlight(note: &Structure, selections: &[Selection], colour: Option<Colour>) -> Option<Change> {
    wrap(note, selections, Mark::Highlight, Some(colour.map_or("", Colour::sign)), "Highlight Colour")
}

/// `colour`: the sign behind `==`. With it a highlight that is there is changed and not taken away.
fn wrap(
    note: &Structure,
    selections: &[Selection],
    mark: Mark,
    colour: Option<&str>,
    what: &'static str,
) -> Option<Change> {
    let (open, close) = mark.signs();
    let open = format!("{open}{}", colour.unwrap_or_default());
    let (mut edits, mut empty) = (Vec::new(), None);
    for selection in selections {
        let range = selection.range();
        if let Some((start, piece)) = around(note, &range, mark) {
            let here = |range: &Range<usize>| start + range.start..start + range.end;
            match colour {
                // `==` has two bytes; the rest of the opening sign is the colour.
                Some(sign) => edits.push((here(&(piece.open.start + 2..piece.open.end)), sign.to_owned())),
                None => edits.extend([(here(&piece.open), String::new()), (here(&piece.close), String::new())]),
            }
            continue;
        }
        let place = target(note.text(), range);
        if place.is_empty() && selections.len() == 1 {
            empty = Some(place.start);
            break;
        }
        for part in by_line(note.text(), place) {
            edits.push((part.start..part.start, open.clone()));
            edits.push((part.end..part.end, close.to_owned()));
        }
    }
    if let Some(at) = empty {
        // Nothing to mark: the signs, with the cursor between them.
        let change = Change::new(what, vec![(at..at, format!("{open}{close}"))])?;
        return Some(change.select(vec![Selection::caret(at + open.len())]));
    }
    Some(Change::new(what, edits)?.keep(selections))
}

/// `[text]()` with the cursor in the brackets, or `[](address)` when an address is selected.
pub fn insert_link(note: &Structure, selection: Selection) -> Option<Change> {
    let range = selection.range();
    let own = &note.text()[range.clone()];
    let address = own.contains("://") && !own.contains(char::is_whitespace);
    let (text, caret) = if address { (format!("[]({own})"), 1) } else { (format!("[{own}]()"), own.len() + 3) };
    let at = range.start + caret;
    Some(Change::new("Insert Link", vec![(range, text)])?.select(vec![Selection::caret(at)]))
}
