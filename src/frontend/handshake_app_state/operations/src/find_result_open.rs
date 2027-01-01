//! Opening a Find in Files result. The result row is replaced by the opened tab, so the shell holds the observer.

use std::time::Instant;

use crate::observed::{observed_operation, Channel, Observed};

/// The tab that the dispatched result must produce.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Routed {
    pub pane_id: String,
    pub pane_type_label: String,
    /// `None` for a code symbol, which opens without a tab of its own.
    pub content_id: Option<String>,
}

#[derive(Debug, Clone, Default)]
pub struct FindResultOpen {
    observed: Observed,
    expected: Option<Routed>,
}

observed_operation!(FindResultOpen, Channel {
    effect: "find-in-files.result-open",
    context: "find-in-files.result-open:shell",
    observer: "find-in-files.result-open-completion",
    label: "MT-029 Find-in-Files result navigation completion",
});

impl FindResultOpen {
    pub fn expected(&self) -> Option<&Routed> {
        self.expected.as_ref()
    }

    pub fn begin(&mut self, now: Instant, target: String, semantic: String) {
        if self.observed.begin(now, target, semantic) {
            self.expected = None;
        }
    }

    pub fn record_dispatch(&mut self, routed: Routed) {
        if self.is_pending() && self.expected.is_none() {
            self.expected = Some(routed);
        }
    }

    pub fn update(&mut self, mounted: bool) {
        let Some(expected) = self.expected.as_ref().filter(|_| mounted) else {
            return;
        };
        let detail = serde_json::json!({
            "routed_pane_id": expected.pane_id,
            "routed_pane_type": expected.pane_type_label,
            "routed_content_id": expected.content_id,
            "mounted": true,
        });
        self.observed.applied(detail.to_string());
    }
}
