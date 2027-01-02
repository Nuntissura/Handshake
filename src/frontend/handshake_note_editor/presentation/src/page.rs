//! Which lines of a note are shown, in order.

use std::ops::Range;

use handshake_note_structure::{Block, Frame, Kind, Structure, What};

use crate::callouts::CalloutTypes;
use crate::folds::Folds;
use crate::row::Row;
use crate::View;

/// One line on the page.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Place {
    /// A line of the text: the start of its block and its number there.
    Line { block: usize, line: usize },
    /// The line between the text and the footnotes of a reading view.
    FootnotesBegin,
    /// A footnote that is written in a sentence, at the end of a reading view.
    Footnote { text: Range<usize>, number: usize },
}

/// A note as one view shows it now.
#[derive(Clone, Copy)]
pub struct Page<'a> {
    pub note: &'a Structure,
    pub view: View,
    pub folds: &'a Folds,
    pub types: &'a CalloutTypes,
    /// The selections, in order; empty while the keyboard is elsewhere. Signs beside them are shown.
    pub cursors: &'a [Range<usize>],
}

impl Page<'_> {
    /// Whether a selection touches `range` or stands beside it.
    pub(crate) fn touched(&self, range: &Range<usize>) -> bool {
        self.view == View::Layout && self.cursors.iter().any(|one| one.start <= range.end && range.start <= one.end)
    }

    /// Whether a callout is shown with its text. One with a cursor in its text is.
    pub(crate) fn is_open(&self, block: usize, of: &Block, callout: usize) -> bool {
        let callout = &of.callouts[callout];
        let title = &of.lines[callout.lines.start].range;
        let text = block + title.end + 1..block + of.lines[callout.lines.end - 1].range.end;
        self.view == View::Source
            || self.folds.is_open(block + title.start, callout.open)
            || (text.start <= text.end && self.touched(&text))
    }

    /// Every line that is shown. In a reading view the footnotes stand at the end.
    pub fn places(&self) -> Vec<Place> {
        let mut shown = Vec::new();
        let footnotes = if self.view == View::Reading { self.note.footnotes() } else { &[] };
        let moved: Vec<&Range<usize>> =
            footnotes.iter().filter(|one| !one.label.is_empty()).filter_map(|one| one.text.as_ref()).collect();
        for (start, block) in self.note.blocks(0..self.note.text().len()) {
            let open: Vec<bool> = (0..block.callouts.len()).map(|callout| self.is_open(start, block, callout)).collect();
            let mut blank = false;
            for (number, line) in block.lines.iter().enumerate() {
                let folded = line.frames.iter().any(|frame| match frame {
                    Frame::Callout(callout) => !open[*callout] && line.kind != Kind::CalloutTitle(*callout),
                    Frame::Quote => false,
                });
                let here = start + line.range.start;
                let hidden = self.view == View::Reading
                    && (matches!(line.kind, Kind::Fence(_) | Kind::HeadingUnderline)
                        || (blank && line.kind == Kind::Blank)
                        || in_comment(block, &line.range)
                        || moved.iter().any(|text| text.start <= here && here < text.end));
                if folded || hidden {
                    continue;
                }
                blank = line.kind == Kind::Blank;
                shown.push(Place::Line { block: start, line: number });
            }
        }
        if footnotes.iter().any(|one| one.text.is_some()) {
            shown.push(Place::FootnotesBegin);
        }
        for footnote in footnotes {
            let Some(text) = &footnote.text else { continue };
            if footnote.label.is_empty() {
                shown.push(Place::Footnote { text: text.clone(), number: footnote.number });
                continue;
            }
            for (start, block) in self.note.blocks(text.clone()) {
                let lines = block.lines.iter().enumerate();
                let inside = lines.filter(|(_, line)| text.contains(&(start + line.range.start)));
                shown.extend(inside.map(|(line, _)| Place::Line { block: start, line }));
            }
        }
        shown
    }

    /// How a line looks. None: the place is of another text.
    pub fn row(&self, place: &Place) -> Option<Row> {
        match place {
            Place::Line { block, line } => {
                let (start, of) = self.note.block_at(*block).filter(|(start, _)| start == block)?;
                Some(Row::of_line(self, start, of, *line, of.lines.get(*line)?))
            }
            Place::FootnotesBegin => Some(Row { rule: true, ..Row::default() }),
            Place::Footnote { text, number } => Some(Row::of_footnote(self, text.clone(), *number)),
        }
    }
}

/// A line that is nothing but comment.
fn in_comment(block: &Block, line: &Range<usize>) -> bool {
    let covers = |range: &Range<usize>| range.start <= line.start && line.end <= range.end;
    block.pieces.iter().any(|piece| piece.what == What::Comment && covers(&piece.range))
}
