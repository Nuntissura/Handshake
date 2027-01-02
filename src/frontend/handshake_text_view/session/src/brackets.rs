use std::ops::Range;

use handshake_code_editor_highlight::{Edit, Language};
use handshake_code_editor_view_model::late::Late;
use handshake_text_mechanics::buffer::TextBuffer;
use tree_sitter::Tree;

/// The brackets of a text above this size in bytes are looked for on another thread; until then the old ones stand.
const LARGE_TEXT: usize = 256 * 1024;

/// A bracket that is code, not one in a comment or a string.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Bracket {
    pub at: usize,
    /// How many pairs are around it.
    pub depth: usize,
    /// The other one of the pair; `None` when nothing closes or opens it.
    pub partner: Option<usize>,
}

/// The brackets of the text of one view.
#[derive(Default)]
pub(crate) struct Brackets {
    found: Vec<Bracket>,
    late: Late<u64, Vec<Bracket>>,
    /// The text that they were looked for in, and the one that their places are for.
    made_for: Option<u64>,
    placed_for: u64,
    /// Somebody wants them.
    asked: bool,
}

impl Brackets {
    /// Still being looked for, so that the next frame has to ask again.
    pub fn is_late(&self, revision: u64) -> bool {
        self.asked && self.made_for != Some(revision)
    }

    pub fn placed_for(&self) -> u64 {
        self.placed_for
    }

    /// The places go along with the changes up to `revision`; without the changes nothing is known of them.
    pub fn follow(&mut self, revision: u64, edits: Option<&[Edit]>) {
        self.placed_for = revision;
        let Some(edits) = edits else { return self.found.clear() };
        if edits.is_empty() {
            return;
        }
        let place = |at: usize| {
            edits.iter().try_fold(at, |at, edit| match at {
                at if at < edit.start => Some(at),
                at if at >= edit.old_end => Some(at - edit.old_end + edit.new_end),
                _ => None,
            })
        };
        self.found = std::mem::take(&mut self.found)
            .into_iter()
            .filter_map(|held| Some(Bracket { at: place(held.at)?, partner: held.partner.and_then(place), ..held }))
            .collect();
    }

    /// Looks for them in this text. `structure` is its language and syntax tree, or `None` while that is being made.
    pub fn find(&mut self, revision: u64, text: &TextBuffer, structure: Option<(&'static Language, Option<Tree>)>) {
        self.asked = true;
        if self.made_for == Some(revision) {
            return;
        }
        let Some((language, tree)) = structure else { return };
        let source = text.clone();
        let make = move || brackets_of(&source.to_string(), language, tree.as_ref());
        let made = if text.len_bytes() > LARGE_TEXT {
            let Some(made) = self.late.take_or_start(revision, make) else { return };
            made.ok()
        } else {
            Some(make())
        };
        if let Some(found) = made {
            self.found = found;
        }
        self.made_for = Some(revision);
    }

    pub fn within(&self, range: Range<usize>) -> &[Bracket] {
        let first = self.found.partition_point(|held| held.at < range.start);
        let end = self.found.partition_point(|held| held.at < range.end);
        self.found.get(first..end).unwrap_or_default()
    }

    /// The pair that the caret touches, and if there is none, with `around`, the innermost pair around it.
    pub fn pair(&self, caret: usize, around: bool) -> Option<[usize; 2]> {
        let at = |at: usize| self.found.binary_search_by_key(&at, |held| held.at).ok().map(|index| &self.found[index]);
        let touched = [Some(caret), caret.checked_sub(1)];
        let touched = touched.into_iter().flatten().filter_map(at).find_map(|held| Some((held.at, held.partner?)));
        let outer = || {
            let before = self.found.iter().take_while(|held| held.at < caret).filter_map(|held| Some((held.at, held.partner?)));
            before.filter(|(_, partner)| *partner >= caret).last()
        };
        let (one, other) = touched.or_else(|| around.then(outer).flatten())?;
        Some([one.min(other), one.max(other)])
    }
}

fn brackets_of(text: &str, language: &Language, tree: Option<&Tree>) -> Vec<Bracket> {
    let quiet = language.quiet_parts(text, 0, tree);
    let mut quiet = quiet.iter().peekable();
    let mut found: Vec<Bracket> = Vec::new();
    let mut open: Vec<(u8, usize)> = Vec::new();
    for (at, byte) in text.bytes().enumerate() {
        if !matches!(byte, b'(' | b'[' | b'{' | b')' | b']' | b'}') {
            continue;
        }
        while quiet.next_if(|part| part.range.end <= at).is_some() {}
        if quiet.peek().is_some_and(|part| part.range.start <= at) {
            continue;
        }
        let index = found.len();
        found.push(Bracket { at, depth: 0, partner: None });
        let opener = match byte {
            b')' => b'(',
            b']' => b'[',
            b'}' => b'{',
            _ => {
                open.push((byte, index));
                continue;
            }
        };
        // One between them that nothing closes stays alone.
        if let Some(place) = open.iter().rposition(|(held, _)| *held == opener) {
            let first = open[place].1;
            found[first].partner = Some(at);
            found[index].partner = Some(found[first].at);
            open.truncate(place);
        }
    }
    let mut depth = 0;
    for held in &mut found {
        let closes = held.partner.is_some_and(|partner| partner < held.at);
        depth -= usize::from(closes);
        held.depth = depth;
        depth += usize::from(held.partner.is_some() && !closes);
    }
    found
}
