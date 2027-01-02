//! Reading the files: a small one as a whole, a large one in parts.

use std::fs::File;
use std::io::Read;
use std::path::Path;

use handshake_code_editor_files::Hash;
use handshake_code_editor_text_encoding::{decode, decode_as, encode, Encoding, Form, Reader, SAMPLE};
use sha2::{Digest, Sha256};

use crate::pattern::Pattern;
use crate::search::{hash, places, Place};

const MB: usize = 1024 * 1024;
/// The editor opens files up to this size. Larger ones are searched in parts.
const WHOLE: usize = 10 * MB;
/// Larger files are not searched.
const LARGEST: usize = 512 * MB;
const PART: usize = 8 * MB;
/// The longest line in a large file.
const LONGEST_LINE: usize = 64 * MB;

pub(crate) const CHANGED: &str = "changed since the search";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Kind {
    /// Can be opened and changed.
    Text(Form),
    /// Was read in parts.
    Large,
}

pub(crate) struct Searched {
    pub hash: Hash,
    pub kind: Kind,
    pub places: Vec<Place>,
}

fn megabytes(size: u64) -> u64 {
    size.div_ceil(MB as u64)
}

/// A file that could not be read as text: without zeros it was meant to be one.
fn unread(start: &[u8], other: Encoding) -> Result<Option<Searched>, String> {
    if start.iter().take(SAMPLE).any(|byte| *byte == 0) {
        return Ok(None);
    }
    Err(format!("its text is not UTF-8 and not {}", other.name()))
}

/// The matches in a file; `None` for a file that is not text. An error is the reason why a text file is not
/// searched. `go_on` is asked before each match is listed, `stopped` while a large file is read.
pub(crate) fn search_file(
    path: &Path,
    pattern: &Pattern,
    other: Encoding,
    go_on: &dyn Fn() -> bool,
    stopped: &dyn Fn() -> bool,
) -> Result<Option<Searched>, String> {
    let size = std::fs::metadata(path).map_err(|error| error.to_string())?.len();
    if size <= WHOLE as u64 {
        let bytes = std::fs::read(path).map_err(|error| error.to_string())?;
        let Some((text, form)) = decode(&bytes, other) else { return unread(&bytes, other) };
        let places = places(&text, pattern, go_on)?;
        return Ok(Some(Searched { hash: hash(&bytes), kind: Kind::Text(form), places }));
    }
    if size > LARGEST as u64 {
        return Err(format!("too large: {} MB", megabytes(size)));
    }
    let mut start = Vec::with_capacity(SAMPLE);
    let open = || File::open(path).map_err(|error| error.to_string());
    open()?.take(SAMPLE as u64).read_to_end(&mut start).map_err(|error| error.to_string())?;
    let Some(breaks) = pattern.breaks else {
        if Form::candidates(&start, other).is_empty() {
            return Ok(None);
        }
        return Err(format!("too large for an expression over several lines: {} MB", megabytes(size)));
    };
    for form in Form::candidates(&start, other) {
        if let Some(found) = in_parts(open()?, form, pattern, breaks, go_on, stopped)? {
            return Ok(Some(found));
        }
    }
    unread(&start, other)
}

/// `None` when the file is not text in this form.
fn in_parts(
    file: File,
    form: Form,
    pattern: &Pattern,
    breaks: usize,
    go_on: &dyn Fn() -> bool,
    stopped: &dyn Fn() -> bool,
) -> Result<Option<Searched>, String> {
    let mut file = file.take(LARGEST as u64 + 1);
    let (mut reader, mut digest, mut all) = (Reader::new(form), Sha256::new(), Vec::<Place>::new());
    let (mut part, mut text) = (Vec::with_capacity(PART), String::new());
    // What came before `text`: its bytes and lines, and the end of the last match.
    let (mut before, mut lines, mut done, mut size) = (0, 0, 0, 0);
    loop {
        part.clear();
        let read = file.by_ref().take(PART as u64).read_to_end(&mut part).map_err(|error| error.to_string())?;
        digest.update(&part);
        size += read;
        if size > LARGEST {
            return Err("too large: it grows".to_owned());
        }
        let last = read < PART;
        if !reader.read(&part, last, &mut text) {
            return Ok(None);
        }
        // Whole lines are searched. A match that starts in the last ones can go on in the next part.
        let whole = if last { text.len() } else { text.rfind('\n').map_or(0, |at| at + 1) };
        let keep = if last {
            whole
        } else {
            text[..whole].rmatch_indices('\n').nth(breaks).map_or(0, |(at, _)| at + 1)
        };
        for mut place in places(&text[..whole], pattern, go_on)? {
            let range = before + place.range.start..before + place.range.end;
            if place.range.start >= keep || range.start < done {
                continue;
            }
            done = range.end;
            place.range = range;
            place.line += lines;
            all.push(place);
        }
        if last || stopped() {
            return Ok(Some(Searched { hash: digest.finalize().into(), kind: Kind::Large, places: all }));
        }
        if text.len() - keep > LONGEST_LINE {
            return Err(format!("a line is longer than {} MB", LONGEST_LINE / MB));
        }
        lines += text[..keep].matches('\n').count();
        before += keep;
        text.drain(..keep);
    }
}

/// The text of the file when it still has this content. An error also for a file of which not every byte
/// would come back.
pub(crate) fn read_same(path: &Path, expected: Hash, form: Form) -> Result<String, String> {
    let bytes = std::fs::read(path).map_err(|error| error.to_string())?;
    if hash(&bytes) != expected {
        return Err(CHANGED.to_owned());
    }
    let text = decode_as(&bytes, form).ok_or(CHANGED)?;
    if encode(&text, form).as_deref() != Ok(&bytes[..]) {
        return Err(format!("its text cannot be written back exactly as {}", form.encoding.name()));
    }
    Ok(text)
}
