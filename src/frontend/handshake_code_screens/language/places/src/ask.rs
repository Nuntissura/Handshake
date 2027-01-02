use std::future::Future;

use handshake_code_language::Languages;
use tokio::sync::oneshot;
use tokio::task::AbortHandle;

/// One question to a server whose answer a later frame takes. A new one, and dropping it, ends the one before.
pub struct Ask<T>(Option<(oneshot::Receiver<T>, AbortHandle)>);

impl<T> Default for Ask<T> {
    fn default() -> Self {
        Self(None)
    }
}

impl<T: Send + 'static> Ask<T> {
    pub fn begin(&mut self, languages: &Languages, work: impl Future<Output = T> + Send + 'static) {
        self.stop();
        let (sender, receiver) = oneshot::channel();
        let wake = languages.wake();
        let task = languages.runtime().spawn(async move {
            // Nobody waits for it when something else was asked meanwhile.
            let _ = sender.send(work.await);
            wake();
        });
        self.0 = Some((receiver, task.abort_handle()));
    }

    /// The answer, once.
    pub fn take(&mut self) -> Option<T> {
        let answer = self.0.as_mut()?.0.try_recv();
        if !matches!(answer, Err(oneshot::error::TryRecvError::Empty)) {
            self.0 = None;
        }
        answer.ok()
    }
}

impl<T> Ask<T> {
    pub fn is_running(&self) -> bool {
        self.0.is_some()
    }

    pub fn stop(&mut self) {
        if let Some((_, task)) = self.0.take() {
            task.abort();
        }
    }
}

impl<T> Drop for Ask<T> {
    fn drop(&mut self) {
        self.stop();
    }
}
