//! Opening a work packet or microtask from its chip in a note. The chip is replaced by the opened tab.

use std::time::Instant;

use crate::observed::{observed_operation, Channel, Observed, TargetMode, OBSERVATION_WINDOW};

/// The record a chip opens, and where.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Routed {
    /// `work_packet` or `microtask`.
    pub target_kind: &'static str,
    pub target_id: String,
    pub content_id: String,
    pub pane_type_label: String,
}

impl Routed {
    pub fn semantic(&self, target: &str) -> String {
        serde_json::json!({
            "action": "open-locus-ref",
            "target_author_id": target,
            "target_kind": self.target_kind,
            "target_id": self.target_id,
            "content_id": self.content_id,
        })
        .to_string()
    }
}

#[derive(Debug, Clone, Default)]
pub struct LocusOpen {
    observed: Observed,
    expected: Option<Routed>,
}

observed_operation!(LocusOpen, Channel {
    effect: "mt068.locus-ref-open",
    context: "mt068.locus-ref-open:shell",
    observer: "mt068.locus-ref-open-completion",
    label: "MT-068 Locus reference navigation completion",
});

impl LocusOpen {
    pub fn declaration(&self, semantic: &str) -> Option<String> {
        self.observed.declare(&Self::CHANNEL, TargetMode::Transient, semantic)
    }

    pub fn begin(&mut self, now: Instant, target: String, semantic: String, expected: Routed) {
        if self.observed.begin(now, target, semantic) {
            self.expected = Some(expected);
        }
    }

    /// True when `routed` was used as proof. The caller then drops it: a second click on the same chip needs an
    /// opening of its own.
    pub fn update(&mut self, now: Instant, routed: Option<&Routed>, mounted: bool) -> bool {
        let Some(expected) = self.expected.as_ref().filter(|_| self.observed.is_pending()) else {
            return false;
        };
        if mounted && routed == Some(expected) {
            let detail = serde_json::json!({
                "routed_target_kind": expected.target_kind,
                "routed_target_id": expected.target_id,
                "routed_content_id": expected.content_id,
                "routed_pane_type": expected.pane_type_label,
                "mounted_tab_bound_to_record": true,
            });
            return self.observed.applied(detail.to_string());
        }
        if self.observed.window_elapsed(now) {
            let error = format!(
                "Locus navigation for {} did not reach a mounted {} tab within the bounded {}s window",
                expected.content_id,
                expected.pane_type_label,
                OBSERVATION_WINDOW.as_secs()
            );
            let detail = serde_json::json!({
                "expected_content_id": expected.content_id,
                "expected_pane_type": expected.pane_type_label,
                "observed_routed_content_id": routed.map(|routed| routed.content_id.clone()),
                "mounted_tab_bound_to_record": mounted,
            });
            self.observed.failed(error, Some(detail.to_string()));
        }
        false
    }
}
