//! One top-level block: its lines, its marked text, its code and its callouts.

use std::ops::Range;

use handshake_note_parse::{Node, Seg, I, K};

use crate::inline::{pieces, Piece, What};
use crate::line::{heading, Containers, Frame, Kind, Line, Sign, Signs};

/// A callout. Lines count in [`Block::lines`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Callout {
    /// The word in `[!word]`, in small letters, and where it stands.
    pub name: String,
    pub name_at: Range<usize>,
    /// The title that was written; empty: it is called after its type.
    pub title: Range<usize>,
    /// `+` (true: open) or `-` (false: folded) behind the brackets. None: it cannot be folded.
    pub open: Option<bool>,
    pub lines: Range<usize>,
    /// 0 for an outer one.
    pub depth: usize,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CodeBlock {
    /// The word after the fence, or empty.
    pub language: String,
    /// The lines of the code without the fences.
    pub lines: Range<usize>,
    /// It stands between fences, and has the closing one.
    pub fenced: bool,
    pub closed: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Block {
    pub lines: Vec<Line>,
    /// The outer before the inner.
    pub pieces: Vec<Piece>,
    pub codes: Vec<CodeBlock>,
    pub callouts: Vec<Callout>,
}

impl Block {
    /// `last`: nothing follows it, so a line break at its end begins one more line.
    pub(crate) fn read(text: &str, seg: &Seg, last: bool) -> Self {
        let mut made = Self { pieces: pieces(text, seg.items()), ..Self::default() };
        made.comments(text, seg);
        let mut containers = Containers::new(text, &seg.nodes);
        let leaves: Vec<&Node> = seg.nodes.iter().filter(|node| is_leaf(node.k)).collect();
        let (mut at, mut leaf) = (0, 0);
        let end = (last && (text.is_empty() || text.ends_with('\n'))).then_some("");
        for whole in text.split_inclusive('\n').chain(end) {
            let own = whole.strip_suffix('\n').map_or(whole, |own| own.strip_suffix('\r').unwrap_or(own));
            let range = at..at + own.len();
            at += whole.len();
            while leaves.get(leaf).is_some_and(|node| node.end as usize <= range.start) {
                leaf += 1;
            }
            let line = containers.line(range);
            let node = leaves.get(leaf).filter(|node| (node.start as usize) < line.range.end);
            made.add(text, line, node.copied(), seg);
        }
        made
    }

    fn add(&mut self, text: &str, mut line: Line, node: Option<&Node>, seg: &Seg) {
        let index = self.lines.len();
        let own = text[line.content..line.range.end].trim();
        if let Some(code) = self.still_open(&line) {
            self.code_line(code, index, own, &mut line, text);
        } else {
            line.kind = match node.map(|node| node.k) {
                Some(K::Front) => Kind::Properties,
                Some(K::Heading(level)) => {
                    heading(text, &mut line);
                    let only = |sign: u8| !own.is_empty() && own.bytes().all(|byte| byte == sign);
                    if only(b'=') || only(b'-') { Kind::HeadingUnderline } else { Kind::Heading { level } }
                }
                Some(K::Code) => self.code_begins(node, index, own, seg),
                Some(K::Html) => Kind::Html,
                Some(K::Rule) => Kind::Rule,
                Some(K::Table) => Kind::Table,
                _ if own.is_empty() => Kind::Blank,
                _ => Kind::Text,
            };
        }
        for (place, frame) in line.frames.iter().enumerate() {
            let Frame::Callout(number) = *frame else { continue };
            if let Some(callout) = self.callouts.get_mut(number) {
                callout.lines.end = index + 1;
                continue;
            }
            let depth = line.frames[..place].iter().filter(|outer| matches!(outer, Frame::Callout(_))).count();
            let (made, sign) = callout(text, line.content..line.range.end, index, depth);
            self.callouts.push(made);
            line.content = sign.range.end;
            line.signs.push(sign);
            line.kind = Kind::CalloutTitle(number);
        }
        self.lines.push(line);
    }

    /// The code block that the line before left open.
    fn still_open(&self, line: &Line) -> Option<usize> {
        let last = self.lines.last()?;
        let (Kind::Code(number) | Kind::Fence(number)) = last.kind else { return None };
        let code = &self.codes[number];
        (code.fenced && !code.closed && line.frames == last.frames && line.depth == last.depth).then_some(number)
    }

    fn code_line(&mut self, number: usize, index: usize, own: &str, line: &mut Line, text: &str) {
        let opening = &self.lines[self.codes[number].lines.start - 1];
        let fence = fence(text[opening.content..opening.range.end].trim());
        let closes = fence.is_some_and(|(sign, count)| own.len() >= count && own.chars().all(|character| character == sign));
        let code = &mut self.codes[number];
        code.closed = closes;
        if closes {
            line.kind = Kind::Fence(number);
        } else {
            code.lines.end = index + 1;
            line.kind = Kind::Code(number);
        }
    }

    fn code_begins(&mut self, node: Option<&Node>, index: usize, own: &str, seg: &Seg) -> Kind {
        // An indented block goes on as long as its node does.
        if let Some(Kind::Code(number)) = self.lines.last().map(|line| line.kind) {
            if !self.codes[number].fenced {
                self.codes[number].lines.end = index + 1;
                return Kind::Code(number);
            }
        }
        let number = self.codes.len();
        let fenced = fence(own).is_some();
        let inside = |start: u32| node.is_some_and(|node| node.start <= start && start < node.end);
        let info = seg.items().iter().find(|item| item.k == I::CodeInfo && inside(item.start));
        self.codes.push(CodeBlock {
            language: info.map(|item| item.a.clone()).unwrap_or_default(),
            lines: index + usize::from(fenced)..index + 1,
            fenced,
            closed: false,
        });
        if fenced { Kind::Fence(number) } else { Kind::Code(number) }
    }

    /// Comments that begin or end in another block.
    fn comments(&mut self, text: &str, seg: &Seg) {
        let whole = |range: Range<usize>, open: usize| Piece {
            open: range.start..range.start + open,
            close: range.end..range.end,
            range,
            what: What::Comment,
        };
        if seg.hidden {
            self.pieces = vec![whole(0..text.len(), 0)];
            return;
        }
        if seg.cin {
            if let Some(first) = self.pieces.iter_mut().find(|piece| piece.what == What::Comment) {
                first.open = first.range.start..first.range.start;
            }
        }
        if seg.cout {
            let sign = text.rfind("%%");
            self.pieces.push(whole(sign.unwrap_or(0)..text.len(), if sign.is_some() { 2 } else { 0 }));
            self.pieces.sort_by_key(|piece| (piece.range.start, std::cmp::Reverse(piece.range.end)));
        }
    }

    /// The line that holds the byte `at`, also at its end.
    pub fn line_at(&self, at: usize) -> Option<&Line> {
        let next = self.lines.partition_point(|line| line.range.start <= at);
        self.lines.get(next.checked_sub(1)?)
    }

    /// The code of a block as its language reads it: for each line the place of its text in this block.
    pub fn code_lines(&self, number: usize) -> impl Iterator<Item = Range<usize>> + '_ {
        let lines = self.codes.get(number).map_or(0..0, |code| code.lines.start..code.lines.end.max(code.lines.start));
        self.lines[lines].iter().map(|line| line.content..line.range.end)
    }
}

fn is_leaf(kind: K) -> bool {
    matches!(kind, K::Front | K::Para | K::Heading(_) | K::Code | K::Html | K::Table | K::Rule)
}

/// The sign of a fence and how often it stands there.
fn fence(own: &str) -> Option<(char, usize)> {
    let sign = own.chars().next().filter(|sign| matches!(sign, '`' | '~'))?;
    let count = own.chars().take_while(|character| *character == sign).count();
    (count >= 3).then_some((sign, count))
}

/// The callout whose title line has its text at `own`, and its sign there.
fn callout(text: &str, own: Range<usize>, line: usize, depth: usize) -> (Callout, Sign) {
    let (start, end) = (own.start, own.end);
    let own = &text[own];
    let spaces = own.len() - own.trim_start().len();
    let closing = own.find(']').unwrap_or(own.len());
    let name_at = start + (spaces + 2).min(closing)..start + closing;
    let mut after = (closing + 1).min(own.len());
    let open = match own.as_bytes().get(after) {
        Some(b'+') => Some(true),
        Some(b'-') => Some(false),
        _ => None,
    };
    after += usize::from(open.is_some());
    after += own[after..].len() - own[after..].trim_start().len();
    let sign = Sign { range: start..start + after, what: Signs::Callout };
    let name = text[name_at.clone()].to_lowercase();
    (Callout { name, name_at, title: start + after..end, open, lines: line..line + 1, depth }, sign)
}
