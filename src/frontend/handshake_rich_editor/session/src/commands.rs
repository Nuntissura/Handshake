//! What a button, a dialog or a model asks of the open note by name, and edits of the whole text by a model.

use std::convert::Infallible;

use handshake_rich_document_model::node::{BlockNode, Child};
use handshake_rich_document_model::position::DocPosition;
use handshake_rich_document_model::selection::Selection;
use handshake_rich_document_model::transform::{apply_transaction, ActorKind, Step, Transaction};
use handshake_rich_editor_document_state::EditorSaveContext;
use handshake_rich_editor_slash_commands::executor::{
    confirm_prompt, execute_slash_command_without_trigger, insert_code_ref_atom, insert_exact_code_block,
    insert_exact_wikilink, SlashExecContext, SlashExecOutcome,
};
use handshake_rich_editor_slash_commands::registry::SLASH_COMMANDS;
use handshake_rich_editor_slash_commands::{SlashMenuState, SlashPromptKind};
use handshake_rich_formatting::{self as formatting, CommandContext, EditAction, FormattingCommand};

use crate::insert::{build_doc_from_swarm_text, set_hs_link_ref_value};
use crate::{refused_command_message, EditorSession};

const PAYLOAD_HELP: &str = "insert-slash-command payload must be one of {\"kind\":\"slash_command\",\"command_id\":\"code-ref\"}, {\"kind\":\"note\",\"title\":\"...\"}, {\"kind\":\"wikilink\",\"ref_kind\":\"note\",\"ref_value\":\"...\",\"label\":\"...\"}, or {\"kind\":\"code_block\",\"language\":\"rust\",\"code\":\"...\"}";

/// What a model may insert by name, without opening a list first.
#[derive(serde::Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum SlashPayload {
    /// Only `code-ref`, which opens the search for code symbols.
    SlashCommand {
        command_id: String,
    },
    Note {
        title: String,
    },
    Wikilink {
        ref_kind: String,
        ref_value: String,
        #[serde(default)]
        label: String,
    },
    CodeBlock {
        #[serde(default)]
        language: String,
        #[serde(default)]
        code: String,
    },
}

impl<V> EditorSession<V> {
    /// Runs a formatting command that was asked for by a button or a model: one undo step, and the reason
    /// when it is refused. False when it was refused.
    pub fn press_formatting(&mut self, command: &FormattingCommand) -> bool {
        let before = self.current_content_json();
        let mut selection = self.selection.clone();
        let actor_id = self.actor_id.clone();
        let result = self.edit_document(|document, history| {
            let mut context =
                CommandContext::new(document, history, &mut selection, actor_id.as_str());
            formatting::dispatch(&mut context, command)
        });
        match result {
            Ok(commit) => {
                self.selection = selection;
                let steps_back = matches!(command, FormattingCommand::Undo | FormattingCommand::Redo);
                if commit.content_changed && !steps_back {
                    let after = self.current_content_json();
                    self.pending_bus_undo.push((before, after));
                }
                true
            }
            Err(error) => {
                self.interop_error = Some(refused_command_message(command).map_or_else(
                    || format!("Toolbar command {} was rejected: {error:?}", command.command_id()),
                    str::to_owned,
                ));
                false
            }
        }
    }

    /// Opens the command list at the caret without a "/" in the text.
    pub fn open_slash_menu(&mut self) -> bool {
        if self.slash_menu.is_some() {
            return false;
        }
        let Selection::Text { head, .. } = &self.selection else { return false };
        self.slash_menu = Some(SlashMenuState::open(head.path.clone(), head.char_offset));
        self.slash_menu_opened_explicitly = true;
        // The button took the focus; without it the list closes at once.
        self.editor_focus_pending = true;
        true
    }

    pub fn close_slash_menu(&mut self) {
        self.slash_menu = None;
        self.slash_menu_opened_explicitly = false;
    }

    /// Carries out an insert a model described. True when the host has to open the search for code symbols.
    #[must_use]
    pub fn run_slash_payload(&mut self, payload: &str) -> bool {
        match serde_json::from_str(payload) {
            Ok(SlashPayload::SlashCommand { command_id }) if command_id == "code-ref" => {
                return self.start_code_ref(&command_id);
            }
            Ok(SlashPayload::Note { title }) if !title.trim().is_empty() => {
                let title = title.trim();
                self.interop_error = (!self.wikilinks.dispatch_create_note(title)).then(|| {
                    format!("Create note '{title}': already in flight or no workspace/runtime bound")
                });
            }
            Ok(SlashPayload::Wikilink { ref_kind, ref_value, label })
                if !ref_kind.trim().is_empty() && !ref_value.trim().is_empty() =>
            {
                self.insert_by_name(|context| insert_exact_wikilink(context, &ref_kind, &ref_value, &label));
            }
            Ok(SlashPayload::CodeBlock { language, code }) => {
                self.insert_by_name(|context| insert_exact_code_block(context, &language, &code));
            }
            _ => self.interop_error = Some(PAYLOAD_HELP.to_owned()),
        }
        false
    }

    fn start_code_ref(&mut self, command_id: &str) -> bool {
        let Some(command) = SLASH_COMMANDS.iter().find(|command| command.id == command_id) else {
            self.interop_error = Some(format!("insert-slash-command registry has no command '{command_id}'"));
            return false;
        };
        let Selection::Text { head, .. } = &self.selection else {
            self.interop_error = Some("insert-slash-command requires a text caret".to_owned());
            return false;
        };
        let menu = SlashMenuState::open(head.path.clone(), head.char_offset);
        let outcome = self.edit_with_state(|doc, history, state| {
            let EditorSession { selection, actor_id, .. } = state;
            let mut context = SlashExecContext { doc, history, selection, actor_id: actor_id.as_str() };
            execute_slash_command_without_trigger(&mut context, &menu, command)
        });
        if outcome != Some(SlashExecOutcome::OpenCodeSymbolSearch) {
            self.interop_error =
                Some(format!("insert-slash-command '{command_id}' produced an unexpected outcome"));
            return false;
        }
        self.close_slash_menu();
        self.interop_error = None;
        true
    }

    fn insert_by_name(&mut self, insert: impl FnOnce(&mut SlashExecContext<'_>) -> bool) {
        if !self.insert_at_caret(insert) {
            self.interop_error = Some(
                "insert-slash-command could not insert at the current rich-editor selection".to_owned(),
            );
            return;
        }
        let document = self.document_snapshot().expect("live rich document");
        if let Some(panel) = self.find_replace.as_mut() {
            panel.rescan(&document);
        }
        self.interop_error = None;
    }

    /// Makes one insert as one undo step. True when it was made.
    fn insert_at_caret(&mut self, insert: impl FnOnce(&mut SlashExecContext<'_>) -> bool) -> bool {
        self.edit_once(|doc, history, state| {
            let EditorSession { selection, actor_id, .. } = state;
            insert(&mut SlashExecContext { doc, history, selection, actor_id: actor_id.as_str() })
        })
        .unwrap_or_default()
    }

    /// Puts a reference to a code symbol at the caret.
    pub fn insert_code_ref(&mut self, symbol_entity_id: &str, display_name: &str) -> bool {
        self.insert_at_caret(|context| insert_code_ref_atom(context, symbol_entity_id, display_name))
    }

    /// Inserts what was typed in the open prompt and closes it. Kind and value of the embed, when it was one.
    pub fn confirm_slash_prompt(&mut self) -> Option<(&'static str, String)> {
        let prompt = self.slash_menu.as_ref().and_then(|menu| menu.prompt.clone());
        self.close_slash_menu();
        let prompt = prompt?;
        if !self.insert_at_caret(|context| confirm_prompt(context, &prompt)) {
            return None;
        }
        match prompt.kind {
            // The atom holds the trimmed value, and whoever is told about it gets the same.
            SlashPromptKind::Embed(kind) => Some((kind.ref_kind(), prompt.input.trim().to_owned())),
            _ => None,
        }
    }

    /// Removes the note that is shown in place in the top-level block `block`.
    pub fn remove_transclusion(&mut self, block: usize) -> bool {
        self.edit_once(|document, history, state| {
            let index = document.children.get(block).and_then(Child::as_block).and_then(|block| {
                block.children.iter().position(|child| child.as_transclusion().is_some())
            });
            let Some(index) = index else { return false };
            let removal = Transaction::new(
                vec![Step::DeleteInlineChild { parent_path: vec![block], index }],
                ActorKind::Operator,
                state.actor_id.as_str(),
            );
            let Ok(receipt) = apply_transaction(document, removal) else { return false };
            history.push(receipt);
            true
        })
        .unwrap_or_default()
    }

    /// Removes a shown block of another note, if the document is still the one it was drawn from.
    pub fn remove_note_embed(
        &mut self,
        occurrence: &BlockNode,
        expected: EditorSaveContext,
    ) -> Result<(), String> {
        if self.document_owner.current_context().ok() != Some(expected) {
            return Err("The embed changed before removal".into());
        }
        let mut refused = None;
        let removed = self.edit_once(|document, history, state| {
            match handshake_rich_editor_embed_model::note_embed::remove(document, occurrence, &state.actor_id) {
                Ok((receipt, selection)) => {
                    history.push(receipt);
                    state.selection = selection;
                    true
                }
                Err(reason) => {
                    refused = Some(reason);
                    false
                }
            }
        });
        match (removed, refused) {
            (Some(true), _) => {
                self.editor_focus_pending = true;
                Ok(())
            }
            (_, Some(reason)) => Err(reason),
            _ => Err(self.interop_error.clone().unwrap_or_else(|| "The embed was not removed".into())),
        }
    }

    /// Replaces the whole note with a model's text, one paragraph for each line.
    pub fn set_whole_text(&mut self, text: &str) -> bool {
        let text = build_doc_from_swarm_text(text);
        self.edit_by_model(|state| {
            let replaced = state.edit_document(|document, _| {
                *document = text;
                Ok::<_, Infallible>(())
            });
            if replaced.is_ok() {
                // The old selection may point into a block that is gone.
                state.selection = Selection::caret(DocPosition::new(vec![0, 0], 0));
            }
        })
    }

    /// Puts a model's text in place of the selection, or at the caret.
    pub fn replace_selected_text(&mut self, text: String) -> bool {
        !text.is_empty() && self.edit_by_model(|state| { state.apply(EditAction::Insert(text)); })
    }

    /// Points the link at `path` at another target.
    pub fn set_link_target(&mut self, path: &[usize], target: &str) -> bool {
        self.edit_by_model(|state| {
            let _ = state.edit_document(|document, _| {
                Ok::<_, Infallible>(set_hs_link_ref_value(document, path, target))
            });
        })
    }

    fn edit_by_model(&mut self, edit: impl FnOnce(&mut Self)) -> bool {
        let before = self.current_content_json();
        edit(self);
        let after = self.current_content_json();
        let changed = after != before;
        if changed {
            self.pending_bus_undo.push((before, after));
        }
        changed
    }
}
