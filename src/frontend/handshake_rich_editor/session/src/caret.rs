//! The caret and the selection: where they stand, how they move, and how a pointer sets them.

use handshake_rich_document_model::node::{BlockNode, Child};
use handshake_rich_document_model::position::DocPosition;
use handshake_rich_document_model::selection::Selection;
use handshake_rich_editor_embed_model::standalone::takes_caret;
use handshake_rich_editor_layout_requests::{Area, TextBox};
use handshake_rich_editor_selection as rich_selection;

use crate::EditorSession;

/// The text blocks the host painted last, in page order.
pub trait PaintedPage {
    fn len(&self) -> usize;
    fn is_empty(&self) -> bool {
        self.len() == 0
    }
    /// The path of the block a painted text shows.
    fn block(&self, index: usize) -> &[usize];
    fn area(&self, index: usize) -> Area;
    fn text_box(&self, index: usize, block: &BlockNode) -> TextBox;
}

/// What a pointer picks at the place it points at.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Pick {
    Caret { extend: bool },
    Word,
    Block,
}

/// What a caret movement knows beyond the document position. It only holds while the caret still stands
/// at `at`; any other change of the caret makes it void.
pub(crate) struct CaretHint {
    pub(crate) at: rich_selection::TextPoint,
    /// The caret is shown at the start of a wrapped line, not at the end of the line above.
    pub(crate) next_line: bool,
    /// The column that repeated Up and Down keep aiming at.
    pub(crate) goal_x: Option<f32>,
}

fn text_box(page: &dyn PaintedPage, document: &BlockNode, index: usize) -> TextBox {
    // A page painted before the last edit can name a block that is gone; it then has no text.
    match rich_selection::text_block(document, page.block(index)) {
        Some(block) => page.text_box(index, block),
        None => page.text_box(index, &BlockNode::paragraph("")),
    }
}

impl<V> EditorSession<V> {
    /// The caret place of the selection's moving end.
    pub fn caret_point(&self, document: &BlockNode) -> Option<rich_selection::TextPoint> {
        match &self.selection {
            Selection::Text { head, .. } => rich_selection::point_at(document, head),
            Selection::Node { .. } => None,
        }
    }

    /// Put the caret at `point`; `extend` keeps the other end of the selection.
    pub fn place_caret(
        &mut self,
        document: &BlockNode,
        point: rich_selection::TextPoint,
        next_line: bool,
        goal_x: Option<f32>,
        extend: bool,
    ) {
        let head = rich_selection::position_at(document, &point);
        self.selection = match &self.selection {
            Selection::Text { anchor, .. } if extend => Selection::text(anchor.clone(), head),
            _ => Selection::caret(head),
        };
        self.caret_hint = Some(CaretHint { at: point, next_line, goal_x });
        self.reveal_caret = true;
    }

    pub fn caret_place(
        &self,
        point: &rich_selection::TextPoint,
    ) -> handshake_rich_editor_layout_requests::Place {
        handshake_rich_editor_layout_requests::Place {
            offset: point.offset,
            next_line: self.caret_hint.as_ref().is_some_and(|hint| hint.at == *point && hint.next_line),
        }
    }

    /// Select everything: in a table cell first the cell, then the whole note.
    pub fn select_all(&mut self) -> bool {
        let selected = self.with_document(|document| rich_selection::select_all(document, &self.selection));
        let Ok(Some(selection)) = selected else { return false };
        self.selection = selection;
        true
    }

    /// After loading or undo the caret can stand where the note has no text, for example when it starts
    /// with a list, a table or a quote. Move it to the first text then.
    pub fn keep_caret_in_text(&mut self) {
        let moved = self.with_document(|document| {
            handshake_rich_editor_selection::recover_caret(document, &self.selection, &takes_caret)
        });
        if let Ok(Some(position)) = moved {
            self.selection = Selection::caret(position);
        }
    }

    /// Prepare the caret for typed text: a caret on a card (media, transclusion), or in a note without
    /// any text, gets a new paragraph.
    pub fn prepare_typing(&mut self) {
        let Ok(document) = self.document_snapshot() else { return };
        if matches!(self.selection, Selection::Text { .. }) && self.selection.is_collapsed() {
            let on = self.caret_point(&document).map(|point| point.block);
            let typable = on.as_deref()
                .and_then(|path| rich_selection::text_block(&document, path))
                .is_some_and(takes_caret);
            if !typable {
                self.edit_with_state(|doc, undo, state| {
                    match rich_selection::add_paragraph(doc, on.as_deref(), &state.actor_id) {
                        Ok((receipt, caret)) => {
                            undo.push(receipt);
                            state.selection = Selection::caret(rich_selection::position_at(doc, &caret));
                        }
                        Err(error) => {
                            state.interop_error = Some(format!("The text could not be changed: {error}"));
                        }
                    }
                });
                return;
            }
        }
        self.give_caret_a_run();
    }

    /// Make both ends of the selection edit-ready: next to an inline atom there may be no text run.
    pub fn give_caret_a_run(&mut self) {
        let Selection::Text { anchor, head } = self.selection.clone() else { return };
        let Ok(document) = self.document_snapshot() else { return };
        let ends = [&anchor, &head].map(|end| rich_selection::point_at(&document, end));
        let [Some(anchor_at), Some(head_at)] = ends else { return };
        let mut positions = vec![anchor, head];
        positions.sort_by(|a, b| b.path.cmp(&a.path));
        positions.dedup_by(|a, b| a.path == b.path);
        if positions.iter().all(|at| rich_selection::leaf_exists(&document, at)) {
            return;
        }
        self.edit_with_state(|doc, undo, state| {
            for position in &positions {
                match rich_selection::add_caret_run(doc, position, &state.actor_id) {
                    Some(Ok(receipt)) => undo.push(receipt),
                    Some(Err(error)) => {
                        state.interop_error = Some(format!("The text could not be changed: {error}"));
                        return;
                    }
                    None => {}
                }
            }
            state.selection = Selection::text(
                rich_selection::position_at(doc, &anchor_at),
                rich_selection::position_at(doc, &head_at),
            );
        });
    }

    /// Stand a caret at the side of a run border from which the next deletion works.
    pub fn settle_caret(&mut self, delete_forward: bool) {
        if !self.selection.is_collapsed() {
            return;
        }
        let Ok(document) = self.document_snapshot() else { return };
        if let Some(point) = self.caret_point(&document) {
            self.selection = Selection::caret(if delete_forward {
                rich_selection::position_before_next(&document, &point)
            } else {
                rich_selection::position_at(&document, &point)
            });
        }
    }

    /// WP-KERNEL-012 MT-056: place an anchored whole-block selection across the top-level block at
    /// `path` THROUGH the EXISTING MT-012 selection model — a [`Selection::Text`] spanning the block's
    /// first text leaf from offset 0 to its end (so the heading reads as selected), falling back to a
    /// [`Selection::Node`] whole-node selection when the block has no text leaf (an atom block). This is
    /// the ONE selection mechanism (RISK-002 / MC-002 — no second selection path), so cross-pane (E5)
    /// selection stays consistent. No-op when the block is gone (RISK-003 / MC-003).
    pub fn select_block(&mut self, path: &[usize]) {
        let document = match self.document_snapshot() { Ok(document) => document, Err(_) => { return; } };
        let Some(&idx) = path.first() else { return };
        let Some(block) = document.children.get(idx).and_then(Child::as_block) else {
            return; // stale path — let the next rebuild drop the entry (MC-003).
        };
        // Find the first text leaf in the block so the selection covers its heading text. A heading is a
        // single text leaf at child 0, but we scan to be robust to a marked-run split.
        let first_text = block
            .children
            .iter()
            .position(|c| c.as_text().is_some())
            .map(|leaf_idx| {
                (
                    leaf_idx,
                    block.children[leaf_idx]
                        .as_text()
                        .expect("checked")
                        .text
                        .len_chars(),
                )
            });
        self.selection = match first_text {
            Some((leaf_idx, len)) => {
                let anchor = DocPosition::new(vec![idx, leaf_idx], 0);
                let head = DocPosition::new(vec![idx, leaf_idx], len);
                Selection::text(anchor, head)
            }
            None => Selection::node(vec![idx]),
        };
    }

    /// Move the caret with an arrow key, Home or End.
    pub fn step_caret(&mut self, page: &dyn PaintedPage, step: rich_selection::CaretStep, extend: bool) {
        use rich_selection::CaretStep;
        let Ok(document) = self.document_snapshot() else { return };
        let Some(from) = self.caret_point(&document) else { return };
        if let Some(to) = rich_selection::document_step(
            &document, &self.selection, &from, step, extend, &takes_caret,
        ) {
            self.place_caret(&document, to, false, None, extend);
            return;
        }
        if matches!(step, CaretStep::LineStart | CaretStep::LineEnd) {
            let to_end = step == CaretStep::LineEnd;
            let edge = |block: Vec<usize>| {
                let len = rich_selection::text_block(&document, &block).map_or(0, rich_selection::block_len);
                rich_selection::TextPoint::new(block, if to_end { len } else { 0 })
            };
            let (to, next_line) = {
                let line = (0..page.len()).find(|index| page.block(*index) == from.block)
                    .and_then(|index| text_box(page, &document, index).line_ends(self.caret_place(&from)));
                match line {
                    Some((start, end)) => {
                        let place = if to_end { end } else { start };
                        (rich_selection::TextPoint::new(from.block, place.offset), place.next_line)
                    }
                    None => (edge(from.block), false),
                }
            };
            self.place_caret(&document, to, next_line, None, extend);
            return;
        }
        let down = step == CaretStep::Down;
        let load = |index| text_box(page, &document, index);
        let goal_x = self.caret_hint.as_ref().filter(|hint| hint.at == from).and_then(|hint| hint.goal_x);
        let areas: Vec<_> = (0..page.len()).map(|index| page.area(index)).collect();
        let landed = (0..page.len()).find(|index| page.block(*index) == from.block).and_then(|current| {
            handshake_rich_editor_layout_requests::step_line(
                &areas, &load, current, self.caret_place(&from), goal_x, down)
        });
        let landed = match landed {
            Some(to) => {
                let block = page.block(to.area).to_vec();
                rich_selection::text_block(&document, &block).map(|_| (
                    rich_selection::TextPoint::new(block, to.place.offset),
                    to.place.next_line,
                    Some(to.goal_x),
                ))
            }
            // The caret's block is not on the page (not painted yet): go by the document.
            None => rich_selection::neighbour_block(&document, &from.block, down, &takes_caret)
                .map(|block| (rich_selection::TextPoint::new(block, from.offset), false, None)),
        };
        if let Some((mut to, next_line, goal_x)) = landed {
            let len = rich_selection::text_block(&document, &to.block).map_or(0, rich_selection::block_len);
            to.offset = to.offset.min(len);
            self.place_caret(&document, to, next_line, goal_x, extend);
        }
    }

    /// The rectangles the selected text covers on the page painted in this frame.
    pub fn selected_areas(&self, page: &dyn PaintedPage) -> Vec<handshake_rich_editor_layout_requests::Area> {
        if self.selection.is_collapsed() {
            return Vec::new();
        }
        let Ok(document) = self.document_snapshot() else { return Vec::new() };
        let Some((start, end)) = rich_selection::selection_range(&document, &self.selection) else {
            return Vec::new();
        };
        let mut covered = Vec::new();
        for index in 0..page.len() {
            let block = page.block(index);
            if block < start.block.as_slice() || block > end.block.as_slice() {
                continue;
            }
            let from = if block == start.block { start.offset } else { 0 };
            let past_end = block != end.block;
            let to = if past_end {
                rich_selection::text_block(&document, block).map_or(0, rich_selection::block_len)
            } else {
                end.offset
            };
            covered.extend(text_box(page, &document, index).covered(from, to, past_end));
        }
        covered
    }

    /// Where the caret stands on the page.
    pub fn caret_area(&self, page: &dyn PaintedPage) -> Option<Area> {
        let document = self.document_snapshot().ok()?;
        let point = self.caret_point(&document)?;
        let index = (0..page.len()).find(|index| page.block(*index) == point.block)?;
        page.text_box(index, rich_selection::text_block(&document, &point.block)?)
            .caret_area(self.caret_place(&point))
    }

    /// Sets the caret or the selection at a place on the page. False when there is no text there.
    pub fn point_at(&mut self, page: &dyn PaintedPage, x: f32, y: f32, pick: Pick) -> bool {
        let Ok(document) = self.document_snapshot() else { return false };
        let areas: Vec<_> = (0..page.len()).map(|index| page.area(index)).collect();
        let load = |index| text_box(page, &document, index);
        let hit = handshake_rich_editor_layout_requests::place_at(&areas, &load, x, y);
        let Some((index, place)) = hit else { return false };
        let block = page.block(index).to_vec();
        let Some(node) = rich_selection::text_block(&document, &block) else { return false };
        let point = |offset| rich_selection::TextPoint::new(block.clone(), offset);
        let whole = match pick {
            Pick::Caret { extend } => {
                self.place_caret(&document, point(place.offset), place.next_line, None, extend);
                None
            }
            Pick::Word => Some(rich_selection::word_at(node, place.offset)),
            Pick::Block => Some((0, rich_selection::block_len(node))),
        };
        if let Some((start, end)) = whole {
            self.place_caret(&document, point(start), false, None, false);
            self.place_caret(&document, point(end), false, None, true);
        }
        // The pointer already points at what the user sees.
        self.reveal_caret = false;
        true
    }

    /// Selects the word beside the caret, to be deleted. At the edge of a block there is none: the plain
    /// deletion then joins the blocks.
    pub fn select_word(&mut self, page: &dyn PaintedPage, step: rich_selection::CaretStep) {
        let forward = step == rich_selection::CaretStep::WordRight;
        let inside = self.selection.is_collapsed()
            && self
                .with_document(|document| {
                    self.caret_point(document).is_some_and(|point| {
                        let len = rich_selection::text_block(document, &point.block)
                            .map_or(0, rich_selection::block_len);
                        point.offset != if forward { len } else { 0 }
                    })
                })
                .unwrap_or(false);
        if inside {
            self.step_caret(page, step, true);
        }
    }
}
