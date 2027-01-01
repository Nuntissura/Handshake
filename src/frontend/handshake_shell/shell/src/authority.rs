//! Who may open the device (MT-214 AC214-10, NATIVE-RENDER-BOOT-001 to 008).
//!
//! The product binary opens the GPU owner only with the [`IssuedAuthority`] that [`resolve_product`] gets from the kernel
//! issuer, the crate `handshake_kernel_authority` (MT-222). That issuer binds it to this process and one shell
//! generation, and gives it only when the capability registry beside the program is the published one and holds the exact
//! entry `device.gpu.shell`. MT-219 has not published that entry, so today every start is refused with a typed outcome. No
//! caller-supplied identity, serialized decision, registry label or capability string can stand in for the issuer's value
//! (NATIVE-RENDER-BOOT-002).
//!
//! A test or example binary opens the device with a [`TestBinary`] declaration instead. It authorizes nothing, is never
//! the product, and says so in its receipt line ([`DeviceAuthority::receipt`]): `product=false device_authority=none`.
//! Only the checks in `tests/handshake_shell` declare one. No scan checks that.

use handshake_kernel_authority::{
    Attribution, Denial, IssueRefusal, ProcessRoot, Revoker, ShellAuthority,
};
use handshake_vulkan_renderer::QuotaPolicy;

/// The registered full capability the pre-account shell needs (NATIVE-RENDER-REG-001).
pub const CAPABILITY: &str = handshake_kernel_authority::CAPABILITY;

/// What is missing for the product binary.
pub const MISSING: [&str; 1] =
    ["device.gpu.shell registered in the capability registry (MT-219, not published)"];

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

    /// The product's quota. It comes from Core's installation-wide ledger, which does not exist, so the GPU owner denies
    /// every claim.
    pub fn quota_policy(&self) -> QuotaPolicy {
        QuotaPolicy::Unavailable
    }
}

/// A test or example binary's own declaration that it opens the device without the product's authority.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TestBinary {
    name: &'static str,
}

impl TestBinary {
    /// Declare it, by the name its receipt carries.
    pub const fn declare(name: &'static str) -> Self {
        Self { name }
    }

    /// The name in the receipt.
    pub const fn name(self) -> &'static str {
        self.name
    }
}

/// What a program was started under.
#[derive(Debug)]
#[non_exhaustive]
pub enum DeviceAuthority {
    /// The product: `device.gpu.shell` under the kernel issuer.
    Issued(IssuedAuthority),
    /// A test or example binary: nothing is authorized.
    Test(TestBinary),
}

impl DeviceAuthority {
    /// Whether this is the product's authority.
    pub fn is_product(&self) -> bool {
        matches!(self, Self::Issued(_))
    }

    /// The first line a binary prints: what it runs under. A test binary says it is not the product and has no device
    /// authority.
    pub fn receipt(&self) -> String {
        match self {
            Self::Issued(issued) => match issued.admit() {
                Ok(by) => format!(
                    "HSK_SHELL_RECEIPT binary=product product=true device_authority={CAPABILITY} purpose=renderer_only \
                     process={} birth={} generation={}",
                    by.process_id, by.process_birth_100ns, by.shell_generation
                ),
                Err(denial) => format!(
                    "HSK_SHELL_RECEIPT binary=product product=true device_authority=none denied={}",
                    denial.code()
                ),
            },
            Self::Test(test) => format!(
                "HSK_SHELL_RECEIPT binary=test name={} product=false device_authority=none capability_required={CAPABILITY}",
                test.name()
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
            "HSK_SHELL_REFUSED code={} capability={CAPABILITY} reason={} missing=\"{}\"",
            self.code(),
            reason.code(),
            MISSING[0]
        )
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
pub fn run_product<R>(run: impl FnOnce(DeviceAuthority) -> R) -> Result<R, StartupRefusal> {
    resolve_product().map(|issued| run(DeviceAuthority::Issued(issued)))
}
