//! The answer that a model is writing now, under the id that the app gave its launch.

use std::time::{Duration, Instant};

use uuid::Uuid;

use crate::operator_chat_pane::OperatorChatBackend;

/// The backend knows a launch only a moment after it was sent, so a stop is sent again until the launch has ended.
const STOP_AGAIN_AFTER: Duration = Duration::from_secs(2);

pub(crate) struct LiveAnswer {
    pub(crate) launch_id: Uuid,
    stop_sent: Option<Instant>,
}

impl LiveAnswer {
    pub(crate) fn new() -> Self {
        Self { launch_id: Uuid::new_v4(), stop_sent: None }
    }

    pub(crate) fn stop(&mut self, backend: &dyn OperatorChatBackend) {
        self.stop_sent = Some(Instant::now());
        backend.stop_launch(self.launch_id);
    }

    pub(crate) fn is_stopping(&self) -> bool {
        self.stop_sent.is_some()
    }

    /// Called again and again while the launch has not answered.
    pub(crate) fn follow(&mut self, backend: &dyn OperatorChatBackend) {
        if self.stop_sent.is_some_and(|sent| sent.elapsed() >= STOP_AGAIN_AFTER) {
            self.stop(backend);
        }
    }
}
