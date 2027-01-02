//! The look of a piece of text, and how looks that lie over each other become one row of them.

use std::ops::Range;

use handshake_note_structure::Colour;

/// What the letters stand for; a screen gives each a colour.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Tone {
    #[default]
    Text,
    /// A sign of Markdown that is shown.
    Sign,
    Link,
    Tag,
    Comment,
    Code,
    /// Less important: a ticked task, the id of a block.
    Faint,
}

/// What lies behind the letters.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Ground {
    /// None: the usual colour of a highlight.
    Highlight(Option<Colour>),
    Code,
    Tag,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Look {
    pub bold: bool,
    pub italic: bool,
    pub strike: bool,
    pub underline: bool,
    pub mono: bool,
    /// Smaller than the text around it, such as the number of a footnote.
    pub small: bool,
    pub tone: Tone,
    pub ground: Option<Ground>,
}

impl Look {
    pub fn tone(tone: Tone) -> Self {
        Self { tone, ..Self::default() }
    }

    /// This look with one more on top of it.
    fn with(self, top: Self) -> Self {
        Self {
            bold: self.bold || top.bold,
            italic: self.italic || top.italic,
            strike: self.strike || top.strike,
            underline: self.underline || top.underline,
            mono: self.mono || top.mono,
            small: self.small || top.small,
            tone: if top.tone == Tone::Text { self.tone } else { top.tone },
            ground: top.ground.or(self.ground),
        }
    }
}

/// Looks that lie over each other, later ones on top, as one row without overlap. What has no look of its own is left out.
pub(crate) fn flat(layers: &[(Range<usize>, Look)]) -> Vec<(Range<usize>, Look)> {
    let mut edges: Vec<usize> = layers.iter().flat_map(|(range, _)| [range.start, range.end]).collect();
    edges.sort_unstable();
    edges.dedup();
    let mut made: Vec<(Range<usize>, Look)> = Vec::new();
    for pair in edges.windows(2) {
        let covers = |range: &Range<usize>| range.start <= pair[0] && pair[1] <= range.end;
        let over = layers.iter().filter(|(range, _)| covers(range));
        let look = over.fold(Look::default(), |look, (_, top)| look.with(*top));
        if look == Look::default() {
            continue;
        }
        match made.last_mut() {
            Some((range, last)) if range.end == pair[0] && *last == look => range.end = pair[1],
            _ => made.push((pair[0]..pair[1], look)),
        }
    }
    made
}
