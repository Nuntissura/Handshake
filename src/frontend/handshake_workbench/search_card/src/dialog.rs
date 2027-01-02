//! The dialogs of Windows that the card asks the person with.

use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, TryRecvError};

use handshake_code_editor_files::atomic_save;
use handshake_shell_part::PartWaker;

/// One dialog, which waits on a thread of its own.
#[derive(Default)]
pub(crate) struct Dialog(Option<Receiver<Result<Option<PathBuf>, String>>>);

/// A quick note as a Markdown file on the disk, where the person wants it. The note stays what it is.
pub(crate) fn copy_to_file(name: &str, text: &str) -> Result<Option<PathBuf>, String> {
    let Some(path) = handshake_file_dialog::save("Copy the note to a file", ("Markdown", "*.md"), name, "md")? else {
        return Ok(None);
    };
    atomic_save(&path, text.as_bytes(), None)?;
    Ok(Some(path))
}

pub(crate) fn folder() -> Result<Option<PathBuf>, String> {
    handshake_file_dialog::folder("Add a folder to the note")
}

impl Dialog {
    /// Asks the person, unless this dialog is open already.
    pub fn ask(&mut self, waker: PartWaker, asks: impl FnOnce() -> Result<Option<PathBuf>, String> + Send + 'static) {
        if self.0.is_some() {
            return;
        }
        let (answer, answers) = mpsc::channel();
        std::thread::spawn(move || {
            // Who asked may be gone by now.
            _ = answer.send(asks());
            waker.wake();
        });
        self.0 = Some(answers);
    }

    /// The path, once. None: there is no answer yet, or the person chose nothing.
    pub fn take(&mut self) -> Option<Result<PathBuf, String>> {
        let answer = match self.0.as_ref()?.try_recv() {
            Err(TryRecvError::Empty) => return None,
            Err(TryRecvError::Disconnected) => Err("The dialog of Windows stopped.".to_owned()),
            Ok(answer) => answer,
        };
        self.0 = None;
        answer.transpose()
    }
}
