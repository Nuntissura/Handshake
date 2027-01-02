//! A note, or a place in its text, as an [`OpenTarget`]: `Record` with the kind `note` and as id the one of the note, or
//! `<note>@<start>-<end>` with bytes of its text.

use std::ops::Range;

use handshake_shell_part::OpenTarget;

mod visited;

pub use visited::{Visit, Visited};

const NOTE: &str = "note";

/// A note, and the bytes of its text to show.
pub fn target(note: &str, place: Option<&Range<usize>>) -> OpenTarget {
    let id = match place {
        Some(place) => format!("{note}@{}-{}", place.start, place.end),
        None => note.to_owned(),
    };
    OpenTarget::Record { kind: NOTE.to_owned(), id }
}

/// The note and place of a [`target`], for the part that shows notes.
pub fn read_target(target: &OpenTarget) -> Option<(&str, Option<Range<usize>>)> {
    let OpenTarget::Record { kind, id } = target else { return None };
    if kind != NOTE {
        return None;
    }
    let Some((note, place)) = id.rsplit_once('@') else { return Some((id, None)) };
    let (start, end) = place.split_once('-')?;
    Some((note, Some(start.parse().ok()?..end.parse().ok()?)))
}
