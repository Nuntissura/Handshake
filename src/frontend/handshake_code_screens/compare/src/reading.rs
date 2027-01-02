//! Reads files for a comparison, beside the thread of the window.

use std::path::PathBuf;
use std::sync::mpsc;

use handshake_code_documents::form::{self, ReadError};
use handshake_code_editor_text_encoding::Encoding;
use handshake_shell_part::PartWaker;

/// Which file is read: the number of the pair, and whether it is its new side.
pub(crate) type Place = (usize, bool);

pub(crate) struct Read {
    pub place: Place,
    pub text: Result<String, String>,
}

/// Ends by itself when it is dropped.
pub(crate) struct Reading {
    read: mpsc::Receiver<Read>,
    thread: std::thread::JoinHandle<()>,
}

impl Reading {
    pub fn start(files: Vec<(Place, PathBuf)>, other: Encoding, waker: PartWaker) -> Result<Self, String> {
        let (send, read) = mpsc::channel();
        let reads = move || {
            for (place, path) in files {
                let text = form::read(&path, None, other).map(|read| read.text).map_err(|error| match error {
                    ReadError::NotText(why) | ReadError::NotRead(why) => why,
                });
                if send.send(Read { place, text }).is_err() {
                    return;
                }
                waker.wake();
            }
        };
        let started = std::thread::Builder::new().name("read-to-compare".to_owned()).spawn(reads);
        let thread = started.map_err(|error| format!("The files cannot be read: {error}"))?;
        Ok(Self { read, thread })
    }

    pub fn news(&self) -> Vec<Read> {
        self.read.try_iter().collect()
    }

    /// Everything was read. Ask before [`Self::news`], or the last of it can be missed.
    pub fn is_done(&self) -> bool {
        self.thread.is_finished()
    }
}
