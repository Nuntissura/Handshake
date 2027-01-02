//! Marked text inside a line: where it is, and which of its bytes are only signs.

use std::ops::Range;

use handshake_note_parse::{Item, I};

/// The colours of a highlight, by the sign right after the opening `==`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Colour {
    Red,
    Orange,
    Yellow,
    Green,
    Blue,
    Purple,
}

impl Colour {
    pub const ALL: [Self; 6] = [Self::Red, Self::Orange, Self::Yellow, Self::Green, Self::Blue, Self::Purple];

    /// What Obsidian writes for it.
    pub fn sign(self) -> &'static str {
        match self {
            Self::Red => "\u{1F534}",
            Self::Orange => "\u{1F7E0}",
            Self::Yellow => "\u{1F7E1}",
            Self::Green => "\u{1F7E2}",
            Self::Blue => "\u{1F535}",
            Self::Purple => "\u{1F7E3}",
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Red => "Red",
            Self::Orange => "Orange",
            Self::Yellow => "Yellow",
            Self::Green => "Green",
            Self::Blue => "Blue",
            Self::Purple => "Purple",
        }
    }

    fn at_start(text: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|colour| text.starts_with(colour.sign()))
    }
}

/// What a piece of text is.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum What {
    Strong,
    Emphasis,
    Strike,
    Underline,
    /// None: the usual colour. The sign of a colour belongs to `open`.
    Highlight(Option<Colour>),
    Code,
    Math,
    Comment,
    /// `[text](target)`, `[text][label]` or `<address>`.
    Link { target: String },
    /// `[[target]]` or `[[target|text]]`.
    Wiki { target: String },
    /// `![[target]]` or `![text](target)`, with the text after the bar or in the brackets.
    Embed { target: String, text: String },
    Tag(String),
    /// `^id` at the end of a block.
    BlockId(String),
    FootnoteName(String),
    /// `^[text]`
    FootnoteInline,
    /// The backslash before a sign that shall not count.
    Escape,
}

/// A piece of text with its signs. The places count from the start of the block.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Piece {
    /// The whole piece with its signs.
    pub range: Range<usize>,
    /// The signs before and behind the text; either may be empty.
    pub open: Range<usize>,
    pub close: Range<usize>,
    pub what: What,
}

impl Piece {
    fn new(range: Range<usize>, open: usize, close: usize, what: What) -> Self {
        Self { open: range.start..range.start + open, close: range.end - close..range.end, range, what }
    }

    /// The text without the signs.
    pub fn inner(&self) -> Range<usize> {
        self.open.end..self.close.start
    }
}

/// The pieces of a block, the outer before the inner.
pub(crate) fn pieces(text: &str, items: &[Item]) -> Vec<Piece> {
    let mut made = Vec::new();
    let mut underlines = Vec::new();
    for item in items {
        let range = item.start as usize..item.end as usize;
        let Some(own) = text.get(range.clone()) else { continue };
        if item.k == I::InlineHtml {
            if own.eq_ignore_ascii_case("<u>") {
                underlines.push(range);
            } else if own.eq_ignore_ascii_case("</u>") {
                if let Some(open) = underlines.pop() {
                    made.push(Piece { range: open.start..range.end, open, close: range, what: What::Underline });
                }
            }
            continue;
        }
        made.extend(piece(own, range, item));
    }
    made.sort_by_key(|piece: &Piece| (piece.range.start, std::cmp::Reverse(piece.range.end)));
    made
}

fn piece(own: &str, range: Range<usize>, item: &Item) -> Option<Piece> {
    let (length, count) = (own.len(), |sign: char| own.len() - own.trim_start_matches(sign).len());
    let (open, close, what) = match item.k {
        I::Strong => (2, 2, What::Strong),
        I::Emphasis => (1, 1, What::Emphasis),
        I::Strike => (count('~').min(2), count('~').min(2), What::Strike),
        I::Highlight => {
            let colour = Colour::at_start(&own[2..]);
            (2 + colour.map_or(0, |colour| colour.sign().len()), 2, What::Highlight(colour))
        }
        I::Code => (count('`'), count('`'), What::Code),
        I::Math => (count('$').min(2), count('$').min(2), What::Math),
        I::Comment => (2, 2, What::Comment),
        I::Wiki => (own.find('|').map_or(2, |bar| bar + 1), 2, What::Wiki { target: item.a.clone() }),
        I::Embed => (own.find('|').map_or(3, |bar| bar + 1), 2, embed(item, item.b.clone())),
        I::MdLink => {
            let end = text_end(own, 1)?;
            (1, length - end, What::Link { target: item.a.clone() })
        }
        I::MdImage => {
            let end = text_end(own, 2)?;
            (2, length - end, embed(item, own[2..end].to_owned()))
        }
        I::Url => (1, 1, What::Link { target: item.a.clone() }),
        I::Tag => (0, 0, What::Tag(item.a.clone())),
        I::BlockId => (0, 0, What::BlockId(item.a.clone())),
        I::FootRef => (2, 1, What::FootnoteName(item.a.clone())),
        I::InlineFoot => (2, 1, What::FootnoteInline),
        I::Escape => (1, 0, What::Escape),
        _ => return None,
    };
    (open + close <= length).then(|| Piece::new(range, open, close, what))
}

fn embed(item: &Item, text: String) -> What {
    What::Embed { target: item.a.clone(), text }
}

/// Where the `]` is that closes the text of a link whose text begins at `from`.
fn text_end(own: &str, from: usize) -> Option<usize> {
    let (mut depth, mut escaped) = (0, false);
    for (at, character) in own.char_indices().skip_while(|(at, _)| *at < from) {
        match character {
            _ if escaped => escaped = false,
            '\\' => escaped = true,
            '[' => depth += 1,
            ']' if depth == 0 => return Some(at),
            ']' => depth -= 1,
            _ => {}
        }
    }
    None
}
