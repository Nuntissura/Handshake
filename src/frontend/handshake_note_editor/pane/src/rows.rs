//! Which lines are in view, and where. Lines are measured when they come into view; until then their height is what their
//! text lets expect, and the line at the top of the view stays where it is when the measured height differs.

use std::collections::{BTreeMap, HashMap};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::ops::Range;

use handshake_note_presentation::{CalloutTypes, CodeColours, Folds, Page, Place, View};
use handshake_note_structure::{Kind, Replaced, Structure};
use handshake_text_drawing::{Heights, Special};
use kumihimo_ui::composition::CompositionState;
use kumihimo_ui::design::Design;
use kumihimo_ui::geom::Rect;
use kumihimo_ui::text::Text;

use crate::embeds::Embeds;
use crate::line::{Line, Spot, LINE, SIZE};

/// What the lines are made of.
pub(crate) struct Shown {
    pub note: Structure,
    pub view: View,
    pub folds: Folds,
    pub types: CalloutTypes,
    /// The selections, while the keyboard is here.
    pub cursors: Vec<Range<usize>>,
    pub colours: CodeColours,
    pub composed: CompositionState,
    /// Where the input method composes.
    pub composing_at: Option<usize>,
    pub embeds: Option<Embeds>,
}

impl Shown {
    pub fn page(&self) -> Page<'_> {
        Page { note: &self.note, view: self.view, folds: &self.folds, types: &self.types, cursors: &self.cursors }
    }

    fn line(&mut self, place: &Place, column: f32, (design, text): (&Design, &mut Text)) -> Option<Line> {
        let Self { note, view, folds, types, cursors, colours, composed, composing_at, .. } = self;
        let page = Page { note, view: *view, folds, types, cursors };
        let inside = |at: &usize| match place {
            Place::Line { block, line } => page.note.block_at(*block).is_some_and(|(start, of)| {
                of.lines.get(*line).is_some_and(|line| (start + line.range.start..=start + line.range.end).contains(at))
            }),
            _ => false,
        };
        let composed = composing_at.filter(inside).map(|at| (at, &*composed));
        Line::lay_out(&page, place, column, colours, composed, design, text)
    }
}

/// The room under the last line, so that it can be scrolled up.
const BELOW: f32 = 200.0;

pub(crate) struct Rows {
    places: Vec<Place>,
    /// The bytes of each, and what its height is remembered under.
    spans: Vec<(Range<usize>, u64)>,
    /// How many of them are the text; footnotes at the end follow.
    body: usize,
    measured: HashMap<u64, f32>,
    heights: Heights,
    laid: BTreeMap<usize, Line>,
    pub scroll: f64,
    /// The width of the text and the height of the view.
    size: (f32, f32),
    /// The byte of the line at the top of the view, and how far that is scrolled out.
    top: (usize, f64),
}

impl Default for Rows {
    fn default() -> Self {
        Self {
            places: Vec::new(),
            spans: Vec::new(),
            body: 0,
            measured: HashMap::new(),
            heights: Heights::new(LINE, 0, &[], 0.0),
            laid: BTreeMap::new(),
            scroll: 0.0,
            size: (1.0, 1.0),
            top: (0, 0.0),
        }
    }
}

impl Rows {
    /// The text changed: what is at the top of the view stays there.
    pub fn follow(&mut self, edit: Replaced) {
        self.top.0 = edit.moved(self.top.0);
    }

    /// Takes the lines anew after a change of the text, the view, the folds or the cursors.
    pub fn renew(&mut self, shown: &Shown) {
        let page = shown.page();
        self.laid.clear();
        self.places = page.places();
        self.body = self.places.iter().position(|place| *place == Place::FootnotesBegin).unwrap_or(self.places.len());
        self.spans = self.places.iter().map(|place| span(&page, place)).collect();
        if self.measured.len() > 4 * self.spans.len() + 1000 {
            self.measured.clear();
        }
        self.place();
        let row = self.row_of(self.top.0);
        self.scroll = self.heights.place(row).1 + self.top.1;
    }

    /// What the lines look like may have changed: they are laid out again. Their text is the same.
    pub fn forget(&mut self) {
        self.laid.clear();
    }

    fn place(&mut self) {
        let width = self.size.0;
        let special = self.spans.iter().enumerate().map(|(row, (span, key))| {
            let expected = || {
                let long = (span.len() as f32 * SIZE * 0.5 / width.max(1.0)).ceil().max(1.0);
                long * LINE
            };
            let height = self.measured.get(key).copied().unwrap_or_else(expected);
            Special { row, room_above: 0.0, height }
        });
        let special: Vec<_> = special.filter(|one| one.height != LINE).collect();
        self.heights = Heights::new(LINE, self.spans.len(), &special, BELOW);
    }

    pub fn resize(&mut self, width: f32, height: f32) -> bool {
        let wider = self.size.0 != width;
        self.size = (width, height);
        if wider {
            self.measured.clear();
        }
        wider
    }

    fn lay(&mut self, row: usize, shown: &mut Shown, (design, text): (&Design, &mut Text)) -> Option<f32> {
        if !self.laid.contains_key(&row) {
            let line = shown.line(self.places.get(row)?, self.size.0, (design, &mut *text))?;
            self.laid.insert(row, line);
        }
        let line = self.laid.get_mut(&row)?;
        match &mut shown.embeds {
            Some(embeds) => embeds.lay_out(line, self.size.0, design, text),
            // Without them the text that names them is shown.
            None => {
                line.embeds.clear();
                line.bare = false;
            }
        }
        Some(line.height())
    }

    /// Lays out what is in view, until all of it has its real height.
    pub fn lay_out(&mut self, shown: &mut Shown, (design, text): (&Design, &mut Text)) {
        // Each round measures at least one new line, and a view has few; the limit is for a note of odd lines.
        for _ in 0..12 {
            self.scroll = self.scroll.clamp(0.0, self.furthest());
            let view = self.heights.in_view(self.scroll, self.size.1);
            let first = view.start;
            let offset = self.scroll - self.heights.place(first).1;
            let mut all_right = true;
            for row in view {
                let Some(height) = self.lay(row, shown, (design, &mut *text)) else { continue };
                if f64::from(height) != self.heights.place(row).2 {
                    self.measured.insert(self.spans[row].1, height);
                    all_right = false;
                }
            }
            self.top = (self.spans.get(first).map_or(0, |(span, _)| span.start), offset);
            if all_right {
                break;
            }
            self.place();
            self.scroll = self.heights.place(first).1 + offset;
        }
        let view = self.heights.in_view(self.scroll, self.size.1);
        self.laid.retain(|row, _| view.contains(row));
    }

    /// Scrolls so that this place is in view.
    pub fn show(&mut self, spot: Spot, shown: &mut Shown, (design, text): (&Design, &mut Text)) {
        for _ in 0..4 {
            let row = self.row_of(spot.0);
            let Some(caret) = self.line(row, shown, (design, &mut *text)).and_then(|line| line.caret(spot)) else { return };
            let top = self.heights.place(row).1 + f64::from(caret.y0);
            let (above, below) = (top - f64::from(LINE), top + f64::from(caret.h() + LINE));
            let before = self.scroll;
            self.scroll = self.scroll.max(below - f64::from(self.size.1)).min(above).max(0.0);
            self.lay_out(shown, (design, &mut *text));
            if self.scroll == before {
                return;
            }
        }
    }

    pub fn furthest(&self) -> f64 {
        (self.heights.total() - f64::from(self.size.1)).max(0.0)
    }

    pub fn total(&self) -> f64 {
        self.heights.total()
    }

    pub fn many(&self) -> usize {
        self.places.len()
    }

    /// The line with this byte, or the one before it when that is not shown.
    pub fn row_of(&self, at: usize) -> usize {
        let body = &self.spans[..self.body];
        let row = body.partition_point(|(span, _)| span.start <= at).saturating_sub(1);
        if body.get(row).is_some_and(|(span, _)| at <= span.end) {
            return row;
        }
        let behind = self.spans.iter().enumerate().skip(self.body + 1).find(|(_, (span, _))| span.start <= at && at <= span.end);
        behind.map_or(row, |(row, _)| row)
    }

    /// Whether a line has text to put a cursor in.
    pub fn has_text(&self, row: usize) -> bool {
        self.places.get(row).is_some_and(|place| *place != Place::FootnotesBegin)
    }

    pub fn line(&mut self, row: usize, shown: &mut Shown, tools: (&Design, &mut Text)) -> Option<&Line> {
        self.lay(row, shown, tools)?;
        self.laid.get(&row)
    }

    /// The lines in view and the top of each, from the top of the view.
    pub fn in_view(&self) -> impl Iterator<Item = (usize, f32, &Line)> + '_ {
        let view = self.heights.in_view(self.scroll, self.size.1);
        self.laid.range(view).map(|(row, line)| (*row, (self.heights.place(*row).1 - self.scroll) as f32, line))
    }

    /// The line in view at this height, or the nearest one, with its top.
    pub fn at(&self, y: f32) -> Option<(f32, &Line)> {
        let below = self.in_view().take_while(|(_, top, _)| *top <= y).filter(|(row, ..)| self.has_text(*row)).last();
        below.or_else(|| self.in_view().find(|(row, ..)| self.has_text(*row))).map(|(_, top, line)| (top, line))
    }

    /// Where a caret in view stands, from the top left of the text.
    pub fn caret(&self, spot: Spot) -> Option<Rect> {
        let row = self.row_of(spot.0);
        let (_, top, line) = self.in_view().find(|(one, ..)| *one == row)?;
        Some(line.caret(spot)?.translate(0.0, top))
    }
}

/// The bytes of a line, and a key for lines that are as high.
fn span(page: &Page<'_>, place: &Place) -> (Range<usize>, u64) {
    let mut hasher = DefaultHasher::new();
    let range = match place {
        Place::Line { block, line } => {
            let Some((start, of)) = page.note.block_at(*block) else { return (0..0, 0) };
            let line = &of.lines[*line];
            std::mem::discriminant(&line.kind).hash(&mut hasher);
            if let Kind::Heading { level } = line.kind {
                level.hash(&mut hasher);
            }
            (line.frames.len(), line.depth).hash(&mut hasher);
            start + line.range.start..start + line.range.end
        }
        Place::FootnotesBegin => page.note.text().len()..page.note.text().len(),
        Place::Footnote { text, number } => {
            number.hash(&mut hasher);
            text.clone()
        }
    };
    page.note.text()[range.clone()].hash(&mut hasher);
    (range, hasher.finish())
}
