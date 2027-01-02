//! The graphics memory the shell's windows may use (MT-278).
//!
//! Before a person signed in the limit of the installation cannot be read. The windows then run on the start allowance
//! (GPU-QUOTA-017): at most 1 GiB over all processes of the installation, one part for each window. Without a free part
//! the quota is unavailable and the GPU owner denies the window's claim.

use handshake_gpu_start_allowance::{StartAllowance, ALLOWANCE_BYTES, PARTS, PART_BYTES};
use handshake_shell_surface::DEFAULT_RESERVE_PER_WINDOW;
use handshake_vulkan_renderer::{PolicyRevision, QuotaPolicy};

// A window's claim takes one part.
const _: () = assert!(DEFAULT_RESERVE_PER_WINDOW == PART_BYTES && ALLOWANCE_BYTES == PARTS as u64 * PART_BYTES);

/// The revision of claims under the start allowance: no policy was read.
const START: PolicyRevision = PolicyRevision(0);

/// The quota of this process. It must outlive the GPU owner: dropping it gives the memory to other processes.
#[derive(Debug)]
pub struct WindowQuota {
    start: StartAllowance,
}

impl WindowQuota {
    /// The quota of an installation, with nothing taken yet.
    pub fn of(installation: &str) -> Self {
        Self {
            start: StartAllowance::of(installation),
        }
    }

    /// Make room for `windows` windows at once, as far as the allowance goes, and say what the GPU owner may admit now.
    pub fn for_windows(&mut self, windows: u32) -> QuotaPolicy {
        let held = self.start.take(u64::from(windows).saturating_mul(DEFAULT_RESERVE_PER_WINDOW));
        if held == 0 {
            return QuotaPolicy::Unavailable;
        }
        QuotaPolicy::Configured {
            revision: START,
            limit_bytes: held,
            max_claims: PARTS,
            max_in_flight_per_claim: 16,
        }
    }
}
