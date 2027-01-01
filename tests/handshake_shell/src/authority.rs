//! In place of the product's `authority.rs`: the same issuer's generation without the published registry entry, which does
//! not exist yet, and a quota for the checks. It can refuse and be revoked as the product's can.

use std::sync::atomic::{AtomicBool, Ordering::SeqCst};

use handshake_kernel_authority::{Attribution, Denial, ProcessRoot, Revoker, ShellGeneration};
use handshake_shell_surface::DEFAULT_RESERVE_PER_WINDOW;
use handshake_vulkan_renderer::{PolicyRevision, QuotaPolicy};

static RELEASED: AtomicBool = AtomicBool::new(false);

pub struct IssuedAuthority {
    generation: ShellGeneration,
    _root: ProcessRoot,
}

impl IssuedAuthority {
    pub fn for_checks() -> Self {
        let mut root = ProcessRoot::claim().expect("one root in a process");
        Self { generation: root.begin_generation(), _root: root }
    }

    pub fn admit(&self) -> Result<Attribution, Denial> {
        self.generation.standing()
    }

    pub fn revoker(&self) -> Revoker {
        self.generation.revoker()
    }

    /// Four windows at once.
    pub fn quota_policy(&self) -> QuotaPolicy {
        QuotaPolicy::Configured {
            revision: PolicyRevision(1),
            limit_bytes: 4 * DEFAULT_RESERVE_PER_WINDOW,
            max_claims: 4,
            max_in_flight_per_claim: 16,
        }
    }

    /// Whether the program let go of the authority of this process.
    pub fn released() -> bool {
        RELEASED.load(SeqCst)
    }
}

impl Drop for IssuedAuthority {
    fn drop(&mut self) {
        RELEASED.store(true, SeqCst);
    }
}
