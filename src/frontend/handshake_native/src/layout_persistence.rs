//! Per-project work-surface layout persistence (WP-KERNEL-011 MT-009).
//!
//! Serializes and restores the FULL work-surface layout for a project so the operator's arrangement
//! survives an app restart. A snapshot composes the authoritative state already owned by the earlier
//! C2 MTs, never a re-typed shadow copy of it:
//!
//! - [`crate::split_layout::SplitWeights`] — the 2x2 divider fractions (MT-006);
//! - per-pane [`crate::tab_bar::TabBarState`] — tab order, active tab, pinned/dirty flags (MT-007);
//! - pop-out geometry + open state per pane (MT-008);
//! - the [`crate::pane_registry::PaneRecord`] set — the pane registry source of truth (MT-005);
//! - the active pane id.
//!
//! ## Storage backend (CX-503S / Data Posture — SurrealDB-authoritative, NO local-file authority)
//!
//! The native layout is **SurrealDB/EventLedger-authoritative**. The running `handshake_core`
//! backend already owns a durable workbench-layout surface in its embedded SurrealDB store (RocksDB
//! engine, namespace `handshake` / database `primary`, opened in-process at startup), exposed over
//! its REST API as `GET`/`PUT /workspaces/:workspace_id/workbench/layout`. The native
//! shell persists the layout by sending the snapshot through that endpoint — there is NO local JSON
//! file, NO SQLite, and NO alternate on-disk authority. The endpoint tells the layouts apart by their
//! `schema_id`: the web workbench keeps one shared layout per workspace, and the native layout is kept
//! per person and workspace, after a check of its size and shape.
//!
//! The HTTP transport is abstracted behind [`LayoutTransport`] so the persistence state machine
//! ([`LayoutPersistenceManager`]) can be unit-tested by stubbing the send at a seam — no live server
//! is needed for the manager's debounce / retry / last-known-good / fallback logic. The real
//! transport is [`crate::backend_client::WorkbenchLayoutClient`].
//!
//! ## Restore-time geometry clamp (deferred from MT-008)
//!
//! A restored pop-out position is clamped **once** at restore time against the FULL monitor/desktop
//! extent, and only when the saved position is provably outside every monitor — via
//! [`crate::popout_window::PopOutGeometry::clamped_to`]. A live pop-out is never snapped (that
//! belongs to MT-008's `show_all`, which deliberately does not clamp). This is the MT-008 red-team
//! "off-screen geometry" control, applied at the one safe moment: reopening a saved layout.

use serde_json::Value;

use crate::module_switcher::ModuleId;
use crate::pane_registry::PaneRecord;
use crate::popout_window::PopOutGeometry;
use crate::split_layout::SplitWeights;
use crate::tab_bar::TabBarState;

pub use handshake_layout_snapshot::{
    CANONICAL_PANE_IDS, DrawersState, LAYOUT_SCHEMA_ID, LAYOUT_SNAPSHOT_VERSION, LayoutError,
};

pub type LayoutSnapshot = handshake_layout_snapshot::LayoutSnapshot<
    PaneRecord, TabBarState, ModuleId, SplitWeights, PopOutGeometry,
>;
pub type PopOutSnapshot = handshake_layout_snapshot::PopOutSnapshot<PopOutGeometry>;

impl handshake_layout_snapshot::LayoutModule for ModuleId {
    fn legacy_default() -> Self {
        Self::Main
    }
}

impl handshake_layout_snapshot::LayoutGeometry for PopOutGeometry {
    type Extent = egui::Rect;

    fn clamped_to(&self, extent: Self::Extent) -> Self {
        PopOutGeometry::clamped_to(*self, extent)
    }
}

/// Validate the native binding to the same pane/tab owners before transport or LKG admission.
pub fn validate_snapshot(snapshot:&LayoutSnapshot)->Result<(),LayoutError> {
    use handshake_layout_snapshot::{KumihimoLayoutState,KumihimoWindowId};
    snapshot.validate()?;
    let Some(KumihimoLayoutState::Captured {layout})=&snapshot.kumihimo else {return Ok(());};
    let core=layout.restore_core()?;
    let model=core.snapshot();
    let invalid=|message:&str|LayoutError::Serde(format!("Kumihimo host binding: {message}"));
    let mut viewports=std::collections::BTreeSet::new();
    for window in &layout.windows {
        let viewport=match &window.window {
            KumihimoWindowId::Root=>egui::ViewportId::ROOT,
            KumihimoWindowId::PopOut {pane_id}=>egui::ViewportId::from_hash_of(pane_id.as_ref()),
        };
        if !viewports.insert(viewport) {return Err(invalid("logical windows collide at the host viewport boundary"));}
    }
    for (pane,record) in &snapshot.panes {
        if record.pane_id!=*pane {
            return Err(invalid("pane registry key differs from its owner identity"));
        }
    }
    for window in &layout.windows {
        if let KumihimoWindowId::PopOut {pane_id}=&window.window {
            if !window.active.is_empty() && (window.active.as_slice()!=[pane_id.clone()]
                || !snapshot.panes.contains_key(pane_id)
                || !snapshot.pop_outs.get(pane_id).is_some_and(|popout|popout.open)) {
                return Err(invalid("active pop-out has no open native pane owner"));
            }
        }
        for pane in &window.active {
            let bar=snapshot.tab_bars.get(pane).ok_or_else(||invalid("pane has no tab owner"))?;
            if bar.pane_id!=*pane || (!bar.tabs.is_empty()&&bar.active_index>=bar.tabs.len()) {
                return Err(invalid("tab owner or active index is invalid"));
            }
            let frame=model.frames.get(window.frames.get(pane).ok_or_else(||invalid("pane frame binding is missing"))?)
                .ok_or_else(||invalid("pane frame is missing"))?;
            let mut expected=Vec::new();
            for tab in &bar.tabs {
                let key=serde_json::to_string(&(&tab.pane_type,&tab.content_id)).map_err(|error|invalid(&error.to_string()))?;
                let binding=layout.views.iter().find(|view|view.window==window.window
                    &&view.pane_id==*pane&&view.resource_key==key).ok_or_else(||invalid("tab has no canonical view binding"))?;
                let view=&model.views[&binding.view];
                if view.label!=tab.label()||view.pinned!=tab.pinned||view.unsaved!=tab.dirty {
                    return Err(invalid("view metadata differs from its native tab owner"));
                }
                expected.push(binding.view);
            }
            if frame.views!=expected || frame.selected_view!=expected.get(bar.active_index).copied() {
                return Err(invalid("view order/selection differs from the native tab owner"));
            }
        }
    }
    Ok(())
}

/// The synchronous transport seam for the layout endpoint. The real implementation
/// ([`crate::backend_client::WorkbenchLayoutClient`]) blocks on `reqwest` inside the app's tokio
/// runtime; a test stub implements this trait in-memory so the [`LayoutPersistenceManager`] state
/// machine (debounce / retry / LKG / fallback) is provable with NO live server.
///
/// Both methods speak the backend's JSON `layout_state` blob directly:
/// - `load` maps to `GET /workspaces/:id/workbench/layout`, returning `Ok(None)` when the backend has
///   no layout stored for the workspace yet (first run), `Ok(Some(value))` with the stored blob, or
///   `Err(Transport(..))` on an HTTP failure.
/// - `save` maps to `PUT /workspaces/:id/workbench/layout`, returning `Ok(())` on success or
///   `Err(Transport(..))` on an HTTP failure, or `Err(Refused(..))` when the backend refuses the layout.
///
/// Bound `Send + Sync` so the [`LayoutPersistenceManager`] is itself `Send` and the app can run a
/// debounced flush off the egui UI thread (on a short-lived worker that bridges to the tokio runtime),
/// keeping the network off the UI thread (HBR-QUIET).
pub trait LayoutTransport: Send + Sync {
    /// `GET` the stored `layout_state` blob for `workspace_id`.
    fn load(&self, workspace_id: &str) -> Result<Option<Value>, LayoutError>;
    /// `PUT` the `layout_state` blob for `workspace_id`.
    fn save(&self, workspace_id: &str, layout_state: Value) -> Result<(), LayoutError>;
}

/// Status the UI can read about the last persistence operation (HBR: important state is visible).
#[derive(Debug, Clone, PartialEq)]
pub enum LayoutPersistenceStatus {
    /// No save/load attempted yet.
    Idle,
    /// A save is debounced and pending flush.
    Pending,
    /// The last save/load succeeded.
    Saved,
    /// The last load applied a stored layout (vs. falling back to default).
    Loaded,
    /// The last load found no stored layout (first run for the project) — default in use.
    Default,
    /// The last operation failed; carries the rendered error and the remaining retry budget.
    Error { message: String, retries_left: u32 },
}

/// How many times a transient save failure is retried before the manager gives up for this flush and
/// surfaces an error status. Permanent (data) errors are NOT retried.
pub const SAVE_MAX_RETRIES: u32 = 3;

/// How long a layout that could not be sent waits for the next try, besides the debounce.
const SAVE_RETRY_DELAY: std::time::Duration = std::time::Duration::from_secs(5);

/// The persistence state machine: debounce-on-change, retry-on-transient-failure, an in-memory
/// last-known-good held after each successful load/save, and a status the UI can read.
///
/// The manager is transport-agnostic ([`LayoutTransport`]) and holds NO egui/app state, so it is a
/// pure, directly-drivable state machine — unit tests exercise the full debounce/retry/LKG/fallback
/// logic by ticking a logical clock and stubbing the transport, with no live backend and no egui
/// frame. The app owns one manager and feeds it real wall-clock instants + the real HTTP transport.
///
/// ## Why debounce
///
/// A split-divider drag or a tab reorder fires many layout-affecting changes per second. Saving on
/// every one would hammer the backend. `mark_dirty` records the change time; `due_to_flush` reports
/// when the quiet period has elapsed so rapid changes coalesce into one `PUT`.
pub struct LayoutPersistenceManager {
    transport: Box<dyn LayoutTransport + Send + Sync>,
    /// Quiet period: a flush is due once this much time has passed since the last `mark_dirty`.
    debounce: std::time::Duration,
    /// When the most recent layout-affecting change happened (the debounce anchor). `None` when clean.
    dirty_since: Option<std::time::Instant>,
    /// The most recently successfully loaded/saved snapshot, used as the fallback if a later load
    /// fails (rubric: failure paths are explicit; never apply a corrupt layout).
    last_known_good: Option<LayoutSnapshot>,
    status: LayoutPersistenceStatus,
    save_failed: bool,
    load_unanswered: bool,
}

impl LayoutPersistenceManager {
    /// Construct a manager over `transport` with the given debounce quiet period.
    pub fn new(
        transport: Box<dyn LayoutTransport + Send + Sync>,
        debounce: std::time::Duration,
    ) -> Self {
        Self {
            transport,
            debounce,
            dirty_since: None,
            last_known_good: None,
            status: LayoutPersistenceStatus::Idle,
            save_failed: false,
            load_unanswered: false,
        }
    }

    /// Current UI-readable status.
    pub fn status(&self) -> &LayoutPersistenceStatus {
        &self.status
    }

    /// The held last-known-good snapshot, if any.
    pub fn last_known_good(&self) -> Option<&LayoutSnapshot> {
        self.last_known_good.as_ref()
    }

    /// Whether the last save failed for good or after its retries. A successful save ends it.
    pub fn last_save_failed(&self) -> bool {
        self.save_failed
    }

    /// Whether the last load got no answer, so nobody knows what is stored. A damaged layout is an answer.
    pub fn last_load_was_unanswered(&self) -> bool {
        self.load_unanswered
    }

    /// Whether a save is currently debounced and pending.
    pub fn is_dirty(&self) -> bool {
        self.dirty_since.is_some()
    }

    /// Record that the layout changed at `now`. Resets the debounce window so rapid successive changes
    /// coalesce into one flush. Sets the status to `Pending` so the UI shows an unsaved indicator.
    pub fn mark_dirty(&mut self, now: std::time::Instant) {
        self.dirty_since = Some(now);
        self.status = LayoutPersistenceStatus::Pending;
    }

    /// Whether a debounced flush is due at `now` (the quiet period elapsed since the last change).
    /// `false` when clean or still inside the debounce window.
    pub fn due_to_flush(&self, now: std::time::Instant) -> bool {
        match self.dirty_since {
            Some(since) => now.duration_since(since) >= self.debounce,
            None => false,
        }
    }

    /// Flush a debounced save if one is due: capture-and-save `snapshot` to the backend, retrying a
    /// transient transport failure up to [`SAVE_MAX_RETRIES`] times. A successful save clears the dirty
    /// flag, records `snapshot` as the new last-known-good, and sets status `Saved`. A permanent (data)
    /// error is not retried. Returns `true` if a flush was attempted (due), `false` if nothing was due.
    ///
    /// The caller passes the freshly-captured snapshot (the app's current layout) and the current
    /// `now`; the manager owns only the timing + retry + LKG bookkeeping, never the layout capture.
    pub fn flush_if_due(&mut self, now: std::time::Instant, snapshot: &LayoutSnapshot) -> bool {
        if !self.due_to_flush(now) {
            return false;
        }
        self.save_now(snapshot);
        // Still dirty means it was not stored: the next try is not due in the very next frame.
        if self.is_dirty() {
            self.dirty_since = Some(now.max(std::time::Instant::now()) + SAVE_RETRY_DELAY);
        }
        true
    }

    /// Save `snapshot` immediately (bypassing the debounce window), retrying transient failures. Used
    /// for the flush-on-due path and for an explicit save-on-exit. Clears the dirty flag on success.
    pub fn save_now(&mut self, snapshot: &LayoutSnapshot) {
        self.save_with_retries(snapshot, SAVE_MAX_RETRIES);
    }

    /// Save `snapshot` with a single try, for the moment the app closes.
    pub fn save_once(&mut self, snapshot: &LayoutSnapshot) {
        self.save_with_retries(snapshot, 0);
    }

    fn save_with_retries(&mut self, snapshot: &LayoutSnapshot, max_retries: u32) {
        if let Err(error)=validate_snapshot(snapshot) {
            self.dirty_since=None;self.save_failed=true;self.reject_restore(error);return;
        }
        let layout_state = snapshot.to_layout_state();
        let mut attempt = 0u32;
        loop {
            match self
                .transport
                .save(&snapshot.project_id, layout_state.clone())
            {
                Ok(()) => {
                    self.dirty_since = None;
                    self.last_known_good = Some(snapshot.clone());
                    self.status = LayoutPersistenceStatus::Saved;
                    self.save_failed = false;
                    return;
                }
                Err(e) if e.is_transient() && attempt < max_retries => {
                    attempt += 1;
                    // Loop and retry. Real backoff/sleep is the caller's concern (the app schedules
                    // the next frame's flush); the manager retries within the call up to the budget so
                    // a brief blip self-heals without losing the dirty flag.
                    continue;
                }
                Err(e) => {
                    // Transient budget exhausted: surface it but KEEP the dirty flag set so a later
                    // flush tries again. A refused layout is not sent again until it changes.
                    if !e.is_transient() {
                        self.dirty_since = None;
                    }
                    if !self.save_failed {
                        tracing::warn!(error = %e, "the window layout could not be saved");
                    }
                    self.save_failed = true;
                    self.status = LayoutPersistenceStatus::Error {
                        message: e.to_string(),
                        retries_left: max_retries.saturating_sub(attempt),
                    };
                    return;
                }
            }
        }
    }

    /// Load + validate the stored layout for `workspace_id`, applying the documented fallback chain:
    ///
    /// - backend has a valid blob -> `Ok(Some(snapshot))`, recorded as the new last-known-good,
    ///   status `Loaded`;
    /// - backend has no blob (first run) -> `Ok(None)`, status `Default` (caller keeps the seeded
    ///   default layout);
    /// - backend blob is corrupt / foreign-schema / wrong-project, OR the transport fails -> fall back
    ///   to the in-memory last-known-good if present (`Ok(Some(lkg))`), else `Ok(None)` with status
    ///   `Error`. This NEVER returns a snapshot that failed validation, so the caller can apply the
    ///   result unconditionally (no infinite restore loop: `validate` gates, fallback is infallible).
    ///
    /// The returned snapshot is NOT yet clamped; the caller clamps it once against the monitor extent
    /// when applying (the restore-time MT-008 clamp lives in `apply_layout_snapshot`).
    pub fn load(&mut self, workspace_id: &str) -> Result<Option<LayoutSnapshot>, LayoutError> {
        let stored = self.transport.load(workspace_id);
        self.load_unanswered = stored.is_err();
        match stored {
            Ok(Some(value)) => match LayoutSnapshot::from_layout_state(value) {
                Ok(snapshot) => {
                    if let Err(error)=validate_snapshot(&snapshot) {return Ok(self.fall_back_to_lkg(error,workspace_id));}
                    if snapshot.project_id != workspace_id {
                        return Ok(self.fall_back_to_lkg(LayoutError::ProjectMismatch {
                            requested: workspace_id.to_owned(),
                            snapshot: snapshot.project_id.clone(),
                        },workspace_id));
                    }
                    self.last_known_good = Some(snapshot.clone());
                    self.status = LayoutPersistenceStatus::Loaded;
                    Ok(Some(snapshot))
                }
                // Corrupt or foreign-schema blob: fall back to LKG -> default, never apply garbage.
                Err(e) => Ok(self.fall_back_to_lkg(e,workspace_id)),
            },
            Ok(None) => {
                self.status = LayoutPersistenceStatus::Default;
                Ok(None)
            }
            // Transport failure: fall back to LKG -> default.
            Err(e) => Ok(self.fall_back_to_lkg(e,workspace_id)),
        }
    }

    pub fn reject_restore(&mut self,cause:LayoutError) {
        self.status=LayoutPersistenceStatus::Error {message:cause.to_string(),retries_left:0};
    }

    /// Set an `Error` status carrying `cause` and return the last-known-good snapshot if held (else
    /// `None`, so the caller uses the seeded default). This is the single fallback decision point so a
    /// failed load can never apply an unvalidated snapshot.
    fn fall_back_to_lkg(&mut self, cause: LayoutError,workspace_id:&str) -> Option<LayoutSnapshot> {
        self.status = LayoutPersistenceStatus::Error {
            message: cause.to_string(),
            retries_left: 0,
        };
        self.last_known_good.as_ref().filter(|snapshot|snapshot.project_id==workspace_id).cloned()
    }
}
