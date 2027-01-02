//! Who may open the device (MT-214 AC214-10, NATIVE-RENDER-BOOT-001 to 008).
//!
//! The product binary opens the GPU owner only with the [`IssuedAuthority`] that [`resolve_product`] gets from the kernel
//! issuer, the crate `handshake_kernel_authority` (MT-222). That issuer binds it to this process and one shell
//! generation, and gives it only when the capability registry beside the program is the published one and holds the exact
//! entry `device.gpu.shell`. Otherwise the start is refused, with the reason and what a person can do. No
//! caller-supplied identity, serialized decision, registry label or capability string can stand in for the issuer's value
//! (NATIVE-RENDER-BOOT-002).
//!
//! Nothing else in this crate opens the device, and no other authority exists in it. The checks compile the shell's
//! sources with an authority of their own in place of this file (`tests/handshake_shell/src/lib.rs`).

use handshake_kernel_authority::{
    Attribution, Denial, IssueRefusal, ProcessRoot, RegistryRefusal, Revoker, ShellAuthority,
};

/// The registered full capability the pre-account shell needs (NATIVE-RENDER-REG-001).
pub const CAPABILITY: &str = handshake_kernel_authority::CAPABILITY;

/// Where the product reads the registry, from the folder of its program.
const REGISTRY: &str = "assets/capability_registry.json";

/// The kernel issuer's authority for this process and shell generation. Dropping it is the shell's shutdown: the issuer
/// admits nothing after it.
#[derive(Debug)]
pub struct IssuedAuthority {
    authority: ShellAuthority,
    _root: ProcessRoot,
}

impl IssuedAuthority {
    /// Ask the issuer before each new admission of the shell.
    ///
    /// # Errors
    ///
    /// [`Denial`], once the shell generation has ended.
    pub fn admit(&self) -> Result<Attribution, Denial> {
        self.authority.admit()
    }

    /// The means to revoke this authority, taken before it is handed to the running program. After a revocation the shell
    /// opens no device, admits no window claim and recovers nothing; admitted work stays until it settles.
    pub fn revoker(&self) -> Revoker {
        self.authority.revoker()
    }

    /// The installation this process belongs to, for its graphics memory: the folder of the program. `None` when the
    /// system does not say, and then there is no memory.
    pub fn installation(&self) -> Option<String> {
        let program = std::env::current_exe().ok()?.canonicalize().ok()?;
        Some(program.parent()?.to_string_lossy().into_owned())
    }

    /// The first line the product prints: what it runs under.
    pub fn receipt(&self) -> String {
        match self.admit() {
            Ok(by) => format!(
                "HSK_SHELL_RECEIPT binary=product product=true device_authority={CAPABILITY} purpose=renderer_only \
                 process={} birth={} generation={}",
                by.process_id, by.process_birth_100ns, by.shell_generation
            ),
            Err(denial) => format!(
                "HSK_SHELL_RECEIPT binary=product product=true device_authority=none denied={}",
                denial.code()
            ),
        }
    }
}

/// Why the product did not start.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum StartupRefusal {
    /// The kernel issuer gave no `device.gpu.shell`, for this reason.
    NoDeviceAuthority(IssueRefusal),
}

impl StartupRefusal {
    /// A stable name, for diagnostics.
    pub const fn code(self) -> &'static str {
        match self {
            Self::NoDeviceAuthority(_) => "startup.no_device_authority",
        }
    }

    /// The line the product prints when it refuses.
    pub fn line(self) -> String {
        let Self::NoDeviceAuthority(reason) = self;
        format!(
            "HSK_SHELL_REFUSED code={} capability={CAPABILITY} reason={} meaning=\"{}\" action=\"{}\"",
            self.code(),
            reason.code(),
            meaning(reason),
            action(reason)
        )
    }
}

/// The reason of a refusal in plain words.
fn meaning(reason: IssueRefusal) -> &'static str {
    match reason {
        IssueRefusal::Registry(RegistryRefusal::Missing) => {
            "there is no permissions list beside the program"
        }
        IssueRefusal::Registry(RegistryRefusal::Unreadable) => {
            "the permissions list beside the program could not be read"
        }
        IssueRefusal::Registry(RegistryRefusal::VersionMismatch) => {
            "the permissions list beside the program is not the version this program was built for"
        }
        IssueRefusal::Registry(_) => {
            "the permissions list beside the program does not hold the permission as published"
        }
        _ => "the issuer inside the program gave no permission to this start",
    }
}

/// What a person can do about a refusal.
fn action(reason: IssueRefusal) -> &'static str {
    match reason {
        IssueRefusal::Registry(RegistryRefusal::Unreadable) => {
            "allow this user to read assets/capability_registry.json beside the program, then start again"
        }
        IssueRefusal::Registry(_) => {
            "put the assets/capability_registry.json that came with this version of the program in the assets folder \
             beside it, unchanged, then start again"
        }
        _ => "start the program again; if it is refused again, report this line",
    }
}

/// The product's authority, from the kernel issuer. Works at most once in a process.
///
/// # Errors
///
/// [`StartupRefusal::NoDeviceAuthority`], with the issuer's reason.
pub fn resolve_product() -> Result<IssuedAuthority, StartupRefusal> {
    issue().map_err(StartupRefusal::NoDeviceAuthority)
}

fn issue() -> Result<IssuedAuthority, IssueRefusal> {
    let mut root = ProcessRoot::claim()?;
    // A program whose own folder is unknown looks for a file that is not there and is refused.
    let registry = std::env::current_exe()
        .ok()
        .and_then(|program| Some(program.parent()?.join(REGISTRY)))
        .unwrap_or_default();
    let authority = root.begin_generation().arm(&registry)?;
    Ok(IssuedAuthority {
        authority,
        _root: root,
    })
}

/// Start the product: `run` is called, with the authority, only when the issuer gave one. It opens the device, so it is
/// never called without the gate having passed.
///
/// # Errors
///
/// [`StartupRefusal`], with `run` not called.
pub fn run_product<R>(run: impl FnOnce(IssuedAuthority) -> R) -> Result<R, StartupRefusal> {
    resolve_product().map(run)
}
