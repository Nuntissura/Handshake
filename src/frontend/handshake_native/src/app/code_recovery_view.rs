//! Unsaved code survives: it is kept beside the account while it is typed, asked about when Handshake
//! closes, and put back into its tab after a crash. The files are handled by `code_documents`.
use super::code_documents::{self as documents, Baseline, Keeper, Unsaved};
use super::code_files_view::{is_dirty, named_button};
use super::*;
use crate::code_editor::Eol;
use std::collections::HashSet;

const KEEP_EVERY: std::time::Duration = std::time::Duration::from_secs(1);
const EXIT_WAIT: std::time::Duration = std::time::Duration::from_secs(5);
/// A version no buffer has: the record of this document has to be written again.
const NOT_ON_DISK: u64 = u64::MAX;
/// The base code pane when it has no file.
const UNTITLED: &str = "untitled:base";

type Found = Vec<Unsaved>;

enum Quit {
    Asking,
    Saving,
}

#[derive(Default)]
pub(super) struct UnsavedCode {
    keeper: Keeper,
    /// The folder of the account whose documents this shell holds.
    dir: Option<std::path::PathBuf>,
    /// Key to the buffer version that is on disk, and the workspace whose record holds it.
    kept: HashMap<String, (u64, String)>,
    /// Versions whose tab the person closed without saving.
    closed: HashMap<String, (u64, u64)>,
    /// Versions the person chose not to save while closing Handshake.
    given_up: HashMap<String, (u64, u64)>,
    last_keep: Option<std::time::Instant>,
    /// Workspaces whose records were read.
    asked: HashSet<String>,
    reading: bool,
    found: Arc<Mutex<Option<Found>>>,
    /// Record files this run wrote or removed since the running read began; the read may hold them.
    touched: HashSet<std::path::PathBuf>,
    /// Restored documents that still have unsaved text: content id, tab label, workspace.
    tabs: Vec<(String, String, String)>,
    quitting: Option<Quit>,
    /// The close that Handshake sends itself after the question.
    close_confirmed: bool,
}

struct Dirty {
    key: String,
    content_id: String,
    path: String,
    panel: Arc<CodeEditorPanel>,
}

/// One state of one document. A file that is opened again is a new panel, whose versions start anew.
fn mark(panel: &CodeEditorPanel) -> (u64, u64) {
    (panel.host_incarnation(), panel.buffer_version_for_test())
}

fn key_of(content_id: &str, path: &str) -> String {
    if !content_id.is_empty() {
        content_id.to_owned()
    } else if path.trim().is_empty() {
        UNTITLED.to_owned()
    } else {
        code_document_key(std::path::Path::new(path))
    }
}

impl HandshakeApp {
    fn unsaved_code(&self) -> Vec<Dirty> {
        let closed = &self.code_files.unsaved.closed;
        self.editor_mounts
            .code_documents
            .document_panels()
            .into_iter()
            .filter(|(_, panel)| is_dirty(panel))
            .filter_map(|(content_id, panel)| {
                let path = panel.file_path();
                let key = key_of(&content_id, &path);
                (closed.get(&key) != Some(&mark(&panel)))
                    .then_some(Dirty { key, content_id, path, panel })
            })
            .collect()
    }

    /// The person already chose to discard exactly this text. It stays discarded, also when the close was
    /// given up afterwards, until it is changed.
    fn discarded(&self, dirty: &Dirty) -> bool {
        self.code_files.unsaved.given_up.get(&dirty.key) == Some(&mark(&dirty.panel))
    }

    /// The recovery folder of the account that signed in to this shell.
    pub(super) fn unsaved_code_dir(&mut self) -> Option<std::path::PathBuf> {
        if self.code_files.unsaved.dir.is_none() {
            self.code_files.unsaved.dir = self
                .local_account
                .context
                .as_ref()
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
        if self.code_files.unsaved.kept.is_empty() && !panels.iter().any(|(_, panel)| is_dirty(panel)) {
            return;
        }
        if let Some(ctx) = ctx {
            ctx.request_repaint_after(KEEP_EVERY);
        }
        if !now && self.code_files.unsaved.last_keep.is_some_and(|last| last.elapsed() < KEEP_EVERY) {
            return;
        }
        self.code_files.unsaved.last_keep = Some(std::time::Instant::now());
        for (content_id, panel) in panels {
            let version = panel.buffer_version_for_test();
            let dirty = is_dirty(&panel);
            if !dirty && self.code_files.unsaved.kept.is_empty() {
                continue;
            }
            let path = panel.file_path();
            let key = key_of(&content_id, &path);
            let unsaved = &mut self.code_files.unsaved;
            if !dirty {
                if let Some((_, workspace)) = unsaved.kept.remove(&key) {
                    unsaved.touched.insert(unsaved.keeper.record_file(&dir, &workspace, &key));
                    unsaved.keeper.remove(&dir, &workspace, &key);
                }
                continue;
            }
            let kept = unsaved.kept.get(&key);
            if kept.is_some_and(|(on_disk, _)| *on_disk == version)
                || [&unsaved.closed, &unsaved.given_up].iter().any(|marks| marks.get(&key) == Some(&mark(&panel)))
            {
                continue;
            }
            // A document keeps the record it has: a change of workspace does not leave a second copy.
            let workspace_id = kept.map_or_else(|| self.active_project_id.clone(), |(_, workspace)| workspace.clone());
            let baseline = self.code_files.baselines.get(&key);
            let record = Unsaved {
                key: key.clone(),
                path,
                workspace_id: workspace_id.clone(),
                hash: baseline.and_then(|baseline| baseline.hash),
                bom: baseline.is_some_and(|baseline| baseline.bom),
                mixed_new_lines: baseline.is_some_and(|baseline| baseline.mixed_new_lines),
                crlf: panel.eol() == Eol::Crlf,
                text: String::new(),
                file: std::path::PathBuf::new(),
            };
            unsaved.touched.insert(unsaved.keeper.record_file(&dir, &record.workspace_id, &record.key));
            unsaved.keeper.write(&dir, record, panel.buffer());
            unsaved.kept.insert(key, (version, workspace_id));
        }
        if let Some(error) = self.code_files.unsaved.keeper.take_failure() {
            // The documents stay known, so that a save or a discard still removes their older records.
            for (version, _) in self.code_files.unsaved.kept.values_mut() {
                *version = NOT_ON_DISK;
            }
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
        if let Some(state) = still_there {
            unsaved.closed.insert(key.to_owned(), state);
        }
        unsaved.tabs.retain(|(content_id, _, _)| content_id != key);
        if let Some((_, workspace)) = unsaved.kept.remove(key) {
            if let Some(dir) = unsaved.dir.clone() {
                unsaved.touched.insert(unsaved.keeper.record_file(&dir, &workspace, key));
                unsaved.keeper.remove(&dir, &workspace, key);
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
                let Some((_, workspace)) = unsaved.kept.get(&key) else { continue };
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
            self.code_files.unsaved.reading = false;
            self.put_back_unsaved_code(found, ctx);
        }
        self.show_restored_tabs();
        let workspace = self.active_project_id.clone();
        let signed_in = self.local_account.context.as_ref().is_some_and(|account| account.is_active());
        if self.code_files.unsaved.reading
            || self.code_files.unsaved.asked.contains(&workspace)
            || !signed_in
            || (self.workspace_activation.required() && !self.workspace_activation_is_admitted())
        {
            return;
        }
        let (Some(dir), Some(runtime)) = (self.unsaved_code_dir(), self.runtime_handle.clone()) else { return };
        self.code_files.unsaved.asked.insert(workspace.clone());
        self.code_files.unsaved.reading = true;
        self.code_files.unsaved.touched.clear();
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
            // Written or removed by this run while the read ran: what was read is older than the tab.
            if self.code_files.unsaved.touched.contains(&record.file) {
                continue;
            }
            // This run wrote this very record and still holds its document.
            let kept = self.code_files.unsaved.kept.get(&record.key);
            if kept.is_some_and(|(_, workspace)| *workspace == record.workspace_id)
                && record.file == self.code_files.unsaved.keeper.record_file(&dir, &record.workspace_id, &record.key)
            {
                continue;
            }
            let mut path = record.path.clone();
            let mut content_id = if path.is_empty() && !record.key.starts_with("recovered:") {
                format!("recovered:{}", documents::short_name(&record.key))
            } else {
                record.key.clone()
            };
            // Text typed since the crash is not overwritten: the record gets a tab of its own.
            let mut number = 1;
            while let Some((_, panel)) = self.code_panel_for_key(&content_id) {
                if !is_dirty(&panel) || panel.buffer().to_string() == record.text {
                    break;
                }
                number += 1;
                path = String::new();
                content_id = format!("recovered:{}-{number}", documents::short_name(&record.key));
            }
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
                code_document_label(std::path::Path::new(&path))
            };
            let version = panel.buffer_version_for_test();
            let unsaved = &mut self.code_files.unsaved;
            // The same text may be kept under another workspace already: one copy stays.
            let before = unsaved.kept.insert(content_id.clone(), (version, record.workspace_id.clone()));
            if let Some((_, before)) = before.filter(|(_, before)| *before != record.workspace_id) {
                unsaved.keeper.remove(&dir, &before, &content_id);
            }
            // Written under this run's name; the record it came from goes once that is on disk.
            unsaved.keeper.write(&dir, Unsaved { key: content_id.clone(), path, ..record.clone() }, panel.buffer());
            unsaved.tabs.push((tab_id, label, record.workspace_id.clone()));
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
        if self.code_files.unsaved.tabs.is_empty() {
            return;
        }
        let mut tabs = std::mem::take(&mut self.code_files.unsaved.tabs);
        tabs.retain(|(content_id, label, workspace)| {
            if !workspace.is_empty() && workspace != &self.active_project_id {
                return true;
            }
            let store = &self.editor_mounts.code_documents;
            let panel = store.panel_for_content_id(store.contains(content_id).then_some(content_id.as_str()));
            if !is_dirty(&panel) {
                return false;
            }
            let shown = self.tab_bar_states.values().any(|bar| {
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
        self.code_files.unsaved.tabs = tabs;
    }

    /// Closing Handshake asks about unsaved code. True while a close is held back in this frame.
    pub(super) fn drive_code_quit(&mut self, ctx: &egui::Context) -> bool {
        let mut held = false;
        // What the person already chose to discard is not asked about again while Handshake is closing.
        if ctx.input(|input| input.viewport().close_requested())
            && !std::mem::take(&mut self.code_files.unsaved.close_confirmed)
            && self.unsaved_code().iter().any(|dirty| !self.discarded(dirty))
        {
            if self.code_files.unsaved.quitting.is_none() {
                self.code_files.unsaved.quitting = Some(Quit::Asking);
            }
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            ctx.request_repaint();
            held = true;
        }
        match self.code_files.unsaved.quitting {
            None => {}
            Some(Quit::Asking) => self.ask_about_unsaved_code(ctx),
            Some(Quit::Saving) => self.close_after_saving_code(ctx),
        }
        held
    }

    fn ask_about_unsaved_code(&mut self, ctx: &egui::Context) {
        let dirty: Vec<Dirty> = self.unsaved_code().into_iter().filter(|dirty| !self.discarded(dirty)).collect();
        let mut names: Vec<String> = dirty
            .iter()
            .map(|dirty| match dirty.path.is_empty() {
                true => "text without a file".to_owned(),
                false => code_document_label(std::path::Path::new(&dirty.path)),
            })
            .collect();
        if names.len() > 5 {
            names.truncate(5);
            names.push("more".to_owned());
        }
        let message = format!(
            "Unsaved code: {}. Save it before Handshake closes? Text without a file is kept and comes back at \
             the next start. Discard loses the unsaved text.",
            names.join(", ")
        );
        let choice = unsaved_close_dialog(ctx, "Unsaved code", &message, "code-leaving-dialog", "code-leaving");
        let Some(choice) = choice else { return };
        ctx.request_repaint();
        if matches!(choice, UnsavedCloseChoice::Discard) && super::code_explorer_view::by_model(ctx) {
            self.quick_switcher_nav_status =
                Some("Only the person at this computer discards unsaved code.".to_owned());
            return;
        }
        match choice {
            UnsavedCloseChoice::Save => {
                self.code_files.unsaved.quitting = Some(Quit::Saving);
                for dirty in dirty {
                    if self.rich_code_block_bindings.contains_key(&dirty.content_id) {
                        self.begin_rich_code_block_save(&dirty.content_id, dirty.panel, ctx);
                    } else if !dirty.path.is_empty() {
                        self.begin_code_document_save(&dirty.content_id, dirty.panel, ctx);
                    }
                }
            }
            UnsavedCloseChoice::Discard => {
                let discarded = dirty.iter().map(|dirty| (dirty.key.clone(), mark(&dirty.panel)));
                self.code_files.unsaved.given_up.extend(discarded);
                self.close_handshake(ctx);
            }
            UnsavedCloseChoice::Cancel => self.code_files.unsaved.quitting = None,
        }
    }

    fn close_after_saving_code(&mut self, ctx: &egui::Context) {
        let saving = !self.code_document_saves_in_flight.is_empty()
            || !self.code_document_saves_queued.is_empty()
            || !self.pending_rich_code_block_saves.is_empty();
        if saving {
            let mut cancel = false;
            egui::Window::new("Saving code").collapsible(false).resizable(false).show(ctx, |ui| {
                ui.label("Saving before Handshake closes.");
                cancel = named_button(ui, true, "Cancel", "code-leaving.cancel").clicked();
            });
            if cancel {
                self.code_files.unsaved.quitting = None;
            }
            ctx.request_repaint_after(std::time::Duration::from_millis(100));
            return;
        }
        let not_saved = self.unsaved_code().into_iter().any(|dirty| {
            !self.discarded(&dirty)
                && (!dirty.path.is_empty() || self.rich_code_block_bindings.contains_key(&dirty.content_id))
        });
        if not_saved {
            self.code_files.unsaved.quitting = None;
            self.quick_switcher_nav_status =
                Some("Handshake stays open: some code could not be saved. Its text is still there.".to_owned());
        } else {
            self.close_handshake(ctx);
        }
    }

    fn close_handshake(&mut self, ctx: &egui::Context) {
        self.code_files.unsaved.quitting = None;
        self.code_files.unsaved.close_confirmed = true;
        ctx.send_viewport_cmd(egui::ViewportCommand::Close);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    /// A shell without a backend that keeps its recovery copies in `recovery`.
    fn shell(recovery: &Path) -> HandshakeApp {
        let mut app = HandshakeApp::with_health(HealthDisplayState::Error("offline".to_owned()));
        app.code_files.unsaved.dir = Some(recovery.to_owned());
        app
    }

    /// The file is open and holds `text`, which is not saved.
    fn typed(app: &mut HandshakeApp, file: &Path, text: &str) -> (String, Arc<CodeEditorPanel>) {
        let key = code_document_key(file);
        let panel = app.editor_mounts.code_documents.insert_loaded_document(key.clone(), file, "");
        panel.set_text(text);
        (key, panel)
    }

    /// One drawn frame of the question about unsaved code, with these input events.
    fn frame(app: &mut HandshakeApp, ctx: &egui::Context, events: Vec<egui::Event>) -> egui::FullOutput {
        let input = egui::RawInput { events, ..Default::default() };
        ctx.run(input, |ctx| app.ask_about_unsaved_code(ctx))
    }

    #[test]
    fn a_model_does_not_discard_unsaved_code() {
        let folder = tempfile::tempdir().unwrap();
        let mut app = shell(folder.path());
        typed(&mut app, &folder.path().join("a.rs"), "typed\n");
        app.code_files.unsaved.quitting = Some(Quit::Asking);
        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        frame(&mut app, &ctx, Vec::new());
        let shown = frame(&mut app, &ctx, Vec::new());
        let nodes = shown.platform_output.accesskit_update.expect("a tree").nodes;
        let (discard, _) = nodes
            .iter()
            .find(|(_, node)| node.author_id() == Some("code-leaving.discard"))
            .expect("the Discard button");
        let click = egui::Event::AccessKitActionRequest(egui::accesskit::ActionRequest {
            action: egui::accesskit::Action::Click,
            target: *discard,
            data: None,
        });

        super::super::code_explorer_view::note_model_acting(&ctx, true);
        frame(&mut app, &ctx, vec![click.clone()]);
        assert!(app.code_files.unsaved.given_up.is_empty());
        assert!(matches!(app.code_files.unsaved.quitting, Some(Quit::Asking)));

        // The same click of the person (a screen reader) does discard.
        super::super::code_explorer_view::note_model_acting(&ctx, false);
        frame(&mut app, &ctx, vec![click]);
        assert_eq!(app.code_files.unsaved.given_up.len(), 1);
    }

    fn written(app: &mut HandshakeApp) {
        app.keep_unsaved_code(None, true);
        assert!(app.code_files.unsaved.keeper.flush(EXIT_WAIT));
    }

    #[test]
    fn after_a_failed_write_a_save_still_removes_the_older_record() {
        let folder = tempfile::tempdir().unwrap();
        let recovery = folder.path().join("recovery");
        let mut app = shell(&recovery);
        let (key, panel) = typed(&mut app, &folder.path().join("a.rs"), "one\n");
        written(&mut app);
        let record = app.code_files.unsaved.keeper.record_file(&recovery, &app.active_project_id, &key);
        assert!(record.is_file());

        // The next write fails: a folder is where its temporary file goes.
        std::fs::create_dir(record.with_extension("tmp")).unwrap();
        panel.set_text("two\n");
        written(&mut app);
        written(&mut app); // learns of the failure

        panel.mark_buffer_version_saved(panel.buffer_version_for_test());
        written(&mut app);
        assert!(!record.exists(), "a saved text must not come back at the next start");
    }

    #[test]
    fn closing_while_old_records_are_read_keeps_them_and_what_was_typed() {
        let folder = tempfile::tempdir().unwrap();
        let recovery = folder.path().join("recovery");
        let mut app = shell(&recovery);
        let file = folder.path().join("a.rs");
        let (key, _) = typed(&mut app, &file, "new\n");
        // An earlier run left a record of this file, and the read of it has not ended (slow drive).
        let earlier = Unsaved {
            key,
            path: file.to_string_lossy().into_owned(),
            workspace_id: app.active_project_id.clone(),
            hash: None,
            bom: false,
            mixed_new_lines: false,
            crlf: false,
            text: "old\n".to_owned(),
            file: std::path::PathBuf::new(),
        };
        std::fs::create_dir_all(&recovery).unwrap();
        std::fs::write(recovery.join("earlier.json"), serde_json::to_vec(&earlier).unwrap()).unwrap();
        app.code_files.unsaved.reading = true;

        app.finish_unsaved_code();

        let found = documents::records_to_restore(&recovery, &app.active_project_id);
        let mut texts: Vec<String> = found.into_iter().map(|record| record.text).collect();
        texts.sort();
        assert_eq!(texts, ["new\n", "old\n"]);
    }
}
