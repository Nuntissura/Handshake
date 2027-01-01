//! Unified undo scope (WP-KERNEL-012 MT-035, cluster E5 — melt-together).
//!
//! ## What this is (the ONE undo-scope policy across all editor panes)
//!
//! [`UnifiedUndoScope`] is the in-memory, session-scoped undo authority every editor surface (code,
//! rich-text, graph, canvas, stage) shares through the MT-031 [`crate::interop::InteractionBus`]. It
//! encodes Handshake's five undo policies so the four panes behave like ONE tool rather than four
//! editors with ad-hoc per-pane undo:
//!
//! - **POLICY-1 (local-first):** Ctrl+Z in a focused pane undoes the most recent action of the document
//!   IN THAT PANE, not the most recent action globally (the VS Code / Obsidian model). Each document has
//!   one [`PaneUndoRing`], however many panes show it; a pane reaches the ring of the document it shows,
//!   so a document no pane shows cannot be undone.
//! - **POLICY-2 (cross-pane ring):** an action that touches multiple panes atomically
//!   (embed-from-atelier, route-to-stage, canvas placement) is pushed to the ONE
//!   [`CrossPaneUndoRing`]; the dedicated `undo-cross-pane` command (Ctrl+Shift+Z) undoes the most
//!   recent cross-pane action.
//! - **POLICY-3 (session-scoped, NEVER persisted):** the whole scope is in-memory only. It deliberately
//!   does NOT derive or implement `Serialize`/`Deserialize` — a `#[derive(Serialize)]` here would be an
//!   AC-3 FAILURE. On app restart the scope is empty; there is nothing on disk to reload.
//! - **POLICY-4 (canvas compensating undo):** a canvas placement create/move calls the backend
//!   immediately, so its undo is a COMPENSATING backend call (delete/re-place via the MT-026
//!   `/loom/canvas` placement routes). That work is async, so an [`UndoAction`] may carry an
//!   [`UndoAction::undo_async_fn`] the bus dispatches onto the tokio runtime; the snapshot of the
//!   previous placement is captured AT ACTION-CREATE TIME, not at undo-invoke time (RISK-2 / MC-2).
//! - **POLICY-5 (caps):** a [`PaneUndoRing`] is capped at [`PANE_RING_CAP`] (200); the
//!   [`CrossPaneUndoRing`] at [`CROSS_PANE_RING_CAP`] (50). Pushing past the cap silently drops the
//!   OLDEST entry so an hour of editing without a save cannot OOM the stack.
//!
//! ## Weak back-references (RISK-3 / MC-3 — no retain cycle)
//!
//! An [`UndoAction`]'s closures restore pane state (a rope snapshot, a document tree snapshot, a
//! placement list). That pane state is ALSO held by the host / bus, so a closure capturing a strong
//! `Arc` to it would form a retain cycle (the bus holds the action which holds the pane which is held by
//! the bus). The closures therefore capture `std::sync::Weak<...>` back-references and
//! [`Weak::upgrade`] only during invocation, skipping silently (returning an `ok=false`
//! [`UndoResult`]) when the pane has been dropped. This module does not force that — it accepts any
//! `Fn` closure — but the pane adapters that build [`UndoAction`]s use the `Weak` pattern, and the
//! [`UndoResult::pane_dropped`] helper is the canonical "pane gone" result.
//!
//! ## NOT CRDT undo
//!
//! This is the in-memory UI-layer undo for immediate local feedback only. CRDT-based collaborative
//! undo is handled by the CRDT backend (MT-038 / MT-039); this stack never touches CRDT state.

use std::collections::{HashMap, VecDeque};
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use crate::pane_registry::PaneId;

/// Maximum operations retained per pane local ring (POLICY-5 contract: 200). Pushing past it drops the
/// oldest entry.
pub const PANE_RING_CAP: usize = 200;

/// Maximum operations retained in the cross-pane ring (POLICY-5 contract: 50). Pushing past it drops the
/// oldest entry.
pub const CROSS_PANE_RING_CAP: usize = 50;

/// The outcome of invoking an undo or redo closure. Returned (not panicked) so a stale snapshot, a
/// dropped pane, or a failed compensating backend call degrades to a recorded error the bus can log to
/// the Flight Recorder (MT-036) rather than aborting the egui frame.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UndoResult {
    /// True when the undo/redo applied cleanly.
    pub ok: bool,
    /// A human/agent-readable error when `ok` is false (e.g. "pane dropped", a buffer error, a
    /// compensating-call failure message). `None` on success.
    pub error: Option<String>,
}

impl UndoResult {
    /// A successful undo/redo.
    pub fn ok() -> Self {
        Self {
            ok: true,
            error: None,
        }
    }

    /// A failed undo/redo carrying a reason.
    pub fn err(reason: impl Into<String>) -> Self {
        Self {
            ok: false,
            error: Some(reason.into()),
        }
    }

    /// The canonical result when the back-referenced pane state was dropped before the undo fired
    /// (RISK-3 / MC-3): a benign no-op failure, never a panic.
    pub fn pane_dropped() -> Self {
        Self::err("pane state dropped before undo invocation (Weak upgrade failed)")
    }

    /// True when the canvas compensating call (or any async undo) is still in flight; the bus treats
    /// this as "dispatched, awaiting completion" rather than a hard failure.
    pub fn dispatched_async() -> Self {
        Self {
            ok: true,
            error: None,
        }
    }
}

/// A synchronous undo/redo closure (rope/doc-tree snapshot restore). `Send + Sync` so the whole scope
/// (held in the `Arc<Mutex<InteractionBus>>`) stays `Send + Sync` for egui's data store.
pub type UndoFn = Arc<dyn Fn() -> UndoResult + Send + Sync>;

/// An asynchronous undo/redo closure (the canvas compensating backend call — POLICY-4). The bus
/// dispatches this onto the app's tokio runtime; it returns a boxed future so the trait object stays
/// `Send + Sync`-safe across the `Arc<Mutex<…>>` boundary.
pub type UndoAsyncFn =
    Arc<dyn Fn() -> Pin<Box<dyn Future<Output = UndoResult> + Send>> + Send + Sync>;

/// One reversible action recorded on a ring. The local-pane case uses the synchronous
/// [`UndoAction::undo_fn`] / [`UndoAction::redo_fn`]; the canvas-compensating case additionally carries
/// [`UndoAction::undo_async_fn`] (POLICY-4). The closures themselves capture `Weak` back-references to
/// pane state (RISK-3 / MC-3) — this struct stores them opaquely.
#[derive(Clone)]
pub struct UndoAction {
    /// Stable identity for an asynchronous compensating action. The shared bus uses this to keep the
    /// undo/redo ring transition provisional until the backend reports success or failure.
    pub async_action_id: Option<String>,
    /// A short human/agent-readable description (shown in the "Show Undo History" inspector — MC-5).
    pub description: String,
    /// The synchronous undo closure (restore the previous pane snapshot). Always present.
    pub undo_fn: UndoFn,
    /// The synchronous redo closure (re-apply the edit). Always present.
    pub redo_fn: UndoFn,
    /// The OPTIONAL async undo closure for a compensating backend call (canvas — POLICY-4). When
    /// `Some`, the bus dispatches it onto the tokio runtime instead of calling `undo_fn` synchronously.
    pub undo_async_fn: Option<UndoAsyncFn>,
    /// The OPTIONAL async redo closure (the compensating call's inverse — re-place on canvas).
    pub redo_async_fn: Option<UndoAsyncFn>,
}

impl std::fmt::Debug for UndoAction {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("UndoAction")
            .field("description", &self.description)
            .field("async_action_id", &self.async_action_id)
            .field("undo_fn", &"<fn>")
            .field("redo_fn", &"<fn>")
            .field(
                "undo_async_fn",
                &self.undo_async_fn.as_ref().map(|_| "<async fn>"),
            )
            .field(
                "redo_async_fn",
                &self.redo_async_fn.as_ref().map(|_| "<async fn>"),
            )
            .finish()
    }
}

impl UndoAction {
    /// Build a synchronous local-pane undo action (code / rich-text / graph). The closures restore /
    /// re-apply a snapshot; they should capture `Weak` back-refs to the pane state (RISK-3 / MC-3).
    pub fn sync(description: impl Into<String>, undo_fn: UndoFn, redo_fn: UndoFn) -> Self {
        Self {
            async_action_id: None,
            description: description.into(),
            undo_fn,
            redo_fn,
            undo_async_fn: None,
            redo_async_fn: None,
        }
    }

    /// Build a canvas-compensating undo action (POLICY-4). `undo_fn`/`redo_fn` remain the synchronous
    /// fallbacks (e.g. an in-memory placement-list mutation); `undo_async_fn`/`redo_async_fn` are the
    /// compensating backend calls the bus dispatches onto the tokio runtime. The previous-placement
    /// snapshot must be captured by the async closures AT CONSTRUCTION TIME (RISK-2 / MC-2).
    pub fn async_compensating(
        async_action_id: impl Into<String>,
        description: impl Into<String>,
        undo_fn: UndoFn,
        redo_fn: UndoFn,
        undo_async_fn: UndoAsyncFn,
        redo_async_fn: UndoAsyncFn,
    ) -> Self {
        Self {
            async_action_id: Some(async_action_id.into()),
            description: description.into(),
            undo_fn,
            redo_fn,
            undo_async_fn: Some(undo_async_fn),
            redo_async_fn: Some(redo_async_fn),
        }
    }

    /// True when this action's undo requires an async (compensating backend) dispatch (POLICY-4). The
    /// bus reads this to decide whether to call `undo_fn` synchronously or hand `undo_async_fn` to the
    /// runtime.
    pub fn is_async(&self) -> bool {
        self.undo_async_fn.is_some()
    }
}

/// A bounded per-pane undo ring (POLICY-1 local + POLICY-5 cap). Holds an undo stack and a redo stack;
/// pushing a fresh action clears the redo stack (the standard linear-history model — no redo branch).
#[derive(Debug, Clone)]
pub struct PaneUndoRing {
    /// The pane this ring belongs to (POLICY-1: the focused pane's ring is the one Ctrl+Z touches).
    pub pane_id: PaneId,
    /// Applied actions, oldest at the front. Length never exceeds `cap`.
    ring: VecDeque<UndoAction>,
    /// Undone actions available to redo, most-recently-undone at the back.
    redo_ring: VecDeque<UndoAction>,
    /// The cap; pushing past it drops the oldest entry (POLICY-5).
    cap: usize,
}

impl PaneUndoRing {
    /// A ring for `pane_id` with the default [`PANE_RING_CAP`].
    pub fn new(pane_id: PaneId) -> Self {
        Self::with_cap(pane_id, PANE_RING_CAP)
    }

    /// A ring with an explicit cap (a small cap is useful in focused tests). A cap of 0 is clamped to 1
    /// so at least one undo is always possible.
    pub fn with_cap(pane_id: PaneId, cap: usize) -> Self {
        Self {
            pane_id,
            ring: VecDeque::new(),
            redo_ring: VecDeque::new(),
            cap: cap.max(1),
        }
    }

    /// Push an applied action. The redo stack is cleared first (a fresh edit forks linear history). If
    /// the ring is at the cap, the OLDEST entry is dropped (POLICY-5).
    pub fn push(&mut self, action: UndoAction) {
        self.redo_ring.clear();
        self.ring.push_back(action);
        while self.ring.len() > self.cap {
            self.ring.pop_front();
        }
    }

    /// Pop the most recent action for undo (moving it to the redo stack). `None` when nothing to undo.
    /// The caller invokes the popped action's `undo_fn` / `undo_async_fn`.
    pub fn pop_undo(&mut self) -> Option<UndoAction> {
        let action = self.ring.pop_back()?;
        self.redo_ring.push_back(action.clone());
        Some(action)
    }

    pub fn peek_undo(&self) -> Option<&UndoAction> {
        self.ring.back()
    }

    /// Pop the most recently undone action for redo (moving it back to the undo stack). `None` when
    /// nothing to redo. The caller invokes the popped action's `redo_fn` / `redo_async_fn`.
    pub fn pop_redo(&mut self) -> Option<UndoAction> {
        let action = self.redo_ring.pop_back()?;
        self.ring.push_back(action.clone());
        Some(action)
    }

    pub fn peek_redo(&self) -> Option<&UndoAction> {
        self.redo_ring.back()
    }

    /// Replace the MOST RECENT undo entry in place (MT-035 typing-coalescing — RISK-1 / MC-1). Used by
    /// the rich-text 500ms batcher: rapid keystrokes within the window coalesce into the SAME tail entry
    /// (its `undo_fn` keeps restoring the batch-START snapshot; its `redo_fn` is swapped to re-apply the
    /// latest `after`), so N keystrokes produce ONE undo entry rather than N and never silently drop the
    /// in-between edits from history. Returns `true` when a tail entry existed and was replaced, `false`
    /// when the ring was empty (the caller should `push` a fresh entry instead). Does NOT touch the redo
    /// ring (a coalesced edit is still a fresh edit; the caller clears redo via `push` on the first entry
    /// of a batch).
    pub fn replace_tail(&mut self, action: UndoAction) -> bool {
        if self.ring.is_empty() {
            return false;
        }
        let last = self.ring.len() - 1;
        self.ring[last] = action;
        true
    }

    /// Number of actions available to undo (the local "Undo ({n})" indicator count — AC-6).
    pub fn undo_len(&self) -> usize {
        self.ring.len()
    }

    /// Number of actions available to redo.
    pub fn redo_len(&self) -> usize {
        self.redo_ring.len()
    }

    /// True when there is at least one action to undo.
    pub fn can_undo(&self) -> bool {
        !self.ring.is_empty()
    }

    /// True when there is at least one action to redo.
    pub fn can_redo(&self) -> bool {
        !self.redo_ring.is_empty()
    }

    /// The most recent `n` undo entries' descriptions, newest first (the "Show Undo History" inspector
    /// — MC-5).
    pub fn recent_descriptions(&self, n: usize) -> Vec<String> {
        self.ring
            .iter()
            .rev()
            .take(n)
            .map(|a| a.description.clone())
            .collect()
    }
}

/// The single bounded cross-pane undo ring (POLICY-2 + POLICY-5 cap). Same shape as [`PaneUndoRing`]
/// but pane-agnostic — it records actions that touch multiple panes atomically (embed-from-atelier,
/// route-to-stage, canvas placement). Undone via the dedicated `undo-cross-pane` command (Ctrl+Shift+Z).
#[derive(Debug, Clone, Default)]
pub struct CrossPaneUndoRing {
    ring: VecDeque<UndoAction>,
    redo_ring: VecDeque<UndoAction>,
    cap: usize,
}

impl CrossPaneUndoRing {
    /// A cross-pane ring with the default [`CROSS_PANE_RING_CAP`].
    pub fn new() -> Self {
        Self::with_cap(CROSS_PANE_RING_CAP)
    }

    /// A cross-pane ring with an explicit cap (clamped to >= 1).
    pub fn with_cap(cap: usize) -> Self {
        Self {
            ring: VecDeque::new(),
            redo_ring: VecDeque::new(),
            cap: cap.max(1),
        }
    }

    /// Push a cross-pane action (clears the redo stack; drops the oldest past the cap — POLICY-5).
    pub fn push(&mut self, action: UndoAction) {
        self.redo_ring.clear();
        self.ring.push_back(action);
        while self.ring.len() > self.cap {
            self.ring.pop_front();
        }
    }

    /// Pop the most recent cross-pane action for undo (moving it to the redo stack).
    pub fn pop_undo(&mut self) -> Option<UndoAction> {
        let action = self.ring.pop_back()?;
        self.redo_ring.push_back(action.clone());
        Some(action)
    }

    fn take_undo(&mut self) -> Option<UndoAction> {
        self.ring.pop_back()
    }

    fn commit_undo(&mut self, action: UndoAction) {
        self.redo_ring.push_back(action);
    }

    fn restore_undo(&mut self, action: UndoAction) {
        self.ring.push_back(action);
        while self.ring.len() > self.cap {
            self.ring.pop_front();
        }
    }

    pub fn peek_undo(&self) -> Option<&UndoAction> {
        self.ring.back()
    }

    /// Pop the most recently undone cross-pane action for redo.
    pub fn pop_redo(&mut self) -> Option<UndoAction> {
        let action = self.redo_ring.pop_back()?;
        self.ring.push_back(action.clone());
        Some(action)
    }

    fn take_redo(&mut self) -> Option<UndoAction> {
        self.redo_ring.pop_back()
    }

    fn commit_redo(&mut self, action: UndoAction) {
        self.ring.push_back(action);
        while self.ring.len() > self.cap {
            self.ring.pop_front();
        }
    }

    fn restore_redo(&mut self, action: UndoAction) {
        self.redo_ring.push_back(action);
    }

    pub fn peek_redo(&self) -> Option<&UndoAction> {
        self.redo_ring.back()
    }

    /// Number of cross-pane actions available to undo.
    pub fn undo_len(&self) -> usize {
        self.ring.len()
    }

    /// Number of cross-pane actions available to redo.
    pub fn redo_len(&self) -> usize {
        self.redo_ring.len()
    }

    /// True when there is at least one cross-pane action to undo.
    pub fn can_undo(&self) -> bool {
        !self.ring.is_empty()
    }

    /// True when there is at least one cross-pane action to redo.
    pub fn can_redo(&self) -> bool {
        !self.redo_ring.is_empty()
    }

    /// The most recent `n` cross-pane entries' descriptions, newest first (MC-5 inspector).
    pub fn recent_descriptions(&self, n: usize) -> Vec<String> {
        self.ring
            .iter()
            .rev()
            .take(n)
            .map(|a| a.description.clone())
            .collect()
    }
}

/// The one unified undo scope. Holds a [`PaneUndoRing`] per document plus the single
/// [`CrossPaneUndoRing`].
///
/// Editors push under the undo key of their document. The `pane_id` argument of the local methods is a
/// pane, which reaches the ring of the document it shows, or else a ring key used as it is.
///
/// POLICY-3 (session-scoped, NEVER persisted): this type deliberately does NOT derive or implement
/// `Serialize`/`Deserialize`. The AC-3 proof asserts a fresh scope is empty and that the type cannot be
/// serialized — adding a `#[derive(Serialize)]` here is a contract FAILURE.
#[derive(Debug, Default)]
pub struct UnifiedUndoScope {
    /// One bounded undo ring per document (POLICY-1 local-first).
    pane_rings: HashMap<PaneId, PaneUndoRing>,
    /// The undo key of the document each pane shows.
    shown: HashMap<PaneId, PaneId>,
    /// The single cross-pane ring (POLICY-2).
    cross_pane_ring: CrossPaneUndoRing,
    pending_cross_pane: HashMap<String, PendingCrossPaneAction>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AsyncUndoDirection {
    Undo,
    Redo,
}

/// Read-only identity for the one backend-touching cross-pane transition awaiting reconciliation.
/// This is session observation only; it deliberately carries no closures and is never persisted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingCrossPaneObservation {
    pub action_id: String,
    pub direction: AsyncUndoDirection,
    pub description: String,
}

#[derive(Debug, Clone)]
struct PendingCrossPaneAction {
    direction: AsyncUndoDirection,
    action: UndoAction,
}

impl UnifiedUndoScope {
    /// A fresh, empty scope (no pane rings, empty cross-pane ring). On app restart this is the only
    /// state that exists (POLICY-3).
    pub fn new() -> Self {
        Self {
            pane_rings: HashMap::new(),
            shown: HashMap::new(),
            cross_pane_ring: CrossPaneUndoRing::new(),
            pending_cross_pane: HashMap::new(),
        }
    }

    /// `pane_id` shows the document with the undo key `document`, or nothing that keeps a history.
    pub(crate) fn show_document(&mut self, pane_id: &PaneId, document: Option<PaneId>) {
        match document {
            Some(document) => self.shown.insert(pane_id.clone(), document),
            None => self.shown.remove(pane_id),
        };
    }

    fn ring_key<'a>(&'a self, pane_id: &'a PaneId) -> &'a PaneId {
        self.shown.get(pane_id).unwrap_or(pane_id)
    }

    fn ring(&self, pane_id: &PaneId) -> Option<&PaneUndoRing> {
        self.pane_rings.get(self.ring_key(pane_id))
    }

    fn ring_mut(&mut self, pane_id: &PaneId) -> Option<&mut PaneUndoRing> {
        let key = self.ring_key(pane_id).clone();
        self.pane_rings.get_mut(&key)
    }

    /// Push a local action onto the ring of `pane_id`, creating the ring on first use (POLICY-1).
    pub fn push_local(&mut self, pane_id: PaneId, action: UndoAction) {
        let key = self.ring_key(&pane_id).clone();
        self.pane_rings
            .entry(key.clone())
            .or_insert_with(|| PaneUndoRing::new(key))
            .push(action);
    }

    /// Drop the history of a document that was closed. Cross-pane actions stay.
    pub(crate) fn forget_document(&mut self, document: &PaneId) {
        self.pane_rings.remove(document);
    }

    /// Pop the most recent local action for `pane_id` for undo. `None` when the pane has no ring or
    /// nothing to undo. The CALLER invokes the returned action (so the bus can choose sync vs async
    /// dispatch). This is the local-first primitive (POLICY-1).
    pub fn pop_undo_local(&mut self, pane_id: &PaneId) -> Option<UndoAction> {
        self.ring_mut(pane_id)?.pop_undo()
    }

    pub fn local_undo_requires_runtime(&self, pane_id: &PaneId) -> bool {
        self.ring(pane_id)
            .and_then(PaneUndoRing::peek_undo)
            .map(|action| action.undo_async_fn.is_some())
            .unwrap_or(false)
    }

    /// Pop the most recently undone local action for `pane_id` for redo.
    pub fn pop_redo_local(&mut self, pane_id: &PaneId) -> Option<UndoAction> {
        self.ring_mut(pane_id)?.pop_redo()
    }

    pub fn local_redo_requires_runtime(&self, pane_id: &PaneId) -> bool {
        self.ring(pane_id)
            .and_then(PaneUndoRing::peek_redo)
            .map(|action| action.redo_async_fn.is_some())
            .unwrap_or(false)
    }

    /// Replace `pane_id`'s most recent local undo entry in place (MT-035 typing-coalescing — RISK-1 /
    /// MC-1). Returns `true` when a tail entry existed and was replaced, `false` when the pane has no
    /// ring or an empty ring (the caller then `push_local`s a fresh entry). See [`PaneUndoRing::replace_tail`].
    pub fn replace_local_tail(&mut self, pane_id: &PaneId, action: UndoAction) -> bool {
        match self.ring_mut(pane_id) {
            Some(ring) => ring.replace_tail(action),
            None => false,
        }
    }

    /// Push a cross-pane action onto the single cross-pane ring (POLICY-2).
    pub fn push_cross_pane(&mut self, action: UndoAction) {
        self.cross_pane_ring.push(action);
    }

    /// Pop the most recent cross-pane action for undo (Ctrl+Shift+Z — POLICY-2). The caller invokes it.
    pub fn pop_undo_cross_pane(&mut self) -> Option<UndoAction> {
        let action = self.cross_pane_ring.take_undo()?;
        if let Some(action_id) = action.async_action_id.clone() {
            self.pending_cross_pane.insert(
                action_id,
                PendingCrossPaneAction {
                    direction: AsyncUndoDirection::Undo,
                    action: action.clone(),
                },
            );
        } else {
            self.cross_pane_ring.commit_undo(action.clone());
        }
        Some(action)
    }

    pub fn cross_pane_undo_requires_runtime(&self) -> bool {
        self.cross_pane_ring
            .peek_undo()
            .map(|action| action.undo_async_fn.is_some())
            .unwrap_or(false)
    }

    /// True while a backend-touching cross-pane undo/redo is waiting for its canonical completion.
    /// The bus serializes these transitions so out-of-order network completions cannot reorder history.
    pub fn cross_pane_async_pending(&self) -> bool {
        !self.pending_cross_pane.is_empty()
    }

    /// Exact pending compensation identity for Argus/diagnostics. The bus serializes backend-touching
    /// transitions, so a valid runtime has at most one row; fail closed if internal misuse creates more.
    pub fn pending_cross_pane_observation(&self) -> Option<PendingCrossPaneObservation> {
        if self.pending_cross_pane.len() != 1 {
            return None;
        }
        self.pending_cross_pane
            .iter()
            .next()
            .map(|(action_id, pending)| PendingCrossPaneObservation {
                action_id: action_id.clone(),
                direction: pending.direction,
                description: pending.action.description.clone(),
            })
    }

    /// Pop the most recently undone cross-pane action for redo.
    pub fn pop_redo_cross_pane(&mut self) -> Option<UndoAction> {
        let action = self.cross_pane_ring.take_redo()?;
        if let Some(action_id) = action.async_action_id.clone() {
            self.pending_cross_pane.insert(
                action_id,
                PendingCrossPaneAction {
                    direction: AsyncUndoDirection::Redo,
                    action: action.clone(),
                },
            );
        } else {
            self.cross_pane_ring.commit_redo(action.clone());
        }
        Some(action)
    }

    /// Resolve one provisional async cross-pane transition. Success commits the action to the opposite
    /// ring; failure restores it to the original ring so a transport/backend error never loses undo
    /// history. A mismatched id/direction is ignored and leaves the pending record intact.
    pub fn complete_cross_pane_async(
        &mut self,
        action_id: &str,
        direction: AsyncUndoDirection,
        success: bool,
    ) -> bool {
        let Some(pending) = self.pending_cross_pane.get(action_id) else {
            return false;
        };
        if pending.direction != direction {
            return false;
        }
        let pending = self
            .pending_cross_pane
            .remove(action_id)
            .expect("pending action checked above");
        match (direction, success) {
            (AsyncUndoDirection::Undo, true) => self.cross_pane_ring.commit_undo(pending.action),
            (AsyncUndoDirection::Undo, false) => self.cross_pane_ring.restore_undo(pending.action),
            (AsyncUndoDirection::Redo, true) => self.cross_pane_ring.commit_redo(pending.action),
            (AsyncUndoDirection::Redo, false) => self.cross_pane_ring.restore_redo(pending.action),
        }
        true
    }

    pub fn cross_pane_redo_requires_runtime(&self) -> bool {
        self.cross_pane_ring
            .peek_redo()
            .map(|action| action.redo_async_fn.is_some())
            .unwrap_or(false)
    }

    /// The number of undoable actions in `pane_id`'s local ring (the "Undo ({n})" indicator — AC-6).
    /// `0` when the pane has no ring yet.
    pub fn local_undo_count(&self, pane_id: &PaneId) -> usize {
        self.ring(pane_id)
            .map(|r| r.undo_len())
            .unwrap_or(0)
    }

    /// The number of undoable cross-pane actions (the cross-pane indicator / inspector).
    pub fn cross_pane_undo_count(&self) -> usize {
        self.cross_pane_ring.undo_len()
    }

    /// True when `pane_id`'s local ring can undo.
    pub fn can_undo_local(&self, pane_id: &PaneId) -> bool {
        self.ring(pane_id)
            .map(|r| r.can_undo())
            .unwrap_or(false)
    }

    /// True when `pane_id`'s local ring can redo.
    pub fn can_redo_local(&self, pane_id: &PaneId) -> bool {
        self.ring(pane_id)
            .map(|r| r.can_redo())
            .unwrap_or(false)
    }

    /// True when the cross-pane ring can undo.
    pub fn can_undo_cross_pane(&self) -> bool {
        self.cross_pane_ring.can_undo()
    }

    /// True when the cross-pane ring can redo.
    pub fn can_redo_cross_pane(&self) -> bool {
        self.cross_pane_ring.can_redo()
    }

    /// True when the WHOLE scope holds no actions (every pane ring empty AND the cross-pane ring empty).
    /// The POLICY-3 proof asserts a fresh scope is empty.
    pub fn is_empty(&self) -> bool {
        self.cross_pane_ring.undo_len() == 0
            && self.cross_pane_ring.redo_len() == 0
            && self.pending_cross_pane.is_empty()
            && self
                .pane_rings
                .values()
                .all(|r| r.undo_len() == 0 && r.redo_len() == 0)
    }

    /// The most recent local + cross-pane entry descriptions for the "Show Undo History" inspector
    /// (MC-5): `(local_descriptions, cross_pane_descriptions)`, newest first, each capped at `n`.
    pub fn history_preview(&self, pane_id: &PaneId, n: usize) -> (Vec<String>, Vec<String>) {
        let local = self
            .ring(pane_id)
            .map(|r| r.recent_descriptions(n))
            .unwrap_or_default();
        let cross = self.cross_pane_ring.recent_descriptions(n);
        (local, cross)
    }
}
