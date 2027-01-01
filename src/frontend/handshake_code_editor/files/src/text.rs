//! What is opened as text, and what a save may overwrite. A save compares the content of the file with what
//! was opened or saved last, never only the time.

use std::collections::HashMap;
use std::io::Read;
use std::path::Path;
use std::sync::{Arc, Mutex};

use document_state::file_meta::Eol;
use sha2::{Digest, Sha256};

/// Larger files are refused: the editor holds and highlights the whole text.
const MAX_CODE_FILE_BYTES: u64 = 10 * 1024 * 1024;
/// The start of the error of a save that did not write because the file is not the one that was opened.
pub const CHANGED_ON_DISK: &str = "the file was changed outside Handshake";
const BOM: [u8; 3] = [0xEF, 0xBB, 0xBF];

pub type Hash = [u8; 32];

pub(crate) fn hash(bytes: &[u8]) -> Hash {
    Sha256::digest(bytes).into()
}

/// The content of a file on disk; `None` when there is no file.
pub fn disk_hash(path: &Path) -> Result<Option<Hash>, String> {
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
pub fn plain(path: &Path) -> String {
    let text = path.to_string_lossy();
    match text.strip_prefix(r"\\?\UNC\") {
        Some(share) => format!(r"\\{share}"),
        None => text.strip_prefix(r"\\?\").unwrap_or(&text).to_owned(),
    }
}

/// A file read as text: the text without the byte order mark, and what a save needs to keep its form.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiskText {
    pub text: String,
    pub form: Baseline,
}

/// What a code tab was opened from or saved to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Baseline {
    /// Content of the file; `None` when the person expects no file at the path.
    pub hash: Option<Hash>,
    pub bom: bool,
    /// The file has both `\r\n` and lone `\n`: its text is written as it is.
    pub mixed_new_lines: bool,
}

fn decode(bytes: Vec<u8>) -> Result<DiskText, String> {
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

pub fn read_text_file(path: &Path) -> Result<DiskText, String> {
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
fn encode(text: &str, form: Baseline, eol: Eol) -> Vec<u8> {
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

/// Write a document to the file the person picked, with its byte order mark and line endings. `seen` is
/// what was there when they agreed to replace it. Returns the form of the written file.
pub fn save_as(
    seen: Option<Hash>,
    text: &str,
    form: Baseline,
    eol: Eol,
    write: impl FnOnce(&[u8], Option<Option<Hash>>) -> Result<(), String>,
) -> Result<Baseline, String> {
    let bytes = encode(text, form, eol);
    write(&bytes, Some(seen))?;
    Ok(Baseline { hash: Some(hash(&bytes)), ..form })
}

/// The baselines of the open code documents, by document key. The save worker reads and updates them.
#[derive(Clone, Default)]
pub struct Baselines(Arc<Mutex<HashMap<String, Baseline>>>);

impl Baselines {
    fn map(&self) -> std::sync::MutexGuard<'_, HashMap<String, Baseline>> {
        self.0.lock().unwrap_or_else(|error| error.into_inner())
    }

    pub fn get(&self, key: &str) -> Option<Baseline> {
        self.map().get(key).copied()
    }

    pub fn set(&self, key: &str, baseline: Baseline) {
        self.map().insert(key.to_owned(), baseline);
    }

    pub fn is_empty(&self) -> bool {
        self.map().is_empty()
    }

    pub fn remove(&self, key: &str) {
        self.map().remove(key);
    }

    /// Write the text of a document over its file, only when the file is still the one that was opened or
    /// saved last. `baseline` is taken when the save starts, so a tab closed meanwhile does not remove the
    /// check or the byte order mark. `write` gets the bytes and the content that the file must still have
    /// when it is replaced (`Some(None)`: there must be no file).
    pub fn save(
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
