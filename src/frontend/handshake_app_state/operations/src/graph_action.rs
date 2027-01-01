//! Graph, canvas and collection actions: open a node, add or remove an edge or placement, move a card.

use std::time::Instant;

use crate::observed::{observed_operation, Channel, Observed, TargetMode};

/// Whether an event that reaches the host may run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DispatchGate {
    /// A person acted, or the model acted on something else.
    NoModelActivation,
    Accepted,
    /// The model acted on a state that is no longer there.
    RejectedStale,
}

/// What the host learns while the action runs. It starts empty with every action.
#[derive(Debug, Clone, Default)]
pub struct Progress {
    pub raw_block_id: Option<String>,
    pub pending_payload: Option<String>,
    pub rich_load_generation: Option<u64>,
    pub operation_outcome: Option<Result<(), String>>,
    pub operation_cell_identity: Option<usize>,
    pub backend_operation_generation: Option<u64>,
    /// The action's generation when its request was sent or refused.
    pub operation_generation: Option<u64>,
    pub operation_result_identity: Option<String>,
}

#[derive(Debug, Clone, Default)]
pub struct GraphAction {
    observed: Observed,
    pub progress: Progress,
}

observed_operation!(GraphAction, Channel {
    effect: "mt042.graph-open-node",
    context: "wp-kernel-012-mt-042-v4",
    observer: "mt042.graph-open-completion",
    label: "MT-042 graph open completion",
});

impl GraphAction {
    /// Unlike a menu row, a graph node keeps its declaration while an action runs.
    pub fn declaration(&self, target: &str, semantic: &str, mode: TargetMode) -> Option<String> {
        Self::CHANNEL.declare(mode, self.generation(), self.observed.bound_semantic(target, semantic))
    }

    pub fn begin(
        &mut self,
        now: Instant,
        target: String,
        raw_block_id: Option<String>,
        pending_payload: Option<String>,
        semantic: String,
    ) {
        if self.observed.begin(now, target, semantic) {
            self.progress = Progress { raw_block_id, pending_payload, ..Progress::default() };
        }
    }

    pub fn settle_for_next_action(&mut self) {
        if self.observed.is_settled() {
            self.observed.reset();
            self.progress = Progress::default();
        }
    }

    /// Whether an answer from this cell belongs to the action that runs now.
    pub fn owns_cell(&self, cell: usize) -> bool {
        self.progress.operation_cell_identity == Some(cell)
            && self.progress.operation_generation == Some(self.generation())
    }

    /// The action now waits for the answer in this cell.
    pub fn await_cell(&mut self, cell: usize) {
        self.progress.operation_cell_identity = Some(cell);
        self.progress.operation_generation = Some(self.generation());
    }

    /// The action ended before a request was sent.
    pub fn refuse(&mut self, error: String) {
        self.progress.operation_generation = Some(self.generation());
        self.progress.operation_outcome = Some(Err(error));
    }
}
