//! Typed text, composed text and formatting commands, applied to the open note.

use handshake_rich_document_model::node::{BlockNode, Child, Mark, NodeKind};
use handshake_rich_document_model::selection::Selection;
use handshake_rich_editor_composition::{handle_ime_event, Composition, ImeContext};
use handshake_rich_editor_selection as rich_selection;
use handshake_rich_formatting::{self as commands, CommandContext, EditAction, EditContext, FormattingCommand};

use crate::insert::block_at_path;
use crate::{EditorSession, PaintedPage};

/// One key or typed text, read from the keyboard.
#[derive(Clone, Debug)]
pub enum NoteInput {
    /// Move the caret, or the end of the selection.
    Step(rich_selection::CaretStep, bool),
    /// Select the word that the following deletion removes.
    SelectWord(rich_selection::CaretStep),
    Edit(EditAction),
}

/// What to tell the person when a command that would lose content did nothing.
pub fn refused_command_message(
    command: &handshake_rich_formatting::FormattingCommand,
) -> Option<&'static str> {
    use handshake_rich_formatting::FormattingCommand;
    match command {
        FormattingCommand::SetCodeBlock(_) =>
            Some("Only a paragraph or heading without links or tags can become a code block."),
        FormattingCommand::DeleteRow | FormattingCommand::DeleteCol =>
            Some("A row or column can only be deleted inside a table without merged cells or uneven rows."),
        _ => None,
    }
}

impl<V> EditorSession<V> {
    /// Takes the input of one frame as one undo step: first composed text, then formatting commands, then
    /// keys and text. `read` turns the keys into commands and input; it is told whether the caret is in a
    /// list and whether it stands at the start of its text.
    pub fn take_input(
        &mut self,
        page: &dyn PaintedPage,
        compositions: &[Composition],
        read: impl FnOnce(bool, bool) -> (Vec<FormattingCommand>, Vec<NoteInput>),
    ) {
        self.doc_snapshot_count = self.doc_snapshot_count.wrapping_add(1);
        let before = self.current_content_json();
        for event in compositions {
            self.compose(event);
        }
        let (commands, inputs) = read(self.in_list(), self.at_text_start());
        let edits = !commands.is_empty()
            || inputs.iter().any(|input| matches!(input, NoteInput::Edit(edit) if *edit != EditAction::SelectAll));
        for command in &commands {
            self.type_formatting(command);
        }
        for input in inputs {
            match input {
                NoteInput::Step(step, extend) => self.step_caret(page, step, extend),
                NoteInput::SelectWord(step) => self.select_word(page, step),
                NoteInput::Edit(edit) => self.type_edit(edit),
            }
        }
        let after = self.current_content_json();
        if after != before {
            self.reveal_caret = true;
            self.pending_bus_undo.push((before, after));
        }
        self.refresh_menus();
        if edits {
            self.mark_document_dirty();
        }
    }

    /// True when the caret stands before the first character of its block. With a selection, Backspace
    /// removes that instead.
    pub fn at_text_start(&self) -> bool {
        self.selection.is_collapsed()
            && self
                .with_document(|document| self.caret_point(document).is_some_and(|point| point.offset == 0))
                .unwrap_or(false)
    }

    pub fn in_list(&self) -> bool {
        self.with_document(|document| caret_in_list(document, &self.selection)).unwrap_or(false)
    }

    /// Takes one input-method event. Composed text stays outside the document until it is committed.
    pub fn compose(&mut self, event: &Composition) {
        if let Composition::Commit(text) = event {
            if !text.is_empty() && !self.selection.is_collapsed() {
                // Composed text replaces a selection, like typed text.
                self.preedit.clear();
                self.apply(EditAction::Insert(text.clone()));
                return;
            }
            if !text.is_empty() {
                let before = self.selection.clone();
                self.prepare_typing();
                if let (Selection::Text { head: old, .. }, Selection::Text { head: new, .. }) =
                    (&before, &self.selection)
                {
                    if self.preedit.anchor.as_ref() == Some(old) {
                        self.preedit.anchor = Some(new.clone());
                    }
                }
            }
        }
        self.edit_with_state(|doc, undo, state| {
            let EditorSession { selection, preedit, actor_id, .. } = state;
            let mut context = ImeContext { doc, selection, undo, preedit, actor_id: actor_id.as_str() };
            handle_ime_event(&mut context, event);
        });
    }

    /// Applies one typed edit at the caret.
    pub fn type_edit(&mut self, action: EditAction) {
        match action {
            EditAction::SelectAll => {
                self.select_all();
                return;
            }
            EditAction::Insert(_) => self.prepare_typing(),
            EditAction::DeleteBackward | EditAction::DeleteBackwardWithoutMerge => {
                self.give_caret_a_run();
                self.settle_caret(false);
            }
            EditAction::DeleteForward => {
                self.give_caret_a_run();
                self.settle_caret(true);
            }
            _ => {}
        }
        self.apply(action);
        self.reveal_caret = true;
    }

    /// Applies one edit exactly at the selection. Returns whether the document or the selection changed.
    pub fn apply(&mut self, action: EditAction) -> bool {
        self.edit_with_state(|doc, undo, state| {
            let EditorSession { selection, actor_id, .. } = state;
            apply_action(&mut EditContext { doc, selection, undo, actor_id: actor_id.as_str() }, action)
        }).unwrap_or_default()
    }

    /// Runs a formatting command that came from the keyboard.
    pub fn type_formatting(&mut self, command: &FormattingCommand) {
        self.give_caret_a_run();
        if matches!(command, FormattingCommand::MergeBackward) {
            self.settle_caret(false);
        }
        self.run_formatting_command(command);
    }

    /// Run a formatting command, and say so when one that would lose content is refused.
    pub fn run_formatting_command(
        &mut self,
        command: &handshake_rich_formatting::FormattingCommand,
    ) {
        use handshake_rich_formatting::{self, CommandContext};
        let refused = self.edit_with_state(|doc, undo, state| {
            let EditorSession { selection, actor_id, .. } = state;
            let mut context = CommandContext::new(doc, undo, selection, actor_id.as_str());
            commands::dispatch(&mut context, command).is_err()
        }).unwrap_or_default();
        if let (true, Some(message)) = (refused, refused_command_message(command)) {
            self.interop_error = Some(message.to_owned());
        }
    }

    /// Insert plain text through the same document-transform path the live typing loop uses. Host-level
    /// routes (menu / command-palette Paste) call this after reading the shared InteractionBus clipboard,
    /// so the paste mutates the real mounted document rather than only touching the bus cache.
    pub fn insert_plain_text_for_host(&mut self, text: &str) -> bool {
        !text.is_empty() && self.replace_selection_with_text(text)
    }

    /// Delete the current rich-text selection through the same Backspace transform the live keyboard path
    /// uses. Host-level Cut calls this only after a successful clipboard write.
    pub fn delete_selection_for_host(&mut self) -> bool {
        self.replace_selection_with_text("")
    }

    /// Make the edit that was just queued one undo step of its own (cut, paste).
    pub fn keep_pending_undo_separate(&mut self) {
        self.pending_undo_stands_alone = true;
    }

    /// Put `text` in place of the selection, or at the caret, as one undo step of its own. This is the
    /// one path of cut, paste and host text inserts; the rules live in `handshake_rich_formatting::replace_range`.
    pub fn replace_selection_with_text(&mut self, text: &str) -> bool {
        let doc_before =
            handshake_rich_document_model::doc_json::to_content_json_value(&self.document_snapshot().expect("live rich document"));
        let changed = self.edit_with_state(|doc, undo, state| {
            let range = rich_selection::selection_range(doc, &state.selection).or_else(|| {
                let first = rich_selection::TextPoint::new(
                    rich_selection::text_blocks(doc).into_iter().next()?, 0);
                Some((first.clone(), first))
            });
            let Some((start, end)) = range else { return false };
            if start == end && text.is_empty() {
                return false;
            }
            let range = Selection::text(
                rich_selection::position_at(doc, &start),
                rich_selection::position_at(doc, &end),
            );
            let EditorSession { selection, actor_id, .. } = &mut *state;
            let mut context = EditContext { doc, selection, undo, actor_id: actor_id.as_str() };
            let changed = handshake_rich_formatting::replace_range(&mut context, &range, text);
            if !changed {
                state.interop_error = Some("The text could not be changed here.".to_owned());
            }
            changed
        }).unwrap_or_default();
        if !changed {
            return false;
        }

        let doc_after =
            handshake_rich_document_model::doc_json::to_content_json_value(&self.document_snapshot().expect("live rich document"));
        if doc_after == doc_before {
            return false;
        }

        self.pending_bus_undo.push((doc_before, doc_after));
        self.keep_pending_undo_separate();
        self.mark_document_dirty();
        let document = self.document_snapshot().expect("live rich document");
        if let Some(panel) = self.find_replace.as_mut() {
            panel.rescan(&document);
        }
        true
    }
}

/// Apply one [`EditAction`] to the edit context, returning `true` when the document or
/// selection changed. The canonical engine records text mutations in the undo manager;
/// caret moves only update the selection.
fn apply_action(ctx: &mut EditContext<'_>, action: EditAction) -> bool {
    handshake_rich_formatting::apply_action(ctx, action, &mut NativeActionHost)
}

struct NativeActionHost;

impl handshake_rich_formatting::ActionHost for NativeActionHost {
    fn merge_backward(&mut self, ctx: &mut EditContext<'_>) -> bool {
        apply_formatting_command(ctx, &FormattingCommand::MergeBackward)
    }

    fn prev_grapheme_boundary_chars(&self, text: &str, char_offset: usize) -> usize {
        handshake_text_mechanics::text_intl::grapheme::prev_grapheme_boundary_chars(text, char_offset)
    }

    fn next_grapheme_boundary_chars(&self, text: &str, char_offset: usize) -> usize {
        handshake_text_mechanics::text_intl::grapheme::next_grapheme_boundary_chars(text, char_offset)
    }
}

/// Apply a decoded [`FormattingCommand`] through the MT-013 command layer, returning
/// `true` when the doc/selection changed. The command builds + applies a `Transaction`
/// and pushes the undo receipt itself. `MergeBackward` is the one chord that may be a
/// benign no-op (caret not at block start) — its return reflects whether anything moved.
fn apply_formatting_command(ctx: &mut EditContext<'_>, cmd: &FormattingCommand) -> bool {
    let before_doc_ptr = ctx.doc.clone();
    let before_sel = ctx.selection.clone();
    let mut cctx = CommandContext::new(ctx.doc, ctx.undo, ctx.selection, ctx.actor_id);
    let ran = commands::dispatch(&mut cctx, cmd).is_ok();
    // A command that errored (e.g. a context guard) is reported as "no change". A command
    // that ran is a change iff the doc or selection actually moved (MergeBackward at a
    // non-boundary is an Ok no-op).
    ran && (before_doc_ptr != *ctx.doc || before_sel != *ctx.selection)
}

/// True when the caret sits inside a list (`bullet_list`/`ordered_list`) or a list/task
/// item — used to gate the Tab/Shift+Tab indent chords (RISK-4 / MC-004). Walks the
/// caret's block-path prefix looking for a list/list-item ancestor.
pub fn caret_in_list(doc: &BlockNode, selection: &Selection) -> bool {
    let Selection::Text { head, .. } = selection else {
        return false;
    };
    if head.path.is_empty() {
        return false;
    }
    let block_path = &head.path[..head.path.len() - 1];
    let mut node = doc;
    for &idx in block_path {
        let Some(next) = node.children.get(idx).and_then(Child::as_block) else {
            return false;
        };
        node = next;
        if matches!(
            node.kind,
            NodeKind::BulletList | NodeKind::OrderedList | NodeKind::ListItem | NodeKind::TaskItem
        ) {
            return true;
        }
    }
    false
}

/// True when a command's mark/node should render as ACTIVE (selected) at the current
/// caret. Inline marks use the full-range active check (RISK-1 / MC-001); block-kind
/// commands inspect the caret block's kind; list/table commands check the enclosing
/// container kind. Commands with no meaningful active state (undo/redo, structural)
/// return `false`.
pub fn is_command_active(doc: &BlockNode, selection: &Selection, cmd: &FormattingCommand) -> bool {
    match cmd {
        FormattingCommand::ToggleBold => commands::is_mark_active(doc, selection, &Mark::Bold),
        FormattingCommand::ToggleItalic => commands::is_mark_active(doc, selection, &Mark::Italic),
        FormattingCommand::ToggleUnderline => {
            commands::is_mark_active(doc, selection, &Mark::Underline)
        }
        FormattingCommand::ToggleStrike => commands::is_mark_active(doc, selection, &Mark::Strike),
        FormattingCommand::ToggleCode => commands::is_mark_active(doc, selection, &Mark::Code),
        FormattingCommand::SetParagraph => {
            caret_block_kind_is(doc, selection, |k| matches!(k, NodeKind::Paragraph))
        }
        FormattingCommand::SetHeading(level) => caret_block_kind_is(
            doc,
            selection,
            |k| matches!(k, NodeKind::Heading(l) if l.get() == *level),
        ),
        FormattingCommand::SetBlockquote => {
            caret_is_inside_kind(doc, selection, NodeKind::Blockquote)
        }
        FormattingCommand::SetCodeBlock(_) => {
            caret_block_kind_is(doc, selection, |k| matches!(k, NodeKind::CodeBlock))
        }
        FormattingCommand::ToggleBulletList => {
            caret_is_inside_kind(doc, selection, NodeKind::BulletList)
        }
        FormattingCommand::ToggleOrderedList => {
            caret_is_inside_kind(doc, selection, NodeKind::OrderedList)
        }
        FormattingCommand::ToggleTaskList => {
            caret_is_inside_kind(doc, selection, NodeKind::TaskItem)
        }
        _ => false,
    }
}

/// True when the caret's immediate block kind satisfies `pred`.
fn caret_block_kind_is(
    doc: &BlockNode,
    selection: &Selection,
    pred: impl Fn(NodeKind) -> bool,
) -> bool {
    let Some(block_path) = caret_block_path(selection) else {
        return false;
    };
    block_at_path(doc, &block_path)
        .map(|b| pred(b.kind))
        .unwrap_or(false)
}

/// True when any ancestor of the caret block is of `kind`.
fn caret_is_inside_kind(doc: &BlockNode, selection: &Selection, kind: NodeKind) -> bool {
    let Some(block_path) = caret_block_path(selection) else {
        return false;
    };
    let mut node = doc;
    if node.kind == kind {
        return true;
    }
    for &idx in &block_path {
        let Some(next) = node.children.get(idx).and_then(|c| c.as_block()) else {
            return false;
        };
        node = next;
        if node.kind == kind {
            return true;
        }
    }
    false
}

/// The caret's block path (head leaf path minus the final leaf index).
fn caret_block_path(selection: &Selection) -> Option<Vec<usize>> {
    match selection {
        Selection::Text { head, .. } if !head.path.is_empty() => {
            Some(head.path[..head.path.len() - 1].to_vec())
        }
        _ => None,
    }
}
