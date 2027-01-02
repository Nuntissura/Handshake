//! The dialog of Windows to choose the file to compare with, beside the thread of the window.

use std::path::PathBuf;
use std::sync::mpsc;

use handshake_shell_part::PartWaker;

type Chosen = Result<Option<PathBuf>, String>;

/// At most one dialog is open.
#[derive(Default)]
pub(crate) struct Choosing(Option<mpsc::Receiver<Chosen>>);

impl Choosing {
    /// Only after the person asked for it: the dialog takes the keyboard.
    pub fn start(&mut self, waker: PartWaker) -> Result<(), String> {
        if self.0.is_some() {
            return Ok(());
        }
        let (send, chosen) = mpsc::channel();
        let asks = move || {
            // Nobody waits for it when the window closed meanwhile.
            let _ = send.send(handshake_file_dialog::open("Compare With", ("All files", "*.*")));
            waker.wake();
        };
        let asked = std::thread::Builder::new().name("choose-to-compare".to_owned()).spawn(asks);
        asked.map_err(|error| format!("The dialog cannot be opened: {error}"))?;
        self.0 = Some(chosen);
        Ok(())
    }

    /// The file that was chosen, once.
    pub fn take(&mut self) -> Chosen {
        let taken = match self.0.as_ref().map(mpsc::Receiver::try_recv) {
            None | Some(Err(mpsc::TryRecvError::Empty)) => return Ok(None),
            Some(Err(mpsc::TryRecvError::Disconnected)) => Err("The dialog ended without an answer.".to_owned()),
            Some(Ok(chosen)) => chosen,
        };
        self.0 = None;
        taken
    }
}
