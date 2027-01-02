//! Work away from the window, such as a dialog of Windows that waits for the person.

use std::sync::mpsc;

/// One piece of work at a time, with an answer.
pub struct Beside<T> {
    sender: mpsc::Sender<T>,
    answers: mpsc::Receiver<T>,
    busy: bool,
}

impl<T: Send + 'static> Beside<T> {
    pub fn new() -> Self {
        let (sender, answers) = mpsc::channel();
        Self { sender, answers, busy: false }
    }

    pub fn is_busy(&self) -> bool {
        self.busy
    }

    /// `wake` is called when the answer is there.
    pub fn start(&mut self, wake: impl Fn() + Send + 'static, work: impl FnOnce() -> T + Send + 'static) -> Result<(), String> {
        if self.busy {
            return Err("Finish the other file first.".to_owned());
        }
        let sender = self.sender.clone();
        let thread = std::thread::Builder::new().name("settings-file".to_owned());
        let started = thread.spawn(move || {
            // Nobody listens any more when the page is closed.
            let _ = sender.send(work());
            wake();
        });
        started.map_err(|error| error.to_string())?;
        self.busy = true;
        Ok(())
    }

    pub fn take(&mut self) -> Option<T> {
        let answer = self.answers.try_recv().ok()?;
        self.busy = false;
        Some(answer)
    }
}
