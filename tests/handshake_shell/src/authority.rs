//! In place of the product's `authority.rs`: the same issuer's generation without the published registry entry, and an
//! installation of its own. It can refuse and be revoked as the product's can.

use std::sync::atomic::{AtomicBool, Ordering::SeqCst};

use handshake_kernel_authority::{Attribution, Denial, ProcessRoot, Revoker, ShellGeneration};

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

    /// An installation of its own for each run, so that two runs at once do not share its four windows.
    pub fn installation(&self) -> Option<String> {
        Some(format!("checks-{}", std::process::id()))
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
