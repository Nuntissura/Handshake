use std::ops::Range;

use crate::{Problem, Severity};

/// A place in a text as the language server protocol counts: both from 0, columns in UTF-16 units.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Default)]
pub struct Place {
    pub line: u32,
    pub character: u32,
}

/// Turns bytes of a text into places.
pub(crate) struct Lines<'a> {
    text: &'a str,
    starts: Vec<usize>,
}

impl<'a> Lines<'a> {
    pub(crate) fn of(text: &'a str) -> Self {
        let after_ends = text.bytes().enumerate().filter(|(_, byte)| *byte == b'\n').map(|(at, _)| at + 1);
        Self { text, starts: std::iter::once(0).chain(after_ends).collect() }
    }

    fn place(&self, byte: usize) -> Place {
        let mut byte = byte.min(self.text.len());
        while !self.text.is_char_boundary(byte) {
            byte -= 1;
        }
        let line = self.starts.partition_point(|start| *start <= byte) - 1;
        let character = self.text[self.starts[line]..byte].encode_utf16().count();
        Place { line: line as u32, character: character as u32 }
    }

    /// The byte of the character number `character`, counted from the start of the text.
    pub(crate) fn byte_of_character(&self, character: usize) -> usize {
        self.text.char_indices().nth(character).map_or(self.text.len(), |(at, _)| at)
    }

    /// An empty range becomes one character long, so that it can be seen.
    pub(crate) fn problem(&self, range: Range<usize>, severity: Severity, message: impl Into<String>) -> Problem {
        let start = self.place(range.start);
        let mut end = self.place(range.end.max(range.start));
        if end == start {
            let next = self.text.get(range.start..).and_then(|rest| rest.chars().next());
            end.character += next.filter(|next| !next.is_control()).map_or(0, |next| next.len_utf16() as u32);
        }
        Problem { start, end, severity, message: message.into() }
    }
}
