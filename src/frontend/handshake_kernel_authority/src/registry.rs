//! The check of the published capability registry (NATIVE-RENDER-REG-001).

use std::path::Path;

use serde_json::{json, Value};
use sha2::{Digest, Sha256};

/// The registered full capability the issuer arms under.
pub const CAPABILITY: &str = "device.gpu.shell";

/// The version (SHA-256 of the file, lower-case hex) of the published registry that holds [`CAPABILITY`]. `None` until
/// MT-219 has published it and the published file was read again independently. Only that version is set here.
const PUBLISHED_VERSION: Option<&str> = None;

/// Why the registry does not allow the issuer to arm.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum RegistryRefusal {
    /// No registry with the entry was published for this build.
    Unpublished,
    /// The registry file does not exist.
    Missing,
    /// The registry file exists and could not be read.
    Unreadable,
    /// The file is not the published version.
    VersionMismatch,
    /// The file is not a registry.
    Malformed,
    /// The registry has no entry for the capability.
    EntryMissing,
    /// The entry differs from the registered one, or it is there more than once.
    EntryAltered,
}

impl RegistryRefusal {
    /// A stable name, for diagnostics.
    pub const fn code(self) -> &'static str {
        match self {
            Self::Unpublished => "registry.unpublished",
            Self::Missing => "registry.missing",
            Self::Unreadable => "registry.unreadable",
            Self::VersionMismatch => "registry.version_mismatch",
            Self::Malformed => "registry.malformed",
            Self::EntryMissing => "registry.entry_missing",
            Self::EntryAltered => "registry.entry_altered",
        }
    }
}

/// Check the file against the version published for this build.
pub(crate) fn verify_published(path: &Path) -> Result<(), RegistryRefusal> {
    verify_registry(path, PUBLISHED_VERSION.ok_or(RegistryRefusal::Unpublished)?)
}

/// Check that the registry file at `path` has this `version` and holds the exact entry of [`CAPABILITY`] once. A pass
/// is only a finding about a file: it authorizes nothing, and the issuer uses its own version, never a caller's.
///
/// # Errors
///
/// [`RegistryRefusal`], for each way the file can differ.
pub fn verify_registry(path: &Path, version: &str) -> Result<(), RegistryRefusal> {
    let bytes = std::fs::read(path).map_err(|error| match error.kind() {
        std::io::ErrorKind::NotFound => RegistryRefusal::Missing,
        _ => RegistryRefusal::Unreadable,
    })?;
    if format!("{:x}", Sha256::digest(&bytes)) != version {
        return Err(RegistryRefusal::VersionMismatch);
    }
    let registry: Value =
        serde_json::from_slice(&bytes).map_err(|_| RegistryRefusal::Malformed)?;
    let entries = registry["entries"]
        .as_array()
        .ok_or(RegistryRefusal::Malformed)?;
    let mut found = entries
        .iter()
        .filter(|entry| entry["capability_id"] == CAPABILITY);
    let entry = found.next().ok_or(RegistryRefusal::EntryMissing)?;
    let exact = entry["kind"] == "runtime"
        && entry["section_ref"] == "11.1"
        && entry["required_capabilities"] == json!([])
        && entry["default_governance_mode"] == "gov_standard"
        && entry["risk_class"] == "high";
    if !exact || found.next().is_some() {
        return Err(RegistryRefusal::EntryAltered);
    }
    Ok(())
}
