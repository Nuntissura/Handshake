//! Driver calls that can take long run on a thread of their own, so that the windows go on answering the person: the
//! replacement of a lost device, and the first swapchain on the new one. That one alone took 3.4 to 3.7 seconds on a
//! busy computer, the later ones some milliseconds (`STEP` lines of the checks, 2027-01-02). The loop is woken with the
//! answer.

use std::panic::resume_unwind;
use std::sync::mpsc::{channel, Receiver, TryRecvError};
use std::thread::{Builder, JoinHandle};

use handshake_shell_window::LaneWaker;

/// Wakes the loop when the thread is through, also when it panicked.
struct WakeAtEnd(LaneWaker);

impl Drop for WakeAtEnd {
    fn drop(&mut self) {
        let _ = self.0.wake(0);
    }
}

/// One call under way. A shutdown waits for its answer; dropping it does not, because the driver may need the window's
/// thread to end the call (only a loop that broke off drops it early).
pub(super) struct Away<T> {
    answer: Receiver<T>,
    thread: Option<JoinHandle<()>>,
}

impl<T: Send + 'static> Away<T> {
    pub(super) fn start(waker: LaneWaker, call: impl FnOnce() -> T + Send + 'static) -> std::io::Result<Self> {
        let (give, answer) = channel();
        let thread = Builder::new().name("hsk-gpu-slow-call".to_owned()).spawn(move || {
            // Dropped last, after `give`: the loop finds the answer, or that there will be none.
            let _wake = WakeAtEnd(waker);
            let give = give;
            let _ = give.send(call());
        })?;
        Ok(Self { answer, thread: Some(thread) })
    }

    /// The answer, once. `None` while the thread is at work. Its panic goes on here, as if it had been this thread's.
    pub(super) fn answer(&mut self) -> Option<T> {
        let answer = match self.answer.try_recv() {
            Err(TryRecvError::Empty) => return None,
            Ok(answer) => Some(answer),
            Err(TryRecvError::Disconnected) => None,
        };
        if let Some(Err(panic)) = self.thread.take().map(JoinHandle::join) {
            resume_unwind(panic);
        }
        answer
    }
}
