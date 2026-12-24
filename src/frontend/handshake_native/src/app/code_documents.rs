//! Code files on disk, without the screen toolkit: what is opened as text, what a save may overwrite, and
//! what changed outside the app. A save compares the content of the file with what was opened or saved
//! last, never only the time.
use std::collections::HashMap;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::SystemTime;

use sha2::{Digest, Sha256};

use crate::code_editor::Eol;

/// Larger files are refused: the editor holds and highlights the whole text.
pub(super) const MAX_CODE_FILE_BYTES: u64 = 10 * 1024 * 1024;
/// The start of the error of a save that did not write because the file is not the one that was opened.
pub(super) const CHANGED_ON_DISK: &str = "the file was changed outside Handshake";
const BOM: [u8; 3] = [0xEF, 0xBB, 0xBF];

pub(super) type Hash = [u8; 32];

pub(super) fn hash(bytes: &[u8]) -> Hash {
    Sha256::digest(bytes).into()
}

/// The content of a file on disk; `None` when there is no file.
pub(super) fn disk_hash(path: &Path) -> Result<Option<Hash>, String> {
    let mut file = match std::fs::File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.to_string()),
    };
    let mut digest = Sha256::new();
    let mut part = vec![0_u8; 64 * 1024];
    loop {
        let read = file.read(&mut part).map_err(|error| error.to_string())?;
        if read == 0 {
            return Ok(Some(digest.finalize().into()));
        }
        digest.update(&part[..read]);
    }
}

/// A path as a person writes it (without the Windows `\\?\` prefix of a resolved path).
pub(super) fn plain(path: &Path) -> String {
    let text = path.to_string_lossy();
    match text.strip_prefix(r"\\?\UNC\") {
        Some(share) => format!(r"\\{share}"),
        None => text.strip_prefix(r"\\?\").unwrap_or(&text).to_owned(),
    }
}

/// A file read as text: the text without the byte order mark, and what a save needs to keep its form.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct DiskText {
    pub(super) text: String,
    pub(super) form: Baseline,
}

/// What a code tab was opened from or saved to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Baseline {
    /// Content of the file; `None` when the person expects no file at the path.
    pub(super) hash: Option<Hash>,
    pub(super) bom: bool,
    /// The file has both `\r\n` and lone `\n`: its text is written as it is.
    pub(super) mixed_new_lines: bool,
}

pub(super) fn decode(bytes: Vec<u8>) -> Result<DiskText, String> {
    let file_hash = hash(&bytes);
    if bytes.starts_with(&[0xFF, 0xFE]) || bytes.starts_with(&[0xFE, 0xFF]) {
        return Err("This file is UTF-16 text. Handshake opens UTF-8 text files.".to_owned());
    }
    if bytes.contains(&0) {
        return Err("This is not a text file, so it is not opened.".to_owned());
    }
    let bom = bytes.starts_with(&BOM);
    let mut text = String::from_utf8(bytes)
        .map_err(|_| "This file is not UTF-8 text, so it is not opened.".to_owned())?;
    if bom {
        text.drain(..BOM.len());
    }
    let crlf = text.matches("\r\n").count();
    let mixed_new_lines = crlf > 0 && crlf < text.matches('\n').count();
    Ok(DiskText { text, form: Baseline { hash: Some(file_hash), bom, mixed_new_lines } })
}

pub(super) fn read_text_file(path: &Path) -> Result<DiskText, String> {
    let meta = std::fs::metadata(path).map_err(|error| error.to_string())?;
    if !meta.is_file() {
        return Err("This is not a file.".to_owned());
    }
    let too_large = |bytes: u64| {
        format!(
            "This file is too large to open: {} MB. Handshake opens code files up to {} MB.",
            bytes.div_ceil(1024 * 1024),
            MAX_CODE_FILE_BYTES / (1024 * 1024),
        )
    };
    if meta.len() > MAX_CODE_FILE_BYTES {
        return Err(too_large(meta.len()));
    }
    let mut bytes = Vec::new();
    std::fs::File::open(path)
        .and_then(|file| file.take(MAX_CODE_FILE_BYTES + 1).read_to_end(&mut bytes))
        .map_err(|error| error.to_string())?;
    if bytes.len() as u64 > MAX_CODE_FILE_BYTES {
        return Err(too_large(bytes.len() as u64));
    }
    decode(bytes)
}

/// The bytes to write. Typed and pasted lines get the line ending of the file; a byte order mark stays.
pub(super) fn encode(text: &str, form: Baseline, eol: Eol) -> Vec<u8> {
    let mut bytes = if form.bom { BOM.to_vec() } else { Vec::new() };
    if form.mixed_new_lines {
        bytes.extend_from_slice(text.as_bytes());
    } else {
        let unix = text.replace("\r\n", "\n");
        match eol {
            Eol::Crlf => bytes.extend_from_slice(unix.replace('\n', "\r\n").as_bytes()),
            Eol::Lf => bytes.extend_from_slice(unix.as_bytes()),
        }
    }
    bytes
}

/// The baselines of the open code documents, by document key. The save worker reads and updates them.
#[derive(Clone, Default)]
pub(super) struct Baselines(Arc<Mutex<HashMap<String, Baseline>>>);

impl Baselines {
    fn map(&self) -> std::sync::MutexGuard<'_, HashMap<String, Baseline>> {
        self.0.lock().unwrap_or_else(|error| error.into_inner())
    }

    pub(super) fn get(&self, key: &str) -> Option<Baseline> {
        self.map().get(key).copied()
    }

    pub(super) fn set(&self, key: &str, baseline: Baseline) {
        self.map().insert(key.to_owned(), baseline);
    }

    pub(super) fn is_empty(&self) -> bool {
        self.map().is_empty()
    }

    pub(super) fn remove(&self, key: &str) {
        self.map().remove(key);
    }

    /// Write the text of a document over its file, only when the file is still the one that was opened or
    /// saved last. `baseline` is taken when the save starts, so a tab closed meanwhile does not remove the
    /// check or the byte order mark. `write` gets the bytes and the content that the file must still have
    /// when it is replaced (`Some(None)`: there must be no file).
    pub(super) fn save(
        &self,
        key: &str,
        path: &Path,
        baseline: Option<Baseline>,
        text: &str,
        eol: Eol,
        write: impl FnOnce(&[u8], Option<Option<Hash>>) -> Result<(), String>,
    ) -> Result<(), String> {
        let Some(baseline) = baseline else {
            return write(text.as_bytes(), None);
        };
        let bytes = encode(text, baseline, eol);
        let written = hash(&bytes);
        let now = disk_hash(path)?;
        if now != baseline.hash && now != Some(written) {
            return Err(CHANGED_ON_DISK.to_owned());
        }
        write(&bytes, Some(now))?;
        // Not for a document that was closed or read anew meanwhile.
        if let Some(entry) = self.map().get_mut(key).filter(|entry| **entry == baseline) {
            entry.hash = Some(written);
        }
        Ok(())
    }
}

/// What is at the path of an open document.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum OnDisk {
    Text(DiskText),
    /// A file that is not opened as text any more.
    Other { hash: Option<Hash>, why: String },
    Gone,
}

impl OnDisk {
    pub(super) fn hash(&self) -> Option<Hash> {
        match self {
            OnDisk::Text(disk) => disk.form.hash,
            OnDisk::Other { hash, .. } => *hash,
            OnDisk::Gone => None,
        }
    }
}

/// Time and length of a file, to read it only after it was touched.
pub(super) type Stamp = Option<(Option<SystemTime>, u64)>;

/// `None` when the file still has the stamp `seen`; otherwise its new stamp and content.
pub(super) fn look(path: &Path, seen: Option<Stamp>) -> Option<(Stamp, OnDisk)> {
    let stamp = match std::fs::metadata(path) {
        Ok(meta) => Some((meta.modified().ok(), meta.len())),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        // Not readable at this moment: look again later.
        Err(_) => return None,
    };
    if seen == Some(stamp) {
        return None;
    }
    let disk = if stamp.is_none() {
        OnDisk::Gone
    } else {
        match read_text_file(path) {
            Ok(text) => OnDisk::Text(text),
            Err(why) => OnDisk::Other { hash: disk_hash(path).ok()?, why },
        }
    };
    Some((stamp, disk))
}

/// An outside change that the person has to decide about.
pub(super) struct Conflict {
    pub(super) key: String,
    pub(super) path: PathBuf,
    /// What the file holds now; `None` while it is read.
    pub(super) theirs: Option<OnDisk>,
}

/// What the app does about a look at an open file.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Seen {
    Nothing,
    /// The tab has no unsaved text: it takes the new content.
    Reload(DiskText),
    /// The person decides; a [`Conflict`] is open.
    Ask,
    /// The file of a tab without unsaved text is gone.
    Gone,
}

/// The outside changes of the open files.
#[derive(Default)]
pub(super) struct Watch {
    pub(super) stamps: HashMap<String, Stamp>,
    /// Content that the person already saw and left undecided.
    dismissed: HashMap<String, Option<Hash>>,
    pub(super) conflicts: Vec<Conflict>,
}

impl Watch {
    pub(super) fn forget(&mut self, key: &str) {
        self.stamps.remove(key);
        self.dismissed.remove(key);
        self.conflicts.retain(|conflict| conflict.key != key);
    }

    fn open(&mut self, key: &str, path: &Path, theirs: Option<OnDisk>) {
        match self.conflicts.iter_mut().find(|conflict| conflict.key == key) {
            Some(conflict) => conflict.theirs = theirs,
            None => self.conflicts.push(Conflict { key: key.to_owned(), path: path.to_owned(), theirs }),
        }
    }

    /// A save did not write: ask, after the file is read.
    pub(super) fn ask(&mut self, key: &str, path: &Path) {
        self.stamps.remove(key);
        self.dismissed.remove(key);
        self.open(key, path, None);
    }

    /// Decide later. The next save asks again; the same content does not ask again by itself.
    pub(super) fn later(&mut self, key: &str) {
        if let Some(theirs) = self.take(key).and_then(|conflict| conflict.theirs) {
            self.dismissed.insert(key.to_owned(), theirs.hash());
        }
    }

    pub(super) fn take(&mut self, key: &str) -> Option<Conflict> {
        let index = self.conflicts.iter().position(|conflict| conflict.key == key)?;
        Some(self.conflicts.remove(index))
    }

    pub(super) fn seen(&mut self, key: &str, path: &Path, disk: OnDisk, baseline: Baseline, dirty: bool) -> Seen {
        if disk.hash() == baseline.hash {
            self.dismissed.remove(key);
            self.take(key);
            return Seen::Nothing;
        }
        if self.conflicts.iter().any(|conflict| conflict.key == key) {
            self.open(key, path, Some(disk));
            return Seen::Nothing;
        }
        match disk {
            OnDisk::Text(text) if !dirty => Seen::Reload(text),
            OnDisk::Gone if !dirty => Seen::Gone,
            disk => {
                if self.dismissed.get(key) == Some(&disk.hash()) {
                    return Seen::Nothing;
                }
                self.open(key, path, Some(disk));
                Seen::Ask
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_outside_change_reloads_a_clean_tab_and_asks_about_unsaved_text() {
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("a.rs");
        std::fs::write(&path, "one\n").unwrap();
        let opened = read_text_file(&path).unwrap().form;
        let (stamp, _) = look(&path, None).unwrap();
        assert!(look(&path, Some(stamp)).is_none());

        std::fs::write(&path, "other\n").unwrap();
        let (_, disk) = look(&path, Some(stamp)).unwrap();
        let mut watch = Watch::default();
        assert!(matches!(watch.seen("a", &path, disk.clone(), opened, false), Seen::Reload(t) if t.text == "other\n"));
        assert_eq!(watch.seen("a", &path, disk.clone(), opened, true), Seen::Ask);
        watch.later("a");
        assert_eq!(watch.seen("a", &path, disk, opened, true), Seen::Nothing);
        std::fs::remove_file(&path).unwrap();
        assert_eq!(watch.seen("a", &path, OnDisk::Gone, opened, true), Seen::Ask);
    }

    fn write_plain(path: &Path) -> impl FnOnce(&[u8], Option<Option<Hash>>) -> Result<(), String> + '_ {
        move |bytes, _| std::fs::write(path, bytes).map_err(|error| error.to_string())
    }

    #[test]
    fn save_keeps_the_form_never_overwrites_an_outside_change_and_refuses_what_is_no_text() {
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("a.rs");
        std::fs::write(&path, b"\xEF\xBB\xBFfn a() {}\r\n").unwrap();
        let opened = read_text_file(&path).unwrap();
        assert_eq!(opened.text, "fn a() {}\r\n");
        let baselines = Baselines::default();
        baselines.set("a", opened.form);

        // A typed line has a lone `\n`; the file keeps its CRLF and its byte order mark.
        let typed = format!("{}fn b() {{}}\n", opened.text);
        let held = baselines.get("a");
        baselines.save("a", &path, held, &typed, Eol::Crlf, write_plain(&path)).unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"\xEF\xBB\xBFfn a() {}\r\nfn b() {}\r\n");

        // Same length and possibly the same time: only the content tells.
        std::fs::write(&path, b"\xEF\xBB\xBFfn x() {}\r\nfn b() {}\r\n").unwrap();
        let held = baselines.get("a");
        let error = baselines.save("a", &path, held, "mine\n", Eol::Crlf, write_plain(&path)).unwrap_err();
        assert_eq!(error, CHANGED_ON_DISK);
        assert_eq!(std::fs::read(&path).unwrap(), b"\xEF\xBB\xBFfn x() {}\r\nfn b() {}\r\n");

        // The tab closes before its last save runs: that save is still checked and keeps the form.
        baselines.set("a", read_text_file(&path).unwrap().form);
        let held = baselines.get("a");
        baselines.remove("a");
        baselines.save("a", &path, held, "fn z() {}\n", Eol::Crlf, write_plain(&path)).unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"\xEF\xBB\xBFfn z() {}\r\n");
        assert!(baselines.get("a").is_none());

        // What is no text, or too large to hold, is not opened.
        let binary = folder.path().join("a.bin");
        std::fs::write(&binary, [1_u8, 0, 2]).unwrap();
        assert!(read_text_file(&binary).unwrap_err().contains("not a text file"));
        let large = folder.path().join("large.txt");
        std::fs::File::create(&large).unwrap().set_len(MAX_CODE_FILE_BYTES + 1).unwrap();
        assert!(read_text_file(&large).unwrap_err().contains("too large"));
    }
}
