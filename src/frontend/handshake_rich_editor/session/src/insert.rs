//! Links, embeds and whole texts put into the open note at the selection.

use handshake_rich_document_model::node::{BlockNode, Child};
use handshake_rich_document_model::selection::Selection;

use crate::EditorSession;

/// Insert one inline child at the live selection/caret. Selection replacement, including a range
/// spanning sibling rich blocks, is represented by exactly one document transaction and therefore
/// produces exactly one model receipt and one shared-undo snapshot pair.
pub fn insert_inline_child_at_selection<V>(
    state: &mut EditorSession<V>,
    inserted_child: handshake_rich_document_model::node::Child,
) -> bool {
    let Ok(expected) = state.document_owner.current_context() else { return false };
    insert_inline_child_at_selection_at(state, inserted_child, expected)
}

pub fn insert_inline_child_at_selection_at<V>(
    state: &mut EditorSession<V>,
    inserted_child: handshake_rich_document_model::node::Child,
    expected: handshake_rich_editor_document_state::EditorSaveContext,
) -> bool {
    let owner = state.document_owner();
    let mut candidate = match owner.prepare_edit() { Ok(candidate) if candidate.context() == expected => candidate, _ => return false };
    let document = candidate.parts_mut().0.clone();
    use handshake_rich_document_model::node::{Child, TextLeaf};
    use handshake_rich_document_model::position::DocPosition;
    use handshake_rich_document_model::transform::{
        apply_transaction, ActorKind, Step, Transaction,
    };

    // A cross-block text selection is supported when both endpoint blocks are siblings under the
    // same container. The replacement block keeps the start block's kind/attrs, the unselected start
    // prefix, and the unselected end suffix; all covered sibling blocks are replaced atomically.
    let selected_cross_block_range = (|| match &state.selection {
        Selection::Text { anchor, head } if anchor != head => {
            let (anchor_leaf_idx, anchor_block_path) = anchor.path.split_last()?;
            let (head_leaf_idx, head_block_path) = head.path.split_last()?;
            let (anchor_block_idx, anchor_container) = anchor_block_path.split_last()?;
            let (head_block_idx, head_container) = head_block_path.split_last()?;
            if anchor_container != head_container || anchor_block_idx == head_block_idx {
                None
            } else {
                let anchor_leaf = block_at_path(&document, anchor_block_path)?
                    .children
                    .get(*anchor_leaf_idx)?
                    .as_text()?;
                let head_leaf = block_at_path(&document, head_block_path)?
                    .children
                    .get(*head_leaf_idx)?
                    .as_text()?;
                let anchor_offset = anchor.char_offset.min(anchor_leaf.text.len_chars());
                let head_offset = head.char_offset.min(head_leaf.text.len_chars());
                if anchor_block_idx < head_block_idx {
                    Some((
                        anchor_container.to_vec(),
                        *anchor_block_idx,
                        *anchor_leaf_idx,
                        anchor_offset,
                        *head_block_idx,
                        *head_leaf_idx,
                        head_offset,
                    ))
                } else {
                    Some((
                        anchor_container.to_vec(),
                        *head_block_idx,
                        *head_leaf_idx,
                        head_offset,
                        *anchor_block_idx,
                        *anchor_leaf_idx,
                        anchor_offset,
                    ))
                }
            }
        }
        Selection::Text { .. } | Selection::Node { .. } => None,
    })();

    // Normalize a live text selection to one inline-content parent. Cross-block ranges are handled
    // separately above; this branch retains the existing exact same-block replacement behavior.
    let selected_text_range = match &state.selection {
        Selection::Text { anchor, head } if anchor != head => {
            let Some((anchor_idx, anchor_parent)) = anchor.path.split_last() else {
                return false;
            };
            let Some((head_idx, head_parent)) = head.path.split_last() else {
                return false;
            };
            if anchor_parent != head_parent {
                None
            } else {
                let Some(parent) = block_at_path(&document, anchor_parent) else {
                    return false;
                };
                let Some(anchor_leaf) =
                    parent.children.get(*anchor_idx).and_then(Child::as_text)
                else {
                    return false;
                };
                let Some(head_leaf) = parent.children.get(*head_idx).and_then(Child::as_text)
                else {
                    return false;
                };
                let anchor_offset = anchor.char_offset.min(anchor_leaf.text.len_chars());
                let head_offset = head.char_offset.min(head_leaf.text.len_chars());
                let (start_idx, start_offset, end_idx, end_offset) =
                    if (*anchor_idx, anchor_offset) <= (*head_idx, head_offset) {
                        (*anchor_idx, anchor_offset, *head_idx, head_offset)
                    } else {
                        (*head_idx, head_offset, *anchor_idx, anchor_offset)
                    };
                Some((
                    anchor_parent.to_vec(),
                    start_idx,
                    start_offset,
                    end_idx,
                    end_offset,
                ))
            }
        }
        Selection::Text { .. } | Selection::Node { .. } => None,
    };

    // Never degrade an unsupported non-collapsed range into a caret insertion. In particular,
    // endpoint blocks in different nested containers need a structural merge policy that this
    // transaction does not provide; inserting at `head` would preserve the selection's old bytes
    // and recreate the exact silent fallback/caret-insertion defect this path is meant to close.
    let has_noncollapsed_text_selection = matches!(
        &state.selection,
        Selection::Text { anchor, head } if anchor != head
    );
    if has_noncollapsed_text_selection
        && selected_text_range.is_none()
        && selected_cross_block_range.is_none()
    {
        return false;
    }

    // A loaded empty paragraph has a synthetic `[block, 0]` caret but no text leaf. Validate a
    // collapsed selected leaf before using it; otherwise fall back to an existing inline leaf, and
    // finally to the empty inline block. This keeps the documented empty-document path real.
    let selected_leaf = match &state.selection {
        Selection::Text { head, .. } => {
            head.path.split_last().and_then(|(leaf_idx, parent)| {
                block_at_path(&document, parent)
                    .and_then(|block| block.children.get(*leaf_idx))
                    .and_then(Child::as_text)
                    .map(|_| (head.path.clone(), head.char_offset))
            })
        }
        Selection::Node { .. } => None,
    };
    let selected_empty_parent = match &state.selection {
        Selection::Text { head, .. } => head.path.split_last().and_then(|(_, parent_path)| {
            block_at_path(&document, parent_path)
                .filter(|block| block.kind.holds_inline_content() && block.children.is_empty())
                .map(|_| parent_path.to_vec())
        }),
        Selection::Node { .. } => None,
    };
    // An empty selected paragraph owns the caret even when a later paragraph contains text. Only
    // use the document-wide leaf fallback when the selection does not identify such an empty block.
    let leaf_target = if selected_text_range.is_none() && selected_cross_block_range.is_none() {
        selected_leaf.or_else(|| {
            selected_empty_parent
                .is_none()
                .then(|| first_inline_leaf_path(&document))
                .flatten()
        })
    } else {
        None
    };

    // Build one transaction. A range in one text leaf removes `[start,end)` and re-hosts its tail;
    // a range spanning formatted inline runs trims both endpoints and deletes the intervening atoms
    // in descending index order. A collapsed target retains the existing split-at-caret behavior.
    // An empty paragraph gets the atom plus an empty text leaf so the resulting caret stays valid.
    let (parent_path, trailing_idx, steps) = if let Some((
        container_path,
        start_block_idx,
        start_leaf_idx,
        start_offset,
        end_block_idx,
        end_leaf_idx,
        end_offset,
    )) = selected_cross_block_range
    {
        let start_block_path = [container_path.as_slice(), &[start_block_idx]].concat();
        let end_block_path = [container_path.as_slice(), &[end_block_idx]].concat();
        let Some(start_block) = block_at_path(&document, &start_block_path) else {
            return false;
        };
        let Some(end_block) = block_at_path(&document, &end_block_path) else {
            return false;
        };
        if !start_block.kind.holds_inline_content() || !end_block.kind.holds_inline_content() {
            return false;
        }
        let Some(start_leaf) = start_block
            .children
            .get(start_leaf_idx)
            .and_then(Child::as_text)
        else {
            return false;
        };
        let Some(end_leaf) = end_block
            .children
            .get(end_leaf_idx)
            .and_then(Child::as_text)
        else {
            return false;
        };

        let mut replacement = start_block.clone();
        let mut children = start_block.children[..start_leaf_idx].to_vec();
        if start_offset > 0 {
            let mut prefix = start_leaf.clone();
            prefix.text.remove(start_offset, prefix.text.len_chars());
            children.push(Child::Text(prefix));
        }
        children.push(inserted_child.clone());
        let inserted_idx = children.len() - 1;

        let mut suffix = Vec::new();
        if end_offset < end_leaf.text.len_chars() {
            let mut tail = end_leaf.clone();
            tail.text.remove(0, end_offset);
            suffix.push(Child::Text(tail));
        }
        suffix.extend_from_slice(&end_block.children[end_leaf_idx + 1..]);
        let trailing_idx = inserted_idx + 1;
        if suffix.first().and_then(Child::as_text).is_none() {
            children.push(Child::Text(TextLeaf::new("")));
        }
        children.extend(suffix);
        replacement.children = children;

        let mut steps = Vec::with_capacity(end_block_idx - start_block_idx + 2);
        for _ in start_block_idx..=end_block_idx {
            steps.push(Step::DeleteNode {
                parent_path: container_path.clone(),
                index: start_block_idx,
            });
        }
        steps.push(Step::InsertNode {
            parent_path: container_path.clone(),
            index: start_block_idx,
            node: replacement,
        });
        (start_block_path, trailing_idx, steps)
    } else if let Some((parent_path, start_idx, start_offset, end_idx, end_offset)) =
        selected_text_range
    {
        let Some(parent) = block_at_path(&document, &parent_path) else {
            return false;
        };
        let Some(start_leaf) = parent.children.get(start_idx).and_then(Child::as_text) else {
            return false;
        };
        let start_len = start_leaf.text.len_chars();
        if start_idx == end_idx {
            let tail_text = start_leaf
                .text
                .to_string()
                .chars()
                .skip(end_offset)
                .collect::<String>();
            let needs_new_trailing = parent
                .children
                .get(start_idx + 1)
                .map(|child| child.as_text().is_none())
                .unwrap_or(true);
            let insert_at = start_idx + 1;
            let trailing_idx = insert_at + 1;
            let mut steps = Vec::with_capacity(3);
            steps.push(Step::DeleteText {
                path: [parent_path.as_slice(), &[start_idx]].concat(),
                start: start_offset,
                end: start_len,
            });
            steps.push(Step::InsertInlineChild {
                parent_path: parent_path.clone(),
                index: insert_at,
                child: inserted_child.clone(),
            });
            if needs_new_trailing {
                steps.push(Step::InsertInlineChild {
                    parent_path: parent_path.clone(),
                    index: trailing_idx,
                    child: Child::Text(TextLeaf::new(&tail_text)),
                });
            } else if !tail_text.is_empty() {
                steps.push(Step::InsertText {
                    path: [parent_path.as_slice(), &[trailing_idx]].concat(),
                    char_offset: 0,
                    text: tail_text,
                });
            }
            (parent_path, trailing_idx, steps)
        } else {
            let Some(end_leaf) = parent.children.get(end_idx).and_then(Child::as_text) else {
                return false;
            };
            let end_len = end_leaf.text.len_chars();
            let mut steps = Vec::with_capacity(end_idx - start_idx + 3);
            if start_offset < start_len {
                steps.push(Step::DeleteText {
                    path: [parent_path.as_slice(), &[start_idx]].concat(),
                    start: start_offset,
                    end: start_len,
                });
            }
            if end_offset > 0 {
                steps.push(Step::DeleteText {
                    path: [parent_path.as_slice(), &[end_idx]].concat(),
                    start: 0,
                    end: end_offset.min(end_len),
                });
            }
            for index in ((start_idx + 1)..end_idx).rev() {
                steps.push(Step::DeleteInlineChild {
                    parent_path: parent_path.clone(),
                    index,
                });
            }
            let insert_at = start_idx + 1;
            steps.push(Step::InsertInlineChild {
                parent_path: parent_path.clone(),
                index: insert_at,
                child: inserted_child.clone(),
            });
            (parent_path, insert_at + 1, steps)
        }
    } else if let Some((leaf_path, caret_char)) = leaf_target {
        let Some((leaf_idx, parent_path)) = leaf_path.split_last() else {
            return false;
        };
        let Some(parent) = block_at_path(&document, parent_path) else {
            return false;
        };
        let Some(leaf) = parent.children.get(*leaf_idx).and_then(Child::as_text) else {
            return false;
        };
        let len = leaf.text.len_chars();
        let split = caret_char.min(len);
        let tail_text = if split < len {
            Some(
                leaf.text
                    .to_string()
                    .chars()
                    .skip(split)
                    .collect::<String>(),
            )
        } else {
            None
        };
        let needs_new_trailing = parent
            .children
            .get(*leaf_idx + 1)
            .map(|child| child.as_text().is_none())
            .unwrap_or(true);
        let insert_at = *leaf_idx + 1;
        let trailing_idx = insert_at + 1;
        let trailing_text = tail_text.clone().unwrap_or_default();
        let mut steps = Vec::with_capacity(3);
        if tail_text.is_some() {
            steps.push(Step::DeleteText {
                path: leaf_path.clone(),
                start: split,
                end: len,
            });
        }
        steps.push(Step::InsertInlineChild {
            parent_path: parent_path.to_vec(),
            index: insert_at,
            child: inserted_child.clone(),
        });
        if needs_new_trailing {
            steps.push(Step::InsertInlineChild {
                parent_path: parent_path.to_vec(),
                index: trailing_idx,
                child: Child::Text(TextLeaf::new(&trailing_text)),
            });
        } else if !trailing_text.is_empty() {
            let mut tail_leaf_path = parent_path.to_vec();
            tail_leaf_path.push(trailing_idx);
            steps.push(Step::InsertText {
                path: tail_leaf_path,
                char_offset: 0,
                text: trailing_text,
            });
        }
        (parent_path.to_vec(), trailing_idx, steps)
    } else {
        let Some(parent_path) =
            selected_empty_parent.or_else(|| first_inline_block_path(&document))
        else {
            return false;
        };
        let steps = vec![
            Step::InsertInlineChild {
                parent_path: parent_path.clone(),
                index: 0,
                child: inserted_child.clone(),
            },
            Step::InsertInlineChild {
                parent_path: parent_path.clone(),
                index: 1,
                child: Child::Text(TextLeaf::new("")),
            },
        ];
        (parent_path, 1, steps)
    };

    // Apply atomically + record on BOTH undo authorities: the model-level UndoManager receipt and the
    // MT-035 unified bus snapshot pair (drained at frame end through `record_rich_edit_undo`).
    let before = handshake_rich_document_model::doc_json::to_content_json_value(&document);
    let tx = Transaction::new(steps, ActorKind::Operator, state.actor_id.as_str());
    let (doc, history) = candidate.parts_mut();
    let Ok(receipt) = apply_transaction(doc, tx) else { return false };
    history.push(receipt);
    let after = handshake_rich_document_model::doc_json::to_content_json_value(doc);
    match owner.commit_edit(candidate) {
        Ok(_) => {
            state.pending_bus_undo.push((before, after));
            // Mark the document dirty so the embed is persisted on the next save (AC-2 round-trip).
            state.mark_document_dirty();
            let mut caret_path = parent_path;
            caret_path.push(trailing_idx);
            state.selection = Selection::caret(DocPosition::new(caret_path, 0));
            true
        }
        Err(_) => false, // rolled back — the doc is untouched, nothing is on either undo surface.
    }
}

/// Resolve a block `path` (child indices from the doc root) to a block node (read-only; used by the
/// transactional insert paths to gather pre-state facts before building steps).
pub fn block_at_path<'a>(doc: &'a BlockNode, path: &[usize]) -> Option<&'a BlockNode> {
    let mut node = doc;
    for &idx in path {
        node = node.children.get(idx)?.as_block()?;
    }
    Some(node)
}

/// The path + end-offset of the first inline-content block's last text leaf, for an embed dropped when
/// no text caret is active. `None` when the doc has no inline-content block with a text leaf.
fn first_inline_leaf_path(doc: &BlockNode) -> Option<(Vec<usize>, usize)> {
    for (bi, child) in doc.children.iter().enumerate() {
        let Some(block) = child.as_block() else {
            continue;
        };
        if !block.kind.holds_inline_content() {
            continue;
        }
        // Find the last text leaf in this block.
        for (li, c) in block.children.iter().enumerate().rev() {
            if let Some(t) = c.as_text() {
                return Some((vec![bi, li], t.text.len_chars()));
            }
        }
    }
    None
}

fn first_inline_block_path(doc: &BlockNode) -> Option<Vec<usize>> {
    doc.children.iter().enumerate().find_map(|(index, child)| {
        child
            .as_block()
            .filter(|block| block.kind.holds_inline_content())
            .map(|_| vec![index])
    })
}

/// WP-KERNEL-012 MT-110: build a `doc` block tree from the swarm agent's `SetValue` text, one
/// paragraph per line (lossless — a trailing newline yields a trailing empty paragraph). An empty
/// value yields a single empty paragraph so the doc is never child-less (the schema always expects at
/// least one block).
pub fn build_doc_from_swarm_text(text: &str) -> BlockNode {
    let paragraphs: Vec<BlockNode> = if text.is_empty() {
        vec![BlockNode::paragraph("")]
    } else {
        text.split('\n').map(BlockNode::paragraph).collect()
    };
    BlockNode::doc(paragraphs)
}

/// WP-KERNEL-012 MT-110: set the target `ref_value` of the hsLink atom at `path = [block_idx,
/// leaf_idx]` (a headless wikilink-target pick — no backend search). Marks it `resolved` so the chip
/// renders as a real link. Returns `false` (no-op) when the path does not resolve to an hsLink atom or
/// the value is unchanged, so the caller never records a phantom undo entry.
pub fn set_hs_link_ref_value(doc: &mut BlockNode, path: &[usize], value: &str) -> bool {
    if path.len() != 2 {
        return false;
    }
    let (block_idx, leaf_idx) = (path[0], path[1]);
    let Some(Child::Block(block)) = doc.children.get_mut(block_idx) else {
        return false;
    };
    let Some(Child::HsLink(link)) = block.children.get_mut(leaf_idx) else {
        return false;
    };
    if link.ref_value == value {
        return false;
    }
    link.ref_value = value.to_owned();
    link.resolved = true;
    true
}
