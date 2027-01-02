use std::cmp::{Ordering, Reverse};

use handshake_note_interface::NoteInfo;

/// The order of the notes in a folder. Folders stand by their name.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Order {
    #[default]
    Name,
    NameBackwards,
    NewestChange,
    OldestChange,
    NewestMade,
    OldestMade,
}

impl Order {
    /// With its name in the settings and for a person.
    pub const ALL: [(Self, &'static str, &'static str); 6] = [
        (Self::Name, "alphabetical", "Name, A to Z"),
        (Self::NameBackwards, "alphabeticalReverse", "Name, Z to A"),
        (Self::NewestChange, "byModifiedTime", "Changed, newest first"),
        (Self::OldestChange, "byModifiedTimeReverse", "Changed, oldest first"),
        (Self::NewestMade, "byCreatedTime", "Made, newest first"),
        (Self::OldestMade, "byCreatedTimeReverse", "Made, oldest first"),
    ];

    pub fn named(name: &str) -> Option<Self> {
        Self::ALL.iter().find(|(_, own, _)| *own == name).map(|(order, ..)| *order)
    }

    pub fn sort(self, notes: &mut [NoteInfo]) {
        notes.sort_by(|a, b| compare(&a.title, &b.title));
        match self {
            Self::Name => {}
            Self::NameBackwards => notes.reverse(),
            Self::NewestChange => notes.sort_by_key(|note| Reverse(note.changed_at)),
            Self::OldestChange => notes.sort_by_key(|note| note.changed_at),
            Self::NewestMade => notes.sort_by_key(|note| Reverse(note.made_at)),
            Self::OldestMade => notes.sort_by_key(|note| note.made_at),
        }
    }
}

/// Without regard to capitals, and "Note 2" before "Note 10".
pub(crate) fn compare(a: &str, b: &str) -> Ordering {
    let (low_a, low_b) = (a.to_lowercase(), b.to_lowercase());
    let (mut rest_a, mut rest_b) = (low_a.as_str(), low_b.as_str());
    while !rest_a.is_empty() && !rest_b.is_empty() {
        let ((piece_a, next_a), (piece_b, next_b)) = (piece(rest_a), piece(rest_b));
        let digits = |piece: &str| piece.starts_with(|first: char| first.is_ascii_digit());
        let order = if digits(piece_a) && digits(piece_b) {
            let (a, b) = (piece_a.trim_start_matches('0'), piece_b.trim_start_matches('0'));
            a.len().cmp(&b.len()).then(a.cmp(b))
        } else {
            piece_a.cmp(piece_b)
        };
        if order.is_ne() {
            return order;
        }
        (rest_a, rest_b) = (next_a, next_b);
    }
    rest_a.len().cmp(&rest_b.len()).then_with(|| a.cmp(b))
}

/// The digits or the other letters that a text begins with, and the rest.
fn piece(text: &str) -> (&str, &str) {
    let first = text.starts_with(|first: char| first.is_ascii_digit());
    text.split_at(text.find(|next: char| next.is_ascii_digit() != first).unwrap_or(text.len()))
}
