//! Cross-surface drag payload + the CKC/Atelier embed reference shape (WP-KERNEL-012 MT-033, cluster E5).
//!
//! ## What this is
//!
//! [`DragPayload`] is the ONE typed value an egui `dnd_drag_source` stages and a `dnd_drop_zone` reads
//! when a user drags a CKC/Atelier item (media / character) from the [`crate::atelier_side_panel`]
//! into a native note (the rich-text editor) or onto the canvas board. It is the native peer of the
//! React `dataTransfer` MIME payloads the legacy editors used (`AtelierPanel.tsx` drag-out +
//! `LoomCanvasBoard.tsx` / `LoomTransclusionView.tsx` drop-in).
//!
//! ## The embed is an hsLink ATOM by ref_kind — NOT an invented `atelier_embed` node (the MT-014 lesson)
//!
//! The MT-033 contract scope text proposes inserting a custom `{node_type:"atelierEmbed", ...}` block
//! into the rich document. The KERNEL_BUILDER gate (2026-06-23) and the verified backend reality
//! established that this would NOT round-trip: the backend `knowledge_rich_documents.content_json` is the
//! Tiptap/ProseMirror shape, and a media/CKC embed is the EXISTING inline atom
//! [`crate::rich_editor::document_model::node::HsLinkNode`] (`{type:"hsLink", attrs:{refKind, refValue,
//! label, resolved}}`) discriminated by `refKind` — exactly how MT-014 modelled media embeds
//! (`images`/`video`/`album`/`slideshow`) and MT-015 modelled wikilinks. A dropped CKC item therefore
//! becomes an `hsLink` atom whose `refKind` is in the CKC family ([`ATELIER_EMBED_REF_KINDS`]) and whose
//! `refValue` is the atelier `item_id`, so it ROUND-TRIPS `content_json` through `saveRichDocument` /
//! `loadRichDocument` (AC-2) with zero backend changes and zero invented node types the backend would
//! drop on save.
//!
//! ## The canvas-add resolves to a loom block id — NOT an unsupported `atelier_item_id` field (MT-026)
//!
//! The contract scope text proposes `PUT /canvas/{id}/graph` with a `CanvasNodeInput{atelier_item_id}`.
//! MT-026 VERIFIED the real canvas route is `POST .../canvas-boards/{block_id}/placements` whose body is
//! `{placed_block_id, x, y, w, h}` — there is NO `atelier_item_id` field. So a canvas drop reuses the
//! existing [`crate::graph::canvas_board::CanvasDragPayload`] (`{block_id, title?}`) when the Atelier
//! item already carries a `loom_block_id`. If it does not, [`DragPayload::canvas_drag_payload`] returns
//! `None` and the canvas host first makes a real Loom block through existing routes (media import, or a
//! note card for a character) before sending that block's id as `placed_block_id`. Neither
//! path sends an unsupported `atelier_item_id` field (RISK-3 / MC-3).

use handshake_app_state_atelier_item::AtelierRef;
use serde::{Deserialize, Serialize};
use std::{any::Any, sync::Arc};

/// A reference to a Loom block being dragged across surfaces (the everything-is-a-block address). Carries
/// the block id + the workspace it lives in so a drop target can build a `loom://{workspace}/{block}`
/// reference or a canvas placement directly.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LoomBlockRef {
    /// The backend block id (the canvas `placed_block_id` / the rich-text transclusion `refValue`).
    pub block_id: String,
    /// The workspace the block lives in (for the `loom://` address).
    pub workspace_id: String,
}

impl LoomBlockRef {
    /// Build a Loom block reference.
    pub fn new(block_id: impl Into<String>, workspace_id: impl Into<String>) -> Self {
        Self {
            block_id: block_id.into(),
            workspace_id: workspace_id.into(),
        }
    }
}

/// The one typed drag payload an editor surface stages/reads through egui's `DragAndDrop` channel
/// (`dnd_drag_source` / `dnd_drop_zone`). It must be `Send + Sync + 'static` for egui's payload store
/// (compile-gated by the `drag_payload_is_send_sync_static` test), and it is `Serialize`/`Deserialize`
/// so a unit test proves the AtelierRef round-trips losslessly (AC-1 of the unit family).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum DragPayload {
    /// A CKC/Atelier artifact dragged from the atelier side panel.
    AtelierRef(AtelierRef),
    /// A Loom block dragged from a graph/canvas/note surface.
    LoomBlockRef(LoomBlockRef),
    /// Plain text dragged across surfaces (the universal fallback).
    PlainText(String),
}

/// Take a typed drag payload physically released over `response`.
///
/// The normal egui path requires `contains_pointer()`. Native and headless input streams may deliver
/// the mouse release and `PointerGone` in one frame, leaving only `latest_pos()` even though the release
/// occurred inside the target. The bounded rectangle fallback preserves that real drop while retaining
/// typed, take-once payload semantics.
pub fn take_released_payload_over<Payload>(response: &egui::Response) -> Option<Arc<Payload>>
where
    Payload: Any + Send + Sync,
{
    if let Some(payload) = response.dnd_release_payload::<Payload>() {
        return Some(payload);
    }
    let released_over_rect = response.ctx.input(|input| {
        input.pointer.any_released()
            && input
                .pointer
                .latest_pos()
                .is_some_and(|position| response.rect.contains(position))
    });
    if released_over_rect {
        egui::DragAndDrop::take_payload::<Payload>(&response.ctx)
    } else {
        None
    }
}

impl DragPayload {
    /// Convert an `AtelierRef` payload into the inline `hsLink` atom that gets inserted into a rich
    /// document at the caret (the rich-text drop path). `refKind` is the CKC kind, `refValue` is the
    /// atelier `item_id`, `label` is the display label, `resolved=true` (a dropped item is a deliberate,
    /// known reference). Returns `None` for a non-atelier payload (only an `AtelierRef` becomes an embed
    /// atom). This is the SINGLE place the embed shape is built, so the round-trip + the drop path use
    /// the same construction (no parallel reimplementation).
    pub fn to_hs_link(&self) -> Option<crate::rich_editor::document_model::node::HsLinkNode> {
        match self {
            DragPayload::AtelierRef(r) => {
                let mut node = crate::rich_editor::document_model::node::HsLinkNode::new(
                    r.ref_kind(),
                    r.item_id.clone(),
                    r.label.clone(),
                );
                node.resolved = true;
                Some(node)
            }
            DragPayload::LoomBlockRef(_) | DragPayload::PlainText(_) => None,
        }
    }

    /// Convert this payload into the canvas board's [`crate::graph::canvas_board::CanvasDragPayload`]
    /// (a block-id reference), or `None` when it cannot be placed as a block.
    ///
    /// - An `AtelierRef` is directly placeable only when it carries a `loom_block_id` (MT-026: the
    ///   placement body takes a `placed_block_id`, never an `atelier_item_id`). An unresolved item
    ///   returns `None` from this conversion so the canvas host can resolve it through the canonical
    ///   Loom block API before placing the resulting real block.
    /// - A `LoomBlockRef` is always placeable (it already carries the block id).
    /// - Plain text is not a block reference -> `None`.
    pub fn canvas_drag_payload(&self) -> Option<crate::graph::canvas_board::CanvasDragPayload> {
        match self {
            DragPayload::AtelierRef(r) => r.loom_block_id.as_ref().map(|block_id| {
                crate::graph::canvas_board::CanvasDragPayload {
                    block_id: block_id.clone(),
                    title: Some(r.display_label()),
                }
            }),
            DragPayload::LoomBlockRef(b) => Some(
                crate::graph::canvas_board::CanvasDragPayload::new(b.block_id.clone()),
            ),
            DragPayload::PlainText(_) => None,
        }
    }
}
