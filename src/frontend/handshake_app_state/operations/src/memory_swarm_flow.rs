//! The memory pack beside the editors: open its pane, refresh it, cancel a proposal, switch tabs.

use std::collections::BTreeMap;
use std::time::Instant;

use crate::observed::{observed_operation, Channel, Observed, SameTarget, TargetMode};

pub const RELEVANT_MEMORY_MENU_TARGET: &str = "menu.editors.relevant-memory";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Expectation {
    OpenRelevantMemoryPane,
    RefreshMemoryPack {
        context_key: String,
        prior_completed: u64,
        prior_generation: u64,
    },
    CancelProposalDialog {
        operation_id: String,
    },
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PackState {
    pub context_key: String,
    pub completed: u64,
    pub generation: u64,
    pub in_flight: bool,
    pub state: String,
    pub items: usize,
}

impl PackState {
    pub fn is_terminal(&self) -> bool {
        !self.in_flight && matches!(self.state.as_str(), "ready" | "empty" | "error")
    }
}

#[derive(Debug, Clone, Default)]
pub struct MemorySwarmFlow {
    observed: Observed,
    expectation: Option<Expectation>,
    tabs: BTreeMap<String, SameTarget>,
    /// The tab control whose activation was dispatched and is not seen yet.
    pub bound_tab: Option<String>,
}

observed_operation!(MemorySwarmFlow, Channel {
    effect: "mt065.fems-swarm-flow",
    context: "wp-kernel-012-mt-065-v5",
    observer: "mt065.fems-swarm-flow-completion",
    label: "MT-065 FEMS swarm flow completion",
});

impl MemorySwarmFlow {
    pub fn expectation(&self) -> Option<&Expectation> {
        self.expectation.as_ref()
    }

    pub fn declaration(&self, target: &str, semantic: &str, persistent: bool) -> Option<String> {
        let mode = if persistent { TargetMode::Persistent } else { TargetMode::Transient };
        self.observed.declare(&Self::CHANNEL, mode, self.observed.bound_semantic(target, semantic))
    }

    pub fn begin(&mut self, now: Instant, target: String, semantic: String, expectation: Expectation) {
        if self.observed.begin(now, target, semantic) {
            self.expectation = Some(expectation);
        }
    }

    pub fn tab_token(&self, tab: &str) -> Option<String> {
        let state = self.tabs.get(tab).copied().unwrap_or_default();
        state.token(&format!("mt065.activate-{tab}"), Self::CHANNEL.context)
    }

    pub fn complete_tab_activation(&mut self, tab: &str) {
        self.tabs.entry(tab.to_owned()).or_default().complete();
    }
}
