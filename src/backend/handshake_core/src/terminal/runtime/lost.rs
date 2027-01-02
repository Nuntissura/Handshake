//! Terminals of models that an earlier backend left without an end.

use chrono::{DateTime, Utc};
use serde_json::{json, Value};

use super::TerminalRuntime;
use crate::flight_recorder::{FlightRecorderActor, FlightRecorderEvent, FlightRecorderEventType, RecorderError};

impl TerminalRuntime {
    /// Records the end of every terminal of a model that was opened before `start` and has none. Nothing of it can
    /// still run: it ended with its backend. The time is that of the last thing recorded about it.
    pub(crate) async fn end_lost_terminals(&self, start: DateTime<Utc>) -> Result<usize, RecorderError> {
        let recorder = &self.inner.flight_recorder;
        let Some(store) = recorder.recorder_store() else {
            return Ok(0);
        };
        let lost = store.model_terminals_without_end(start).await?;
        for terminal in &lost {
            let opened = &terminal.opened;
            let mut payload = opened.payload.clone();
            let Value::Object(fields) = &mut payload else {
                continue;
            };
            let held = terminal.last_hands.as_ref().map(|hands| hands["holder"].clone());
            fields.insert("fr_event".to_owned(), json!("FR-EVT-TERMINAL-SESSION-CLOSE"));
            fields.insert("command".to_owned(), json!("<session-close>"));
            // How the program in it ended is not known.
            fields.insert("exit_code".to_owned(), Value::Null);
            fields.insert(
                "ended".to_owned(),
                json!({
                    "reason": "ended_with_its_backend",
                    "last_seen": terminal.last_seen,
                    "holder": held.unwrap_or_else(|| json!("model")),
                }),
            );
            let mut event = FlightRecorderEvent::new(
                FlightRecorderEventType::TerminalCommand,
                FlightRecorderActor::System,
                opened.trace_id,
                payload,
            )
            .with_actor_id("terminal_runtime")
            .with_wsids(opened.wsids.clone());
            if let Some(session) = &opened.session_span_id {
                event = event.with_session_span(session.clone());
            }
            if let Some(job) = &opened.job_id {
                event = event.with_job_id(job.clone());
            }
            recorder.record_event(event).await?;
        }
        Ok(lost.len())
    }
}
