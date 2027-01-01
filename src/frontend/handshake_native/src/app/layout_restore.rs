//! The stored window layout around a restart: what its tabs show comes back too, and the last change is
//! stored when the app closes.
//!
//! A tab of the layout only names its content. Files are read again. A file whose drive is not there has no
//! tab now, but stays in the stored layout and is asked for again at the next start. A note that is gone or may not be read
//! any more loses its tab, before a view of it asks for the text and reports an error.
use handshake_code_editor_files::DiskText;
use super::*;
use std::collections::BTreeSet;
use std::path::PathBuf;

/// How many notes are asked for at the same time.
const NOTE_CHECKS_AT_ONCE: usize = 4;

enum Answer {
    Note { document_id: String, gone: bool },
    File { content_id: String, read: Result<(PathBuf, DiskText), FileNotRead> },
}

#[derive(PartialEq)]
enum FileNotRead {
    Gone,
    /// The file may still be there.
    NotNow,
}

/// How long a load without an answer waits for the next try.
const LOAD_RETRY_DELAY: std::time::Duration = std::time::Duration::from_secs(5);

/// The wait for the stored layout of the open workspace. Until the backend has said what is stored, nothing
/// is saved, because that would replace it.
#[derive(Default)]
pub(super) struct StoredLayoutWait {
    waiting: bool,
    /// Set after a load without an answer.
    next_try: Option<std::time::Instant>,
    /// Whether a change is somebody's: there was input, or the window has settled since the first try.
    in_use: bool,
    /// Somebody changed the window.
    changed: bool,
}

impl StoredLayoutWait {
    pub(super) fn begin(&mut self, first_try: bool) {
        if first_try {
            *self = Self { waiting: true, ..Self::default() };
        }
        self.next_try = None;
    }

    pub(super) fn is_open(&self) -> bool {
        self.waiting
    }
}

#[derive(Default)]
pub(super) struct LayoutRestore {
    /// Notes without an answer yet. Their views wait with loading.
    asked_notes: BTreeSet<String>,
    answers: Arc<Mutex<Vec<Answer>>>,
    /// File tabs of the stored layout that could not be read now, with their pane.
    unread_files: Vec<(PaneId, TabState)>,
}

impl LayoutRestore {
    pub(super) fn asks_for_note(&self, document_id: &str) -> bool {
        self.asked_notes.contains(document_id)
    }

    pub(super) fn forget_unread_files(&mut self) {
        self.unread_files.clear();
    }

    /// Put the files that could not be read back into the layout that is stored, behind the open tabs.
    pub(super) fn keep_unread_files(&self, tab_bars: &mut std::collections::BTreeMap<PaneId, TabBarState>) {
        for (pane, tab) in &self.unread_files {
            if let Some(bar) = tab_bars.get_mut(pane) {
                let front = bar.active_index;
                if !bar.tabs.iter().any(|open| open.content_id == tab.content_id) {
                    bar.tabs.push(tab.clone());
                    bar.active_index = front;
                }
            }
        }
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

fn read_code_tab(content_id: &str) -> Result<(PathBuf, DiskText), FileNotRead> {
    let path = path_of_code_tab(content_id);
    if !path.is_absolute() {
        return Err(FileNotRead::Gone);
    }
    // Windows calls a file on a missing drive "not found" as well.
    let drive_is_there = path.ancestors().last().is_some_and(|root| root.exists());
    let path = canonical_or_lexical_code_path(&path);
    // Read like any opened file: its form is kept, and a save checks the file first.
    match handshake_code_editor_files::read_text_file(&path) {
        Ok(disk) => Ok((path, disk)),
        Err(error) => {
            tracing::info!(path = %path.display(), %error, "a file of the stored layout was left out");
            let not_found = std::fs::metadata(&path)
                .is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound);
            Err(if drive_is_there && not_found {
                FileNotRead::Gone
            } else {
                FileNotRead::NotNow
            })
        }
    }
}

fn save_waiting_change(manager: &mut LayoutPersistenceManager, snapshot: &LayoutSnapshot, changed: bool) {
    if changed {
        manager.mark_dirty(std::time::Instant::now());
    }
    if manager.is_dirty() {
        manager.save_once(snapshot);
    }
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
        // Without an open workspace the backend refuses every note.
        let may_read = !self.workspace_activation.required() || self.workspace_activation_is_admitted();
        // A file that was opened after all is an ordinary tab again.
        let documents = Arc::clone(&self.editor_mounts.code_documents);
        self.layout_restore.unread_files.retain(|(_, tab)| {
            !tab.content_id.as_deref().is_some_and(|id| documents.contains(id))
        });
        for answer in answers {
            match answer {
                Answer::Note { document_id, gone } => {
                    self.layout_restore.asked_notes.remove(&document_id);
                    if gone && may_read {
                        self.leave_out_tabs(&PaneType::LoomWikiPage, &document_id);
                    }
                }
                Answer::File { content_id, read: Ok((path, disk)) } => {
                    let documents = Arc::clone(&self.editor_mounts.code_documents);
                    let has_tab = self.tab_bar_states.values().flat_map(|bar| &bar.tabs).any(|tab| {
                        tab.pane_type == PaneType::CodeSymbol && tab.content_id.as_deref() == Some(content_id.as_str())
                    });
                    if has_tab && !documents.contains(&content_id) {
                        let panel = documents.insert_loaded_document(content_id.clone(), &path, &disk.text);
                        self.code_files.forget(&content_id);
                        self.code_files.baselines.set(&content_id, disk.form);
                        self.code_document_saved_versions.insert(content_id, panel.buffer_version_for_test());
                        self.sync_editor_prefs_to_panel();
                    }
                }
                Answer::File { content_id, read: Err(reason) } => {
                    if !self.editor_mounts.code_documents.contains(&content_id) {
                        if reason == FileNotRead::NotNow {
                            for (pane, bar) in &self.tab_bar_states {
                                self.layout_restore.unread_files.extend(bar.tabs.iter()
                                    .filter(|tab| tab.pane_type == PaneType::CodeSymbol
                                        && tab.content_id.as_deref() == Some(content_id.as_str()))
                                    .map(|tab| (pane.clone(), TabState { pinned: false, ..tab.clone() })));
                            }
                        }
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

    /// Whether the load that got no answer is to be tried again now.
    pub(super) fn stored_layout_is_asked_again(&self, now: std::time::Instant) -> bool {
        self.stored_layout.next_try.is_some_and(|at| now >= at)
            && !self.backend_down
            && (!self.workspace_activation.required() || self.workspace_activation_is_admitted())
    }

    /// Notice a change of the window before the stored layout is known.
    pub(super) fn note_change_before_stored_layout(&mut self) {
        self.stored_layout.in_use |= self.frame_ctx.as_ref().is_some_and(|ctx| {
            ctx.input(|input| input.events.iter().any(|event| matches!(event,
                egui::Event::Key { .. } | egui::Event::Text(_) | egui::Event::Paste(_) | egui::Event::Cut
                | egui::Event::PointerButton { .. } | egui::Event::AccessKitActionRequest(_))))
        });
        let layout = self.capture_layout_snapshot().to_layout_state();
        let edited = self.last_seen_layout.observe(layout, self.layout_dirty_signal, || true);
        self.layout_dirty_signal = false;
        self.stored_layout.changed |= edited && self.stored_layout.in_use;
    }

    /// A load has ended. Returns whether somebody changed the window meanwhile.
    pub(super) fn settle_stored_layout(&mut self, answered: bool) -> bool {
        self.note_change_before_stored_layout();
        let changed = self.stored_layout.changed;
        if answered {
            self.stored_layout = StoredLayoutWait::default();
            return changed;
        }
        self.stored_layout.next_try = Some(std::time::Instant::now() + LOAD_RETRY_DELAY);
        self.stored_layout.in_use = true;
        if let Some(ctx) = &self.frame_ctx {
            ctx.request_repaint_after(LOAD_RETRY_DELAY);
        }
        changed
    }

    /// The tabs that would be lost with the window: those with content, and the start note with unsaved text.
    /// The tab in front of its pane comes last.
    pub(super) fn tabs_with_content(&self) -> Vec<(PaneId, TabState)> {
        let mut tabs = Vec::new();
        for (pane, bar) in &self.tab_bar_states {
            let (front, behind): (Vec<_>, Vec<_>) =
                bar.tabs.iter().enumerate().partition(|(index, _)| *index == bar.active_index);
            tabs.extend(behind.into_iter().chain(front).map(|(_, tab)| tab).filter(|tab| {
                tab.content_id.as_deref().is_some_and(|id| !id.is_empty()) || self.is_unsaved_start_note(tab)
            }).map(|tab| (pane.clone(), tab.clone())));
        }
        tabs
    }

    /// Open the tabs again that were open before the stored layout replaced the window. Returns whether there
    /// were any.
    pub(super) fn open_tabs_again(&mut self, tabs: Vec<(PaneId, TabState)>, active_pane: Option<PaneId>) -> bool {
        let any = !tabs.is_empty();
        for (pane, tab) in tabs {
            let pane = if self.tab_bar_states.contains_key(&pane) {
                pane
            } else if let Some(other) = self.active_pane.clone().filter(|pane| self.tab_bar_states.contains_key(pane)) {
                other
            } else if let Some(other) = self.tab_bar_states.keys().min().cloned() {
                other
            } else {
                continue;
            };
            if let Some(bar) = self.tab_bar_states.get_mut(&pane) {
                bar.insert_tab(tab);
            }
            if active_pane.as_ref() == Some(&pane) {
                self.active_pane = Some(pane);
            }
        }
        any
    }

    /// Store the waiting change of the open workspace. The backend takes it only until another one opens.
    pub(super) fn send_waiting_layout(&mut self, runtime: &tokio::runtime::Handle) -> Option<tokio::task::JoinHandle<()>> {
        if self.stored_layout.is_open()
            || self.loaded_project_id.as_deref() != Some(self.active_project_id.as_str())
            || !self.workspace_activation_is_admitted()
        {
            return None;
        }
        let snapshot = self.capture_layout_snapshot();
        let changed = self.last_seen_layout.observe(snapshot.to_layout_state(), self.layout_dirty_signal, || true);
        self.layout_dirty_signal = false;
        let manager = Arc::clone(&self.layout_manager);
        Some(runtime.spawn_blocking(move || {
            save_waiting_change(&mut manager.lock().unwrap_or_else(|error| error.into_inner()), &snapshot, changed);
        }))
    }

    /// The one line about a layout that could not be loaded or stored. It stays until that succeeds.
    pub(super) fn layout_save_status_segment(&mut self, ui: &mut egui::Ui) {
        // A save that is under way holds the manager; the line of the last frame stays until it is done.
        if let Ok(manager) = self.layout_manager.try_lock() {
            self.layout_save_failed = manager.last_save_failed();
        }
        // Without a server the bar says so already.
        if self.backend_down {
            return;
        }
        let text = if self.stored_layout.next_try.is_some() {
            "The saved window layout could not be loaded. Handshake tries again, and saves no changes of the window until then."
        } else if self.layout_save_failed {
            "The window layout could not be saved. The last changes may be missing after a restart."
        } else {
            return;
        };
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
            && !self.stored_layout.is_open();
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
            save_waiting_change(&mut manager.lock().unwrap_or_else(|error| error.into_inner()), &snapshot, changed);
        }));
        let unfinished = self.settle_layout_workers_with_timeout(UNSAVED_TEXT_WAIT);
        if unfinished > 0 {
            tracing::warn!("the last window layout was not stored before the app ended");
        }
    }
}
