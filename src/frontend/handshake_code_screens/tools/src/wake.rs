//! Wakes the window from a thread, also one that was made before the window gave its waker.

use std::sync::{Arc, OnceLock};

use handshake_shell_part::PartWaker;

#[derive(Clone, Default)]
pub struct Wake(Arc<OnceLock<PartWaker>>);

impl Wake {
    pub fn set(&self, waker: PartWaker) {
        let _ = self.0.set(waker);
    }

    pub fn wake(&self) {
        if let Some(waker) = self.0.get() {
            waker.wake();
        }
    }
}
