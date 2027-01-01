//! The egui side of [`handshake_rich_editor_layout_requests`]: what the block painter laid out for each text
//! block in the last frame, and its translation into the plain boxes that module works with.

use std::sync::Arc;

use super::line_layout;
use crate::rich_editor::document_model::node::BlockNode;
use handshake_rich_editor_layout_requests::{Area, LineBox, TextBox};
use handshake_rich_editor_session::PaintedPage;

/// One text block as painted.
pub(super) struct PaintedText {
    /// The block's path, relative to the painter that returns it.
    pub block: Vec<usize>,
    pub galley: Arc<egui::Galley>,
    pub origin: egui::Pos2,
    /// The part of the page that belongs to this text. It spans the whole column, so text inside a list
    /// or a quote is found below a caret that stands left of its indent.
    pub area: egui::Rect,
    /// The column is a table cell and does not widen any further.
    in_cell: bool,
}

impl PaintedText {
    pub(super) fn new(
        galley: Arc<egui::Galley>,
        origin: egui::Pos2,
        area: egui::Rect,
    ) -> Self {
        Self {
            block: Vec::new(),
            galley,
            origin,
            area,
            in_cell: false,
        }
    }

    pub(super) fn plain_area(&self) -> Area {
        Area {
            left: self.area.min.x,
            top: self.area.min.y,
            right: self.area.max.x,
            bottom: self.area.max.y,
        }
    }

    /// The lines of this text. `block` is the block it was painted from.
    pub(super) fn text_box(&self, block: &BlockNode) -> TextBox {
        let mut first = 0;
        let lines = self
            .galley
            .rows
            .iter()
            .map(|row| {
                let left = self.origin.x + row.pos.x;
                let line = LineBox {
                    first,
                    top: self.origin.y + row.min_y(),
                    bottom: self.origin.y + row.max_y(),
                    edges: (0..=row.char_count_excluding_newline())
                        .map(|column| left + row.x_offset(column))
                        .collect(),
                };
                first += row.char_count_including_newline();
                line
            })
            .collect();
        TextBox {
            lines,
            spans: line_layout::inline_spans(block),
        }
    }
}

/// The text blocks painted in one frame, in document order.
#[derive(Default)]
pub(super) struct PaintedTexts(pub(super) Vec<PaintedText>);

impl PaintedPage for PaintedTexts {
    fn len(&self) -> usize {
        self.0.len()
    }

    fn block(&self, index: usize) -> &[usize] {
        &self.0[index].block
    }

    fn area(&self, index: usize) -> Area {
        self.0[index].plain_area()
    }

    fn text_box(&self, index: usize, block: &BlockNode) -> TextBox {
        self.0[index].text_box(block)
    }
}

/// Take over the texts of the child at `index` into a container that is `column` wide. `None` stands for
/// a container that was painted without its parent, so there is no child index to add.
pub(super) fn nest(
    into: &mut Vec<PaintedText>,
    texts: Vec<PaintedText>,
    index: Option<usize>,
    column: egui::Rangef,
) {
    into.extend(texts.into_iter().map(|mut text| {
        if let Some(index) = index {
            text.block.insert(0, index);
        }
        if !text.in_cell {
            text.area.min.x = column.min;
            text.area.max.x = column.max;
        }
        text
    }));
}

/// Give the texts of one table cell the whole cell, so a click anywhere in it reaches them.
pub(super) fn fill_cell(texts: &mut [PaintedText], cell: egui::Rect) {
    if let Some(first) = texts.first_mut() {
        first.area.min.y = cell.min.y;
    }
    if let Some(last) = texts.last_mut() {
        last.area.max.y = cell.max.y;
    }
    for text in texts {
        if !text.in_cell {
            text.area.min.x = cell.min.x;
            text.area.max.x = cell.max.x;
            text.in_cell = true;
        }
    }
}
