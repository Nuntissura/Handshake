//! Document-wide find/replace for the native rich-text editor (WP-KERNEL-012 MT-018).
//!
//! Rebuilds, as native Rust, the React `FindReplacePanel.tsx` + `find_replace.ts` find/replace over
//! the whole rich document — prose runs AND embedded `code_block` text — with VS Code-class parity.
//! The panel opens via Ctrl+F (find-only) or Ctrl+H (find + replace), floats over the content as a
//! non-focus-stealing `egui::Window`, highlights every match in real time, and replaces one or all
//! matches as a SINGLE undoable transaction.
//!
//! ## Module layout (REUSE, never fork)
//!
//! - [`scanner`] — the pure-CPU tree walk: [`FindQuery`] / [`FindScanResult`] / [`FindMatch`] +
//!   [`scanner::scan`]. Per-leaf char ranges (the address a replace step uses), `MAX_MATCHES` cap,
//!   whole-word post-filter, literal-vs-regex, typed invalid-regex error. Ports `find_replace.ts`.
//! - [`panel`] — the floating egui panel widget (find input, option toggles, count, prev/next,
//!   replace input + Replace/Replace All, close), with the contract AccessKit ids. Ports
//!   `FindReplacePanel.tsx`. Returns a typed [`panel::PanelOutcome`] the host applies.
//! - [`highlight_layer`] — paints the match-highlight rects over the rendered content via the SAME
//!   epaint [`egui::Galley`] `pos_from_cursor` mechanism MT-015's chip painting uses (NOT cosmic-text,
//!   per the KERNEL_BUILDER gate). Current match: accent ~60% opacity; others ~25%.
//!
//! ## Replace = undoable text Steps (KERNEL_BUILDER gate)
//!
//! A replace targets a [`scanner::FindMatch`]'s `(node_path, char_start..char_end)` rope range via the
//! MT-011 [`Step::DeleteText`] + [`Step::InsertText`] pair — these are proper undoable steps (this is
//! TEXT replace; inline-atom inserts are ALSO undoable now via the MT-020 `Step::InsertInlineChild`
//! rewire). [`replace_one`] issues ONE atomic
//! [`Transaction`] (single Ctrl+Z) then the caller advances; [`replace_all`] issues ONE Transaction
//! with all step pairs sorted DESCENDING by `(node_path, char_start)` so earlier positions do not
//! drift as later replacements shorten/lengthen the rope (MC-001).
//!
//! ## State + lifecycle
//!
//! [`FindReplaceState`] lives on `RichEditorState.find_replace` (`Some` while the panel is open). It
//! owns the query, the current scan result, the active match index, and the replacement text. The
//! widget recomputes the scan on every document change while open and clears it on Escape / close
//! (mirroring the React "recompute on every document change" + "clear highlights on close").

pub mod highlight_layer;
pub mod panel;
pub mod scanner;

use egui::accesskit;

use crate::rich_editor::document_model::history::UndoManager;
use crate::rich_editor::document_model::node::BlockNode;
use crate::rich_editor::document_model::position::DocPosition;
use crate::rich_editor::document_model::selection::Selection;
use crate::rich_editor::document_model::transform::{
    apply_transaction, ActorKind, Step, Transaction,
};

use scanner::{scan, FindMatch, FindQuery, FindScanResult};

// ── AccessKit stable ids (the MT-018 contract id set) ──────────────────────────────────────────
//
// Every interactive node in the panel carries one of these stable author_ids so an out-of-process
// swarm agent (HBR-SWARM) can drive find/replace by a stable key. The strings are EXACTLY the
// contract names (find-panel, find-input, replace-input, find-count, find-next, find-prev,
// find-toggle-case, find-toggle-word, find-toggle-regex, find-error, replace-one, replace-all,
// find-close).

/// The panel container author_id (`find-panel`).
pub const FIND_PANEL_AUTHOR_ID: &str = "find-panel";
/// The find text-input author_id (`find-input`).
pub const FIND_INPUT_AUTHOR_ID: &str = "find-input";
/// The replace text-input author_id (`replace-input`, only present in replace mode).
pub const REPLACE_INPUT_AUTHOR_ID: &str = "replace-input";
/// The match-count label author_id (`find-count`).
pub const FIND_COUNT_AUTHOR_ID: &str = "find-count";
/// The next-match button author_id (`find-next`).
pub const FIND_NEXT_AUTHOR_ID: &str = "find-next";
/// The previous-match button author_id (`find-prev`).
pub const FIND_PREV_AUTHOR_ID: &str = "find-prev";
/// The case-sensitivity toggle author_id (`find-toggle-case`).
pub const FIND_TOGGLE_CASE_AUTHOR_ID: &str = "find-toggle-case";
/// The whole-word toggle author_id (`find-toggle-word`).
pub const FIND_TOGGLE_WORD_AUTHOR_ID: &str = "find-toggle-word";
/// The regex toggle author_id (`find-toggle-regex`).
pub const FIND_TOGGLE_REGEX_AUTHOR_ID: &str = "find-toggle-regex";
/// The inline regex-error text author_id (`find-error`, role=alert).
pub const FIND_ERROR_AUTHOR_ID: &str = "find-error";
/// The replace-one button author_id (`replace-one`).
pub const REPLACE_ONE_AUTHOR_ID: &str = "replace-one";
/// The replace-all button author_id (`replace-all`).
pub const REPLACE_ALL_AUTHOR_ID: &str = "replace-all";
/// The close button author_id (`find-close`).
pub const FIND_CLOSE_AUTHOR_ID: &str = "find-close";

/// The AccessKit role of the panel container. The MT scope frames the panel as a search surface;
/// accesskit 0.21.1 exposes `Role::SearchInput` for a search container, but to keep the role
/// field-correct as a generic grouping container (the panel holds two inputs + buttons, it is not
/// itself a single text input) we use `Role::Group` — the nearest correct container role
/// (ACCESSKIT VARIANT impl note: field-correct nearest role). The find/replace INPUTS carry the
/// text-input role below.
pub const FIND_PANEL_ROLE: accesskit::Role = accesskit::Role::Group;

/// The AccessKit role of the find/replace text inputs (`Role::TextInput`).
pub const FIND_INPUT_ROLE: accesskit::Role = accesskit::Role::TextInput;

/// The AccessKit role of the inline regex-error text. The React panel marks it `role="alert"`;
/// accesskit 0.21.1's nearest is `Role::Label` with a live-region semantics — we use `Role::Label`
/// (the field-correct nearest variant) so the error text is a labeled, readable node.
pub const FIND_ERROR_ROLE: accesskit::Role = accesskit::Role::Label;

/// The live state of an open find/replace panel, stored on `RichEditorState.find_replace`
/// (`Some` while the panel is open).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FindReplaceState {
    /// Whether the replace row is shown (Ctrl+H -> `true`; Ctrl+F -> `false`).
    pub with_replace: bool,
    /// The current query (pattern + the three option toggles).
    pub query: FindQuery,
    /// The replacement text typed into the replace input (empty in find-only mode).
    pub replacement: String,
    /// The most recent scan result (recomputed on open, on every query change, and on every
    /// document change while open). Owned here so the highlight layer + count read one source.
    pub scan: FindScanResult,
    /// The active match index into `scan.matches`, or `None` when there is no active match yet
    /// (freshly opened, before the first Enter / next). Mirrors the React `activeIndex = -1`.
    pub active: Option<usize>,
    /// Set on open so the widget focuses the find input EXACTLY ONCE (it must not steal focus on
    /// every frame — HBR-QUIET). Cleared by the panel after the first focus request.
    pub focus_find_input: bool,
}

impl FindReplaceState {
    /// Open a fresh panel. `with_replace` selects find-only (Ctrl+F) vs. find+replace (Ctrl+H). The
    /// query starts empty, no active match, and the one-shot focus flag set.
    pub fn open(with_replace: bool) -> Self {
        Self {
            with_replace,
            query: FindQuery::default(),
            replacement: String::new(),
            scan: FindScanResult::empty(),
            active: None,
            focus_find_input: true,
        }
    }

    /// Recompute the scan from the current query against `doc`, clamping the active index into the
    /// new match set (shrinking matches must not leave `active` dangling — mirrors the React
    /// `safeIndex` clamp). Called on open, on every query change, and after every document mutation
    /// while the panel is open.
    pub fn rescan(&mut self, doc: &BlockNode) {
        self.scan = scan(doc, &self.query);
        self.active = clamp_active(self.active, self.scan.len());
    }

    /// Advance to the next match (wrapping), setting `active`. When there is no active match yet,
    /// the first match becomes active. A no-op (leaves `active` `None`) when there are no matches.
    pub fn select_next(&mut self) {
        let n = self.scan.len();
        if n == 0 {
            self.active = None;
            return;
        }
        self.active = Some(match self.active {
            Some(i) => (i + 1) % n,
            None => 0,
        });
    }

    /// Move to the previous match (wrapping), setting `active`. When there is no active match yet,
    /// the LAST match becomes active. A no-op when there are no matches.
    pub fn select_prev(&mut self) {
        let n = self.scan.len();
        if n == 0 {
            self.active = None;
            return;
        }
        self.active = Some(match self.active {
            Some(0) | None => n - 1,
            Some(i) => i - 1,
        });
    }

    /// The match-count display string: `""` when the query is empty, `No matches` when the query is
    /// non-empty but matches nothing, `{active+1} of {total}` when an active match exists, else
    /// `{total} matches`; a truncated scan appends a `+`. Mirrors the React `countLabel`.
    pub fn count_label(&self) -> String {
        if self.query.is_empty() {
            return String::new();
        }
        let n = self.scan.len();
        if n == 0 {
            return "No matches".to_owned();
        }
        let plus = if self.scan.truncated { "+" } else { "" };
        match self.active {
            Some(i) => format!("{} of {}{}", i + 1, n, plus),
            None => format!("{} matches{}", n, plus),
        }
    }
}

/// Clamp an active match index into a match set of size `n`: `None` (or any index) collapses to
/// `None` when there are no matches; otherwise an out-of-range index clamps to the last match.
fn clamp_active(active: Option<usize>, n: usize) -> Option<usize> {
    if n == 0 {
        return None;
    }
    active.map(|i| i.min(n - 1))
}

/// The actor id stamped onto find/replace transactions (provenance for the event ledger / undo).
const FIND_REPLACE_ACTOR: &str = "find-replace";

/// Replace the SINGLE match `m` with `replacement`, as ONE atomic [`Transaction`] (a single Ctrl+Z
/// undoes it). The match's `(node_path, char_start..char_end)` rope range is deleted and the
/// replacement inserted in one transaction. On success the receipt is pushed onto `undo`, the caret
/// is placed just after the inserted text, and `true` is returned; a step that fails to apply (a
/// stale match against a since-mutated doc) leaves the doc unchanged and returns `false`.
pub fn replace_one(
    doc: &mut BlockNode,
    undo: &mut UndoManager,
    selection: &mut Selection,
    m: &FindMatch,
    replacement: &str,
) -> bool {
    let tx = Transaction::new(
        replace_steps(m, replacement),
        ActorKind::Operator,
        FIND_REPLACE_ACTOR,
    );
    match apply_transaction(doc, tx) {
        Ok(receipt) => {
            undo.push(receipt);
            // Caret just after the inserted replacement, so a subsequent "next" advances past it.
            let caret = m.char_start + replacement.chars().count();
            *selection = Selection::caret(DocPosition::new(m.node_path.clone(), caret));
            true
        }
        Err(_) => false,
    }
}

/// Replace EVERY match in `matches` with `replacement`, as ONE [`Transaction`] (a single Ctrl+Z
/// undoes them all). The matches are sorted DESCENDING by `(node_path, char_start)` so each
/// delete/insert pair targets a rope position that earlier (higher) replacements have not yet
/// shifted — the MC-001 invariant. Returns the number of matches replaced (0 when there are none or
/// the transaction failed, leaving the doc unchanged).
pub fn replace_all(
    doc: &mut BlockNode,
    undo: &mut UndoManager,
    selection: &mut Selection,
    matches: &[FindMatch],
    replacement: &str,
) -> usize {
    if matches.is_empty() {
        return 0;
    }
    // Sort a copy DESCENDING by (node_path, char_start). Descending char order within a leaf keeps
    // earlier match offsets valid as a later (higher-offset) match is replaced; descending node_path
    // order is a stable total order across leaves (the per-leaf ranges are independent, but a single
    // consistent ordering makes the step sequence deterministic and the inverse well-defined).
    let mut ordered: Vec<&FindMatch> = matches.iter().collect();
    ordered.sort_by(|a, b| {
        b.node_path
            .cmp(&a.node_path)
            .then(b.char_start.cmp(&a.char_start))
    });

    let mut steps: Vec<Step> = Vec::with_capacity(ordered.len() * 2);
    for m in &ordered {
        steps.extend(replace_steps(m, replacement));
    }
    let count = ordered.len();
    let tx = Transaction::new(steps, ActorKind::Operator, FIND_REPLACE_ACTOR);
    match apply_transaction(doc, tx) {
        Ok(receipt) => {
            undo.push(receipt);
            // Place the caret at the start of the first (document-order) match's replacement so the
            // selection lands somewhere sensible after a bulk replace (no jump to 0). The first
            // match in DOCUMENT order is the last in our descending `ordered`.
            if let Some(first_doc_order) = ordered.last() {
                let caret = first_doc_order.char_start + replacement.chars().count();
                *selection =
                    Selection::caret(DocPosition::new(first_doc_order.node_path.clone(), caret));
            }
            count
        }
        Err(_) => 0,
    }
}

/// The `DeleteText` + `InsertText` step pair that replaces one match's rope range with
/// `replacement`. Delete then insert at the same start offset, so the net effect is an in-place
/// replace; the transform layer captures the inverse of each step so undo restores the original.
fn replace_steps(m: &FindMatch, replacement: &str) -> Vec<Step> {
    vec![
        Step::DeleteText {
            path: m.node_path.clone(),
            start: m.char_start,
            end: m.char_end,
        },
        Step::InsertText {
            path: m.node_path.clone(),
            char_offset: m.char_start,
            text: replacement.to_owned(),
        },
    ]
}
