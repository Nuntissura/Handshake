//! Changes with a place, and how two changes that were made on the same text move each other. With this, typing waits
//! neither for the CRDT nor for the backend.

use handshake_note_interface::Change;
use serde::{Deserialize, Serialize};

use crate::document::Splice;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Piece {
    /// At a place, a text.
    Insert(usize, String),
    /// From a place, a number of bytes.
    Delete(usize, usize),
}

/// The pieces of changes that are in the text or come into it.
pub fn pieces(changes: &[Change]) -> Vec<Piece> {
    let mut out = Vec::new();
    for change in changes {
        if !change.range.is_empty() {
            out.push(Piece::Delete(change.range.start, change.range.len()));
        }
        if !change.text.is_empty() {
            out.push(Piece::Insert(change.range.start, change.text.clone()));
        }
    }
    out
}

pub fn changes(pieces: &[Piece]) -> Vec<Change> {
    let change = |piece: &Piece| match piece {
        Piece::Insert(at, text) => Change { range: *at..*at, text: text.clone() },
        Piece::Delete(at, length) => Change { range: *at..at + length, text: String::new() },
    };
    pieces.iter().map(change).collect()
}

pub fn apply(text: &mut String, pieces: &[Piece]) {
    for piece in pieces {
        match piece {
            Piece::Insert(at, new) => text.insert_str(*at, new),
            Piece::Delete(at, length) => text.replace_range(*at..at + length, ""),
        }
    }
}

/// Carries the pieces out on `text` and also says what they removed.
pub fn splice(text: &mut String, pieces: &[Piece]) -> Vec<Splice> {
    let mut out = Vec::new();
    for piece in pieces {
        out.push(match piece {
            Piece::Insert(at, new) => {
                text.insert_str(*at, new);
                Splice { pos: *at, removed: String::new(), inserted: new.clone() }
            }
            Piece::Delete(at, length) => {
                let removed = text[*at..at + length].to_owned();
                text.replace_range(*at..at + length, "");
                Splice { pos: *at, removed, inserted: String::new() }
            }
        });
    }
    out
}

/// `left` and `right` were made on the same text. Gives `left` for the text after `right`, and `right` for the text
/// after `left`. What both insert at one place keeps the left one first.
pub fn both(left: &[Piece], right: &[Piece]) -> (Vec<Piece>, Vec<Piece>) {
    let (mut rights, mut lefts) = (right.to_vec(), Vec::new());
    for piece in left {
        let (mut moved, mut next) = (vec![piece.clone()], Vec::new());
        for right in rights {
            let (mut out, mut right) = (Vec::new(), vec![right]);
            for piece in moved {
                let (left, rest) = match &right[..] {
                    [right] => one(&piece, right),
                    _ => both(std::slice::from_ref(&piece), &right),
                };
                out.extend(left);
                right = rest;
            }
            moved = out;
            next.extend(right);
        }
        rights = next;
        lefts.extend(moved);
    }
    (lefts, rights)
}

fn one(left: &Piece, right: &Piece) -> (Vec<Piece>, Vec<Piece>) {
    use Piece::{Delete, Insert};
    match (left, right) {
        (Insert(p, s), Insert(q, t)) if p <= q => (vec![left.clone()], vec![Insert(q + s.len(), t.clone())]),
        (Insert(p, s), Insert(_, t)) => (vec![Insert(p + t.len(), s.clone())], vec![right.clone()]),
        (Insert(p, s), Delete(q, n)) => insert_and_delete(*p, s, *q, *n),
        (Delete(q, n), Insert(p, s)) => {
            let (insert, delete) = insert_and_delete(*p, s, *q, *n);
            (delete, insert)
        }
        (Delete(a, n), Delete(b, m)) => (minus(*a, *n, *b, *m), minus(*b, *m, *a, *n)),
    }
}

fn insert_and_delete(p: usize, s: &str, q: usize, n: usize) -> (Vec<Piece>, Vec<Piece>) {
    use Piece::{Delete, Insert};
    if p <= q {
        (vec![Insert(p, s.to_owned())], vec![Delete(q + s.len(), n)])
    } else if p >= q + n {
        (vec![Insert(p - n, s.to_owned())], vec![Delete(q, n)])
    } else {
        // Inside: the inserted text stays, and the deletion goes around it.
        (vec![Insert(q, s.to_owned())], vec![Delete(q, p - q), Delete(q + s.len(), n - (p - q))])
    }
}

/// What is left to delete at `a` after another deletion at `b` has been carried out.
fn minus(a: usize, n: usize, b: usize, m: usize) -> Vec<Piece> {
    let common = (a + n).min(b + m).saturating_sub(a.max(b));
    if common == n {
        return Vec::new();
    }
    let before = a.min(b + m).saturating_sub(b.min(a));
    vec![Piece::Delete(a - before, n - common)]
}
