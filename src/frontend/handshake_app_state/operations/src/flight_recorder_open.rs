//! Opening the Flight Recorder from a menu row.

use std::time::Instant;

use crate::observed::{observed_operation, Channel, Observed, TargetMode};

pub const PANE_AUTHOR_ID: &str = "flight-recorder-pane";

#[derive(Debug, Clone, Default)]
pub struct FlightRecorderOpen {
    observed: Observed,
    expected_pane_id: Option<String>,
}

observed_operation!(FlightRecorderOpen, Channel {
    effect: "mt036.open-flight-recorder",
    context: "wp-kernel-012-mt-036-v4",
    observer: "mt036.flight-recorder-open-completion",
    label: "MT-036 Flight Recorder open completion",
});

fn semantic(target: &str) -> String {
    serde_json::json!({
        "action": "open-flight-recorder",
        "target": target,
        "expected_pane": PANE_AUTHOR_ID,
    })
    .to_string()
}

impl FlightRecorderOpen {
    pub fn expected_pane_id(&self) -> Option<&str> {
        self.expected_pane_id.as_deref()
    }

    pub fn declaration(&self, target: &str) -> Option<String> {
        self.observed.declare(&Self::CHANNEL, TargetMode::Transient, &semantic(target))
    }

    pub fn begin(&mut self, now: Instant, target: &str, expected_pane_id: String) {
        if self.observed.begin(now, target.to_owned(), semantic(target)) {
            self.expected_pane_id = Some(expected_pane_id);
        }
    }

    pub fn update(&mut self, expected_pane_mounted: bool) {
        if expected_pane_mounted {
            let detail = serde_json::json!({
                "pane_mounted": true,
                "pane_author_id": PANE_AUTHOR_ID,
                "target_pane_id": self.expected_pane_id,
            });
            self.observed.applied(detail.to_string());
        }
    }
}
