//! The results as rows of a list.

use std::ops::Range;

use handshake_loom_search_query::wire::{Excerpt, Hit};
use handshake_page_view::{Button, Look, Row, Words};
use handshake_search_rows::{button, many};

/// Before the number of a note: its button to fold it.
pub const FOLD: &str = "note-search.fold.";

/// The hit of a row, and the place in it.
pub type Place = (usize, Option<usize>);

pub fn rows(hits: &[Hit], is_folded: impl Fn(&str) -> bool) -> (Vec<Row>, Vec<Place>) {
    let (mut rows, mut places) = (Vec::new(), Vec::new());
    for (number, hit) in hits.iter().enumerate() {
        let folded = is_folded(&hit.note);
        rows.push(note_row(number, hit, folded));
        places.push((number, None));
        if folded {
            continue;
        }
        for (at, excerpt) in hit.excerpts.iter().enumerate() {
            let lines = excerpt_rows(excerpt);
            places.extend(lines.iter().map(|_| (number, Some(at))));
            rows.extend(lines);
        }
        let shown: usize = hit.excerpts.iter().map(|excerpt| excerpt.marks.len()).sum();
        if let Some(rest @ 1..) = hit.places.checked_sub(shown) {
            let words = vec![Words::new(format!("{} more in this note", many(rest, "place", "places")), Look::Quiet)];
            rows.push(Row { words, level: 1, ..Row::default() });
            places.push((number, None));
        }
    }
    (rows, places)
}

fn note_row(number: usize, hit: &Hit, folded: bool) -> Row {
    let end = hit.path.len() - if hit.path.ends_with(".md") { ".md".len() } else { 0 };
    let title = hit.path.rfind('/').map_or(0, |slash| slash + 1);
    let mut words = marked(&hit.path, title..end, &hit.path_marks, Look::Strong);
    if hit.places > 0 {
        words.push(Words::new(format!("  {}", hit.places), Look::Quiet));
    }
    if title > 0 {
        words.push(Words::new("  ", Look::Quiet));
        words.extend(marked(&hit.path, 0..title - 1, &hit.path_marks, Look::Quiet));
    }
    let label = if folded { "Show places" } else { "Fold" };
    let fold = (!hit.excerpts.is_empty()).then(|| Button {
        name: format!("{label} of {}", &hit.path[title..end]),
        ..button(&format!("{FOLD}{number}"), label, None)
    });
    Row { words, button: fold, ..Row::default() }
}

/// With more context an excerpt has more lines; the number stands before the one with the place.
fn excerpt_rows(excerpt: &Excerpt) -> Vec<Row> {
    let first = excerpt.marks.first().map_or(0, |mark| mark.start);
    let lines = excerpt.shown.split_inclusive('\n').scan(0, |at, line| {
        let start = *at;
        *at += line.len();
        Some(start..start + line.trim_end_matches(['\n', '\r']).len())
    });
    let row = |line: Range<usize>| {
        let is_it = line.start <= first && first <= line.end;
        let number = if is_it { format!("{}  ", excerpt.line + 1) } else { "   ".to_owned() };
        let mut words = vec![Words::new(number, Look::Quiet)];
        words.extend(marked(&excerpt.shown, line, &excerpt.marks, if is_it { Look::Normal } else { Look::Quiet }));
        Row { words, level: 1, ..Row::default() }
    };
    lines.map(row).collect()
}

/// This part of the text, with the marks in it.
fn marked(text: &str, part: Range<usize>, marks: &[Range<usize>], look: Look) -> Vec<Words> {
    let flat = |range: Range<usize>, look| Words::new(text[range].replace('\t', "    "), look);
    let (mut words, mut at) = (Vec::new(), part.start);
    for mark in marks {
        let mark = mark.start.max(at)..mark.end.min(part.end);
        if mark.is_empty() {
            continue;
        }
        words.push(flat(at..mark.start, look));
        words.push(flat(mark.clone(), Look::Found));
        at = mark.end;
    }
    words.push(flat(at..part.end, look));
    words.retain(|words| !words.text.is_empty());
    words
}
