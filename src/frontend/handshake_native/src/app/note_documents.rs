//! Notes in the editor: loading one into its view, saving it, and which view shows which note.

use super::*;

impl HandshakeApp {
    /// WP-KERNEL-012 MT-069: invoke the MT-020 editor save path for a menu/palette FILE > Save / Save As /
    /// Export dispatch. Reaches the REAL [`crate::rich_editor::save::save_manager::SaveManager`] save entry
    /// on the mounted document pane (the `request_save` -> `SaveState::Saving` transition + the
    /// `PUT /knowledge/documents/{id}/save` backend call the rich editor's own Ctrl+S reaches), NOT a
    /// shell-local write. If the mounted rich pane has no save context yet (the mount's `wire_if_needed`
    /// installs embed + wikilink context but not save context), this installs one from the live bound
    /// session runtime first (the MT-020 carried-forward host-mount wiring this menu dispatch completes for
    /// the Save path), so the menu Save reaches a real SaveManager rather than a typed-carry marker. Returns
    /// `true` when the SaveManager save entry was reached, `false` when no runtime is bound (a headless
    /// current-thread shell with no runtime — the honest "save not yet wireable" path; the leaf is still
    /// enabled because an editor pane is present, and the code-pane channel still carries the intent).
    pub(super) fn invoke_editor_save(&mut self) -> bool {
        self.save_note_view(self.active_note_view())
    }

    pub(super) fn save_note_view(&mut self, view: Option<RichDocumentViewKey>) -> bool {
        let route = self.note_loads.save_route(
            view.as_ref(),
            crate::editor_pane_factories::is_new_note_id,
            |id| {
                self.editor_mounts.rich_documents.states_for_content_id(id).into_iter().find_map(|rich| {
                    let state = rich.lock().unwrap_or_else(|p| p.into_inner());
                    state.save.as_ref().map(|save| save.doc_version)
                        .or_else(|| state.properties.as_ref().map(|props| props.doc_metadata.doc_version))
                })
            },
        );
        let (active_pane_id, active_doc_id, active_doc_version_hint) = match route {
            notes::SaveRoute::FirstSave(first) => return self.request_first_save(first.cloned()),
            notes::SaveRoute::Publish { view: (pane, doc), version_hint } => {
                (pane.clone(), doc.clone(), version_hint)
            }
        };
        self.editor_mounts
            .rich_documents
            .publish_view_to_canonical(&active_doc_id, &active_pane_id);
        let rich = self
            .editor_mounts
            .rich_documents
            .canonical_state_for_document(&active_doc_id)
            .unwrap_or_else(|| self.rich_state_of(view));
        let mut state = match rich.lock() {
            Ok(s) => s,
            Err(p) => p.into_inner(),
        };
        use handshake_app_state_document_lifecycle::notes::{SaveAction, save_plan};

        let plan = save_plan(
            &active_doc_id,
            active_doc_version_hint,
            state.save.as_ref().map(|save| (save.document_id(), save.doc_version)),
            state.draft.as_ref().map(|draft| draft.document_id()),
        );
        if plan.clear_managers {
            state.save = None;
            state.draft = None;
        }
        match plan.action {
            SaveAction::NotLoaded => {
                tracing::debug!(
                    document_id = ?active_doc_id,
                    "editor Save skipped: active Notes document is not loaded yet"
                );
                return false;
            }
            SaveAction::InstallThenRequest(version) => {
                let Ok(base_content) = state.with_document(
                    crate::rich_editor::document_model::doc_json::to_content_json_value,
                ) else {
                    return false;
                };
                if !self.install_note_save_managers(&mut state, &active_doc_id, version, &base_content) {
                    return false;
                }
            }
            SaveAction::Request => {}
        }
        // Reach the REAL SaveManager save entry (request_save -> SaveState::Saving + backend PUT).
        state.request_save_for_host()
    }

    /// Give a note its save and draft managers for the document `document_id`, whose stored text is
    /// `base_content`. Uses the live bound runtime + active workspace so the SaveManager spawns the real
    /// backend call off the frame thread (HBR-QUIET). `false` when the note cannot be saved now.
    pub(super) fn install_note_save_managers(
        &self,
        state: &mut RichEditorState,
        document_id: &str,
        doc_version: u64,
        base_content: &serde_json::Value,
    ) -> bool {
        let Some(rt) = self.runtime_handle.clone() else {
            // No runtime bound (headless current-thread shell): the save path is not wireable this run.
            tracing::debug!("editor Save: no runtime bound; MT-020 save context not installed");
            return false;
        };
        let owner = state.document_owner();
        if owner.bind_context(
            &self.active_project_id,
            document_id,
            &self.rich_doc_base_url,
            Some(&rt),
            self.local_account.context().cloned(),
        ).is_err() {
            return false;
        }
        let mut save = crate::rich_editor::save::save_manager::SaveManager::new(
            Arc::new(
                crate::backend_client::RichDocSaveBackend::new_with_actor(
                    self.rich_doc_base_url.clone(),
                    self.native_editor_participant_actor_id.clone(),
                )
                .with_authenticated_context(self.local_account.context().cloned()),
            ),
            Some(rt.clone()),
            document_id.to_owned(),
            doc_version,
        );
        save.set_workspace_id(self.active_project_id.clone());
        let mut draft = crate::rich_editor::save::draft_manager::DraftManager::new(
            Arc::new(
                crate::backend_client::RichDocDraftBackend::new(self.rich_doc_base_url.clone())
                    .with_authenticated_context(self.local_account.context().cloned()),
            ),
            Some(rt),
            document_id.to_owned(),
            doc_version,
            base_content,
        );
        let admitted = owner.with_save_gate(|gate| {
            if !save.bind_owner(gate) || !draft.bind_owner(gate) {
                return None;
            }
            let mount_load = draft.prepare_check_on_mount(gate);
            state.save = Some(save);
            state.draft = Some(draft);
            Some(mount_load)
        });
        let Some(mount_load) = admitted else { return false };
        if let Some(attempt) = mount_load {
            crate::rich_editor::save::draft_manager::DraftManager::launch_mount_load(attempt);
        }
        true
    }

    /// MT-099: the active Notes tab's authoritative document id, if the current active pane is a
    /// `LoomWikiPage` tab with a non-empty `content_id`.
    pub(super) fn active_rich_document_id(&self) -> Option<String> {
        self.active_rich_document_binding()
            .map(|(_, document_id)| document_id)
    }

    /// Exact mounted Notes view identity. Document identity alone is insufficient when the same note
    /// is open in two split panes because selection, scroll, popup, undo, and load lifecycle are per view.
    pub(super) fn handpick_notes_context_is_current(&self) -> bool {
        self.handpick_header.matches_context(&self.active_project_id,
            self.local_account.context(), &self.rich_doc_base_url)
    }

    pub(super) fn focused_handpick_note_binding(&self) -> Option<RichDocumentViewKey> {
        self.handpick_notes_context_is_current()
            .then(|| self.handpick_header.focused_note_binding()).flatten()
    }

    pub(super) fn active_rich_document_binding(&self) -> Option<RichDocumentViewKey> {
        self.active_note_view().filter(|(_, id)| !crate::editor_pane_factories::is_new_note_id(id))
    }

    /// The active Notes view, a new note included.
    pub(super) fn active_note_view(&self) -> Option<RichDocumentViewKey> {
        self.focused_handpick_note_binding()
            .or_else(|| self.note_view_in(&self.front_pane()?))
    }

    /// The Notes view `pane_id` shows, unless it shows the start note or no note.
    pub(super) fn note_view_in(&self, pane_id: &PaneId) -> Option<RichDocumentViewKey> {
        if let Some(binding) = self.focused_handpick_note_binding()
            .filter(|(view, _)| view == pane_id.as_ref()) {
            return Some(binding);
        }
        let tab = self.panes.bars.get(pane_id)?.active()?;
        if !matches!(tab.pane_type, PaneType::LoomWikiPage) {
            return None;
        }
        let document_id = tab
            .content_id
            .as_ref()
            .filter(|id| !id.trim().is_empty())
            .cloned()?;
        Some((pane_id.to_string(), document_id))
    }

    /// Every currently visible Notes view (the active tab of each layout pane), in stable pane order.
    /// The focused view is moved to the front only after deterministic namespace/document-authority
    /// preparation, so load priority can follow focus without changing canonical identity.
    pub(super) fn visible_rich_document_bindings(&self) -> Vec<RichDocumentViewKey> {
        let mut bindings: Vec<RichDocumentViewKey> = self
            .panes
            .bars
            .iter()
            .filter_map(|(pane_id, bar)| {
                let tab = bar.active()?;
                if !matches!(tab.pane_type, PaneType::LoomWikiPage) {
                    return None;
                }
                let document_id = tab
                    .content_id
                    .as_ref()
                    .filter(|id| !id.trim().is_empty())?
                    .clone();
                Some((pane_id.to_string(), document_id))
            })
            .collect();
        if self.handpick_notes_context_is_current() {
            bindings.extend(self.handpick_header.visible_note_binding());
        }
        bindings.sort();
        bindings.dedup();
        let mut start_note_panes: Vec<String> = self
            .panes
            .bars
            .iter()
            .filter(|(_, bar)| {
                bar.active().is_some_and(|tab| {
                    matches!(tab.pane_type, PaneType::LoomWikiPage)
                        && tab.content_id.as_deref().is_none_or(|id| id.trim().is_empty())
                })
            })
            .map(|(pane_id, _)| pane_id.to_string())
            .collect();
        start_note_panes.sort();
        self.editor_mounts.rich_documents.prepare_visible_views(
            &bindings,
            &start_note_panes,
            self.front_pane().as_deref(),
        );
        bindings.retain(|(_, id)| !crate::editor_pane_factories::is_new_note_id(id));
        if let Some(active) = self.active_rich_document_binding() {
            if let Some(index) = bindings.iter().position(|binding| binding == &active) {
                let active = bindings.remove(index);
                bindings.insert(0, active);
            }
        }
        bindings
    }

    pub(super) fn retained_rich_document_views(&self, document_id: &str) -> Vec<String> {
        let mut remaining: Vec<_> = self.panes.bars.iter().filter_map(|(id, bar)| {
            bar.tabs.iter().any(|tab| matches!(tab.pane_type, PaneType::LoomWikiPage)
                && tab.content_id.as_deref() == Some(document_id)).then(|| id.to_string())
        }).collect();
        if self.handpick_notes_context_is_current() {
            remaining.extend(self.handpick_header.retained_note_bindings().into_iter()
                .filter_map(|(view, document)| (document == document_id).then_some(view)));
        }
        remaining.sort();
        remaining.dedup();
        remaining
    }

    pub(super) fn rich_state_for_document(&self, document_id: Option<&str>) -> Arc<Mutex<RichEditorState>> {
        let active_pane = document_id.and_then(|document_id| {
            self.active_rich_document_binding()
                .filter(|(_, active_document_id)| active_document_id == document_id)
                .map(|(pane_id, _)| pane_id)
        });
        match (document_id, active_pane) {
            (Some(document_id), Some(pane_id)) => self
                .editor_mounts
                .rich_documents
                .state_for_view(Some(document_id), &pane_id),
            _ => self
                .editor_mounts
                .rich_documents
                .state_for_content_id(document_id),
        }
    }

    pub(super) fn active_rich_state(&self) -> Arc<Mutex<RichEditorState>> {
        self.rich_state_of(self.active_note_view())
    }

    pub(super) fn rich_state_of(&self, view: Option<RichDocumentViewKey>) -> Arc<Mutex<RichEditorState>> {
        match view {
            Some((pane_id, document_id)) => self
                .editor_mounts
                .rich_documents
                .state_for_view(Some(&document_id), &pane_id),
            None => self.editor_mounts.rich_documents.base_state(),
        }
    }

    pub(super) fn ensure_rich_document_workspace(&mut self) {
        let NoteEffect::WorkspaceChanged = self.note_loads.update(
            self.frame_counter, NoteEvent::Workspace(&self.active_project_id),
        ) else {
            return;
        };
        self.pending_note_references.clear();
        self.code_saves.note_blocks.bound.clear();
        self.code_saves.note_blocks.saving.clear();
        self.new_notes.clear();
        self.rich_doc_load_cell
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        self.editor_mounts
            .rich_documents
            .bind_workspace(&self.active_project_id);
    }

    /// Record each pane's active editor document and return panes whose editor identity changed. A
    /// utility tab is intentionally transparent so Relevant Memory can use the retained editor
    /// context; activating a different editor after that utility tab still compares against the last
    /// editor identity and invalidates the old selection.
    pub(super) fn editor_tab_selection_invalidations(&mut self, workspace_id: &str) -> Vec<PaneId> {
        let active_editors: Vec<(PaneId, PaneType, String)> = self
            .panes
            .bars
            .iter()
            .filter_map(|(pane_id, tab_bar)| {
                let tab = tab_bar.active()?;
                if !matches!(tab.pane_type, PaneType::CodeSymbol | PaneType::LoomWikiPage) {
                    return None;
                }
                let document_id = tab.content_id.as_deref()?.trim();
                (!document_id.is_empty() && !crate::editor_pane_factories::is_new_note_id(document_id)).then(|| {
                    (
                        pane_id.clone(),
                        tab.pane_type.clone(),
                        document_id.to_owned(),
                    )
                })
            })
            .collect();
        let mut invalidations = Vec::new();
        for (pane_id, pane_type, document_id) in active_editors {
            let identity = (workspace_id.to_owned(), pane_type, document_id);
            if self
                .last_editor_document_by_pane
                .insert(pane_id.clone(), identity.clone())
                .is_some_and(|previous| previous != identity)
            {
                invalidations.push(pane_id);
            }
        }
        invalidations
    }

    /// WP-KERNEL-012 MT-069 REMEDIATION: run the REAL document export for `format` on the mounted rich
    /// document — `export_document` (the MT-020 export-to-bytes core) then the file-save sink. The four
    /// FILE > Export Document menu items route here with their NAMED format (previously they silently
    /// invoked the plain SaveManager save — the lying-enabled path). It writes through
    /// [`NativeFileSaveSink::spawn`] (the rfd dialog on a dedicated thread — HBR-QUIET, user-initiated).
    /// The outcome lands in
    /// `state.pending_file_save` (the SAME pollable slot the rich editor's own export picker fills), so
    /// the export is observable. Returns `true` when export bytes were produced.
    ///
    /// [`NativeFileSaveSink::spawn`]: crate::rich_editor::save::conflict_ui::NativeFileSaveSink::spawn
    pub(super) fn export_active_document(
        &mut self,
        format: crate::rich_editor::save::export::ExportFormat,
    ) -> bool {
        use crate::rich_editor::save::conflict_ui::{NativeFileSaveSink};
        use crate::rich_editor::save::export::{export_document, AssetByteSource};

        // Refuse to export a document whose authoritative GET has not landed.
        //
        // `state_for_view` deliberately creates a bound document's view BLANK until its load installs
        // (editor_pane_factories.rs:258-263), and the MOUNT honours that with a non-editable loading
        // gate (:1671-1693). This path had no such gate, so FILE > Export on a still-loading document
        // serialized the empty placeholder and wrote it to an operator-CHOSEN path — silently
        // replacing whatever was there with an empty file. That is data loss triggered by a menu
        // click, not a cosmetic issue.
        //
        // Returns false with a typed log, the same honest no-op shape the Export arms already use
        // when there is no active rich target (app.rs:14750-14755).
        if let Some((pane_id, document_id)) = self.active_rich_document_binding() {
            if !self
                .editor_mounts
                .rich_documents
                .is_view_ready(&document_id, &pane_id)
            {
                tracing::info!(
                    document_id = %document_id,
                    pane_id = %pane_id,
                    "editor Export requires a loaded document; the authoritative load has not landed yet; no-op"
                );
                return false;
            }
        }

        let rich = self.active_rich_state();
        let mut state = match rich.lock() {
            Ok(s) => s,
            Err(p) => p.into_inner(),
        };
        let workspace_id = state.embeds.workspace_id.clone();
        let title = state
            .properties
            .as_ref()
            .map(|p| p.doc_metadata.title.clone())
            .unwrap_or_else(|| "document".to_owned());
        // No wired asset resolver on this path (same as the picker path): HTML reference-linked media
        // URLs are built from the backend base; self-contained is not offered by the menu items.
        let assets = AssetByteSource::new();
        let Ok(document) = state.with_document(Clone::clone) else {
            return false;
        };
        match export_document(
            &document,
            format,
            &workspace_id,
            crate::backend_client::BACKEND_BASE_URL,
            &title,
            &assets,
        ) {
            Ok(output) => {
                state.pending_file_save = Some(NativeFileSaveSink::spawn(&output));
                true
            }
            Err(err) => {
                tracing::warn!("MT-069 export ({format:?}) failed: {err}");
                false
            }
        }
    }

    /// Invalidate one exact split-pane Notes view without disturbing another ready/dirty view of the
    /// same document. Ordinary open/reopen and Retry always use this path.
    pub(super) fn invalidate_rich_document_view_load(&mut self, pane_id: &str, document_id: &str) {
        self.pending_note_references.remove(&(pane_id.to_owned(), document_id.to_owned()));
        let store = &self.editor_mounts.rich_documents;
        if store.is_view_ready(document_id, pane_id) {
            let view = store.state_for_view(Some(document_id), pane_id);
            let mut view = view.lock().unwrap_or_else(|error| error.into_inner());
            view.draft_reopen_context = view.document_owner().current_context().ok();
        }
        let key = (pane_id.to_owned(), document_id.to_owned());
        if let NoteEffect::Reload(view) = self.note_loads.update(self.frame_counter, NoteEvent::Reopen(&key)) {
            self.editor_mounts.rich_documents.mark_view_loading(document_id, pane_id);
            if let Ok(mut slot) = self.rich_doc_load_cell.lock() {
                slot.retain(|(request, _, _)| request.view() != &view);
            }
            // Recompute visibility on the next live frame, including a retry after this frame's GET.
            if let Some(ctx) = &self.frame_ctx {
                ctx.request_repaint();
            }
        }
    }

    pub(super) fn clear_rich_document_context_if_mismatch(&self, pane_id: &str, expected_document_id: &str) {
        let rich_state = self
            .editor_mounts
            .rich_documents
            .state_for_view(Some(expected_document_id), pane_id);
        let mut state = rich_state.lock().unwrap_or_else(|p| p.into_inner());
        let save_mismatch = state
            .save
            .as_ref()
            .map(|save| save.document_id() != expected_document_id)
            .unwrap_or(false);
        let draft_mismatch = state
            .draft
            .as_ref()
            .map(|draft| draft.document_id() != expected_document_id)
            .unwrap_or(false);
        let properties_mismatch = state
            .properties
            .as_ref()
            .map(|props| props.doc_metadata.rich_document_id != expected_document_id)
            .unwrap_or(false);
        if save_mismatch || draft_mismatch || properties_mismatch {
            state.save = None;
            state.draft = None;
            state.clear_properties_context();
        }
    }

    /// MT-099: drive the active Notes document GET lifecycle. Network work runs on the app runtime and
    /// delivers into `rich_doc_load_cell`; this frame path only drains a completed result and starts at
    /// most one missing load.
    pub(super) fn drive_rich_document_load(&mut self, ctx: &egui::Context) {
        let visible_bindings = self.visible_rich_document_bindings();
        if self.capturing_snapshot {
            return;
        }

        let delivered: Vec<RichDocumentLoadResult> = self
            .rich_doc_load_cell
            .lock()
            .ok()
            .map(|mut slot| slot.drain(..).collect())
            .unwrap_or_default();
        let now = ctx.cumulative_frame_nr();
        let mut damaged = false;
        for (request, token, result) in delivered {
            let effect = self.note_loads.update(now, NoteEvent::Delivery {
                request,
                active_workspace: &self.active_project_id,
                token: notes::TokenIdentity {
                    pane: token.pane_id(),
                    document: token.document_id(),
                    generation: token.dispatch_generation(),
                },
                returned_id: result.as_ref().map(|doc| doc.document_id.as_str()).map_err(|message| message.clone()),
            });
            match (effect, result) {
                (NoteEffect::AdmitFailure(rejection), _) => {
                    match self.admit_rich_document_load_failure(token, rejection) {
                        Ok(admitted) => damaged |= admitted,
                        Err(message) => tracing::warn!(%message, "Notes load failure admission rejected"),
                    }
                }
                (NoteEffect::TryInstall(installation), Ok(doc)) => {
                    let pane_id = token.pane_id().to_owned();
                    match self.apply_loaded_rich_document_to_view_with_token(doc, &pane_id, token, installation) {
                        Ok(installed) => damaged |= installed,
                        Err(message) => {
                            tracing::warn!(%message, "Notes document load failed after fenced admission");
                            damaged = true;
                        }
                    }
                }
                _ => {}
            }
        }

        let views: Vec<_> = visible_bindings.iter().map(|view| notes::Visible {
            view,
            restoring: self.layout_restore.state.asks_for_note(&view.1),
            ready: self.editor_mounts.rich_documents.is_view_ready(&view.1, &view.0),
        }).collect();
        let visible = self.note_loads.update(now, NoteEvent::Visible { views: &views, snapshot: false });
        let runtime = self.runtime_handle.clone();
        let effect = match visible {
            NoteEffect::Prepare(preparation) => {
                let (pane, document) = preparation.view();
                self.clear_rich_document_context_if_mismatch(pane, document);
                self.note_loads.update(now, NoteEvent::Prepared {
                    preparation,
                    runtime_bound: runtime.is_some(),
                })
            }
            effect => effect,
        };
        let wake = damaged || effect.needs_next_visible();
        if wake {
            ctx.request_repaint();
        }
        let (request, runtime) = match (effect, runtime) {
            (NoteEffect::Begin { request, .. }, Some(runtime)) => (request, runtime),
            (NoteEffect::NoRuntime { view: (pane_id, document_id), failure, .. }, _) => {
                if self.observed.graph_action.is_pending()
                    && self.observed.graph_action.progress.raw_block_id.as_deref() == Some(document_id.as_str())
                {
                    self.observed.graph_action.complete_failed(
                        failure.message,
                        serde_json::json!({
                            "requested_raw_block_id": document_id,
                            "active_pane_id": pane_id,
                            "rich_document_load_generation": failure.generation,
                        }).to_string(),
                    );
                }
                return;
            }
            _ => return,
        };
        let (pane_id, document_id) = request.view().clone();
        let load_generation = request.generation();
        if self.observed.graph_action.is_pending()
            && self.observed.graph_action.progress.raw_block_id.as_deref()
                == Some(document_id.as_str())
            && self
                .observed.graph_action.semantic()
                .and_then(|semantic| serde_json::from_str::<serde_json::Value>(semantic).ok())
                .and_then(|semantic| semantic["source_pane_id"].as_str().map(ToOwned::to_owned))
                .as_deref()
                == Some(pane_id.as_str())
        {
            self.observed.graph_action.progress.rich_load_generation = Some(load_generation);
        }
        let token = match self.begin_rich_document_view_load(&document_id, &pane_id, load_generation) {
            Ok(token) => token,
            Err(message) => {
                let failure = self.note_loads.update(now, NoteEvent::BeginFailed { request, message });
                if !wake && matches!(failure, NoteEffect::Damage(_)) {
                    ctx.request_repaint();
                }
                return;
            }
        };
        let base_url = self.rich_doc_base_url.clone();
        let cell = Arc::clone(&self.rich_doc_load_cell);
        let repaint = ctx.clone();
        let client_runtime = runtime.clone();
        let account = self.local_account.context().cloned();
        runtime.spawn(async move {
            let client = backend_client::RichDocClient::new(base_url, client_runtime)
                .with_authenticated_context(account);
            let loaded = client
                .load_document(&document_id)
                .await
                .map_err(|e| e.to_string());
            if let Ok(mut slot) = cell.lock() {
                slot.push_back((request, token, loaded));
            }
            repaint.request_repaint();
        });
    }

    /// Render the latched Notes load failure without foregrounding an OS window. The error and Retry
    /// button have stable AccessKit ids so an operator or Argus client can inspect and activate the
    /// exact failed request. Retry invalidates that generation; the next frame dispatches one new GET.
    pub(super) fn show_rich_document_load_failure(&mut self, ctx: &egui::Context) {
        let Some(view_key) = self.active_rich_document_binding() else {
            return;
        };
        let Some(failure) = self
            .note_loads
            .load(&view_key)
            .and_then(|load| load.failure.clone())
        else {
            return;
        };

        let mut retry = false;
        let palette = self.current_theme.palette();
        centred(ctx, egui::Window::new("Notes document load failed"))
            .id(egui::Id::new("notes-document-load-failure-window"))
            .collapsible(false)
            .resizable(false)
            .show(ctx, |ui| {
                let status_message = format!(
                    "Could not load {}: {}",
                    failure.document_id, failure.message
                );
                let status = ui.colored_label(palette.error_text, status_message.clone());
                ui.ctx().accesskit_node_builder(status.id, |node| {
                    node.set_author_id(NOTES_LOAD_ERROR_AUTHOR_ID.to_owned());
                    node.set_label(status_message.clone());
                });
                let retry_response = ui.button("Retry");
                ui.ctx().accesskit_node_builder(retry_response.id, |node| {
                    node.set_author_id(NOTES_LOAD_RETRY_AUTHOR_ID.to_owned());
                });
                retry = retry_response.clicked();
            });

        if retry {
            self.invalidate_rich_document_view_load(&view_key.0, &failure.document_id);
        }
    }

    pub(super) fn admit_rich_document_load_failure(
        &mut self,
        token: crate::rich_editor::document_owner::RichDocumentLoadToken,
        rejection: notes::Rejection,
    ) -> Result<bool, String> {
        let view = (token.pane_id().to_owned(), token.document_id().to_owned());
        let loads = &mut self.note_loads;
        let pending = &mut self.pending_note_references;
        let status = &mut self.quick_switcher_nav_status;
        let now = self.frame_counter;
        self.editor_mounts.rich_documents.try_admit_load_failure(token, |_state, _gate| {
            if pending.remove(&view).is_some() {
                *status = Some(rejection.message().to_owned());
            }
            loads.update(now, NoteEvent::FailureAdmitted(rejection))
        }).map(|effect| matches!(effect, Some(NoteEffect::Damage(notes::Damage::Failed))))
            .map_err(|error| error.to_string())
    }

    pub(super) fn begin_rich_document_view_load(
        &self,
        document_id: &str,
        pane_id: &str,
        generation: u64,
    ) -> Result<crate::rich_editor::document_owner::RichDocumentLoadToken, String> {
        let state = self.editor_mounts.rich_documents.state_for_view(Some(document_id), pane_id);
        let owner = {
            let mut state = state.lock().map_err(|error| error.to_string())?;
            state.bind_authenticated_context(self.local_account.context().cloned(), &self.rich_doc_base_url);
            state.document_owner()
        };
        owner.bind_context(
            &self.active_project_id,
            document_id,
            &self.rich_doc_base_url,
            self.runtime_handle.as_ref(),
            self.local_account.context().cloned(),
        ).map_err(|error| error.to_string())?;
        self.editor_mounts.rich_documents.begin_load(document_id, pane_id, generation)
            .ok_or_else(|| "Notes document load rejected: owner or view is no longer current.".to_owned())
    }

    pub(super) fn apply_loaded_rich_document_to_view(
        &mut self,
        doc: backend_client::RichDocBody,
        pane_id: &str,
    ) -> Result<(), String> {
        let view = (pane_id.to_owned(), doc.document_id.clone());
        let now = self.frame_counter;
        let NoteEffect::BeginDirect(request) = self.note_loads.update(now, NoteEvent::Direct(&view)) else {
            return Err("Notes document load rejected: stale owner or view.".to_owned());
        };
        let token = self.begin_rich_document_view_load(&doc.document_id, pane_id, request.generation())?;
        let NoteEffect::TryInstall(installation) = self.note_loads.update(now, NoteEvent::Delivery {
            request,
            active_workspace: &self.active_project_id,
            token: notes::TokenIdentity {
                pane: token.pane_id(),
                document: token.document_id(),
                generation: token.dispatch_generation(),
            },
            returned_id: Ok(&doc.document_id),
        }) else {
            return Err("Notes document load rejected: stale owner or view.".to_owned());
        };
        match self.apply_loaded_rich_document_to_view_with_token(doc, pane_id, token, installation)? {
            true => Ok(()),
            false => Err("Notes document load rejected: stale owner or view.".to_owned()),
        }
    }

    pub(super) fn apply_loaded_rich_document_to_view_with_token(
        &mut self,
        doc: backend_client::RichDocBody,
        pane_id: &str,
        token: crate::rich_editor::document_owner::RichDocumentLoadToken,
        installation: notes::Installation,
    ) -> Result<bool, String> {
        let runtime = match self.runtime_handle.clone() {
            Some(runtime) => runtime,
            None => {
                let message = "Notes document load blocked: no runtime handle is bound.".to_owned();
                return match self.admit_rich_document_load_failure(token, installation.reject(message.clone()))? {
                    true => Err(message),
                    false => Ok(false),
                };
            }
        };
        let document_id = doc.document_id.clone();
        let document_is_active = self
            .active_rich_document_binding()
            .is_some_and(|(_, active_document_id)| active_document_id == document_id);

        let parsed = match crate::rich_editor::document_model::doc_json::from_json_value(&doc.content_json) {
            Ok(parsed) => parsed,
            Err(error) => {
                let message = error.to_string();
                return match self.admit_rich_document_load_failure(token, installation.reject(message.clone()))? {
                    true => Err(message),
                    false => Ok(false),
                };
            }
        };
        let reference_target = self.pending_note_references.get(&(pane_id.to_owned(), document_id.clone()))
            .map(|pending| pending.validate_loaded(&doc, &parsed));
        let parsed = crate::rich_editor::document_owner::editable_document(parsed);
        let base_content =
            crate::rich_editor::document_model::doc_json::to_content_json_value(&parsed);
        let mut save = crate::rich_editor::save::save_manager::SaveManager::new(
            Arc::new(crate::backend_client::RichDocSaveBackend::new_with_actor(
                self.rich_doc_base_url.clone(),
                self.native_editor_participant_actor_id.clone(),
            ).with_authenticated_context(self.local_account.context().cloned())),
            Some(runtime.clone()),
            document_id.clone(),
            doc.doc_version,
        );
        save.set_workspace_id(self.active_project_id.clone());
        let mut draft = crate::rich_editor::save::draft_manager::DraftManager::new(
            Arc::new(crate::backend_client::RichDocDraftBackend::new(self.rich_doc_base_url.clone())
                .with_authenticated_context(self.local_account.context().cloned())),
            Some(runtime.clone()),
            document_id.clone(),
            doc.doc_version,
            &base_content,
        );
        let now = self.frame_counter;
        let loads = &mut self.note_loads;
        let installed = self.editor_mounts.rich_documents.try_install_loaded_document(
            token,
            parsed,
            doc.doc_version,
            |state, gate, disposition| {
                let mut draft_load = None;
                if matches!(disposition, crate::rich_editor::document_owner::DocumentLoadDisposition::Initialized) {
                    if !save.bind_owner(gate) || !draft.bind_owner(gate) {
                        let rejection = installation.reject(
                            "Notes document load rejected: manager owner binding differs.".to_owned(),
                        );
                        let _ = loads.update(now, NoteEvent::FailureAdmitted(rejection));
                        return Err(crate::rich_editor::document_owner::DocumentOwnerError::InitializationRejected);
                    }
                    state.selection = crate::rich_editor::document_model::selection::Selection::caret(
                        crate::rich_editor::document_model::position::DocPosition::new(vec![0, 0], 0),
                    );
                    state.pending_events.clear();
                    state.find_replace = None;
                    draft_load = draft.prepare_check_on_mount(gate);
                    state.save = Some(save);
                    state.draft = Some(draft);
                }
                state.set_embed_context(self.active_project_id.clone(), runtime.clone());
                state.set_properties_context(
                    crate::rich_editor::properties::metadata_client::DocMetadata::from(&doc),
                    runtime.clone(),
                );
                let resolver_seed = state.prepare_wikilink_context_with_base_url(
                    self.active_project_id.clone(),
                    document_id.clone(),
                    runtime.clone(),
                    self.rich_doc_base_url.clone(),
                );
                let canonical_content =
                    crate::rich_editor::document_model::doc_json::to_content_json_value(gate.document());
                Ok::<_, crate::rich_editor::document_owner::DocumentOwnerError>((
                    gate.known_server_version(), canonical_content, draft_load, resolver_seed,
                    state.draft_reopen_context.take(), installation,
                ))
            },
        ).map_err(|error| error.to_string())?;
        let Some(installed) = installed else { return Ok(false) };
        let (doc_version, canonical_content, draft_load, resolver_seed, reopen_context, installation) = installed;
        if let Some(expected) = reopen_context {
            if let Some(canonical) = self.editor_mounts.rich_documents.canonical_state_for_document(&document_id) {
                let mut state = canonical.lock().unwrap_or_else(|error| error.into_inner());
                if let Some(draft) = state.draft.as_mut() {
                    draft.queue_reopen_check(expected, doc.doc_version);
                }
            }
        }
        if let Some(attempt) = draft_load {
            crate::rich_editor::save::draft_manager::DraftManager::launch_mount_load(attempt);
        }
        if let Some(seed) = resolver_seed {
            crate::rich_editor::wikilinks::runtime::WikilinkRuntime::launch_resolver_seed(seed);
        }
        // WP-KERNEL-012 MT-062 REMEDIATION: the outgoing-links RESOLVER-INDEX FEED, driven from the
        // document-LOAD path (off the render path — extraction runs once per load, never per frame).
        // Extract every outgoing link from the freshly loaded `content_json`, bind the panel to the
        // document, and force a re-bucket against the live wikilink resolver index (the per-frame feed
        // in `drive_graph_and_canvas_feeds` re-buckets again whenever the index grows, so links resolve
        // once the MT-057 seed enumeration lands).
        let links = crate::rich_editor::wikilinks::outgoing_links_panel::extract_outgoing_links(
            &canonical_content,
        );
        if document_is_active {
            if let Ok(mut panel) = self.editor_mounts.secondary.outgoing_links.lock() {
                panel.active_document_id = Some(document_id.clone());
                panel.active_block_id = None;
                // Seed the panel with the honest UNBUCKETED state (all unresolved) so the pane is never
                // stale-populated from a previous document; the watermark reset below re-buckets on the
                // next feed pass with the live index.
                panel.resolved = Vec::new();
                panel.unresolved = links.clone();
                panel.loading = false;
                panel.error = None;
            }
            self.outgoing_links_raw = links;
            self.outgoing_links_index_watermark = None;
        }
        self.editor_mounts.rich_documents.mark_view_ready(&document_id, pane_id);
        let NoteEffect::FinishReference(completion) = self.note_loads.update(now, NoteEvent::Installed {
            installation,
            known_server_version: doc_version,
        }) else {
            return Ok(false);
        };
        self.finish_note_reference(pane_id, &document_id, reference_target);
        Ok(matches!(
            self.note_loads.update(now, NoteEvent::ReferenceFinished(completion)),
            NoteEffect::Damage(notes::Damage::Ready)
        ))
    }

    pub(super) fn note_takes_edits(&self, view: Option<RichDocumentViewKey>) -> bool {
        let loaded = view
            .as_ref()
            .filter(|(_, id)| !crate::editor_pane_factories::is_new_note_id(id))
            .is_none_or(|(pane_id, document_id)| {
                self.editor_mounts.rich_documents.is_view_ready(document_id, pane_id)
            });
        let rich_state = self.rich_state_of(view);
        let shown_read_only = rich_state.lock().map_or(true, |state| state.shown_read_only);
        loaded && !shown_read_only
    }
}
