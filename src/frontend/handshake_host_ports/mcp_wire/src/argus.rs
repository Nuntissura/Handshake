//! Canonical Argus method names and their compatibility aliases.
//!
//! Product-facing clients use the four `argus.*` names. The pre-Argus MCP spellings remain accepted
//! at the wire boundary so older clients keep working, but callers inside the product can normalize a
//! request once and use the canonical method throughout leasing, dispatch, attribution, and manuals.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use action_port::ActionChannel;
use semantic_snapshot::{empty_snapshot, UiTreeSnapshot};

use crate::host::WireHost;

/// The title of the main window.
pub const HANDSHAKE_WINDOW_TITLE: &str = "Handshake";

pub const ACTION_RECEIPT_TIMEOUT: Duration = Duration::from_secs(10);
pub const ACTION_RECEIPT_DURABILITY_TIMEOUT: Duration = Duration::from_secs(5);
pub const ACTION_RECEIPT_TRANSPORT_MARGIN: Duration = Duration::from_secs(2);
pub const ACTION_RECEIPT_TRANSPORT_TIMEOUT: Duration = Duration::from_secs(20);

pub const MAIN_WINDOW_ID: &str = "main";

/// Canonical read-the-live-AccessKit-tree method.
pub const ARGUS_INSPECT_METHOD: &str = "argus.inspect";
pub const ARGUS_LIST_WINDOWS_METHOD: &str = "argus.list_windows";
/// Canonical activate-an-addressed-control method.
pub const ARGUS_CLICK_METHOD: &str = "argus.click";
pub const ARGUS_SHOW_CONTEXT_MENU_METHOD: &str = "argus.show_context_menu";
/// Canonical replace-an-addressed-control's whole value method.
pub const ARGUS_SET_VALUE_METHOD: &str = "argus.set_value";
/// Canonical focus-safe pixel capture method.
pub const ARGUS_SCREENSHOT_METHOD: &str = "argus.screenshot";

/// Legacy aliases retained only at the compatibility boundary.
pub const LEGACY_INSPECT_METHOD: &str = "list_widgets";
pub const LEGACY_CLICK_METHOD: &str = "click_widget";
pub const LEGACY_SET_VALUE_METHOD: &str = "set_value";
pub const LEGACY_SCREENSHOT_METHOD: &str = "screenshot";

/// The closed set of Argus operations after wire-name normalization.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ArgusMethod {
    ListWindows,
    Inspect,
    Click,
    ShowContextMenu,
    SetValue,
    Screenshot,
}

impl ArgusMethod {
    /// Accept a canonical method or its legacy alias.
    pub fn from_wire_name(name: &str) -> Option<Self> {
        match name {
            ARGUS_LIST_WINDOWS_METHOD => Some(Self::ListWindows),
            ARGUS_INSPECT_METHOD | LEGACY_INSPECT_METHOD => Some(Self::Inspect),
            ARGUS_CLICK_METHOD | LEGACY_CLICK_METHOD => Some(Self::Click),
            ARGUS_SHOW_CONTEXT_MENU_METHOD => Some(Self::ShowContextMenu),
            ARGUS_SET_VALUE_METHOD | LEGACY_SET_VALUE_METHOD => Some(Self::SetValue),
            ARGUS_SCREENSHOT_METHOD | LEGACY_SCREENSHOT_METHOD => Some(Self::Screenshot),
            _ => None,
        }
    }

    /// Stable product-facing name used in manuals, receipts, and attributed action logs.
    pub const fn canonical_name(self) -> &'static str {
        match self {
            Self::ListWindows => ARGUS_LIST_WINDOWS_METHOD,
            Self::Inspect => ARGUS_INSPECT_METHOD,
            Self::Click => ARGUS_CLICK_METHOD,
            Self::ShowContextMenu => ARGUS_SHOW_CONTEXT_MENU_METHOD,
            Self::SetValue => ARGUS_SET_VALUE_METHOD,
            Self::Screenshot => ARGUS_SCREENSHOT_METHOD,
        }
    }

    /// Whether this operation mutates an addressed live control.
    pub const fn is_mutating(self) -> bool {
        matches!(self, Self::Click | Self::ShowContextMenu | Self::SetValue)
    }
}

#[derive(Debug, Clone)]
pub struct ArgusWindowDescriptor<H: WireHost> {
    pub window_id: String,
    pub viewport_id: H::Viewport,
    pub title: String,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct ArgusWindowListing {
    pub window_id: String,
    pub viewport_id: String,
    pub title: String,
    pub epoch: u64,
    pub revision: u64,
    pub snapshot_available: bool,
    pub closing: bool,
}

#[doc(hidden)]
#[derive(Clone)]
pub struct RegisteredWindow<H: WireHost> {
    pub descriptor: ArgusWindowDescriptor<H>,
    pub epoch: u64,
    pub snapshot: Arc<Mutex<UiTreeSnapshot>>,
    pub channel: Arc<Mutex<ActionChannel<H>>>,
    pub live: Arc<AtomicBool>,
    revision: Arc<std::sync::atomic::AtomicU64>,
    published: Arc<AtomicBool>,
    closing: Arc<AtomicBool>,
}

impl<H: WireHost> RegisteredWindow<H> {
    pub fn revision(&self) -> u64 { self.revision.load(Ordering::Acquire) }
    /// A frame of this window has been published and not retired since.
    pub fn is_published(&self) -> bool { self.published.load(Ordering::Acquire) }
    fn validate_live_publication(&self) -> Result<(), String> {
        if !self.live.load(Ordering::Acquire) || self.closing.load(Ordering::Acquire) {
            return Err("Argus window is closed or closing".to_owned());
        }
        if !self.published.load(Ordering::Acquire) {
            return Err("Argus window has no published live snapshot".to_owned());
        }
        Ok(())
    }
    pub fn validate(&self, revision: u64) -> Result<(), String> {
        self.validate_live_publication()?;
        if revision != self.revision() { return Err("Argus window revision is stale".to_owned()); }
        Ok(())
    }
}

/// Admitted window/privacy lifetime, independent from ordinary frame publications.
#[doc(hidden)]
pub struct WindowCaptureTicket<H: WireHost> {
    registry: WindowSnapshotRegistry<H>,
    window: RegisteredWindow<H>,
    context_generation: u64,
    account: Option<Arc<H::Account>>,
}

impl<H: WireHost> Clone for WindowCaptureTicket<H> {
    fn clone(&self) -> Self {
        Self {
            registry: self.registry.clone(),
            window: self.window.clone(),
            context_generation: self.context_generation,
            account: self.account.clone(),
        }
    }
}

#[doc(hidden)]
pub struct WorkspaceActivationReadbackTicket<H: WireHost> {
    privacy: WindowCaptureTicket<H>,
    binding: Option<Arc<H::Readback>>,
}

impl<H: WireHost> WorkspaceActivationReadbackTicket<H> {
    #[doc(hidden)]
    pub fn is_current(&self) -> bool {
        if self.privacy.validate().is_err() { return false; }
        let context = self.privacy.registry.capture_context.lock().unwrap_or_else(|e| e.into_inner());
        if context.generation != self.privacy.context_generation { return false; }
        match (&self.binding, &context.activation_readback) {
            (None, None) => true,
            (Some(binding), Some(current)) if Arc::ptr_eq(binding, current) => {
                context.account.as_ref().is_some_and(|account| H::readback_matches_owner(binding, account, &context.workspace_id))
            }
            _ => false,
        }
    }

    pub async fn fetch(&self) -> serde_json::Value {
        if !self.is_current() { return serde_json::json!({"status":"stale"}); }
        let value = match &self.binding {
            Some(binding) => H::fetch_readback(binding).await,
            None => serde_json::json!({"status":"unavailable","reason":"no_admitted_original"}),
        };
        if !self.is_current() { return serde_json::json!({"status":"stale"}); }
        value
    }
}

impl<H: WireHost> WindowCaptureTicket<H> {
    /// The host's per-registry state (see [`WindowSnapshotRegistry::divider_witness`]).
    #[doc(hidden)]
    pub fn window_state(&self) -> &H::WindowState {
        &self.registry.divider_witness
    }

    pub fn validate_main_window_epoch(&self, epoch: u64) -> Result<u64, String> {
        if self.window.descriptor.window_id != MAIN_WINDOW_ID
            || self.window.descriptor.viewport_id != H::ROOT_VIEWPORT
            || self.window.epoch != epoch
            || self.account.is_none()
        {
            return Err("Divider capture requires the authenticated main window and matching epoch".to_owned());
        }
        self.validate()
    }

    /// Returns an observed UI publication revision, not an exact renderer-image revision.
    pub fn validate(&self) -> Result<u64, String> {
        let generation = self.registry.capture_context.lock().unwrap_or_else(|e| e.into_inner());
        if generation.generation != self.context_generation {
            return Err("Argus capture privacy context was retired".to_owned());
        }
        if self.account.as_ref().is_some_and(|account| !H::account_is_active(account)) {
            return Err("Argus capture account was revoked".to_owned());
        }
        let state = self.registry.inner.lock().unwrap_or_else(|e| e.into_inner());
        validate_capture_registration(&state, &self.window)?;
        Ok(self.window.revision())
    }
}

fn validate_capture_registration<H: WireHost>(state: &WindowRegistryState<H>, window: &RegisteredWindow<H>) -> Result<(), String> {
    let current = state.windows.get(&window.descriptor.window_id)
        .ok_or_else(|| "Argus capture window is no longer registered".to_owned())?;
    if current.epoch != window.epoch
        || current.descriptor.viewport_id != window.descriptor.viewport_id
        || current.descriptor.title != window.descriptor.title
        || !Arc::ptr_eq(&current.live, &window.live)
        || !Arc::ptr_eq(&current.snapshot, &window.snapshot)
        || !Arc::ptr_eq(&current.channel, &window.channel)
    {
        return Err("Argus capture window registration changed".to_owned());
    }
    window.validate_live_publication()
}

/// Drawing the UI once more for the model costs a whole frame, so it happens only for a client that
/// asks or has just acted. One value per app, shared by the server and the frame loop.
#[doc(hidden)]
pub struct SnapshotDemand<H: WireHost> {
    /// Counts requests; `served` is the newest one that a pass started after its arrival has answered.
    pub requested: std::sync::atomic::AtomicU64,
    pub served: std::sync::atomic::AtomicU64,
    /// Set by the running app. Without an app behind the server nobody would answer a wait.
    live_root: Mutex<Option<H::Frame>>,
    /// The passes of the last second.
    pub passes: Mutex<std::collections::VecDeque<Instant>>,
    /// The frame before the current one ended with a pass, so the tree shows what is on screen.
    previous_frame_published: AtomicBool,
    just_acted: AtomicBool,
}

impl<H: WireHost> Default for SnapshotDemand<H> {
    fn default() -> Self {
        Self {
            requested: Default::default(),
            served: Default::default(),
            live_root: Default::default(),
            passes: Default::default(),
            previous_frame_published: Default::default(),
            just_acted: Default::default(),
        }
    }
}

#[doc(hidden)]
pub const SNAPSHOT_PASSES_PER_SECOND: usize = 5;
#[doc(hidden)]
pub const SNAPSHOT_PASS_SPACING: Duration = Duration::from_millis(200);
#[doc(hidden)]
pub const SNAPSHOT_WAIT: Duration = Duration::from_secs(2);

impl<H: WireHost> SnapshotDemand<H> {
    /// How long the next pass has to wait, or `None` when nobody needs one.
    #[doc(hidden)]
    pub fn wait_for_pass(&self, now: Instant, queued: bool, in_flight: bool) -> Option<Duration> {
        let just_acted = self.just_acted.swap(false, Ordering::AcqRel);
        if queued || just_acted {
            return Some(Duration::ZERO);
        }
        let asked = self.requested.load(Ordering::Acquire) > self.served.load(Ordering::Acquire);
        if !asked && !in_flight {
            return None;
        }
        let mut passes = self.passes.lock().unwrap_or_else(|e| e.into_inner());
        passes.retain(|pass| now.saturating_duration_since(*pass) < Duration::from_secs(1));
        if asked && passes.len() < SNAPSHOT_PASSES_PER_SECOND {
            return Some(Duration::ZERO);
        }
        Some(passes.back().map_or(Duration::ZERO, |last| {
            SNAPSHOT_PASS_SPACING.saturating_sub(now.saturating_duration_since(*last))
        }))
    }
}

/// The UI ends on owner change or on direct revocation, even while another client's
/// retirement callback is still running.
#[derive(Default)]
pub(crate) struct RegistryLifetime {
    pub(crate) retired: AtomicBool,
    pub(crate) revoked: std::sync::OnceLock<Arc<AtomicBool>>,
}

impl RegistryLifetime {
    pub(crate) fn is_retired(&self) -> bool {
        self.retired.load(Ordering::Acquire)
            || self.revoked.get().is_some_and(|flag| flag.load(Ordering::Acquire))
    }
}

pub struct WindowSnapshotRegistry<H: WireHost> {
    inner: Arc<Mutex<WindowRegistryState<H>>>,
    /// Once the plain host changes owners the old token and all its connections are permanently retired.
    pub(crate) lifetime: Arc<RegistryLifetime>,
    next_revision: Arc<std::sync::atomic::AtomicU64>,
    #[doc(hidden)]
    pub capture_context: Arc<Mutex<CaptureContext<H>>>,
    /// The host's own state of this registry; the egui host keeps its divider witness slot here.
    #[doc(hidden)]
    pub divider_witness: Arc<H::WindowState>,
    demand: Arc<SnapshotDemand<H>>,
}

impl<H: WireHost> Clone for WindowSnapshotRegistry<H> {
    fn clone(&self) -> Self {
        Self {
            inner: self.inner.clone(),
            lifetime: self.lifetime.clone(),
            next_revision: self.next_revision.clone(),
            capture_context: self.capture_context.clone(),
            divider_witness: self.divider_witness.clone(),
            demand: self.demand.clone(),
        }
    }
}

#[doc(hidden)]
pub struct CaptureContext<H: WireHost> {
    generation: u64,
    account: Option<Arc<H::Account>>,
    workspace_id: String,
    pub activation_readback: Option<Arc<H::Readback>>,
}

impl<H: WireHost> Default for CaptureContext<H> {
    fn default() -> Self {
        Self { generation: 0, account: None, workspace_id: String::new(), activation_readback: None }
    }
}

impl<H: WireHost> CaptureContext<H> {
    pub(crate) fn matches_owner(&self, account: Option<&Arc<H::Account>>, workspace_id: &str) -> bool {
        self.workspace_id == workspace_id && match (self.account.as_ref(), account) {
            (Some(previous), Some(current)) => Arc::ptr_eq(previous, current),
            (None, None) => true,
            _ => false,
        }
    }

    fn retire(&mut self, state: &WindowRegistryState<H>) {
        self.activation_readback = None;
        let next = self.generation.checked_add(1);
        for window in state.windows.values() {
            window.published.store(false, Ordering::Release);
            if next.is_none() { window.live.store(false, Ordering::Release); }
        }
        if let Some(next) = next { self.generation = next; }
    }
}

struct WindowRegistryState<H: WireHost> {
    windows: std::collections::HashMap<String, RegisteredWindow<H>>,
    next_epoch: u64,
}

impl<H: WireHost> WindowSnapshotRegistry<H> {
    pub fn new(snapshot: Arc<Mutex<UiTreeSnapshot>>, channel: Arc<Mutex<ActionChannel<H>>>) -> Self {
        let root = RegisteredWindow {
            descriptor: ArgusWindowDescriptor { window_id: MAIN_WINDOW_ID.to_owned(), viewport_id: H::ROOT_VIEWPORT, title: HANDSHAKE_WINDOW_TITLE.to_owned() },
            epoch: 1, snapshot, channel, live: Arc::new(AtomicBool::new(true)),
            revision: Arc::new(std::sync::atomic::AtomicU64::new(0)), published: Arc::new(AtomicBool::new(false)), closing: Arc::new(AtomicBool::new(false)),
        };
        Self { inner: Arc::new(Mutex::new(WindowRegistryState { windows: std::collections::HashMap::from([(MAIN_WINDOW_ID.to_owned(), root)]), next_epoch: 2 })), lifetime: Arc::default(), next_revision: Arc::new(std::sync::atomic::AtomicU64::new(1)), capture_context: Arc::new(Mutex::new(CaptureContext::default())), divider_witness: Arc::default(), demand: Arc::default() }
    }

    /// Wait for a tree of the main window that was drawn after this call. An error never comes with an
    /// older tree. Returns at once when no app draws for this registry.
    #[doc(hidden)]
    pub async fn fresh_root_snapshot(&self) -> Result<(), String> {
        let live_root = self.demand.live_root.lock().unwrap_or_else(|e| e.into_inner()).clone();
        let Some(live_root) = live_root else { return Ok(()) };
        let ticket = self.demand.requested.fetch_add(1, Ordering::AcqRel) + 1;
        H::request_repaint(&live_root, H::ROOT_VIEWPORT);
        let deadline = Instant::now() + SNAPSHOT_WAIT;
        while self.demand.served.load(Ordering::Acquire) < ticket {
            if Instant::now() >= deadline {
                return Err("The app window did not draw a current state in time".to_owned());
            }
            tokio::time::sleep(Duration::from_millis(4)).await;
        }
        Ok(())
    }

    /// Called by the running app after each frame: how long the next pass for the model has to wait,
    /// or `None` when no client needs one.
    #[doc(hidden)]
    pub fn wait_for_snapshot_pass(&self, live_root: &H::Frame, queued: bool, in_flight: bool) -> Option<Duration> {
        self.demand.live_root.lock().unwrap_or_else(|e| e.into_inner()).get_or_insert_with(|| live_root.clone());
        self.demand.wait_for_pass(Instant::now(), queued, in_flight)
    }

    /// The newest request that a pass starting now answers.
    #[doc(hidden)]
    pub fn begin_snapshot_pass(&self) -> u64 {
        let mut passes = self.demand.passes.lock().unwrap_or_else(|e| e.into_inner());
        passes.push_back(Instant::now());
        if passes.len() > SNAPSHOT_PASSES_PER_SECOND { passes.pop_front(); }
        self.demand.requested.load(Ordering::Acquire)
    }

    #[doc(hidden)]
    pub fn finish_snapshot_pass(&self, answered: u64) {
        self.demand.served.fetch_max(answered, Ordering::AcqRel);
        self.demand.previous_frame_published.store(true, Ordering::Release);
    }

    /// The app stops drawing: nobody answers a wait any more. The context also holds this registry.
    #[doc(hidden)]
    pub fn release_live_root(&self) {
        self.demand.live_root.lock().unwrap_or_else(|e| e.into_inner()).take();
    }

    /// Whether the frame before this one ended with a pass. Only then may a queued action be checked
    /// against the tree and sent.
    #[doc(hidden)]
    pub fn take_previous_frame_published(&self) -> bool {
        self.demand.previous_frame_published.swap(false, Ordering::AcqRel)
    }

    #[doc(hidden)]
    pub fn note_model_acted(&self) { self.demand.just_acted.store(true, Ordering::Release); }

    #[doc(hidden)]
    pub fn admit_capture(&self, window: &RegisteredWindow<H>, expected_revision: u64) -> Result<WindowCaptureTicket<H>, String> {
        self.admit_capture_revision(window, Some(expected_revision)).map(|(_, ticket)| ticket)
    }

    #[doc(hidden)]
    pub fn admit_workspace_activation_readback(
        &self, window: &RegisteredWindow<H>, expected_revision: u64,
    ) -> Result<WorkspaceActivationReadbackTicket<H>, String> {
        if window.descriptor.window_id != MAIN_WINDOW_ID {
            return Err("Workspace activation readback requires the main window".to_owned());
        }
        let privacy = self.admit_capture(window, expected_revision)?;
        let binding = self.capture_context.lock().unwrap_or_else(|e| e.into_inner()).activation_readback.clone();
        let ticket = WorkspaceActivationReadbackTicket { privacy, binding };
        if !ticket.is_current() { return Err("Workspace activation readback context is stale".to_owned()); }
        Ok(ticket)
    }

    #[doc(hidden)]
    pub fn bind_workspace_activation_readback(
        &self, account: Arc<H::Account>, workspace_id: &str,
        operation_id: uuid::Uuid, generation: u64, backend: &str,
    ) -> bool {
        let mut context = self.capture_context.lock().unwrap_or_else(|e| e.into_inner());
        if context.workspace_id != workspace_id
            || !context.account.as_ref().is_some_and(|current| Arc::ptr_eq(current, &account))
        { context.activation_readback = None; return false; }
        if context.activation_readback.as_ref().is_some_and(|current| {
            H::readback_matches_original(current, &account, workspace_id, operation_id, generation, backend)
        }) { return true; }
        context.activation_readback = None;
        let Some(binding) = H::bind_readback(
            account, workspace_id.to_owned(), operation_id, generation, backend.to_owned(),
        ) else { return false; };
        context.activation_readback = Some(Arc::new(binding));
        true
    }

    #[doc(hidden)]
    pub fn clear_workspace_activation_readback(&self) {
        self.capture_context.lock().unwrap_or_else(|e| e.into_inner()).activation_readback = None;
    }

    /// Selectorless compatibility captures admit the actual current main publication atomically.
    #[doc(hidden)]
    pub fn admit_current_capture(&self, window: &RegisteredWindow<H>) -> Result<(u64, WindowCaptureTicket<H>), String> {
        self.admit_capture_revision(window, None)
    }

    fn admit_capture_revision(&self, window: &RegisteredWindow<H>, expected_revision: Option<u64>) -> Result<(u64, WindowCaptureTicket<H>), String> {
        let generation = self.capture_context.lock().unwrap_or_else(|e| e.into_inner());
        let state = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        validate_capture_registration(&state, window)?;
        let revision = window.revision();
        window.validate(expected_revision.unwrap_or(revision))?;
        if generation.account.as_ref().is_some_and(|account| !H::account_is_active(account)) {
            return Err("Argus capture account was revoked".to_owned());
        }
        Ok((revision, WindowCaptureTicket {
            registry: self.clone(), window: window.clone(), context_generation: generation.generation,
            account: generation.account.clone(),
        }))
    }

    /// Call before any account/private-state mutation. New admission waits for a fresh publication.
    pub fn retire_capture_context(&self) {
        let mut context = self.capture_context.lock().unwrap_or_else(|e| e.into_inner());
        let state = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        context.retire(&state);
    }

    /// Bind only the host's existing account revocation guard and actual workspace owner.
    /// Tickets read the same guard directly, without waiting for a UI/account poll.
    /// Returns whether the owner changed.
    pub fn bind_capture_owner(
        &self, account: Option<Arc<H::Account>>, workspace_id: &str,
    ) -> bool {
        let mut context = self.capture_context.lock().unwrap_or_else(|e| e.into_inner());
        if context.matches_owner(account.as_ref(), workspace_id) { return false; }
        let state = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        context.retire(&state);
        context.account = account;
        context.workspace_id = workspace_id.to_owned();
        true
    }

    pub fn register(&self, descriptor: ArgusWindowDescriptor<H>) -> Result<u64, String> {
        let root = self.get(MAIN_WINDOW_ID)?;
        let seed = root.snapshot.lock().unwrap_or_else(|e| e.into_inner()).clone();
        let mut state = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if descriptor.window_id.is_empty() || descriptor.title.is_empty() { return Err("Argus window descriptor is empty".to_owned()); }
        if let Some(window) = state.windows.get(&descriptor.window_id) {
            if window.descriptor.viewport_id != descriptor.viewport_id || window.descriptor.title != descriptor.title {
                return Err("Argus window descriptor changed without unregister".to_owned());
            }
            return Ok(window.epoch);
        }
        if descriptor.viewport_id == H::ROOT_VIEWPORT || state.windows.len() >= 32
            || state.windows.values().any(|w| w.descriptor.viewport_id == descriptor.viewport_id) {
            return Err("Argus viewport is already registered or registry is full".to_owned());
        }
        let epoch = state.next_epoch;
        state.next_epoch = epoch.checked_add(1).ok_or("Argus window epoch exhausted")?;
        let window = RegisteredWindow {
            descriptor: descriptor.clone(), epoch,
            snapshot: Arc::new(Mutex::new(seed)),
            channel: Arc::new(Mutex::new(ActionChannel::new())),
            live: Arc::new(AtomicBool::new(true)), revision: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            published: Arc::new(AtomicBool::new(false)), closing: Arc::new(AtomicBool::new(false)),
        };
        state.windows.insert(descriptor.window_id, window);
        Ok(epoch)
    }

    #[doc(hidden)]
    pub fn get(&self, window_id: &str) -> Result<RegisteredWindow<H>, String> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner()).windows.get(window_id).cloned().ok_or_else(|| "Unknown Argus window".to_owned())
    }

    #[doc(hidden)]
    pub fn by_viewport(&self, viewport: H::Viewport) -> Option<RegisteredWindow<H>> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner()).windows.values().find(|w| w.descriptor.viewport_id == viewport).cloned()
    }

    pub fn list(&self) -> Vec<ArgusWindowListing> {
        let state = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let mut windows: Vec<_> = state.windows.values().map(|w| ArgusWindowListing {
            window_id: w.descriptor.window_id.clone(),
            viewport_id: format!("{:?}", w.descriptor.viewport_id),
            title: w.descriptor.title.clone(),
            epoch: w.epoch,
            revision: w.revision(),
            snapshot_available: w.published.load(Ordering::Acquire),
            closing: w.closing.load(Ordering::Acquire),
        }).collect();
        windows.sort_by(|a, b| a.window_id.cmp(&b.window_id));
        windows
    }

    pub fn install_output_plugin(&self, ctx: &H::Frame) {
        H::install_output_plugin(self, ctx);
    }

    /// The revision names one state of the window: publishing an unchanged tree keeps it.
    #[doc(hidden)]
    pub fn note_root_snapshot_locked(&self, production_ctx: Option<&H::Frame>, changed: bool) {
        let published = self.get(MAIN_WINDOW_ID).is_ok_and(|root| root.published.load(Ordering::Acquire));
        if changed || !published { self.note_root_publication_locked(production_ctx); }
    }

    pub fn note_root_publication_locked(&self, production_ctx: Option<&H::Frame>) {
        let _capture_context = self.capture_context.lock().unwrap_or_else(|e| e.into_inner());
        if production_ctx.is_some_and(|ctx| H::current_viewport(ctx) != H::ROOT_VIEWPORT) { return; }
        if let Ok(root) = self.get(MAIN_WINDOW_ID) {
            if let Ok(revision) = self.next_revision.fetch_update(Ordering::AcqRel, Ordering::Acquire, |v| v.checked_add(1)) {
                root.revision.store(revision, Ordering::Release);
                root.published.store(true, Ordering::Release);
            } else { root.live.store(false, Ordering::Release); }
        }
    }

    /// Take a window's tree out of publication: nothing reads or acts on it until the host publishes again.
    pub fn withdraw_publication(&self, window: &RegisteredWindow<H>) {
        let mut snapshot = window.snapshot.lock().unwrap_or_else(|e| e.into_inner());
        let mut channel = window.channel.lock().unwrap_or_else(|e| e.into_inner());
        window.published.store(false, Ordering::Release);
        *snapshot = empty_snapshot();
        channel.cancel_pending_actions();
    }

    #[doc(hidden)]
    pub fn publish_revision(&self, window: &RegisteredWindow<H>) -> bool {
        let _capture_context = self.capture_context.lock().unwrap_or_else(|e| e.into_inner());
        match self.next_revision.fetch_update(Ordering::AcqRel, Ordering::Acquire, |v| v.checked_add(1)) {
            Ok(revision) => { window.revision.store(revision, Ordering::Release); window.published.store(true, Ordering::Release); true }
            Err(_) => { window.live.store(false, Ordering::Release); false }
        }
    }

    pub fn pump_viewport_input(&self, ctx: &H::Frame, window_id: &str, admit_new: bool) -> Result<bool, String> {
        let window = self.get(window_id)?;
        if window.descriptor.viewport_id == H::ROOT_VIEWPORT || H::current_viewport(ctx) != window.descriptor.viewport_id { return Err("Argus child viewport identity mismatch".to_owned()); }
        if !window.live.load(Ordering::Acquire) || !window.published.load(Ordering::Acquire) { return Ok(false); }
        let snapshot = window.snapshot.lock().unwrap_or_else(|e| e.into_inner()).clone();
        let events = {
            let mut channel = window.channel.lock().unwrap_or_else(|e| e.into_inner());
            if H::has_operator_input(ctx) { channel.reject_queued_for_operator_input(); Vec::new() }
            else if admit_new && !window.closing.load(Ordering::Acquire) && window.live.load(Ordering::Acquire) {
                channel.drain_revalidated_into_surface_events(&snapshot, ctx, window.descriptor.viewport_id, window.epoch)
            } else { Vec::new() }
        };
        if !events.is_empty() { H::push_events(ctx, events); }
        Ok(self.has_pending_actions(window_id))
    }

    pub fn has_pending_actions(&self, window_id: &str) -> bool {
        self.get(window_id).map(|w| w.channel.lock().unwrap_or_else(|e| e.into_inner()).pending() > 0).unwrap_or(false)
    }

    pub fn begin_close(&self, window_id: &str) {
        if let Ok(window) = self.get(window_id) {
            let channel = window.channel.lock().unwrap_or_else(|e| e.into_inner());
            window.closing.store(true, Ordering::Release);
            drop(channel);
        }
    }

    pub fn is_close_ready(&self, window_id: &str) -> bool { !self.has_pending_actions(window_id) }

    pub fn unregister(&self, window_id: &str) {
        if window_id == MAIN_WINDOW_ID { return; }
        let window = self.inner.lock().unwrap_or_else(|e| e.into_inner()).windows.remove(window_id);
        if let Some(window) = window {
            let mut channel = window.channel.lock().unwrap_or_else(|e| e.into_inner());
            window.live.store(false, Ordering::Release);
            channel.cancel_pending_actions();
            drop(channel);
            H::forget_window(&window, &self.divider_witness);
        }
    }

    #[doc(hidden)]
    pub fn cancel_all(&self) {
        let windows: Vec<_> = self.inner.lock().unwrap_or_else(|e| e.into_inner()).windows.values().cloned().collect();
        for window in windows {
            let mut channel = window.channel.lock().unwrap_or_else(|e| e.into_inner());
            window.live.store(false, Ordering::Release);
            window.closing.store(true, Ordering::Release);
            channel.cancel_pending_actions();
            drop(channel);
            H::forget_window(&window, &self.divider_witness);
        }
    }
}
