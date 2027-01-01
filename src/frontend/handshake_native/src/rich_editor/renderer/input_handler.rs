//! Keyboard + text input -> document Transactions (WP-KERNEL-012 MT-012).
//!
//! Converts egui input events (`egui::Event::Text` for printable chars, `egui::Event::Key`
//! for editing/navigation keys) into MT-011 steps and transactions applied to the
//! [`BlockNode`] doc through the canonical action engine, with undo/redo via the MT-011
//! history manager. The contract maps:
//! - printable chars  -> `InsertText` at the caret
//! - Backspace        -> `DeleteText` one char left
//! - Delete           -> `DeleteText` one char right (forward)
//! - ArrowLeft/Right  -> caret move by one char (selection collapse/extend with Shift)
//! - Arrow keys in the mounted editor -> [`decode_caret_step`], which also goes over lines and blocks
//! - Home/End         -> caret to line/leaf start/end
//! - Ctrl+A           -> select-all over the caret's leaf (vertical-slice scope)
//! - Ctrl+Z / Ctrl+Shift+Z -> undo / redo via the UndoManager
//!
//! Caret-bound discipline (red-team MC caret validation): every produced offset is
//! validated/clamped against the addressed leaf length HERE, at the input layer, so an
//! off-by-one is caught at the source rather than masked by the rope's silent clamp.

use crate::rich_editor::document_model::node::{BlockNode, Child, NodeKind};
use crate::rich_editor::document_model::selection::Selection;
use crate::rich_editor::formatting::commands::{self, CommandContext, FormattingCommand};
use crate::rich_editor::formatting::keymap;

pub use handshake_rich_formatting::{EditAction, EditContext};

/// A decoded find/replace panel shortcut (MT-018): Ctrl+F opens the find-only panel, Ctrl+H opens
/// the find+replace panel. Kept as an explicit enum (not applied inline) so the mapping is
/// unit-testable without a live egui context. These are handled by the widget — they open the
/// `RichEditorState.find_replace` panel — and are NOT in the formatting keymap (no collision: the
/// keymap binds neither F nor H — verified in keymap.rs).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FindReplaceShortcut {
    /// Ctrl+F (or Cmd+F): open the find panel in find-only mode (no replace row).
    OpenFind,
    /// Ctrl+H (or Cmd+H): open the find panel in find+replace mode (replace row visible).
    OpenReplace,
}

/// Decode this frame's events for the SAVE shortcut (Ctrl+S / Cmd+S — MT-020). Returns `true` when
/// a Ctrl/Cmd+S (without Alt) was pressed this frame. Pure mapping; the widget applies it by calling
/// the save manager. Ctrl+S produces no `Text` event and is not in the formatting keymap (verified:
/// the keymap binds neither S as a chord), so it does not double-fire as typing or a format command.
pub fn decode_save_shortcut(events: &[egui::Event]) -> bool {
    for ev in events {
        if let egui::Event::Key {
            key: egui::Key::S,
            pressed: true,
            modifiers,
            ..
        } = ev
        {
            let ctrl = modifiers.command || modifiers.ctrl;
            if ctrl && !modifiers.alt {
                return true;
            }
        }
    }
    false
}

/// Decode this frame's events for a find/replace OPEN shortcut (Ctrl+F / Ctrl+H). Returns the LAST
/// such shortcut in the frame (a frame normally carries at most one). Pure mapping; the widget
/// applies the result by opening / re-focusing the find panel. The `command` modifier (Cmd on macOS)
/// is treated the same as `ctrl` for cross-platform parity, matching `decode_events`.
pub fn decode_find_replace_shortcut(events: &[egui::Event]) -> Option<FindReplaceShortcut> {
    let mut found = None;
    for ev in events {
        if let egui::Event::Key {
            key,
            pressed: true,
            modifiers,
            ..
        } = ev
        {
            let ctrl = modifiers.command || modifiers.ctrl;
            if !ctrl || modifiers.alt {
                continue;
            }
            match key {
                egui::Key::F => found = Some(FindReplaceShortcut::OpenFind),
                egui::Key::H => found = Some(FindReplaceShortcut::OpenReplace),
                _ => {}
            }
        }
    }
    found
}

/// Decode an egui input snapshot's events into ordered [`EditAction`]s. Pure mapping;
/// does NOT mutate the doc (the widget applies the actions). `consume` is the set of keys
/// the caller should mark consumed so egui does not double-handle them (the widget calls
/// `ui.input_mut(|i| i.consume_key(..))` for these); we return the decoded actions and let
/// the widget consume — keeping this fn context-free for testing.
pub fn decode_events(events: &[egui::Event]) -> Vec<EditAction> {
    let mut out = Vec::new();
    for ev in events {
        match ev {
            egui::Event::Text(s) if !s.is_empty() => out.push(EditAction::Insert(s.clone())),
            egui::Event::Key {
                key,
                pressed: true,
                modifiers,
                ..
            } => {
                let shift = modifiers.shift;
                let ctrl = modifiers.command || modifiers.ctrl;
                match key {
                    egui::Key::Backspace => out.push(EditAction::DeleteBackward),
                    egui::Key::Delete => out.push(EditAction::DeleteForward),
                    egui::Key::ArrowLeft => out.push(EditAction::MoveLeft { extend: shift }),
                    egui::Key::ArrowRight => out.push(EditAction::MoveRight { extend: shift }),
                    egui::Key::Home => out.push(EditAction::MoveHome { extend: shift }),
                    egui::Key::End => out.push(EditAction::MoveEnd { extend: shift }),
                    egui::Key::A if ctrl => out.push(EditAction::SelectAll),
                    egui::Key::Z if ctrl && shift => out.push(EditAction::Redo),
                    egui::Key::Z if ctrl => out.push(EditAction::Undo),
                    // Up/Down are intentionally NOT decoded in the MT-012 vertical slice
                    // (single-paragraph caret); cross-paragraph vertical motion is a
                    // later pass. They simply produce no action here.
                    _ => {}
                }
            }
            _ => {}
        }
    }
    out
}

/// The caret step of an arrow key and whether Shift extends the selection with it. These steps cross
/// runs, lines and blocks, which [`EditAction`] does not, so the widget takes them before
/// [`decode_events`]. Ctrl/Alt with Up or Down is no caret step; Ctrl with the other keys goes by word or to
/// the edge of the note.
pub fn decode_caret_step(
    event: &egui::Event,
) -> Option<(crate::rich_editor::selection::CaretStep, bool)> {
    use crate::rich_editor::selection::CaretStep;
    let egui::Event::Key { key, pressed: true, modifiers, .. } = event else {
        return None;
    };
    let plain = !modifiers.ctrl && !modifiers.command && !modifiers.alt;
    let ctrl = (modifiers.ctrl || modifiers.command) && !modifiers.alt;
    let step = match key {
        egui::Key::ArrowLeft if ctrl => CaretStep::WordLeft,
        egui::Key::ArrowRight if ctrl => CaretStep::WordRight,
        egui::Key::Home if ctrl => CaretStep::NoteStart,
        egui::Key::End if ctrl => CaretStep::NoteEnd,
        egui::Key::Home => CaretStep::LineStart,
        egui::Key::End => CaretStep::LineEnd,
        egui::Key::ArrowLeft => CaretStep::Left,
        egui::Key::ArrowRight => CaretStep::Right,
        egui::Key::ArrowUp if plain => CaretStep::Up,
        egui::Key::ArrowDown if plain => CaretStep::Down,
        _ => return None,
    };
    Some((step, modifiers.shift))
}

/// Decode the plain text/nav events EXCLUDING any key event a formatting chord claims
/// (so a chord recognized by BOTH layers — e.g. `Ctrl+Z` is `Undo` in the formatting
/// keymap AND in [`decode_events`] — fires exactly once, in the formatting pass). A Key
/// event whose `(modifiers, key)` resolves to a [`FormattingCommand`] (respecting the
/// list-conditional Tab gate) is dropped before the plain decode runs. Non-key events
/// (Text, Ime, …) and unclaimed keys pass through unchanged.
pub fn decode_events_excluding_formatting(
    events: &[egui::Event],
    caret_in_list: bool,
) -> Vec<EditAction> {
    decode_events_excluding_formatting_with_keymap(
        events,
        caret_in_list,
        false,
        &keymap::RichKeymap::default(),
    )
}

/// Override-aware form of [`decode_events_excluding_formatting`]. The mounted rich editor passes its
/// workspace-scoped keymap so a rebound command is consumed at its custom chord and the superseded
/// default chord falls through normally.
pub fn decode_events_excluding_formatting_with_keymap(
    events: &[egui::Event],
    caret_in_list: bool,
    caret_at_text_start: bool,
    rich_keymap: &keymap::RichKeymap,
) -> Vec<EditAction> {
    let filtered: Vec<egui::Event> = events
        .iter()
        .filter(|ev| {
            if let egui::Event::Key {
                key,
                pressed: true,
                modifiers,
                ..
            } = ev
            {
                if let Some(cmd) = rich_keymap.resolve(modifiers, *key) {
                    // A list-conditional chord outside a list is NOT claimed by the
                    // formatting pass, so it must remain available to the plain decode
                    // (though Tab has no EditAction, this keeps the gate consistent).
                    if keymap::is_list_conditional(&cmd) && !caret_in_list {
                        return true;
                    }
                    // A rebound MergeBackward on Backspace is structural only at a text boundary;
                    // inside text, a bare Backspace must keep its ordinary delete behavior. A
                    // modified custom chord is consumed as an invalid-context no-op instead of
                    // accidentally deleting text through the plain decoder.
                    if cmd == FormattingCommand::MergeBackward && !caret_at_text_start {
                        return *key == egui::Key::Backspace
                            && !modifiers.ctrl
                            && !modifiers.alt
                            && !modifiers.shift
                            && !modifiers.mac_cmd;
                    }
                    return false; // claimed by the formatting pass -> drop here
                }
                // Undo/Redo were historically also decoded by the plain MT-012 layer. Once their
                // command is rebound, suppress that legacy default so the override replaces rather
                // than merely supplements Ctrl/Cmd+Z.
                let ctrl = modifiers.command || modifiers.ctrl;
                if *key == egui::Key::Z && ctrl && !modifiers.alt {
                    if modifiers.shift && rich_keymap.is_overridden("redo") {
                        return false;
                    }
                    if !modifiers.shift && rich_keymap.is_overridden("undo") {
                        return false;
                    }
                }
            }
            true
        })
        .cloned()
        .collect();
    let mut actions = decode_events(&filtered);
    if caret_at_text_start && rich_keymap.is_overridden("merge_backward") {
        for action in &mut actions {
            if *action == EditAction::DeleteBackward {
                *action = EditAction::DeleteBackwardWithoutMerge;
            }
        }
    }
    actions
}

/// Apply one [`EditAction`] to the edit context, returning `true` when the document or
/// selection changed. The canonical engine records text mutations in the undo manager;
/// caret moves only update the selection.
pub fn apply_action(ctx: &mut EditContext<'_>, action: EditAction) -> bool {
    handshake_rich_formatting::apply_action(ctx, action, &mut NativeActionHost)
}

struct NativeActionHost;

impl handshake_rich_formatting::ActionHost for NativeActionHost {
    fn merge_backward(&mut self, ctx: &mut EditContext<'_>) -> bool {
        apply_formatting_command(ctx, &FormattingCommand::MergeBackward)
    }

    fn prev_grapheme_boundary_chars(&self, text: &str, char_offset: usize) -> usize {
        crate::text_intl::grapheme::prev_grapheme_boundary_chars(text, char_offset)
    }

    fn next_grapheme_boundary_chars(&self, text: &str, char_offset: usize) -> usize {
        crate::text_intl::grapheme::next_grapheme_boundary_chars(text, char_offset)
    }
}

/// Decode the formatting/structural chords from this frame's events into ordered
/// [`FormattingCommand`]s via the MT-013 [`keymap`]. Pure mapping (no doc mutation), so
/// it is unit-testable without a live egui context. The widget calls this BEFORE the
/// plain text/nav decode (MT impl note 3) so a chord like `Ctrl+B` toggles bold instead
/// of inserting "b", and Enter splits the block instead of inserting a newline char.
///
/// `caret_in_list` lets the caller suppress the list-conditional Tab/Shift+Tab chords
/// when the caret is NOT in a list (so Tab keeps its focus-traversal behavior outside a
/// list — RISK-4 / MC-004); the widget passes the live list-context flag.
pub fn decode_formatting_commands(
    events: &[egui::Event],
    caret_in_list: bool,
) -> Vec<FormattingCommand> {
    decode_formatting_commands_with_keymap(
        events,
        caret_in_list,
        false,
        &keymap::RichKeymap::default(),
    )
}

/// Override-aware form of [`decode_formatting_commands`] used by the mounted rich editor. Defaults
/// remain available through the wrapper above for standalone formatting tests.
pub fn decode_formatting_commands_with_keymap(
    events: &[egui::Event],
    caret_in_list: bool,
    caret_at_text_start: bool,
    rich_keymap: &keymap::RichKeymap,
) -> Vec<FormattingCommand> {
    let mut out = Vec::new();
    for ev in events {
        if let egui::Event::Key {
            key,
            pressed: true,
            modifiers,
            ..
        } = ev
        {
            if let Some(cmd) = rich_keymap.resolve(modifiers, *key) {
                // Suppress list-conditional indent/dedent outside a list (Tab traverses
                // focus there instead of indenting).
                if keymap::is_list_conditional(&cmd) && !caret_in_list {
                    continue;
                }
                if cmd == FormattingCommand::MergeBackward && !caret_at_text_start {
                    continue;
                }
                out.push(cmd);
            }
        }
    }
    out
}

/// Apply a decoded [`FormattingCommand`] through the MT-013 command layer, returning
/// `true` when the doc/selection changed. The command builds + applies a `Transaction`
/// and pushes the undo receipt itself. `MergeBackward` is the one chord that may be a
/// benign no-op (caret not at block start) — its return reflects whether anything moved.
pub fn apply_formatting_command(ctx: &mut EditContext<'_>, cmd: &FormattingCommand) -> bool {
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
