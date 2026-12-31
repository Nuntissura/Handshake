//! What the action port needs from a host, and the effect ticket that ties one dispatched request to the frame it was
//! sent into. Moved out of the egui host; [`ActionHost`] names what was egui-specific.

use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc, Mutex, MutexGuard, PoisonError, Weak,
};
use std::time::Instant;

use semantic_snapshot::is_sensitive_author_id;

use crate::channel::wipe_action_request;

/// The most reservations one viewport holds, and all viewports of one context together.
const MAX_VIEWPORT_RESERVATIONS: usize = 256;
const MAX_CONTEXT_RESERVATIONS: usize = 32 * MAX_VIEWPORT_RESERVATIONS;

/// The secret inputs a handler may acknowledge by their exact value.
const SECRET_SET_VALUE_AUTHOR_IDS: [&str; 3] = [
    "settings.cloud.byok.anthropic.key",
    "settings.cloud.byok.openai.key",
    "account.password",
];

/// The host of one desktop UI. It is a marker type: every method takes the context it acts on.
pub trait ActionHost: Clone + Copy + Default + std::fmt::Debug + Send + Sync + 'static {
    /// The UI context live frames are drawn by. Equality means the same context.
    type Frame: Clone + PartialEq + Send + Sync + 'static;
    /// One window of that context.
    type Viewport: Copy + Eq + std::hash::Hash + std::fmt::Debug + Send + Sync + 'static;
    /// What the host puts into a frame's input for one request.
    type Event;

    /// The main window.
    const ROOT_VIEWPORT: Self::Viewport;

    /// The window the frame being drawn belongs to.
    fn current_viewport(frame: &Self::Frame) -> Self::Viewport;
    /// The number of completed frames of a window.
    fn frame_number(frame: &Self::Frame, viewport: Self::Viewport) -> u64;
    /// The input event carrying one request.
    fn action_event(request: accesskit::ActionRequest) -> Self::Event;
    /// Whether this exact request is in the input of the frame being drawn.
    fn frame_has_request(frame: &Self::Frame, request: &accesskit::ActionRequest) -> bool;
    /// A copy of the reservations kept with the context.
    fn reservations(frame: &Self::Frame) -> Reservations<Self>;
    /// Change the reservations kept with the context, atomically for that context.
    fn update_reservations<R>(frame: &Self::Frame, change: impl FnOnce(&mut Reservations<Self>) -> R) -> R;
    /// Value rules only the host knows (key chords, editor caps), for `settings-keybind-row-*` and `wiki.edit-area.*`.
    /// `Err` is the reason shown to the caller.
    fn validate_value(author_id: &str, value: &str) -> Result<(), String>;
}

/// The reservations of one context.
pub type Reservations<H> = Vec<ActionEffectReservation<H>>;

/// A handler signal owned by one existing ActionChannel transaction. Context data stores weak
/// reservations only; it never owns receipts or terminalizes them.
pub struct ActionEffectTicket<H: ActionHost> {
    context: H::Frame,
    viewport: H::Viewport,
    receipt_id: u64,
    author_id: String,
    request: accesskit::ActionRequest,
    dispatched_frame: u64,
    deadline: Instant,
    live: AtomicBool,
    acknowledged: AtomicBool,
    secret_mutation: AtomicBool,
    allow_target_transition: AtomicBool,
    /// Why the host did not act on this request, when it said so. Whoever sets `acknowledged` holds this lock, so a
    /// ticket is never both signalled and declined.
    declined: Mutex<Option<&'static str>>,
    epoch: u64,
}

/// One reserved target of one dispatched request.
#[derive(Debug, Clone)]
pub struct ActionEffectReservation<H: ActionHost> {
    ticket: Weak<ActionEffectTicket<H>>,
    author_id: String,
    dispatched_frame: u64,
    viewport: H::Viewport,
}

impl<H: ActionHost> ActionEffectTicket<H> {
    fn is_live(&self) -> bool {
        self.live.load(Ordering::Acquire) && Instant::now() < self.deadline
    }

    pub fn secret_mutation_acknowledged(&self) -> bool {
        self.secret_mutation.load(Ordering::Acquire)
    }

    pub fn allows_target_transition(&self) -> bool {
        self.allow_target_transition.load(Ordering::Acquire)
    }

    /// Whether the handler signalled this request at all, whatever frame is being drawn.
    pub fn signalled(&self) -> bool {
        self.acknowledged.load(Ordering::Acquire)
    }

    fn refusal(&self) -> MutexGuard<'_, Option<&'static str>> {
        self.declined.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Why the host declined this request, if it did. `window` names a registered window and its epoch, as for
    /// [`Self::signal_awaits_later_frame`].
    pub fn declined(
        &self,
        frame: &H::Frame,
        receipt_id: u64,
        window: Option<(H::Viewport, u64)>,
    ) -> Option<&'static str> {
        let exact = self.receipt_id == receipt_id
            && self.context == *frame
            && window.map_or(H::current_viewport(frame) == self.viewport, |(viewport, epoch)| {
                self.viewport == viewport && self.epoch == epoch
            })
            && self.is_live();
        if exact { *self.refusal() } else { None }
    }

    pub fn release(&self) {
        self.live.store(false, Ordering::Release);
        self.acknowledged.store(false, Ordering::Release);
        self.secret_mutation.store(false, Ordering::Release);
        self.allow_target_transition.store(false, Ordering::Release);
        *self.refusal() = None;
    }

    pub fn acknowledged_after_frame(&self, frame: &H::Frame, receipt_id: u64) -> bool {
        self.receipt_id == receipt_id
            && self.context == *frame
            && H::current_viewport(frame) == self.viewport
            && self.is_live()
            && self.acknowledged.load(Ordering::Acquire)
            && H::frame_number(frame, self.viewport) > self.dispatched_frame
    }

    /// The same for a registered window of this registration `epoch`; the caller has checked that it is live.
    pub fn acknowledged_after_surface_frame(
        &self,
        frame: &H::Frame,
        receipt_id: u64,
        viewport: H::Viewport,
        epoch: u64,
    ) -> bool {
        self.receipt_id == receipt_id
            && self.context == *frame
            && self.epoch == epoch
            && self.viewport == viewport
            && self.is_live()
            && self.acknowledged.load(Ordering::Acquire)
            && H::frame_number(frame, self.viewport) > self.dispatched_frame
    }

    /// The handler signalled, but the frame it was dispatched into is not completed yet: the signal counts from a
    /// later frame on. `window` names a registered window and its epoch, as for
    /// [`Self::acknowledged_after_surface_frame`].
    pub fn signal_awaits_later_frame(
        &self,
        frame: &H::Frame,
        receipt_id: u64,
        window: Option<(H::Viewport, u64)>,
    ) -> bool {
        self.receipt_id == receipt_id
            && self.context == *frame
            && window.map_or(H::current_viewport(frame) == self.viewport, |(viewport, epoch)| {
                self.viewport == viewport && self.epoch == epoch
            })
            && self.is_live()
            && self.acknowledged.load(Ordering::Acquire)
            && H::frame_number(frame, self.viewport) == self.dispatched_frame
    }
}

/// Admit only the actual root raw-input viewport. Unknown/child viewports never acquire a root
/// reservation or receive an injected event through this bridge.
pub fn register_action_effect<H: ActionHost>(
    frame: &H::Frame,
    viewport: H::Viewport,
    receipt_id: u64,
    author_id: &str,
    request: &accesskit::ActionRequest,
    deadline: Instant,
) -> Option<Arc<ActionEffectTicket<H>>> {
    if viewport != H::ROOT_VIEWPORT || Instant::now() >= deadline {
        return None;
    }
    register_admitted_action_effect::<H>(frame, viewport, 0, receipt_id, author_id, request, deadline)
}

pub fn register_admitted_action_effect<H: ActionHost>(
    frame: &H::Frame,
    viewport: H::Viewport,
    epoch: u64,
    receipt_id: u64,
    author_id: &str,
    request: &accesskit::ActionRequest,
    deadline: Instant,
) -> Option<Arc<ActionEffectTicket<H>>> {
    if Instant::now() >= deadline {
        return None;
    }
    let ticket = Arc::new(ActionEffectTicket::<H> {
        context: frame.clone(),
        viewport,
        receipt_id,
        author_id: author_id.to_owned(),
        request: request.clone(),
        dispatched_frame: H::frame_number(frame, viewport),
        deadline,
        live: AtomicBool::new(true),
        acknowledged: AtomicBool::new(false),
        secret_mutation: AtomicBool::new(false),
        allow_target_transition: AtomicBool::new(false),
        declined: Mutex::new(None),
        epoch,
    });
    H::update_reservations(frame, |reservations| {
        // A released weak handle is unroutable, but its current-frame tombstone prevents the
        // identical old AccessKit event from being attributed to a new receipt/channel epoch.
        reservations.retain(|entry| {
            entry.viewport != viewport
                || entry.dispatched_frame == ticket.dispatched_frame
                || entry.ticket.upgrade().is_some_and(|ticket| ticket.is_live())
        });
        if reservations.len() >= MAX_CONTEXT_RESERVATIONS
            || reservations.iter().filter(|entry| entry.viewport == viewport).count() >= MAX_VIEWPORT_RESERVATIONS
            || reservations
                .iter()
                .any(|entry| entry.viewport == viewport && entry.author_id == author_id)
        {
            return None;
        }
        reservations.push(ActionEffectReservation {
            ticket: Arc::downgrade(&ticket),
            author_id: author_id.to_owned(),
            dispatched_frame: ticket.dispatched_frame,
            viewport,
        });
        Some(ticket)
    })
}

/// Signal the exact dispatched request only after the named production handler applies its effect.
/// A signal remains nonterminal until the channel observes a later completed live frame.
pub fn acknowledge_action_effect<H: ActionHost>(frame: &H::Frame, author_id: &str) {
    acknowledge_action_effect_with_policy::<H>(frame, author_id, false);
}

/// Opt in only after a click's applied host effect intentionally disables or removes its control.
pub fn acknowledge_action_effect_allow_target_transition<H: ActionHost>(frame: &H::Frame, author_id: &str) {
    acknowledge_action_effect_with_policy::<H>(frame, author_id, true);
}

fn acknowledge_action_effect_with_policy<H: ActionHost>(frame: &H::Frame, author_id: &str, allow_transition: bool) {
    let viewport = H::current_viewport(frame);
    let reservations = H::reservations(frame);
    for ticket in reservations.iter().filter_map(|entry| entry.ticket.upgrade()) {
        if ticket.context == *frame
            && ticket.viewport == viewport
            && ticket.author_id == author_id
            && ticket.is_live()
            && H::frame_number(frame, viewport) == ticket.dispatched_frame
            && H::frame_has_request(frame, &ticket.request)
        {
            let declined = ticket.refusal();
            if declined.is_none() {
                if allow_transition && ticket.request.action == accesskit::Action::Click {
                    ticket.allow_target_transition.store(true, Ordering::Release);
                }
                ticket.acknowledged.store(true, Ordering::Release);
            }
        }
    }
}

/// The host knows it did not act on this exact dispatched request, and says why: the receipt is then rejected with
/// that reason, whatever the tree shows afterwards. The checks are those of a signal, with the request itself in
/// place of its author id, so a host can decline a request whose target it no longer finds. A signalled request is
/// not declined and a declined one is not signalled: the first word stays.
pub fn decline_action_effect<H: ActionHost>(
    frame: &H::Frame,
    request: &accesskit::ActionRequest,
    reason: &'static str,
) {
    let viewport = H::current_viewport(frame);
    let reservations = H::reservations(frame);
    for ticket in reservations.iter().filter_map(|entry| entry.ticket.upgrade()) {
        if ticket.context == *frame
            && ticket.viewport == viewport
            && ticket.request == *request
            && ticket.is_live()
            && H::frame_number(frame, viewport) == ticket.dispatched_frame
            && H::frame_has_request(frame, &ticket.request)
        {
            let mut declined = ticket.refusal();
            if declined.is_none() && !ticket.acknowledged.load(Ordering::Acquire) {
                *declined = Some(reason);
            }
        }
    }
}

/// A secret input has no observable value: its handler proves the mutation by the exact value it now owns.
pub fn acknowledge_secret_set_value<H: ActionHost>(
    frame: &H::Frame,
    author_id: &str,
    node_id: u64,
    owned_value: &str,
) {
    if !is_sensitive_author_id(author_id) || !SECRET_SET_VALUE_AUTHOR_IDS.contains(&author_id) {
        return;
    }
    let viewport = H::current_viewport(frame);
    let reservations = H::reservations(frame);
    for ticket in reservations.iter().filter_map(|entry| entry.ticket.upgrade()) {
        if ticket.context != *frame
            || ticket.viewport != viewport
            || ticket.author_id != author_id
            || !ticket.is_live()
            || H::frame_number(frame, viewport) != ticket.dispatched_frame
            || ticket.request.action != accesskit::Action::SetValue
            || ticket.request.target.0 != node_id
        {
            continue;
        }
        let exact_mutation = matches!(&ticket.request.data,
            Some(accesskit::ActionData::Value(requested)) if requested.as_ref() == owned_value)
            && H::frame_has_request(frame, &ticket.request);
        let declined = ticket.refusal();
        if exact_mutation && declined.is_none() {
            ticket.secret_mutation.store(true, Ordering::Release);
            ticket.acknowledged.store(true, Ordering::Release);
        }
    }
}

impl<H: ActionHost> std::fmt::Debug for ActionEffectTicket<H> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ActionEffectTicket")
            .field("receipt_id", &self.receipt_id)
            .field("author_id", &self.author_id)
            .field("viewport", &self.viewport)
            .field("epoch", &self.epoch)
            .finish_non_exhaustive()
    }
}

impl<H: ActionHost> Drop for ActionEffectTicket<H> {
    fn drop(&mut self) {
        wipe_action_request(&mut self.request);
    }
}
