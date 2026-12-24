//! Caret and selection of the note editor as plain functions over the document model.
//!
//! Nothing here knows a GUI toolkit: a shell reads its own input events, calls these functions and
//! draws the result. The document is addressed by [`TextPoint`]: the path of one block that holds
//! inline content (paragraph, heading, code block) and a flat offset inside it, where every
//! character and every inline atom (link, tag, transclusion) counts one. That is the same unit the
//! document model uses for `SplitNode`, and it has one value per caret place, while a
//! [`DocPosition`] has two at every border between two text runs.

use crate::rich_editor::block_identity::finish_block_identity;
use crate::rich_editor::document_model::{
    node::{BlockNode, Child, NodeKind, TextLeaf},
    position::DocPosition,
    selection::Selection,
    transform::{
        apply_transaction, apply_transaction_with_trace, ActorKind, Step, Transaction,
        TransactionReceipt, TransformError,
    },
};

/// One caret place. The derived order is document order, because text blocks never nest.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct TextPoint {
    pub block: Vec<usize>,
    pub offset: usize,
}

impl TextPoint {
    pub fn new(block: Vec<usize>, offset: usize) -> Self {
        Self { block, offset }
    }
}

/// The block at `path`, or `None` when the path does not lead to a block.
pub fn block_at<'a>(document: &'a BlockNode, path: &[usize]) -> Option<&'a BlockNode> {
    path.iter().try_fold(document, |node, &index| {
        node.children.get(index).and_then(Child::as_block)
    })
}

/// The block at `path` when it holds inline content, so a caret can stand in it.
pub fn text_block<'a>(document: &'a BlockNode, path: &[usize]) -> Option<&'a BlockNode> {
    block_at(document, path).filter(|block| block.kind.holds_inline_content())
}

/// The paths of all text blocks in document order.
pub fn text_blocks(document: &BlockNode) -> Vec<Vec<usize>> {
    fn visit(node: &BlockNode, path: &mut Vec<usize>, out: &mut Vec<Vec<usize>>) {
        if node.kind.holds_inline_content() {
            out.push(path.clone());
            return;
        }
        for (index, child) in node.children.iter().enumerate() {
            if let Some(block) = child.as_block() {
                path.push(index);
                visit(block, path, out);
                path.pop();
            }
        }
    }
    let mut out = Vec::new();
    visit(document, &mut Vec::new(), &mut out);
    out
}

/// The caret place a document position means, with its offset clamped to the text that exists.
/// `None` when the position does not point into a text block.
pub fn point_at(document: &BlockNode, position: &DocPosition) -> Option<TextPoint> {
    let (&child, block_path) = position.path.split_last()?;
    let block = text_block(document, block_path)?;
    let before: usize = block.children.iter().take(child).map(Child::char_len).sum();
    let within = block
        .children
        .get(child)
        .and_then(Child::as_text)
        .map_or(0, |leaf| position.char_offset.min(leaf.text.len_chars()));
    Some(TextPoint::new(block_path.to_vec(), before + within))
}

/// The document position of a caret place. At a border between two runs this is the END of the left
/// run, so typing continues the style before the caret. Next to an atom without neighbouring text no
/// run exists; the position then names the child index at which a run would have to be inserted.
pub fn position_at(document: &BlockNode, point: &TextPoint) -> DocPosition {
    let mut path = point.block.clone();
    let children = text_block(document, &point.block).map_or(&[][..], |block| &block.children[..]);
    let (child, offset) = child_at(children, point.offset);
    path.push(child);
    DocPosition::new(path, offset)
}

/// `(child index, offset in that child)` of a flat offset; see [`position_at`] for the borders.
fn child_at(children: &[Child], offset: usize) -> (usize, usize) {
    let mut before = 0;
    for (index, child) in children.iter().enumerate() {
        let len = child.char_len();
        if child.as_text().is_some() {
            if offset <= before + len {
                return (index, offset - before);
            }
        } else if offset <= before {
            return (index, 0);
        }
        before += len;
    }
    match children.last().and_then(Child::as_text) {
        Some(leaf) => (children.len() - 1, leaf.text.len_chars()),
        None => (children.len(), 0),
    }
}

/// Both ends of a text selection in document order (equal for a caret). `None` for a node selection
/// or when an end no longer points into the document.
pub fn selection_range(
    document: &BlockNode,
    selection: &Selection,
) -> Option<(TextPoint, TextPoint)> {
    let Selection::Text { anchor, head } = selection else {
        return None;
    };
    let (anchor, head) = (point_at(document, anchor)?, point_at(document, head)?);
    Some(if anchor <= head {
        (anchor, head)
    } else {
        (head, anchor)
    })
}

/// The text between two caret places. Blocks are separated by a line break and the cells of one
/// table row by a tab, which is what spreadsheets and other editors expect on the clipboard.
pub fn text_between(document: &BlockNode, start: &TextPoint, end: &TextPoint) -> String {
    let mut out = String::new();
    let mut previous: Option<Vec<usize>> = None;
    for path in text_blocks(document) {
        if path < start.block || path > end.block {
            continue;
        }
        if let Some(previous) = previous.as_deref() {
            out.push(if in_neighbour_cells(document, previous, &path) {
                '\t'
            } else {
                '\n'
            });
        }
        let from = if path == start.block { start.offset } else { 0 };
        let to = if path == end.block {
            end.offset
        } else {
            usize::MAX
        };
        if let Some(block) = text_block(document, &path) {
            push_block_text(block, from, to, &mut out);
        }
        previous = Some(path);
    }
    out
}

fn push_block_text(block: &BlockNode, from: usize, to: usize, out: &mut String) {
    let mut before = 0;
    for child in &block.children {
        let len = child.char_len();
        let (lo, hi) = (from.max(before), to.min(before + len));
        if lo < hi {
            match child {
                Child::Text(leaf) => out.push_str(&leaf.text.slice_chars(lo - before, hi - before)),
                Child::HsLink(link) if link.label.is_empty() => {
                    out.push_str(&format!("{}:{}", link.ref_kind, link.ref_value));
                }
                Child::HsLink(link) => out.push_str(&link.label),
                Child::Transclusion(node) => {
                    out.push_str(&format!("[transclusion:{}]", node.ref_value));
                }
                Child::Block(_) => {}
            }
        }
        before += len;
    }
}

/// The path of the innermost table cell around `path`, or `None` outside tables.
fn cell_of(document: &BlockNode, path: &[usize]) -> Option<Vec<usize>> {
    (1..=path.len())
        .rev()
        .map(|end| &path[..end])
        .find_map(|prefix| {
            block_at(document, prefix)
                .filter(|block| is_cell(block.kind))
                .map(|_| prefix.to_vec())
        })
}

fn is_cell(kind: NodeKind) -> bool {
    matches!(kind, NodeKind::TableCell | NodeKind::TableHeader)
}

fn in_neighbour_cells(document: &BlockNode, left: &[usize], right: &[usize]) -> bool {
    match (cell_of(document, left), cell_of(document, right)) {
        (Some(left), Some(right)) => {
            left != right
                && left.split_last().map(|cell| cell.1) == right.split_last().map(|cell| cell.1)
        }
        _ => false,
    }
}

/// A caret movement that can leave its text run and its block.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CaretStep {
    Left,
    Right,
    Up,
    Down,
    WordLeft,
    WordRight,
    LineStart,
    LineEnd,
    NoteStart,
    NoteEnd,
}

/// The keys a focused note editor keeps for itself, because the shell would otherwise use them to move
/// the keyboard focus to another control. Tab stays free outside lists and menus, so the keyboard can
/// always leave the editor.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ClaimedKeys {
    pub arrows: bool,
    pub tab: bool,
    pub escape: bool,
}

/// See [`ClaimedKeys`]. `menu_open`: a menu that belongs to the caret (links, tags, commands) is open.
pub fn claimed_keys(caret_in_list: bool, menu_open: bool) -> ClaimedKeys {
    ClaimedKeys {
        arrows: true,
        tab: caret_in_list || menu_open,
        escape: menu_open,
    }
}

/// The nearest text block before or after `block` in which `takes_caret` lets the caret stand.
pub fn neighbour_block(
    document: &BlockNode,
    block: &[usize],
    forward: bool,
    takes_caret: &dyn Fn(&BlockNode) -> bool,
) -> Option<Vec<usize>> {
    let takes = |path: &Vec<usize>| text_block(document, path).is_some_and(takes_caret);
    let mut paths = text_blocks(document).into_iter();
    if forward {
        paths.find(|path| path.as_slice() > block && takes(path))
    } else {
        paths.rfind(|path| path.as_slice() < block && takes(path))
    }
}

/// The caret place one character to the left or right. An inline atom is one step, and from the edge of
/// a block the caret goes on into the neighbouring block, list item or table cell.
pub fn step_beside(
    document: &BlockNode,
    from: &TextPoint,
    forward: bool,
    takes_caret: &dyn Fn(&BlockNode) -> bool,
) -> TextPoint {
    use crate::text_intl::grapheme::{next_grapheme_boundary_chars, prev_grapheme_boundary_chars};
    let text = text_block(document, &from.block).map_or_else(String::new, flat_text);
    let len = text.chars().count();
    if forward && from.offset < len {
        let offset = next_grapheme_boundary_chars(&text, from.offset);
        return TextPoint::new(from.block.clone(), offset);
    }
    if !forward && from.offset > 0 {
        let offset = prev_grapheme_boundary_chars(&text, from.offset);
        return TextPoint::new(from.block.clone(), offset);
    }
    match neighbour_block(document, &from.block, forward, takes_caret) {
        Some(block) if forward => TextPoint::new(block, 0),
        Some(block) => {
            let end = text_block(document, &block).map_or(0, block_len);
            TextPoint::new(block, end)
        }
        None => from.clone(),
    }
}

/// The word at `offset` in a text block, as `(start, end)`. Between a word and something else the word
/// wins; elsewhere it is the run of blanks or the punctuation mark at `offset`.
pub fn word_at(block: &BlockNode, offset: usize) -> (usize, usize) {
    use unicode_segmentation::UnicodeSegmentation;
    let text = flat_text(block);
    let mut start = 0;
    text.split_word_bounds()
        .map(|piece| {
            let from = start;
            start += piece.chars().count();
            (piece.chars().any(char::is_alphanumeric), from, start)
        })
        .filter(|(_, from, to)| (*from..=*to).contains(&offset))
        .max_by_key(|(is_word, from, _)| (*is_word, *from))
        .map_or((offset, offset), |(_, from, to)| (from, to))
}

/// The caret place one word to the left or right: the next start of a word or punctuation mark, else the
/// edge of the block, and from that edge the neighbouring block.
pub fn step_word(
    document: &BlockNode,
    from: &TextPoint,
    forward: bool,
    takes_caret: &dyn Fn(&BlockNode) -> bool,
) -> TextPoint {
    use unicode_segmentation::UnicodeSegmentation;
    let text = text_block(document, &from.block).map_or_else(String::new, flat_text);
    let len = text.chars().count();
    if from.offset == if forward { len } else { 0 } {
        return step_beside(document, from, forward, takes_caret);
    }
    let mut start = 0;
    let mut starts = Vec::new();
    for piece in text.split_word_bounds() {
        if !piece.trim().is_empty() {
            starts.push(start);
        }
        start += piece.chars().count();
    }
    let offset = if forward {
        starts.into_iter().find(|start| *start > from.offset)
    } else {
        starts.into_iter().rfind(|start| *start < from.offset)
    };
    let edge = if forward { len } else { 0 };
    TextPoint::new(from.block.clone(), offset.unwrap_or(edge))
}

/// What "select all" selects: inside a table cell first the cell, and the whole note after that.
pub fn select_all(document: &BlockNode, selection: &Selection) -> Option<Selection> {
    let whole = |paths: &[Vec<usize>]| {
        let last = paths.last()?;
        let end = text_block(document, last).map_or(0, block_len);
        Some((
            TextPoint::new(paths.first()?.clone(), 0),
            TextPoint::new(last.clone(), end),
        ))
    };
    let paths = text_blocks(document);
    let current = selection_range(document, selection);
    let cell = current
        .as_ref()
        .filter(|(start, end)| cell_of(document, &start.block) == cell_of(document, &end.block))
        .and_then(|(start, _)| cell_of(document, &start.block));
    let in_cell = cell.and_then(|cell| {
        let inside: Vec<_> = paths
            .iter()
            .filter(|path| path.starts_with(&cell))
            .cloned()
            .collect();
        whole(&inside).filter(|range| range.0 != range.1 && Some(range) != current.as_ref())
    });
    let (start, end) = match in_cell {
        Some(range) => range,
        None => whole(&paths)?,
    };
    Some(Selection::text(
        position_at(document, &start),
        position_at(document, &end),
    ))
}

/// The number of caret offsets in a text block.
pub fn block_len(block: &BlockNode) -> usize {
    block.children.iter().map(Child::char_len).sum()
}

/// The text of a block with one placeholder character per inline atom, so its character positions are
/// caret offsets.
fn flat_text(block: &BlockNode) -> String {
    let mut out = String::new();
    for child in &block.children {
        match child.as_text() {
            Some(leaf) => out.push_str(&leaf.text.to_string()),
            None => out.push('\u{FFFC}'),
        }
    }
    out
}

/// The document position from which the character AFTER `point` can be deleted. At a border between two
/// runs that is the start of the right run, while [`position_at`] names the end of the left one.
pub fn position_before_next(document: &BlockNode, point: &TextPoint) -> DocPosition {
    let children = text_block(document, &point.block).map_or(&[][..], |block| &block.children[..]);
    let mut before = 0;
    for (index, child) in children.iter().enumerate() {
        if child.as_text().is_some() && (before..before + child.char_len()).contains(&point.offset)
        {
            let mut path = point.block.clone();
            path.push(index);
            return DocPosition::new(path, point.offset - before);
        }
        before += child.char_len();
    }
    position_at(document, point)
}

/// Add an empty paragraph to type in, after the block at `after`, or at the end of the note. Returns the
/// receipt and the caret place in it.
pub fn add_paragraph(
    document: &mut BlockNode,
    after: Option<&[usize]>,
    actor_id: &str,
) -> Result<(TransactionReceipt, TextPoint), TransformError> {
    let (parent_path, index) = match after.and_then(<[usize]>::split_last) {
        Some((&index, parent)) => (parent.to_vec(), index + 1),
        None => (Vec::new(), document.children.len()),
    };
    let mut block = parent_path.clone();
    block.push(index);
    let step = Step::InsertNode {
        parent_path,
        index,
        node: BlockNode::paragraph(""),
    };
    let before = document.clone();
    let traced = apply_transaction_with_trace(
        document,
        Transaction::new(vec![step], ActorKind::Operator, actor_id),
    )?;
    let receipt = finish_block_identity(&before, document, traced)
        .inspect_err(|_| *document = before.clone())?;
    Ok((receipt, TextPoint::new(block, 0)))
}

/// Whether `position` names a text run that exists; see [`position_at`] for when it does not.
pub fn leaf_exists(document: &BlockNode, position: &DocPosition) -> bool {
    position
        .path
        .split_last()
        .and_then(|(&index, block)| text_block(document, block)?.children.get(index)?.as_text())
        .is_some()
}

/// Give a caret that stands next to an inline atom, with no text run beside it, an empty run: every
/// edit of the document model needs one. Returns `None` when `position` already is in a run.
pub fn add_caret_run(
    document: &mut BlockNode,
    position: &DocPosition,
    actor_id: &str,
) -> Option<Result<TransactionReceipt, TransformError>> {
    let (&index, block_path) = position.path.split_last()?;
    let block = text_block(document, block_path)?;
    if index > block.children.len()
        || block
            .children
            .get(index)
            .is_some_and(|child| child.as_text().is_some())
    {
        return None;
    }
    let step = Step::InsertInlineChild {
        parent_path: block_path.to_vec(),
        index,
        child: Child::Text(TextLeaf::new("")),
    };
    Some(apply_transaction(
        document,
        Transaction::new(vec![step], ActorKind::Operator, actor_id),
    ))
}
