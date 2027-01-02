//! Footnotes: new ones, and their numbers in the order of the text.

use handshake_note_structure::{Replaced, Structure};

use crate::{Change, Selection};

fn line_break(text: &str) -> &'static str {
    if text.contains("\r\n") { "\r\n" } else { "\n" }
}

/// Names a new footnote at the cursor and begins its text at the end of the note, where the cursor goes.
pub fn insert_footnote(note: &Structure, selection: Selection) -> Option<Change> {
    let at = selection.range().end;
    let labels = note.footnotes().iter().map(|one| one.label.clone());
    let numbers = labels.chain(note.footnote_texts().into_iter().map(|(label, _)| label));
    let number = numbers.filter_map(|label| label.parse::<usize>().ok()).max().unwrap_or(0) + 1;
    let (text, end) = (note.text(), line_break(note.text()));
    let last_is_footnote = note.footnote_texts().last().is_some_and(|(_, range)| text[range.end..].trim().is_empty());
    let body = text.trim_end_matches(['\n', '\r']);
    let breaks = text[body.len()..].matches('\n').count();
    let wanted = if last_is_footnote { 1 } else { 2 };
    let (name, begin) = (format!("[^{number}]"), format!("{}[^{number}]: ", end.repeat(wanted.max(breaks) - breaks)));
    let caret = text.len() + name.len() + begin.len();
    let edits = if at == text.len() {
        vec![(at..at, format!("{name}{begin}"))]
    } else {
        vec![(at..at, name), (text.len()..text.len(), begin)]
    };
    Some(Change::new("Insert Footnote", edits)?.select(vec![Selection::caret(caret)]))
}

/// `^[text]`, around the selection or with the cursor in it.
pub fn insert_inline_footnote(note: &Structure, selection: Selection) -> Option<Change> {
    let range = selection.range();
    let own = &note.text()[range.clone()];
    let caret = range.start + 2 + own.len();
    let text = format!("^[{own}]");
    Some(Change::new("Insert Inline Footnote", vec![(range, text)])?.select(vec![Selection::caret(caret)]))
}

/// Gives footnotes with a number as label the numbers 1, 2, 3 in the order in which the text names them. Labels that are
/// words stay.
pub fn renumber_footnotes(note: &Structure, selections: &[Selection]) -> Option<Change> {
    let is_number = |label: &str| !label.is_empty() && label.bytes().all(|byte| byte.is_ascii_digit());
    let mut order: Vec<String> = Vec::new();
    let named = note.footnotes().iter().map(|one| one.label.clone());
    for label in named.chain(note.footnote_texts().into_iter().map(|(label, _)| label)) {
        if is_number(&label) && !order.contains(&label) {
            order.push(label);
        }
    }
    let number = |label: &str| order.iter().position(|one| one == label).map(|place| (place + 1).to_string());
    let places = note.footnotes().iter().flat_map(|one| one.named.iter().map(|range| (one.label.clone(), range.start)));
    let places = places.chain(note.footnote_texts().into_iter().map(|(label, range)| (label, range.start)));
    let edits = places.filter_map(|(label, start)| {
        let new = number(&label).filter(|new| *new != label)?;
        // Behind `[^`.
        let edit = Replaced { at: start + 2, removed: label.len(), inserted: new.len() };
        Some((edit.at..edit.at + edit.removed, new))
    });
    Some(Change::new("Renumber Footnotes", edits.collect())?.keep(selections))
}
