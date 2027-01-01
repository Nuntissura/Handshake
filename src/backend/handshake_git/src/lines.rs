//! Comparing texts by line, and taking over only some of the changed lines.

use std::{collections::BTreeSet, ops::Range};

/// The lines of a text, each with its line end. The last one may have none.
pub fn split(text: &[u8]) -> Vec<&[u8]> {
    text.split_inclusive(|byte| *byte == b'\n').collect()
}

/// Lines that differ: `old` was replaced by `new`. One of them can be empty. Counted from 0.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Block {
    pub old: Range<usize>,
    pub new: Range<usize>,
}

pub fn changed_blocks(old: &[&[u8]], new: &[&[u8]]) -> Vec<Block> {
    let mut blocks: Vec<Block> = Vec::new();
    for part in similar::capture_diff_slices(similar::Algorithm::Myers, old, new) {
        if part.tag() == similar::DiffTag::Equal {
            continue;
        }
        match blocks.last_mut() {
            Some(last) if last.old.end == part.old_range().start && last.new.end == part.new_range().start => {
                last.old.end = part.old_range().end;
                last.new.end = part.new_range().end;
            }
            _ => blocks.push(Block { old: part.old_range(), new: part.new_range() }),
        }
    }
    blocks
}

/// Chosen changed lines, by line number from 1: `removed` in the old text, `added` in the new one.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Selection {
    #[serde(default)]
    pub removed: BTreeSet<u32>,
    #[serde(default)]
    pub added: BTreeSet<u32>,
}

impl Selection {
    pub fn is_empty(&self) -> bool {
        self.removed.is_empty() && self.added.is_empty()
    }

    pub fn of_block(block: &Block) -> Self {
        let numbers = |range: &Range<usize>| range.clone().map(|line| line as u32 + 1).collect();
        Self { removed: numbers(&block.old), added: numbers(&block.new) }
    }

    /// Every chosen line is one that changed.
    pub fn fits(&self, blocks: &[Block]) -> bool {
        let inside = |line: &u32, range: fn(&Block) -> &Range<usize>| {
            *line > 0 && blocks.iter().any(|block| range(block).contains(&(*line as usize - 1)))
        };
        self.removed.iter().all(|line| inside(line, |block| &block.old))
            && self.added.iter().all(|line| inside(line, |block| &block.new))
    }
}

/// Where a line of a result comes from, counted from 0.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Piece {
    Old(usize),
    New(usize),
}

/// The old text with only the chosen changes.
pub fn take_over(blocks: &[Block], new_len: usize, chosen: &Selection) -> Vec<Piece> {
    blend(blocks, new_len, |old| !chosen.removed.contains(&old), |new| chosen.added.contains(&new))
}

/// The new text without the chosen changes.
pub fn undo(blocks: &[Block], new_len: usize, chosen: &Selection) -> Vec<Piece> {
    blend(blocks, new_len, |old| chosen.removed.contains(&old), |new| !chosen.added.contains(&new))
}

/// In a block the first old line stands before the first new one, then the second of each, and so on. A line that
/// was replaced is then put back in its own place.
fn blend(
    blocks: &[Block],
    new_len: usize,
    old_stays: impl Fn(u32) -> bool,
    new_stays: impl Fn(u32) -> bool,
) -> Vec<Piece> {
    let mut pieces = Vec::with_capacity(new_len);
    let mut at = 0;
    for block in blocks {
        pieces.extend((at..block.new.start).map(Piece::New));
        for step in 0..block.old.len().max(block.new.len()) {
            let (old, new) = (block.old.start + step, block.new.start + step);
            if old < block.old.end && old_stays(old as u32 + 1) {
                pieces.push(Piece::Old(old));
            }
            if new < block.new.end && new_stays(new as u32 + 1) {
                pieces.push(Piece::New(new));
            }
        }
        at = block.new.end;
    }
    pieces.extend((at..new_len).map(Piece::New));
    pieces
}

/// Put lines together. A line without a line end that is no longer the last one gets `line_end`.
pub fn join<'a>(lines: impl IntoIterator<Item = &'a [u8]>, line_end: &[u8]) -> Vec<u8> {
    let mut text: Vec<u8> = Vec::new();
    for line in lines {
        if text.last().is_some_and(|last| *last != b'\n') {
            text.extend_from_slice(line_end);
        }
        text.extend_from_slice(line);
    }
    text
}
