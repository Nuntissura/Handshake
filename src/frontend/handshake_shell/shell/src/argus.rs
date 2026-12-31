//! Argus uses the program's window book, accessibility trees and presented Vulkan surfaces.
//! The caller owns the wire server, account binding and content.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{sync_channel, Receiver, TrySendError};
use std::sync::{Arc, OnceLock};
use std::task::Poll;
use std::time::{Duration, Instant};

use frame_capture::{
    CaptureFailure, CaptureProvider, CapturePump, PixelFormat, RawFrame, CAPTURE_DEADLINE, MAX_FRAME_BYTES,
};
use handshake_diag_ring::{DiagEvent, DiagEventCode, DiagPhase, DiagSeverity};
use handshake_internal_diagnostics::TypedRecorder;
use handshake_shell_accessibility::{
    AccessRequest, AccessTarget, Accessibility, RequestData, SemanticFrame,
};
use handshake_shell_surface::Shell;
use handshake_shell_window::{
    Attribution, DispatchedWake, LaneWaker, Refusal, WakeLane, WindowEvent, WindowKey,
};
use handshake_vulkan_renderer::AttachmentFormat;
use mcp_wire::argus::MAIN_WINDOW_ID;
use mcp_wire::diagnostics::{ArgusOperation, ArgusOutcome};
use mcp_wire::plain::{AttributedRequest, PlainHost, PlainUi};
use mcp_wire::server::SwarmMcpServer;
use semantic_snapshot::WindowGeometry;

use crate::heartbeat::DeviceLossRing;
use crate::WindowKind;

/// The same owner supplies the tree and handles assistive and model requests on the UI thread.
pub trait ArgusContent {
    /// Current semantic frame for the main window or a detached window.
    fn frame(&mut self, id: &str) -> SemanticFrame;

    /// True only when the owner applied the requested effect.
    fn apply(&mut self, id: &str, request: &AccessRequest) -> bool;

    /// Additional Operator input known to the content owner in this frame.
    fn operator_input(&self, _id: &str) -> bool {
        false
    }

    /// Passwords are never published. Verify the resulting value locally.
    fn secret_matches(&self, _id: &str, _author: &str, _value: &str) -> bool {
        false
    }
}

struct Window {
    id: String,
    presented: u64,
    refresh: bool,
    drain: std::cell::Cell<bool>,
}

struct Pending {
    key: WindowKey,
    revision: u64,
    renderer: String,
    started: Instant,
}

struct Presenter<'a> {
    shell: &'a Shell<'a>,
    windows: &'a BTreeMap<WindowKey, Window>,
}

impl CaptureProvider for Presenter<'_> {
    type Pending = Pending;

    fn begin(&self, id: &str) -> Result<Pending, CaptureFailure> {
        let (&key, window) = self
            .windows
            .iter()
            .find(|(_, w)| w.id == id)
            .ok_or(CaptureFailure::WindowUnavailable)?;
        let state = self
            .shell
            .presentation(key)
            .filter(|state| !state.closing && !state.suspended)
            .ok_or(CaptureFailure::WindowUnavailable)?;
        let extent = state.swapchain.ok_or(CaptureFailure::Unavailable)?.extent;
        if u64::from(extent.width) * u64::from(extent.height) > (MAX_FRAME_BYTES / 4) as u64 {
            return Err(CaptureFailure::TooLarge);
        }
        // The surface copies the first successful present. Further presents can occur before settlement.
        let revision = self
            .shell
            .control()
            .frame_progress(key)
            .and_then(|progress| progress.presented.checked_add(1))
            .ok_or(CaptureFailure::Unavailable)?;
        if window.drain.get() {
            return Err(CaptureFailure::Busy);
        }
        self.shell.capture_next(key).map_err(|refusal| match refusal {
            Refusal::CaptureOutstanding => CaptureFailure::Busy,
            Refusal::UnknownWindow => CaptureFailure::WindowUnavailable,
            _ => CaptureFailure::Readback(refusal.code()),
        })?;
        Ok(Pending {
            key,
            revision,
            renderer: format!("vulkan {}", self.shell.owner().identity().name),
            started: Instant::now(),
        })
    }

    fn poll(&self, pending: &mut Pending) -> Poll<Result<RawFrame, CaptureFailure>> {
        let Some(window) = self.windows.get(&pending.key) else {
            return Poll::Ready(Err(CaptureFailure::WindowUnavailable));
        };
        let Some(result) = self.shell.take_capture(pending.key) else {
            if !self.shell.capture_outstanding(pending.key) {
                return Poll::Ready(Err(CaptureFailure::Unavailable));
            }
            if pending.started.elapsed() >= CAPTURE_DEADLINE {
                // Release the worker while the surface settles. Drain the late result on this key.
                window.drain.set(true);
                return Poll::Ready(Err(CaptureFailure::TimedOut));
            }
            return Poll::Pending;
        };
        let frame = result.map_err(|error| CaptureFailure::Readback(error.code()))?;
        let format = match frame.format {
            AttachmentFormat::Rgba8Unorm | AttachmentFormat::Rgba8Srgb => PixelFormat::Rgba8,
            AttachmentFormat::Bgra8Unorm | AttachmentFormat::Bgra8Srgb => PixelFormat::Bgra8,
            AttachmentFormat::Rgba16Float => return Poll::Ready(Err(CaptureFailure::UnsupportedFormat)),
        };
        Poll::Ready(Ok(RawFrame {
            width: frame.extent.width,
            height: frame.extent.height,
            format,
            texels: frame.texels,
            renderer: std::mem::take(&mut pending.renderer),
            revision: pending.revision,
        }))
    }
}

const OBSERVATIONS: usize = 256;
type Note = (ArgusOperation, ArgusOutcome);

pub(crate) struct Observation(DiagEvent);

impl Observation {
    pub(crate) fn event(&self) -> DiagEvent {
        self.0
    }
}

/// Bind one program to one wire session. Install it in [`crate::ProgramConfig::argus`].
pub struct Argus {
    ui: PlainUi,
    content: Option<Box<dyn ArgusContent>>,
    windows: BTreeMap<WindowKey, Window>,
    detached: u64,
    captures: CapturePump<Pending>,
    lane: Option<WakeLane>,
    waker: Arc<OnceLock<LaneWaker>>,
    dirty: Arc<AtomicBool>,
    actions: Arc<AtomicBool>,
    notes: Receiver<Note>,
    dropped: Arc<AtomicU64>,
}

impl Drop for Argus {
    fn drop(&mut self) {
        // Also fence an already bound caller if startup failed before ShutdownBegan.
        if !self.ui.is_retired() {
            self.ui.retire();
        }
    }
}

impl Argus {
    /// Share the caller's live registry. Bind or revoke the account through that same UI.
    pub fn new(ui: PlainUi) -> Self {
        let waker = Arc::new(OnceLock::<LaneWaker>::new());
        let wake = waker.clone();
        let (send, notes) = sync_channel(OBSERVATIONS);
        let dropped = Arc::new(AtomicU64::new(0));
        let overflow = dropped.clone();
        ui.set_observer(Arc::new(move |op, outcome| match send.try_send((op, outcome)) {
            Ok(()) => {
                if let Some(lane) = wake.get() {
                    let _ = lane.wake(0);
                }
            }
            Err(TrySendError::Full(_)) => {
                overflow.fetch_add(1, Ordering::Relaxed);
            }
            Err(TrySendError::Disconnected(_)) => {}
        }));
        Self {
            ui,
            content: None,
            windows: BTreeMap::new(),
            detached: 0,
            captures: CapturePump::default(),
            lane: None,
            waker,
            dirty: Arc::default(),
            actions: Arc::default(),
            notes,
            dropped,
        }
    }

    /// Serve both main and detached captures through the existing wire permission and lease checks.
    /// The caller's runtime owns server shutdown.
    pub async fn serve(ui: &PlainUi) -> std::io::Result<SwarmMcpServer<PlainHost>> {
        ui.serve_presented().await
    }

    /// Install the window content owner before entering the loop.
    pub fn with_content(mut self, content: Box<dyn ArgusContent>) -> Self {
        self.content = Some(content);
        self
    }

    /// Notify the loop that the owner changed content. Calls coalesce.
    pub fn refresh(&self) -> Arc<dyn Fn() + Send + Sync> {
        let waker = self.waker.clone();
        let dirty = self.dirty.clone();
        Arc::new(move || {
            dirty.store(true, Ordering::Release);
            if let Some(lane) = waker.get() {
                let _ = lane.wake(0);
            }
        })
    }

    pub(crate) fn start(&mut self, lane: WakeLane) {
        let wake = lane.waker();
        let _ = self.waker.set(wake.clone());
        let actions = self.actions.clone();
        self.ui.set_waker(Arc::new(move || {
            actions.store(true, Ordering::Release);
            let _ = wake.wake(0);
        }));
        let wake = lane.waker();
        self.ui.captures().set_waker(Arc::new(move || {
            let _ = wake.wake(0);
        }));
        self.lane = Some(lane);
    }

    pub(crate) fn owns(&self, wake: &DispatchedWake<'_>) -> bool {
        self.lane.as_ref().is_some_and(|lane| lane.id() == wake.lane())
    }

    pub(crate) fn rearm(&self) {
        if let Some(lane) = &self.lane {
            let _ = lane.request(0, Duration::ZERO);
        }
    }

    pub(crate) fn open(&mut self, key: WindowKey, kind: WindowKind, title: &str) -> Option<SemanticFrame> {
        let id = if kind == WindowKind::Root {
            MAIN_WINDOW_ID.to_owned()
        } else {
            self.detached = self.detached.checked_add(1)?;
            format!("detached-{}", self.detached)
        };
        if self.ui.register(&id, title).is_err() {
            self.ui.retire();
            return None;
        }
        let frame = self.content.as_mut().map(|owner| owner.frame(&id));
        if self.ui.is_retired() {
            return None;
        }
        self.windows.insert(
            key,
            Window {
                id,
                presented: 0,
                refresh: false,
                drain: Default::default(),
            },
        );
        frame
    }

    pub(crate) fn close(&mut self, key: WindowKey) {
        if let Some(window) = self.windows.remove(&key) {
            self.ui.unregister(&window.id);
        }
    }

    pub(crate) fn retire(&self) {
        self.ui.retire();
    }

    pub(crate) fn shutdown(&mut self) -> u64 {
        self.retire();
        self.lane.take();
        self.dropped.load(Ordering::Relaxed)
    }

    fn retired(&mut self, access: &mut Accessibility) -> bool {
        if !self.ui.is_retired() {
            return false;
        }
        if self.content.take().is_some() {
            for &key in self.windows.keys() {
                let _ = access.update(key, SemanticFrame::default());
            }
        }
        true
    }

    pub(crate) fn turn(&mut self, shell: &Shell<'_>, access: &mut Accessibility) {
        let dirty = self.dirty.swap(false, Ordering::AcqRel);
        if !self.retired(access) && (self.actions.swap(false, Ordering::AcqRel) || dirty) {
            for (&key, window) in &mut self.windows {
                window.refresh |= dirty;
                let _ = shell.damage(key);
            }
        }
        let provider = Presenter {
            shell,
            windows: &self.windows,
        };
        let pending = self.captures.drive(&self.ui.captures(), &provider);
        let mut draining = false;
        for (&key, window) in &self.windows {
            if window.drain.get() {
                let _ = shell.take_capture(key);
                window.drain.set(shell.capture_outstanding(key));
                draining |= window.drain.get();
            }
        }
        if pending || draining {
            // The presenter consumes its own settlement wakes. Poll independently of redraw.
            if let Some(lane) = &self.lane {
                let _ = lane.request(0, Duration::from_millis(if pending { 10 } else { 100 }));
            }
        }
    }

    pub(crate) fn event(
        &mut self,
        shell: &Shell<'_>,
        access: &mut Accessibility,
        key: WindowKey,
        event: &WindowEvent,
    ) {
        if matches!(event, WindowEvent::Destroyed) {
            self.close(key);
            return;
        }
        if self.retired(access) {
            return;
        }
        let Some(window) = self.windows.get_mut(&key) else {
            return;
        };
        match event {
            WindowEvent::Key(_)
            | WindowEvent::Text(_)
            | WindowEvent::PointerMoved(_)
            | WindowEvent::PointerButton(_)
            | WindowEvent::Wheel(_)
            | WindowEvent::Contact(_)
            | WindowEvent::Ime(_)
            | WindowEvent::FilesDropped(_) => {
                self.ui.operator_input(&window.id);
                let _ = shell.damage(key);
            }
            WindowEvent::FrameDue { .. } => {
                let Some(progress) = shell.control().frame_progress(key) else {
                    return;
                };
                if progress.presented <= window.presented {
                    return;
                }
                window.presented = progress.presented;
                let Some(state) = shell.control().window_state(key) else {
                    return;
                };
                let Some(tree) = access.snapshot(key) else { return };
                let geometry = WindowGeometry {
                    physical_width: state.inner.width,
                    physical_height: state.inner.height,
                    scale: state.scale.factor(),
                };
                if !geometry.is_drawable() || self.ui.presented(&window.id, &tree, geometry).is_err() {
                    return;
                }
                let id = window.id.clone();
                if std::mem::take(&mut window.refresh) {
                    if let Some(owner) = self.content.as_mut() {
                        // The presenter already submitted this frame. Publish new content only
                        // after the next presentation, then revalidate queued requests against it.
                        let frame = owner.frame(&id);
                        if self.ui.is_retired() || access.update(key, frame).is_err() {
                            self.ui.retire();
                        } else {
                            let _ = shell.damage(key);
                        }
                        return;
                    }
                }
                if self.content.as_ref().is_some_and(|owner| owner.operator_input(&id)) {
                    self.ui.operator_input(&id);
                }
                let requests = self.ui.begin_attributed_frame(&id);
                if !requests.is_empty() {
                    for request in requests {
                        // Earlier callbacks in this burst can remove or replace a target.
                        let target = request.request.target;
                        let refused = match tree.nodes.iter().find(|(n, _)| *n == target) {
                            None => Err("the target is not in the presented tree"),
                            Some(original)
                                if !access
                                    .snapshot(key)
                                    .is_some_and(|now| now.nodes.contains(original)) =>
                            {
                                Err("the target was changed or removed earlier in this frame")
                            }
                            Some(_) => self.act(shell, access, key, &id, &request),
                        };
                        // What this host knows it did not carry out is rejected with the reason.
                        if let Err(reason) = refused {
                            self.ui.declined(&id, &request.request, reason);
                        }
                    }
                    // Even a refused request needs a later frame to settle its receipt.
                    let _ = shell.damage(key);
                }
            }
            _ => {}
        }
    }

    pub(crate) fn apply(
        &mut self,
        shell: &Shell<'_>,
        access: &mut Accessibility,
        request: &AccessRequest,
    ) -> bool {
        if self.ui.is_retired() {
            return false;
        }
        let key = request.window();
        let Some(window) = self.windows.get(&key) else {
            return false;
        };
        let Some(owner) = self.content.as_mut() else {
            return false;
        };
        if !owner.apply(&window.id, request) || self.ui.is_retired() {
            return false;
        }
        let frame = owner.frame(&window.id);
        if self.ui.is_retired() || access.update(key, frame).is_err() {
            self.ui.retire();
            return false;
        }
        shell.damage(key).is_ok()
    }

    /// `Err` is why nothing was carried out. `Ok` promises no effect: only a signal does.
    fn act(
        &mut self,
        shell: &Shell<'_>,
        access: &mut Accessibility,
        key: WindowKey,
        id: &str,
        action: &AttributedRequest,
    ) -> Result<(), &'static str> {
        let target = action.request.target;
        let Some(before) = access.snapshot(key) else {
            return Err("the window has no tree");
        };
        let Some((_, node)) = before.nodes.iter().find(|(n, _)| *n == target) else {
            return Err("the target is gone");
        };
        if node.is_disabled() {
            return Err("the target is disabled");
        }
        let Some(author) = node.author_id() else {
            return Err("the target has no author id");
        };
        if before.nodes.iter().any(|(n, other)| *n != target && other.author_id() == Some(author)) {
            return Err("the author id of the target is not unique");
        }
        let Some(node_key) = access.find_author(key, author) else {
            return Err("the target cannot be addressed");
        };
        let by = Attribution {
            actor: action.actor,
            session: action.session,
            correlation: action.correlation,
        };
        let data = action
            .value()
            .map(|value| RequestData::Value(value.to_owned()))
            .or_else(|| action.numeric_value().map(RequestData::NumericValue));
        if action.request.data.is_some() && data.is_none() {
            return Err("the request carries data this host cannot use");
        }
        let Ok(request) = access.model_action(
            key,
            by,
            shell.control().now(),
            AccessTarget::Node(node_key),
            action.request.action,
            data,
        ) else {
            return Err("the window did not take the request");
        };
        if !action.is_live() {
            return Err("the request is no longer live");
        }
        if !self.apply(shell, access, &request) {
            // The owner refused, or the frame after its effect failed: not known here.
            return Ok(());
        }
        if action.is_secret(node) {
            if let Some(value) = action.value() {
                if self
                    .content
                    .as_ref()
                    .is_some_and(|owner| owner.secret_matches(id, author, value))
                {
                    self.ui.applied_secret(id, author, target.0, value);
                }
            }
        } else if action.is_click()
            && !access.snapshot(key).is_some_and(|tree| {
                tree.nodes
                    .iter()
                    .any(|(n, node)| *n == target && !node.is_disabled())
            })
        {
            self.ui.applied_removing_target(id, author);
        } else {
            self.ui.applied(id, author);
        }
        Ok(())
    }

    pub(crate) fn record(&self, recorder: &TypedRecorder, ring: Option<&DeviceLossRing>, origin: Instant) {
        for (operation, outcome) in self.notes.try_iter().take(OBSERVATIONS) {
            let (phase, severity) = match outcome {
                ArgusOutcome::Accepted | ArgusOutcome::Completed => (DiagPhase::End, DiagSeverity::Info),
                _ => (DiagPhase::Degraded, DiagSeverity::Warn),
            };
            let mut recording = recorder.lock_recording();
            let event = DiagEvent::generic(
                DiagEventCode::Other,
                phase,
                severity,
                0,
                recording.next_observation_sequence(),
                operation as u64,
                outcome as u64,
                0,
                u64::try_from(origin.elapsed().as_nanos()).unwrap_or(u64::MAX),
            );
            recording.append_ordinary(event);
            if let Some(ring) = ring {
                ring.publish_argus(Observation(event));
            }
        }
    }
}
