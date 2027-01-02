//! A quick note as a Markdown file on the disk, where the person wants it. The note stays what it is.

use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, TryRecvError};

use handshake_code_editor_files::atomic_save;
use handshake_shell_part::PartWaker;

/// The dialog of Windows, which waits on a thread of its own.
#[derive(Default)]
pub(crate) struct FileCopy(Option<Receiver<Result<Option<PathBuf>, String>>>);

fn write(name: &str, text: &str) -> Result<Option<PathBuf>, String> {
    let Some(path) = handshake_file_dialog::save("Copy the note to a file", ("Markdown", "*.md"), name, "md")? else {
        return Ok(None);
    };
    atomic_save(&path, text.as_bytes(), None)?;
    Ok(Some(path))
}

impl FileCopy {
    /// Asks the person where, unless the dialog is open already.
    pub fn ask(&mut self, name: String, text: String, waker: PartWaker) {
        if self.0.is_some() {
            return;
        }
        let (answer, answers) = mpsc::channel();
        std::thread::spawn(move || {
            // Who asked may be gone by now.
            _ = answer.send(write(&name, &text));
            waker.wake();
        });
        self.0 = Some(answers);
    }

    /// Where the file is, once. None: there is no answer yet, or the person chose nothing.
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
