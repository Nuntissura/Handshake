//! Notes that have no document on the server yet: the start note and every note of New Document.
//!
//! The first save creates the document. From then on the tab shows that document, with its text, undo and
//! caret unchanged, and is saved like every other note.
use super::*;
use std::sync::mpsc;

use handshake_app_state_document_lifecycle::new_notes::{CloseChoice, Leave, LeaveChoice, NewNotes, Running};
pub(super) use handshake_app_state_document_lifecycle::new_notes::Leaving;
use handshake_code_editor_files::Decision;
use crate::editor_pane_factories::{is_new_note_id, new_note_id};
use crate::rich_editor::document_model::doc_json::to_content_json_value;
use crate::rich_editor::document_owner::EditorSaveContext;
use crate::rich_editor::save::first_save::{self, FirstSave, FirstSaveContent, FirstSaveError};

/// One try to create the document of a note, and the state of the note it was made from.
#[derive(Clone)]
struct Try {
    content: FirstSaveContent,
    saved: EditorSaveContext,
    account: Option<Arc<crate::local_account::AuthenticatedContext>>,
}

/// The document as stored, and whether it is the one of the earlier try.
type Created = (serde_json::Value, bool);
/// The note, the number of its save, and the answer.
type Answer = (String, u64, Result<Created, FirstSaveError>);

/// The start note has the id `""`.
pub(super) struct NewNotesHost {
    state: NewNotes<Try>,
    sender: mpsc::Sender<Answer>,
    answers: mpsc::Receiver<Answer>,
    tasks: Vec<tokio::task::JoinHandle<()>>,
    /// The empty note whose Save the status line answered, and what the person looked at then.
    nothing_to_save: Option<(String, ShownPlace)>,
    /// The start note was closed with text that is being stored: the status line says when it is a document.
    storing_closed_start_note: bool,
}

impl Default for NewNotesHost {
    fn default() -> Self {
        let (sender, answers) = mpsc::channel();
        Self {
            state: NewNotes::default(), sender, answers, tasks: Vec::new(),
            nothing_to_save: None, storing_closed_start_note: false,
        }
    }
}

/// The active pane and what its active tab shows.
type ShownPlace = (Option<PaneId>, Option<(PaneType, Option<String>)>);

const NOTHING_TO_SAVE: &str = "This note is empty, so there is nothing to save yet.";
const CLOSED_START_NOTE_NOT_SAVED: &str =
    "The note you closed was not saved, but its text is kept: View > Open Rich Note brings it back.";

impl NewNotesHost {
    pub(super) fn clear(&mut self) {
        self.state.clear();
        self.tasks.clear();
        self.storing_closed_start_note = false;
    }

    pub(super) fn holds_a_close(&self) -> bool {
        self.state.holds_a_close()
    }
}

fn leaving_dialog(ctx: &egui::Context, message: &str, can_try_again: bool) -> Option<LeaveChoice> {
    let mut choice = None;
    let id = egui::Id::new("new-note-leaving-dialog");
    crate::app::centred(ctx, egui::Window::new("Unsaved notes")).id(id).collapsible(false).resizable(false).show(ctx, |ui| {
        ui.ctx().accesskit_node_builder(id, |node| {
            node.set_role(egui::accesskit::Role::Dialog);
            node.set_author_id("new-note.leaving.dialog".to_owned());
            node.set_value(message.to_owned());
        });
        ui.label(message);
        ui.horizontal(|ui| {
            for (enabled, label, name, answer) in [
                (can_try_again, "Try again", "retry", LeaveChoice::Again),
                (true, "Leave without saving", "discard", LeaveChoice::GiveUp),
                (true, "Stay", "stay", LeaveChoice::Stay),
            ] {
                let button = ui.add_enabled(enabled, egui::Button::new(label));
                ui.ctx().accesskit_node_builder(button.id, |node| {
                    node.set_role(egui::accesskit::Role::Button);
                    node.set_author_id(format!("new-note.leaving.{name}"));
                });
                if button.clicked() {
                    choice = Some(answer);
                }
            }
        });
    });
    choice
}

fn shows_note(tab: &TabState, note_id: &str) -> bool {
    tab.pane_type == PaneType::LoomWikiPage && tab.content_id.as_deref().unwrap_or_default() == note_id
}

impl HandshakeApp {
    /// New Document: one more empty note, with the caret in it.
    pub(super) fn open_new_note(&mut self) -> bool {
        let note_id = new_note_id();
        if !self.open_content_on_active_pane(PaneType::LoomWikiPage, Some(note_id.clone())) {
            return false;
        }
        if let Some(pane) = &self.panes.active {
            let state = self.editor_mounts.rich_documents.state_for_view(Some(&note_id), pane.as_ref());
            state.lock().unwrap_or_else(|error| error.into_inner()).request_editor_focus();
        }
        true
    }

    /// Ask for the first save of the active note. `false` without a runtime to save on.
    pub(super) fn request_first_save(&mut self, view: Option<RichDocumentViewKey>) -> bool {
        let Some(runtime) = self.runtime_handle.as_ref() else {
            tracing::debug!("editor Save: no runtime bound; the new note cannot be created");
            return false;
        };
        let workspace: &str = if self.active_project_id.is_empty() { DEFAULT_PROJECT_ID } else { &self.active_project_id };
        let state = self.rich_state_of(view);
        let mut state = state.lock().unwrap_or_else(|error| error.into_inner());
        if state.has_save_context() {
            return state.request_save_for_host();
        }
        let owner = state.document_owner();
        if !owner.is_new_document()
            && owner
                .bind_context(workspace, "", &self.rich_doc_base_url, Some(runtime), self.local_account.context().cloned())
                .is_err()
        {
            return false;
        }
        state.request_save_for_host()
    }

    fn new_note_states(&self, note_id: &str) -> Vec<Arc<Mutex<RichEditorState>>> {
        let notes = self.editor_mounts.rich_documents.new_notes();
        notes.into_iter().filter(|(id, _)| id == note_id).map(|(_, state)| state).collect()
    }

    fn set_first_save(&self, note_id: &str, first_save: FirstSave) {
        for state in self.new_note_states(note_id) {
            state.lock().unwrap_or_else(|error| error.into_inner()).first_save = first_save.clone();
        }
    }

    /// Whether the note holds text at all, also when its account session has ended.
    fn new_note_holds_text(&self, note_id: &str) -> bool {
        self.new_note_states(note_id).first().is_some_and(|state| {
            let owner = state.lock().unwrap_or_else(|error| error.into_inner()).document_owner();
            owner.with_save_gate(|gate| first_save::holds_text(gate.document()))
        })
    }

    /// Whether closing the note loses text.
    fn new_note_has_unsaved_text(&self, note_id: &str) -> bool {
        self.new_note_holds_text(note_id) && self.new_note_states(note_id).first().is_some_and(|state| {
            state.lock().unwrap_or_else(|error| error.into_inner()).document_owner().is_dirty()
        })
    }

    fn new_notes_with_unsaved_text(&self) -> Vec<String> {
        let ids: std::collections::BTreeSet<String> =
            self.editor_mounts.rich_documents.new_notes().into_iter().map(|(id, _)| id).collect();
        ids.into_iter().filter(|id| self.new_note_has_unsaved_text(id)).collect()
    }

    /// Send the first save of a note, one at a time.
    fn send_first_save(&mut self, note_id: &str) {
        let states = self.new_note_states(note_id);
        let Some(owner) = states.first()
            .map(|state| state.lock().unwrap_or_else(|error| error.into_inner()).document_owner())
        else {
            return;
        };
        if !self.new_notes.state.is_saving(note_id) {
            let read = owner.with_save_gate(|gate| {
                let document = gate.document();
                gate.current_context().map(|saved| (first_save::title_of(document), to_content_json_value(document), saved))
            });
            let (Some((title, content_json, saved)), Some(runtime)) = (read, self.runtime_handle.clone()) else {
                self.set_first_save(note_id, FirstSave::Failed(
                    "This note cannot be saved now: its account session has ended. The text is still here.".to_owned(),
                ));
                return;
            };
            let account = self.local_account.context().cloned();
            let content = FirstSaveContent {
                workspace_id: self.active_project_id.clone(),
                title,
                content_json,
                known_documents: self.left_rail.project_tree.documents().iter()
                    .map(|document| document.id.clone()).collect(),
            };
            let run = self.new_notes.state.start(note_id, Try { content, saved, account: account.clone() });
            let client = crate::backend::knowledge_documents::KnowledgeDocumentsClient::with_base_url(
                self.rich_doc_base_url.clone(),
            ).with_optional_authenticated_context(account.clone());
            let headers = crate::backend::knowledge_documents::HskDocumentHeaders::for_operator(
                crate::rich_editor::save::save_manager::new_session_run_id(), "new-note",
            );
            let request = first_save::create(
                client, headers, account.is_some(), run.sent.content, run.earlier.map(|earlier| earlier.content),
            );
            let (sender, wake, note) = (self.new_notes.sender.clone(), self.frame_ctx.clone(), note_id.to_owned());
            self.new_notes.tasks.retain(|task| !task.is_finished());
            self.new_notes.tasks.push(runtime.spawn(async move {
                let result = request.await;
                let _ = sender.send((note, run.id, result));
                if let Some(wake) = wake { wake.request_repaint(); }
            }));
        }
        self.set_first_save(note_id, FirstSave::Sending);
    }

    /// The last chance to store new notes when the app ends without asking first. The tasks end with the
    /// answers.
    pub(super) fn send_unsaved_new_notes(&mut self) -> Vec<tokio::task::JoinHandle<()>> {
        if !self.new_notes.state.gives_up_text() && self.local_account.context().is_some_and(|account| account.is_active()) {
            self.send_first_saves(&self.new_notes_with_unsaved_text());
        }
        std::mem::take(&mut self.new_notes.tasks)
    }

    fn send_first_saves(&mut self, notes: &[String]) {
        for note_id in notes {
            self.send_first_save(note_id);
        }
    }

    /// `true` when leaving has to wait, because a new note has text that is stored nowhere. Its document is
    /// created now; [`Self::drive_leaving`] goes on when that is done, or asks the person when it fails.
    pub(super) fn hold_leaving(&mut self, to: Leaving) -> bool {
        let unsaved = self.new_notes_with_unsaved_text();
        let waits = self.new_notes.state.hold_leaving(to, &unsaved);
        if waits {
            self.send_first_saves(&unsaved);
        }
        waits
    }

    /// Go on leaving once every new note is stored. Until then a window says what is going on.
    pub(super) fn drive_leaving(&mut self, ctx: &egui::Context) {
        if self.capturing_snapshot {
            return;
        }
        self.drive_new_note_saves(ctx);
        if ctx.input(|input| input.viewport().close_requested()) && self.hold_leaving(Leaving::App) {
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
        }
        if !self.new_notes.state.is_leaving() {
            return;
        }
        let unsaved = self.new_notes_with_unsaved_text();
        let problem = unsaved.iter().find_map(|note_id| {
            let state = self.new_note_states(note_id).into_iter().next()?;
            let state = state.lock().unwrap_or_else(|error| error.into_inner());
            match &state.first_save {
                FirstSave::Failed(message) => Some(message.clone()),
                _ => None,
            }
        });
        match self.new_notes.state.leave(&unsaved, problem.as_deref()) {
            None => {}
            Some(Leave::Waits { message, can_try_again }) => {
                let Some(choice) = leaving_dialog(ctx, &message, can_try_again) else { return };
                self.new_notes.state.choose_leave(choice);
                if choice == LeaveChoice::Again {
                    self.send_first_saves(&unsaved);
                }
                ctx.request_repaint();
            }
            Some(Leave::Go(leaving)) => {
                match leaving {
                    Leaving::App => ctx.send_viewport_cmd(egui::ViewportCommand::Close),
                    Leaving::Workspace(workspace) => {
                        self.open_workspace(&workspace);
                        self.new_notes.state.left();
                    }
                }
                ctx.request_repaint();
            }
        }
    }

    fn shown_place(&self) -> ShownPlace {
        let tab = self.panes.active.as_ref().and_then(|pane| self.panes.bars.get(pane)?.active());
        (self.panes.active.clone(), tab.map(|tab| (tab.pane_type.clone(), tab.content_id.clone())))
    }

    /// "Nothing to save" is over once that note holds text or the person goes elsewhere.
    fn drop_stale_nothing_to_save(&mut self) {
        let Some((note_id, place)) = self.new_notes.nothing_to_save.as_ref() else { return };
        if *place == self.shown_place() && !self.new_note_holds_text(note_id) {
            return;
        }
        self.new_notes.nothing_to_save = None;
        if self.quick_switcher_nav_status.as_deref() == Some(NOTHING_TO_SAVE) {
            self.quick_switcher_nav_status = None;
        }
    }

    /// Send the first saves that were asked for and take in the answers.
    pub(super) fn drive_new_note_saves(&mut self, ctx: &egui::Context) {
        if self.capturing_snapshot {
            return;
        }
        self.drop_stale_nothing_to_save();
        for (note_id, state) in self.editor_mounts.rich_documents.new_notes() {
            let asked = state.lock().unwrap_or_else(|error| error.into_inner()).first_save == FirstSave::Requested;
            if asked && self.new_note_holds_text(&note_id) {
                self.send_first_save(&note_id);
            } else if asked {
                self.set_first_save(&note_id, FirstSave::Idle);
                self.quick_switcher_nav_status = Some(NOTHING_TO_SAVE.to_owned());
                self.new_notes.nothing_to_save = Some((note_id, self.shown_place()));
            }
        }
        let answers: Vec<Answer> = self.new_notes.answers.try_iter().collect();
        for (note_id, id, result) in answers {
            if let Some(run) = self.new_notes.state.answered(&note_id, id) {
                self.finish_first_save(ctx, &note_id, run, result);
                ctx.request_repaint();
            }
        }
    }

    fn finish_first_save(
        &mut self,
        ctx: &egui::Context,
        note_id: &str,
        running: Running<Try>,
        result: Result<Created, FirstSaveError>,
    ) {
        let same_account = match (&running.sent.account, self.local_account.context()) {
            (Some(sent), Some(now)) => Arc::ptr_eq(sent, now),
            (None, None) => true,
            _ => false,
        };
        let closing = self.new_notes.state.close_after_save(note_id);
        // Whatever this save brings, a later save of a start note is not about the closed one.
        let closed_start_note =
            note_id.is_empty() && std::mem::take(&mut self.new_notes.storing_closed_start_note);
        let result = result.and_then(|(document, is_earlier)| {
            backend_client::RichDocBody::from_document(&document)
                .map(|document| (document, is_earlier))
                .map_err(|error| FirstSaveError {
                    message: format!("The server's answer could not be read ({error}). The text is still here."),
                    outcome_unknown: true,
                    created_nothing: is_earlier,
                })
        });
        let stored = match result {
            Ok(_) if !same_account => Err("The account changed while this note was being saved. \
                It is stored for the earlier account; the text is still here.".to_owned()),
            Ok((document, is_earlier)) => {
                if closed_start_note {
                    self.quick_switcher_nav_status =
                        Some(format!("The note you closed is saved as the document '{}'.", document.title));
                }
                let source = running.earlier.filter(|_| is_earlier).unwrap_or(running.sent);
                // Text typed after the earlier try, or in a tab that closes now, is saved at once.
                self.open_created_document(ctx, note_id, source.saved, document, is_earlier || closing.is_some())
            }
            Err(error) => {
                if error.outcome_unknown {
                    self.new_notes.state.stays_open(note_id, running, error.created_nothing);
                }
                Err(error.message)
            }
        };
        match stored {
            Ok(document_id) => {
                self.new_notes.state.stored(note_id);
                if let Some(pane) = closing {
                    let tab = self.panes.bars.get(&pane)
                        .and_then(|bar| bar.tabs.iter().position(|tab| shows_note(tab, &document_id)));
                    if let Some(index) = tab {
                        self.close_tab_now(pane, index);
                    }
                    self.resume_pending_tab_close_batch();
                }
            }
            Err(message) => {
                self.set_first_save(note_id, FirstSave::Failed(message));
                if closed_start_note {
                    self.quick_switcher_nav_status = Some(CLOSED_START_NOTE_NOT_SAVED.to_owned());
                }
                if closing.is_some() {
                    self.panes.keep_open();
                }
            }
        }
    }

    /// The document of a new note is there: its tabs show that document from now on. Text typed since `saved`
    /// stays, unsaved; `save_rest` saves it at once.
    fn open_created_document(
        &mut self,
        ctx: &egui::Context,
        note_id: &str,
        saved: EditorSaveContext,
        document: backend_client::RichDocBody,
        save_rest: bool,
    ) -> Result<String, String> {
        let store = Arc::clone(&self.editor_mounts.rich_documents);
        let document_id = document.document_id.clone();
        if store.contains(&document_id) {
            return Err(format!("This note was saved as '{}', which is open in another tab. The text is still here.", document.title));
        }
        let state = self.new_note_states(note_id).into_iter().next().ok_or("The note is closed.")?;
        let owner = state.lock().unwrap_or_else(|error| error.into_inner()).document_owner();
        let clean = owner.accept_created_document(saved, &document_id, document.doc_version)
            .map_err(|error| error.to_string())?;

        let mut panes = Vec::new();
        for (pane, bar) in &mut self.panes.bars {
            for tab in bar.tabs.iter_mut().filter(|tab| shows_note(tab, note_id)) {
                tab.content_id = Some(document_id.clone());
                tab.label_override = Some(document.title.clone());
                panes.push(pane.to_string());
            }
        }
        panes.sort();
        let mut save_rest = save_rest;
        // The start note keeps its text when its tab is closed: what the server lacks gets a tab again.
        if panes.is_empty() && !clean {
            let pane = self.panes.best_for(&PaneType::LoomWikiPage)
                .or_else(|| self.panes.bars.keys().min().cloned());
            if let Some(pane) = pane {
                if let Some(bar) = self.panes.bars.get_mut(&pane) {
                    bar.insert_tab(TabState {
                        pane_type: PaneType::LoomWikiPage,
                        content_id: Some(document_id.clone()),
                        pinned: false,
                        dirty: false,
                        label_override: Some(document.title.clone()),
                    });
                    panes.push(pane.to_string());
                    save_rest = true;
                    self.quick_switcher_nav_status = Some(format!(
                        "'{}' is open again: it was closed before all of its text was saved.", document.title,
                    ));
                }
            }
        }
        store.rename_new_note(note_id, &document_id, &panes);
        if let Some(pane) = panes.first() {
            let mut modes = crate::rich_editor::reading_mode::reading_mode_store(ctx);
            let shown = if note_id.is_empty() { modes.get(&format!("pane:{pane}")) } else { modes.get(note_id) };
            modes.set(&document_id, shown);
            crate::rich_editor::reading_mode::write_reading_mode_store(ctx, &modes);
            let chosen_under = if note_id.is_empty() { format!("pane:{pane}") } else { note_id.to_owned() };
            crate::person_view::rename_reading_view(ctx, &chosen_under, &document_id);
        }
        // The text is loaded already; this gives the views their properties, links and embeds.
        for pane in &panes {
            store.state_for_view(Some(&document_id), pane);
            if let Err(error) = self.apply_loaded_rich_document_to_view(document.clone(), pane) {
                tracing::warn!(%error, "the created note opened without its properties");
            }
        }
        for view in store.states_for_content_id(&document_id) {
            view.lock().unwrap_or_else(|error| error.into_inner()).first_save = FirstSave::Idle;
        }
        if let Some(state) = store.canonical_state_for_document(&document_id) {
            let mut state = state.lock().unwrap_or_else(|error| error.into_inner());
            let installed = self.install_note_save_managers(
                &mut state, &document_id, document.doc_version, &document.content_json,
            );
            if installed && !clean {
                if let Some(draft) = state.draft.as_mut() {
                    draft.mark_dirty(std::time::Instant::now());
                }
                if save_rest {
                    state.request_save_for_host();
                }
            }
        }
        if let Some(runtime) = self.runtime_handle.clone() {
            self.left_rail.project_tree.retry(&runtime);
        }
        crate::rich_editor::wikilinks::runtime::publish_backlinks_invalidation(
            ctx, self.active_project_id.clone(), document_id.clone(), None,
        );
        Ok(document_id)
    }

    /// Whether the tab stays open for now, because closing it would lose the text of a new note.
    pub(super) fn keep_new_note_open(&mut self, pane: &PaneId, tab: &TabState) -> bool {
        let Some(note_id) = tab.content_id.as_deref().filter(|id| is_new_note_id(id)) else {
            self.store_closed_start_note(tab);
            return false;
        };
        if self.retained_rich_document_views(note_id).len() > 1 || !self.new_note_has_unsaved_text(note_id) {
            return false;
        }
        self.new_notes.state.hold_close(pane.clone(), note_id);
        true
    }

    pub(super) fn is_unsaved_start_note(&self, tab: &TabState) -> bool {
        shows_note(tab, "") && self.new_note_has_unsaved_text("")
    }

    /// The start note's tab closes without a question, because the note keeps its text. An empty pane does
    /// not show it, so unsaved text is stored now as a document.
    fn store_closed_start_note(&mut self, tab: &TabState) {
        let views = self.panes.bars.values().flat_map(|bar| &bar.tabs).filter(|tab| shows_note(tab, "")).count();
        if shows_note(tab, "") && views == 1
            && self.local_account.context().is_some_and(|account| account.is_active())
            && self.new_note_has_unsaved_text("")
        {
            self.send_first_save("");
            // Nothing runs when the save could not even be sent.
            let sent = self.new_notes.state.is_saving("");
            self.new_notes.storing_closed_start_note = sent;
            if !sent {
                self.quick_switcher_nav_status = Some(CLOSED_START_NOTE_NOT_SAVED.to_owned());
            }
        }
    }

    pub(super) fn drive_new_note_close_dialog(&mut self, ctx: &egui::Context) {
        let asked = self.new_notes.state.asks_about().map(|(pane, note)| (pane.clone(), note.to_owned()));
        let Some((pane, note_id)) = asked else { return };
        let index = self.panes.bars.get(&pane)
            .and_then(|bar| bar.tabs.iter().position(|tab| shows_note(tab, &note_id)));
        let Some(index) = index else {
            self.new_notes.state.choose_close(CloseChoice::Cancel);
            return;
        };
        let choice = unsaved_close_dialog(
            ctx, "Unsaved note", "This note has never been saved.", "new-note-close-dialog", "new-note.close",
        );
        let Some(choice) = choice else { return };
        let by_model = model_is_acting(ctx);
        if matches!(choice, UnsavedCloseChoice::Discard) && Decision::DiscardUnsaved.refused(by_model).is_some() {
            self.quick_switcher_nav_status =
                Some("Only the person at this computer discards an unsaved note.".to_owned());
            return;
        }
        self.new_notes.state.choose_close(match choice {
            UnsavedCloseChoice::Save => CloseChoice::Save,
            UnsavedCloseChoice::Discard => CloseChoice::Discard,
            UnsavedCloseChoice::Cancel => CloseChoice::Cancel,
        });
        match choice {
            UnsavedCloseChoice::Save => {
                self.send_first_save(&note_id);
            }
            UnsavedCloseChoice::Discard => {
                self.close_tab_now(pane, index);
                self.resume_pending_tab_close_batch();
            }
            UnsavedCloseChoice::Cancel => self.panes.keep_open(),
        }
        ctx.request_repaint();
    }
}
