//! Selecting the CKC module.

use std::time::Instant;

use crate::observed::{observed_operation, Channel, Observed, TargetMode};

pub const TARGET: &str = "module-ckc";

#[derive(Debug, Clone, Default)]
pub struct Select {
    observed: Observed,
}

observed_operation!(Select, Channel {
    effect: "mt046.select-ckc-module",
    context: "wp-kernel-012-mt-046-v4",
    observer: "mt046.ckc-module-completion",
    label: "MT-046 CastKit module completion",
});

pub fn semantic() -> String {
    serde_json::json!({
        "action": "select-module",
        "target": TARGET,
        "expected_active_module": "CKC",
    })
    .to_string()
}

impl Select {
    /// The menu closes with the click, so the control is usually gone when the switch is done.
    pub fn declaration(&self) -> Option<String> {
        let own = semantic();
        self.observed.declare(&Self::CHANNEL, TargetMode::Flexible, self.semantic().unwrap_or(&own))
    }

    pub fn begin(&mut self, now: Instant, semantic: String) {
        self.observed.begin(now, TARGET.to_owned(), semantic);
    }

    pub fn update(&mut self, ckc_selected: bool) {
        if ckc_selected {
            self.observed.applied(serde_json::json!({ "active_module": "CKC", "target": TARGET }).to_string());
        }
    }
}
