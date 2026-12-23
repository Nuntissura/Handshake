//! What the note editor asks of a laid-out page: which caret place is at a point on the screen, where a
//! caret stands, what a selection covers, and where the caret goes one line up or down.
//!
//! Nothing here knows a GUI toolkit. A shell gives the boxes of the text it painted as plain numbers in
//! one coordinate system of its choice (y grows downwards) and gets offsets and rectangles back. An
//! offset is the flat one of [`crate::rich_editor::selection::TextPoint`].

/// A rectangle.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Area {
    pub left: f32,
    pub top: f32,
    pub right: f32,
    pub bottom: f32,
}

impl Area {
    fn holds_x(&self, x: f32) -> bool {
        self.left <= x && x <= self.right
    }
}

/// One painted line of a text block. `edges` holds the x of the caret before each glyph of the line and
/// after the last one (so it is never empty); `first` is the index of its first glyph in the block.
#[derive(Clone, Debug, PartialEq)]
pub struct LineBox {
    pub first: usize,
    pub top: f32,
    pub bottom: f32,
    pub edges: Vec<f32>,
}

impl LineBox {
    fn last(&self) -> usize {
        self.first + self.edges.len().saturating_sub(1)
    }
}

/// A piece of a block with its number of painted glyphs and of caret offsets. They differ only for an
/// inline atom, whose label has many glyphs while the document counts it as one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct InlineSpan {
    pub glyphs: usize,
    pub offsets: usize,
}

/// A caret place inside one text block. The end of a wrapped line and the start of the next line are the
/// same offset; `next_line` says that the caret is shown at the start of the next line.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Place {
    pub offset: usize,
    pub next_line: bool,
}

/// One text block as painted.
#[derive(Clone, Debug, PartialEq)]
pub struct TextBox {
    pub lines: Vec<LineBox>,
    pub spans: Vec<InlineSpan>,
}

impl TextBox {
    /// The place after the last character.
    fn end(&self) -> Place {
        Place {
            offset: self.spans.iter().map(|span| span.offsets).sum(),
            next_line: false,
        }
    }

    /// Where the caret at `place` is painted: a rectangle without width.
    pub fn caret_area(&self, place: Place) -> Option<Area> {
        let (line, glyph) = self.locate(place)?;
        let line = &self.lines[line];
        let x = *line.edges.get(glyph - line.first)?;
        Some(Area {
            left: x,
            top: line.top,
            right: x,
            bottom: line.bottom,
        })
    }

    /// The first and the last place on the line that shows `place`.
    pub fn line_ends(&self, place: Place) -> Option<(Place, Place)> {
        let (index, _) = self.locate(place)?;
        let line = &self.lines[index];
        let mut glyphs = (line.first..=line.last()).filter(|glyph| self.is_place(*glyph));
        let first = glyphs.next()?;
        let last = glyphs.last().unwrap_or(first);
        Some((self.place_of(index, first), self.place_of(index, last)))
    }

    /// The caret can stand before this glyph: it is not inside the label of an inline atom.
    fn is_place(&self, glyph: usize) -> bool {
        self.glyph_of(self.offset_of(glyph)) == glyph
    }

    /// The place before `glyph`, shown on line `index`.
    fn place_of(&self, index: usize, glyph: usize) -> Place {
        let place = Place {
            offset: self.offset_of(glyph),
            next_line: false,
        };
        Place {
            next_line: self.locate(place).is_some_and(|(shown, _)| shown < index),
            ..place
        }
    }

    /// The place nearest to a point: first the nearest line, then the nearest place on it.
    fn place_near(&self, x: f32, y: f32) -> Place {
        let mut lines: Vec<usize> = (0..self.lines.len()).collect();
        lines.sort_by(|a, b| {
            let away = |line: usize| outside(self.lines[line].top, self.lines[line].bottom, y);
            away(*a).total_cmp(&away(*b))
        });
        lines
            .into_iter()
            .find_map(|line| self.place_in_line(line, x))
            .unwrap_or_default()
    }

    /// The rectangles a selection from offset `from` to `to` covers, one per line. `past_end` says that
    /// it goes on into the next block; the last line then gets a tail, so an empty block shows too.
    pub fn covered(&self, from: usize, to: usize, past_end: bool) -> Vec<Area> {
        let (from, to) = (self.glyph_of(from), self.glyph_of(to));
        let last_line = self.lines.len().saturating_sub(1);
        let on_line = |(index, line): (usize, &LineBox)| {
            let (first, last) = (from.max(line.first), to.min(line.last()));
            let tail = past_end && index == last_line;
            if first > last || (first == last && !tail) {
                return None;
            }
            let start = *line.edges.get(first - line.first)?;
            let end = *line.edges.get(last - line.first)?;
            let tail = if tail {
                (line.bottom - line.top) * 0.3
            } else {
                0.0
            };
            Some(Area {
                left: start.min(end),
                top: line.top,
                right: start.max(end) + tail,
                bottom: line.bottom,
            })
        };
        self.lines.iter().enumerate().filter_map(on_line).collect()
    }

    /// The place on line `index` nearest to `x`. `None` when the line holds none, which happens when the
    /// label of one inline atom covers all of it.
    fn place_in_line(&self, index: usize, x: f32) -> Option<Place> {
        let line = self.lines.get(index)?;
        let (_, glyph) = line
            .edges
            .iter()
            .enumerate()
            .map(|(edge, at)| ((at - x).abs(), line.first + edge))
            .filter(|(_, glyph)| self.is_place(*glyph))
            .min_by(|a, b| a.0.total_cmp(&b.0))?;
        Some(self.place_of(index, glyph))
    }

    /// The line and glyph index a place is shown at.
    fn locate(&self, place: Place) -> Option<(usize, usize)> {
        let glyph = self.glyph_of(place.offset);
        let on = |line: &LineBox| line.first <= glyph && glyph <= line.last();
        let index = if place.next_line {
            self.lines.iter().rposition(on)
        } else {
            self.lines.iter().position(on)
        };
        match index {
            Some(index) => Some((index, glyph)),
            // The document can be ahead of the painted page for one frame: show the caret at the end.
            None => {
                let last = self.lines.len().checked_sub(1)?;
                Some((last, self.lines[last].last()))
            }
        }
    }

    fn glyph_of(&self, offset: usize) -> usize {
        let (mut glyph, mut before) = (0, 0);
        for span in &self.spans {
            if offset < before + span.offsets {
                // Only a text run has offsets inside, and there both counts are equal.
                return glyph + (offset - before);
            }
            before += span.offsets;
            glyph += span.glyphs;
        }
        glyph
    }

    fn offset_of(&self, glyph: usize) -> usize {
        let (mut offset, mut before) = (0, 0);
        for span in &self.spans {
            if glyph < before + span.glyphs {
                let inside = glyph - before;
                return offset
                    + if span.glyphs == span.offsets {
                        inside
                    } else {
                        usize::from(inside * 2 > span.glyphs)
                    };
            }
            before += span.glyphs;
            offset += span.offsets;
        }
        offset
    }
}

/// How far `at` lies outside of `low..=high`.
fn outside(low: f32, high: f32, at: f32) -> f32 {
    (low - at).max(at - high).max(0.0)
}

/// The text block and the place in it for a click at a point. Below all text that is the end of the last
/// block. A click beside text goes to the block at the same height, so a table cell gets its own clicks.
pub fn place_at(
    areas: &[Area],
    load: &dyn Fn(usize) -> TextBox,
    x: f32,
    y: f32,
) -> Option<(usize, Place)> {
    if areas.iter().all(|area| area.bottom < y) {
        let last = areas.len().checked_sub(1)?;
        return Some((last, load(last).end()));
    }
    let away = |area: &Area| {
        (
            outside(area.top, area.bottom, y),
            outside(area.left, area.right, x),
        )
    };
    let nearest = (0..areas.len()).min_by(|a, b| {
        let (a, b) = (away(&areas[*a]), away(&areas[*b]));
        a.0.total_cmp(&b.0).then(a.1.total_cmp(&b.1))
    })?;
    Some((nearest, load(nearest).place_near(x, y)))
}

/// Where the caret arrives after one line up or down, and the x it keeps aiming at.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct LineStep {
    pub area: usize,
    pub place: Place,
    pub goal_x: f32,
}

/// Move the caret one line up or down. `areas` are the painted text blocks, `load` gives the lines of
/// one of them. The neighbour line is searched under the column the caret started from, so in a table
/// the caret goes to the cell below or above and not to the cell beside it. On the first line of the
/// page the caret goes to its start, on the last line to its end.
pub fn step_line(
    areas: &[Area],
    load: &dyn Fn(usize) -> TextBox,
    current: usize,
    place: Place,
    goal_x: Option<f32>,
    down: bool,
) -> Option<LineStep> {
    let text = load(current);
    let caret = text.caret_area(place)?;
    let goal_x = goal_x.unwrap_or(caret.left);
    let step = |area, place| {
        Some(LineStep {
            area,
            place,
            goal_x,
        })
    };
    let (line, _) = text.locate(place)?;
    let on_line = |index| text.place_in_line(index, goal_x);
    let inside = if down {
        (line + 1..text.lines.len()).find_map(on_line)
    } else {
        (0..line).rev().find_map(on_line)
    };
    if let Some(place) = inside {
        return step(current, place);
    }
    let gap = |area: &Area| {
        let gap = if down {
            area.top - caret.bottom
        } else {
            caret.top - area.bottom
        };
        // One unit of slack: neighbouring cells may share their border.
        (gap > -1.0).then_some(gap)
    };
    let next = areas
        .iter()
        .enumerate()
        .filter(|(index, _)| *index != current)
        .filter_map(|(index, area)| Some((!area.holds_x(goal_x), gap(area)?, index)))
        .min_by(|a, b| a.0.cmp(&b.0).then(a.1.total_cmp(&b.1)));
    let Some((_, _, area)) = next else {
        let edge = if down { text.end() } else { Place::default() };
        return step(current, edge);
    };
    let text = load(area);
    let line = if down {
        0
    } else {
        text.lines.len().saturating_sub(1)
    };
    // The first and the last line of a block always hold a place: its start and its end.
    step(area, text.place_in_line(line, goal_x).unwrap_or_default())
}
