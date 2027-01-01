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
                .with_authenticated_context(self.local_account.context().cloned());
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
                        self.code_document_saved_versions.insert(content_id, panel.buffer_version());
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

}
