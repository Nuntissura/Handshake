//! A ready-made host for a toolkit-free UI: it owns its windows, hands the host one frame's actions at a time and takes
//! the AccessKit tree of each presented frame back.
//!
//! One frame, per window: [`PlainUi::operator_input`] if the Operator typed, clicked or moved, then
//! [`PlainUi::begin_frame`] for the model's actions, [`PlainUi::applied`] for each one the host carried out, and after
//! the present [`PlainUi::presented`] with the tree of what is on screen. A frame that changed nothing still reports its
//! tree, so that receipts settle.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, Weak};
use std::time::Instant;

use action_port::{ActionHost, Reservations};
use frame_capture::{CaptureSlot, ScreenshotError, ScreenshotResult};
pub use semantic_snapshot::AuthorIdError;
use semantic_snapshot::{check_presented_ids, empty_snapshot, presented_snapshot, FrameState, WindowGeometry};
use sha2::{Digest, Sha256};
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

/// Opaque labels for the shell's model-input route. Only the server grants access and acquires leases.
pub struct AttributedRequest {
    pub request: accesskit::ActionRequest,
    pub actor: u64,
    pub session: u64,
    pub correlation: u64,
    lifetime: Arc<crate::argus::RegistryLifetime>,
    window: RegisteredWindow<PlainHost>,
    receipt: u64,
    deadline: Instant,
}

impl AttributedRequest {
    pub fn is_live(&self) -> bool {
        !self.lifetime.is_retired()
            && self.window.live.load(Ordering::Acquire)
            && self.window.is_published()
            && lock(&self.window.channel).handler_tickets.contains_key(&self.receipt)
            && Instant::now() < self.deadline
    }

    pub fn numeric_value(&self) -> Option<f64> {
        match &self.request.data {
            Some(accesskit::ActionData::NumericValue(value)) => Some(*value),
            _ => None,
        }
    }

    pub fn value(&self) -> Option<&str> {
        match &self.request.data {
            Some(accesskit::ActionData::Value(value)) => Some(value),
            _ => None,
        }
    }

    pub fn is_click(&self) -> bool {
        self.request.action == accesskit::Action::Click
    }

    pub fn is_secret(&self, node: &accesskit::Node) -> bool {
        self.request.action == accesskit::Action::SetValue
            && (node.role() == accesskit::Role::PasswordInput
                || node.author_id().is_some_and(semantic_snapshot::is_sensitive_author_id))
    }
}

fn attribution_id(value: &str) -> u64 {
    let mut bytes = [0; 8];
    bytes.copy_from_slice(&Sha256::digest(value.as_bytes())[..8]);
    u64::from_be_bytes(bytes)
}

/// What one [`PlainUi`] knows about the frames of its windows.
#[derive(Default)]
struct PlainContext {
    /// Serialize publication and registration with retirement, including the final slot clear.
    owner_fixed: Mutex<bool>,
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
    revoked: Arc<AtomicBool>,
    clients: Mutex<Vec<(Weak<PlainContext>, Weak<WindowSnapshotRegistry<PlainHost>>)>>,
}

impl PlainAccount {
    pub fn revoke(&self) {
        self.revoked.store(true, Ordering::Release);
        let clients = std::mem::take(&mut *lock(&self.clients));
        for (context, windows) in clients {
            if let (Some(context), Some(windows)) = (context.upgrade(), windows.upgrade()) {
                PlainUi { context, windows }.retire();
            }
        }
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
    presented_capture: std::sync::OnceLock<bool>,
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

    const EXTENSION_METHOD: Option<&'static str> = Some(crate::host::DIVIDER_WITNESS_METHOD);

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

    fn capture_admitted(
        window: &RegisteredWindow<Self>,
        state: &PlainWindowState,
        main: &dyn Fn() -> Result<ScreenshotResult, ScreenshotError>,
        attribution: frame_capture::CaptureAttribution,
    ) -> Result<ScreenshotResult, ScreenshotError> {
        if window.descriptor.window_id == MAIN_WINDOW_ID && state.presented_capture.get() != Some(&true) {
            return main();
        }
        state.captures.capture_attributed(&window.descriptor.window_id, attribution)
    }

    fn forget_window(window: &RegisteredWindow<Self>, state: &PlainWindowState) {
        lock(&state.geometry).remove(&window.descriptor.window_id);
        state.captures.forget_window(&window.descriptor.window_id);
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
    windows: Arc<WindowSnapshotRegistry<PlainHost>>,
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
        Self { context: Arc::default(), windows: Arc::new(windows) }
    }

    /// Serve the root and detached windows from the same attributed readback provider.
    pub async fn serve_presented(&self) -> std::io::Result<SwarmMcpServer<PlainHost>> {
        self.bind(None).await
    }

    /// Serve with an injected main-window capture on a blocking worker.
    pub async fn serve(
        &self,
        capture: Arc<dyn Fn() -> Result<ScreenshotResult, ScreenshotError> + Send + Sync>,
    ) -> std::io::Result<SwarmMcpServer<PlainHost>> {
        self.bind(Some(capture)).await
    }

    async fn bind(
        &self,
        capture: Option<Arc<dyn Fn() -> Result<ScreenshotResult, ScreenshotError> + Send + Sync>>,
    ) -> std::io::Result<SwarmMcpServer<PlainHost>> {
        *lock(&self.context.owner_fixed) = true;
        if self.is_retired() {
            return Err(std::io::Error::other("Argus window context was retired"));
        }
        let main = self.windows.get(MAIN_WINDOW_ID).map_err(std::io::Error::other)?;
        let presented = self.windows.divider_witness.presented_capture.get_or_init(|| capture.is_none());
        if *presented != capture.is_none() {
            return Err(std::io::Error::other("Argus capture provider changed"));
        }
        // Keep this UI's revocation registration alive as long as a worker can run.
        let ui = self.clone();
        SwarmMcpServer::bind_with_windows(
            SessionToken::generate(),
            main.snapshot.clone(),
            main.channel.clone(),
            Arc::new(move || {
                if ui.is_retired() {
                    return Err(frame_capture::CaptureFailure::Revoked.into());
                }
                match &capture {
                    Some(injected) => injected(),
                    None => PlainHost::capture_main_window(),
                }
            }),
            Arc::new(Mutex::new((*self.windows).clone())),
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
        let _scope = lock(&self.context.owner_fixed);
        if self.is_retired() {
            return Err("Argus window context was retired".to_owned());
        }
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
        if window_id == MAIN_WINDOW_ID {
            return;
        }
        let Ok(window) = self.windows.get(window_id) else { return };
        self.windows.unregister(window_id);
        let viewport = window.descriptor.viewport_id;
        lock(&self.context.frames).remove(&viewport);
        lock(&self.context.delivered).remove(&viewport);
        lock(&self.context.operator).remove(&viewport);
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
        let _scope = lock(&self.context.owner_fixed);
        if self.is_retired() {
            return Vec::new();
        }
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

    /// Return only live, dispatched requests with an attributable wire enqueue and its original receipt.
    pub fn begin_attributed_frame(&self, window_id: &str) -> Vec<AttributedRequest> {
        let requests = self.begin_frame(window_id);
        if requests.is_empty() {
            return Vec::new();
        }
        let Ok(window) = self.windows.get(window_id) else { return Vec::new() };
        let channel = lock(&window.channel);
        requests.into_iter().filter_map(|request| {
            let pending = channel.in_flight.iter().find(|item| item.outcome.request == request)?;
            let who = pending.attribution.as_ref()?;
            let receipt = channel.receipts.iter().find(|item| item.receipt_id == pending.outcome.receipt_id)?;
            Some(AttributedRequest {
                request,
                actor: attribution_id(&who.agent_label),
                session: attribution_id(&who.agent_id),
                correlation: attribution_id(&receipt.action_id),
                lifetime: self.windows.lifetime.clone(),
                window: window.clone(),
                receipt: receipt.receipt_id,
                deadline: pending.enqueued_at + action_port::ACTION_LEASE_TIMEOUT,
            })
        }).collect()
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

    /// The host knows it did not carry out this request of the frame being built, and why: its receipt is then
    /// rejected with that reason. Not for a request whose outcome the host does not know.
    pub fn declined(&self, window_id: &str, request: &accesskit::ActionRequest, reason: &'static str) {
        if let Ok(window) = self.windows.get(window_id) {
            action_port::decline_action_effect::<PlainHost>(&self.frame(&window), request, reason);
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
        let scope = lock(&self.context.owner_fixed);
        if self.is_retired() || !geometry.is_drawable() {
            return Ok(());
        }
        let Ok(window) = self.windows.get(window_id) else { return Ok(()) };
        if let Err(refused) = check_presented_ids(update) {
            self.windows.withdraw_publication(&window);
            self.captures().forget_window(window_id);
            lock(&self.windows.divider_witness.geometry).remove(window_id);
            lock(&self.context.states).remove(window_id);
            drop(scope);
            PlainHost::observed(
                Some(&self.windows.divider_witness), ArgusOperation::Snapshot, ArgusOutcome::Rejected);
            return Err(refused);
        }
        let Some(snapshot) = presented_snapshot(update, geometry) else { return Ok(()) };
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

    /// Bind before serving. Changing owner or workspace requires a fresh UI and token.
    pub fn bind_account(&self, account: Option<Arc<PlainAccount>>, workspace_id: &str) {
        let Some(account) = account.filter(|_| !workspace_id.trim().is_empty()) else {
            return self.retire();
        };
        let mut fixed = lock(&self.context.owner_fixed);
        if self.is_retired() {
            return;
        }
        let mut clients = lock(&account.clients);
        if !PlainHost::account_is_active(&account)
            || (*fixed && !lock(&self.windows.capture_context).matches_owner(Some(&account), workspace_id))
        {
            drop(clients);
            return self.retire_locked(fixed);
        }
        if *fixed {
            return;
        }
        if self.windows.lifetime.revoked.set(account.revoked.clone()).is_err() {
            drop(clients);
            return self.retire_locked(fixed);
        }
        self.windows.bind_capture_owner(Some(account.clone()), workspace_id);
        *fixed = true;
        clients.retain(|(context, _)| context.strong_count() > 0);
        clients.push((Arc::downgrade(&self.context), Arc::downgrade(&self.windows)));
        drop(clients);
        self.withdraw_all();
    }

    /// Sign-out or revocation ends this UI, including any requests waiting for a lease.
    pub fn revoke(&self, account: &PlainAccount) {
        account.revoke();
        self.retire();
    }

    pub fn is_retired(&self) -> bool {
        self.windows.lifetime.is_retired()
    }

    pub fn retire(&self) {
        self.retire_locked(lock(&self.context.owner_fixed));
    }

    fn retire_locked(&self, scope: MutexGuard<'_, bool>) {
        if self.windows.lifetime.retired.swap(true, Ordering::AcqRel) {
            return;
        }
        self.windows.retire_capture_context();
        self.captures().close();
        self.withdraw_all();
        drop(scope);
        PlainHost::action_queued(&self.windows.divider_witness, MAIN_WINDOW_ID);
    }

    /// No tree stays readable and no queued action is delivered until its window presents again. An inspect without a
    /// window id reads the main window's slot, so the slots are emptied and not only marked unpublished.
    fn withdraw_all(&self) {
        for listing in self.windows.list() {
            if let Ok(window) = self.windows.get(&listing.window_id) {
                self.windows.withdraw_publication(&window);
                lock(&window.channel).receipts.clear();
                self.unregister(&listing.window_id);
            }
        }
        lock(&self.context.frames).clear();
        lock(&self.context.delivered).clear();
        lock(&self.context.operator).clear();
        lock(&self.context.reservations).clear();
        lock(&self.windows.divider_witness.geometry).clear();
        lock(&self.context.states).clear();
        self.captures().clear();
    }
}

#[cfg(test)]
mod tests {
    use action_port::{ActionChannel, ActionReceiptStatus, UiAction};
    use semantic_snapshot::UiTreeSnapshot;

    use super::*;

    const BUTTON: &str = "plain.button";

    /// A window with one button, as a host presents it: `None` without the button.
    fn tree(button_disabled: Option<bool>) -> UiTreeSnapshot {
        let mut root = accesskit::Node::new(accesskit::Role::Window);
        let mut nodes = Vec::new();
        if let Some(disabled) = button_disabled {
            root.set_children(vec![accesskit::NodeId(2)]);
            let mut button = accesskit::Node::new(accesskit::Role::Button);
            button.set_author_id(BUTTON);
            button.add_action(accesskit::Action::Click);
            if disabled {
                button.set_disabled();
            }
            nodes.push((accesskit::NodeId(2), button));
        }
        nodes.insert(0, (accesskit::NodeId(1), root));
        let update = accesskit::TreeUpdate {
            nodes,
            tree: Some(accesskit::Tree::new(accesskit::NodeId(1))),
            focus: accesskit::NodeId(1),
        };
        let geometry = WindowGeometry { physical_width: 800, physical_height: 600, scale: 1.0 };
        presented_snapshot(&update, geometry).expect("a drawable window")
    }

    /// A host may read its tree back inside the frame it sent a click into, after the handler ran (the egui host
    /// does). A transition the handler opted in to is then no refusal: the receipt waits for the later frame.
    /// Without any handler signal the same sight ends at once as unverified, never as applied.
    #[test]
    fn an_opted_in_transition_seen_in_the_dispatch_frame_waits_for_the_later_frame() {
        for (changed, signalled, expected, reason) in [
            (tree(None), true, ActionReceiptStatus::Applied, None),
            (tree(Some(true)), true, ActionReceiptStatus::Applied, None),
            (tree(None), false, ActionReceiptStatus::Indeterminate,
                Some("click target disappeared before its effect could be observed; no handler acknowledgement")),
            (tree(Some(true)), false, ActionReceiptStatus::Indeterminate,
                Some("click target was disabled before its effect could be observed; no handler acknowledgement")),
        ] {
            let ui = PlainUi::new();
            let frame = ui.frame(&ui.windows.get(MAIN_WINDOW_ID).expect("the main window"));
            let shown = tree(Some(false));
            let mut channel = ActionChannel::<PlainHost>::new();
            channel.enqueue(&shown, BUTTON, UiAction::Click).expect("the button takes a click");
            let requests = channel.drain_revalidated_into_live_events(&shown, &frame, frame.viewport);
            assert_eq!(requests.len(), 1);
            lock(&ui.context.delivered).insert(frame.viewport, requests);
            if signalled {
                action_port::acknowledge_action_effect_allow_target_transition::<PlainHost>(&frame, BUTTON);
            }
            let case = format!("button present: {}, signalled: {signalled}", changed.root.children.len() == 1);
            // The dispatch frame is not completed: its number has not moved.
            channel.acknowledge_after_live_render(&changed, Some(&frame));
            let waits = channel.receipts()[0].status == ActionReceiptStatus::Dispatched;
            assert_eq!(waits, signalled, "{case}");
            if !signalled {
                assert_ne!(channel.receipts()[0].status, ActionReceiptStatus::Applied, "{case}");
            }
            *lock(&ui.context.frames).entry(frame.viewport).or_insert(0) += 1;
            channel.acknowledge_after_live_render(&changed, Some(&frame));
            assert_eq!(channel.receipts()[0].status, expected, "{case}");
            assert_eq!(channel.receipts()[0].rejection.as_deref(), reason, "{case}");
        }
    }

    /// A host that knows it did not carry out a request says so: the receipt is rejected with the host's reason,
    /// also when the target is gone or disabled afterwards. The word counts only for the exact request in the frame
    /// it was sent into, and it does not replace a signal, nor a signal it.
    #[test]
    fn a_request_the_host_declined_is_rejected_with_its_reason() {
        const REASON: &str = "the target is disabled";
        const DECLINED: Option<&str> = Some("host declined the request: the target is disabled");
        const UNSEEN: Option<&str> =
            Some("click target was disabled before its effect could be observed; no handler acknowledgement");
        for (word, later, expected, reason) in [
            ("declined", tree(Some(true)), ActionReceiptStatus::Rejected, DECLINED),
            ("declined", tree(None), ActionReceiptStatus::Rejected, DECLINED),
            ("declined", tree(Some(false)), ActionReceiptStatus::Rejected, DECLINED),
            ("declined, then applied", tree(Some(false)), ActionReceiptStatus::Rejected, DECLINED),
            ("applied", tree(Some(false)), ActionReceiptStatus::Applied, None),
            ("applied, then declined", tree(Some(false)), ActionReceiptStatus::Applied, None),
            ("another request declined", tree(Some(true)), ActionReceiptStatus::Indeterminate, UNSEEN),
            ("declined after the frame", tree(Some(true)), ActionReceiptStatus::Indeterminate, UNSEEN),
        ] {
            let ui = PlainUi::new();
            let frame = ui.frame(&ui.windows.get(MAIN_WINDOW_ID).expect("the main window"));
            let shown = tree(Some(false));
            let mut channel = ActionChannel::<PlainHost>::new();
            channel.enqueue(&shown, BUTTON, UiAction::Click).expect("the button takes a click");
            let requests = channel.drain_revalidated_into_live_events(&shown, &frame, frame.viewport);
            assert_eq!(requests.len(), 1);
            lock(&ui.context.delivered).insert(frame.viewport, requests.clone());
            let other = accesskit::ActionRequest { target: accesskit::NodeId(1), ..requests[0].clone() };
            match word {
                "declined" => ui.declined(MAIN_WINDOW_ID, &requests[0], REASON),
                "declined, then applied" => {
                    ui.declined(MAIN_WINDOW_ID, &requests[0], REASON);
                    ui.applied(MAIN_WINDOW_ID, BUTTON);
                }
                "applied" => ui.applied(MAIN_WINDOW_ID, BUTTON),
                "applied, then declined" => {
                    ui.applied(MAIN_WINDOW_ID, BUTTON);
                    ui.declined(MAIN_WINDOW_ID, &requests[0], REASON);
                }
                "another request declined" => ui.declined(MAIN_WINDOW_ID, &other, REASON),
                _ => {}
            }
            *lock(&ui.context.frames).entry(frame.viewport).or_insert(0) += 1;
            if word == "declined after the frame" {
                ui.declined(MAIN_WINDOW_ID, &requests[0], REASON);
            }
            let case = format!("{word}, button afterwards: {:?}", later.root.children.len() == 1);
            channel.acknowledge_after_live_render(&later, Some(&frame));
            assert_eq!(channel.receipts()[0].status, expected, "{case}");
            assert_eq!(channel.receipts()[0].rejection.as_deref(), reason, "{case}");
        }
    }
}
