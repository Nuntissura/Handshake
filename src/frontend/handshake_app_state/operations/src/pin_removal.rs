//! Removing a pin from the sidebar.
//!
//! The Remove control goes away on success and stays after a refusal. Success is told only after the pin list was
//! read again from the database without the block, never because the control disappeared.

use std::time::Instant;

use crate::observed::{observed_operation, Channel, Observed, TargetMode};

/// `R` is the backend's own receipt, kept until the refreshed list confirms it.
#[derive(Debug, Clone)]
pub struct PinRemoval<R> {
    observed: Observed,
    block_id: Option<String>,
    workspace_id: Option<String>,
    receipt: Option<R>,
}

impl<R> Default for PinRemoval<R> {
    fn default() -> Self {
        Self { observed: Observed::default(), block_id: None, workspace_id: None, receipt: None }
    }
}

observed_operation!(PinRemoval<R>, Channel {
    effect: "mt024.sidebar-remove-pin",
    context: "wp-kernel-012-mt-024-v4",
    observer: "mt024.sidebar-pin-removal-completion",
    label: "MT-024 sidebar pin removal completion",
});

/// The meaning of one Remove control. Only identity, so the declared text equals the dispatched text.
pub fn semantic(workspace_id: &str, block_id: &str, target: &str) -> String {
    serde_json::json!({
        "action": "sidebar.remove-pin",
        "target_author_id": target,
        "workspace_id": workspace_id,
        "block_id": block_id,
    })
    .to_string()
}

impl<R> PinRemoval<R> {
    pub fn block_id(&self) -> Option<&str> {
        self.block_id.as_deref()
    }

    pub fn workspace_id(&self) -> Option<&str> {
        self.workspace_id.as_deref()
    }

    pub fn receipt(&self) -> Option<&R> {
        self.receipt.as_ref()
    }

    pub fn declaration(&self, target: &str, semantic: &str) -> Option<String> {
        let semantic = self.observed.bound_semantic(target, semantic);
        self.observed.declare(&Self::CHANNEL, TargetMode::Flexible, semantic)
    }

    /// One removal at a time. Another block has to wait, or it would run without a receipt.
    pub fn allows_dispatch(&self, workspace_id: &str, block_id: &str) -> bool {
        !self.is_pending()
            || (self.workspace_id.as_deref() == Some(workspace_id) && self.block_id.as_deref() == Some(block_id))
    }

    /// Answers for another workspace are dropped, so a removal bound to it can never end: forget it.
    pub fn reset_for_workspace_change(&mut self, workspace_id: &str) -> bool {
        if self.workspace_id.as_deref().is_none_or(|bound| bound == workspace_id) {
            return false;
        }
        self.observed.reset();
        self.block_id = None;
        self.workspace_id = None;
        self.receipt = None;
        true
    }

    pub fn begin(&mut self, now: Instant, target: String, workspace_id: String, block_id: String, semantic: String) {
        if self.observed.begin(now, target, semantic) {
            self.workspace_id = Some(workspace_id);
            self.block_id = Some(block_id);
            self.receipt = None;
        }
    }

    /// Keep the backend's receipt. This is no verdict yet. False for a receipt of another block.
    pub fn record_backend_receipt(&mut self, block_id: &str, receipt: R) -> bool {
        let own = self.is_pending() && self.block_id.as_deref() == Some(block_id);
        if own {
            self.receipt = Some(receipt);
        }
        own
    }
}
