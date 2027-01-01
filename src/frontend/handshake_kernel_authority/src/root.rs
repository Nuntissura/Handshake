//! The process root, its shell generations and the authority.

use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::Arc;

use handshake_runtime_instance::process_creation_time_100ns;

use crate::registry::{verify_published, RegistryRefusal};

static ROOT_CLAIMED: AtomicBool = AtomicBool::new(false);

const LIVE: u8 = 0;
const RETIRED: u8 = 1;
const REPLACED: u8 = 2;
const SHUT_DOWN: u8 = 3;
const REVOKED: u8 = 4;

/// Who an admission belongs to: the process instance and its shell generation. A description, never an authority.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Attribution {
    /// The process number.
    pub process_id: u32,
    /// When the operating system created the process, in its own 100 ns units. Tells a reused process number apart.
    pub process_birth_100ns: u64,
    /// The shell generation in this process, from 1.
    pub shell_generation: u64,
}

/// Why a generation admits nothing any more. The first reason stays.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Denial {
    /// The generation was retired.
    Retired,
    /// A later generation took its place.
    Replaced,
    /// The process root ended.
    ShutDown,
    /// The authority was revoked while the shell ran.
    Revoked,
}

impl Denial {
    /// A stable name, for diagnostics.
    pub const fn code(self) -> &'static str {
        match self {
            Self::Retired => "generation.retired",
            Self::Replaced => "generation.replaced",
            Self::ShutDown => "generation.shut_down",
            Self::Revoked => "generation.revoked",
        }
    }
}

/// Why no authority was issued.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum IssueRefusal {
    /// This process has had its root.
    RootClaimed,
    /// The operating system did not tell when the process was created.
    BirthUnknown,
    /// The generation has ended.
    Generation(Denial),
    /// The published registry entry was not confirmed.
    Registry(RegistryRefusal),
}

impl IssueRefusal {
    /// A stable name, for diagnostics.
    pub const fn code(self) -> &'static str {
        match self {
            Self::RootClaimed => "root.claimed",
            Self::BirthUnknown => "root.birth_unknown",
            Self::Generation(denial) => denial.code(),
            Self::Registry(refusal) => refusal.code(),
        }
    }
}

/// The proof that its holder is this process's root. Dropping it is the shutdown: its generation is denied.
#[derive(Debug)]
pub struct ProcessRoot {
    process_id: u32,
    process_birth_100ns: u64,
    generations: u64,
    current: Option<Arc<AtomicU8>>,
}

impl ProcessRoot {
    /// Claim the root. The program's start does this before anything else; the process never gets a second one.
    ///
    /// # Errors
    ///
    /// [`IssueRefusal::RootClaimed`] or [`IssueRefusal::BirthUnknown`].
    pub fn claim() -> Result<Self, IssueRefusal> {
        if ROOT_CLAIMED.swap(true, Ordering::SeqCst) {
            return Err(IssueRefusal::RootClaimed);
        }
        let process_id = std::process::id();
        let process_birth_100ns =
            process_creation_time_100ns(process_id).map_err(|_| IssueRefusal::BirthUnknown)?;
        Ok(Self {
            process_id,
            process_birth_100ns,
            generations: 0,
            current: None,
        })
    }

    /// Start a shell generation. The one before it is denied from here on.
    pub fn begin_generation(&mut self) -> ShellGeneration {
        self.end_current(REPLACED);
        self.generations += 1;
        let state = Arc::new(AtomicU8::new(LIVE));
        self.current = Some(Arc::clone(&state));
        ShellGeneration {
            attribution: Attribution {
                process_id: self.process_id,
                process_birth_100ns: self.process_birth_100ns,
                shell_generation: self.generations,
            },
            state,
        }
    }

    fn end_current(&mut self, reason: u8) {
        if let Some(state) = self.current.take() {
            end(&state, reason);
        }
    }
}

impl Drop for ProcessRoot {
    fn drop(&mut self) {
        self.end_current(SHUT_DOWN);
    }
}

/// One generation of the shell. By itself it authorizes nothing; [`ShellGeneration::arm`] does.
#[derive(Debug)]
pub struct ShellGeneration {
    attribution: Attribution,
    state: Arc<AtomicU8>,
}

impl ShellGeneration {
    /// Whether the generation is still the current one.
    ///
    /// # Errors
    ///
    /// [`Denial`], with the reason it ended.
    pub fn standing(&self) -> Result<Attribution, Denial> {
        match self.state.load(Ordering::SeqCst) {
            LIVE => Ok(self.attribution),
            REPLACED => Err(Denial::Replaced),
            SHUT_DOWN => Err(Denial::ShutDown),
            REVOKED => Err(Denial::Revoked),
            _ => Err(Denial::Retired),
        }
    }

    /// End the generation.
    pub fn retire(&self) {
        end(&self.state, RETIRED);
    }

    /// The means to revoke this generation, for whoever must be able to while the shell runs.
    pub fn revoker(&self) -> Revoker {
        Revoker {
            state: Arc::clone(&self.state),
        }
    }

    /// Make this generation the authority, when the registry file at `registry` is the published one and holds the
    /// exact entry. A refusal ends the generation.
    ///
    /// # Errors
    ///
    /// [`IssueRefusal::Generation`] or [`IssueRefusal::Registry`].
    pub fn arm(self, registry: &Path) -> Result<ShellAuthority, IssueRefusal> {
        self.standing().map_err(IssueRefusal::Generation)?;
        verify_published(registry).map_err(IssueRefusal::Registry)?;
        Ok(ShellAuthority { generation: self })
    }
}

impl Drop for ShellGeneration {
    fn drop(&mut self) {
        self.retire();
    }
}

/// The renderer-only authority under `device.gpu.shell` for one process and one shell generation. Dropping it ends the
/// generation.
#[derive(Debug)]
pub struct ShellAuthority {
    generation: ShellGeneration,
}

impl ShellAuthority {
    /// Ask before each new renderer admission of the shell.
    ///
    /// # Errors
    ///
    /// [`Denial`], once the generation has ended.
    pub fn admit(&self) -> Result<Attribution, Denial> {
        self.generation.standing()
    }

    /// The means to revoke this authority after it was handed to the shell.
    pub fn revoker(&self) -> Revoker {
        self.generation.revoker()
    }
}

/// Revokes one generation, from any thread (NATIVE-RENDER-BOOT-003). It can only deny: it gives no authority, and it does
/// not reach another generation. Work that was admitted before stays with the GPU owner until it settles.
#[derive(Clone, Debug)]
pub struct Revoker {
    state: Arc<AtomicU8>,
}

impl Revoker {
    /// Deny every later admission of the generation.
    pub fn revoke(&self) {
        end(&self.state, REVOKED);
    }
}

fn end(state: &AtomicU8, reason: u8) {
    // Fails only when it has ended already: the first reason stays.
    let _ = state.compare_exchange(LIVE, reason, Ordering::SeqCst, Ordering::SeqCst);
}
