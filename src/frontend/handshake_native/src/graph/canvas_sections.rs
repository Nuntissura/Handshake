//! Loom canvas section/group FRAMES (WP-KERNEL-012 MT-061, cluster E3) — the Obsidian-Canvas-class
//! titled-container layer for the native [`crate::graph::canvas_board::LoomCanvasBoard`].
//!
//! ## What this is
//!
//! MT-026 delivered the abstract `group_id` on a placement (set by the `Group (N)` toolbar action and
//! persisted via `PATCH .../canvas-placements/:id {group_id}`), but a group was an INVISIBLE attribute —
//! there was no on-canvas container. This module promotes each distinct non-null `group_id` returned by
//! `getCanvasBoard` into a VISIBLE, titled, rounded-rectangle FRAME drawn BEHIND its member cards
//! (Obsidian-Canvas "section"). It owns:
//!   - [`SectionFrame`] — one derived frame: `{ id, label, rect (canvas space), color }`.
//!   - [`SectionLayer`] — the per-frame set derived from the placements + board section metadata.
//!   - [`SectionLayer::which_section`] — deterministic drop-target hit-testing used during a card-move
//!     drag-drop to assign the dropped card to a section (or clear it when the drop is outside all
//!     frames).
//!
//! ## Reference-not-copy (the load-bearing MT-061 invariant)
//!
//! A section frame is PURE PROJECTION: it is DERIVED from the placements' `group_id` each frame and owns
//! NO authority. Assigning a card to a section mutates ONLY the placement record's `group_id` (the SAME
//! `PATCH .../canvas-placements/:id` route MT-026 already uses for the abstract group); it NEVER touches
//! the underlying loom block. So sectioning a block-backed card can never duplicate or fork a block — the
//! placement's `placed_block_id` is unchanged (proven by the block_id-set-invariance test, AC-061-5).
//!
//! ## Deterministic hit-test precedence (RISK-061-4 / MC-061-4)
//!
//! Frames derived from member-card bounds can OVERLAP or NEST. [`SectionLayer::which_section`] resolves
//! ambiguity deterministically: among all frames CONTAINING the drop point, the SMALLEST-area frame wins
//! (the topmost / most-specific enclosing section — a nested child beats its parent). Ties on area break
//! by the frame `id` (lexicographic) so the result is fully deterministic regardless of derivation order.
//!
//! ## Theme tokens (CONTROL-4)
//!
//! Every frame color comes from [`crate::theme::palette::canvas_section_palette`] (a sanctioned `Color32`
//! home). This module constructs NO `Color32` literal — the no-hardcoded-color guard
//! (`tests/test_theme.rs`) exempts only `palette.rs`/`syntax.rs`.
//!
//! ## AccessKit (HBR-SWARM)
//!
//! Each frame emits a live AccessKit node `canvas.section.{group_id}` (sanitized) with `Role::Group` and
//! the section label as the accessible name, so an out-of-process swarm agent reads the canvas's sections
//! by stable id. The author_id format and sanitization match the placement-card convention.

use std::collections::BTreeMap;

use egui::{Pos2, Rect, Vec2};

use crate::graph::canvas_board::CanvasPlacementCard;
use crate::theme::palette::{canvas_section_palette, CANVAS_SECTION_PALETTE_LEN};

/// Author_id prefix for a section frame. The full id is `canvas.section.{sanitized_group_id}`.
pub const SECTION_AUTHOR_ID_PREFIX: &str = "canvas.section.";

/// Padding (canvas units) added around the union of a section's member-card rects when the frame is
/// derived from member bounds, so the frame reads as a container with breathing room around its cards.
pub const SECTION_PADDING: f32 = 24.0;

/// Extra height (canvas units) reserved at the top of a derived frame for the section title label, so the
/// title sits above the member cards rather than overlapping the topmost card.
pub const SECTION_TITLE_BAND: f32 = 22.0;

/// The stable AccessKit author_id for a section frame, sanitizing `group_id` to `[a-z0-9-]` (reusing the
/// shell's slugger) so a raw group id with slashes/colons can never break AccessKit tree integrity.
pub fn section_author_id(group_id: &str) -> String {
    format!(
        "{SECTION_AUTHOR_ID_PREFIX}{}",
        crate::project_tree::stable_part(group_id)
    )
}

/// One derived section/group FRAME: a titled rounded-rectangle container drawn behind its member cards.
/// `rect` is in CANVAS space (the board applies the canvas->screen transform at paint time). The frame is
/// a pure projection of the placements' `group_id` + board section metadata — it owns no authority.
#[derive(Debug, Clone, PartialEq)]
pub struct SectionFrame {
    /// The `group_id` this frame visualizes (the placement field; the section's stable identity).
    pub id: String,
    /// The human-readable section label (board section/group metadata, falling back to the `group_id`).
    pub label: String,
    /// The frame's bounds in CANVAS space (union of member-card rects, padded — or board-supplied frame
    /// geometry when the payload carries one).
    pub rect: Rect,
    /// The per-section identity color (theme token from [`canvas_section_palette`]). Drawn translucent
    /// for the fill + opaque for the border/title at paint time.
    pub color: egui::Color32,
}

impl SectionFrame {
    /// The frame's area in canvas units (used by [`SectionLayer::which_section`]'s smallest-wins
    /// precedence). A degenerate (non-positive) rect yields `0.0` so it never wins a containment tie.
    pub fn area(&self) -> f32 {
        (self.rect.width().max(0.0)) * (self.rect.height().max(0.0))
    }
}

/// The set of section frames derived for the current board state. Re-derived each frame from the
/// placements' `group_id` so a removed/cleared group's frame DISAPPEARS (deletion-by-absence) and a new
/// group's frame appears without any per-frame mutation.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct SectionLayer {
    pub frames: Vec<SectionFrame>,
}

impl SectionLayer {
    /// Derive the section layer from `placements` and an optional `labels` map (board section/group
    /// metadata: `group_id -> label`). One frame per distinct NON-NULL `group_id`; its rect is the union
    /// of its member cards' canvas rects, padded by [`SECTION_PADDING`] (+ a [`SECTION_TITLE_BAND`] at the
    /// top for the title). The label is `labels[group_id]` when present, else the `group_id` string.
    ///
    /// Colors are assigned by the group's discovery order (first appearance scanning `placements`) modulo
    /// the [`canvas_section_palette`], so the same `group_id` reads with the same hue across reloads as
    /// long as the membership order is stable; the assignment is recomputed deterministically here.
    pub fn derive(placements: &[CanvasPlacementCard], labels: &BTreeMap<String, String>) -> Self {
        // Group member rects by group_id, preserving first-appearance order for stable color assignment.
        let mut order: Vec<String> = Vec::new();
        let mut bounds: BTreeMap<String, Rect> = BTreeMap::new();
        for card in placements {
            let Some(gid) = card.group_id.as_ref() else {
                continue;
            };
            if gid.trim().is_empty() {
                continue; // an empty-string group_id is "ungrouped" — never a frame
            }
            let card_rect =
                Rect::from_min_size(Pos2::new(card.x, card.y), Vec2::new(card.w, card.h));
            match bounds.get_mut(gid) {
                Some(existing) => *existing = existing.union(card_rect),
                None => {
                    order.push(gid.clone());
                    bounds.insert(gid.clone(), card_rect);
                }
            }
        }

        let palette = canvas_section_palette();
        let mut frames = Vec::with_capacity(order.len());
        for (idx, gid) in order.iter().enumerate() {
            let raw = bounds[gid];
            // Pad the member union, reserving a title band at the top so the label never overlaps a card.
            let rect = Rect::from_min_max(
                Pos2::new(
                    raw.min.x - SECTION_PADDING,
                    raw.min.y - SECTION_PADDING - SECTION_TITLE_BAND,
                ),
                Pos2::new(raw.max.x + SECTION_PADDING, raw.max.y + SECTION_PADDING),
            );
            let label = labels
                .get(gid)
                .filter(|l| !l.trim().is_empty())
                .cloned()
                .unwrap_or_else(|| gid.clone());
            frames.push(SectionFrame {
                id: gid.clone(),
                label,
                rect,
                color: palette[idx % CANVAS_SECTION_PALETTE_LEN],
            });
        }
        Self { frames }
    }

    /// The `group_id` of the section frame that should claim a card dropped at `canvas_pos`, or `None`
    /// when the drop falls outside ALL frames (the caller then CLEARS the card's group assignment).
    ///
    /// Deterministic precedence (RISK-061-4 / MC-061-4): among all frames CONTAINING `canvas_pos`, the
    /// SMALLEST-area frame wins (the most-specific enclosing section — a nested child beats its parent).
    /// Ties on area break by the frame `id` lexicographically, so the result is fully deterministic
    /// regardless of derivation order or floating-point equality.
    pub fn which_section(&self, canvas_pos: Pos2) -> Option<&str> {
        self.frames
            .iter()
            .filter(|f| f.rect.contains(canvas_pos))
            .min_by(|a, b| {
                a.area()
                    .partial_cmp(&b.area())
                    .unwrap_or(std::cmp::Ordering::Equal)
                    .then_with(|| a.id.cmp(&b.id))
            })
            .map(|f| f.id.as_str())
    }

    /// The frame for a given `group_id`, if derived (used by the board to look up a frame's color/rect).
    pub fn frame(&self, group_id: &str) -> Option<&SectionFrame> {
        self.frames.iter().find(|f| f.id == group_id)
    }

    /// `true` when there are no frames (no grouped placements) — the board skips the section-draw pass.
    pub fn is_empty(&self) -> bool {
        self.frames.is_empty()
    }
}
