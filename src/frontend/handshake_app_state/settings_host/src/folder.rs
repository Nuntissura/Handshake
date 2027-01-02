//! The `.vscode/settings.json` of a folder.

use std::path::{Path, PathBuf};

use document_state::file_meta::Eol;
use handshake_code_editor_files::{atomic_save, disk_hash, read_text_file, save_as, Baseline, DiskText};

/// One folder whose settings are used or still being written.
#[derive(Default)]
pub(crate) struct FolderFile {
    pub text: String,
    pub trusted: bool,
    /// Until the file was read nothing can be written over it.
    pub form: Option<Baseline>,
    pub writing: bool,
    /// `text` is newer than what was last given to be written.
    pub changed: bool,
}

impl FolderFile {
    pub fn is_busy(&self) -> bool {
        self.writing || self.changed
    }
}

fn file(folder: &Path) -> PathBuf {
    folder.join(".vscode").join("settings.json")
}

/// Without a file the text is empty.
pub(crate) fn read(folder: &Path) -> Result<DiskText, String> {
    let file = file(folder);
    match disk_hash(&file)? {
        Some(_) => read_text_file(&file),
        None => Ok(DiskText { text: String::new(), form: Baseline { hash: None, bom: false, mixed_new_lines: false } }),
    }
}

/// Only when the file is still as it was read.
pub(crate) fn write(folder: &Path, text: &str, form: Baseline) -> Result<Baseline, String> {
    let file = file(folder);
    if let Some(parent) = file.parent() {
        std::fs::create_dir_all(parent).map_err(|error| error.to_string())?;
    }
    let eol = if text.contains("\r\n") { Eol::Crlf } else { Eol::Lf };
    save_as(form.hash, text, form, eol, |bytes, still| atomic_save(&file, bytes, still))
}
