//! Joins two versions of a list, such as the blocks of a note, when no common earlier version is known. Every
//! difference needs a choice before there is a result.

use std::ops::Range;

use handshake_diff_merge::{DiffEngine, DiffStatus, MergeChoice};

/// A run of items that is the same in both versions, or that differs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Part {
    /// The place in the local version.
    Same(Range<usize>),
    Differs { stored: Range<usize>, local: Range<usize>, chosen: Option<MergeChoice> },
}

pub struct TwoVersions<T> {
    stored: Vec<T>,
    local: Vec<T>,
    parts: Vec<Part>,
}

impl<T: Clone> TwoVersions<T> {
    /// `line` gives an item as text without a line end. Items with the same text count as the same.
    pub fn new(stored: Vec<T>, local: Vec<T>, line: impl Fn(&T) -> String) -> Self {
        let lines = |items: &[T]| items.iter().map(|item| line(item) + "\n").collect::<String>();
        let parts = DiffEngine::diff_text(&lines(&stored), &lines(&local))
            .into_iter()
            .map(|block| match block.status {
                DiffStatus::Equal => Part::Same(block.right_lines),
                _ => Part::Differs { stored: block.left_lines, local: block.right_lines, chosen: None },
            })
            .collect();
        Self { stored, local, parts }
    }

    pub fn parts(&self) -> &[Part] {
        &self.parts
    }

    pub fn stored(&self, place: &Range<usize>) -> &[T] {
        &self.stored[place.clone()]
    }

    pub fn local(&self, place: &Range<usize>) -> &[T] {
        &self.local[place.clone()]
    }

    /// Does nothing for a part that is the same in both versions.
    pub fn choose(&mut self, part: usize, choice: MergeChoice) {
        if let Some(Part::Differs { chosen, .. }) = self.parts.get_mut(part) {
            *chosen = Some(choice);
        }
    }

    /// How many differences still need a choice.
    pub fn open(&self) -> usize {
        self.parts.iter().filter(|part| matches!(part, Part::Differs { chosen: None, .. })).count()
    }

    /// The joined list, once every difference has a choice. With both, the local items come first.
    pub fn merged(&self) -> Option<Vec<T>> {
        let mut out = Vec::new();
        for part in &self.parts {
            match part {
                Part::Same(local) => out.extend_from_slice(self.local(local)),
                Part::Differs { stored, local, chosen } => {
                    let choice = (*chosen)?;
                    if choice != MergeChoice::Remote {
                        out.extend_from_slice(self.local(local));
                    }
                    if choice != MergeChoice::Local {
                        out.extend_from_slice(self.stored(stored));
                    }
                }
            }
        }
        Some(out)
    }
}
