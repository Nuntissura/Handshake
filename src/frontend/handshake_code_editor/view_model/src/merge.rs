//! A merge of two changed texts with their common base.

use handshake_diff_merge::{MergeBlock, MergeChoice, MergeEngine, MergeStatus};
use handshake_text_mechanics::buffer::TextBuffer;

/// The three texts, the choices made for their conflicts and the result.
pub struct MergeState {
    base: TextBuffer,
    local: TextBuffer,
    remote: TextBuffer,
    blocks: Vec<MergeBlock>,
    merged: TextBuffer,
}

impl MergeState {
    pub fn new(base: TextBuffer, local: TextBuffer, remote: TextBuffer) -> Self {
        let blocks = MergeEngine::three_way(&base, &local, &remote);
        let merged = MergeEngine::apply(&base, &local, &remote, &blocks);
        Self {
            base,
            local,
            remote,
            blocks,
            merged,
        }
    }

    pub fn blocks(&self) -> &[MergeBlock] {
        &self.blocks
    }

    pub fn merged(&self) -> &TextBuffer {
        &self.merged
    }

    pub fn conflict_count(&self) -> usize {
        self.blocks
            .iter()
            .filter(|block| block.status == MergeStatus::Conflict)
            .count()
    }

    /// Does nothing for a block that does not exist.
    pub fn choose(&mut self, block: usize, choice: MergeChoice) {
        if let Some(block) = self.blocks.get_mut(block) {
            block.chosen = Some(choice);
            self.merged = MergeEngine::apply(&self.base, &self.local, &self.remote, &self.blocks);
        }
    }
}
