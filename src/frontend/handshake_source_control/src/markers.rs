//! Changed lines in the margin of the editor.

use std::ops::Range;

use handshake_git::lines::{changed_blocks, split, Block, Selection};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MarkerKind {
    Added,
    Changed,
    /// Lines are gone above the first line of the marker.
    Removed,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Marker {
    pub kind: MarkerKind,
    /// Lines in the editor, counted from 0; empty for `Removed`.
    pub lines: Range<usize>,
    block: Block,
}

/// Replace whole lines, counted from 0. An empty range inserts before its start.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TextEdit {
    pub lines: Range<usize>,
    pub text: String,
}

/// The text of the editor against the text that Git holds: the staged one, or the committed one.
#[derive(Debug, Default)]
pub struct Markers {
    stored: String,
    pub all: Vec<Marker>,
}

impl Markers {
    pub fn new(stored: String, editor: &str) -> Self {
        let mut markers = Self { stored, all: Vec::new() };
        markers.update(editor);
        markers
    }

    /// After an edit.
    pub fn update(&mut self, editor: &str) {
        // An editor can hold its text with other line ends than the disk.
        let lines = |text: &str| -> Vec<Vec<u8>> {
            split(text.as_bytes()).into_iter().map(without_carriage_return).collect()
        };
        let (old, new) = (lines(&self.stored), lines(editor));
        let old: Vec<&[u8]> = old.iter().map(Vec::as_slice).collect();
        let new: Vec<&[u8]> = new.iter().map(Vec::as_slice).collect();
        self.all = changed_blocks(&old, &new)
            .into_iter()
            .map(|block| Marker {
                kind: match (block.old.is_empty(), block.new.is_empty()) {
                    (true, _) => MarkerKind::Added,
                    (_, true) => MarkerKind::Removed,
                    _ => MarkerKind::Changed,
                },
                lines: block.new.clone(),
                block,
            })
            .collect();
    }

    /// The marker at a line.
    pub fn at(&self, line: usize) -> Option<&Marker> {
        self.all.iter().find(|marker| marker.lines.contains(&line) || (marker.lines.is_empty() && marker.lines.start == line))
    }

    /// The next one below a line, or else the first.
    pub fn next(&self, line: usize) -> Option<&Marker> {
        self.all.iter().find(|marker| marker.lines.start > line).or(self.all.first())
    }

    /// The next one above a line, or else the last.
    pub fn previous(&self, line: usize) -> Option<&Marker> {
        self.all.iter().rev().find(|marker| marker.lines.start < line).or(self.all.last())
    }

    /// The lines that stood there, for the comparison inside the editor.
    pub fn old_text(&self, marker: &Marker) -> String {
        self.stored.split_inclusive('\n').skip(marker.block.old.start).take(marker.block.old.len()).collect()
    }

    /// Put the old lines back. This is an edit in the editor, so undo brings the new ones back.
    pub fn put_back(&self, marker: &Marker) -> TextEdit {
        TextEdit { lines: marker.lines.clone(), text: self.old_text(marker) }
    }

    /// The lines to stage. Only right when the text is saved and was compared with the staged text.
    pub fn selection(marker: &Marker) -> Selection {
        Selection::of_block(&marker.block)
    }
}

fn without_carriage_return(line: &[u8]) -> Vec<u8> {
    match line.strip_suffix(b"\r\n") {
        Some(text) => [text, b"\n"].concat(),
        None => line.to_vec(),
    }
}
