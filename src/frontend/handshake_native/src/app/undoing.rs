//! Which document undo and redo are for.

use super::*;

impl HandshakeApp {
    /// Resolve the current MT-035 local undo target from shell pane focus first. `active_pane` covers
    /// every mounted surface (Code, Rich, Graph, Canvas, Atelier, Stage-hosting panes), whereas the
    /// editor widgets' bus focus publication covers only editor-owned/pop-out focus. Preferring the shell
    /// pane prevents stale Code/Rich ownership from stealing a Canvas/Stage undo after focus moves.
    pub(super) fn undo_target_pane(&self, ctx: &egui::Context) -> Option<PaneId> {
        let bus = crate::interop::InteractionBus::get_or_init(ctx);
        let bus_owner =
            crate::interop::InteractionBus::with_try_lock(&bus, |b| b.focus_owner().cloned())
                .flatten();
        if let Some(popped_out) = self.focused_popout_pane(ctx) {
            return Some(popped_out);
        }
        if let Some((view_id, _)) = self.focused_handpick_note_binding() {
            return Some(Arc::from(view_id));
        }
        self.panes.active.clone().or(bus_owner)
    }

    /// The undo key of the document `pane_id` shows.
    pub(super) fn undo_document_in(&self, pane_id: &PaneId) -> Option<PaneId> {
        let state = match self.editor_target_for_pane(pane_id)? {
            ActiveEditorTarget::Code => {
                return Some(self.code_panel_in(Some(pane_id)).1.undo_key());
            }
            ActiveEditorTarget::Rich => match self.note_view_in(pane_id) {
                Some((_, document_id)) => self
                    .editor_mounts
                    .rich_documents
                    .canonical_state_for_document(&document_id)?,
                None => self.editor_mounts.rich_documents.base_state(),
            },
        };
        let key = state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .document_owner()
            .undo_key();
        Some(key)
    }

    /// Tell the undo scope which document every pane shows, so Undo reaches no document out of sight.
    pub(super) fn publish_undo_documents(&self, ctx: &egui::Context) {
        let shown: Vec<_> = self
            .panes
            .bars
            .keys()
            .cloned()
            .chain(self.focused_handpick_note_binding().map(|(view, _)| Arc::from(view)))
            .map(|pane_id: PaneId| {
                let document = self.undo_document_in(&pane_id);
                (pane_id, document)
            })
            .collect();
        let bus = crate::interop::InteractionBus::get_or_init(ctx);
        crate::interop::InteractionBus::with_try_lock(&bus, |b| {
            for (pane_id, document) in shown {
                b.show_undo_document(&pane_id, document);
            }
        });
    }

    /// Drop the undo history of a document that was closed.
    pub(super) fn forget_undo_document(&self, document: &PaneId) {
        if let Some(ctx) = &self.frame_ctx {
            let bus = crate::interop::InteractionBus::get_or_init(ctx);
            crate::interop::InteractionBus::with_try_lock(&bus, |b| {
                b.forget_undo_document(document);
            });
        }
    }

    pub(super) fn undo_target_is_cross_only(&self, pane_id: &PaneId) -> bool {
        self.pane_type_for(pane_id)
            .as_ref()
            .is_some_and(Self::undo_surface_is_cross_only)
    }

    pub(super) fn undo_surface_is_cross_only(pane_type: &PaneType) -> bool {
        matches!(pane_type, PaneType::AtelierEditor)
            || matches!(
                pane_type,
                PaneType::Placeholder(label)
                    if label == crate::editor_pane_factories::STAGE_PANE_LABEL
            )
    }

    /// WP-KERNEL-012 MT-069: whether the MT-035 unified-undo scope has an undoable action for the focused
    /// pane (or the cross-pane ring) — the live ENABLE PREDICATE for EDIT > Undo. Reads the SAME shared
    /// InteractionBus scope the keyboard Undo path mutates, so menu/keyboard enable state cannot diverge
    /// (RISK-002 / RISK-006). A contended bus lock reports `false` for this frame (re-evaluated next frame).
    pub(super) fn editor_can_undo(&self, ctx: &egui::Context) -> bool {
        let bus = crate::interop::InteractionBus::get_or_init(ctx);
        let target = self.undo_target_pane(ctx);
        let cross_only = target
            .as_ref()
            .is_some_and(|pane| self.undo_target_is_cross_only(pane));
        crate::interop::InteractionBus::with_try_lock(&bus, |b| {
            let local = !cross_only
                && target
                    .as_ref()
                    .map(|p| b.undo_scope().can_undo_local(p))
                    .unwrap_or(false);
            local || b.undo_scope().can_undo_cross_pane()
        })
        .unwrap_or(false)
    }

    pub(super) fn editor_can_cross_pane_undo(&self, ctx: &egui::Context) -> bool {
        let bus = crate::interop::InteractionBus::get_or_init(ctx);
        crate::interop::InteractionBus::with_try_lock(&bus, |b| {
            b.undo_scope().can_undo_cross_pane() || b.undo_scope().cross_pane_async_pending()
        })
        .unwrap_or(false)
    }

    /// WP-KERNEL-012 MT-069: whether the MT-035 unified-undo scope has a redoable action for the focused
    /// pane — the live ENABLE PREDICATE for EDIT > Redo (mirror of [`editor_can_undo`]).
    pub(super) fn editor_can_redo(&self, ctx: &egui::Context) -> bool {
        let bus = crate::interop::InteractionBus::get_or_init(ctx);
        let target = self.undo_target_pane(ctx);
        let cross_only = target
            .as_ref()
            .is_some_and(|pane| self.undo_target_is_cross_only(pane));
        crate::interop::InteractionBus::with_try_lock(&bus, |b| {
            let local = !cross_only
                && target
                    .as_ref()
                    .map(|p| b.undo_scope().can_redo_local(p))
                    .unwrap_or(false);
            local || b.undo_scope().can_redo_cross_pane()
        })
        .unwrap_or(false)
    }

    /// MT-035 operator-facing inspector: the last ten focused-pane and cross-pane undo entries from the
    /// one shared scope. This is opened by both the static command palette and Edit menu command.
    pub(super) fn render_undo_history_inspector(&mut self, ctx: &egui::Context) {
        if !self.undo_history_open {
            return;
        }
        let bus = crate::interop::InteractionBus::get_or_init(ctx);
        let target = self.undo_target_pane(ctx);
        let cross_only = target
            .as_ref()
            .is_some_and(|pane| self.undo_target_is_cross_only(pane));
        let snapshot = crate::interop::InteractionBus::with_try_lock(&bus, |b| {
            let pane = target;
            let (local, cross) = if cross_only {
                (
                    Vec::new(),
                    b.undo_scope().history_preview(&Arc::<str>::from(""), 10).1,
                )
            } else {
                pane.as_ref()
                    .map(|pane| b.undo_scope().history_preview(pane, 10))
                    .unwrap_or_else(|| {
                        (
                            Vec::new(),
                            b.undo_scope().history_preview(&Arc::<str>::from(""), 10).1,
                        )
                    })
            };
            (pane.map(|pane| pane.to_string()), local, cross)
        });
        let mut open = self.undo_history_open;
        centred(ctx, egui::Window::new("Undo History"))
            .id(egui::Id::new("undo-history-inspector"))
            .open(&mut open)
            .resizable(true)
            .show(ctx, |ui| match snapshot {
                Some((pane, local, cross)) => {
                    ui.heading(format!(
                        "Local — {}",
                        pane.as_deref().unwrap_or("no focused pane")
                    ));
                    if local.is_empty() {
                        ui.label("No local undo entries.");
                    } else {
                        for (index, description) in local.iter().enumerate() {
                            ui.label(format!("{}. {description}", index + 1));
                        }
                    }
                    ui.separator();
                    ui.heading("Cross-pane");
                    if cross.is_empty() {
                        ui.label("No cross-pane undo entries.");
                    } else {
                        for (index, description) in cross.iter().enumerate() {
                            ui.label(format!("{}. {description}", index + 1));
                        }
                    }
                }
                None => {
                    ui.label("Undo history is temporarily unavailable; retry next frame.");
                }
            });
        self.undo_history_open = open;
    }

    /// MT-035 V4: persistent mounted status for the unified undo scope. The compact label keeps the
    /// operator informed while the full identity/count/transition object is projected into this same
    /// stable AccessKit node for Argus.
    pub(super) fn mt035_undo_status_segment(&self, ui: &mut egui::Ui, ctx: &egui::Context) {
        let baseline = self.undo_baseline(ctx);
        let bus = crate::interop::InteractionBus::get_or_init(ctx);
        let transition = crate::interop::InteractionBus::with_try_lock(&bus, |bus| {
            bus.last_undo_transition().cloned()
        })
        .flatten();
        let text = if let Some(pending) = baseline.pending.as_ref() {
            format!("Undo pending: {}", pending.description)
        } else if let Some(transition) = transition.as_ref() {
            let state = if transition.result.ok {
                match transition.operation {
                    crate::interop::interaction_bus::UndoTransitionOperation::CompensationSettled => {
                        "settled"
                    }
                    crate::interop::interaction_bus::UndoTransitionOperation::CompensationCancelled => {
                        "cancelled"
                    }
                    crate::interop::interaction_bus::UndoTransitionOperation::LocalUndo => "local",
                    crate::interop::interaction_bus::UndoTransitionOperation::CrossPaneUndo => "cross",
                }
            } else {
                "blocked"
            };
            format!(
                "Undo {state}: local {} · cross {}",
                baseline.local_count, baseline.cross_count
            )
        } else {
            format!(
                "Undo: local {} · cross {}",
                baseline.local_count, baseline.cross_count
            )
        };
        let state_value = self.undo_state_value(ctx);
        let response = ui
            .add(egui::Label::new(
                egui::RichText::new(&text).color(self.current_theme.palette().text_subtle),
            ))
            .on_hover_text(&state_value);
        ui.ctx().accesskit_node_builder(response.id, |node| {
            node.set_role(egui::accesskit::Role::Status);
            node.set_author_id(observed_actions::UNDO_STATE_AUTHOR_ID.to_owned());
            node.set_label(text);
            node.set_value(state_value);
        });
    }
}
