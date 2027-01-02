//! Opens the work packet or the microtask that a link in a note names, and tells the flight recorder about it.

use handshake_app_state_locus::{LocusRef, LocusRefKind};

use super::{routed_locus_ref, HandshakeApp};
use crate::event_emitter::{dispatch_event_from_frame, native_editor_actor_id, NativeEditorEvent};
use crate::quick_switcher::{NavDispatchOutcome, ShellNavigator};

const PANE: &str = "pane-rich";

impl HandshakeApp {
    pub(super) fn open_locus(&mut self, ctx: &egui::Context, reference: &LocusRef) -> NavDispatchOutcome {
        self.record_locus(ctx, reference.clone());
        let outcome = match reference.kind {
            LocusRefKind::WorkPacket => ShellNavigator::open_work_packet(self, &reference.id),
            LocusRefKind::Microtask => ShellNavigator::open_micro_task(self, &reference.id, None),
        };
        // A model that clicked the link waits for exactly this record to be opened.
        if matches!(outcome, NavDispatchOutcome::Opened { .. }) {
            self.observed.routed_locus = Some(routed_locus_ref(reference));
        }
        outcome
    }

    /// The entries say that the record exists and which notes link to it, so both are asked first.
    fn record_locus(&self, ctx: &egui::Context, reference: LocusRef) {
        let workspace = self.active_project_id.clone();
        if workspace.trim().is_empty() {
            return;
        }
        let (backend, ctx) = (self.loom_backend(), ctx.clone());
        self.any_runtime().spawn(async move {
            let (uri, actor) = (reference.to_uri(), native_editor_actor_id(PANE));
            if let Err(error) = handshake_backend_locus::find(&backend, &workspace, &reference).await {
                return tracing::warn!(locus = %uri, %error, "the record of a link was not found");
            }
            let kind = reference.kind.target_kind();
            let found = NativeEditorEvent::locus_ref_resolved(&uri, kind, &reference.id, PANE, &actor, &workspace);
            dispatch_event_from_frame(&ctx, found);
            match handshake_backend_locus::notes(&backend, &workspace, &reference).await {
                Ok(notes) if notes.is_empty() => {}
                Ok(notes) => {
                    let linked = NativeEditorEvent::locus_reverse_lookup(&uri, notes, PANE, &actor, &workspace);
                    dispatch_event_from_frame(&ctx, linked);
                }
                Err(error) => tracing::warn!(locus = %uri, %error, "the notes that link to a record were not found"),
            }
            ctx.request_repaint();
        });
    }
}
