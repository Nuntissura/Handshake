//! The `.vscode/settings.json` of a folder.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use document_state::file_meta::Eol;
use handshake_code_editor_files::{atomic_save, disk_hash, read_text_file, save_as, Baseline, DiskText};

/// One folder whose settings are used or still being written.
#[derive(Default)]
pub(crate) struct FolderFile {
    pub text: String,
    pub trusted: bool,
    /// Until the file was read nothing can be written over it.
    pub is_read: bool,
    pub writing: bool,
    pub disk: Arc<Disk>,
}

/// What the threads that write the file share.
#[derive(Default)]
pub(crate) struct Disk {
    /// As the file was read or written last. Locked while it is being written.
    form: Mutex<Option<Baseline>>,
    /// The text to write.
    next: Mutex<Option<String>>,
}

fn lock<T>(shared: &Mutex<T>) -> MutexGuard<'_, T> {
    shared.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Disk {
    pub fn was_read(&self, form: Option<Baseline>) {
        *lock(&self.form) = form;
    }

    pub fn give(&self, text: String) {
        *lock(&self.next) = Some(text);
    }

    /// Writes until nothing more was given, after another thread that does the same. After an error the rest is dropped.
    pub fn write(&self, folder: &Path) -> Result<(), String> {
        let mut form = lock(&self.form);
        loop {
            let next = lock(&self.next).take();
            let (Some(text), Some(before)) = (next, *form) else { return Ok(()) };
            match write(folder, &text, before) {
                Ok(after) => *form = Some(after),
                Err(why) => {
                    lock(&self.next).take();
                    return Err(why);
                }
            }
        }
    }
}

impl FolderFile {
    pub fn is_busy(&self) -> bool {
        self.writing || lock(&self.disk.next).is_some()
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
fn write(folder: &Path, text: &str, form: Baseline) -> Result<Baseline, String> {
    let file = file(folder);
    if let Some(parent) = file.parent() {
        std::fs::create_dir_all(parent).map_err(|error| error.to_string())?;
    }
    let eol = if text.contains("\r\n") { Eol::Crlf } else { Eol::Lf };
    save_as(form.hash, text, form, eol, |bytes, still| atomic_save(&file, bytes, still))
}
