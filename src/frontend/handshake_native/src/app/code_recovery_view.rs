//! Unsaved code survives: it is kept beside the account while it is typed, asked about when Handshake
//! closes, and put back into its tab after a crash. The files are handled by `handshake_code_editor_files`.
use handshake_app_state_document_lifecycle::code_path;
use handshake_code_editor_files::{self as documents, Baseline, Decision, Keeper, Unsaved};
use super::code_files_view::{is_dirty, named_button};
use super::*;
use crate::code_editor::Eol;
use handshake_app_state_unsaved_code::{place_for, question, Keep, Mark, Open, Quit, RestoredTab, UnsavedCode, KEEP_EVERY};

const EXIT_WAIT: std::time::Duration = std::time::Duration::from_secs(5);
/// The base code pane when it has no file.
const UNTITLED: &str = "untitled:base";

type Found = Vec<Unsaved>;

#[derive(Default)]
pub(super) struct UnsavedCodeHost {
    state: UnsavedCode,
    keeper: Keeper,
    /// The folder of the account whose documents this shell holds.
    dir: Option<std::path::PathBuf>,
    found: Arc<Mutex<Option<Found>>>,
}

impl UnsavedCodeHost {
    fn remove_record(&mut self, dir: &std::path::Path, workspace: &str, key: &str) {
        self.state.touch(self.keeper.record_file(dir, workspace, key));
        self.keeper.remove(dir, workspace, key);
    }
}

struct Dirty {
    key: String,
    content_id: String,
    path: String,
    panel: Arc<CodeEditorPanel>,
}

fn mark(panel: &CodeEditorPanel) -> Mark {
    Mark { document: panel.host_incarnation(), version: panel.buffer_version() }
}

fn key_of(content_id: &str, path: &str) -> String {
    if !content_id.is_empty() {
        content_id.to_owned()
    } else if path.trim().is_empty() {
        UNTITLED.to_owned()
    } else {
        code_path::key(std::path::Path::new(path))
    }
}

impl HandshakeApp {
    fn unsaved_code(&self) -> Vec<Dirty> {
        let state = &self.code_files.unsaved.state;
        self.editor_mounts
            .code_documents
            .document_panels()
            .into_iter()
            .filter(|(_, panel)| is_dirty(panel))
            .filter_map(|(content_id, panel)| {
                let path = panel.file_path();
                let key = key_of(&content_id, &path);
                (!state.is_closed(&key, mark(&panel)))
                    .then_some(Dirty { key, content_id, path, panel })
            })
            .collect()
    }

    fn discarded(&self, dirty: &Dirty) -> bool {
        self.code_files.unsaved.state.is_discarded(&dirty.key, mark(&dirty.panel))
    }

    /// The recovery folder of the account that signed in to this shell.
    pub(super) fn unsaved_code_dir(&mut self) -> Option<std::path::PathBuf> {
        if self.code_files.unsaved.dir.is_none() {
            self.code_files.unsaved.dir = self
                .local_account.context()
                .filter(|account| account.is_active())
                .and_then(|account| documents::recovery_dir(&account.account_id));
        }
        self.code_files.unsaved.dir.clone()
    }

    /// Write what is typed and not saved, at most once a second unless `now`.
    pub(super) fn keep_unsaved_code(&mut self, ctx: Option<&egui::Context>, now: bool) {
        let Some(dir) = self.unsaved_code_dir() else { return };
        // Also while the records of earlier runs are read, which can take long when a file is on a slow
        // drive: what is written now replaces none of them.
        let panels = self.editor_mounts.code_documents.document_panels();
        let any_unsaved = || panels.iter().any(|(_, panel)| is_dirty(panel));
        let Some(is_due) = self.code_files.unsaved.state.is_due(std::time::Instant::now(), now, any_unsaved) else {
            return;
        };
        if let Some(ctx) = ctx {
            ctx.request_repaint_after(KEEP_EVERY);
        }
        if !is_due {
            return;
        }
        for (content_id, panel) in panels {
            let path = panel.file_path();
            let key = key_of(&content_id, &path);
            let open = Open { key: key.clone(), mark: mark(&panel), is_unsaved: is_dirty(&panel) };
            let unsaved = &mut self.code_files.unsaved;
            let workspace_id = match unsaved.state.keep(&open, &self.active_project_id) {
                None => continue,
                Some(Keep::Remove { workspace }) => {
                    unsaved.remove_record(&dir, &workspace, &key);
                    continue;
                }
                Some(Keep::Write { workspace }) => workspace,
            };
            let baseline = self.code_files.baselines.get(&key);
            let record = Unsaved {
                key,
                path,
                workspace_id,
                hash: baseline.and_then(|baseline| baseline.hash),
                bom: baseline.is_some_and(|baseline| baseline.bom),
                mixed_new_lines: baseline.is_some_and(|baseline| baseline.mixed_new_lines),
                crlf: panel.eol() == Eol::Crlf,
                text: String::new(),
                file: std::path::PathBuf::new(),
            };
            unsaved.state.touch(unsaved.keeper.record_file(&dir, &record.workspace_id, &record.key));
            unsaved.keeper.write(&dir, record, panel.buffer());
        }
        if let Some(error) = self.code_files.unsaved.keeper.take_failure() {
            self.code_files.unsaved.state.writing_failed();
            self.quick_switcher_nav_status =
                Some(format!("Could not keep a recovery copy of unsaved code: {error}"));
        }
    }

    /// The tab of a code document was closed: what was not saved is given up.
    pub(super) fn close_code_document(&mut self, key: &str) {
        let still_there = self
            .code_panel_for_key(key)
            .filter(|(_, panel)| is_dirty(panel))
            .map(|(_, panel)| mark(&panel));
        self.code_files.forget(key);
        let unsaved = &mut self.code_files.unsaved;
        if let Some(workspace) = unsaved.state.close(key, still_there) {
            if let Some(dir) = unsaved.dir.clone() {
                unsaved.remove_record(&dir, &workspace, key);
            }
        }
    }

    /// The last typed text is on disk before the app or the account ends; what the person chose not to
    /// save is removed.
    pub(super) fn finish_unsaved_code(&mut self) {
        self.keep_unsaved_code(None, true);
        let given_up: Vec<String> = self
            .unsaved_code()
            .into_iter()
            .filter(|dirty| self.discarded(dirty))
            .map(|dirty| dirty.key)
            .collect();
        let unsaved = &mut self.code_files.unsaved;
        if let Some(dir) = unsaved.dir.clone() {
            for key in given_up {
                // Only a record that this run wrote or put back; a copy of another workspace stays.
                let Some(workspace) = unsaved.state.kept_in(&key) else { continue };
                unsaved.keeper.remove(&dir, workspace, &key);
            }
        }
        if !unsaved.keeper.flush(EXIT_WAIT) {
            tracing::warn!("unsaved code was not written before the time was over");
        }
    }

    /// Read the records of this workspace once and put their text back.
    pub(super) fn restore_unsaved_code(&mut self, ctx: &egui::Context) {
        let found = self.code_files.unsaved.found.lock().unwrap_or_else(|error| error.into_inner()).take();
        if let Some(found) = found {
            self.code_files.unsaved.state.records_read();
            self.put_back_unsaved_code(found, ctx);
        }
        self.show_restored_tabs();
        let workspace = self.active_project_id.clone();
        let signed_in = self.local_account.context().is_some_and(|account| account.is_active());
        if !self.code_files.unsaved.state.wants_records(&workspace)
            || !signed_in
            || !self.workspace_is_open()
        {
            return;
        }
        let (Some(dir), Some(runtime)) = (self.unsaved_code_dir(), self.runtime_handle.clone()) else { return };
        self.code_files.unsaved.state.reads_records(&workspace);
        let cell = Arc::clone(&self.code_files.unsaved.found);
        let wake = ctx.clone();
        runtime.spawn_blocking(move || {
            let found = documents::records_to_restore(&dir, &workspace);
            *cell.lock().unwrap_or_else(|error| error.into_inner()) = Some(found);
            wake.request_repaint();
        });
    }

    fn put_back_unsaved_code(&mut self, found: Found, ctx: &egui::Context) {
        let Some(dir) = self.code_files.unsaved.dir.clone() else { return };
        let mut restored = 0;
        for record in found {
            let unsaved = &self.code_files.unsaved;
            let own_file = unsaved.keeper.record_file(&dir, &record.workspace_id, &record.key);
            if unsaved.state.is_outdated(&record.key, &record.workspace_id, &record.file, &own_file) {
                continue;
            }
            let has_other_text = |content_id: &str| {
                let open = self.code_panel_for_key(content_id);
                open.is_some_and(|(_, panel)| is_dirty(&panel) && panel.buffer().to_string() != record.text)
            };
            let short = documents::short_name(&record.key);
            let (content_id, path) = place_for(&record.key, &record.path, &short, has_other_text);
            let (tab_id, panel) = match self.code_panel_for_key(&content_id) {
                Some(open) => open,
                None => {
                    let panel = self.editor_mounts.code_documents.insert_loaded_document(
                        content_id.clone(),
                        std::path::Path::new(&path),
                        &record.text,
                    );
                    (content_id.clone(), panel)
                }
            };
            panel.set_text(&record.text);
            panel.set_eol(if record.crlf { Eol::Crlf } else { Eol::Lf });
            if !path.is_empty() {
                let baseline = Baseline { hash: record.hash, bom: record.bom, mixed_new_lines: record.mixed_new_lines };
                self.code_files.baselines.set(&content_id, baseline);
                // The next look compares the file with what the text was edited from.
                self.code_files.watch.stamps.remove(&content_id);
            }
            let label = if path.is_empty() {
                "Recovered text".to_owned()
            } else {
                code_path::label(std::path::Path::new(&path))
            };
            let version = panel.buffer_version();
            let unsaved = &mut self.code_files.unsaved;
            let tab = RestoredTab { content_id: tab_id, label, workspace: record.workspace_id.clone() };
            if let Some(before) = unsaved.state.put_back(&content_id, version, tab) {
                unsaved.keeper.remove(&dir, &before, &content_id);
            }
            // Written under this run's name; the record it came from goes once that is on disk.
            unsaved.keeper.write(&dir, Unsaved { key: content_id.clone(), path, ..record.clone() }, panel.buffer());
            restored += 1;
        }
        if restored > 0 {
            self.sync_editor_prefs_to_panel();
            self.quick_switcher_nav_status = Some(format!(
                "Restored unsaved text of {restored} document(s) from before Handshake closed. Save to keep it."
            ));
            ctx.request_repaint();
        }
    }

    /// A restored document has a tab until it is saved or closed, also when the layout arrives later.
    fn show_restored_tabs(&mut self) {
        if self.code_files.unsaved.state.tabs.is_empty() {
            return;
        }
        let mut tabs = std::mem::take(&mut self.code_files.unsaved.state.tabs);
        tabs.retain(|RestoredTab { content_id, label, workspace }| {
            if !workspace.is_empty() && workspace != &self.active_project_id {
                return true;
            }
            let store = &self.editor_mounts.code_documents;
            let panel = store.panel_for_content_id(store.contains(content_id).then_some(content_id.as_str()));
            if !is_dirty(&panel) {
                return false;
            }
            let shown = self.panes.bars.values().any(|bar| {
                bar.tabs.iter().any(|tab| {
                    matches!(tab.pane_type, PaneType::CodeSymbol)
                        && tab.content_id.as_deref().unwrap_or_default() == content_id
                })
            });
            if !shown {
                self.open_code_document_tab_on_origin(None, content_id.clone(), label);
            }
            true
        });
        self.code_files.unsaved.state.tabs = tabs;
    }

    /// Closing Handshake asks about unsaved code. True while a close is held back in this frame.
    pub(super) fn drive_code_quit(&mut self, ctx: &egui::Context) -> bool {
        // What the person already chose to discard is not asked about again while Handshake is closing.
        let mut held = false;
        if ctx.input(|input| input.viewport().close_requested()) {
            let asks = self.unsaved_code().iter().any(|dirty| !self.discarded(dirty));
            held = self.code_files.unsaved.state.hold_close(asks);
        }
        if held {
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            ctx.request_repaint();
        }
        match self.code_files.unsaved.state.quitting() {
            None => {}
            Some(Quit::Asks) => self.ask_about_unsaved_code(ctx),
            Some(Quit::Saves) => self.close_after_saving_code(ctx),
        }
        held
    }

    fn ask_about_unsaved_code(&mut self, ctx: &egui::Context) {
        let dirty: Vec<Dirty> = self.unsaved_code().into_iter().filter(|dirty| !self.discarded(dirty)).collect();
        let message = question(dirty.iter().map(|dirty| match dirty.path.is_empty() {
            true => String::new(),
            false => code_path::label(std::path::Path::new(&dirty.path)),
        }));
        let choice = unsaved_close_dialog(ctx, "Unsaved code", &message, "code-leaving-dialog", "code-leaving");
        let Some(choice) = choice else { return };
        ctx.request_repaint();
        if matches!(choice, UnsavedCloseChoice::Discard) {
            if let Some(why) = Decision::DiscardUnsaved.refused(super::code_explorer_view::by_model(ctx)) {
                self.quick_switcher_nav_status = Some(why.to_owned());
                return;
            }
        }
        match choice {
            UnsavedCloseChoice::Save => {
                self.code_files.unsaved.state.save_first();
                for dirty in dirty {
                    if self.code_saves.note_blocks.bound.contains_key(&dirty.content_id) {
                        self.save_note_block(&dirty.content_id, dirty.panel, ctx);
                    } else if !dirty.path.is_empty() {
                        self.save_code_document(&dirty.content_id, dirty.panel, ctx);
                    }
                }
            }
            UnsavedCloseChoice::Discard => {
                let discarded = dirty.iter().map(|dirty| (dirty.key.clone(), mark(&dirty.panel)));
                self.code_files.unsaved.state.discard(discarded);
                self.close_handshake(ctx);
            }
            UnsavedCloseChoice::Cancel => self.code_files.unsaved.state.stay(),
        }
    }

    fn close_after_saving_code(&mut self, ctx: &egui::Context) {
        let saving = !self.code_saves.are_idle();
        if saving {
            let mut cancel = false;
            egui::Window::new("Saving code").collapsible(false).resizable(false).show(ctx, |ui| {
                ui.label("Saving before Handshake closes.");
                cancel = named_button(ui, true, "Cancel", "code-leaving.cancel").clicked();
            });
            if cancel {
                self.code_files.unsaved.state.stay();
            }
            ctx.request_repaint_after(std::time::Duration::from_millis(100));
            return;
        }
        let not_saved = self.unsaved_code().into_iter().any(|dirty| {
            !self.discarded(&dirty)
                && (!dirty.path.is_empty() || self.code_saves.note_blocks.bound.contains_key(&dirty.content_id))
        });
        if not_saved {
            self.code_files.unsaved.state.stay();
            self.quick_switcher_nav_status =
                Some("Handshake stays open: some code could not be saved. Its text is still there.".to_owned());
        } else {
            self.close_handshake(ctx);
        }
    }

    fn close_handshake(&mut self, ctx: &egui::Context) {
        self.code_files.unsaved.state.close_now();
        ctx.send_viewport_cmd(egui::ViewportCommand::Close);
    }
}
