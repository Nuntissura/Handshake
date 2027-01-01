//! Opening the Quick Switcher, and a search in it.

use std::time::Instant;

use crate::observed::{observed_operation, Channel, Observed, TargetMode};

pub const DIALOG_AUTHOR_ID: &str = "quick-switcher.dialog";
pub const SEARCH_AUTHOR_ID: &str = "quick-switcher.search";
pub const SEARCH_ACTION_AUTHOR_ID: &str = "quick-switcher.search-submit";

#[derive(Debug, Clone, Default)]
pub struct Open {
    observed: Observed,
    expected_open_count: u64,
}

observed_operation!(Open, Channel {
    effect: "mt046.open-quick-switcher",
    context: "wp-kernel-012-mt-046-v4",
    observer: "mt046.quick-switcher-open-completion",
    label: "MT-046 Quick Switcher open completion",
});

fn open_semantic(target: &str) -> String {
    serde_json::json!({
        "action": "open-quick-switcher",
        "target": target,
        "expected_dialog": DIALOG_AUTHOR_ID,
        "expected_search": SEARCH_AUTHOR_ID,
    })
    .to_string()
}

impl Open {
    pub fn declaration(&self, target: &str) -> Option<String> {
        self.observed.declare(&Self::CHANNEL, TargetMode::Transient, &open_semantic(target))
    }

    pub fn begin(&mut self, now: Instant, target: &str, expected_open_count: u64) {
        if self.observed.begin(now, target.to_owned(), open_semantic(target)) {
            self.expected_open_count = expected_open_count;
        }
    }

    /// `mounted`: the switcher is open and both its dialog and its search field are in the tree.
    pub fn update(&mut self, mounted: bool, open_count: u64) {
        if mounted && open_count == self.expected_open_count {
            let detail = serde_json::json!({
                "quick_switcher_open": true,
                "quick_switcher_open_count": open_count,
                "dialog_author_id": DIALOG_AUTHOR_ID,
                "search_author_id": SEARCH_AUTHOR_ID,
            });
            self.observed.applied(detail.to_string());
        }
    }
}

/// The search that was sent for the pending action.
#[derive(Debug, Clone)]
struct Dispatch {
    query: String,
    expected_result_author_id: String,
    sequence: u64,
}

/// The one row in the tree with the expected author id.
#[derive(Debug, Clone)]
pub struct ResultRow {
    pub node_id: u64,
    pub role: String,
    pub label: Option<String>,
}

/// The switcher after a frame.
#[derive(Debug, Clone, Copy)]
pub struct SearchState<'a> {
    pub overlay_open: bool,
    pub shown_query: &'a str,
    pub completed_sequence: Option<u64>,
    pub delivery_error: Option<&'a str>,
}

#[derive(Debug, Clone, Default)]
pub struct Search {
    observed: Observed,
    dispatch: Option<Dispatch>,
}

observed_operation!(Search, Channel {
    effect: "mt046.search-quick-switcher",
    context: "wp-kernel-012-mt-046-v4",
    observer: "mt046.quick-switcher-search-completion",
    label: "MT-046 Quick Switcher search completion",
});

pub fn search_semantic() -> String {
    serde_json::json!({
        "action": "search-quick-switcher",
        "target": SEARCH_ACTION_AUTHOR_ID,
        "payload_schema": ["query", "expected_result_author_id"],
    })
    .to_string()
}

impl Search {
    pub fn declaration(&self) -> Option<String> {
        let own = search_semantic();
        self.observed.declare(&Self::CHANNEL, TargetMode::Persistent, self.semantic().unwrap_or(&own))
    }

    /// `request` is the query and the row it must show, or why the payload was refused; a refused payload is never
    /// repeated in the receipt. `submitted` is the search the switcher really sent, with its sequence.
    pub fn begin(
        &mut self,
        now: Instant,
        payload_bytes: Option<usize>,
        request: Result<(String, String), &str>,
        submitted: Option<(String, u64)>,
    ) {
        if !self.observed.begin(now, SEARCH_ACTION_AUTHOR_ID.to_owned(), search_semantic()) {
            return;
        }
        self.dispatch = None;
        let (query, expected_result_author_id) = match request {
            Ok(request) => request,
            Err(why) => {
                let detail = serde_json::json!({
                    "payload_present": payload_bytes.is_some(),
                    "payload_bytes": payload_bytes.unwrap_or_default(),
                    "payload_omitted": true,
                });
                self.observed.failed(why.to_owned(), Some(detail.to_string()));
                return;
            }
        };
        match &submitted {
            Some((sent, sequence)) if *sent == query => {
                self.dispatch = Some(Dispatch { query, expected_result_author_id, sequence: *sequence });
            }
            _ => {
                let detail = serde_json::json!({ "query": query, "explicit_submission": submitted });
                self.observed.failed(
                    "valid quick-switcher search payload did not create a fresh explicit dispatch".to_owned(),
                    Some(detail.to_string()),
                );
            }
        }
    }

    /// `find` looks a row up by author id and counts its matches. An answer to an older search changes nothing and
    /// looks up nothing.
    pub fn update(&mut self, state: SearchState<'_>, find: impl FnOnce(&str) -> (usize, Option<ResultRow>)) {
        let Some(dispatch) = self.dispatch.take_if(|sent| state.completed_sequence == Some(sent.sequence)) else {
            return;
        };
        let (matches, row) = find(&dispatch.expected_result_author_id);
        let query_shown = state.shown_query == dispatch.query;
        let error = match (state.delivery_error, row) {
            (None, Some(row)) if state.overlay_open && query_shown && matches == 1 => {
                let detail = serde_json::json!({
                    "query": dispatch.query,
                    "search_sequence": dispatch.sequence,
                    "completed_sequence": state.completed_sequence,
                    "expected_result_author_id": dispatch.expected_result_author_id,
                    "mounted_visible_unique": true,
                    "mounted_result_node_id": row.node_id,
                    "mounted_result_role": row.role,
                    "mounted_result_label": row.label,
                });
                self.observed.applied(detail.to_string());
                return;
            }
            (Some(error), _) => format!("quick-switcher search delivery failed: {error}"),
            _ if !state.overlay_open => "quick-switcher closed before search delivery mounted".to_owned(),
            _ if !query_shown => "quick-switcher query changed before search delivery mounted".to_owned(),
            _ if matches == 0 => {
                "expected quick-switcher result was absent from the captured AccessKit snapshot".to_owned()
            }
            _ => "expected quick-switcher result was not unique in the captured AccessKit snapshot".to_owned(),
        };
        let detail = serde_json::json!({
            "query": dispatch.query,
            "search_sequence": dispatch.sequence,
            "completed_sequence": state.completed_sequence,
            "expected_result_author_id": dispatch.expected_result_author_id,
            "captured_snapshot_match_count": matches,
            "overlay_open": state.overlay_open,
            "snapshot_query": state.shown_query,
            "delivery_error": state.delivery_error,
        });
        self.observed.failed(error, Some(detail.to_string()));
    }
}
