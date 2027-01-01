//! Host platform probe used by hard-isolation adapter stubs.
//!
//! Pure, no-shell-out. Returns the deterministic host kind so adapter
//! availability decisions are reproducible across replays.
//!
//! Belongs to the MT-020 HardIsolation Adapter Stub family: hard-isolation
//! stubs reach for this probe to decide whether their backing runtime is
//! UNSUPPORTED on the current host.

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum HostKind {
    Windows,
    Linux,
    MacOs,
    Other,
}

impl HostKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Windows => "windows",
            Self::Linux => "linux",
            Self::MacOs => "macos",
            Self::Other => "other",
        }
    }
}

pub struct HostPlatformProbe;

impl HostPlatformProbe {
    pub fn detect() -> HostKind {
        if cfg!(target_os = "windows") {
            HostKind::Windows
        } else if cfg!(target_os = "linux") {
            HostKind::Linux
        } else if cfg!(target_os = "macos") {
            HostKind::MacOs
        } else {
            HostKind::Other
        }
    }
}
