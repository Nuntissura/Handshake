//! What stands where in the Markdown text of a note, for showing and changing it. The blocks come from
//! `handshake_note_parse`; this crate adds the lines with their signs (`> `, `- `, `## `, fences) and the signs around
//! marked text, so that a screen can hide exactly these bytes. An edit works out only the blocks anew that it changed.
//!
//! Nothing here changes the text. What the parser does not know has no piece and is shown as it stands.

mod block;
mod inline;
mod line;

use std::cell::OnceCell;
use std::ops::Range;
use std::sync::Arc;

use handshake_note_parse::{Derived, I, K};

pub use block::{Block, Callout, CodeBlock};
pub use inline::{Colour, Piece, What};
pub use line::{Frame, Kind, Line, Sign, Signs};

/// A replaced stretch: `removed` bytes at `at` became `inserted` bytes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Replaced {
    pub at: usize,
    pub removed: usize,
    pub inserted: usize,
}

impl Replaced {
    /// Where the place `at` is after it. A place in the removed text goes to its start.
    pub fn moved(&self, at: usize) -> usize {
        if at <= self.at {
            at
        } else if at < self.at + self.removed {
            self.at
        } else {
            at - self.removed + self.inserted
        }
    }
}

/// A footnote of the note, in the order of the numbers.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Footnote {
    /// From 1, by the first place in the text that names it.
    pub number: usize,
    /// Empty for one that is written in the sentence.
    pub label: String,
    /// Every place that names it, `[^label]` or `^[text]`.
    pub named: Vec<Range<usize>>,
    /// Its whole definition, or the text of one written in the sentence. None: there is no text for it.
    pub text: Option<Range<usize>>,
}

/// The structure of one text.
pub struct Structure {
    text: String,
    derived: Derived,
    /// Where each segment of `derived` begins.
    starts: Vec<usize>,
    blocks: Vec<OnceCell<Arc<Block>>>,
    footnotes: OnceCell<Vec<Footnote>>,
}

impl Structure {
    pub fn new(text: String) -> Self {
        let derived = Derived::full(&text);
        let mut made = Self { text, derived, starts: Vec::new(), blocks: Vec::new(), footnotes: OnceCell::new() };
        made.blocks.resize_with(made.derived.segs.len(), OnceCell::new);
        made.find_starts();
        made
    }

    /// Replaces `removed` bytes at `at`. The places are on character boundaries of the text; otherwise nothing happens
    /// and the answer is false.
    pub fn edit(&mut self, at: usize, removed: usize, inserted: &str) -> bool {
        let Some(end) = at.checked_add(removed).filter(|end| *end <= self.text.len()) else {
            return false;
        };
        if !self.text.is_char_boundary(at) || !self.text.is_char_boundary(end) {
            return false;
        }
        self.text.replace_range(at..end, inserted);
        let changed = self.derived.edit(&self.text, at, removed, inserted.len());
        if changed.full {
            self.blocks.clear();
            self.blocks.resize_with(self.derived.segs.len(), OnceCell::new);
        } else {
            let new = std::iter::repeat_with(OnceCell::new).take(changed.added);
            self.blocks.splice(changed.first..changed.first + changed.removed, new);
        }
        self.find_starts();
        self.footnotes = OnceCell::new();
        true
    }

    fn find_starts(&mut self) {
        let mut at = 0;
        self.starts.clear();
        self.starts.extend(self.derived.segs.iter().map(|seg| {
            let start = at;
            at += seg.len as usize;
            start
        }));
    }

    pub fn text(&self) -> &str {
        &self.text
    }

    /// The top-level blocks that touch `range`, with the place where each begins. Places in a [`Block`] count from there.
    pub fn blocks(&self, range: Range<usize>) -> impl Iterator<Item = (usize, &Arc<Block>)> + '_ {
        let first = self.starts.partition_point(|start| *start <= range.start).saturating_sub(1);
        (first..self.starts.len())
            .take_while(move |index| self.starts[*index] < range.end.max(range.start + 1))
            .map(|index| (self.starts[index], self.block(index)))
    }

    /// The block that holds the byte `at`.
    pub fn block_at(&self, at: usize) -> Option<(usize, &Arc<Block>)> {
        self.blocks(at..at).next()
    }

    fn block(&self, index: usize) -> &Arc<Block> {
        self.blocks[index].get_or_init(|| {
            let (start, seg) = (self.starts[index], &self.derived.segs[index]);
            let last = index + 1 == self.starts.len();
            Arc::new(Block::read(&self.text[start..start + seg.len as usize], seg, last))
        })
    }

    /// The line that holds the byte `at`, with the start of its block.
    pub fn line_at(&self, at: usize) -> Option<(usize, &Arc<Block>, &Line)> {
        let (start, block) = self.block_at(at)?;
        let line = block.line_at(at - start)?;
        Some((start, block, line))
    }

    /// The pieces that `at` is in or beside, the outer ones first.
    pub fn pieces_at(&self, at: usize) -> Vec<(usize, &Piece)> {
        let near = at.saturating_sub(1)..at + 1;
        let found = self.blocks(near).flat_map(|(start, block)| block.pieces.iter().map(move |piece| (start, piece)));
        found.filter(|(start, piece)| start + piece.range.start <= at && at <= start + piece.range.end).collect()
    }

    /// All footnotes of the note, numbered as in a reading view.
    pub fn footnotes(&self) -> &[Footnote] {
        self.footnotes.get_or_init(|| self.read_footnotes())
    }

    fn read_footnotes(&self) -> Vec<Footnote> {
        let mut found: Vec<Footnote> = Vec::new();
        let mut texts: Vec<(String, Range<usize>)> = Vec::new();
        for (start, seg) in self.starts.iter().zip(&self.derived.segs) {
            for item in seg.items() {
                let range = start + item.start as usize..start + item.end as usize;
                let number = found.len() + 1;
                match item.k {
                    I::FootRef => {
                        let same = found.iter_mut().find(|one| !one.label.is_empty() && one.label.eq_ignore_ascii_case(&item.a));
                        match same {
                            Some(one) => one.named.push(range),
                            None => found.push(Footnote { number, label: item.a.clone(), named: vec![range], text: None }),
                        }
                    }
                    I::InlineFoot => {
                        let text = range.start + 2..range.end - 1;
                        found.push(Footnote { number, label: String::new(), named: vec![range], text: Some(text) });
                    }
                    I::FootDef => texts.push((item.a.clone(), range)),
                    _ => {}
                }
            }
        }
        for (label, range) in texts {
            let same = found.iter_mut().find(|one| !one.label.is_empty() && one.label.eq_ignore_ascii_case(&label));
            if let Some(one) = same.filter(|one| one.text.is_none()) {
                one.text = Some(range);
            }
        }
        found
    }

    /// The definitions in the text, also of footnotes that nothing names: the label and the whole definition.
    pub fn footnote_texts(&self) -> Vec<(String, Range<usize>)> {
        let all = self.starts.iter().zip(&self.derived.segs);
        all.flat_map(|(start, seg)| seg.items().iter().map(move |item| (start, item)))
            .filter(|(_, item)| item.k == I::FootDef)
            .map(|(start, item)| (item.a.clone(), start + item.start as usize..start + item.end as usize))
            .collect()
    }

    /// The headings with their level, for folding and an outline.
    pub fn headings(&self) -> Vec<(u8, Range<usize>)> {
        let all = self.starts.iter().zip(&self.derived.segs);
        all.flat_map(|(start, seg)| seg.nodes.iter().map(move |node| (start, node)))
            .filter_map(|(start, node)| match node.k {
                K::Heading(level) => Some((level, start + node.start as usize..start + node.end as usize)),
                _ => None,
            })
            .collect()
    }
}
