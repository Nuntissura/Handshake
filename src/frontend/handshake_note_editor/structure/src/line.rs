//! The lines of a block, each with the signs before its text.

use std::ops::Range;

use handshake_note_parse::{Node, K};

/// What a line is, apart from the quotes and list items that it stands in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Blank,
    Text,
    /// The signs around its text are in [`Line::signs`].
    Heading { level: u8 },
    /// The line of `=` or `-` under a heading.
    HeadingUnderline,
    /// The number of its block in `Block::codes`.
    Code(usize),
    /// The line that opens or closes a code block.
    Fence(usize),
    /// The first line of a callout: its number in `Block::callouts`.
    CalloutTitle(usize),
    Html,
    Rule,
    Table,
    Properties,
}

/// What a sign before the text says.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Signs {
    /// `> `, the outermost first.
    Quote,
    /// Spaces that put the line in a list item.
    Indent,
    /// `- `, `* ` or `+ `.
    Bullet,
    /// `1. ` or `1) `.
    Number,
    /// `[x] `, with the character in it.
    Task(char),
    /// `## `
    Heading,
    /// A row of `#` behind a heading, with the space before it.
    HeadingEnd,
    /// `[^label]: `
    Footnote(String),
    /// `[!type]+ `
    Callout,
}

/// A sign in front of the text, or the one behind a heading.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Sign {
    pub range: Range<usize>,
    pub what: Signs,
}

/// A box that the line stands in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Frame {
    Quote,
    Callout(usize),
}

/// One line. Places count from the start of the block.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Line {
    /// Without the line break.
    pub range: Range<usize>,
    pub signs: Vec<Sign>,
    /// Where its own text begins, behind the signs.
    pub content: usize,
    /// The quotes and callouts around it, the outermost first.
    pub frames: Vec<Frame>,
    /// How deep it is in lists; 0 is outside.
    pub depth: usize,
    pub kind: Kind,
}

impl Line {
    /// Its task sign and the character in it.
    pub fn task(&self) -> Option<(Range<usize>, char)> {
        self.signs.iter().find_map(|sign| match sign.what {
            Signs::Task(status) => Some((sign.range.clone(), status)),
            _ => None,
        })
    }

    /// A bullet or a number begins here.
    pub fn starts_item(&self) -> bool {
        self.signs.iter().any(|sign| matches!(sign.what, Signs::Bullet | Signs::Number))
    }
}

/// A container that is open at the line.
struct Open<'a> {
    node: &'a Node,
    frame: Option<Frame>,
    /// How wide the signs of a list item are, so that its next lines stand this far in.
    width: usize,
}

/// Goes along the lines and knows the containers that each stands in.
pub(crate) struct Containers<'a> {
    text: &'a str,
    nodes: Vec<&'a Node>,
    next: usize,
    open: Vec<Open<'a>>,
    last_frames: Vec<Frame>,
    callouts: usize,
}

impl<'a> Containers<'a> {
    pub fn new(text: &'a str, nodes: &'a [Node]) -> Self {
        let nodes = nodes.iter().filter(|node| matches!(node.k, K::Quote | K::Callout | K::Item | K::Foot)).collect();
        Self { text, nodes, next: 0, open: Vec::new(), last_frames: Vec::new(), callouts: 0 }
    }

    /// The signs of the containers on the next line. Its kind is not known yet.
    pub fn line(&mut self, range: Range<usize>) -> Line {
        self.open.retain(|open| open.node.end as usize > range.start);
        let (mut at, mut signs, mut frames, mut depth) = (range.start, Vec::new(), Vec::new(), 0);
        for open in &self.open {
            match open.node.k {
                K::Item => {
                    depth += 1;
                    let indent = spaces(&self.text[at..range.end], open.width);
                    put(&mut signs, &mut at, indent, Signs::Indent);
                }
                K::Foot => {
                    let indent = spaces(&self.text[at..range.end], 4);
                    put(&mut signs, &mut at, indent, Signs::Indent);
                }
                _ => {
                    frames.extend(open.frame);
                    let sign = quote(&self.text[at..range.end]);
                    put(&mut signs, &mut at, sign, Signs::Quote);
                }
            }
        }
        while let Some(node) = self.nodes.get(self.next).copied().filter(|node| (node.start as usize) < range.end) {
            self.next += 1;
            let before = at;
            let start = (node.start as usize).max(at);
            let mut open = Open { node, frame: None, width: 0 };
            match node.k {
                K::Item => {
                    depth += 1;
                    put(&mut signs, &mut at, start - before, Signs::Indent);
                    item(&self.text[..range.end], &mut signs, &mut at);
                    let task = signs.last().filter(|sign| matches!(sign.what, Signs::Task(_)));
                    open.width = at - before - task.map_or(0, |sign| sign.range.len());
                }
                K::Foot => {
                    at = start;
                    let rest = &self.text[at..range.end];
                    if let Some(end) = rest.find("]:").filter(|_| rest.starts_with("[^")) {
                        let length = end + 2 + spaces(&rest[end + 2..], usize::MAX);
                        put(&mut signs, &mut at, length, Signs::Footnote(rest[2..end].to_owned()));
                    }
                }
                _ => {
                    let sign = quote(&self.text[at..range.end]);
                    put(&mut signs, &mut at, sign, Signs::Quote);
                    let frame = if node.k == K::Callout {
                        self.callouts += 1;
                        Frame::Callout(self.callouts - 1)
                    } else {
                        Frame::Quote
                    };
                    frames.push(frame);
                    open.frame = Some(frame);
                }
            }
            self.open.push(open);
        }
        // The parser leaves out empty lines at the end of a quote. They still belong to it.
        while frames.len() < self.last_frames.len() {
            let sign = quote(&self.text[at..range.end]);
            if sign == 0 {
                break;
            }
            put(&mut signs, &mut at, sign, Signs::Quote);
            frames.push(self.last_frames[frames.len()]);
        }
        self.last_frames.clone_from(&frames);
        Line { range, signs, content: at, frames, depth, kind: Kind::Text }
    }
}

fn put(signs: &mut Vec<Sign>, at: &mut usize, length: usize, what: Signs) {
    if length > 0 {
        signs.push(Sign { range: *at..*at + length, what });
        *at += length;
    }
}

/// How many bytes of white space there are, at most so many columns wide.
fn spaces(text: &str, columns: usize) -> usize {
    let mut wide = 0;
    let end = text.bytes().position(|byte| {
        let more = match byte {
            b' ' => 1,
            b'\t' => 4 - wide % 4,
            _ => 0,
        };
        let stop = more == 0 || wide >= columns;
        wide += more;
        stop
    });
    end.unwrap_or(text.len())
}

/// The length of `> ` with the spaces before it, or 0.
fn quote(text: &str) -> usize {
    let before = spaces(text, 3);
    match text[before..].strip_prefix('>') {
        Some(rest) => before + 1 + usize::from(rest.starts_with([' ', '\t'])),
        None => 0,
    }
}

/// The signs of a list item that begins at `at` in `text`, which ends with the line.
fn item(text: &str, signs: &mut Vec<Sign>, at: &mut usize) {
    let rest = &text[*at..];
    let digits = rest.bytes().take_while(u8::is_ascii_digit).count();
    if !rest[digits..].starts_with(['-', '*', '+', '.', ')']) {
        return;
    }
    let wide = spaces(&rest[digits + 1..], 5);
    // Five spaces or more: a code block in the item, and only the first one belongs to the sign.
    let wide = if wide > 4 { 1 } else { wide };
    put(signs, at, digits + 1 + wide, if digits > 0 { Signs::Number } else { Signs::Bullet });
    let mut inside = text[*at..].chars();
    if let (Some('['), Some(status), Some(']')) = (inside.next(), inside.next(), inside.next()) {
        if matches!(inside.next(), Some(' ' | '\t')) {
            put(signs, at, 3 + status.len_utf8(), Signs::Task(status));
        }
    }
}

/// The signs around the text of a heading line.
pub(crate) fn heading(text: &str, line: &mut Line) {
    let rest = &text[line.content..line.range.end];
    let before = spaces(rest, 3);
    let count = rest[before..].bytes().take_while(|byte| *byte == b'#').count();
    if count == 0 {
        return;
    }
    let length = before + count + spaces(&rest[before + count..], usize::MAX);
    put(&mut line.signs, &mut line.content, length, Signs::Heading);
    let own = text[line.content..line.range.end].trim_end();
    let without = own.trim_end_matches('#');
    if without.len() < own.len() && (without.is_empty() || without.ends_with([' ', '\t'])) {
        let start = line.content + without.trim_end().len();
        line.signs.push(Sign { range: start..line.range.end, what: Signs::HeadingEnd });
    }
}
