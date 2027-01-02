//! Ending the background work before the program goes: everything shares one deadline, so a connection that hangs does
//! not keep the window open.

use std::time::{Duration, Instant};

use tokio::runtime::Runtime;
use tokio::task::JoinHandle;

#[derive(Debug, Clone, Copy)]
pub struct Ending {
    pub deadline: Instant,
}

impl Ending {
    pub fn within(limit: Duration) -> Self {
        Self { deadline: Instant::now() + limit }
    }

    pub fn left(&self) -> Duration {
        self.deadline.saturating_duration_since(Instant::now())
    }

    /// Nobody waits for the answer of this task any more.
    pub fn stop<T>(&self, runtime: &Runtime, task: JoinHandle<T>) {
        task.abort();
        self.finish(runtime, task);
    }

    /// This task stores something, so it gets the time that is left. Stopping it could lose what it has not sent yet.
    pub fn finish<T>(&self, runtime: &Runtime, task: JoinHandle<T>) {
        let left = self.left();
        let _ = runtime.block_on(async move { tokio::time::timeout(left, task).await });
    }

    /// Dropping a runtime waits for its blocking tasks without a limit; this does not.
    pub fn end(&self, runtime: Runtime) {
        runtime.shutdown_timeout(self.left());
    }
}

/// Waits until every one of these tasks has ended.
pub async fn all_ended(tasks: Vec<JoinHandle<()>>) {
    for task in tasks {
        let _ = task.await;
    }
}
