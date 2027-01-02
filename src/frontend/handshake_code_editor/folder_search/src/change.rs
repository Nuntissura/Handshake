//! What a replacement changes in one file, its writing and its way back.

use std::ops::{ControlFlow, Range};
use std::path::{Path, PathBuf};

use handshake_code_editor_files::{atomic_save, Hash, CHANGED_ON_DISK};
use handshake_code_editor_text_encoding::{decode_as, encode, Form};

use crate::pattern::Pattern;
use crate::replacement::Replacement;
use crate::read::{read_same, Kind, CHANGED};
use crate::search::{hash, FileFound, Place};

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
    /// In the order of the text.
    pub edits: Vec<Edit>,
    pub(crate) hash: Hash,
    pub(crate) form: Form,
}

/// Puts one written file back.
#[derive(Debug)]
pub(crate) struct WayBack {
    pub path: PathBuf,
    pub name: String,
    before: Hash,
    after: Hash,
    form: Form,
    edits: Vec<(Range<usize>, String)>,
}

/// Why a file was not put back, and whether a later try can still do it.
pub(crate) struct NotBack {
    pub why: String,
    pub later: bool,
}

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

fn bytes(text: &str, form: Form) -> Result<Vec<u8>, String> {
    encode(text, form)
        .map_err(|lost| format!("its encoding {} does not have the letter \u{201c}{lost}\u{201d}", form.encoding.name()))
}

fn write(path: &Path, bytes: &[u8], still: Hash) -> Result<(), String> {
    if std::fs::metadata(path).map_err(|error| error.to_string())?.permissions().readonly() {
        return Err("the file is read-only".to_owned());
    }
    atomic_save(path, bytes, Some(Some(still)))
}

impl FileChange {
    /// What the ticked places of a file become. `None` when nothing changes.
    pub(crate) fn of(file: &FileFound, pattern: &Pattern, replacement: &Replacement) -> Result<Option<Self>, String> {
        let Kind::Text(form) = file.kind else { return Err("too large to change".to_owned()) };
        let text = &read_same(&file.path, file.hash, form)?;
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
            form,
        }))
    }

    fn replaced(&self) -> Result<(String, String, Vec<(Range<usize>, String)>), String> {
        let text = read_same(&self.path, self.hash, self.form)?;
        let edits = self.edits.iter().map(|edit| (edit.place.range.clone(), edit.new.as_str()));
        let (after, back) = splice(&text, edits).ok_or(CHANGED)?;
        Ok((text, after, back))
    }

    /// The whole text before and after, for a comparison side by side. Reads the file.
    pub fn texts(&self) -> Result<(String, String), String> {
        self.replaced().map(|(before, after, _)| (before, after))
    }

    pub(crate) fn write(&self) -> Result<WayBack, String> {
        let (_, after, edits) = self.replaced()?;
        let after = bytes(&after, self.form)?;
        write(&self.path, &after, self.hash).map_err(|why| {
            if why.starts_with(CHANGED_ON_DISK) { CHANGED.to_owned() } else { why }
        })?;
        Ok(WayBack {
            path: self.path.clone(),
            name: self.name.clone(),
            before: self.hash,
            after: hash(&after),
            form: self.form,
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
        let now = match std::fs::read(&self.path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Err(NotBack { why: "deleted since".to_owned(), later: false });
            }
            Err(error) => return Err(later(error.to_string())),
        };
        if hash(&now) != self.after {
            return Err(edited());
        }
        let now = decode_as(&now, self.form).ok_or_else(edited)?;
        let edits = self.edits.iter().map(|(range, old)| (range.clone(), old.as_str()));
        let before = splice(&now, edits)
            .and_then(|(text, _)| encode(&text, self.form).ok())
            .filter(|before| hash(before) == self.before)
            .ok_or_else(edited)?;
        write(&self.path, &before, self.after).map_err(|why| {
            if why.starts_with(CHANGED_ON_DISK) { edited() } else { later(why) }
        })
    }
}
