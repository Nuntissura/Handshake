//! The dialogs of Windows for a file to open and a place to save. They wait on a thread of their own.

use std::path::PathBuf;
use std::sync::mpsc::{channel, Receiver, TryRecvError};
use std::thread;

use handshake_code_documents::{Actor, FileId};
use handshake_shell_part::PartWaker;

const ANY: (&str, &str) = ("All files", "*.*");

/// What the chosen place is for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Purpose {
    Open,
    Save(FileId, Actor),
}

#[derive(Default)]
pub(crate) struct Chooser {
    waker: Option<PartWaker>,
    open: Option<(Purpose, Receiver<Result<Option<PathBuf>, String>>)>,
}

impl Chooser {
    pub fn started(&mut self, waker: PartWaker) {
        self.waker = Some(waker);
    }

    pub fn is_open(&self) -> bool {
        self.open.is_some()
    }

    /// Shows the dialog, when none is open. `name`: what is proposed for a new file.
    ///
    /// # Errors
    ///
    /// Windows gives no thread.
    pub fn ask(&mut self, purpose: Purpose, name: &str) -> Result<(), String> {
        if self.is_open() {
            return Ok(());
        }
        let (send, receive) = channel();
        let (name, waker) = (name.to_owned(), self.waker.clone());
        let ending = name.rsplit_once('.').map_or("txt", |(_, ending)| ending).to_owned();
        let asks = move || {
            let chosen = match purpose {
                Purpose::Open => handshake_file_dialog::open("Open File", ANY),
                Purpose::Save(..) => handshake_file_dialog::save("Save As", ANY, &name, &ending),
            };
            // The window may be closed in the meantime.
            let _ = send.send(chosen);
            if let Some(waker) = waker {
                waker.wake();
            }
        };
        thread::Builder::new().name("file dialog".to_owned()).spawn(asks).map_err(|error| error.to_string())?;
        self.open = Some((purpose, receive));
        Ok(())
    }

    /// What was chosen, once; no path when the person chose none.
    pub fn take(&mut self) -> Option<(Purpose, Result<Option<PathBuf>, String>)> {
        let (purpose, receive) = self.open.as_ref()?;
        let chosen = match receive.try_recv() {
            Ok(chosen) => chosen,
            Err(TryRecvError::Empty) => return None,
            Err(TryRecvError::Disconnected) => Err("The dialog of Windows ended by itself.".to_owned()),
        };
        let purpose = *purpose;
        self.open = None;
        Some((purpose, chosen))
    }
}
