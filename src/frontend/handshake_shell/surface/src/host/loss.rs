//! A lost device and its recovery (MT-214 AC214-9): every window's surface is released at once, then, on the presenter's
//! own timer, the owner replaces the device on a thread of its own (`away.rs`), each window's claim moves onto it, a surface and swapchain are made on it
//! and each window is asked for a frame. Nothing waits for the device, a refusal that can pass is looked at again a
//! bounded number of times (`recovery.rs`). A window opened meanwhile waits, and gets its claim and surface with
//! them. When no device comes back nothing else renders: the application is told
//! ([`DeviceEvent::GaveUp`]) and ends with a typed outcome.
//!
//! The owner's rules are followed as they are written (MT-203): the surface is an owner resource of the claim, so it is
//! let go before the claim moves (`RebindRefusal::ResourcesHeld`); the owner marks a generation lost only from what it
//! observes, so the presenter asks it to look (`GpuOwner::poll`) before it asks to rebind; a device that clients still
//! hold is set aside by the owner and destroyed with its last holder, which is not waited for.

use std::sync::Arc;
use std::time::Instant;

use handshake_shell_window::{Control, PhysicalSize, WakeLane, WindowKey};
use handshake_vulkan_renderer::{
    DeviceFault, DeviceRebindRefusal, OwnerSurface, PresentRefusal, RebindRefusal, SwapchainStatus,
};

use super::{loss_generation, Away, Core};
use crate::decide::{Need, Swap, Tried};
use crate::error::PresentError;
use crate::recovery::{DeviceEvent, DeviceState, GaveUp, Loss, Next, Recovery};
use crate::slot::{swapchain_request, Capture, Slot};
use crate::target::ShellWindowTarget;

/// The number of the new device.
pub(super) type Replaced = Result<u64, DeviceRebindRefusal>;

/// What came back from the thread that made the first swapchain on a new device.
pub(super) struct FirstSwapchain {
    window: WindowKey,
    surface: OwnerSurface,
    inner: PhysicalSize,
    made: Result<SwapchainStatus, PresentRefusal>,
}

/// How one window's move onto the new device ended.
enum Moved {
    /// It has a surface on the new device and was asked for a frame.
    Drawing,
    /// The new generation was lost already.
    Lost(u64),
    /// Something that can pass keeps it from moving: the owner's key.
    Waiting(RebindRefusal),
    /// The window's typed failure has been recorded.
    Failed,
}

impl Moved {
    fn surface_failure(error: PresentError) -> Self {
        error.lost_generation().map_or(Self::Failed, Self::Lost)
    }
}

/// A window already on the replacement may be drawing while its peer retries.
fn waiting_on_lost_content(lost: bool, retire: impl FnOnce() -> bool) -> bool {
    lost && !retire()
}

impl Core {
    pub(crate) fn device_state(&self) -> DeviceState {
        self.recovery.get().state()
    }

    pub(super) fn take_device_events(&self) -> Vec<DeviceEvent> {
        std::mem::take(&mut *self.device_events.borrow_mut())
    }

    fn tell(&self, event: DeviceEvent) {
        self.device_events.borrow_mut().push(event);
    }

    fn recover<R>(&self, change: impl FnOnce(&mut Recovery) -> R) -> R {
        let mut recovery = self.recovery.get();
        let answer = change(&mut recovery);
        self.recovery.set(recovery);
        self.count(|report| report.device = recovery.state());
        answer
    }

    /// A frame was presented: the losses in a row begin again.
    pub(super) fn note_presented(&self) {
        if self.device_state() == DeviceState::Healthy {
            self.recover(Recovery::presented);
        }
    }

    /// The owner reported the device lost, `generation` when the report named it. Every window's frame says so, but one
    /// recovery follows. Call it with no slot borrowed.
    pub(super) fn device_lost(&self, generation: Option<u64>) {
        match self.recover(|recovery| recovery.lost(generation)) {
            Loss::Already | Loss::Stale => {}
            Loss::Begin => {
                self.count(|report| report.device_losses += 1);
                self.release_for_loss();
                self.tell(DeviceEvent::Lost { generation });
                self.schedule.borrow_mut().arm(Need::Rebind, Instant::now());
            }
            Loss::GaveUp(why) => {
                self.count(|report| report.device_losses += 1);
                self.release_for_loss();
                self.tell(DeviceEvent::Lost { generation });
                self.gave_up(why);
            }
        }
    }

    /// Every window lets go of its surface; what cannot survive ends with a typed outcome.
    fn release_for_loss(&self) {
        for slot in self.all_slots() {
            let mut slot = slot.borrow_mut();
            let pending = matches!(slot.capture, Capture::Pending(_));
            if slot.lose() {
                self.count(|report| report.surfaces_released += 1);
            }
            if pending {
                self.count(|report| report.captures_lost += 1);
            }
            self.schedule.borrow_mut().cancel(Need::Frame(slot.key));
        }
    }

    fn gave_up(&self, why: GaveUp) {
        self.schedule.borrow_mut().cancel(Need::Rebind);
        self.tell(DeviceEvent::GaveUp(why));
    }

    /// Look again later, or give up when the looks are used.
    fn retry(&self, key: &'static str) {
        self.count(|report| report.rebind_looks += 1);
        match self.recover(|recovery| recovery.refused(key)) {
            Next::Retry(delay) => self
                .schedule
                .borrow_mut()
                .arm(Need::Rebind, Instant::now() + delay),
            Next::GaveUp(why) => self.gave_up(why),
        }
    }

    /// Begin one try to replace the device; [`Self::replacement_step`] goes on when it is over.
    pub(super) fn rebind_step(&self) {
        if self.device_state() != DeviceState::Recovering || self.replacement.borrow().is_some() {
            return;
        }
        // The owner marks a generation lost only from what it observes itself: let it look first.
        if let Err(DeviceFault::Lost { generation }) = self.owner.poll() {
            self.device_lost(Some(generation));
            if self.device_state() != DeviceState::Recovering {
                return;
            }
        }
        // Check every lost slot, even if an earlier one is still waiting.
        let mut waiting = false;
        for entry in self.all_slots() {
            let mut slot = entry.borrow_mut();
            waiting |= waiting_on_lost_content(slot.lost, || slot.let_content_go());
        }
        if waiting {
            return self.retry("content_retirement");
        }
        // A new device is new graphics work: a permission that ended opens none.
        if !self.still_permitted() {
            return;
        }
        // Its surface, lost with the device, must be back first; the step after it comes here again.
        if self.first_swapchain.borrow().is_some() {
            return;
        }
        let waker = self.away_lane.borrow().as_ref().map(WakeLane::waker);
        let owner = Arc::clone(&self.owner);
        let begun = waker.and_then(|waker| Away::start(waker, move || owner.rebind_device()).ok());
        if begun.is_none() {
            return self.retry("replacement_thread");
        }
        *self.replacement.borrow_mut() = begun;
    }

    /// Whether the permission for new graphics work still holds; the recovery ends here when not.
    fn still_permitted(&self) -> bool {
        let Err(reason) = self.app.may_claim() else {
            return true;
        };
        let why = GaveUp::Rebind(reason);
        self.recover(|recovery| recovery.give_up(why));
        self.gave_up(why);
        false
    }

    /// When the replacement is over: move the windows onto the new device, or go on with the shutdown that waited.
    pub(super) fn replacement_step(&self, control: &Control) {
        let answer = self.replacement.borrow_mut().as_mut().and_then(Away::answer);
        let Some(answer) = answer else {
            return;
        };
        *self.replacement.borrow_mut() = None;
        if self.tear_down_waits.get() {
            return self.tear_down(control);
        }
        // It may have ended meanwhile: then the new device gets no work and ends with the owner.
        if !self.still_permitted() {
            return;
        }
        let generation = match answer {
            Ok(generation) => {
                self.count(|report| report.device_rebinds += 1);
                self.cold.set(true);
                generation
            }
            // Replaced already, or never lost for the owner: its bound generation is the one to move to.
            Err(DeviceRebindRefusal::NotLost) => match self.owner.device() {
                Some(bound) if !bound.lost => bound.generation,
                _ => return self.retry(DeviceRebindRefusal::NotLost.key()),
            },
            Err(DeviceRebindRefusal::Closed) => {
                let why = GaveUp::Rebind(DeviceRebindRefusal::Closed.key());
                self.recover(|recovery| recovery.give_up(why));
                return self.gave_up(why);
            }
            // A held device, work that has not ended, another call replacing it, or no adapter now: may pass.
            Err(refusal) => return self.retry(refusal.key()),
        };
        self.recover(|recovery| recovery.device_replaced(generation));
        self.move_windows(control, generation);
        self.ready_windows(control);
    }

    /// Make the swapchain of `slot`, the first one on a new device, away from the loop. Whether the window's frame has to
    /// wait: for this one, or for another window's that is being made.
    pub(super) fn begin_first_swapchain(&self, control: &Control, slot: &mut Slot) -> bool {
        if self.first_swapchain.borrow().is_some() {
            return true;
        }
        let window = slot.key;
        let inner = control.window_state(window).map(|state| state.inner).unwrap_or_default();
        let waker = self.away_lane.borrow().as_ref().map(WakeLane::waker);
        let (Some(waker), Some(surface)) = (waker, slot.take_surface()) else {
            return false;
        };
        let request = swapchain_request(inner, &self.config);
        let begun = Away::start(waker, move || {
            let made = surface.configure(&request);
            FirstSwapchain { window, surface, inner, made }
        });
        match begun {
            Ok(begun) => {
                self.count(|report| report.configures += 1);
                *self.first_swapchain.borrow_mut() = Some(begun);
            }
            // No thread, and the surface went with the call: the window starts over with a new one.
            Err(_) => {
                self.cold.set(false);
                self.remake(control, slot);
                let _ = control.request_frame(window);
            }
        }
        true
    }

    /// When the first swapchain is over: give the window its surface back and let every window draw, or go on with the
    /// shutdown or the recovery that waited.
    pub(super) fn first_swapchain_step(&self, control: &Control) {
        let back = self.first_swapchain.borrow_mut().as_mut().and_then(Away::answer);
        let Some(FirstSwapchain { window, surface, inner, made }) = back else {
            return;
        };
        *self.first_swapchain.borrow_mut() = None;
        // A window that waits for its size made none.
        self.cold.set(matches!(made, Ok(SwapchainStatus::Suspended)));
        let lost = made.err().and_then(|refusal| loss_generation(Tried::Refused(refusal)));
        let slot = self.slot(window);
        let wanted = slot.as_ref().is_some_and(|slot| {
            let slot = slot.borrow();
            !slot.closing && !slot.lost && !self.tear_down_waits.get()
        });
        match slot {
            Some(slot) if wanted => {
                let mut slot = slot.borrow_mut();
                slot.give_surface(surface);
                // A refusal comes again with the next frame, which treats it as every refusal.
                let _ = slot.configured(made);
                let now = control.window_state(window).map(|state| state.inner);
                if slot.swap == Swap::Ready && now != Some(inner) {
                    slot.swap = Swap::Stale;
                }
            }
            other => {
                drop(surface);
                if let Some(slot) = other {
                    slot.borrow_mut().lent = false;
                }
                self.count(|report| report.surfaces_released += 1);
                self.want_looks();
            }
        }
        if self.tear_down_waits.get() {
            return self.tear_down(control);
        }
        if lost.is_some() {
            // A hidden window is asked for no frame that would report it.
            self.device_lost(lost);
        }
        if self.device_state() == DeviceState::Recovering {
            self.schedule.borrow_mut().arm(Need::Rebind, Instant::now());
        }
        for slot in self.all_slots() {
            let slot = slot.borrow();
            if slot.has_surface() && slot.swap != Swap::Suspended {
                let _ = control.request_frame(slot.key);
            }
        }
        self.ready_windows(control);
    }

    /// Give every window its first swapchain that has a surface and was not shown yet, and tell the application which
    /// windows can draw and which get no surface.
    pub(super) fn ready_windows(&self, control: &Control) {
        let mut lost = None;
        for entry in self.all_slots() {
            let mut slot = entry.borrow_mut();
            if slot.told || slot.closing || slot.lost || slot.lent {
                continue;
            }
            let mut ready = Ok(());
            if !slot.has_surface() {
                ready = Err(slot.error.unwrap_or(PresentError::NoToken));
            } else if !slot.holds_swapchain() && slot.swap != Swap::Suspended {
                // The first one of a device can take seconds: this window, and every later one, waits for it.
                if self.cold.get()
                    && self.begin_first_swapchain(control, &mut slot)
                    && self.first_swapchain.borrow().is_some()
                {
                    continue;
                }
                let inner = control.window_state(slot.key).map(|state| state.inner).unwrap_or_default();
                // Another refusal stays the window's error; its first frame configures again.
                if let Err(refusal) = self.configure(&mut slot, inner) {
                    lost = lost.or(loss_generation(Tried::Refused(refusal)));
                    if lost.is_some() {
                        continue;
                    }
                }
            }
            slot.told = true;
            self.ready.borrow_mut().push((slot.key, ready));
        }
        if lost.is_some() {
            self.device_lost(lost);
        }
    }

    fn move_windows(&self, control: &Control, generation: u64) {
        let slots = self.all_slots();
        let mut waiting = Vec::new();
        let mut lost_again = None;
        for entry in &slots {
            let mut slot = entry.borrow_mut();
            if !slot.lost || slot.closing {
                continue;
            }
            let opened_meanwhile = !slot.holds_claim();
            match self.move_window(control, &mut slot) {
                Moved::Drawing if opened_meanwhile => {}
                Moved::Drawing => self.count(|report| report.windows_rebound += 1),
                Moved::Lost(reported) => lost_again = lost_again.max(Some(reported)),
                Moved::Waiting(refusal) => waiting.push((entry, refusal)),
                Moved::Failed => {
                    // Not tried again: the application is told, the others go on.
                    (slot.lost, slot.told) = (false, false);
                    self.count(|report| report.windows_unrecovered += 1);
                }
            }
        }
        if let Some(lost) = lost_again {
            // The device that replaced it was lost as well: a new loss, which is bounded like the first.
            match self.recover(|recovery| recovery.lost(Some(lost))) {
                Loss::Begin => {
                    self.count(|report| report.device_losses += 1);
                    self.release_for_loss();
                    self.tell(DeviceEvent::Lost {
                        generation: Some(lost),
                    });
                    self.schedule.borrow_mut().arm(Need::Rebind, Instant::now());
                    return;
                }
                Loss::GaveUp(why) => {
                    self.count(|report| report.device_losses += 1);
                    self.release_for_loss();
                    return self.gave_up(why);
                }
                Loss::Already | Loss::Stale => {}
            }
        }
        let refusal = waiting.first().map(|(_, refusal)| refusal.key());
        if refusal.is_some() {
            self.count(|report| report.rebind_looks += 1);
        }
        let windows = slots.iter().filter_map(|entry| {
            let slot = entry.borrow();
            (!slot.closing).then(|| slot.recovery_surface_generation())
        });
        match self.recover(|recovery| recovery.finish_windows(generation, windows, refusal)) {
            Err(delay) => self.schedule.borrow_mut().arm(Need::Rebind, Instant::now() + delay),
            Ok(event) => {
                for (entry, refusal) in waiting {
                    let mut slot = entry.borrow_mut();
                    (slot.lost, slot.told) = (false, false);
                    self.error(&mut slot, PresentError::Rebind(refusal));
                    self.count(|report| report.windows_unrecovered += 1);
                }
                self.schedule.borrow_mut().cancel(Need::Rebind);
                self.tell(event);
            }
        }
    }

    /// Move one window's claim onto the new device, or get it its first one there, make its surface and ask for a frame.
    fn move_window(&self, control: &Control, slot: &mut Slot) -> Moved {
        if !slot.holds_claim() {
            return match self.first_surface(control, slot) {
                Ok(()) => {
                    let _ = control.request_frame(slot.key);
                    Moved::Drawing
                }
                Err(error) => {
                    self.error(slot, error);
                    Moved::surface_failure(error)
                }
            };
        }
        if let Err(refusal) = slot.rebind() {
            return match refusal {
                RebindRefusal::Lost { generation } => Moved::Lost(generation),
                RebindRefusal::InFlight { .. }
                | RebindRefusal::LeaseOutstanding { .. }
                | RebindRefusal::MemoryHeld { .. }
                | RebindRefusal::ResourcesHeld { .. } => Moved::Waiting(refusal),
                other => {
                    self.error(slot, PresentError::Rebind(other));
                    Moved::Failed
                }
            };
        }
        let Some(token) = control.native_window(slot.key) else {
            self.error(slot, PresentError::NoToken);
            return Moved::Failed;
        };
        let target = ShellWindowTarget::counted(token, Arc::clone(&self.released));
        match slot.remake_surface(Box::new(target)) {
            Ok(()) => {
                self.count(|report| {
                    report.surfaces_made += 1;
                    report.surfaces_remade += 1;
                });
                let _ = control.request_frame(slot.key);
                Moved::Drawing
            }
            Err(error) => {
                self.error(slot, error);
                Moved::surface_failure(error)
            }
        }
    }
}
