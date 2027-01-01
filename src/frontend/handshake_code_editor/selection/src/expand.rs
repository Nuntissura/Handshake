//! Growing a selection to what encloses it, and back: the word, what is between brackets, each part of the
//! syntax tree, the whole text.

use std::ops::Range;

use handshake_text_mechanics::buffer::TextBuffer;
use handshake_text_mechanics::cursor::{Cursor, CursorSet};
use tree_sitter::{Node, Tree};

use crate::lines::{line_of, line_start, line_text, word_around};
use crate::Selections;

/// Without a tree, brackets are looked for this far on each side.
const REACH: usize = 200_000;

/// Each step of growing: the cursors before it and after it.
pub(crate) type Steps = Vec<(CursorSet, CursorSet)>;

fn is_around(outer: &Range<usize>, inner: &Range<usize>) -> bool {
    outer.start <= inner.start && inner.end <= outer.end && outer != inner
}

/// The parts of the tree around `held`, and between the marks that open and close them.
fn from_tree(held: &Range<usize>, tree: &Tree, into: &mut Vec<Range<usize>>) {
    let mut node = tree
        .root_node()
        .descendant_for_byte_range(held.start, held.end);
    while let Some(here) = node {
        into.push(here.byte_range());
        if let Some(inside) = between_marks(here) {
            into.push(inside);
        }
        node = here.parent();
    }
}

fn between_marks(node: Node) -> Option<Range<usize>> {
    let count = node.child_count();
    if count < 2 {
        return None;
    }
    let (first, last) = (node.child(0)?, node.child(count - 1)?);
    let pair = matches!(
        (first.kind(), last.kind()),
        ("(", ")")
            | ("[", "]")
            | ("{", "}")
            | ("<", ">")
            | ("\"", "\"")
            | ("'", "'")
            | ("`", "`")
            | ("string_start", "string_end")
            | ("start_tag", "end_tag")
    );
    pair.then(|| first.end_byte()..last.start_byte())
}

/// The nearest brackets around `held`, without and with the brackets themselves.
fn from_brackets(held: &Range<usize>, buffer: &TextBuffer, into: &mut Vec<Range<usize>>) {
    let mut open = Vec::new();
    let from = held.start.saturating_sub(REACH);
    let before = buffer.byte_slice_to_string(from..held.start);
    let base = held.start - before.len();
    let mut closed = Vec::new();
    for (at, character) in before.char_indices().rev() {
        match character {
            ')' | ']' | '}' => closed.push(character),
            '(' | '[' | '{' if closed.pop().is_none() => open.push((base + at, character)),
            _ => {}
        }
    }
    let after = buffer.byte_slice_to_string(held.end..(held.end + REACH).min(buffer.len_bytes()));
    let mut open = open.into_iter();
    let mut depth = 0usize;
    for (at, character) in after.char_indices() {
        match character {
            '(' | '[' | '{' => depth += 1,
            ')' | ']' | '}' if depth > 0 => depth -= 1,
            ')' | ']' | '}' => {
                let Some((start, opener)) = open.next() else {
                    return;
                };
                if matches!((opener, character), ('(', ')') | ('[', ']') | ('{', '}')) {
                    into.push(start + 1..held.end + at);
                    into.push(start..held.end + at + 1);
                }
            }
            _ => {}
        }
    }
}

impl Selections {
    /// Shift+Alt+Right. `tree` is the syntax tree of exactly this text, if there is one. Returns whether any
    /// selection grew.
    pub fn expand(&mut self, tree: Option<&Tree>, buffer: &TextBuffer) -> bool {
        let before = self.cursors.clone();
        let grown = |cursor: &Cursor| {
            let held = cursor.range();
            let mut around = vec![word_around(cursor.head, buffer), 0..buffer.len_bytes()];
            match tree {
                Some(tree) => from_tree(&held, tree, &mut around),
                None => {
                    from_brackets(&held, buffer, &mut around);
                    let line = line_of(held.start, buffer);
                    let (start, text) = (line_start(line, buffer), line_text(line, buffer));
                    let first = start + text.len() - text.trim_start().len();
                    around.push(
                        first.min(start + text.trim_end().len())..start + text.trim_end().len(),
                    );
                    around.push(start..line_start(line + 1, buffer));
                }
            }
            around.retain(|range| is_around(range, &held));
            let next = around.into_iter().min_by_key(|range| range.len());
            next.map_or(*cursor, |range| Cursor::selection(range.start, range.end))
        };
        let cursors = before.cursors().iter().map(grown).collect();
        self.cursors.set_cursors(cursors, buffer);
        if self.cursors == before {
            return false;
        }
        if self.steps.last().is_some_and(|(_, after)| *after != before) {
            self.steps.clear();
        }
        self.steps.push((before, self.cursors.clone()));
        true
    }

    /// Shift+Alt+Left: takes the last step of [`Self::expand`] back while its cursors stand.
    pub fn shrink(&mut self, buffer: &TextBuffer) -> bool {
        match self.steps.pop() {
            Some((mut before, after)) if after == self.cursors => {
                before.normalize(buffer);
                self.cursors = before;
                true
            }
            _ => {
                self.steps.clear();
                false
            }
        }
    }
}
