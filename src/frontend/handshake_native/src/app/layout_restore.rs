//! The stored window layout around a restart: what its tabs show comes back too, and the last change is
//! stored when the app closes.
//!
//! A tab of the layout only names its content. Files are read again. A file whose drive is not there has no
//! tab now, but stays in the stored layout and is asked for again at the next start. A note that is gone or may not be read
//! any more loses its tab, before a view of it asks for the text and reports an error.
use handshake_app_state_document_lifecycle::code_path;
use handshake_code_editor_files::DiskText;
use super::*;
use handshake_app_state_navigation::restore::Restore;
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
    pub(super) state: Restore,
    answers: Arc<Mutex<Vec<Answer>>>,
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
    let path = code_path::canonical(&path);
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
        let (files, notes) = (&self.editor_mounts.code_documents, &self.editor_mounts.rich_documents);
        let wanted = self.panes.wanted(
            |id| files.contains(id),
            |id| notes.contains(id),
            crate::editor_pane_factories::is_new_note_id,
        );
        for note in wanted.new_notes {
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
        if !wanted.files.is_empty() {
            let deliver = deliver.clone();
            runtime.spawn_blocking(move || {
                for content_id in wanted.files {
                    let read = read_code_tab(&content_id);
                    deliver(Answer::File { content_id, read });
                }
            });
        }
        let turns = Arc::new(tokio::sync::Semaphore::new(NOTE_CHECKS_AT_ONCE));
        for document_id in wanted.notes {
            if !self.layout_restore.state.ask_for_note(&document_id) {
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
        let may_read = self.workspace_is_open();
        let documents = Arc::clone(&self.editor_mounts.code_documents);
        self.layout_restore.state.forget_open_files(|id| documents.contains(id));
        for answer in answers {
            match answer {
                Answer::Note { document_id, gone } => {
                    self.layout_restore.state.note_answered(&document_id);
                    if gone && may_read {
                        self.leave_out_tabs(&PaneType::LoomWikiPage, &document_id);
                    }
                }
                Answer::File { content_id, read: Ok((path, disk)) } => {
                    let documents = Arc::clone(&self.editor_mounts.code_documents);
                    let has_tab = self.panes.find(|tab| tab.shows(&PaneType::CodeSymbol, &content_id)).is_some();
                    if has_tab && !documents.contains(&content_id) {
                        documents.insert_loaded_document(content_id.clone(), &path, &disk.text);
                        self.code_files.forget(&content_id);
                        self.code_files.baselines.set(&content_id, disk.form);
                        self.sync_editor_prefs_to_panel();
                    }
                }
                Answer::File { content_id, read: Err(reason) } => {
                    if !self.editor_mounts.code_documents.contains(&content_id) {
                        if reason == FileNotRead::NotNow {
                            self.layout_restore.state.file_not_read(&self.panes, &content_id);
                        }
                        self.leave_out_tabs(&PaneType::CodeSymbol, &content_id);
                    }
                }
            }
        }
    }

    fn leave_out_tabs(&mut self, pane_type: &PaneType, content_id: &str) {
        let panes: Vec<PaneId> = self.panes.bars.keys().cloned().collect();
        for pane in panes {
            while let Some(index) = self.panes.bars.get_mut(&pane).and_then(|bar| {
                let index = bar.tabs.iter().position(|tab| tab.shows(pane_type, content_id))?;
                bar.tabs[index].pinned = false;
                Some(index)
            }) {
                if !self.close_tab_now(pane.clone(), index) {
                    break;
                }
            }
        }
    }

    pub(super) fn tabs_with_content(&self) -> Vec<(PaneId, TabState)> {
        self.panes.tabs_with_content(|tab| self.is_unsaved_start_note(tab))
    }
}
