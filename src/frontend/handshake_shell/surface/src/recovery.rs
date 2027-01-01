//! How the presenter recovers from a lost device (MT-214 AC214-9), decided without a window or a device.
//!
//! The GPU owner reports a loss ([`handshake_vulkan_renderer::DeviceFault::Lost`], or a claim it refuses as lost); the
//! host then replaces the generation ([`handshake_vulkan_renderer::GpuOwner::rebind_device`]), every client moves its
//! claim ([`handshake_vulkan_renderer::GpuClient::rebind_claim`]) and each window makes a surface and a swapchain on the
//! new generation and draws again. This module holds only the bookkeeping: which report starts a recovery and which is
//! the same loss again or an old one, how often the presenter looks at the owner while a refusal passes, and when it
//! gives up, so that no loss, however often repeated, makes the presenter loop without end. No other renderer is tried
//! when it gives up: the program ends with a typed outcome.

use std::time::Duration;

use crate::decide::poll_delay;

/// Consecutive loss that ends recovery. Only a healthy presentation resets the count.
pub(crate) const MAX_LOSSES_IN_A_ROW: u32 = 3;

/// The final refused look in one recovery, shared by the owner and its claims.
pub(crate) const MAX_REBIND_LOOKS: u32 = 24;

/// Why the presenter stopped trying to recover.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum GaveUp {
    /// The device was lost again and again, with no frame presented in between.
    RepeatedLoss,
    /// The owner or a claim kept refusing to move, or refused for good; the owner's own key is inside.
    Rebind(&'static str),
}

impl GaveUp {
    /// A stable name, for diagnostics.
    pub fn code(self) -> &'static str {
        match self {
            Self::RepeatedLoss => "device.repeated_loss",
            Self::Rebind(key) => key,
        }
    }
}

/// What the presenter tells the application about the device. Delivered on the loop's thread, after the event or wake
/// that caused it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum DeviceEvent {
    /// The owner reported the device lost. Every window's surface is released; the generation, when the report named
    /// one. Work that cannot survive ended: a pending capture ends with `ReadbackError::Ended`.
    Lost {
        /// The lost generation, when the report named it.
        generation: Option<u64>,
    },
    /// The owner replaced the device and the windows were given surfaces on it; each draws again.
    Rebound {
        /// The new generation.
        generation: u64,
        /// Windows that were given a surface on it.
        windows: u64,
    },
    /// The presenter will not try again: no device is available. No other renderer is tried.
    GaveUp(GaveUp),
}

/// Where the device stands, for the presenter's reports.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum DeviceState {
    /// No loss is being recovered.
    Healthy,
    /// A loss is being recovered.
    Recovering,
    /// Recovery ended without a device.
    Failed(GaveUp),
}

/// What a report of a loss means.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Loss {
    /// A recovery begins: release every surface.
    Begin,
    /// The same loss, already being recovered (or recovery ended).
    Already,
    /// A report about a generation older than the one the device was already replaced with.
    Stale,
    /// Too many losses in a row: recovery ends here.
    GaveUp(GaveUp),
}

/// What to do after the owner or a claim refused to move.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Next {
    /// Look again after this long.
    Retry(Duration),
    /// Stop.
    GaveUp(GaveUp),
}

/// The presenter's recovery bookkeeping.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Recovery {
    state: DeviceState,
    in_a_row: u32,
    looks: u32,
    /// The owner replaced the device in the recovery under way.
    replaced: bool,
    rebound_generation: Option<u64>,
}

impl Default for Recovery {
    fn default() -> Self {
        Self::new()
    }
}

impl Recovery {
    pub(crate) const fn new() -> Self {
        Self {
            state: DeviceState::Healthy,
            in_a_row: 0,
            looks: 0,
            replaced: false,
            rebound_generation: None,
        }
    }

    pub(crate) fn state(&self) -> DeviceState {
        self.state
    }

    /// A report that the device is lost: `generation` when the report named it.
    pub(crate) fn lost(&mut self, generation: Option<u64>) -> Loss {
        if matches!(self.state, DeviceState::Failed(_)) {
            return Loss::Already;
        }
        if self.state == DeviceState::Recovering && !self.replaced {
            return Loss::Already;
        }
        // Healthy, or recovering with the device replaced: a loss of the generation we moved to is a new loss; one of
        // an older generation is a late report of the one already recovered.
        if let (Some(reported), Some(moved_to)) = (generation, self.rebound_generation) {
            if reported < moved_to {
                return Loss::Stale;
            }
        }
        self.in_a_row = self.in_a_row.saturating_add(1);
        if self.in_a_row >= MAX_LOSSES_IN_A_ROW {
            let gave_up = GaveUp::RepeatedLoss;
            self.state = DeviceState::Failed(gave_up);
            return Loss::GaveUp(gave_up);
        }
        self.state = DeviceState::Recovering;
        self.replaced = false;
        self.looks = 0;
        Loss::Begin
    }

    /// The owner or a claim refused to move, for the reason `key`, and may later: look again, a bounded number of times.
    pub(crate) fn refused(&mut self, key: &'static str) -> Next {
        match self.retry_delay() {
            Some(delay) => Next::Retry(delay),
            None => self.give_up(GaveUp::Rebind(key)),
        }
    }

    fn retry_delay(&mut self) -> Option<Duration> {
        let look = self.looks;
        self.looks = self.looks.saturating_add(1);
        (self.looks < MAX_REBIND_LOOKS).then(|| poll_delay(look))
    }

    /// Delay pending claims within the retry budget, then count every live surface on this generation.
    pub(crate) fn finish_windows(
        &mut self,
        generation: u64,
        windows: impl Iterator<Item = Result<u64, &'static str>>,
        waiting: Option<&'static str>,
    ) -> Result<DeviceEvent, Duration> {
        if waiting.is_some() {
            if let Some(delay) = self.retry_delay() {
                return Err(delay);
            }
        }
        let mut restored = 0;
        let mut failure = waiting;
        for surface in windows {
            match surface {
                Ok(current) if current == generation => restored += 1,
                Ok(_) => { failure.get_or_insert(handshake_vulkan_renderer::PresentRefusal::Foreign.key()); }
                Err(key) => { failure.get_or_insert(key); }
            }
        }
        if let (0, Some(key)) = (restored, failure) {
            let reason = GaveUp::Rebind(key);
            self.give_up(reason);
            return Ok(DeviceEvent::GaveUp(reason));
        }
        self.recovered();
        Ok(DeviceEvent::Rebound { generation, windows: restored })
    }

    /// The owner or a claim refused for good, or too often: recovery ends.
    pub(crate) fn give_up(&mut self, why: GaveUp) -> Next {
        self.state = DeviceState::Failed(why);
        Next::GaveUp(why)
    }

    /// The owner replaced the device with `generation`.
    pub(crate) fn device_replaced(&mut self, generation: u64) {
        self.replaced = true;
        self.rebound_generation = Some(generation);
    }

    /// Every window that could be given a surface has one.
    pub(crate) fn recovered(&mut self) {
        if self.state == DeviceState::Recovering {
            self.state = DeviceState::Healthy;
        }
        self.looks = 0;
    }

    /// A frame was presented: the losses in a row start again from none.
    pub(crate) fn presented(&mut self) {
        if self.state == DeviceState::Healthy {
            self.in_a_row = 0;
        }
    }
}
