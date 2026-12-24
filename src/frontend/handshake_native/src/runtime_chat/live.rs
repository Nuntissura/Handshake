//! The answer that a model is writing now, under the id that the app gave its launch.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use uuid::Uuid;

use crate::operator_chat_pane::OperatorChatBackend;

/// The backend knows a launch only a moment after it was sent, so a stop is sent again until the launch has ended.
const STOP_AGAIN_AFTER: Duration = Duration::from_secs(2);
const READ_AGAIN_AFTER: Duration = Duration::from_millis(250);

/// What is written of an answer so far. After the last part `end` says how it ended.
#[derive(Debug, Clone, Default, serde::Deserialize)]
pub struct WrittenAnswer {
    pub text: String,
    pub end: Option<String>,
}

/// `Err` when it could not be read now.
pub type WrittenCell = Arc<Mutex<Option<Result<WrittenAnswer, ()>>>>;

pub(crate) struct LiveAnswer {
    pub(crate) launch_id: Uuid,
    stop_sent: Option<Instant>,
    written: WrittenAnswer,
    reading: Option<WrittenCell>,
    read_at: Instant,
}

impl LiveAnswer {
    pub(crate) fn new() -> Self {
        Self {
            launch_id: Uuid::new_v4(),
            stop_sent: None,
            written: WrittenAnswer::default(),
            reading: None,
            read_at: Instant::now() + READ_AGAIN_AFTER,
        }
    }

    pub(crate) fn stop(&mut self, backend: &dyn OperatorChatBackend) {
        self.stop_sent = Some(Instant::now());
        backend.stop_launch(self.launch_id);
    }

    pub(crate) fn is_stopping(&self) -> bool {
        self.stop_sent.is_some()
    }

    /// The text that the model has written so far.
    pub(crate) fn text(&self) -> &str {
        &self.written.text
    }

    /// Called again and again while the launch has not answered. Reads what is written, up to its end.
    pub(crate) fn follow(&mut self, backend: &dyn OperatorChatBackend) {
        if self.stop_sent.is_some_and(|sent| sent.elapsed() >= STOP_AGAIN_AFTER) {
            self.stop(backend);
        }
        let read = self.reading.as_ref().and_then(|cell| cell.lock().ok()?.take());
        if let Some(read) = read {
            self.reading = None;
            self.read_at = Instant::now() + READ_AGAIN_AFTER;
            if let Ok(written) = read {
                self.written = written;
            }
        }
        if self.reading.is_none() && self.written.end.is_none() && Instant::now() >= self.read_at {
            let cell = WrittenCell::default();
            self.reading = Some(Arc::clone(&cell));
            backend.read_written_answer(self.launch_id, cell);
        }
    }
}
