//! The fault seam of this crate's own unit tests. It exists in unit-test builds, and its injected loss also with the
//! feature `fault-seam`, for the shell gate ([`lose_next_submissions`]). In every other build it answers nothing, holds
//! nothing and replaces nothing, and no Vulkan type of it leaves the crate in either.
//!
//! What it does in unit tests:
//! - It gives single answers of the driver in its place. An injected loss is lost for every call from there on.
//! - A gate keeps submitted work really pending.
//! - Every Vulkan call that waits for the device is replaced by one that ignores its timeout, whatever the machine's
//!   driver does, so no wait of this crate can rely on one.
//! - The creation of a device is held until the test lets it go on, or refused.
//! - A submission can be held inside the call that hands it to the driver, as a driver that stalls there would hold it.
//! - The next memory object can be over the driver's budget, and invalidations of mapped memory are counted.

use crate::outcome::Unavailable;
use ash::vk;

/// The device calls whose answer a unit test may replace.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Call {
    Submit,
    /// The state of a submission's fence.
    Fence,
    /// The state of the fence nothing is submitted with.
    Sentinel,
}

#[derive(Default)]
pub(crate) struct Faults {
    _none: (),
}

impl Faults {
    pub(super) const fn answer(&self, _call: Call) -> Option<vk::Result> {
        None
    }

    /// A semaphore every submission waits for.
    pub(super) const fn gate(&self) -> Option<vk::Semaphore> {
        None
    }

    /// Whether the next memory object is over the driver's budget whatever the driver says.
    pub(super) const fn over_budget(&self) -> bool {
        false
    }

    /// A range of mapped memory was invalidated.
    pub(super) const fn invalidated(&self) {}
}

/// A device is about to be created.
pub(super) const fn opening() -> Result<(), Unavailable> {
    Ok(())
}

/// `device` as this crate calls it.
pub(super) fn table(_instance: &ash::Instance, device: ash::Device) -> ash::Device {
    device
}
