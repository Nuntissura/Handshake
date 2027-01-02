//! Saving code: to its file through the save machine, or into the note that a code block belongs to.

use std::collections::HashMap;
use std::path::Path;
use std::sync::{mpsc, Arc};

use handshake_app_state_document_lifecycle::code_path;
use handshake_app_state_document_lifecycle::code_saving::{CodeSaving, Effect, Ended, Failure, Mark, Snapshot};
use handshake_code_editor_files::CHANGED_ON_DISK;

use super::{model_is_acting, unsaved_close_dialog, CodeEditorPanel, HandshakeApp, PaneType, UnsavedCloseChoice};
use crate::rich_editor::save::save_manager::SaveState;

pub(super) struct CodeSaves {
    pub(super) state: CodeSaving,
    sender: mpsc::Sender<Ended>,
    ended: mpsc::Receiver<Ended>,
    pub(super) note_blocks: NoteBlocks,
}

impl Default for CodeSaves {
    fn default() -> Self {
        let (sender, ended) = mpsc::channel();
        Self { state: CodeSaving::default(), sender, ended, note_blocks: NoteBlocks::default() }
    }
}

impl CodeSaves {
    pub(super) fn are_idle(&self) -> bool {
        self.state.is_idle() && self.note_blocks.saving.is_empty()
    }
}

/// Code panes that show a code block of a note.
#[derive(Default)]
pub(super) struct NoteBlocks {
    pub(super) bound: HashMap<String, NoteBlock>,
    pub(super) saving: HashMap<String, NoteBlockSave>,
}

#[derive(Debug, Clone)]
pub(super) struct NoteBlock {
    pub(super) document_id: String,
    pub(super) path: Vec<usize>,
    /// The note as it was when the pane opened or last stored its code. A note that changed since is refused.
    pub(super) expected_note: serde_json::Value,
    pub(super) expected_text: String,
}

#[derive(Debug, Clone, Copy)]
pub(super) struct NoteBlockSave {
    note_version: u64,
    mark: Mark,
}

fn mark(panel: &CodeEditorPanel) -> Mark {
    Mark { version: panel.buffer_version(), opening: panel.host_incarnation() }
}

impl HandshakeApp {
    // The quit dialog is also reachable before the workspace is open again.
    fn code_may_be_saved(&self) -> bool {
        !self.backend_is_down() && self.workspace_is_open()
    }

    pub(super) fn save_code_document(&mut self, content_id: &str, panel: Arc<CodeEditorPanel>, ctx: &egui::Context) {
        if !self.code_may_be_saved() {
            return;
        }
        let file = panel.file_path();
        if file.trim().is_empty() {
            self.quick_switcher_nav_status =
                Some("Code save failed: this text has no file yet. Use FILE > Save As (Ctrl+Shift+S).".to_owned());
            return;
        }
        let path = code_path::canonical(Path::new(&file));
        let key = if content_id.is_empty() { code_path::key(&path) } else { content_id.to_owned() };
        let snapshot = Snapshot { key, path, mark: mark(&panel), text: panel.buffer().to_string() };
        let effect = self.code_saves.state.save(snapshot);
        self.carry_out_code_save(effect, ctx);
    }

    fn carry_out_code_save(&mut self, effect: Effect, ctx: &egui::Context) {
        match effect {
            Effect::Write(snapshot) => self.write_code_document(snapshot, ctx),
            Effect::Saved { key, version } => {
                if let Some((content_id, panel)) = self.code_panel_for_key(&key) {
                    panel.mark_buffer_version_saved(version);
                    self.tell_servers_saved(&content_id);
                }
            }
            Effect::Close { key } => self.close_saved_code(&key),
            Effect::AskAboutFile { key, path } => self.code_files.watch.ask(&key, &path),
            Effect::Tell(text) => self.quick_switcher_nav_status = Some(text),
        }
    }

    fn close_saved_code(&mut self, key: &str) {
        if let Some((pane, index)) = self.find_code_tab_by_document_key(key) {
            self.close_tab_now(pane, index);
            self.resume_pending_tab_close_batch();
        }
    }

    fn write_code_document(&self, snapshot: Snapshot, ctx: &egui::Context) {
        let Snapshot { key, path, mark, text } = snapshot;
        let baselines = self.code_files.baselines.clone();
        let baseline = baselines.get(&key);
        let documents = &self.editor_mounts.code_documents;
        let eol = documents.panel_for_content_id(documents.contains(&key).then_some(key.as_str())).eol();
        let (sender, wake) = (self.code_saves.sender.clone(), ctx.clone());
        self.any_runtime().spawn_blocking(move || {
            let result = baselines.save(&key, &path, baseline, &text, eol, |bytes, still| {
                handshake_code_editor_files::atomic_save(&path, bytes, still)
            });
            let result = result.map_err(|error| match error.starts_with(CHANGED_ON_DISK) {
                true => Failure::ChangedOutside(error),
                false => Failure::Other(error),
            });
            let _ = sender.send(Ended { key, path, mark, result });
            wake.request_repaint();
        });
    }

    pub(super) fn take_code_saves(&mut self, ctx: &egui::Context) {
        let ended: Vec<_> = self.code_saves.ended.try_iter().collect();
        for ended in ended {
            if let Err(Failure::ChangedOutside(error) | Failure::Other(error)) = &ended.result {
                tracing::warn!(path = %ended.path.display(), %error, "a code document was not saved");
            }
            // A change of workspace resets the tabs and keeps the documents: the save still counts for one.
            let open = self.code_panel_for_key(&ended.key).map(|(_, panel)| mark(&panel));
            for effect in self.code_saves.state.ended(ended, open) {
                self.carry_out_code_save(effect, ctx);
            }
        }
    }

    /// The code goes into its block and the note stores itself. There is no second copy.
    pub(super) fn save_note_block(&mut self, content_id: &str, panel: Arc<CodeEditorPanel>, ctx: &egui::Context) {
        if !self.code_may_be_saved() {
            return;
        }
        let blocks = &mut self.code_saves.note_blocks;
        let Some(block) = blocks.bound.get_mut(content_id) else {
            self.quick_switcher_nav_status =
                Some(format!("Rich code save failed: code block binding '{content_id}' is unavailable"));
            return;
        };
        if blocks.saving.contains_key(content_id) {
            self.quick_switcher_nav_status =
                Some("Rich code save is already in flight; retry after it completes".to_owned());
            return;
        }
        let (mark, text) = (mark(&panel), panel.buffer().to_string());
        let replaced = self.editor_mounts.rich_documents.replace_code_block_and_request_save(
            &block.document_id,
            &block.path,
            &block.expected_note,
            &block.expected_text,
            &text,
        );
        match replaced {
            Ok((note_version, path, note)) => {
                block.path = path;
                block.expected_note = note;
                block.expected_text = text;
                blocks.saving.insert(content_id.to_owned(), NoteBlockSave { note_version, mark });
                self.quick_switcher_nav_status =
                    Some("Saving code block through the owning rich document…".to_owned());
                ctx.request_repaint();
            }
            Err(error) => {
                tracing::warn!(document_id = %block.document_id, %error, "a code block was not put into its note");
                self.quick_switcher_nav_status = Some(format!("Rich code save failed: {error}"));
            }
        }
    }

    /// What became of the note that holds the block. `None` while it is still being stored.
    fn note_block_result(&self, document_id: &str, before: u64) -> Option<Result<(), String>> {
        let Some(state) = self.editor_mounts.rich_documents.canonical_state_for_document(document_id) else {
            return Some(Err(format!("owning note '{document_id}' is no longer mounted")));
        };
        let state = state.lock().unwrap_or_else(|error| error.into_inner());
        let Some(save) = state.save.as_ref() else {
            return Some(Err("the owning note lost its save binding".to_owned()));
        };
        match &save.state {
            SaveState::Idle if save.doc_version > before => Some(Ok(())),
            SaveState::Conflict { .. } | SaveState::ConfirmKeepYours { .. } => {
                Some(Err("the owning note has a version conflict".to_owned()))
            }
            SaveState::Error(error) => Some(Err(error.clone())),
            SaveState::Idle | SaveState::Saving { .. } => None,
        }
    }

    pub(super) fn take_note_block_saves(&mut self, ctx: &egui::Context) {
        let saving: Vec<_> =
            self.code_saves.note_blocks.saving.iter().map(|(id, save)| (id.clone(), *save)).collect();
        for (content_id, save) in saving {
            let block = self.code_saves.note_blocks.bound.get(&content_id);
            let Some(document_id) = block.map(|block| block.document_id.clone()) else {
                self.code_saves.note_blocks.saving.remove(&content_id);
                continue;
            };
            let Some(result) = self.note_block_result(&document_id, save.note_version) else { continue };
            self.code_saves.note_blocks.saving.remove(&content_id);
            match result {
                Ok(()) => {
                    if let Some(panel) = self.mounted_code_panel_for_content_id(&content_id) {
                        if panel.host_incarnation() == save.mark.opening {
                            panel.mark_buffer_version_saved(save.mark.version);
                        }
                    }
                    self.quick_switcher_nav_status = Some(format!(
                        "Saved code block to note '{document_id}' through canonical content_json"
                    ));
                    if self.code_saves.state.take_close(&content_id, save.mark) {
                        self.close_saved_code(&content_id);
                    }
                }
                Err(error) => {
                    self.code_saves.state.keep_open(&content_id, save.mark.opening);
                    tracing::warn!(%document_id, %error, "a note with a changed code block was not saved");
                    self.quick_switcher_nav_status = Some(format!("Rich code save failed: {error}"));
                }
            }
            ctx.request_repaint();
        }
    }

    pub(super) fn show_unsaved_code_tabs(&mut self) {
        let documents = Arc::clone(&self.editor_mounts.code_documents);
        for tab in self.tab_bar_states.values_mut().flat_map(|bar| &mut bar.tabs) {
            if !matches!(tab.pane_type, PaneType::CodeSymbol) {
                continue;
            }
            let id = tab.content_id.as_deref().unwrap_or_default();
            let panel = documents.panel_for_content_id(documents.contains(id).then_some(id));
            tab.dirty = panel.saved_buffer_version() != panel.buffer_version();
        }
    }

    pub(super) fn drive_dirty_code_tab_close_dialog(&mut self, ctx: &egui::Context) {
        let Some(key) = self.pending_dirty_code_tab_close.clone() else { return };
        let tab = self.find_code_tab_by_document_key(&key).filter(|(pane, index)| {
            let tab = self.tab_bar_states.get(pane).and_then(|bar| bar.tabs.get(*index));
            tab.is_some_and(|tab| matches!(tab.pane_type, PaneType::CodeSymbol) && tab.dirty)
        });
        let Some((pane, index)) = tab else {
            self.pending_dirty_code_tab_close = None;
            return;
        };
        let choice = unsaved_close_dialog(
            ctx, "Unsaved code document", "This code document has unsaved changes.",
            "code-editor-dirty-close-dialog", "code-editor.dirty-close",
        );
        match choice {
            Some(UnsavedCloseChoice::Save) => self.save_code_and_close(pane, index),
            Some(UnsavedCloseChoice::Discard) => {
                let refused = handshake_code_editor_files::Decision::DiscardUnsaved.refused(model_is_acting(ctx));
                if let Some(why) = refused {
                    self.quick_switcher_nav_status = Some(why.to_owned());
                    return;
                }
                self.pending_dirty_code_tab_close = None;
                let _ = self.close_tab_now(pane, index);
                self.resume_pending_tab_close_batch();
                self.quick_switcher_nav_status = None;
            }
            Some(UnsavedCloseChoice::Cancel) => {
                self.pending_dirty_code_tab_close = None;
                self.pending_tab_close_batch.clear();
                self.quick_switcher_nav_status = None;
            }
            None => {}
        }
    }

    fn save_code_and_close(&mut self, pane: super::PaneId, index: usize) {
        self.pending_dirty_code_tab_close = None;
        if let Some(bar) = self.tab_bar_states.get_mut(&pane) {
            bar.activate(index);
        }
        self.active_pane = Some(pane.clone());
        let (content_id, panel) = self.active_code_panel_and_content_id();
        let file = panel.file_path();
        let key = if !content_id.is_empty() {
            content_id
        } else {
            code_path::key(Path::new(&file))
        };
        if file.trim().is_empty() && !self.code_saves.note_blocks.bound.contains_key(&key) {
            // Text without a file: Save As names one and the tab moves there. Nothing closes until then.
            self.pending_tab_close_batch.clear();
            if let Some(ctx) = self.frame_ctx.clone() {
                self.save_code_as(&ctx, Some(pane));
            }
            return;
        }
        self.code_saves.state.close_after(key, mark(&panel));
        panel.request_save_for_host();
    }
}
