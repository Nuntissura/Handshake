//! A call that runs beside the window.

use std::future::Future;
use std::sync::{mpsc, Arc};

use tokio::runtime::Handle;
use tokio::task::AbortHandle;

/// The result of [`crate::Backend::run`], to look at after a wake. Dropping it stops the work.
pub struct Running<T> {
    answer: mpsc::Receiver<T>,
    task: AbortHandle,
}

impl<T: Send + 'static> Running<T> {
    pub(crate) fn start(
        handle: &Handle,
        wake: Arc<dyn Fn() + Send + Sync>,
        work: impl Future<Output = T> + Send + 'static,
    ) -> Self {
        let (sender, answer) = mpsc::channel();
        let task = handle.spawn(async move {
            let _ = sender.send(work.await);
            wake();
        });
        Self { answer, task: task.abort_handle() }
    }

    /// The result, once it is there. It is given once.
    pub fn take(&mut self) -> Option<T> {
        self.answer.try_recv().ok()
    }
}

impl<T> Drop for Running<T> {
    fn drop(&mut self) {
        self.task.abort();
    }
}
