//! Notes coordinates and transactions for the published Handpick completion adapter.
use super::*;
use crate::rich_editor::document_owner::{DocumentEditOwner, EditorSaveContext};
use handpick::{CompletionSnapshotId, NativeCompletionPlan, NativeCompletionRange,
    NativeCompletionSelection, NativeCompletionSnapshot, WritingFence, WritingSession};

#[derive(Clone)]
pub(crate) struct NotesCompletionSnapshot {
    owner: DocumentEditOwner,
    context: EditorSaveContext,
    selection: Selection,
    native: NativeCompletionSnapshot,
    boundaries: Vec<(usize, DocPosition)>,
}

impl NotesCompletionSnapshot {
    pub(crate) fn native(&self) -> &NativeCompletionSnapshot { &self.native }

    pub(crate) fn current(&self, state: &RichEditorState, fence: WritingFence)
        -> Result<NativeCompletionSnapshot, String> {
        if !state.document_owner.same_owner(&self.owner)
            || state.document_owner.current_context().ok() != Some(self.context)
            || state.selection != self.selection || state.preedit.anchor.is_some() {
            return Err("Notes selection or authority changed; invoke completion again".into());
        }
        state.capture_handpick_completion(fence, self.native.id().clone()).map(|snapshot| snapshot.native)
    }

    fn replacement(&self, range: &NativeCompletionRange) -> Result<Selection, String> {
        match range {
            NativeCompletionRange::Selection => Ok(self.selection.clone()),
            NativeCompletionRange::BeforeCaret(span) => {
                let at = |offset| self.boundaries.iter().find(|(byte, _)| *byte == offset)
                    .map(|(_, position)| position.clone());
                if span.start > span.end { return Err("Completion range is invalid".into()); }
                let start = at(span.start).ok_or("Completion start is not a native text boundary")?;
                let end = at(span.end).ok_or("Completion end is not a native text boundary")?;
                Ok(Selection::text(start, end))
            }
        }
    }
}

impl RichEditorState {
    pub(crate) fn begin_handpick_template(&mut self) -> Result<(), String> {
        if self.handpick_template_open || self.handpick_inline_open || self.preedit.anchor.is_some()
            || self.slash_menu_opened_explicitly
            || self.slash_menu.as_ref().is_some_and(|menu| menu.prompt_active()) {
            return Err("Finish the current editor interaction first".into());
        }
        self.handpick_template_open = true;
        self.slash_menu = None;
        Ok(())
    }

    pub(crate) fn end_handpick_template(&mut self) {
        self.handpick_template_open = false;
        if self.preedit.anchor.is_none()
            && self.wikilink_autocomplete.is_none() && self.tag_autocomplete.is_none() {
            RichEditorWidget::refresh_slash_trigger(self);
        }
    }
    pub(crate) fn begin_handpick_inline(&mut self) -> Result<(), String> {
        if self.handpick_inline_open || self.handpick_template_open || self.preedit.anchor.is_some()
            || self.slash_menu_opened_explicitly
            || self.slash_menu.as_ref().is_some_and(|menu| menu.prompt_active()) {
            return Err("Finish the current editor interaction first".into());
        }
        self.handpick_inline_open = true;
        Ok(())
    }

    pub(crate) fn end_handpick_inline(&mut self) {
        self.handpick_inline_open = false;
        if self.document_snapshot().is_err() {
            self.wikilink_autocomplete = None;
            self.tag_autocomplete = None;
            self.slash_menu = None;
            return;
        }
        if self.preedit.anchor.is_some() || self.slash_menu_opened_explicitly
            || self.slash_menu.as_ref().is_some_and(|menu| menu.prompt_active()) { return; }
        RichEditorWidget::refresh_autocomplete_trigger(self);
        if self.wikilink_autocomplete.is_none() { RichEditorWidget::refresh_slash_trigger(self); }
        if self.wikilink_autocomplete.is_none() && self.slash_menu.is_none() {
            RichEditorWidget::refresh_tag_trigger(self);
        } else { self.tag_autocomplete = None; }
    }

    pub(crate) fn capture_handpick_completion(&self, fence: WritingFence, id: CompletionSnapshotId)
        -> Result<NotesCompletionSnapshot, String> {
        if self.preedit.anchor.is_some() { return Err("Finish text composition first".into()); }
        let context = self.document_owner.current_context().map_err(|error| error.to_string())?;
        if fence.revision != context.edit_revision { return Err("Notes revision changed".into()); }
        let selection = self.selection.clone();
        let (before, boundaries, selected) = self.with_document(|document| {
            let Selection::Text { anchor, head } = &selection else {
                return Err("Select editable text for completion".to_owned());
            };
            if anchor != head {
                let selected = selected_text(document, anchor, head)?;
                return Ok((String::new(), Vec::new(), NativeCompletionSelection::Text(selected)));
            }
            let (before, boundaries) = prefix(document, head)?;
            Ok((before, boundaries, NativeCompletionSelection::Caret))
        }).map_err(|error| error.to_string())??;
        if self.document_owner.current_context().ok() != Some(context) {
            return Err("Notes changed during completion capture".into());
        }
        let native = NativeCompletionSnapshot::new(fence, id, before, selected)
            .map_err(|error| error.to_string())?;
        Ok(NotesCompletionSnapshot { owner: self.document_owner.clone(), context, selection, native, boundaries })
    }

    pub(crate) fn apply_handpick_template(&mut self, snapshot: &NotesCompletionSnapshot,
        session: &WritingSession, plan: &NativeCompletionPlan, template: BlockNode) -> Result<(), String> {
        let current = snapshot.current(self, session.fence().map_err(|error| error.to_string())?)?;
        plan.validate(session, &current).map_err(|error| error.to_string())?;
        if plan.choice().key.provider.as_str() != "native.notes"
            || !matches!(&plan.choice().value, handpick::NativeCompletionValue::Template) {
            return Err("Resolved template no longer matches the completion action".into());
        }
        self.replace_handpick_blocks(snapshot, plan, template)
    }

    pub(crate) fn apply_handpick_block_embed(&mut self, snapshot: &NotesCompletionSnapshot,
        session: &WritingSession, plan: &NativeCompletionPlan, note_id: &str,
        target: &crate::rich_editor::block_identity::references::Target, label: &str) -> Result<(), String> {
        let current = snapshot.current(self, session.fence().map_err(|error| error.to_string())?)?;
        plan.validate(session, &current).map_err(|error| error.to_string())?;
        let matches = match &plan.choice().value {
            handpick::NativeCompletionValue::Reference { target: address, label: selected, embed: true }
                if selected == label && plan.choice().key.provider.as_str() == "native.notes" => {
                match address {
                    handpick::NoteAddress::Heading { note, block } => note.as_str() == note_id
                        && block.as_str() == target.block_id
                        && target.kind == crate::rich_editor::document_model::ReferenceTargetKind::Heading,
                    handpick::NoteAddress::Block { note, block } => note.as_str() == note_id
                        && block.as_str() == target.block_id
                        && target.kind == crate::rich_editor::document_model::ReferenceTargetKind::Block,
                    _ => false,
                }
            }
            _ => false,
        };
        if !matches { return Err("Resolved block embed no longer matches the completion action".into()); }
        let embed = crate::rich_editor::hs_embeds::new_block(note_id, target, label)?;
        self.replace_handpick_blocks(snapshot, plan, BlockNode::doc(vec![embed]))
    }

    fn replace_handpick_blocks(&mut self, snapshot: &NotesCompletionSnapshot,
        plan: &NativeCompletionPlan, template: BlockNode) -> Result<(), String> {
        let replacement = snapshot.replacement(plan.replacement_range())?;
        let owner = self.document_owner();
        let mut candidate = owner.prepare_edit().map_err(|error| error.to_string())?;
        if candidate.context() != snapshot.context {
            return Err("Notes changed before template insertion; writing retained".into());
        }
        let (document, history) = candidate.parts_mut();
        let before = crate::rich_editor::document_model::to_content_json_value(document);
        let applied = crate::rich_editor::block_identity::fragment::replace_template(
            document, &replacement, &template,
            crate::rich_editor::document_model::ActorKind::Operator, self.actor_id.as_str().to_owned(),
        ).map_err(|error| error.to_string())?;
        let selection = applied.selection;
        if !applied.receipt.forward.is_empty() { history.push(applied.receipt); }
        let after = crate::rich_editor::document_model::to_content_json_value(document);
        let commit = owner.commit_edit(candidate).map_err(|error| error.to_string())?;
        if commit.content_changed {
            self.pending_bus_undo.push((before, after));
            self.mark_document_dirty();
        }
        self.selection = selection;
        self.wikilink_autocomplete = None;
        self.tag_autocomplete = None;
        self.slash_menu = None;
        self.request_editor_focus();
        Ok(())
    }

    pub(crate) fn apply_handpick_inline(&mut self, snapshot: &NotesCompletionSnapshot,
        session: &WritingSession, plan: &NativeCompletionPlan, child: Child) -> Result<(), String> {
        let current = snapshot.current(self, session.fence().map_err(|error| error.to_string())?)?;
        plan.validate(session, &current).map_err(|error| error.to_string())?;
        let matches_choice = match (&plan.choice().value, &child) {
            (handpick::NativeCompletionValue::Text { text, .. }, Child::Text(leaf)) => leaf.text.to_string() == *text && leaf.marks.is_empty(),
            (handpick::NativeCompletionValue::Tag { label, .. }, Child::HsLink(link)) => {
                plan.choice().key.provider.as_str() == "native.loom.tags"
                    && *link == crate::rich_editor::document_model::node::HsLinkNode::tag_hub_id(
                        plan.choice().key.result.as_str(), label)
            }
            (handpick::NativeCompletionValue::Reference { target: handpick::NoteAddress::Note { note }, label, embed: false }, Child::HsLink(link)) => {
                *link == crate::rich_editor::document_model::node::HsLinkNode::new("note", note.as_str(), label)
            }
            (handpick::NativeCompletionValue::Reference { target, label, embed: false }, Child::HsLink(link)) => {
                let (note, block_id, kind) = match target {
                    handpick::NoteAddress::Heading { note, block } => (note, block,
                        crate::rich_editor::document_model::ReferenceTargetKind::Heading),
                    handpick::NoteAddress::Block { note, block } => (note, block,
                        crate::rich_editor::document_model::ReferenceTargetKind::Block),
                    handpick::NoteAddress::Note { .. } => return Err("Reference target changed".into()),
                };
                let target = crate::rich_editor::block_identity::references::Target {
                    block_id: block_id.as_str().into(), kind,
                };
                plan.choice().key.provider.as_str() == "native.notes"
                    && *link == target.link(note.as_str(), label)
            }
            _ => false,
        };
        if !matches_choice { return Err("Resolved content no longer matches the completion action".into()); }
        self.replace_handpick_child(snapshot, plan, child)
    }

    pub(crate) fn apply_handpick_note_embed(&mut self, snapshot: &NotesCompletionSnapshot,
        session: &WritingSession, plan: &NativeCompletionPlan, note_id: &str, block_id: &str) -> Result<(), String> {
        let current = snapshot.current(self, session.fence().map_err(|error| error.to_string())?)?;
        plan.validate(session, &current).map_err(|error| error.to_string())?;
        if plan.choice().key.provider.as_str() != "native.notes"
            || plan.choice().key.result.as_str() != note_id || block_id.trim().is_empty()
            || !matches!(&plan.choice().value, handpick::NativeCompletionValue::Reference {
                target: handpick::NoteAddress::Note { note }, embed: true, ..
            } if note.as_str() == note_id) {
            return Err("Resolved note embed no longer matches the completion action".into());
        }
        self.replace_handpick_child(snapshot, plan, Child::Transclusion(
            crate::rich_editor::document_model::node::TransclusionNode::new(block_id)))
    }

    fn replace_handpick_child(&mut self, snapshot: &NotesCompletionSnapshot,
        plan: &NativeCompletionPlan, child: Child) -> Result<(), String> {
        let replacement = snapshot.replacement(plan.replacement_range())?;
        let previous = self.selection.clone();
        self.selection = replacement;
        let applied = RichEditorWidget::insert_inline_child_at_selection_at(
            self, child, snapshot.context);
        if !applied {
            self.selection = previous;
            return Err("Notes rejected the completion; writing retained".into());
        }
        self.wikilink_autocomplete = None;
        self.tag_autocomplete = None;
        self.slash_menu = None;
        self.request_editor_focus();
        Ok(())
    }
}

fn prefix(document: &BlockNode, caret: &DocPosition) -> Result<(String, Vec<(usize, DocPosition)>), String> {
    let (index, parent_path) = caret.path.split_last().ok_or("Notes caret has no text path")?;
    let block = RichEditorWidget::block_at_path(document, parent_path).ok_or("Notes block changed")?;
    if block.kind.holds_inline_content() && block.children.is_empty() && *index == 0 && caret.char_offset == 0 {
        return Ok((String::new(), vec![(0, caret.clone())]));
    }
    let leaf = block.children.get(*index).and_then(Child::as_text).ok_or("Notes caret is not text")?;
    if caret.char_offset > leaf.text.len_chars() { return Err("Notes caret changed".into()); }
    let mut reversed = Vec::new();
    let mut bytes = 0;
    'runs: for child_index in (0..=*index).rev() {
        let Some(leaf) = block.children.get(child_index).and_then(Child::as_text) else { break };
        let end = if child_index == *index { caret.char_offset } else { leaf.text.len_chars() };
        for offset in (0..end).rev() {
            let ch = leaf.text.char_at(offset).ok_or("Notes text changed")?;
            if bytes + ch.len_utf8() > handpick::MAX_COMPLETION_SNAPSHOT_BYTES { break 'runs; }
            let path = [parent_path, &[child_index]].concat();
            reversed.push((ch, DocPosition::new(path, offset)));
            bytes += ch.len_utf8();
            if ch == '\n' { break 'runs; }
        }
    }
    reversed.reverse();
    let mut text = String::with_capacity(bytes);
    let mut boundaries = Vec::with_capacity(reversed.len() + 1);
    for (ch, position) in reversed {
        boundaries.push((text.len(), position));
        text.push(ch);
    }
    boundaries.push((text.len(), caret.clone()));
    Ok((text, boundaries))
}

fn selected_text(document: &BlockNode, anchor: &DocPosition, head: &DocPosition) -> Result<String, String> {
    let (start, end) = if (&anchor.path, anchor.char_offset) <= (&head.path, head.char_offset) {
        (anchor, head)
    } else { (head, anchor) };
    let mut output = String::new();
    let mut endpoints = [false; 2];
    let mut previous_block: Option<Vec<usize>> = None;
    fn visit(node: &BlockNode, path: &mut Vec<usize>, start: &DocPosition, end: &DocPosition,
        output: &mut String, endpoints: &mut [bool; 2], previous_block: &mut Option<Vec<usize>>) -> Result<(), String> {
        for (index, child) in node.children.iter().enumerate() {
            path.push(index);
            match child {
                Child::Text(leaf) if *path >= start.path && *path <= end.path => {
                    let from = if *path == start.path { endpoints[0] = true; start.char_offset } else { 0 };
                    let to = if *path == end.path { endpoints[1] = true; end.char_offset } else { leaf.text.len_chars() };
                    if from > to || to > leaf.text.len_chars() { return Err("Notes selection changed".into()); }
                    let block = path[..path.len() - 1].to_vec();
                    if previous_block.as_ref().is_some_and(|previous| *previous != block) {
                        if output.len() == handpick::MAX_COMPLETION_QUERY_BYTES { return Err("Select a shorter phrase for completion".into()); }
                        output.push('\n');
                    }
                    *previous_block = Some(block);
                    for at in from..to {
                        let ch = leaf.text.char_at(at).ok_or("Notes selection changed")?;
                        if output.len() + ch.len_utf8() > handpick::MAX_COMPLETION_QUERY_BYTES {
                            return Err("Select a shorter phrase for completion".into());
                        }
                        output.push(ch);
                    }
                }
                Child::Block(block) => {
                    visit(block, path, start, end, output, endpoints, previous_block)?;
                }
                _ => {}
            }
            path.pop();
            if endpoints[1] { break; }
        }
        Ok(())
    }
    visit(document, &mut Vec::new(), start, end, &mut output, &mut endpoints, &mut previous_block)?;
    if endpoints != [true, true] { return Err("Notes selection is unavailable".into()); }
    Ok(output)
}
