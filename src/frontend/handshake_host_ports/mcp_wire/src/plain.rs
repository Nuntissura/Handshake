//! A ready-made host for a toolkit-free UI: it owns its windows, hands the host one frame's actions at a time and takes
//! the AccessKit tree of each presented frame back.
//!
//! One frame, per window: [`PlainUi::operator_input`] if the Operator typed, clicked or moved, then
//! [`PlainUi::begin_frame`] for the model's actions, [`PlainUi::applied`] for each one the host carried out, and after
//! the present [`PlainUi::presented`] with the tree of what is on screen. A frame that changed nothing still reports its
//! tree, so that receipts settle.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use action_port::{ActionHost, Reservations};
use frame_capture::{CaptureSlot, ScreenshotError, ScreenshotResult};
pub use semantic_snapshot::AuthorIdError;
use semantic_snapshot::{check_author_ids, empty_snapshot, presented_snapshot, FrameState, WindowGeometry};
use uuid::Uuid;

use crate::diagnostics::{ArgusOperation, ArgusOutcome};
use crate::argus::{
    ArgusWindowDescriptor, RegisteredWindow, WindowSnapshotRegistry, HANDSHAKE_WINDOW_TITLE, MAIN_WINDOW_ID,
};
use crate::host::{BoxFuture, OwnerFacts, ReceiptFields, WireHost};
use crate::server::SwarmMcpServer;
use crate::tools::SessionToken;

type Waker = Arc<dyn Fn() + Send + Sync>;
type Observer = Arc<dyn Fn(ArgusOperation, ArgusOutcome) + Send + Sync>;

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// The marker type of a plain host.
#[derive(Clone, Copy, Debug, Default)]
pub struct PlainHost;

/// One window of a plain host. `0` is the main window.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct PlainViewport(u64);

/// What one [`PlainUi`] knows about the frames of its windows.
#[derive(Default)]
struct PlainContext {
    frames: Mutex<HashMap<PlainViewport, u64>>,
    /// The requests handed to the frame being built.
    delivered: Mutex<HashMap<PlainViewport, Vec<accesskit::ActionRequest>>>,
    /// The windows whose frame being built carries Operator input.
    operator: Mutex<HashSet<PlainViewport>>,
    reservations: Mutex<Reservations<PlainHost>>,
    states: Mutex<HashMap<String, FrameState>>,
    next_viewport: AtomicU64,
}

/// The frame a plain host is building for one window. Equality means the same UI.
#[derive(Clone)]
pub struct PlainFrame {
    context: Arc<PlainContext>,
    viewport: PlainViewport,
}

impl PartialEq for PlainFrame {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.context, &other.context)
    }
}

impl ActionHost for PlainHost {
    type Frame = PlainFrame;
    type Viewport = PlainViewport;
    type Event = accesskit::ActionRequest;

    const ROOT_VIEWPORT: PlainViewport = PlainViewport(0);

    fn current_viewport(frame: &PlainFrame) -> PlainViewport {
        frame.viewport
    }

    fn frame_number(frame: &PlainFrame, viewport: PlainViewport) -> u64 {
        lock(&frame.context.frames).get(&viewport).copied().unwrap_or(0)
    }

    fn action_event(request: accesskit::ActionRequest) -> accesskit::ActionRequest {
        request
    }

    fn frame_has_request(frame: &PlainFrame, request: &accesskit::ActionRequest) -> bool {
        lock(&frame.context.delivered)
            .get(&frame.viewport)
            .is_some_and(|delivered| delivered.contains(request))
    }

    fn reservations(frame: &PlainFrame) -> Reservations<Self> {
        lock(&frame.context.reservations).clone()
    }

    fn update_reservations<R>(frame: &PlainFrame, change: impl FnOnce(&mut Reservations<Self>) -> R) -> R {
        change(&mut lock(&frame.context.reservations))
    }

    fn validate_value(_: &str, _: &str) -> Result<(), String> {
        Ok(())
    }
}

/// The signed-in account of a plain host. Revoking it fences every capture admitted under it.
#[derive(Debug, Default)]
pub struct PlainAccount {
    revoked: AtomicBool,
}

impl PlainAccount {
    pub fn revoke(&self) {
        self.revoked.store(true, Ordering::Release);
    }
}

/// What a plain host does not have: workspace-activation read-back and durable receipts. A receipt then says so in
/// its `durability_error`.
#[derive(Clone)]
pub enum Unbound {}

/// The state of a plain host's window registry.
#[derive(Default)]
pub struct PlainWindowState {
    captures: CaptureSlot,
    waker: Mutex<Option<Waker>>,
    geometry: Mutex<HashMap<String, WindowGeometry>>,
    observer: Mutex<Option<Observer>>,
}

impl WireHost for PlainHost {
    type Account = PlainAccount;
    type Readback = Unbound;
    type ReceiptClient = Unbound;
    type ReceiptEnvelope = Unbound;
    type WindowState = PlainWindowState;
    type ExtensionState = ();
    type DiagSession = OwnerFacts;
    type Watcher = ();

    fn account_is_active(account: &PlainAccount) -> bool {
        !account.revoked.load(Ordering::Acquire)
    }

    fn bind_readback(_: Arc<PlainAccount>, _: String, _: Uuid, _: u64, _: String) -> Option<Unbound> {
        None
    }

    fn readback_matches_owner(readback: &Unbound, _: &Arc<PlainAccount>, _: &str) -> bool {
        match *readback {}
    }

    fn readback_matches_original(readback: &Unbound, _: &Arc<PlainAccount>, _: &str, _: Uuid, _: u64, _: &str) -> bool {
        match *readback {}
    }

    fn fetch_readback(readback: &Unbound) -> BoxFuture<'_, serde_json::Value> {
        match *readback {}
    }

    fn seal_receipt(_: ReceiptFields<'_>, _: &[u8; 32]) -> Result<Unbound, String> {
        Err("Authenticated durable Argus receipt persistence is not bound".to_owned())
    }

    fn receipt_fields(envelope: &Unbound) -> ReceiptFields<'_> {
        match *envelope {}
    }

    fn persist_receipt(client: Unbound, _: Unbound) -> BoxFuture<'static, Result<String, String>> {
        match client {}
    }

    fn reconcile_receipt(client: Unbound, _: Unbound) -> BoxFuture<'static, Result<Option<String>, String>> {
        match client {}
    }

    fn same_receipt_authority(current: &Unbound, _: &Unbound) -> bool {
        match *current {}
    }

    fn capture_main_window() -> Result<ScreenshotResult, ScreenshotError> {
        // The main window's capture is the closure given to [`PlainUi::serve`].
        Err(ScreenshotError("no main-window capture is bound".to_owned()))
    }

    fn capture_window(
        window: &RegisteredWindow<Self>,
        state: &PlainWindowState,
    ) -> Result<ScreenshotResult, ScreenshotError> {
        state.captures.capture(&window.descriptor.window_id)
    }

    fn forget_window(window: &RegisteredWindow<Self>, state: &PlainWindowState) {
        lock(&state.geometry).remove(&window.descriptor.window_id);
    }

    fn window_geometry(state: &PlainWindowState, window_id: &str) -> Option<WindowGeometry> {
        lock(&state.geometry).get(window_id).copied()
    }

    fn observed(state: Option<&PlainWindowState>, operation: ArgusOperation, outcome: ArgusOutcome) {
        let observer = state.and_then(|state| lock(&state.observer).clone());
        if let Some(observer) = observer {
            observer(operation, outcome);
        }
    }

    fn action_queued(state: &PlainWindowState, _: &str) {
        let waker = lock(&state.waker).clone();
        if let Some(waker) = waker {
            waker();
        }
    }

    fn install_output_plugin(_: &WindowSnapshotRegistry<Self>, _: &PlainFrame) {}

    fn request_repaint(_: &PlainFrame, _: PlainViewport) {}

    fn has_operator_input(frame: &PlainFrame) -> bool {
        lock(&frame.context.operator).contains(&frame.viewport)
    }

    fn push_events(frame: &PlainFrame, events: Vec<accesskit::ActionRequest>) {
        lock(&frame.context.delivered).entry(frame.viewport).or_default().extend(events);
    }

    fn diagnostics_observation() -> (serde_json::Value, serde_json::Value) {
        (serde_json::json!([]), serde_json::json!(0))
    }

    fn owner_facts(session: &OwnerFacts, _: &()) -> std::io::Result<OwnerFacts> {
        Ok(session.clone())
    }
}

/// The wire port as a toolkit-free UI sees it. Clones share one set of windows.
#[derive(Clone)]
pub struct PlainUi {
    context: Arc<PlainContext>,
    windows: WindowSnapshotRegistry<PlainHost>,
}

impl Default for PlainUi {
    fn default() -> Self {
        Self::new()
    }
}

impl PlainUi {
    /// A UI with its main window, which has presented nothing yet.
    pub fn new() -> Self {
        let windows = WindowSnapshotRegistry::new(
            Arc::new(Mutex::new(empty_snapshot())),
            Arc::new(Mutex::new(action_port::ActionChannel::new())),
        );
        Self { context: Arc::default(), windows }
    }

    /// Serve these windows. `capture` is the capture of the main window; it is called from a blocking worker, and may
    /// be `ui.captures().capture("main")`. Must be awaited inside a tokio runtime, which then runs the server.
    pub async fn serve(
        &self,
        capture: Arc<dyn Fn() -> Result<ScreenshotResult, ScreenshotError> + Send + Sync>,
    ) -> std::io::Result<SwarmMcpServer<PlainHost>> {
        let main = self.windows.get(MAIN_WINDOW_ID).map_err(std::io::Error::other)?;
        SwarmMcpServer::bind_with_windows(
            SessionToken::generate(),
            main.snapshot.clone(),
            main.channel.clone(),
            capture,
            Arc::new(Mutex::new(self.windows.clone())),
        )
        .await
    }

    /// Called from any thread each time a model action was queued.
    pub fn set_waker(&self, waker: Arc<dyn Fn() + Send + Sync>) {
        *lock(&self.windows.divider_witness.waker) = Some(waker);
    }

    /// Receives what each Argus request came to, from any thread, for the host's internal diagnostics. The numbers
    /// of the two codes are the record's counters; the observer writes no text.
    pub fn set_observer(&self, observer: Arc<dyn Fn(ArgusOperation, ArgusOutcome) + Send + Sync>) {
        *lock(&self.windows.divider_witness.observer) = Some(observer);
    }

    /// The captures the UI thread has to answer.
    pub fn captures(&self) -> CaptureSlot {
        self.windows.divider_witness.captures.clone()
    }

    fn frame(&self, window: &RegisteredWindow<PlainHost>) -> PlainFrame {
        PlainFrame { context: self.context.clone(), viewport: window.descriptor.viewport_id }
    }

    /// Add a detached window. A window id is not used twice.
    pub fn register(&self, window_id: &str, title: &str) -> Result<(), String> {
        if window_id == MAIN_WINDOW_ID {
            return Ok(());
        }
        let viewport = match self.windows.get(window_id) {
            Ok(window) => window.descriptor.viewport_id,
            Err(_) => PlainViewport(self.context.next_viewport.fetch_add(1, Ordering::AcqRel) + 1),
        };
        let title = if title.is_empty() { HANDSHAKE_WINDOW_TITLE } else { title };
        self.windows
            .register(ArgusWindowDescriptor {
                window_id: window_id.to_owned(),
                viewport_id: viewport,
                title: title.to_owned(),
            })
            .map(|_| ())
    }

    /// A detached window closed. Its pending actions are settled as not observed.
    pub fn unregister(&self, window_id: &str) {
        self.windows.unregister(window_id);
        lock(&self.context.states).remove(window_id);
    }

    /// Whether a window exists and what it has presented.
    pub fn frame_state(&self, window_id: &str) -> Option<FrameState> {
        self.windows.get(window_id).ok()?;
        Some(lock(&self.context.states).get(window_id).copied().unwrap_or(FrameState::NoFrameYet))
    }

    /// The Operator typed, clicked or moved in this window: what a model queued for it is rejected. Call before
    /// [`Self::begin_frame`].
    pub fn operator_input(&self, window_id: &str) {
        let Ok(window) = self.windows.get(window_id) else { return };
        lock(&self.context.operator).insert(window.descriptor.viewport_id);
        lock(&window.channel).reject_queued_for_operator_input();
    }

    /// The model's actions for the frame about to be built, checked against the tree on screen.
    pub fn begin_frame(&self, window_id: &str) -> Vec<accesskit::ActionRequest> {
        let Ok(window) = self.windows.get(window_id) else { return Vec::new() };
        let frame = self.frame(&window);
        let viewport = frame.viewport;
        lock(&self.context.delivered).remove(&viewport);
        let operator = lock(&self.context.operator).contains(&viewport);
        let requests = if window.descriptor.window_id == MAIN_WINDOW_ID {
            let snapshot = lock(&window.snapshot).clone();
            let mut channel = lock(&window.channel);
            if operator {
                channel.reject_queued_for_operator_input();
                Vec::new()
            } else if window.is_published() {
                let requests = channel.drain_revalidated_into_live_events(&snapshot, &frame, viewport);
                drop(channel);
                lock(&self.context.delivered).insert(viewport, requests.clone());
                requests
            } else {
                Vec::new()
            }
        } else {
            // The pushed events are what was delivered.
            let _ = self.windows.pump_viewport_input(&frame, window_id, true);
            lock(&self.context.delivered).get(&viewport).cloned().unwrap_or_default()
        };
        lock(&self.context.operator).remove(&viewport);
        requests
    }

    /// The host carried out the request addressed to `author_id` in this frame. Without this a click is not observed.
    pub fn applied(&self, window_id: &str, author_id: &str) {
        if let Ok(window) = self.windows.get(window_id) {
            action_port::acknowledge_action_effect::<PlainHost>(&self.frame(&window), author_id);
        }
    }

    /// [`Self::applied`] for a click whose effect disables or removes the clicked control.
    pub fn applied_removing_target(&self, window_id: &str, author_id: &str) {
        if let Ok(window) = self.windows.get(window_id) {
            action_port::acknowledge_action_effect_allow_target_transition::<PlainHost>(&self.frame(&window), author_id);
        }
    }

    /// A secret field has no observable value: the host names the value it now holds.
    pub fn applied_secret(&self, window_id: &str, author_id: &str, node_id: u64, value: &str) {
        if let Ok(window) = self.windows.get(window_id) {
            action_port::acknowledge_secret_set_value::<PlainHost>(&self.frame(&window), author_id, node_id, value);
        }
    }

    /// A frame of this window is on screen with this tree. A window without an area has presented nothing.
    ///
    /// A tree in which two nodes share an author id, or an id breaks the host's rule, is refused: the window
    /// publishes no tree until a later frame is accepted, and its pending actions settle as not observed.
    pub fn presented(
        &self,
        window_id: &str,
        update: &accesskit::TreeUpdate,
        geometry: WindowGeometry,
    ) -> Result<(), AuthorIdError> {
        let Ok(window) = self.windows.get(window_id) else { return Ok(()) };
        let Some(snapshot) = presented_snapshot(update, geometry) else { return Ok(()) };
        if let Err(refused) = check_author_ids(&snapshot) {
            self.windows.withdraw_publication(&window);
            lock(&self.windows.divider_witness.geometry).remove(window_id);
            lock(&self.context.states).remove(window_id);
            PlainHost::observed(
                Some(&self.windows.divider_witness), ArgusOperation::Snapshot, ArgusOutcome::Rejected);
            return Err(refused);
        }
        let frame = self.frame(&window);
        let number = {
            let mut frames = lock(&self.context.frames);
            let number = frames.entry(frame.viewport).or_insert(0);
            *number += 1;
            *number
        };
        {
            // Lock order snapshot, then channel: mutation dispatch takes them in the same order.
            let mut slot = lock(&window.snapshot);
            let mut channel = lock(&window.channel);
            // The capture time alone is no change. A pending action is one: its receipt names the revision before and
            // after it.
            let resized = lock(&self.windows.divider_witness.geometry)
                .insert(window_id.to_owned(), geometry) != Some(geometry);
            let changed = channel.pending() > 0 || resized || slot.root != snapshot.root
                || slot.viewport != snapshot.viewport;
            if window.descriptor.window_id == MAIN_WINDOW_ID {
                channel.acknowledge_after_live_render(&snapshot, Some(&frame));
                *slot = snapshot;
                self.windows.note_root_snapshot_locked(Some(&frame), changed);
            } else {
                channel.acknowledge_after_surface_render(&snapshot, &frame, frame.viewport, window.epoch);
                *slot = snapshot;
                if (changed || !window.is_published()) && !self.windows.publish_revision(&window) {
                    channel.cancel_pending_actions();
                }
            }
        }
        lock(&self.context.states)
            .insert(window_id.to_owned(), FrameState::Presented { frame: number, geometry });
        Ok(())
    }

    /// Bind the signed-in account and the open workspace. A change withdraws what was presented and queued before it.
    pub fn bind_account(&self, account: Option<Arc<PlainAccount>>, workspace_id: &str) {
        if self.windows.bind_capture_owner(account, workspace_id) {
            self.withdraw_all();
        }
    }

    /// Sign-out or revocation: captures are fenced and every window has to present again before it is read.
    pub fn revoke(&self, account: &PlainAccount) {
        account.revoke();
        self.windows.retire_capture_context();
        self.withdraw_all();
    }

    /// No tree stays readable and no queued action is delivered until its window presents again. An inspect without a
    /// window id reads the main window's slot, so the slots are emptied and not only marked unpublished.
    fn withdraw_all(&self) {
        for listing in self.windows.list() {
            if let Ok(window) = self.windows.get(&listing.window_id) {
                self.windows.withdraw_publication(&window);
            }
        }
        lock(&self.windows.divider_witness.geometry).clear();
        lock(&self.context.states).clear();
        self.captures().clear();
    }
}
