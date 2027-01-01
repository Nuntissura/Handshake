//! Undo from the menu, and the Edit menu that offers it.

use std::time::Instant;

use crate::observed::{observed_operation, Channel, Observed, SameTarget, TargetMode};

/// `B` is the undo state before the action.
#[derive(Debug, Clone)]
pub struct UnifiedUndo<B> {
    observed: Observed,
    menu: SameTarget,
    baseline: Option<B>,
}

impl<B> Default for UnifiedUndo<B> {
    fn default() -> Self {
        Self { observed: Observed::default(), menu: SameTarget::default(), baseline: None }
    }
}

observed_operation!(UnifiedUndo<B>, Channel {
    effect: "mt035.unified-undo",
    context: "wp-kernel-012-mt-035-v4",
    observer: "mt035.argus-action-completion",
    label: "MT-035 unified undo action completion",
});

impl<B> UnifiedUndo<B> {
    pub fn baseline(&self) -> Option<&B> {
        self.baseline.as_ref()
    }

    pub fn menu_token(&self) -> Option<String> {
        self.menu.token("mt035.open-edit-menu", Self::CHANNEL.context)
    }

    pub fn complete_menu_open(&mut self) {
        self.menu.complete();
    }

    pub fn declaration(&self, semantic: &str) -> Option<String> {
        self.observed.declare(&Self::CHANNEL, TargetMode::Transient, semantic)
    }

    pub fn begin(&mut self, now: Instant, target: &str, semantic: String, baseline: B) {
        if self.observed.begin(now, target.to_owned(), semantic) {
            self.baseline = Some(baseline);
        }
    }
}
