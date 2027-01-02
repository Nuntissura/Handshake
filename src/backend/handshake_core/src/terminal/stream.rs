//! Redaction of text that arrives in pieces.
//!
//! Every piece is judged together with what came before it, so a secret is found wherever the pieces were cut. A value
//! with a name in front of it is hidden from its first character on. A key that is known only by its own form is not
//! known in its first characters: what is shown live shows those, and a record waits with them (`MAX_UNFINISHED` bytes
//! at most) until the next piece decides.

use std::ops::Range;

use super::redaction::{is_key_block, SecretRedactor, REDACTED};

/// How much of what came before is looked at again for one who reads from any place. Longer than a private key.
pub(crate) const LOOK_BACK: usize = 16 * 1024;

/// The same for a stream, which keeps the beginning of a secret that goes on.
const KEPT: usize = 4 * 1024;
/// As much of that beginning as makes it known.
const BEGINNING: usize = 1024;

fn gap(byte: &u8) -> bool {
    byte.is_ascii_whitespace() || *byte == b'"'
}

/// The first bytes may belong to a secret that began before them: they count as one up to the first gap.
fn hide_start(text: &[u8], secrets: &mut Vec<Range<usize>>) -> usize {
    let end = text.iter().position(gap).unwrap_or(text.len());
    secrets.retain(|secret| secret.end > end);
    if let Some(first) = secrets.first_mut().filter(|first| first.start < end) {
        first.start = 0;
    } else if end > 0 {
        secrets.insert(0, 0..end);
    }
    end
}

/// `text[part]` without `secrets`, with one mark for each in the part where it began. `inside` says that the part before
/// ended in one; the answer says the same about this part.
fn without(text: &[u8], secrets: &[Range<usize>], part: Range<usize>, inside: bool) -> (Vec<u8>, bool) {
    let mut out = Vec::with_capacity(part.len());
    let mut at = part.start;
    let mut ends_inside = false;
    for secret in secrets.iter().filter(|secret| secret.end > part.start && secret.start < part.end) {
        out.extend_from_slice(&text[at..secret.start.max(at)]);
        if !(inside && secret.start < part.start) {
            out.extend_from_slice(REDACTED.as_bytes());
        }
        at = secret.end.min(part.end);
        ends_inside = secret.end >= part.end;
    }
    out.extend_from_slice(&text[at..part.end]);
    (out, ends_inside || (part.is_empty() && inside))
}

/// `text[new..]` without its secrets. The text before `new` has been shown already, in the same way. `complete` says
/// that nothing stands before `text`.
pub(crate) fn redact_new(redactor: &dyn SecretRedactor, text: &[u8], new: usize, complete: bool) -> Vec<u8> {
    let (shown, mut secrets) = (redactor.secrets(&text[..new]), redactor.secrets(text));
    let unknown = !complete && !text[..new].iter().any(gap);
    if unknown {
        hide_start(text, &mut secrets);
    }
    let inside = unknown || shown.last().is_some_and(|last| last.end == new);
    without(text, &secrets, new..text.len(), inside).0
}

/// One stream of pieces in their order.
#[derive(Default)]
pub(crate) struct Redacted {
    /// What is still looked at; up to `passed` it has been handed on.
    text: Vec<u8>,
    passed: usize,
    /// What was handed on last belongs to a secret.
    inside: bool,
    /// Pieces are missing before `text`.
    missing: bool,
    /// Waits with what may still become a secret.
    waits: bool,
}

impl Redacted {
    /// For what is kept: nothing of a secret gets through, and the end may come with the next piece.
    pub fn record() -> Self {
        Self { waits: true, ..Self::default() }
    }

    pub fn next(&mut self, redactor: &dyn SecretRedactor, piece: &[u8]) -> Vec<u8> {
        self.text.extend_from_slice(piece);
        let waiting = if self.waits { redactor.unfinished(&self.text) } else { 0 };
        self.pass(redactor, self.text.len() - waiting)
    }

    /// What was waiting, when nothing follows any more.
    pub fn rest(&mut self, redactor: &dyn SecretRedactor) -> Vec<u8> {
        self.pass(redactor, self.text.len())
    }

    /// The same for a look at it in between; it goes on waiting.
    pub fn waiting(&self, redactor: &dyn SecretRedactor) -> Vec<u8> {
        without(&self.text, &self.secrets(redactor).0, self.passed..self.text.len(), self.inside).0
    }

    /// Pieces are missing here.
    pub fn skip(&mut self) {
        *self = Self { missing: true, waits: self.waits, ..Self::default() };
    }

    /// For typed text: an entered line has ended, and the next one has nothing to do with it. Only a private key goes
    /// on over the ends of its lines.
    pub fn end_line(&mut self, redactor: &dyn SecretRedactor) {
        let Some(end) = self.text[..self.passed].iter().rposition(|byte| matches!(byte, b'\r' | b'\n')) else {
            return;
        };
        let goes_on = |secret: &Range<usize>| secret.end > end && is_key_block(&self.text[secret.clone()]);
        if !redactor.secrets(&self.text).iter().any(goes_on) {
            self.drop_range(0..end + 1);
            self.inside = self.inside && self.passed > 0;
            self.missing = false;
        }
    }

    /// The secrets, and where the bytes end that are hidden because something is missing before them.
    fn secrets(&self, redactor: &dyn SecretRedactor) -> (Vec<Range<usize>>, usize) {
        let mut secrets = redactor.secrets(&self.text);
        let hidden = if self.missing { hide_start(&self.text, &mut secrets) } else { 0 };
        (secrets, hidden)
    }

    fn pass(&mut self, redactor: &dyn SecretRedactor, end: usize) -> Vec<u8> {
        let end = end.max(self.passed);
        let (secrets, hidden) = self.secrets(redactor);
        let (out, inside) = without(&self.text, &secrets, self.passed..end, self.inside);
        (self.passed, self.inside) = (end, inside);
        if hidden < end {
            self.missing = false;
        }
        self.forget(secrets.last().filter(|last| last.end == self.text.len()));
        out
    }

    /// Drops what is no longer needed. Of a secret that goes on, `open`, the beginning stays.
    fn forget(&mut self, open: Option<&Range<usize>>) {
        if self.passed <= 2 * KEPT {
            return;
        }
        let mut from = self.passed - KEPT;
        match open.filter(|open| open.start < from) {
            Some(open) => {
                // Not between a backslash and the quote that it makes a part of the text.
                while from < self.passed && self.text[from - 1] == b'\\' {
                    from += 1;
                }
                let beginning = open.start + BEGINNING;
                if beginning < from {
                    self.drop_range(beginning..from);
                }
                self.drop_range(0..open.start);
            }
            None => self.drop_range(0..from),
        }
    }

    fn drop_range(&mut self, range: Range<usize>) {
        self.passed -= range.len();
        self.text.drain(range);
    }
}
