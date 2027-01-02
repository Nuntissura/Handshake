//! How a file stands on disk: its encoding and its line ends. A save writes them back as they were.

use std::io::Read;
use std::path::Path;

use document_state::file_meta::Eol;
use handshake_code_editor_files::{atomic_save, disk_hash, Hash};
use handshake_code_editor_text_encoding::{decode, decode_as, encode, Encoding, Form};
use sha2::{Digest, Sha256};

/// Larger files are shown byte by byte: the editor holds the whole text.
pub const LARGEST_TEXT: u64 = 50 * 1024 * 1024;

/// How the text of a document stands in its file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FileForm {
    pub text: Form,
    pub eol: Eol,
    /// The file has both line ends; its text is written as it is until the person chooses one.
    pub is_mixed: bool,
}

impl FileForm {
    /// Of a file that does not exist yet. `charset` is the name in an `.editorconfig`.
    pub fn of_new_file(charset: Option<&str>, eol: Eol) -> Self {
        let name = charset.unwrap_or("utf-8");
        let mark = name.eq_ignore_ascii_case("utf-8-bom") || name.to_ascii_lowercase().starts_with("utf-16");
        let encoding = Encoding::by_name(name.trim_end_matches("-bom")).unwrap_or(Encoding::UTF_8);
        Self { text: Form { encoding, mark }, eol, is_mixed: false }
    }

    /// The name of the encoding as the status bar shows it.
    pub fn encoding_label(&self) -> String {
        let mark = if self.text.mark && self.text.encoding == Encoding::UTF_8 { " with BOM" } else { "" };
        format!("{}{mark}", self.text.encoding.name())
    }
}

/// A file that was read as text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReadText {
    pub text: String,
    pub form: FileForm,
    pub hash: Hash,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReadError {
    /// It can be shown byte by byte.
    NotText(String),
    /// There is nothing to show.
    NotRead(String),
}

pub fn hash(bytes: &[u8]) -> Hash {
    Sha256::digest(bytes).into()
}

/// Reads a file. `chosen` is the encoding in which the person opens it; `other` is for a file that is not Unicode.
pub fn read(path: &Path, chosen: Option<Encoding>, other: Encoding) -> Result<ReadText, ReadError> {
    let not_read = |error: std::io::Error| ReadError::NotRead(error.to_string());
    let file = std::fs::File::open(path).map_err(not_read)?;
    if !file.metadata().map_err(not_read)?.is_file() {
        return Err(ReadError::NotRead("this is not a file".to_owned()));
    }
    let mut bytes = Vec::new();
    file.take(LARGEST_TEXT + 1).read_to_end(&mut bytes).map_err(not_read)?;
    if bytes.len() as u64 > LARGEST_TEXT {
        return Err(ReadError::NotText(format!("It is larger than {} MB.", LARGEST_TEXT / (1024 * 1024))));
    }
    let read = match chosen {
        Some(encoding) => [true, false].into_iter().find_map(|mark| {
            let form = Form { encoding, mark };
            // An encoding without a mark of its own has only the plain form.
            let marked = mark && Form::candidates(&bytes, encoding).first().is_some_and(|first| *first == form);
            (marked || !mark).then(|| decode_as(&bytes, form)).flatten().map(|text| (text, form))
        }),
        None => decode(&bytes, other),
    };
    let Some((text, form)) = read else {
        return Err(ReadError::NotText(match chosen {
            Some(encoding) => format!("It is no text in {}.", encoding.name()),
            None => "It is not a text file.".to_owned(),
        }));
    };
    let windows = text.matches("\r\n").count();
    let is_mixed = windows > 0 && windows < text.matches('\n').count();
    let form = FileForm { text: form, eol: Eol::detect(&text), is_mixed };
    Ok(ReadText { form, hash: hash(&bytes), text })
}

/// The bytes of the file with this text. Typed and pasted lines get the line end of the file.
fn bytes(text: &str, form: &FileForm) -> Result<Vec<u8>, String> {
    let written = if form.is_mixed { text.to_owned() } else { form.eol.rewrite(text) };
    encode(&written, form.text).map_err(|letter| {
        format!("{} has no letter \u{201c}{letter}\u{201d}. Choose another encoding, such as UTF-8.", form.text.encoding.name())
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WriteError {
    /// The file is not the one that was read or saved last. The person decides.
    ChangedOutside,
    Other(String),
}

/// Writes the text in one step. `seen` is what the file held when it was read or saved last; `None` when there was no
/// file. Nothing is written over anything else. Gives the new content, with its bytes when they were not there already.
pub fn write(path: &Path, text: &str, form: &FileForm, seen: Option<Hash>) -> Result<(Hash, Option<Vec<u8>>), WriteError> {
    let bytes = bytes(text, form).map_err(WriteError::Other)?;
    let written = hash(&bytes);
    let now = disk_hash(path).map_err(WriteError::Other)?;
    if now == Some(written) {
        return Ok((written, None));
    }
    if now != seen {
        return Err(WriteError::ChangedOutside);
    }
    atomic_save(path, &bytes, Some(now)).map_err(|why| {
        if why.starts_with(handshake_code_editor_files::CHANGED_ON_DISK) { WriteError::ChangedOutside } else { WriteError::Other(why) }
    })?;
    Ok((written, Some(bytes)))
}
