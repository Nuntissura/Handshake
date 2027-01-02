//! A capture from Stage put into the note counts as placed only when a save of the note holds it.

use handshake_rich_document_model::node::HsLinkNode;
use handshake_rich_editor_saving::SaveOutcome;

use crate::{saved_content_contains_exact_hs_link, EditorSession};

/// What became of saving the note with a capture from Stage in it.
pub enum StageEmbedSaveCompletion {
    Persisted,
    Failed(String),
}

impl<V> EditorSession<V> {
    /// Whether a save for a capture can start now.
    pub fn stage_embed_can_be_saved(&self) -> Result<(), String> {
        if self.pending_stage_embed_save.is_some() {
            return Err("another Stage embed is still awaiting document persistence".to_owned());
        }
        let Some(save) = self.save.as_ref() else {
            return Err("Stage embed target has no canonical save context".to_owned());
        };
        if save.is_saving() {
            return Err("Stage embed target document already has a save in flight".to_owned());
        }
        Ok(())
    }

    /// Saves the note for a capture that is already in it, and waits for that save.
    pub fn save_stage_embed(&mut self, link: HsLinkNode) -> Result<(), String> {
        self.stage_embed_can_be_saved()?;
        if !saved_content_contains_exact_hs_link(&self.current_content_json(), &link) {
            return Err(
                "canonical Stage embed save requested before the exact hsLink was published".to_owned(),
            );
        }
        self.pending_stage_embed_save = Some(link);
        if !self.request_save_for_host() {
            self.pending_stage_embed_save = None;
            return Err("the embed is in the note, but the note could not be saved".to_owned());
        }
        Ok(())
    }

    /// What became of the last capture, told once.
    pub fn take_stage_embed_save_completion(&mut self) -> Option<StageEmbedSaveCompletion> {
        self.pending_stage_embed_completion.take()
    }

    pub(crate) fn settle_stage_embed(&mut self, outcome: &SaveOutcome) {
        let Some(link) = self.pending_stage_embed_save.as_ref() else { return };
        let failure = match outcome {
            SaveOutcome::Saved { saved_content, .. } => {
                if saved_content_contains_exact_hs_link(saved_content, link) {
                    self.pending_stage_embed_save = None;
                    self.pending_stage_embed_completion = Some(StageEmbedSaveCompletion::Persisted);
                    return;
                }
                let message = "Document save completed without the exact pending Stage embed tuple; success was withheld";
                self.interop_error = Some(message.to_owned());
                message.to_owned()
            }
            SaveOutcome::Conflict { .. } => {
                "Stage embed save conflicted; choose Keep Yours to retry or Keep Server to discard".to_owned()
            }
            SaveOutcome::Failed { error, .. } => {
                format!("Stage embed save failed and remains pending for retry: {error}")
            }
            SaveOutcome::Stale { .. } => return,
        };
        self.pending_stage_embed_completion = Some(StageEmbedSaveCompletion::Failed(failure));
    }

    pub(crate) fn discard_stage_embed(&mut self) {
        if self.pending_stage_embed_save.take().is_some() {
            self.pending_stage_embed_completion = Some(StageEmbedSaveCompletion::Failed(
                "Stage embed was discarded by Keep Server conflict resolution".to_owned(),
            ));
        }
    }
}
