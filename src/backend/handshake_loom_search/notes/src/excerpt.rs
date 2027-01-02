use std::ops::Range;

use handshake_loom_search_query::wire::Excerpt;

/// So many places of one note are shown.
const MOST: usize = 200;
/// So many bytes before the first place and after the last one of a long line.
const BEFORE: usize = 60;
const AFTER: usize = 240;

/// The lines with the places, which are in order. With `more` also the line before and after each.
pub fn excerpts(text: &str, places: &[Range<usize>], more: bool) -> Vec<Excerpt> {
    let mut all: Vec<Excerpt> = Vec::new();
    let (mut line, mut counted) = (0, 0);
    let mut places = places.iter().peekable();
    while let Some(first) = places.next() {
        if all.len() == MOST {
            break;
        }
        line += text[counted..first.start].matches('\n').count();
        counted = first.start;
        let whole = line_start(text, first.start)..line_end(text, first.start);
        let mut marks = vec![first.clone()];
        while let Some(next) = places.next_if(|next| next.start < whole.end) {
            marks.push(next.clone());
        }
        let mut shown = back(text, whole.start.max(first.start.saturating_sub(BEFORE)))..whole.end;
        shown.end = back(text, whole.end.min(first.start + AFTER));
        if more {
            shown.start = back(text, line_start(text, whole.start.saturating_sub(1)).max(first.start.saturating_sub(AFTER)));
            shown.end = back(text, line_end(text, (whole.end + 1).min(text.len())).min(first.start + 2 * AFTER));
        }
        let marks = marks.into_iter().filter(|mark| mark.start < shown.end);
        let marks = marks.map(|mark| mark.start - shown.start..mark.end.min(shown.end) - shown.start);
        all.push(Excerpt { line, at: first.clone(), marks: marks.collect(), shown: text[shown].to_owned() });
    }
    all
}

fn line_start(text: &str, at: usize) -> usize {
    text[..back(text, at)].rfind('\n').map_or(0, |found| found + 1)
}

fn line_end(text: &str, at: usize) -> usize {
    let at = back(text, at);
    let line = text[at..].find('\n').map_or(text.len(), |found| found + at);
    at + text[at..line].trim_end_matches('\r').len()
}

/// The start of the character at this place.
fn back(text: &str, mut at: usize) -> usize {
    while !text.is_char_boundary(at) {
        at -= 1;
    }
    at
}
