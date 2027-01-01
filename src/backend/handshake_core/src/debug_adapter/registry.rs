//! WP-KERNEL-009 MT-254 DebugAdapterCore — adapter registry (honesty gate).
//!
//! The registry exposes EXACTLY the adapters that drive a real process today. It
//! is the single source of truth the UI/API read so there are never dead
//! dropdown entries for adapters that do not run yet. Adding a future adapter
//! (Python `debugpy`, `lldb`) is a code change here AND a working
//! implementation — never a config-only stub.

use serde::{Deserialize, Serialize};

use crate::debug_adapter::protocol::AdapterKind;

/// A listable adapter descriptor for the picker.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AdapterDescriptor {
    pub kind: AdapterKind,
    pub id: String,
    pub display_name: String,
    /// Always true for listed adapters: a listed adapter is a runnable adapter.
    pub runnable: bool,
}

/// The adapters Handshake ships AND can run right now. ONLY Node today.
///
/// This is the negative-check anchor: the API/UI list MUST equal this, so a
/// reviewer can prove there is no `python`/`lldb`/disabled entry.
pub fn listable_adapters() -> Vec<AdapterDescriptor> {
    vec![AdapterDescriptor {
        kind: AdapterKind::Node,
        id: AdapterKind::Node.as_str().to_string(),
        display_name: AdapterKind::Node.display_name().to_string(),
        runnable: true,
    }]
}
