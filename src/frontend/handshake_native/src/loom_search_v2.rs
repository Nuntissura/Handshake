//! WP-KERNEL-012 MT-028 — native LoomSearchV2 surface (E4 Search).
//!
//! The native Rust/egui counterpart to the React `LoomSearchV2Panel`
//! (`app/src/components/LoomSearchV2Panel.tsx`). It is a UI-only port: the hybrid-search backend
//! (`POST /workspaces/:ws/loom/search-v2`, KERNEL-009 MT-264) and the save-as-view route
//! (`POST /workspaces/:ws/loom/views/definitions`, the MT-027 VERIFIED createBlockView) are reused
//! THROUGH [`crate::backend_client::LoomSearchV2Client`]; this module never re-implements transport.
//!
//! ## What it renders (React parity)
//!
//! - QUERY BAR: a single-line `TextEdit` bound to [`LoomSearchV2PanelState::query`]; Enter or the
//!   `Search` button fires the search (off the UI thread).
//! - STATUS LINE: `Searching…` while a request is in flight, then `{N} results (semantic on)` /
//!   `{N} results (keyword/fuzzy only)` per `semantic_available`, or the error string.
//! - CONTENT-TYPE FACETS: one toggle per `content_type_facets` entry, sorted by count desc; clicking
//!   a facet re-runs the search filtered to that type; clicking the active facet clears it.
//! - RESULTS LIST: a `ScrollArea` of clickable rows; each shows the block title (or block_id
//!   fallback), a content_type badge, the score to 3 decimals, and the `<mark>`-highlighted excerpt
//!   rendered as COLORED runs (a `LayoutJob`, never raw HTML tags). Clicking a row invokes the
//!   `on_open_block` callback with the block id (open-in-place, a REFERENCE — never a copy).
//! - SAVE AS VIEW: a button enabled only when there are results; it POSTs the createBlockView body and
//!   shows the returned view block id (or the error) in the view-status label.
//!
//! ## Async / HBR-QUIET
//!
//! egui is single-threaded. The search + save-view HTTP calls run on the app's tokio runtime (via the
//! client's `spawn`) and deliver into `Arc<Mutex<Option<..>>>` cells the panel drains each frame
//! ([`LoomSearchV2PanelState::poll`]). The `Searching…` spinner-state animates ONLY while a request is
//! genuinely in flight (a `loading` flag the delivery clears) — idle/headless is neutral, never a
//! perpetual spinner (the MT-015 idle-repaint lesson). A repaint is requested while loading so the
//! delivered result is drained promptly without busy-looping when idle.
//!
//! ## AccessKit (HBR-SWARM / HBR-VIS)
//!
//! Every primary search widget carries a stable `author_id` under the canonical `search.`
//! namespace, attached through [`crate::accessibility::emit_interactive_node`] (the SAME hook the
//! shell chrome + toolbar use), so an out-of-process swarm agent drives the panel by id.

use handshake_app_state_operations::search_result_open::SearchResultOpen;
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use crate::accessibility;
use crate::backend_client::{
    LoomSearchCell, LoomSearchV2Body, LoomSearchV2Client, LoomSearchV2Response, SaveViewCell,
};
use crate::pane_registry::{PaneFactory, PaneId, PaneRenderContext, PaneType};
use crate::theme::HsPalette;

// ── Stable AccessKit author_ids (the MT-028 naming contract) ────────────────────────────────────────

/// The query `TextEdit`.
pub const QUERY_AUTHOR_ID: &str = "search.query";
/// The `Search` button.
pub const SEARCH_AUTHOR_ID: &str = "search.run";
/// The `Save as view` button.
pub const SAVE_VIEW_AUTHOR_ID: &str = "loom-search-v2.save-view";
/// The live save-as-view status (`Role::Status`).
pub const SAVE_STATUS_AUTHOR_ID: &str = "loom-search-v2.save-status";
/// Open the most recently saved view block.
pub const OPEN_SAVED_VIEW_AUTHOR_ID: &str = "loom-search-v2.open-saved-view";
/// The status line label.
pub const STATUS_AUTHOR_ID: &str = "loom-search-v2.status";
/// Prefix for a per-content_type facet toggle (`loom-search-v2.facet.{content_type}`).
pub const FACET_AUTHOR_ID_PREFIX: &str = "loom-search-v2.facet.";
/// Prefix for a per-result row (`search.result.{block_id}`).
pub const RESULT_AUTHOR_ID_PREFIX: &str = "search.result.";
/// Prefix for the plain-text preview attached to a result (`search.preview.{block_id}`).
pub const PREVIEW_AUTHOR_ID_PREFIX: &str = "search.preview.";
/// The durable `Role::Status` observer that terminalises Search / facet / Save-as-view activations
/// against the AUTHORITATIVE backend delivery (`handshake.click-completion/v1`, observer mode). A
/// visible state change alone is never causal proof; this node only advances when the exact response
/// (or the exact typed failure) for the dispatched action has landed in the panel state.
pub const ACTION_COMPLETION_AUTHOR_ID: &str = "loom-search-v2.action-completion";
/// The observer-mode `effect` for [`ACTION_COMPLETION_AUTHOR_ID`].
const ACTION_COMPLETION_EFFECT: &str = "loom-search-v2.action";
/// The app-owned durable observer that terminalises a result-row activation. It lives OUTSIDE this
/// pane (the routed target tab replaces the search surface, so a pane-local observer would disappear
/// with the row); the shell projects it and advances it only after the exact block is really routed.
pub const OPEN_COMPLETION_AUTHOR_ID: &str = SearchResultOpen::CHANNEL.observer;
/// The observer-mode `effect` for [`OPEN_COMPLETION_AUTHOR_ID`].
pub const OPEN_COMPLETION_EFFECT: &str = SearchResultOpen::CHANNEL.effect;
/// The observer-mode `context` for [`OPEN_COMPLETION_AUTHOR_ID`].
pub const OPEN_COMPLETION_CONTEXT: &str = SearchResultOpen::CHANNEL.context;

/// Which authoritative delivery terminalises the current [`ACTION_COMPLETION_AUTHOR_ID`] transition.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LoomSearchActionKind {
    /// The `Search` button: terminalises on the search response for the dispatched query.
    Search,
    /// A content-type facet toggle: terminalises on the refiltered search response.
    Facet,
    /// `Save as view`: terminalises on the persisted view-definition receipt.
    SaveView,
}

/// The exact semantic payload a result row declares. The shell parses this to know which canonical
/// block/pane the routed navigation must reach before the observer may publish `Applied`.
pub fn open_result_semantic(block_id: &str, content_type: &str) -> String {
    serde_json::json!({
        "action": "open-search-result",
        "block_id": block_id,
        "content_type": content_type,
    })
    .to_string()
}

/// The app-owned open-completion binding the shell pushes into the pane each frame. `generation` is
/// the shell observer's current non-Pending generation; `ready` is false while a routed navigation is
/// still in flight, which withholds the declaration instead of publishing a stale one.
#[derive(Debug, Clone, Copy, Default)]
pub struct LoomSearchOpenCompletionBinding {
    pub generation: u64,
    pub ready: bool,
}

/// The facet toggle author_id for a `content_type` (e.g. `loom-search-v2.facet.note`).
pub fn facet_author_id(content_type: &str) -> String {
    format!("{FACET_AUTHOR_ID_PREFIX}{content_type}")
}

/// The result-row author_id for a `block_id` (e.g. `search.result.blk-1`).
pub fn result_author_id(block_id: &str) -> String {
    format!("{RESULT_AUTHOR_ID_PREFIX}{block_id}")
}

/// The plain-preview author_id for a result block.
pub fn preview_author_id(block_id: &str) -> String {
    format!("{PREVIEW_AUTHOR_ID_PREFIX}{block_id}")
}

/// Scope one canonical search author id to a secondary pane instance. The complete pane-id UTF-8
/// bytes are hex encoded, making the suffix injective and stable without relying on a short hash.
pub fn pane_scoped_author_id(author_id: &str, pane_id: Option<&str>) -> String {
    let Some(pane_id) = pane_id else {
        return author_id.to_owned();
    };
    use std::fmt::Write as _;
    let mut encoded = String::with_capacity(pane_id.len() * 2);
    for byte in pane_id.as_bytes() {
        let _ = write!(encoded, "{byte:02x}");
    }
    format!("{author_id}--pane-{encoded}")
}

/// Scoped result-row author id for a secondary Loom Search pane.
pub fn pane_scoped_result_author_id(block_id: &str, pane_id: Option<&str>) -> String {
    pane_scoped_author_id(&result_author_id(block_id), pane_id)
}

/// Scoped plain-preview author id for a secondary Loom Search pane.
pub fn pane_scoped_preview_author_id(block_id: &str, pane_id: Option<&str>) -> String {
    pane_scoped_author_id(&preview_author_id(block_id), pane_id)
}

// ── Highlight parsing (RISK-1 / MC-1) ───────────────────────────────────────────────────────────────

/// One run of the ts_headline highlight: a text slice and whether it sat inside a `<mark>…</mark>`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HighlightSegment {
    pub text: String,
    pub marked: bool,
}

/// Parse a ts_headline highlight string into alternating normal / marked segments by splitting on the
/// LITERAL `<mark>` and `</mark>` tokens (NOT an HTML parser — the backend only ever emits these two
/// markers). Empty slices are dropped, so `<mark>foo</mark> bar <mark>baz</mark>` yields exactly three
/// segments — `foo` (marked), ` bar ` (normal), `baz` (marked) — the MC-1 contract case. A string with
/// no markers yields a single normal segment; an empty string yields no segments.
///
/// Rendering this as a [`egui::text::LayoutJob`] (marked runs get a background fill) is what makes the
/// highlight show as COLORED text rather than literal `<mark>` tags (RISK-1: the React reference splits
/// on the same tokens; we never `dangerouslySetInnerHTML`).
pub fn parse_highlight_segments(highlight: &str) -> Vec<HighlightSegment> {
    let mut segments = Vec::new();
    let mut rest = highlight;
    let mut marked = false;
    // Walk the string, switching the `marked` flag at each literal marker and pushing the text
    // between markers. Using `find` on the two fixed tokens keeps this a pure string scan.
    while !rest.is_empty() {
        let open = rest.find("<mark>");
        let close = rest.find("</mark>");
        // The next marker is whichever of open/close appears first.
        let next = match (open, close) {
            (Some(o), Some(c)) => Some((o.min(c), if o < c { 6 } else { 7 }, o < c)),
            (Some(o), None) => Some((o, 6, true)),
            (None, Some(c)) => Some((c, 7, false)),
            (None, None) => None,
        };
        match next {
            Some((pos, token_len, is_open)) => {
                if pos > 0 {
                    segments.push(HighlightSegment {
                        text: rest[..pos].to_owned(),
                        marked,
                    });
                }
                // An `<mark>` turns marking on; a `</mark>` turns it off. A malformed/duplicated marker
                // just re-sets the same state (never panics — CONTROL-3 graceful degradation).
                marked = is_open;
                rest = &rest[pos + token_len..];
            }
            None => {
                segments.push(HighlightSegment {
                    text: rest.to_owned(),
                    marked,
                });
                break;
            }
        }
    }
    segments
}

/// Build a [`egui::text::LayoutJob`] from a highlight string: marked runs get the palette's
/// `search_highlight_bg` background (the theme token — NO `Color32` literal here, CONTROL-4), normal
/// runs the default text color. Used both by the row renderer and (re-exported for) the test surface.
pub fn highlight_layout_job(
    highlight: &str,
    palette: &HsPalette,
    text_color: egui::Color32,
) -> egui::text::LayoutJob {
    let mut job = egui::text::LayoutJob::default();
    for seg in parse_highlight_segments(highlight) {
        let format = if seg.marked {
            egui::TextFormat {
                color: text_color,
                background: palette.search_highlight_bg,
                ..Default::default()
            }
        } else {
            egui::TextFormat {
                color: text_color,
                ..Default::default()
            }
        };
        job.append(&seg.text, 0.0, format);
    }
    job
}

// ── Facet ordering ──────────────────────────────────────────────────────────────────────────────────

/// The facet entries sorted by count DESCENDING, then by content_type ASCENDING for stable ties
/// (the React reference sorts `[content_type, count]` by `b[1] - a[1]`; the secondary key makes the
/// order deterministic across equal counts so the AccessKit tree + screenshot are reproducible).
pub fn sorted_facets(response: &LoomSearchV2Response) -> Vec<(String, i64)> {
    let mut entries: Vec<(String, i64)> = response
        .content_type_facets
        .iter()
        .map(|(k, v)| (k.clone(), *v))
        .collect();
    entries.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    entries
}

// ── Panel state machine ─────────────────────────────────────────────────────────────────────────────

/// All LoomSearchV2 panel state (the React component's `useState` hooks, as one struct). The delivery
/// cells are the off-thread async bridge: the search/save spawn writes into them and the panel drains
/// them each frame in [`poll`](Self::poll).
pub struct LoomSearchV2PanelState {
    /// The current query text (bound to the query `TextEdit`).
    pub query: String,
    /// The active content_type facet filter, or `None`. Reset to `None` whenever the query text
    /// changes (MC-4: a stale facet must never silently narrow a fresh query).
    pub active_content_type: Option<String>,
    /// The latest search response, or `None` before the first search / after an error.
    pub response: Option<LoomSearchV2Response>,
    /// `true` while a search request is genuinely in flight (drives the `Searching…` status ONLY while
    /// pending — never a perpetual spinner).
    pub loading: bool,
    /// The last search error string, or `None`.
    pub error: Option<String>,
    /// The save-as-view status string (the new view block id on success, or the error), or `None`.
    pub view_status: Option<String>,
    /// `true` while the current save intent is awaiting its authority response. This disables the
    /// save action so pointer, keyboard, and AccessKit activation cannot duplicate one intent.
    pub save_in_flight: bool,
    /// The most recently confirmed saved-view block id in this workspace. Kept independently from the
    /// transient status text so a later query edit does not make the canonical saved block unreachable.
    pub saved_view_block_id: Option<String>,
    /// The query text the LAST in-flight search was fired with — used to detect a query edit so every
    /// query-derived response, pending delivery, error, save receipt, and facet can be invalidated.
    last_searched_query: Option<String>,
    /// Workspace identity currently owning every visible result and in-flight delivery. A workspace
    /// switch replaces both delivery cells, so a late completion from the prior workspace can only
    /// write into an orphaned cell that this panel will never drain.
    bound_workspace_id: Option<String>,
    /// Off-thread search delivery cell.
    search_cell: LoomSearchCell,
    /// Off-thread save-view delivery cell.
    save_cell: SaveViewCell,
    /// Stable id for the current save intent. It survives an ambiguous
    /// response/error and is retired only on success or a query/workspace
    /// identity change.
    save_attempt_id: Option<String>,
    /// CAUSAL SetValue acknowledgement for the mounted query field. `generation` advances ONLY where
    /// the production `TextEdit` actually consumed a target-specific AccessKit `SetValue` request, and
    /// `applied` records the exact value it consumed. Merely observing the requested text in the tree
    /// is not proof (a concurrent or replacement write reaches the same value), so
    /// `crate::mcp::action` refuses to publish `Applied` without this sibling token.
    query_set_value_generation: u64,
    query_set_value_applied: Option<String>,
    /// CAUSAL click acknowledgement for Search / facet / Save-as-view. The generation advances when
    /// the activation is handled; the state reaches `Applied`/`Failed` only when the AUTHORITATIVE
    /// backend delivery for that exact dispatch lands (or its typed failure does).
    action_generation: u64,
    action_state: crate::mcp::action::ClickCompletionState,
    action_kind: Option<LoomSearchActionKind>,
    action_target: Option<String>,
    action_semantic: Option<String>,
    action_error: Option<String>,
    action_detail: Option<String>,
}

impl Default for LoomSearchV2PanelState {
    fn default() -> Self {
        Self::new()
    }
}

impl LoomSearchV2PanelState {
    pub fn new() -> Self {
        Self {
            query: String::new(),
            active_content_type: None,
            response: None,
            loading: false,
            error: None,
            view_status: None,
            save_in_flight: false,
            saved_view_block_id: None,
            last_searched_query: None,
            bound_workspace_id: None,
            search_cell: Arc::new(Mutex::new(None)),
            save_cell: Arc::new(Mutex::new(None)),
            save_attempt_id: None,
            query_set_value_generation: 0,
            query_set_value_applied: None,
            action_generation: 0,
            action_state: crate::mcp::action::ClickCompletionState::Ready,
            action_kind: None,
            action_target: None,
            action_semantic: None,
            action_error: None,
            action_detail: None,
        }
    }

    /// The `handshake.set-value-completion/v1` observer value for the mounted query field.
    fn query_set_value_completion(&self, query_author_id: &str) -> Option<String> {
        crate::mcp::action::serialize_set_value_completion(
            query_author_id,
            self.query_set_value_generation,
            self.query_set_value_applied.as_deref(),
        )
    }

    /// Record that the production `TextEdit` consumed an exact AccessKit `SetValue` request.
    fn record_query_set_value(&mut self, applied: &str) {
        self.query_set_value_generation = self.query_set_value_generation.wrapping_add(1).max(1);
        self.query_set_value_applied = Some(applied.to_owned());
    }

    /// The exact semantic tuple a click target declares. It is deliberately INVARIANT across the
    /// activation (the persistent-target contract requires the post-click declaration to carry the
    /// identical semantic at generation + 1), so it names the action identity, never its outcome.
    fn action_semantic_value(&self, kind: LoomSearchActionKind, facet: Option<&str>) -> String {
        match kind {
            LoomSearchActionKind::Search => serde_json::json!({
                "action": "search",
                "query": self.query.trim(),
                "content_type": self.active_content_type,
            })
            .to_string(),
            LoomSearchActionKind::Facet => serde_json::json!({
                "action": "facet",
                "content_type": facet,
            })
            .to_string(),
            LoomSearchActionKind::SaveView => serde_json::json!({
                "action": "save-view",
                "query": self.query.trim(),
                "content_type": self.active_content_type,
            })
            .to_string(),
        }
    }

    /// Open a fresh action transition. A newly dispatched activation always SUPERSEDES an older
    /// pending one: the superseded delivery cell was already orphaned by `run_search`/`save_as_view`,
    /// so leaving the observer pending on it would strand every later action as `Indeterminate`.
    fn begin_action(&mut self, kind: LoomSearchActionKind, target: String, semantic: String) {
        self.action_generation = self.action_generation.wrapping_add(1).max(1);
        self.action_state = crate::mcp::action::ClickCompletionState::Pending;
        self.action_kind = Some(kind);
        self.action_target = Some(target);
        self.action_semantic = Some(semantic);
        self.action_error = None;
        self.action_detail = None;
    }

    /// Terminalise the pending transition against its AUTHORITATIVE delivery.
    fn complete_action(&mut self, kind: LoomSearchActionKind, detail: String) {
        if self.action_state == crate::mcp::action::ClickCompletionState::Pending
            && self.action_kind == Some(kind)
        {
            self.action_state = crate::mcp::action::ClickCompletionState::Applied;
            self.action_detail = Some(detail);
        }
    }

    /// Terminalise the pending transition as a CAUSALLY OWNED typed failure (not an unprovable
    /// outcome): the target/context/generation/semantic tuple was fixed before dispatch.
    fn fail_action(&mut self, kind: LoomSearchActionKind, error: String) {
        if self.action_state == crate::mcp::action::ClickCompletionState::Pending
            && self.action_kind == Some(kind)
        {
            self.action_state = crate::mcp::action::ClickCompletionState::Failed;
            self.action_error = Some(error);
        }
    }

    /// The persistent observer-mode declaration a Search / facet / Save target carries.
    fn action_target_declaration(
        &self,
        observer_author_id: &str,
        context: &str,
        semantic: &str,
    ) -> Option<String> {
        crate::mcp::action::serialize_persistent_observer_click_target(
            ACTION_COMPLETION_EFFECT,
            context,
            self.action_generation,
            observer_author_id,
            semantic,
        )
    }

    /// The durable `loom-search-v2.action-completion` observer value.
    fn action_observer_value(&self, context: &str) -> Option<String> {
        match self.action_state {
            crate::mcp::action::ClickCompletionState::Ready => {
                crate::mcp::action::serialize_observer_click_state(
                    ACTION_COMPLETION_EFFECT,
                    context,
                    self.action_generation,
                    self.action_state,
                    None,
                    None,
                )
            }
            crate::mcp::action::ClickCompletionState::Pending => {
                crate::mcp::action::serialize_observer_click_state(
                    ACTION_COMPLETION_EFFECT,
                    context,
                    self.action_generation,
                    self.action_state,
                    self.action_target.as_deref(),
                    self.action_semantic.as_deref(),
                )
            }
            crate::mcp::action::ClickCompletionState::Applied => {
                crate::mcp::action::serialize_observer_click_applied(
                    ACTION_COMPLETION_EFFECT,
                    context,
                    self.action_generation,
                    self.action_target.as_deref()?,
                    self.action_semantic.as_deref()?,
                    self.action_detail.as_deref().unwrap_or("{}"),
                )
            }
            crate::mcp::action::ClickCompletionState::Failed => {
                crate::mcp::action::serialize_observer_click_failure(
                    ACTION_COMPLETION_EFFECT,
                    context,
                    self.action_generation,
                    self.action_target.as_deref()?,
                    self.action_semantic.as_deref()?,
                    self.action_error
                        .as_deref()
                        .unwrap_or("Loom search action failed"),
                    self.action_detail.as_deref(),
                )
            }
        }
    }

    /// Bind the panel to the shell's current workspace. Returns `true` when the identity changed.
    /// Visible results, filters, errors, save receipts, and pending deliveries never cross this
    /// boundary. Replacing the cells also rejects late completions from the old workspace without
    /// cancellation races or sequence comparisons on the UI thread.
    pub fn bind_workspace(&mut self, workspace_id: Option<&str>) -> bool {
        if self.bound_workspace_id.as_deref() == workspace_id {
            return false;
        }
        self.bound_workspace_id = workspace_id.map(ToOwned::to_owned);
        self.active_content_type = None;
        self.response = None;
        self.loading = false;
        self.error = None;
        self.view_status = None;
        self.save_in_flight = false;
        self.saved_view_block_id = None;
        self.last_searched_query = None;
        self.search_cell = Arc::new(Mutex::new(None));
        self.save_cell = Arc::new(Mutex::new(None));
        self.save_attempt_id = None;
        true
    }

    /// `true` when there is at least one hit (gates the `Save as view` button: disabled with no
    /// results, enabled with results — AC-7).
    pub fn has_results(&self) -> bool {
        self.response.as_ref().is_some_and(|r| !r.hits.is_empty())
    }

    /// The honest status text for the current state. `Searching…` while pending; else the error; else
    /// the `{N} results (semantic …)` summary; else the neutral idle hint. The semantic suffix reads
    /// `semantic_available` so the operator is never told `(semantic on)` in keyword-only mode (RISK-7).
    pub fn status_text(&self) -> String {
        if self.loading {
            return "Searching…".to_owned();
        }
        if let Some(err) = &self.error {
            return err.clone();
        }
        if let Some(resp) = &self.response {
            let plural = if resp.total == 1 { "" } else { "s" };
            let modality = if resp.semantic_available {
                "semantic on"
            } else {
                "keyword/fuzzy only"
            };
            return format!("{} result{} ({})", resp.total, plural, modality);
        }
        "Enter a query".to_owned()
    }

    /// Drain the off-thread delivery cells, updating state for any arrived result. Called once at the
    /// top of [`show`]; returns `true` if anything was delivered (so the caller may request a repaint).
    pub fn poll(&mut self) -> bool {
        let mut changed = false;
        let search_delivery = self
            .search_cell
            .lock()
            .ok()
            .and_then(|mut slot| slot.take());
        if let Some(result) = search_delivery {
            self.loading = false;
            // The AUTHORITATIVE terminal state for a Search/facet activation is this exact delivery,
            // not the visible row set: only the response (or its typed transport failure) can
            // causally acknowledge the dispatched request.
            let action_kind = match self.action_kind {
                Some(kind @ (LoomSearchActionKind::Search | LoomSearchActionKind::Facet)) => {
                    Some(kind)
                }
                _ => None,
            };
            match result {
                Ok(resp) => {
                    if let Some(kind) = action_kind {
                        let detail = serde_json::json!({
                            "total": resp.total,
                            "result_count": resp.hits.len(),
                            "semantic_available": resp.semantic_available,
                            "content_type": self.active_content_type,
                            "result_block_ids": resp
                                .hits
                                .iter()
                                .take(16)
                                .map(|hit| hit.block.block_id.clone())
                                .collect::<Vec<_>>(),
                        })
                        .to_string();
                        self.complete_action(kind, detail);
                    }
                    self.response = Some(resp);
                    self.error = None;
                }
                Err(msg) => {
                    if let Some(kind) = action_kind {
                        self.fail_action(kind, format!("Loom search failed: {msg}"));
                    }
                    self.response = None;
                    self.error = Some(msg);
                }
            }
            changed = true;
        }
        let save_delivery = self.save_cell.lock().ok().and_then(|mut slot| slot.take());
        if let Some(result) = save_delivery {
            self.save_in_flight = false;
            let action_kind = (self.action_kind == Some(LoomSearchActionKind::SaveView))
                .then_some(LoomSearchActionKind::SaveView);
            self.view_status = Some(match result {
                Ok(block_id) => {
                    self.saved_view_block_id = Some(block_id.clone());
                    self.save_attempt_id = None;
                    if let Some(kind) = action_kind {
                        let detail = serde_json::json!({
                            "saved_view_block_id": block_id,
                            "content_type": self.active_content_type,
                        })
                        .to_string();
                        self.complete_action(kind, detail);
                    }
                    format!("Saved search as Loom view {block_id}")
                }
                Err(msg) => {
                    if let Some(kind) = action_kind {
                        self.fail_action(kind, format!("Loom save-as-view failed: {msg}"));
                    }
                    format!("Save view failed: {msg}")
                }
            });
            changed = true;
        }
        changed
    }

    /// Fire a search against `workspace_id` using the current query + active facet. Guards the
    /// no-workspace case (MC-7: show an error, NO HTTP call) and the empty-query case (the backend
    /// requires a non-empty query). On a real fire, sets `loading` and clears the previous error.
    /// Returns `true` when a real request was dispatched, `false` when a guard rejected it before
    /// transport (the caller terminalises the bound action-completion as a typed failure).
    pub fn run_search(&mut self, client: &LoomSearchV2Client, workspace_id: Option<&str>) -> bool {
        self.bind_workspace(workspace_id);
        let Some(ws) = workspace_id else {
            self.error = Some("No workspace selected".to_owned());
            return false;
        };
        let trimmed = self.query.trim();
        if trimmed.is_empty() {
            self.error = Some("Search query is required".to_owned());
            return false;
        }
        let body = LoomSearchV2Body::baseline(trimmed.to_owned(), self.active_content_type.clone());
        self.loading = true;
        self.error = None;
        self.view_status = None;
        self.save_in_flight = false;
        self.last_searched_query = Some(self.query.clone());
        // Give every request its own delivery cell. A superseded request can finish, but it writes to
        // the old cell and therefore cannot replace the newer query/facet result. A search dispatch is
        // also a new save identity: its query/facet may differ from the view an earlier in-flight save
        // captured, so orphan that receipt instead of attributing it to the current result set.
        self.search_cell = Arc::new(Mutex::new(None));
        self.save_cell = Arc::new(Mutex::new(None));
        self.save_attempt_id = None;
        client.search(ws, &body, Arc::clone(&self.search_cell));
        true
    }

    /// Toggle a content_type facet and immediately re-run the search. Clicking the active facet again
    /// CLEARS it (back to unfiltered); clicking a different facet switches to it (AC-4).
    pub fn toggle_facet(
        &mut self,
        content_type: &str,
        client: &LoomSearchV2Client,
        workspace_id: Option<&str>,
    ) -> bool {
        if self.active_content_type.as_deref() == Some(content_type) {
            self.active_content_type = None;
        } else {
            self.active_content_type = Some(content_type.to_owned());
        }
        self.run_search(client, workspace_id)
    }

    /// Save the current results as a Loom view (createBlockView). No-op when there are no results
    /// (the button is also disabled in that state) or no workspace.
    ///
    /// Returns `true` when a real create-view request was dispatched.
    pub fn save_as_view(
        &mut self,
        client: &LoomSearchV2Client,
        workspace_id: Option<&str>,
    ) -> bool {
        self.bind_workspace(workspace_id);
        let Some(ws) = workspace_id else {
            self.view_status = Some("Save view failed: No workspace selected".to_owned());
            return false;
        };
        if !self.has_results() {
            return false;
        }
        if self.save_in_flight {
            return false;
        }
        self.view_status = None;
        self.save_in_flight = true;
        let block_id = self
            .save_attempt_id
            .get_or_insert_with(|| uuid::Uuid::new_v4().to_string())
            .clone();
        // As with search, a superseded save owns an orphaned cell and cannot publish a stale receipt.
        self.save_cell = Arc::new(Mutex::new(None));
        client.save_view(
            ws,
            &block_id,
            self.query.trim(),
            self.active_content_type.as_deref(),
            Arc::clone(&self.save_cell),
        );
        true
    }

    /// React to a query-text edit. Every search response, error, and save receipt is derived from the
    /// exact query that produced it, so editing query A into query B invalidates all of that state
    /// immediately. Replacing both delivery cells is the cancellation boundary: already-running HTTP
    /// work may finish off-thread, but it can only publish into an orphaned A cell that this panel will
    /// never drain. This also clears `loading` and the visible response synchronously, so B can neither
    /// display nor save A's results while the operator is still typing.
    ///
    /// The active facet is cleared at the same boundary (MC-4 — a stale facet must not silently narrow
    /// a fresh query). Called only when the `TextEdit` reports an actual change.
    fn on_query_edited(&mut self) {
        if self.last_searched_query.as_deref() != Some(self.query.as_str()) {
            self.active_content_type = None;
            self.response = None;
            self.loading = false;
            self.error = None;
            self.view_status = None;
            self.save_in_flight = false;
            self.last_searched_query = None;
            self.search_cell = Arc::new(Mutex::new(None));
            self.save_cell = Arc::new(Mutex::new(None));
            self.save_attempt_id = None;
        }
    }
}

/// Callbacks the host wires into the panel. Kept as a struct (not bare closures in the signature) so a
/// later MT can add callbacks without breaking every call site.
pub struct LoomSearchV2Callbacks<'a> {
    /// Open the REAL block in place (a REFERENCE, not a copy) — routed to the Loom block viewer by the
    /// shell (the full open-target dispatch is MT-030; this MT covers the loom_block case).
    pub on_open_block: &'a mut dyn FnMut(&str),
}

/// Render the panel. Drains the async cells, draws the query bar / status / facets / results, and
/// dispatches search/save/facet/open actions through `client` + `callbacks`. `workspace_id` is the
/// active workspace (the no-workspace guard shows an error rather than 404ing — MC-7). Returns nothing;
/// all effects flow through the state machine + callbacks.
pub fn show(
    ui: &mut egui::Ui,
    state: &mut LoomSearchV2PanelState,
    palette: &HsPalette,
    client: &LoomSearchV2Client,
    workspace_id: Option<&str>,
    callbacks: &mut LoomSearchV2Callbacks<'_>,
) {
    show_with_author_scope(ui, state, palette, client, workspace_id, callbacks, None);
}

/// The plain `show` compatibility path is not mounted under the shell's open-completion observer, so
/// result rows carry no navigation declaration there.
const UNBOUND_OPEN_COMPLETION: LoomSearchOpenCompletionBinding = LoomSearchOpenCompletionBinding {
    generation: 0,
    ready: false,
};

/// Render with an optional secondary-pane author-id scope. `None` is the primary pane and preserves
/// canonical `search.*` ids; a secondary pane appends its injectively encoded stable pane id.
#[allow(clippy::too_many_arguments)]
fn show_with_author_scope(
    ui: &mut egui::Ui,
    state: &mut LoomSearchV2PanelState,
    palette: &HsPalette,
    client: &LoomSearchV2Client,
    workspace_id: Option<&str>,
    callbacks: &mut LoomSearchV2Callbacks<'_>,
    secondary_pane_id: Option<&str>,
) {
    let mut open = |block_id: &str, _content_type: &str| {
        (callbacks.on_open_block)(block_id);
    };
    show_with_author_scope_and_dispatch(
        ui,
        state,
        palette,
        client,
        workspace_id,
        &mut open,
        secondary_pane_id,
        UNBOUND_OPEN_COMPLETION,
    );
}

/// Internal render path used by the mounted pane factory. Unlike the compatibility callback exposed
/// by [`show`], this preserves the result content type so the host queue can retain complete origin
/// and target identity.
#[allow(clippy::too_many_arguments)]
fn show_with_author_scope_and_dispatch(
    ui: &mut egui::Ui,
    state: &mut LoomSearchV2PanelState,
    palette: &HsPalette,
    client: &LoomSearchV2Client,
    workspace_id: Option<&str>,
    on_open_block: &mut dyn FnMut(&str, &str),
    secondary_pane_id: Option<&str>,
    open_completion: LoomSearchOpenCompletionBinding,
) {
    state.bind_workspace(workspace_id);
    // Drain any delivered async result first, then keep repainting while a request is in flight so the
    // result is drained promptly (and the `Searching…` state is live) WITHOUT busy-looping when idle.
    state.poll();
    if state.loading {
        ui.ctx().request_repaint();
    }

    ui.heading("Notes Search");
    ui.label(egui::RichText::new("Hybrid: full-text + fuzzy + semantic").weak());
    ui.add_space(4.0);

    // ── Query bar: TextEdit + Search + Save-as-view ──
    let mut fire_search = false;
    let mut fire_save = false;
    let query_author_id = pane_scoped_author_id(QUERY_AUTHOR_ID, secondary_pane_id);
    let search_author_id = pane_scoped_author_id(SEARCH_AUTHOR_ID, secondary_pane_id);
    let save_view_author_id = pane_scoped_author_id(SAVE_VIEW_AUTHOR_ID, secondary_pane_id);
    let save_status_author_id = pane_scoped_author_id(SAVE_STATUS_AUTHOR_ID, secondary_pane_id);
    let open_saved_view_author_id =
        pane_scoped_author_id(OPEN_SAVED_VIEW_AUTHOR_ID, secondary_pane_id);
    let status_author_id = pane_scoped_author_id(STATUS_AUTHOR_ID, secondary_pane_id);
    let action_completion_author_id =
        pane_scoped_author_id(ACTION_COMPLETION_AUTHOR_ID, secondary_pane_id);
    let action_completion_context = format!("loom-search-v2.action:{action_completion_author_id}");
    let query_completion_author_id =
        crate::mcp::action::set_value_completion_author_id(&query_author_id);
    let search_semantic = state.action_semantic_value(LoomSearchActionKind::Search, None);
    let save_semantic = state.action_semantic_value(LoomSearchActionKind::SaveView, None);
    ui.horizontal(|ui| {
        let edit = egui::TextEdit::singleline(&mut state.query)
            .hint_text("Search Notes")
            .desired_width(220.0);
        let resp = ui.add(edit);
        accessibility::emit_interactive_node(ui.ctx(), resp.id, &query_author_id);
        ui.ctx().accesskit_node_builder(resp.id, |node| {
            node.set_role(egui::accesskit::Role::TextInput);
            node.set_value(state.query.clone());
            node.add_action(egui::accesskit::Action::Focus);
            node.add_action(egui::accesskit::Action::SetValue);
            node.add_action(egui::accesskit::Action::ReplaceSelectedText);
        });
        let mut swarm_query: Option<String> = None;
        let mut swarm_append = Vec::new();
        ui.input(|input| {
            for request in
                input.accesskit_action_requests(resp.id, egui::accesskit::Action::SetValue)
            {
                if let Some(egui::accesskit::ActionData::Value(value)) = &request.data {
                    swarm_query = Some(value.to_string());
                }
            }
            for request in input
                .accesskit_action_requests(resp.id, egui::accesskit::Action::ReplaceSelectedText)
            {
                if let Some(egui::accesskit::ActionData::Value(value)) = &request.data {
                    swarm_append.push(value.to_string());
                }
            }
        });
        if let Some(query) = swarm_query {
            // The production widget consumed the exact target-specific AccessKit SetValue request.
            // Publishing that fact through the sibling completion observer is what lets
            // `crate::mcp::action` distinguish an Argus-caused mutation from an unrelated write that
            // merely happens to reach the same text.
            state.query.clone_from(&query);
            state.record_query_set_value(&query);
            state.on_query_edited();
            ui.ctx().request_repaint();
        }
        if !swarm_append.is_empty() {
            state.query.push_str(&swarm_append.concat());
            state.on_query_edited();
        }
        if resp.changed() {
            state.on_query_edited();
        }
        let query_completion_value = state.query_set_value_completion(&query_author_id);
        let query_completion_id = ui.make_persistent_id(&query_completion_author_id);
        ui.ctx()
            .accesskit_node_builder(query_completion_id, |node| {
                node.set_role(egui::accesskit::Role::Status);
                node.set_author_id(query_completion_author_id.clone());
                node.set_label("Notes Search query SetValue completion");
                if let Some(value) = query_completion_value {
                    node.set_value(value);
                }
            });
        // Enter in the focused field fires the search (React parity: onKeyDown Enter).
        if resp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
            fire_search = true;
        }

        let search_btn = ui.button("Search");
        accessibility::emit_interactive_node(ui.ctx(), search_btn.id, &search_author_id);
        let search_declaration = state.action_target_declaration(
            &action_completion_author_id,
            &action_completion_context,
            &search_semantic,
        );
        ui.ctx().accesskit_node_builder(search_btn.id, |node| {
            if let Some(value) = search_declaration {
                node.set_value(value);
            }
        });
        if search_btn.clicked() {
            fire_search = true;
        }

        let save_btn = ui.add_enabled(
            state.has_results() && !state.save_in_flight,
            egui::Button::new(if state.save_in_flight {
                "Saving view…"
            } else {
                "Save as view"
            }),
        );
        accessibility::emit_interactive_node(ui.ctx(), save_btn.id, &save_view_author_id);
        let save_declaration = state.action_target_declaration(
            &action_completion_author_id,
            &action_completion_context,
            &save_semantic,
        );
        ui.ctx().accesskit_node_builder(save_btn.id, |node| {
            if let Some(value) = save_declaration {
                node.set_value(value);
            }
        });
        if save_btn.clicked() {
            fire_save = true;
        }

        if state.saved_view_block_id.is_some() {
            let open_saved = ui.button("Open saved view");
            accessibility::emit_interactive_node(
                ui.ctx(),
                open_saved.id,
                &open_saved_view_author_id,
            );
            if open_saved.clicked() {
                if let Some(block_id) = &state.saved_view_block_id {
                    on_open_block(block_id, "view_def");
                }
            }
        }
    });

    // ── Durable action-completion observer (Search / facet / Save-as-view) ──
    // This node is the CAUSAL acknowledgement surface: it advances to Applied/Failed only when the
    // authoritative backend delivery for the dispatched activation lands. A generic click on any of
    // those controls without this observer terminates as `Indeterminate` by design.
    let action_observer_value = state.action_observer_value(&action_completion_context);
    let action_completion_id = ui.make_persistent_id(&action_completion_author_id);
    ui.ctx()
        .accesskit_node_builder(action_completion_id, |node| {
            node.set_role(egui::accesskit::Role::Status);
            node.set_author_id(action_completion_author_id.clone());
            node.set_label("Notes Search action completion");
            if let Some(value) = action_observer_value {
                node.set_value(value);
            }
        });

    // ── Status line ──
    let status_text = state.status_text();
    let status_resp = ui.label(&status_text);
    ui.ctx().accesskit_node_builder(status_resp.id, |node| {
        node.set_role(egui::accesskit::Role::Status);
        node.set_author_id(status_author_id.clone());
        node.set_label(status_text.clone());
        node.set_value(status_text.clone());
        node.set_live(egui::accesskit::Live::Polite);
    });

    // ── Save-status line (stable Role::Status for pending/success/error) ──
    let save_status_text = if state.save_in_flight {
        "Saving search as Loom view…".to_owned()
    } else {
        state
            .view_status
            .clone()
            .unwrap_or_else(|| "No save in progress".to_owned())
    };
    let save_status = ui.label(egui::RichText::new(&save_status_text).weak());
    ui.ctx().accesskit_node_builder(save_status.id, |node| {
        node.set_role(egui::accesskit::Role::Status);
        node.set_author_id(save_status_author_id.clone());
        node.set_label(save_status_text.clone());
        node.set_value(save_status_text.clone());
        node.set_live(egui::accesskit::Live::Polite);
    });

    // ── Facets ──
    let mut toggle_facet: Option<String> = None;
    if let Some(response) = &state.response {
        let facets = sorted_facets(response);
        if !facets.is_empty() {
            ui.add_space(2.0);
            ui.horizontal_wrapped(|ui| {
                for (content_type, count) in &facets {
                    let active =
                        state.active_content_type.as_deref() == Some(content_type.as_str());
                    let label = format!("{content_type} ({count})");
                    // Scope the widget id by content_type so the facet's stable AccessKit NodeId
                    // survives a count/order change. The persistent-completion contract requires the
                    // exact same node identity before and after the activation.
                    let btn = ui
                        .push_id(content_type.as_str(), |ui| {
                            ui.add(egui::Button::new(label).selected(active))
                        })
                        .inner;
                    accessibility::emit_interactive_node(
                        ui.ctx(),
                        btn.id,
                        &pane_scoped_author_id(&facet_author_id(content_type), secondary_pane_id),
                    );
                    let facet_declaration = state.action_target_declaration(
                        &action_completion_author_id,
                        &action_completion_context,
                        &state.action_semantic_value(
                            LoomSearchActionKind::Facet,
                            Some(content_type.as_str()),
                        ),
                    );
                    ui.ctx().accesskit_node_builder(btn.id, |node| {
                        if let Some(value) = facet_declaration {
                            node.set_value(value);
                        }
                    });
                    if btn.clicked() {
                        toggle_facet = Some(content_type.clone());
                    }
                }
            });
        }
    }

    // ── Results ──
    let mut open_block: Option<(String, String)> = None;
    if let Some(response) = &state.response {
        let text_color = ui.visuals().text_color();
        let badge_color = ui.visuals().weak_text_color();
        egui::ScrollArea::vertical()
            .auto_shrink([false, false])
            .show(ui, |ui| {
                for hit in &response.hits {
                    let block_id = hit.block.block_id.clone();
                    let frame = egui::Frame::group(ui.style());
                    let inner = frame.show(ui, |ui| {
                        ui.vertical(|ui| {
                            // Title + content_type badge + score on one line.
                            ui.horizontal(|ui| {
                                ui.strong(hit.block.display_title());
                                ui.label(
                                    egui::RichText::new(format!("[{}]", hit.block.content_type))
                                        .color(badge_color)
                                        .small(),
                                );
                                ui.label(
                                    egui::RichText::new(format!("score {:.3}", hit.score))
                                        .color(badge_color)
                                        .small(),
                                );
                            });
                            // Highlight: <mark> runs as colored LayoutJob (NOT raw HTML).
                            let preview_text = parse_highlight_segments(&hit.highlight)
                                .into_iter()
                                .map(|segment| segment.text)
                                .collect::<String>();
                            let job = highlight_layout_job(&hit.highlight, palette, text_color);
                            let preview = ui.label(job);
                            ui.ctx().accesskit_node_builder(preview.id, |node| {
                                node.set_role(egui::accesskit::Role::Label);
                                node.set_author_id(pane_scoped_preview_author_id(
                                    &block_id,
                                    secondary_pane_id,
                                ));
                                node.set_label(preview_text.clone());
                                node.set_value(preview_text.clone());
                            });
                        });
                    });
                    // Make the whole row clickable; attach the stable result author_id.
                    let row = inner.response.interact(egui::Sense::click());
                    accessibility::emit_interactive_node(
                        ui.ctx(),
                        row.id,
                        &pane_scoped_result_author_id(&block_id, secondary_pane_id),
                    );
                    // A routed result REPLACES this surface with the target editor, so the row is a
                    // TRANSIENT observer target bound to the shell-owned open-completion observer:
                    // the acknowledgement survives the row's disappearance.
                    let open_declaration = open_completion.ready.then(|| {
                        crate::mcp::action::serialize_observer_click_target(
                            OPEN_COMPLETION_EFFECT,
                            OPEN_COMPLETION_CONTEXT,
                            open_completion.generation,
                            OPEN_COMPLETION_AUTHOR_ID,
                            &open_result_semantic(&block_id, &hit.block.content_type),
                        )
                    });
                    ui.ctx().accesskit_node_builder(row.id, |node| {
                        if let Some(Some(value)) = open_declaration {
                            node.set_value(value);
                        }
                    });
                    if row.clicked() {
                        open_block = Some((block_id, hit.block.content_type.clone()));
                    }
                }
            });
    }

    // ── Dispatch deferred actions (after the borrows of `state.response` end) ──
    // Each activation OPENS its completion transition BEFORE the request is dispatched, so the
    // declaration the caller saw at generation N is answered by the observer at exactly N + 1. A
    // guard that rejects the request before transport publishes the typed failure immediately.
    if let Some(content_type) = toggle_facet {
        let semantic =
            state.action_semantic_value(LoomSearchActionKind::Facet, Some(content_type.as_str()));
        let target = pane_scoped_author_id(&facet_author_id(&content_type), secondary_pane_id);
        state.begin_action(LoomSearchActionKind::Facet, target, semantic);
        if !state.toggle_facet(&content_type, client, workspace_id) {
            let reason = state
                .error
                .clone()
                .unwrap_or_else(|| "facet search did not start".to_owned());
            state.fail_action(LoomSearchActionKind::Facet, reason);
        }
    }
    if let Some((block_id, content_type)) = open_block {
        on_open_block(&block_id, &content_type);
    }
    if fire_search {
        state.begin_action(
            LoomSearchActionKind::Search,
            search_author_id.clone(),
            search_semantic.clone(),
        );
        if !state.run_search(client, workspace_id) {
            let reason = state
                .error
                .clone()
                .unwrap_or_else(|| "search did not start".to_owned());
            state.fail_action(LoomSearchActionKind::Search, reason);
        }
    }
    if fire_save {
        state.begin_action(
            LoomSearchActionKind::SaveView,
            save_view_author_id.clone(),
            save_semantic.clone(),
        );
        if !state.save_as_view(client, workspace_id) {
            let reason = state
                .view_status
                .clone()
                .unwrap_or_else(|| "save as view did not start".to_owned());
            state.fail_action(LoomSearchActionKind::SaveView, reason);
        }
    }
}

// ── Pane factory (the in-product render path — AC-9) ──────────────────────────────────────────────────

/// A result-navigation request retaining both its mounted origin and canonical target identity.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoomSearchOpenRequest {
    pub origin_pane_id: PaneId,
    pub workspace_id: String,
    pub block_id: String,
    pub content_type: String,
}

/// Per-frame inputs the shell pushes to the [`LoomSearchV2PaneFactory`] before the pane host renders,
/// plus the typed open-block requests the factory pushes back. `PaneFactory::render` takes `&self`, so this
/// shared cell (behind a `Mutex`) is how the live app threads the active workspace id + theme palette
/// IN and drains result-row clicks OUT — without `&mut self` on the factory map. The shell updates
/// `workspace_id`/`palette` at the top of each frame and drains `open_requests` after the pane host runs
/// (routing each block id to the Loom block viewer via the same open path the bookmark rail uses).
pub struct LoomSearchV2PaneShared {
    /// The active workspace id, or `None` when no workspace is selected (the panel's no-workspace guard
    /// then shows an error and fires NO HTTP call — MC-7).
    pub workspace_id: Option<String>,
    /// The live theme palette, so the `<mark>` highlight reads the themed `search_highlight_bg` and the
    /// pane flips dark<->light with the rest of the shell.
    pub palette: HsPalette,
    /// The shell-authoritative active pane. A live mounted pane receives canonical author ids only
    /// when its exact `PaneId` matches this value; every other instance is deterministically scoped.
    /// This avoids frame-counter heuristics across the fresh egui context used by Argus snapshots.
    pub active_pane_id: Option<PaneId>,
    /// Typed targets the operator/agent clicked this frame, drained by the shell into the exact
    /// originating pane's open path (FIFO).
    pub open_requests: Vec<LoomSearchOpenRequest>,
    /// The shell-owned [`OPEN_COMPLETION_AUTHOR_ID`] observer binding, pushed every frame BEFORE the
    /// pane host renders so a result row declares the exact current generation.
    pub open_completion: LoomSearchOpenCompletionBinding,
}

impl LoomSearchV2PaneShared {
    /// Seed with no workspace and the given palette (the shell overwrites both each frame).
    pub fn new(palette: HsPalette) -> Self {
        Self {
            workspace_id: None,
            palette,
            active_pane_id: None,
            open_requests: Vec::new(),
            open_completion: LoomSearchOpenCompletionBinding::default(),
        }
    }
}

/// The CONCRETE `PaneFactory` for [`PaneType::LoomSearchV2`] — the in-product render path that makes the
/// "Loom Search" pane render the REAL panel ([`show`]) instead of the centered placeholder (AC-9). The
/// shell inserts ONE of these into its factory map AFTER the placeholder-fill loop, overriding the
/// `PlaceholderPaneFactory` for this variant (the same override mechanism a concrete pane uses).
///
/// `PaneFactory::render` is `&self`, so the mutable panel state lives behind a `Mutex` (Send + Sync, as
/// the trait requires) and the per-frame workspace id + palette + open-block drain flow through the
/// shared [`LoomSearchV2PaneShared`] cell. The HTTP transport reuses the real
/// [`LoomSearchV2Client`] (the SAME verified routes the request-builder + live-backend proofs bind).
pub struct LoomSearchV2PaneFactory {
    /// Pane-local state keyed by the registry's stable pane identity. Two mounted search panes must
    /// never share query, response, loading, save, or delivery-cell state.
    states: Mutex<BTreeMap<PaneId, LoomSearchV2PanelState>>,
    /// Compatibility seed used by `with_state`: the first real pane rendered receives it.
    initial_state: Mutex<Option<LoomSearchV2PanelState>>,
    client: LoomSearchV2Client,
    shared: Arc<Mutex<LoomSearchV2PaneShared>>,
    /// Exactly one recently rendered pane owns canonical ids. If that pane disappears for a complete
    /// render pass, the next surviving pane takes over; reopening the old pane cannot create duplicates.
    primary: Mutex<PrimaryPaneLease>,
}

#[derive(Debug, Default)]
struct PrimaryPaneLease {
    pane_id: Option<PaneId>,
    last_seen_pass: u64,
}

impl PrimaryPaneLease {
    fn is_primary(&mut self, pane_id: &PaneId, pass: u64) -> bool {
        match self.pane_id.as_ref() {
            None => {
                self.pane_id = Some(pane_id.clone());
                self.last_seen_pass = pass;
                true
            }
            Some(primary) if primary == pane_id => {
                self.last_seen_pass = pass;
                true
            }
            Some(_) if pass > self.last_seen_pass.saturating_add(1) => {
                self.pane_id = Some(pane_id.clone());
                self.last_seen_pass = pass;
                true
            }
            Some(_) => false,
        }
    }
}

impl LoomSearchV2PaneFactory {
    /// Build the factory + return the shared cell the shell keeps a clone of (to push workspace id +
    /// palette in and drain open-block requests out each frame). `client` is the real
    /// [`LoomSearchV2Client::production`] bridged onto the app runtime.
    pub fn new(client: LoomSearchV2Client, shared: Arc<Mutex<LoomSearchV2PaneShared>>) -> Self {
        Self::with_state(client, shared, LoomSearchV2PanelState::new())
    }

    /// Like [`new`](Self::new) but seeds the panel state. Lets a proof open the pane THROUGH the registry
    /// with a pre-populated response (so the registry-dispatched render shows real facets/rows/highlight),
    /// rather than calling [`show`] out-of-band — the AC-9 in-product render path.
    pub fn with_state(
        client: LoomSearchV2Client,
        shared: Arc<Mutex<LoomSearchV2PaneShared>>,
        state: LoomSearchV2PanelState,
    ) -> Self {
        Self {
            states: Mutex::new(BTreeMap::new()),
            initial_state: Mutex::new(Some(state)),
            client,
            shared,
            primary: Mutex::new(PrimaryPaneLease::default()),
        }
    }
}

impl PaneFactory for LoomSearchV2PaneFactory {
    fn pane_type(&self) -> PaneType {
        PaneType::LoomSearchV2
    }

    fn render(&self, ui: &mut egui::Ui, ctx: &PaneRenderContext) {
        // Read the per-frame inputs (workspace id + palette) under a short lock, so the long-lived
        // `show` borrow does not hold the shared mutex while the panel renders.
        let (workspace_id, palette, active_pane_id, open_completion) = {
            let guard = self.shared.lock().unwrap_or_else(|p| p.into_inner());
            (
                guard.workspace_id.clone(),
                guard.palette.clone(),
                guard.active_pane_id.clone(),
                guard.open_completion,
            )
        };
        let shared_for_open = Arc::clone(&self.shared);
        let origin_pane_id = ctx.record.pane_id.clone();
        let open_workspace_id = workspace_id.clone().unwrap_or_default();
        // Preserve origin pane, workspace, block, and content type. The host can now navigate the exact
        // source pane instead of consulting mutable global active-pane state after the click.
        let mut on_open = move |block_id: &str, content_type: &str| {
            if let Ok(mut guard) = shared_for_open.lock() {
                guard.open_requests.push(LoomSearchOpenRequest {
                    origin_pane_id: origin_pane_id.clone(),
                    workspace_id: open_workspace_id.clone(),
                    block_id: block_id.to_owned(),
                    content_type: content_type.to_owned(),
                });
            }
        };
        let secondary_pane_id = if let Some(active_pane_id) = active_pane_id {
            (active_pane_id != ctx.record.pane_id).then_some(ctx.record.pane_id.as_ref())
        } else {
            let mut primary = self
                .primary
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            if primary.is_primary(&ctx.record.pane_id, ui.ctx().cumulative_pass_nr()) {
                None
            } else {
                Some(ctx.record.pane_id.as_ref())
            }
        };
        let mut states = self.states.lock().unwrap_or_else(|p| p.into_inner());
        if !states.contains_key(&ctx.record.pane_id) {
            let initial = self
                .initial_state
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .take()
                .unwrap_or_default();
            states.insert(ctx.record.pane_id.clone(), initial);
        }
        let state = states
            .get_mut(&ctx.record.pane_id)
            .expect("pane state inserted immediately above");
        show_with_author_scope_and_dispatch(
            ui,
            state,
            &palette,
            &self.client,
            workspace_id.as_deref(),
            &mut on_open,
            secondary_pane_id,
            open_completion,
        );
    }
}
