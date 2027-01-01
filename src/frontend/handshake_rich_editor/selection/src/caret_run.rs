//! Gives a caret without a text run one: an empty paragraph or an empty run.

use handshake_rich_editor_block_identity::finish_block_identity;
use crate::{text_block, TextPoint};
use handshake_rich_document_model::{
    node::{BlockNode, Child, TextLeaf},
    position::DocPosition,
    transform::{
        apply_transaction, apply_transaction_with_trace, ActorKind, Step, Transaction,
        TransactionReceipt, TransformError,
    },
};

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
