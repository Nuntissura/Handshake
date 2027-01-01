//! The kernel issuer of the shell's device authority before anyone is signed in (WP-KERNEL-012 MT-222; Master Spec
//! 15.9, NATIVE-RENDER-BOOT-001 to 009).
//!
//! 1. [`ProcessRoot::claim`] gives the proof that the caller is this process's root. It works once in a process.
//! 2. [`ProcessRoot::begin_generation`] starts a [`ShellGeneration`]. An earlier one is denied from then on.
//! 3. [`ShellGeneration::arm`] checks the published registry entry `device.gpu.shell` and turns the generation into a
//!    [`ShellAuthority`]. Nothing else makes one.
//! 4. [`ShellAuthority::admit`] is asked before each new renderer admission. It denies after retirement, replacement,
//!    revocation or shutdown. [`ShellAuthority::revoker`] gives the means to revoke while the shell runs.
//!
//! The authority covers only the renderer of the login screen and the application shell. It gives no account content,
//! no model job and no module work, and it knows no account, Principal, session or audit event: [`Attribution`] is the
//! process and the shell generation. None of these three types can be cloned, serialized or built from parts.
//!
//! The issuer owns no GPU work. Work that was submitted before a retirement stays with the GPU owner until it settles;
//! the issuer neither settles nor releases it.
//!
//! Until MT-219 has published the entry, [`ShellGeneration::arm`] refuses with [`RegistryRefusal::Unpublished`].

#![deny(missing_docs)]
#![forbid(unsafe_code)]

mod registry;
mod root;

pub use registry::{verify_registry, RegistryRefusal, CAPABILITY};
pub use root::{Attribution, Denial, IssueRefusal, ProcessRoot, Revoker, ShellAuthority, ShellGeneration};
