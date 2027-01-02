//! Work on a large text that the thread that draws does not wait for.

use std::thread::{self, JoinHandle};

/// What another thread is making, one thing at a time. `K` says what it is made for.
#[derive(Debug)]
pub struct Late<K, T>(Option<(K, JoinHandle<T>)>);

impl<K, T> Default for Late<K, T> {
    fn default() -> Self {
        Self(None)
    }
}

impl<K: PartialEq, T: Send + 'static> Late<K, T> {
    /// What was made for `key`, if it is there; an error when making it failed. Otherwise `job` is started, unless
    /// another one still runs. Ask again soon.
    pub fn take_or_start(
        &mut self,
        key: K,
        job: impl FnOnce() -> T + Send + 'static,
    ) -> Option<thread::Result<T>> {
        if let Some((held, running)) = self.0.take() {
            if !running.is_finished() {
                self.0 = Some((held, running));
                return None;
            }
            let made = running.join();
            if held == key {
                return Some(made);
            }
        }
        self.0 = Some((key, thread::spawn(job)));
        None
    }
}
