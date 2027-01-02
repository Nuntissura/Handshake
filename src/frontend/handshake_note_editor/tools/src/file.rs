//! The file that the person chooses after [`crate::Wish::AddFile`].

use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, TryRecvError};

use handshake_shell_part::PartWaker;

/// The dialog of Windows, which waits on a thread of its own.
#[derive(Default)]
pub struct FileChoice(Option<Receiver<Result<Option<PathBuf>, String>>>);

impl FileChoice {
    /// Asks the person, unless the dialog is open already. `waker` is called when there is an answer.
    pub fn ask(&mut self, waker: PartWaker) {
        if self.0.is_some() {
            return;
        }
        let (answer, answers) = mpsc::channel();
        std::thread::spawn(move || {
            // Who asked may be gone by now.
            _ = answer.send(handshake_file_dialog::open("Add a file to the note", ("All files", "*.*")));
            waker.wake();
        });
        self.0 = Some(answers);
    }

    /// The answer, once. None: there is none yet, or the person chose nothing.
    pub fn take(&mut self) -> Option<Result<PathBuf, String>> {
        let answer = match self.0.as_ref()?.try_recv() {
            Err(TryRecvError::Empty) => return None,
            Err(TryRecvError::Disconnected) => Err("the dialog of Windows stopped".to_owned()),
            Ok(answer) => answer,
        };
        self.0 = None;
        answer.transpose()
    }
}
