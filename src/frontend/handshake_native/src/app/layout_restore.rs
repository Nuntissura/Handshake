//! The stored window layout around a restart: what its tabs show comes back too, and the last change is
//! stored when the app closes.
//!
//! A tab of the layout only names its content. Files are read again. A note that is gone or may not be read
//! any more loses its tab, before a view of it asks for the text and reports an error.
use super::*;
use std::collections::BTreeSet;
use std::path::PathBuf;

/// How many notes are asked for at the same time.
const NOTE_CHECKS_AT_ONCE: usize = 4;

enum Answer {
    Note { document_id: String, gone: bool },
    File { content_id: String, read: Option<(PathBuf, String)> },
}

#[derive(Default)]
pub(super) struct LayoutRestore {
    /// Notes without an answer yet. Their views wait with loading.
    asked_notes: BTreeSet<String>,
    answers: Arc<Mutex<Vec<Answer>>>,
}

impl LayoutRestore {
    pub(super) fn asks_for_note(&self, document_id: &str) -> bool {
        self.asked_notes.contains(document_id)
    }
}

/// The path of a file tab. Its id is the full path with forward slashes, which Windows does not take
/// behind the `\\?\` that canonical paths start with.
fn path_of_code_tab(content_id: &str) -> PathBuf {
    if let Some(share) = content_id.strip_prefix("//?/unc/") {
        return PathBuf::from(format!("//{share}"));
    }
    PathBuf::from(content_id.strip_prefix("//?/").unwrap_or(content_id))
}

fn read_code_tab(content_id: &str) -> Option<(PathBuf, String)> {
    let path = path_of_code_tab(content_id);
    if !path.is_absolute() {
        return None;
    }
    let path = canonical_or_lexical_code_path(&path);
    let text = std::fs::read_to_string(&path)
        .map_err(|error| tracing::info!(path = %path.display(), %error, "a file of the stored layout was left out"))
        .ok()?;
    Some((path, text))
}

impl HandshakeApp {
    /// Fetch what the tabs of the layout that was just applied show.
    pub(super) fn restore_tab_contents(&mut self) {
        self.layout_restore = LayoutRestore::default();
        let mut shown_notes = Vec::new();
        let mut other_notes = Vec::new();
        let mut files = BTreeSet::new();
        let mut unsaved_notes = Vec::new();
        for bar in self.tab_bar_states.values() {
            for (index, tab) in bar.tabs.iter().enumerate() {
                let Some(id) = tab.content_id.as_deref().filter(|id| !id.is_empty()) else { continue };
                match tab.pane_type {
                    PaneType::CodeSymbol if !self.editor_mounts.code_documents.contains(id) => {
                        files.insert(id.to_owned());
                    }
                    PaneType::LoomWikiPage if self.editor_mounts.rich_documents.contains(id) => {}
                    // A new note without text has nothing on the server.
                    PaneType::LoomWikiPage if crate::editor_pane_factories::is_new_note_id(id) => {
                        unsaved_notes.push(id.to_owned());
                    }
                    PaneType::LoomWikiPage if index == bar.active_index => shown_notes.push(id.to_owned()),
                    PaneType::LoomWikiPage => other_notes.push(id.to_owned()),
                    _ => {}
                }
            }
        }
        for note in unsaved_notes {
            self.leave_out_tabs(&PaneType::LoomWikiPage, &note);
        }
        let Some(runtime) = self.runtime_handle.clone() else { return };
        let wake = self.frame_ctx.clone();
        let deliver = {
            let answers = Arc::clone(&self.layout_restore.answers);
            move |answer| {
                answers.lock().unwrap_or_else(|error| error.into_inner()).push(answer);
                if let Some(wake) = &wake { wake.request_repaint(); }
            }
        };
        if !files.is_empty() {
            let deliver = deliver.clone();
            runtime.spawn_blocking(move || {
                for content_id in files {
                    let read = read_code_tab(&content_id);
                    deliver(Answer::File { content_id, read });
                }
            });
        }
        let turns = Arc::new(tokio::sync::Semaphore::new(NOTE_CHECKS_AT_ONCE));
        for document_id in shown_notes.into_iter().chain(other_notes) {
            if !self.layout_restore.asked_notes.insert(document_id.clone()) {
                continue;
            }
            let client = backend_client::RichDocClient::new(self.rich_doc_base_url.clone(), runtime.clone())
                .with_authenticated_context(self.local_account.context.clone());
            let (turns, deliver) = (Arc::clone(&turns), deliver.clone());
            runtime.spawn(async move {
                let _turn = turns.acquire().await;
                let gone = client.document_is_gone(&document_id).await;
                deliver(Answer::Note { document_id, gone });
            });
        }
    }

    /// Take in what came back. The tabs keep their order, and no tab or caret moves.
    pub(super) fn poll_restored_tab_contents(&mut self) {
        let answers = std::mem::take(
            &mut *self.layout_restore.answers.lock().unwrap_or_else(|error| error.into_inner()),
        );
        for answer in answers {
            match answer {
                Answer::Note { document_id, gone } => {
                    self.layout_restore.asked_notes.remove(&document_id);
                    if gone {
                        self.leave_out_tabs(&PaneType::LoomWikiPage, &document_id);
                    }
                }
                Answer::File { content_id, read: Some((path, text)) } => {
                    let documents = Arc::clone(&self.editor_mounts.code_documents);
                    let has_tab = self.tab_bar_states.values().flat_map(|bar| &bar.tabs).any(|tab| {
                        tab.pane_type == PaneType::CodeSymbol && tab.content_id.as_deref() == Some(content_id.as_str())
                    });
                    if has_tab && !documents.contains(&content_id) {
                        let panel = documents.insert_loaded_document(content_id.clone(), &path, &text);
                        self.code_document_saved_versions.insert(content_id, panel.buffer_version_for_test());
                        self.sync_editor_prefs_to_panel();
                    }
                }
                Answer::File { content_id, read: None } => {
                    if !self.editor_mounts.code_documents.contains(&content_id) {
                        self.leave_out_tabs(&PaneType::CodeSymbol, &content_id);
                    }
                }
            }
        }
    }

    fn leave_out_tabs(&mut self, pane_type: &PaneType, content_id: &str) {
        let panes: Vec<PaneId> = self.tab_bar_states.keys().cloned().collect();
        for pane in panes {
            while let Some(index) = self.tab_bar_states.get_mut(&pane).and_then(|bar| {
                let index = bar.tabs.iter().position(|tab| {
                    tab.pane_type == *pane_type && tab.content_id.as_deref() == Some(content_id)
                })?;
                bar.tabs[index].pinned = false;
                Some(index)
            }) {
                if !self.close_tab_now(pane.clone(), index) {
                    break;
                }
            }
        }
    }

    /// The one line about a layout that could not be stored. It stays until a save succeeds.
    pub(super) fn layout_save_status_segment(&mut self, ui: &mut egui::Ui) {
        // A save that is under way holds the manager; the line of the last frame stays until it is done.
        if let Ok(manager) = self.layout_manager.try_lock() {
            self.layout_save_failed = manager.last_save_failed();
        }
        // Without a server the bar says so already.
        if !self.layout_save_failed || self.backend_down {
            return;
        }
        let text = "The window layout could not be saved. The last changes may be missing after a restart.";
        let color = self.current_theme.palette().text_subtle;
        let response = ui.add(egui::Label::new(egui::RichText::new(text).color(color)));
        ui.ctx().accesskit_node_builder(response.id, |node| {
            node.set_role(egui::accesskit::Role::Status);
            node.set_author_id("layout.save-failed".to_owned());
            node.set_label(text.to_owned());
        });
    }

    /// Store a change that the debounced save has not stored yet. The wait is bounded.
    pub(super) fn store_layout_before_exit(&mut self) {
        // Before the stored layout is here, the window shows the default, which must not replace it.
        let loaded = self.loaded_project_id.as_deref() == Some(self.active_project_id.as_str())
            && !self.layout_load_ownership.is_in_flight()
            && self.layout_load_cell.lock().unwrap_or_else(|error| error.into_inner()).is_none();
        if !loaded || (self.workspace_activation.required() && !self.workspace_activation_is_admitted()) {
            return;
        }
        // A note that got its document just now is stored under that document.
        if let Some(ctx) = self.frame_ctx.clone() {
            self.drive_new_note_saves(&ctx);
        }
        let snapshot = self.capture_layout_snapshot();
        let announced = self.layout_dirty_signal;
        let changed = self.last_seen_layout.observe(snapshot.to_layout_state(), announced, || true);
        let manager = Arc::clone(&self.layout_manager);
        ACTIVE_LAYOUT_WORKERS.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        self.layout_workers.push(std::thread::spawn(move || {
            let _active_guard = ActiveLayoutWorkerGuard;
            let mut manager = manager.lock().unwrap_or_else(|error| error.into_inner());
            if changed || manager.is_dirty() {
                manager.save_once(&snapshot);
            }
        }));
        let unfinished = self.settle_layout_workers_with_timeout(UNSAVED_TEXT_WAIT);
        if unfinished > 0 {
            tracing::warn!("the last window layout was not stored before the app ended");
        }
    }
}
