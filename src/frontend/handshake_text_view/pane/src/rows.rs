//! The rows of a view with their colours and marks, as they are drawn.

use std::ops::Range;
use std::sync::Arc;

use handshake_text_drawing::{Instead, Mark, MarkLook, Row, Sign};
use handshake_text_look::{Options, Pairs};
use handshake_text_view_session::{Row as Given, TextView};
use kumihimo_ui::design::Design;
use kumihimo_ui::geom::Rgba8;
use kumihimo_ui::tokens::ColorToken;

use crate::colors;

/// How a line looks beside what its text asks for: in a comparison, or beside what Git has.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct LineLook {
    /// Counted from 0.
    pub line: usize,
    /// Empty room above it, in rows.
    pub room_above: f32,
    /// Behind the whole line.
    pub ground: Option<Rgba8>,
    pub sign: Option<Sign>,
}

/// What a view adds to its text.
#[derive(Default)]
pub(crate) struct Added {
    /// In the order of the lines.
    pub lines: Vec<LineLook>,
    /// In rows.
    pub room_below: f32,
    /// Grounds behind letters, by bytes of the document.
    pub fills: Vec<(Range<usize>, Rgba8)>,
}

/// The rows of `view` that are in sight. Also says whether more colours come soon.
pub(crate) fn drawn(view: &mut TextView, options: &Options, added: &Added, tab: usize, design: &Design) -> (Vec<Row>, bool) {
    let document = Arc::clone(view.document());
    let length = document.text().0.len_bytes();
    let mut rows: Vec<Row> = view.rows().0.into_iter().map(|row| plain(row, length)).collect();
    if options.guides {
        guides(&mut rows, tab.max(1));
    }
    if options.active_guide {
        active_guide(&mut rows, view.caret());
    }
    for row in &mut rows {
        let Ok(look) = added.lines.binary_search_by_key(&row.line, |look| look.line) else { continue };
        row.ground = added.lines[look].ground;
        row.signs.extend(added.lines[look].sign);
    }
    let pair = match options.pairs {
        Pairs::Never => None,
        Pairs::Near => view.bracket_pair(false),
        Pairs::Always => view.bracket_pair(true),
    };
    let quiet = design.color(ColorToken::TextTertiary);
    let mut more = false;
    let mut at = 0;
    while at < rows.len() {
        // Rows that follow each other are asked for at once; what is folded between others is not asked for.
        let mut last = at;
        while last + 1 < rows.len() && rows[last + 1].line <= rows[last].line + 1 {
            last += 1;
        }
        let range = rows[at].start..end(&rows[last]);
        let rows = &mut rows[at..=last];
        for (place, color) in &added.fills {
            if place.start < range.end && range.start < place.end {
                each(rows, place, |row, own| row.marks.push(Mark { range: own, look: MarkLook::Fill(*color) }));
            }
        }
        let (spans, coming) = document.colours(range.clone());
        more |= coming;
        for span in spans {
            let color = colors::code_color(design, span.scope);
            each(rows, &span.byte_range, |row, own| {
                if !own.is_empty() {
                    row.colors.push((own, color));
                }
            });
        }
        if options.bracket_colors {
            for bracket in view.brackets(range.clone()) {
                let color = colors::of_bracket(design, bracket.depth, bracket.partner.is_some());
                each(rows, &(bracket.at..bracket.at + 1), |row, own| recolor(&mut row.colors, own, color));
            }
        }
        if options.same_words {
            let look = MarkLook::Fill(Rgba8 { a: 60, ..quiet });
            for place in view.same_words(range.clone()) {
                each(rows, &place, |row, own| row.marks.push(Mark { range: own, look }));
            }
        }
        for bracket in pair.into_iter().flatten().filter(|at| range.contains(at)) {
            let look = MarkLook::Frame(quiet);
            each(rows, &(bracket..bracket + 1), |row, own| row.marks.push(Mark { range: own, look }));
        }
        for mark in document.marks(range) {
            let look = MarkLook::Wave(colors::of_mark(design, mark.kind));
            each(rows, &mark.range, |row, own| row.marks.push(Mark { range: own, look }));
        }
        at = last + 1;
    }
    (rows, more)
}

/// Gives these bytes this colour, also where they have another one. The colours stay in order.
fn recolor(colors: &mut Vec<(Range<usize>, Rgba8)>, range: Range<usize>, color: Rgba8) {
    if range.is_empty() {
        return;
    }
    let first = colors.partition_point(|(own, _)| own.end <= range.start);
    let last = first + colors[first..].partition_point(|(own, _)| own.start < range.end);
    let mut new = Vec::with_capacity(3);
    if let Some((own, old)) = colors[first..last].first().filter(|(own, _)| own.start < range.start) {
        new.push((own.start..range.start, *old));
    }
    new.push((range.clone(), color));
    if let Some((own, old)) = colors[first..last].last().filter(|(own, _)| own.end > range.end) {
        new.push((range.end..own.end, *old));
    }
    colors.splice(first..last, new);
}

fn end(row: &Row) -> usize {
    row.start + row.text.len()
}

fn plain(given: Given, length: usize) -> Row {
    let bytes = given.text.len();
    let folded = given.fold == Some(true);
    Row {
        number: given.number,
        line: given.line,
        first: given.is_first,
        start: given.range.start,
        breaks: !given.goes_on && given.range.end < length,
        instead: if folded { vec![Instead { range: bytes..bytes, shown: " \u{2026}".to_owned() }] } else { Vec::new() },
        fold: given.fold,
        text: given.text,
        ..Row::default()
    }
}

/// The part of `range` in each row that it touches.
fn each(rows: &mut [Row], range: &Range<usize>, mut with: impl FnMut(&mut Row, Range<usize>)) {
    let first = rows.partition_point(|row| end(row) <= range.start && end(row) < range.end);
    for row in rows[first..].iter_mut().take_while(|row| row.start < range.end) {
        let (from, to) = (range.start.max(row.start) - row.start, range.end.min(end(row)) - row.start);
        // A mark on a line break alone stands at the end of its line.
        with(row, from.min(to)..to);
    }
}

/// Lines at the indents. An empty line has those of the line under it.
fn guides(rows: &mut [Row], tab: usize) {
    let mut below = 0;
    for row in rows.iter_mut().rev() {
        if !row.first {
            continue;
        }
        let text = row.text.trim_start_matches([' ', '\t']);
        if !text.is_empty() {
            let blanks = &row.text[..row.text.len() - text.len()];
            let columns = blanks.chars().fold(0, |at, blank| if blank == '\t' { (at / tab + 1) * tab } else { at + 1 });
            below = columns.div_ceil(tab);
        }
        row.guides = below;
    }
}

/// The guide around the line of the caret, as far as it goes.
fn active_guide(rows: &mut [Row], caret: usize) {
    let Some(at) = rows.partition_point(|row| row.start <= caret).checked_sub(1) else { return };
    let Some(level) = rows[at].guides.checked_sub(1) else { return };
    let (above, below) = rows.split_at_mut(at);
    let inside = |row: &&mut Row| row.guides > level || !row.first;
    let around = above.iter_mut().rev().take_while(inside).chain(below.iter_mut().take_while(inside));
    around.filter(|row| row.first).for_each(|row| row.guide = Some(level));
}
