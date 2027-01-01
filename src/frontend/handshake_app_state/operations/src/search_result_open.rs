//! Opening a Notes Search result. The result row is replaced by the opened tab, so the shell holds the observer.

use std::time::Instant;

use crate::observed::{observed_operation, Channel, Observed, OBSERVATION_WINDOW};

/// The opening the shell last performed for a result row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Routed {
    pub block_id: String,
    pub content_type: String,
    pub pane_id: String,
    pub pane_type_label: String,
}

#[derive(Debug, Clone, Default)]
pub struct SearchResultOpen {
    observed: Observed,
    expected: Option<(String, String)>,
}

observed_operation!(SearchResultOpen, Channel {
    effect: "loom-search-v2.open-result",
    context: "loom-search-v2.open-result:shell",
    observer: "loom-search-v2.open-completion",
    label: "MT-028 Notes Search result navigation completion",
});

impl SearchResultOpen {
    pub fn begin(&mut self, now: Instant, target: String, semantic: String) {
        let parsed: serde_json::Value = serde_json::from_str(&semantic).unwrap_or_default();
        let text = |key: &str| parsed[key].as_str().map(str::to_owned);
        if self.observed.begin(now, target, semantic) {
            self.expected = text("block_id").zip(text("content_type"));
        }
    }

    /// `mounted`: the routed tab shows that block now.
    pub fn update(&mut self, now: Instant, routed: Option<&Routed>, mounted: bool) {
        if !self.is_pending() {
            return;
        }
        let Some((block_id, content_type)) = &self.expected else {
            self.observed.failed("result declaration carried no canonical block identity".to_owned(), None);
            return;
        };
        let done = routed
            .filter(|routed| mounted && routed.block_id == *block_id && routed.content_type == *content_type);
        if let Some(routed) = done {
            let detail = serde_json::json!({
                "routed_block_id": routed.block_id,
                "routed_content_type": routed.content_type,
                "routed_pane_id": routed.pane_id,
                "routed_pane_type": routed.pane_type_label,
                "mounted_tab_bound_to_block": true,
            });
            self.observed.applied(detail.to_string());
        } else if self.observed.window_elapsed(now) {
            let error = format!(
                "Loom Search result navigation for {block_id} did not reach a routed {content_type} pane within the bounded {}s window",
                OBSERVATION_WINDOW.as_secs()
            );
            let detail = serde_json::json!({
                "expected_block_id": block_id,
                "expected_content_type": content_type,
                "observed_routed": routed.map(|routed| serde_json::json!({
                    "block_id": routed.block_id,
                    "content_type": routed.content_type,
                    "pane_id": routed.pane_id,
                    "pane_type": routed.pane_type_label,
                })),
                "mounted_tab_bound_to_block": mounted,
            });
            self.observed.failed(error, Some(detail.to_string()));
        }
    }
}
