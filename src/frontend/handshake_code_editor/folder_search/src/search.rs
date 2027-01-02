//! The places in one file.

use std::ops::{ControlFlow, Range};
use std::path::PathBuf;
use std::time::SystemTime;

use handshake_code_editor_files::Hash;
use sha2::{Digest, Sha256};

use crate::pattern::Pattern;
use crate::read::Kind;

/// A search stops after this many places, when nothing else was chosen.
pub const MAX_PLACES: usize = 20_000;
/// The letters shown before and after the start of a match.
const SHOWN_BEFORE: usize = 60;
const SHOWN_AFTER: usize = 240;

/// One match.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Place {
    /// Bytes in the text of the file, without its byte order mark.
    pub range: Range<usize>,
    /// Counted from 0.
    pub line: usize,
    /// Bytes from the start of the line.
    pub column: usize,
    /// The line, or the part of a long line around the match.
    pub shown: String,
    /// The match in `shown`.
    pub shown_match: Range<usize>,
    /// Is replaced. The person can untick it.
    pub ticked: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileFound {
    pub path: PathBuf,
    /// The path inside the folder, with `/`.
    pub name: String,
    pub(crate) hash: Hash,
    pub(crate) kind: Kind,
    /// When the file was written last, as far as the disk tells.
    pub(crate) changed: Option<SystemTime>,
    pub places: Vec<Place>,
}

impl FileFound {
    /// Too large to open and to change.
    pub fn is_large(&self) -> bool {
        self.kind == Kind::Large
    }
}

pub(crate) fn hash(bytes: &[u8]) -> Hash {
    Sha256::digest(bytes).into()
}

/// A line, or the part of a long line around the match, and the match in it.
pub(crate) fn excerpt(line: &str, found: Range<usize>) -> (String, Range<usize>) {
    let before = &line[..found.start];
    let mut from = before.char_indices().rev().nth(SHOWN_BEFORE - 1).map_or(0, |(at, _)| at);
    let cut = if from > 0 { "\u{2026}" } else { "" };
    if from == 0 {
        from = before.len() - before.trim_start().len();
    }
    let to = line[found.start..].char_indices().nth(SHOWN_AFTER).map_or(line.len(), |(at, _)| found.start + at);
    let moved = |at: usize| at.min(to) - from + cut.len();
    (format!("{cut}{}", &line[from..to]), moved(found.start)..moved(found.end))
}

/// The matches in a text. `go_on` is asked before each one is listed.
pub(crate) fn places(text: &str, pattern: &Pattern, go_on: &dyn Fn() -> bool) -> Result<Vec<Place>, String> {
    let mut places = Vec::new();
    // The line of the last match: its number, start and end. Everything before `seen` is counted.
    let (mut line, mut start, mut end, mut seen) = (0, 0, None, 0);
    pattern.each(text, |_, range| {
        if !go_on() {
            return ControlFlow::Break(());
        }
        let passed = &text[seen..range.start];
        if let Some(last) = passed.rfind('\n') {
            line += passed.matches('\n').count();
            start = seen + last + 1;
            end = None;
        }
        seen = range.start;
        let end = *end.get_or_insert_with(|| text[seen..].find('\n').map_or(text.len(), |at| seen + at));
        let own = text[start..end].trim_end_matches('\r');
        let here = (range.start - start).min(own.len())..(range.end - start).min(own.len());
        let (shown, shown_match) = excerpt(own, here);
        places.push(Place { column: range.start - start, range, line, shown, shown_match, ticked: true });
        ControlFlow::Continue(())
    })?;
    Ok(places)
}
