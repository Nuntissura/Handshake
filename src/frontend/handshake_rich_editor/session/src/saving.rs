//! Saving, drafts and recovery of the open note. Typed text is never dropped by a result that comes in late.

use std::convert::Infallible;
use std::time::Instant;

use handshake_rich_document_model::doc_json::from_json_value;
use handshake_rich_document_model::history::UndoManager;
use handshake_rich_document_model::node::{BlockNode, Child};
use handshake_rich_document_model::position::DocPosition;
use handshake_rich_document_model::selection::Selection;
use handshake_rich_editor_drafts::DraftManager;
use handshake_rich_editor_saving::{SaveManager, SaveOutcome, SaveState};

use crate::EditorSession;

/// What the conflict surface decided this frame. The host (`rich_editor_widget`) applies it against
/// the save manager + doc.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConflictOutcome {
    /// No decision this frame.
    None,
    /// "Keep yours" clicked — the host calls [`SaveManager::request_keep_yours`] (shows the confirm).
    RequestKeepYours,
    /// The keep-yours confirmation was accepted — the host calls [`SaveManager::confirm_keep_yours`].
    ConfirmKeepYours,
    /// The keep-yours confirmation was cancelled — the host calls [`SaveManager::cancel_keep_yours`].
    CancelKeepYours,
    /// "Keep server" clicked — the host calls [`SaveManager::keep_server`] and rebuilds the doc.
    KeepServer,
}

/// What the draft banner decided this frame.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DraftBannerOutcome {
    /// No decision.
    None,
    /// "Restore draft" — the host calls [`DraftManager::restore_draft`] and rebuilds the doc.
    Restore,
    /// "Discard" — the host calls [`DraftManager::discard_draft`].
    Discard,
    /// The banner was dismissed without discarding — [`DraftManager::dismiss_banner`].
    Dismiss,
}

/// What the results that came in since the last look changed.
#[derive(Default)]
pub struct DrainedSave {
    pub applied: bool,
    /// The save that finished, for the host to report.
    pub outcome: Option<SaveOutcome>,
}

/// What [`EditorSession::send_due_draft`] did.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DraftStep {
    pub sent: bool,
    /// Look again soon: a save runs or a draft is offered.
    pub waiting: bool,
}

pub fn saved_content_contains_exact_hs_link(
    saved_content: &serde_json::Value,
    expected: &handshake_rich_document_model::node::HsLinkNode,
) -> bool {
    fn contains(
        block: &BlockNode,
        expected: &handshake_rich_document_model::node::HsLinkNode,
    ) -> bool {
        block.children.iter().any(|child| match child {
            Child::HsLink(link) => link == expected,
            Child::Block(child) => contains(child, expected),
            Child::Text(_) | Child::Transclusion(_) => false,
        })
    }

    handshake_rich_document_model::doc_json::from_json_value(saved_content)
        .is_ok_and(|document| contains(&document, expected))
}

impl<V> EditorSession<V> {
    /// True when this pane has an installed MT-020 save context (a [`SaveManager`] is bound). The host
    /// menu Save predicate / wiring consults this to decide whether to invoke the real save path or
    /// install a save context first.
    pub fn has_save_context(&self) -> bool {
        self.save.is_some()
    }

    /// True while the MT-020 [`SaveManager`] has a canonical save in flight (`SaveState::Saving`). This
    /// is the SaveManager's OWN state machine (set inside `request_save`), not a host-set marker — the
    /// menu Save proof asserts THIS to show the dispatch reached the real MT-020 save entry.
    pub fn save_is_in_flight(&self) -> bool {
        self.first_save.is_running() || self.save.as_ref().map(|s| s.is_saving()).unwrap_or(false)
    }

    pub fn take_deferred_shared_save_request(&mut self) -> bool {
        std::mem::take(&mut self.deferred_shared_save_request)
    }

    /// WP-KERNEL-012 MT-069: trigger a canonical save of the live document through the MT-020
    /// [`SaveManager`] — the SAME entry point the rich editor's own Ctrl+S ([`RichDispatch::Save`] ->
    /// `trigger_save`) reaches. Captures the current `content_json` from the doc (never a stale
    /// snapshot), records it as the pending local content (so a resulting 409 conflict carries the
    /// operator's version), and calls [`SaveManager::request_save`], which moves the manager to
    /// `SaveState::Saving` and (with a runtime) spawns the real `PUT /knowledge/documents/{id}/save`
    /// backend call off the frame thread. Returns `true` when the save entry was reached (a save context
    /// is installed), `false` when no save context exists (the honest "save not yet wireable" path the
    /// host keeps the leaf disabled for) or the manager refused the save because the note's account or
    /// workspace changed; it then shows a failed save. No shell-local / SQLite write — the SaveManager owns the
    /// handshake_core SurrealDB/EventLedger write (MC-004 / RISK-004).
    ///
    /// A new note has nothing on the server that could be saved: the shell creates its document first.
    pub fn request_save_for_host(&mut self) -> bool {
        use handshake_rich_editor_saving::first_save::FirstSave;
        let owner = self.document_owner();
        if owner.is_new_document() {
            if !self.first_save.is_running() {
                self.first_save = FirstSave::Requested;
            }
            return true;
        }
        let snapshot = match owner.save_snapshot() {
            Ok(snapshot) => snapshot,
            Err(error) => { self.interop_error = Some(error.to_string()); return false; }
        };
        let document = match handshake_rich_document_model::from_json_value(snapshot.content_json()) {
            Ok(document) => document,
            Err(error) => { self.interop_error = Some(error.to_string()); return false; }
        };
        let inline_references = handshake_rich_editor_links::tag_menu::collect_tag_references(&document);
        let tag_payload = self.tag_edge_payload_for_references(&inline_references);
        let Some(save) = self.save.as_mut() else {
            self.deferred_shared_save_request = true;
            return false;
        };
        let document_id = save.document_id().to_owned();
        let doc_version = save.doc_version;
        let attempt = owner.with_save_gate(|gate| save.request_save(snapshot, gate));
        let refused = attempt.is_none()
            && !save.is_saving() && !save.has_conflict() && !save.requires_recovery();
        if let Some(attempt) = attempt {
            self.pending_tag_edge_intent = Some(handshake_rich_editor_links::tag_menu::TagEdgeIntent {
                document_id, doc_version, payload: tag_payload, inline_references,
                dispatch_blocked_on: handshake_rich_editor_links::tag_menu::TAG_EDGE_DISPATCH_BLOCKER,
            });
            handshake_rich_editor_saving::SaveManager::launch_admitted(attempt);
        }
        !refused
    }

    /// Store an edit that still waits for the draft debounce, because the note or the app is being left.
    /// The returned task ends when the answer is there.
    pub fn send_waiting_draft(&mut self) -> Option<tokio::task::JoinHandle<()>> {
        if !self.draft.as_ref().is_some_and(|draft| draft.has_waiting_edit()) {
            return None;
        }
        let document = self.document_snapshot().ok()?;
        let content = handshake_rich_document_model::doc_json::to_content_json_value(&document);
        self.draft.as_mut()?.send_upsert(content)
    }

    /// Takes in finished saves, loads and drafts, and starts what follows from them.
    pub fn drain_saves(&mut self) -> DrainedSave {
        self.mark_document_dirty();
        let owner = self.document_owner();
        let mut drained = DrainedSave::default();
        let mut next_attempt = None;
        let mut reopen_load = None;
        let mut draft_cleanup = None;
        owner.with_save_gate(|gate| {
            if let Some(transition) = self.save.as_mut().map(|save| save.drain(gate)) {
                next_attempt = transition.next_attempt;
                drained.applied = transition.outcome.is_some();
                drained.outcome = transition.outcome;
            }
            if let (Some(SaveOutcome::Saved { doc_version, saved_snapshot, .. }), Some(draft)) =
                (&drained.outcome, self.draft.as_mut())
            {
                draft_cleanup = draft.prepare_clear_after_save(saved_snapshot, *doc_version, gate);
            }
            if let Some(save) = self.save.as_mut() {
                drained.applied |= save.drain_recovery(gate).is_some();
            }
            if let Some(draft) = self.draft.as_mut() {
                let (attempt, offered) = draft.poll_recovery(gate, self.save.as_ref());
                reopen_load = attempt;
                drained.applied |= offered;
            }
        });
        if let Some(attempt) = reopen_load {
            DraftManager::launch_mount_load(attempt);
        }
        if let Some(attempt) = next_attempt {
            SaveManager::launch_admitted(attempt);
        }
        if let Some(action) = draft_cleanup {
            DraftManager::launch_clear(action);
        }
        if let Some(outcome) = &drained.outcome {
            self.settle_stage_embed(outcome);
        }
        drained
    }

    /// Sends the draft when the user paused long enough and no save runs.
    pub fn send_due_draft(&mut self, now: Instant) -> DraftStep {
        let saving = self.save.as_ref().is_some_and(|save| save.is_saving());
        if self.draft.is_none() {
            return DraftStep::default();
        }
        let Ok(document) = self.document_snapshot() else { return DraftStep::default() };
        let content = handshake_rich_document_model::doc_json::to_content_json_value(&document);
        let Some(draft) = self.draft.as_mut() else { return DraftStep::default() };
        let sent = draft.maybe_upsert(content, now, saving);
        DraftStep { sent, waiting: draft.banner_visible() || saving }
    }

    /// Whether the server's version has to be read before the user can choose: after a save with an unknown
    /// result, and after typing on during a conflict.
    pub fn server_version_needed(&self) -> (bool, bool) {
        let Some(save) = self.save.as_ref() else { return (false, false) };
        self.document_owner.with_save_gate(|gate| {
            (
                save.requires_recovery() && !save.recovery_choice_ready(gate),
                save.conflict_refresh_required(gate),
            )
        })
    }

    pub fn read_server_version(&mut self) {
        let (recovery, refresh) = self.server_version_needed();
        let owner = self.document_owner();
        let snapshot = if refresh { owner.save_snapshot().ok() } else { None };
        let attempt = owner.with_save_gate(|gate| {
            let save = self.save.as_mut()?;
            if recovery {
                save.request_recovery_load(gate)
            } else {
                save.request_conflict_refresh(snapshot?, gate)
            }
        });
        if let Some(attempt) = attempt {
            SaveManager::launch_recovery_load(attempt);
        }
    }

    /// Carries out what the user chose for two versions of the note. True when the server's text was taken.
    pub fn answer_conflict(&mut self, choice: ConflictOutcome) -> bool {
        let owner = self.document_owner();
        let snapshot = match choice {
            ConflictOutcome::None => return false,
            ConflictOutcome::ConfirmKeepYours => owner.save_snapshot().ok(),
            _ => None,
        };
        let mut attempt = None;
        let mut server_taken = false;
        owner.with_save_gate(|gate| {
            let Some(save) = self.save.as_mut() else { return };
            match choice {
                ConflictOutcome::None => {}
                ConflictOutcome::RequestKeepYours => {
                    save.request_keep_yours(gate);
                }
                ConflictOutcome::ConfirmKeepYours => {
                    attempt = snapshot.and_then(|snapshot| save.confirm_keep_yours(snapshot, gate));
                }
                ConflictOutcome::CancelKeepYours => save.cancel_keep_yours(gate),
                ConflictOutcome::KeepServer => {
                    if let Some(content) = save.keep_server(gate) {
                        if let Some(draft) = self.draft.as_mut() {
                            draft.recheck_after_keep_server(&content, gate);
                        }
                        self.selection = Selection::caret(DocPosition::new(vec![0, 0], 0));
                        server_taken = true;
                    }
                }
            }
        });
        if let Some(attempt) = attempt {
            SaveManager::launch_admitted(attempt);
        }
        if server_taken {
            self.discard_stage_embed();
        }
        server_taken
    }

    /// The server's version and the person's, while a choice between them can be made.
    pub fn conflict_versions(&self) -> Option<(&serde_json::Value, &serde_json::Value)> {
        match &self.save.as_ref()?.state {
            SaveState::Conflict { server, local_content } | SaveState::ConfirmKeepYours { server, local_content } =>
                Some((server.content_json.as_ref()?, local_content)),
            _ => None,
        }
    }

    /// Puts `merged`, made from `versions` of [`Self::conflict_versions`], into the note and saves it on top of the
    /// server's version. Changes nothing when the versions are others by now, or when it gives an error.
    pub fn save_merge(
        &mut self,
        versions: (&serde_json::Value, &serde_json::Value),
        merged: Vec<BlockNode>,
    ) -> Result<(), String> {
        if self.server_version_needed() != (false, false) || self.conflict_versions() != Some(versions) {
            return Err("The note or the server's version changed since this merge was opened.".to_owned());
        }
        let mut document = from_json_value(versions.0).map_err(|error| error.to_string())?;
        document.children = merged.into_iter().map(Child::Block).collect();
        handshake_rich_editor_block_identity::separate_repeated_ids(&mut document).map_err(|error| error.to_string())?;
        let document = handshake_rich_editor_document_state::editable_document(document);
        self.answer_conflict(ConflictOutcome::CancelKeepYours);
        if !self.answer_conflict(ConflictOutcome::KeepServer) {
            return Err("The server's version could not be taken as the base of the merged note.".to_owned());
        }
        let edit = self
            .edit_document(|current, history| {
                *current = document;
                *history = UndoManager::new();
                Ok::<_, Infallible>(())
            })
            .map_err(|_| "The note now holds the server's version. The merged text below was not put in; copy it from here.".to_owned())?;
        self.selection = Selection::caret(DocPosition::new(vec![0, 0], 0));
        // Both versions were looked at, so the person is not asked about their own once more.
        if let Some(draft) = self.draft.as_mut() {
            draft.dismiss_banner();
        }
        if edit.content_changed {
            self.request_save_for_host();
        }
        Ok(())
    }

    /// Carries out what the user chose for a text that was never saved.
    pub fn answer_draft_offer(&mut self, choice: DraftBannerOutcome) {
        match choice {
            DraftBannerOutcome::None => {}
            DraftBannerOutcome::Restore => {
                let Some(content) = self.draft.as_ref().and_then(|draft| draft.restore_draft()) else { return };
                let Ok(draft_document) = from_json_value(&content) else { return };
                let restored = self.edit_document(|document, history| {
                    *document = handshake_rich_editor_document_state::editable_document(draft_document);
                    *history = UndoManager::new();
                    Ok::<_, Infallible>(())
                });
                // Keep the offer until the document really took the text.
                if restored.is_err() {
                    return;
                }
                self.selection = Selection::caret(DocPosition::new(vec![0, 0], 0));
                if let Some(draft) = self.draft.as_mut() {
                    draft.dismiss_banner();
                }
            }
            DraftBannerOutcome::Discard => {
                if let Some(draft) = self.draft.as_mut() {
                    draft.discard_draft();
                }
            }
            DraftBannerOutcome::Dismiss => {
                if let Some(draft) = self.draft.as_mut() {
                    draft.dismiss_banner();
                }
            }
        }
    }
}
