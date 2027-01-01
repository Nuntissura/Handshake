//! Wikilink autocomplete: trigger state, debounced search, generation-counter cancellation, and the
//! egui popup at the caret pixel (WP-KERNEL-012 MT-015).
//!
//! ## What this owns
//!
//! When the operator types `[[` in the editor, [`crate::rich_editor::wikilinks::parser::open_wikilink_query`]
//! detects the open trigger and the input handler sets [`AutocompleteState`] on the editor. This
//! module:
//!   - holds the popup state (query, results, selected index, the byte span of the `[[…` trigger),
//!   - DEBOUNCES the search by 150ms (MC-002): a burst of keystrokes issues ONE search, not one per
//!     keystroke, proven by [`AutocompleteRuntime`] asserting 1 backend call for 5 rapid keystrokes,
//!   - CANCELS stale in-flight searches via a generation counter (MC-004): only the latest query's
//!     result is applied; an older response that lands late is dropped,
//!   - renders the popup at the CARET pixel (not the mouse) so keyboard-only typing positions it,
//!   - on Enter/Tab inserts an `hsLink` atom via `InsertNode` (NOT `AddMark`) and closes the popup,
//!   - on Escape closes the popup and removes the `[[` trigger text (AC: Escape closes + removes).
//!
//! The async search reuses the proven MT-014 delivery-cell pattern: a spawned task writes the result
//! into a one-slot cell tagged with its generation; the egui thread drains it next frame and applies
//! it ONLY when the generation still matches the live query (cancellation).

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::rich_editor::wikilinks::client::{WikilinkBackend, WikilinkError, WikilinkResult};
use crate::rich_editor::wikilinks::resolver::{normalize_target, ResolverIndex};

/// The debounce window (MC-002): a search is issued only after the query has been stable for this
/// long, so a 5-keystroke burst issues ONE search, not five.
pub const SEARCH_DEBOUNCE: Duration = Duration::from_millis(150);

/// The default number of autocomplete results requested per search.
pub const AUTOCOMPLETE_LIMIT: usize = 10;

/// WP-KERNEL-012 MT-057: the number of document titles enumerated when seeding the resolver index from
/// the Loom search binding on document mount (a broader limit than the per-keystroke dropdown, because
/// the seed populates the WHOLE resolvable-title set for `[[Title]]` runtime resolution — AC-003 — not
/// just the top-N for a single query).
pub const RESOLVER_SEED_LIMIT: usize = 200;

/// The result of one autocomplete search (the popup's list state). `Idle` before any search,
/// `Loading` while one is in flight, `Ready` with the rows, `Err` with the typed failure (shown as a
/// small inline error row, never a blank popup).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SearchPhase {
    /// No search issued yet (the query is empty or still debouncing).
    Idle,
    /// A search is in flight.
    Loading,
    /// The search returned these rows (possibly empty -> "No results").
    Ready(Vec<WikilinkResult>),
    /// The search failed with a typed error.
    Err(WikilinkError),
}

/// The live autocomplete popup state stored on the editor (`RichEditorState.wikilink_autocomplete`).
/// Tracks the open trigger span, the typed query, the result phase, the selected row, and the
/// generation counter that makes stale searches cancelable.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AutocompleteState {
    /// The CHAR offset within the caret's text leaf where the `[[` trigger opened (so confirm/cancel
    /// can compute the char span of `[[query` to remove — the doc is CHAR-indexed, RISK-1).
    pub trigger_start_char: usize,
    /// The block path of the text leaf the trigger lives in (so confirm edits the right leaf).
    pub leaf_path: Vec<usize>,
    /// The query typed after `[[` (the text between the trigger and the caret).
    pub query: String,
    /// The current result phase.
    pub phase: SearchPhase,
    /// The highlighted row index (Arrow keys move it; Enter/Tab inserts it).
    pub selected: usize,
    /// The monotonic generation of the LATEST issued query. A delivered result older than this is
    /// dropped (MC-004 cancellation).
    pub generation: u64,
    /// When the query last changed (drives the 150ms debounce — MC-002). `None` until the first
    /// change after open.
    #[doc(hidden)]
    pub last_change: Option<Instant>,
}

impl AutocompleteState {
    /// Open the popup for a `[[` trigger at `trigger_start_char` in the leaf at `leaf_path`, with the
    /// initial `query` typed so far.
    pub fn open(trigger_start_char: usize, leaf_path: Vec<usize>, query: String) -> Self {
        Self {
            trigger_start_char,
            leaf_path,
            query,
            phase: SearchPhase::Idle,
            selected: 0,
            generation: 0,
            last_change: Some(Instant::now()),
        }
    }

    /// Update the typed query (a keystroke refined the trigger). Bumps the generation (so a search
    /// for the OLD query that lands late is dropped — MC-004) and resets the debounce clock + the
    /// phase to `Idle` so the next debounce tick issues a fresh search. A no-op when the query is
    /// unchanged (so re-rendering the same frame does not reset the debounce).
    pub fn set_query(&mut self, query: String) {
        if query == self.query {
            return;
        }
        self.query = query;
        self.generation = self.generation.wrapping_add(1);
        self.selected = 0;
        self.phase = SearchPhase::Idle;
        self.last_change = Some(Instant::now());
    }

    /// True when the debounce window has elapsed since the last query change AND no search has been
    /// issued for the current query yet (phase still `Idle`). Drives the runtime's "issue search now"
    /// decision (MC-002). `now` is injected so the debounce is deterministically unit-testable.
    pub fn should_search(&self, now: Instant) -> bool {
        if !matches!(self.phase, SearchPhase::Idle) {
            return false;
        }
        match self.last_change {
            Some(t) => now.duration_since(t) >= SEARCH_DEBOUNCE,
            None => false,
        }
    }

    /// Move the selection down by one (Arrow Down), clamped to the result count.
    pub fn select_next(&mut self) {
        let len = self.result_len();
        if len == 0 {
            self.selected = 0;
        } else {
            self.selected = (self.selected + 1).min(len - 1);
        }
    }

    /// Move the selection up by one (Arrow Up), clamped at 0.
    pub fn select_prev(&mut self) {
        self.selected = self.selected.saturating_sub(1);
    }

    /// The currently-selected result row, if the phase is `Ready` and the index is in range.
    pub fn selected_result(&self) -> Option<&WikilinkResult> {
        match &self.phase {
            SearchPhase::Ready(rows) => rows.get(self.selected),
            _ => None,
        }
    }

    /// The number of result rows currently shown (0 unless `Ready`).
    fn result_len(&self) -> usize {
        match &self.phase {
            SearchPhase::Ready(rows) => rows.len(),
            _ => 0,
        }
    }
}

/// Queue of off-thread autocomplete searches, stamped with workspace context and query generation.
/// A queue preserves the newest result even when an older request completes before the next drain.
type SearchDeliveryCell =
    Arc<Mutex<VecDeque<(u64, String, u64, Result<Vec<WikilinkResult>, WikilinkError>)>>>;

/// The canonical link kind and id. Labels and row positions can change independently.
pub(crate) type ChoiceTarget = (String, String);

pub(crate) struct AutocompleteChoice {
    pub target: ChoiceTarget,
    pub title: String,
    pub backend: Option<(usize, String)>,
    pub matched_alias: Option<String>,
    pub resolved_note: bool,
}

fn backend_kind(content_type: &str) -> &str {
    match content_type {
        "document" | "note" => "note",
        other => other,
    }
}

struct ChoicePin {
    generation: u64,
    backend_index: usize,
    target: ChoiceTarget,
}

/// The async runtime bridge for autocomplete searches. Owns the backend transport, the tokio handle,
/// the workspace id, and the delivery cell. The editor calls [`Self::maybe_search`] each frame (which
/// debounces) and [`Self::drain`] at frame top (which applies a non-stale result).
pub struct AutocompleteRuntime {
    /// The workspace whose blocks autocomplete searches.
    pub workspace_id: String,
    /// The backend transport (production reqwest; tests: a counted mock).
    pub backend: Arc<dyn WikilinkBackend>,
    /// The tokio handle searches spawn onto (`None` in a headless unit test that drives the state
    /// directly).
    pub runtime: Option<tokio::runtime::Handle>,
    /// The delivery cell the spawned search writes its (generation-tagged) result into.
    cell: SearchDeliveryCell,
    /// Workspace epoch stamped onto every delivery.
    context_generation: u64,
    /// True after a workspace switch until the popup is reset for a fresh debounced search.
    reset_popup: bool,
    choice: Option<ChoicePin>,
}

impl AutocompleteRuntime {
    /// Build a runtime over `backend` for `workspace_id`, spawning onto `runtime` (pass `None` for a
    /// headless test that applies results directly).
    pub fn new(
        workspace_id: impl Into<String>,
        backend: Arc<dyn WikilinkBackend>,
        runtime: Option<tokio::runtime::Handle>,
    ) -> Self {
        Self {
            workspace_id: workspace_id.into(),
            backend,
            runtime,
            cell: Arc::new(Mutex::new(VecDeque::new())),
            context_generation: 0,
            reset_popup: false,
            choice: None,
        }
    }

    /// A reopened or relocated trigger can have the same query generation as its
    /// predecessor. Reject both queued and in-flight work stamped with the old epoch.
    pub(crate) fn begin_popup(&mut self) {
        self.context_generation = self.context_generation.wrapping_add(1);
        self.choice = None;
    }

    pub(crate) fn popup_epoch(&self) -> u64 {
        self.context_generation
    }

    pub(crate) fn reset_pending(&self) -> bool {
        self.reset_popup
    }

    fn reconcile_index(choice: &mut Option<ChoicePin>, ac: &AutocompleteState) {
        // An explicit backend selection or a new query supersedes the merged highlight.
        if choice.as_ref().is_some_and(|pin| {
            pin.generation != ac.generation || pin.backend_index != ac.selected
        }) {
            *choice = None;
        }
    }

    /// Backend order wins. Merge alias evidence without changing the backend routing key.
    pub(crate) fn choices(&mut self, ac: &mut AutocompleteState, index: &ResolverIndex) -> Vec<AutocompleteChoice> {
        let mut rows = Vec::new();
        let mut positions = HashMap::new();
        if let SearchPhase::Ready(results) = &ac.phase {
            for (i, result) in results.iter().enumerate() {
                if positions.contains_key(&result.block_id) {
                    continue;
                }
                positions.insert(result.block_id.clone(), rows.len());
                rows.push(AutocompleteChoice {
                    target: (backend_kind(&result.content_type).to_owned(), result.block_id.clone()),
                    title: result.title.clone(),
                    backend: Some((i, result.content_type.clone())),
                    matched_alias: None,
                    resolved_note: false,
                });
            }
        }
        for candidate in candidates_for_query(index, &ac.query) {
            if let Some(&i) = positions.get(&candidate.document_id) {
                let row = &mut rows[i];
                if row.target.0 == "note" {
                    row.title = candidate.display_title;
                    row.matched_alias = candidate.matched_alias;
                    row.resolved_note = true;
                }
                continue;
            }
            rows.push(AutocompleteChoice {
                target: ("note".to_owned(), candidate.document_id),
                title: candidate.display_title,
                backend: None,
                matched_alias: candidate.matched_alias,
                resolved_note: true,
            });
        }
        Self::reconcile_index(&mut self.choice, ac);
        if self.choice.is_none() {
            let initial = ac.selected_result()
                .and_then(|result| positions.get(&result.block_id))
                .and_then(|&i| rows.get(i))
                .or_else(|| rows.first());
            if let Some(row) = initial {
                self.pick_choice(ac, row);
            }
        } else if let Some(row) = self.selected_choice(&rows) {
            self.pick_choice(ac, row);
        }
        // A missing target has no highlight. Keep its identity until it returns or
        // the operator explicitly picks another row.
        rows
    }

    pub(crate) fn selected_choice<'a>(&self, rows: &'a [AutocompleteChoice]) -> Option<&'a AutocompleteChoice> {
        let pin = self.choice.as_ref()?;
        rows.iter().find(|row| row.target == pin.target)
    }

    pub(crate) fn move_choice(&mut self, ac: &mut AutocompleteState, rows: &[AutocompleteChoice], down: bool) {
        let Some(last) = rows.len().checked_sub(1) else { return };
        let current = self.choice.as_ref()
            .and_then(|pin| rows.iter().position(|row| row.target == pin.target));
        let index = match (current, down) {
            (None, true) => 0,
            (None, false) => last,
            (Some(i), true) => (i + 1).min(last),
            (Some(i), false) => i.saturating_sub(1),
        };
        self.pick_choice(ac, &rows[index]);
    }

    pub(crate) fn pick_choice(&mut self, ac: &mut AutocompleteState, row: &AutocompleteChoice) {
        // Never put a projected alias ordinal into the public backend index.
        if let Some((i, _)) = &row.backend {
            ac.selected = *i;
        }
        self.choice = Some(ChoicePin {
            generation: ac.generation,
            backend_index: ac.selected,
            target: row.target.clone(),
        });
    }

    /// Atomically switch autocomplete workspace. Old deliveries are rejected by the context stamp;
    /// an open popup is reset on the next drain so it cannot remain Loading forever.
    pub fn set_workspace(&mut self, workspace_id: impl Into<String>) {
        let workspace_id = workspace_id.into();
        if workspace_id == self.workspace_id {
            return;
        }
        self.reset_context(workspace_id);
    }

    /// Reset the autocomplete context after either a workspace or document switch. Search rows are
    /// workspace-scoped, but the live popup belongs to the originating document and must not survive
    /// a same-workspace document navigation.
    pub fn reset_context(&mut self, workspace_id: impl Into<String>) {
        let workspace_id = workspace_id.into();
        self.workspace_id = workspace_id;
        self.begin_popup();
        self.reset_popup = true;
    }

    /// Drop delivery ownership when the authenticated connection or backend changes.
    pub fn invalidate_context(&mut self) {
        self.reset_context(self.workspace_id.clone());
        self.cell = Arc::new(Mutex::new(VecDeque::new()));
    }

    /// If the popup's debounce has elapsed (MC-002) and no search is in flight for the current query,
    /// mark the phase `Loading` and spawn the search for the current `(generation, query)`. A no-op
    /// when there is no runtime (headless test path drives the state directly). `now` is injected for
    /// deterministic debounce testing.
    pub fn maybe_search(&self, state: &mut AutocompleteState, now: Instant) {
        if !state.should_search(now) {
            return;
        }
        // Mark Loading so the same query is not re-issued every frame while in flight.
        state.phase = SearchPhase::Loading;
        let generation = state.generation;
        let query = state.query.clone();

        let Some(runtime) = self.runtime.clone() else {
            return; // headless: the test seeds the result via apply_delivery / drain.
        };
        let backend = Arc::clone(&self.backend);
        let cell = Arc::clone(&self.cell);
        let workspace_id = self.workspace_id.clone();
        let context_generation = self.context_generation;
        runtime.spawn(async move {
            let result = backend
                .search(&workspace_id, &query, AUTOCOMPLETE_LIMIT)
                .await;
            if let Ok(mut slot) = cell.lock() {
                slot.push_back((context_generation, workspace_id, generation, result));
            }
        });
    }

    /// Drain a delivered search result into the popup state — but ONLY when its generation still
    /// matches the live query (MC-004 cancellation: a stale result for an older query is dropped).
    /// Returns true when a result was applied (so the caller can request a repaint). A no-op when the
    /// popup has closed (`state` is `None`).
    pub fn drain(&mut self, state: &mut Option<AutocompleteState>) -> bool {
        let mut applied = false;
        if self.reset_popup {
            self.reset_popup = false;
            if let Some(st) = state.as_mut() {
                st.generation = st.generation.wrapping_add(1);
                st.phase = SearchPhase::Idle;
                st.selected = 0;
                st.last_change = Some(Instant::now());
                applied = true;
            }
        }
        let Ok(mut slot) = self.cell.lock() else {
            return applied;
        };
        while let Some((context_generation, workspace_id, generation, result)) = slot.pop_front() {
            if context_generation != self.context_generation || workspace_id != self.workspace_id {
                continue;
            }
            let Some(st) = state.as_mut() else {
                continue; // popup closed before the result landed -> drop it.
            };
            if generation != st.generation {
                continue; // superseded query -> drop.
            }
            // The delivery's own clamp is not an explicit selection change.
            Self::reconcile_index(&mut self.choice, st);
            st.phase = match result {
                Ok(rows) => SearchPhase::Ready(rows),
                Err(e) => SearchPhase::Err(e),
            };
            if let SearchPhase::Ready(rows) = &st.phase {
                if st.selected >= rows.len() {
                    st.selected = rows.len().saturating_sub(1);
                    if let Some(pin) = &mut self.choice {
                        pin.backend_index = st.selected;
                    }
                }
            }
            applied = true;
        }
        applied
    }

}

// ════════════════════════════════════════════════════════════════════════════════════════════════
// WP-KERNEL-012 MT-057: ALIAS-AWARE candidate provider.
//
// This feeds the EXISTING MT-015 autocomplete dropdown widget — it does NOT build a second dropdown.
// While the operator types `[[query`, the dropdown calls [`candidates_for_query`] to fuzzy-match the
// query against BOTH document titles AND declared aliases (from the [`ResolverIndex`]), dedupe by
// document_id (the higher score wins; `matched_alias` is set only when the WINNING match was an
// alias), and sort by score descending so the best match is the default selection.
// ════════════════════════════════════════════════════════════════════════════════════════════════

/// One alias-aware autocomplete candidate the dropdown renders. When `matched_alias` is `Some`, the
/// row renders a secondary label (e.g. `Project Atlas — alias: "atlas"`) so the operator sees WHY the
/// candidate matched; selecting it inserts a link resolving to `document_id`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WikilinkCandidate {
    /// The document the candidate resolves to (the link target on selection).
    pub document_id: String,
    /// The document's original-case display title (the primary label).
    pub display_title: String,
    /// The alias (original case) that produced the WINNING match, or `None` when the title matched.
    /// Drives the dropdown's `— alias: "…"` secondary label (AC-005).
    pub matched_alias: Option<String>,
    /// The match score (higher is better). Used to dedupe (keep the higher) and to sort the list.
    pub score: i64,
}

/// Score a `query` (already normalized) against a normalized `candidate` string. A subsequence /
/// prefix / contains heuristic, NOT a full edit distance — the dropdown only needs a stable RANKING,
/// and a heavyweight fuzzy crate would be a new dependency for a small ranking job. Returns `None`
/// when the query does not match at all (so a non-matching title/alias is excluded). Higher scores:
///
/// - exact equality -> 1000
/// - candidate starts_with q -> 500 + a short-candidate bonus (a tight prefix ranks above a long one)
/// - candidate contains q -> 200 + bonus
/// - q is a subsequence of cand -> 50 + bonus
///
/// An empty query matches everything with a low base score (the dropdown shows the index
/// alphabetically when nothing is typed yet).
fn fuzzy_score(query: &str, candidate: &str) -> Option<i64> {
    if query.is_empty() {
        // Empty query: everything matches with a tiny base score (length-penalized so shorter titles
        // rank first), so the dropdown lists the index before the operator types.
        return Some(10 - (candidate.len() as i64).min(9));
    }
    if candidate == query {
        return Some(1000);
    }
    let len_bonus = (40 - (candidate.len() as i64).min(40)).max(0); // shorter candidate -> higher
    if candidate.starts_with(query) {
        return Some(500 + len_bonus);
    }
    if candidate.contains(query) {
        return Some(200 + len_bonus);
    }
    if is_subsequence(query, candidate) {
        return Some(50 + len_bonus);
    }
    None
}

/// True when every char of `needle` appears in `haystack` in order (a classic subsequence test — the
/// "fzf-style" loose match). Both are expected pre-normalized (lower-cased).
fn is_subsequence(needle: &str, haystack: &str) -> bool {
    let mut hay = haystack.chars();
    'outer: for nc in needle.chars() {
        for hc in hay.by_ref() {
            if hc == nc {
                continue 'outer;
            }
        }
        return false;
    }
    true
}

/// Build the alias-aware candidate list for `query` against `index` (WP-KERNEL-012 MT-057). For each
/// document, the title AND every alias are scored against the normalized query; the BEST score per
/// document wins, and `matched_alias` is set ONLY when the winning match was an alias (so a document
/// matched by BOTH title and alias renders once, as a title match, never duplicated — the dedupe
/// contract / impl note 3). The result is sorted by score descending, then by display title (stable
/// tiebreak), so the dropdown's first row is the best match.
///
/// This is the data path the EXISTING MT-015 dropdown consumes; it does not render anything itself.
pub fn candidates_for_query(index: &ResolverIndex, query: &str) -> Vec<WikilinkCandidate> {
    let nq = normalize_target(query);
    // Best (score, matched_alias) per document_id.
    let mut best: HashMap<String, (i64, Option<String>, String)> = HashMap::new();

    for doc in index.documents() {
        // Title match (matched_alias = None).
        if let Some(score) = fuzzy_score(&nq, &normalize_target(&doc.display_title)) {
            consider(&mut best, &doc.document_id, score, None, &doc.display_title);
        }
        // Alias matches (matched_alias = the original-case alias).
        for alias in &doc.aliases {
            if let Some(score) = fuzzy_score(&nq, &normalize_target(alias)) {
                consider(
                    &mut best,
                    &doc.document_id,
                    score,
                    Some(alias.clone()),
                    &doc.display_title,
                );
            }
        }
    }

    let mut out: Vec<WikilinkCandidate> = best
        .into_iter()
        .map(
            |(document_id, (score, matched_alias, display_title))| WikilinkCandidate {
                document_id,
                display_title,
                matched_alias,
                score,
            },
        )
        .collect();
    // Sort by score desc, then display title asc (stable, deterministic ordering).
    out.sort_by(|a, b| {
        b.score
            .cmp(&a.score)
            .then_with(|| a.display_title.cmp(&b.display_title))
            .then_with(|| a.document_id.cmp(&b.document_id))
    });
    out
}

/// Keep the higher-scoring match for a document (the dedupe-by-document_id rule). On a tie, a TITLE
/// match (matched_alias = None) is preferred over an alias match, so a document that matches by both
/// renders as a title match (impl note 3 — the dedupe prefers the canonical title presentation).
fn consider(
    best: &mut HashMap<String, (i64, Option<String>, String)>,
    document_id: &str,
    score: i64,
    matched_alias: Option<String>,
    display_title: &str,
) {
    match best.get(document_id) {
        Some((existing_score, existing_alias, _)) => {
            let replace = score > *existing_score
                // On an equal score, prefer the TITLE match (existing alias-only loses to a new title).
                || (score == *existing_score && matched_alias.is_none() && existing_alias.is_some());
            if replace {
                best.insert(
                    document_id.to_owned(),
                    (score, matched_alias, display_title.to_owned()),
                );
            }
        }
        None => {
            best.insert(
                document_id.to_owned(),
                (score, matched_alias, display_title.to_owned()),
            );
        }
    }
}
