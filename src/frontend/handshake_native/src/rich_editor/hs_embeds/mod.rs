//! Host admission and rendering for persisted note-block embeds.
mod runtime;
mod view;
pub(crate) use runtime::Cache;
pub(crate) use view::{Action, Frame};

pub(crate) use handshake_rich_editor_embed_model::note_embed::*;
use handshake_rich_document_model::node::{BlockNode, NodeKind};
use handshake_rich_editor_block_identity::references;
use handshake_rich_editor_embed_model::{Key, Status};

pub(super) fn observe_preview(phase: crate::diagnostics::gui_events::GuiDiagnosticPhase) {
    use crate::diagnostics::gui_events::{record_gui_observation, GuiDiagnosticOperation};
    let _ = record_gui_observation(GuiDiagnosticOperation::NoteEmbedPreview, phase);
}
