//! What a replacement changes in one file, its writing and its way back.

use std::ops::{ControlFlow, Range};
use std::path::{Path, PathBuf};

use handshake_code_editor_files::{atomic_save, Hash, CHANGED_ON_DISK};

use crate::pattern::Pattern;
use crate::replacement::Replacement;
use crate::search::{hash, mark, read, FileFound, Place};

/// A file that is not searched or not written, and why.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LeftAlone {
    pub path: PathBuf,
    pub name: String,
    pub why: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Edit {
    pub place: Place,
    /// What the match becomes.
    pub new: String,
}

/// The changes of one file, before they are written.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileChange {
    pub path: PathBuf,
    pub name: String,
    pub edits: Vec<Edit>,
    hash: Hash,
    /// The length of the byte order mark, which the ranges do not count.
    mark: usize,
}

/// Puts one written file back.
#[derive(Debug)]
pub(crate) struct WayBack {
    pub path: PathBuf,
    pub name: String,
    before: Hash,
    after: Hash,
    edits: Vec<(Range<usize>, String)>,
}

/// Why a file was not put back, and whether a later try can still do it.
pub(crate) struct NotBack {
    pub why: String,
    pub later: bool,
}

const CHANGED: &str = "changed since the search";

/// The text with the edits in it, and the edits that undo them. `None` when they do not fit the text.
fn splice<'a>(
    text: &str,
    edits: impl Iterator<Item = (Range<usize>, &'a str)>,
) -> Option<(String, Vec<(Range<usize>, String)>)> {
    let (mut out, mut back, mut done) = (String::with_capacity(text.len()), Vec::new(), 0);
    for (range, new) in edits {
        out.push_str(text.get(done..range.start)?);
        let start = out.len();
        out.push_str(new);
        back.push((start..out.len(), text.get(range.clone())?.to_owned()));
        done = range.end;
    }
    out.push_str(text.get(done..)?);
    Some((out, back))
}

/// The text of the file when it still has this content.
fn read_same(path: &Path, expected: Hash) -> Result<String, String> {
    match read(path)? {
        Some(text) if hash(text.as_bytes()) == expected => Ok(text),
        _ => Err(CHANGED.to_owned()),
    }
}

fn write(path: &Path, text: &str, still: Hash) -> Result<(), String> {
    if std::fs::metadata(path).map_err(|error| error.to_string())?.permissions().readonly() {
        return Err("the file is read-only".to_owned());
    }
    atomic_save(path, text.as_bytes(), Some(Some(still)))
}

impl FileChange {
    /// What the ticked places of a file become. `None` when nothing changes.
    pub(crate) fn of(file: &FileFound, pattern: &Pattern, replacement: &Replacement) -> Result<Option<Self>, String> {
        let text = read_same(&file.path, file.hash)?;
        let mark = mark(&text);
        let text = &text[mark..];
        let windows_lines = text.find('\n').is_some_and(|at| text[..at].ends_with('\r'));
        let mut edits = Vec::new();
        let mut listed = file.places.iter();
        // The content is the same, so the matches come in the order in which they were listed.
        pattern.each(text, |captures, range| {
            let Some(place) = listed.next().filter(|place| place.range == range) else {
                return ControlFlow::Break(());
            };
            if place.ticked {
                let new = replacement.of(&captures, pattern.is_regex, windows_lines);
                if new != text[range] {
                    edits.push(Edit { place: place.clone(), new });
                }
            }
            ControlFlow::Continue(())
        })?;
        Ok((!edits.is_empty()).then(|| Self {
            path: file.path.clone(),
            name: file.name.clone(),
            edits,
            hash: file.hash,
            mark,
        }))
    }

    fn replaced(&self) -> Result<(String, String, Vec<(Range<usize>, String)>), String> {
        let text = read_same(&self.path, self.hash)?;
        let edits = self.edits.iter().map(|edit| {
            let range = &edit.place.range;
            (range.start + self.mark..range.end + self.mark, edit.new.as_str())
        });
        let (after, back) = splice(&text, edits).ok_or(CHANGED)?;
        Ok((text, after, back))
    }

    /// The whole text before and after, for a comparison side by side. Reads the file.
    pub fn texts(&self) -> Result<(String, String), String> {
        self.replaced().map(|(before, after, _)| (before, after))
    }

    pub(crate) fn write(&self) -> Result<WayBack, String> {
        let (_, after, edits) = self.replaced()?;
        write(&self.path, &after, self.hash).map_err(|why| {
            if why.starts_with(CHANGED_ON_DISK) { CHANGED.to_owned() } else { why }
        })?;
        Ok(WayBack {
            path: self.path.clone(),
            name: self.name.clone(),
            before: self.hash,
            after: hash(after.as_bytes()),
            edits,
        })
    }
}

impl WayBack {
    /// Puts the file back when nobody wrote it since.
    pub fn put_back(&self) -> Result<(), NotBack> {
        let edited = || NotBack { why: "edited since".to_owned(), later: false };
        // A file that cannot be read or written now may be later.
        let later = |why: String| NotBack { why, later: true };
        let bytes = match std::fs::read(&self.path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Err(NotBack { why: "deleted since".to_owned(), later: false });
            }
            Err(error) => return Err(later(error.to_string())),
        };
        if hash(&bytes) != self.after {
            return Err(edited());
        }
        let now = String::from_utf8(bytes).map_err(|_| edited())?;
        let edits = self.edits.iter().map(|(range, old)| (range.clone(), old.as_str()));
        let (text, _) = splice(&now, edits)
            .filter(|(text, _)| hash(text.as_bytes()) == self.before)
            .ok_or_else(edited)?;
        write(&self.path, &text, self.after).map_err(|why| {
            if why.starts_with(CHANGED_ON_DISK) { edited() } else { later(why) }
        })
    }
}
