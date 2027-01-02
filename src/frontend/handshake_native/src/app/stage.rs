//! Between the Stage crate and the egui host: sending something to Stage, and its capture back into a note or a canvas.

use std::collections::BTreeSet;
use std::sync::{mpsc, MutexGuard};
use std::time::{Duration, Instant};

use handshake_app_state_stage::{Act, Answer, Ask, Embedded, Inputs};

use super::HandshakeApp;
use crate::editor_pane_factories::{placeholder_pane_type, STAGE_PANE_LABEL};
use crate::event_emitter::{
    dispatch_event_from_frame, native_editor_actor_id, EmitError, NativeEditorEvent, NativeEditorEventEmitter,
};
use crate::graph::canvas_board::CanvasEvent;
use crate::interop::interaction_bus::PendingStageRouteError;
use crate::interop::{InteractionBus, PendingStageRoute};
use crate::pane_registry::{PaneId, PaneType};
use crate::rich_editor::document_model::node::HsLinkNode;
use crate::rich_editor::renderer::rich_editor_widget::StageEmbedSaveCompletion;
use crate::stage_pane::{push_route_to_stage_undo, StageContent, StagePane, Target};

const PALETTE_ROUTE: &str = "command-palette.option.hs-stage-palette-route";
const CAPTURE_REF_KIND: &str = "stage_capture";
const NO_NOTE: &str = "Route to Stage unavailable: activate a saved rich document first.";
const RECORDER_LIMIT: Duration = Duration::from_secs(10);

enum Arrived {
    Embed(Answer),
    Route { receipt: NativeEditorEvent, emitter: NativeEditorEventEmitter, recorded: bool },
}

pub(super) struct StageHost {
    sender: mpsc::Sender<Arrived>,
    arrived: mpsc::Receiver<Arrived>,
    /// The recorder of the workspace in which the capture was started.
    emitter: Option<NativeEditorEventEmitter>,
}

impl Default for StageHost {
    fn default() -> Self {
        let (sender, arrived) = mpsc::channel();
        Self { sender, arrived, emitter: None }
    }
}

/// What the open notes say about a capture that is being saved in one of them.
#[derive(Default)]
pub(super) struct NoteSaves {
    pub(super) done: Vec<StageEmbedSaveCompletion>,
    pub(super) waiting: bool,
}

fn emitter_of(ctx: &egui::Context, workspace: &str) -> Option<NativeEditorEventEmitter> {
    let bus = InteractionBus::get_or_init(ctx);
    InteractionBus::with_try_lock(&bus, |bus| {
        bus.event_emitter().filter(|emitter| emitter.workspace_id() == workspace).cloned()
    })
    .flatten()
}

fn event_about(embedded: &Embedded) -> NativeEditorEvent {
    let pane = embedded.target.pane();
    NativeEditorEvent::stage_embed_back_correlated(
        &embedded.artifact.id,
        pane,
        &embedded.artifact.sha256,
        &embedded.artifact.manifest,
        &embedded.action,
        native_editor_actor_id(pane),
        &embedded.workspace,
    )
}

/// The link in the note. It carries the proof of what was captured.
fn link_to(embedded: &Embedded) -> HsLinkNode {
    let artifact = &embedded.artifact;
    let mut link = HsLinkNode::new(CAPTURE_REF_KIND, artifact.id.clone(), artifact.label.clone());
    link.provenance = Some(serde_json::json!({
        "source": CAPTURE_REF_KIND,
        "artifact_id": artifact.id,
        "sha256": artifact.sha256,
        "manifest_ref": artifact.manifest,
    }));
    link
}

impl HandshakeApp {
    pub(super) fn stage(&self) -> MutexGuard<'_, StagePane> {
        self.stage_pane.lock().unwrap_or_else(|error| error.into_inner())
    }

    /// Shows the one Stage tab, and remembers the note or the canvas that the person came from.
    pub(super) fn open_stage_surface(&mut self, ctx: &egui::Context) {
        if let Some(target) = self.stage_target() {
            self.stage().acts.push(Act::From(target));
        }
        let stage = placeholder_pane_type(STAGE_PANE_LABEL);
        if !self.activate_unique_stage_tab(&stage) {
            self.open_content_on_active_pane(stage, None);
        }
        ctx.request_repaint();
    }

    fn stage_target(&self) -> Option<Target> {
        let pane_id = self.active_pane.as_ref()?;
        let tab = self.tab_bar_states.get(pane_id)?.active()?;
        let filled = |id: &String| !id.trim().is_empty();
        let pane = pane_id.to_string();
        if tab.pane_type == placeholder_pane_type(STAGE_PANE_LABEL) {
            return None;
        }
        if tab.pane_type != PaneType::AtelierEditor {
            return self.active_rich_document_id().filter(filled).map(|document| Target::Note { pane, document });
        }
        let canvas = tab.content_id.clone().filter(filled).or_else(|| self.shown_canvas().filter(filled))?;
        Some(Target::Canvas { pane, canvas })
    }

    fn shown_canvas(&self) -> Option<String> {
        let view = self.editor_mounts.secondary.canvas.view.lock().ok()?;
        Some(view.canvas_block_id.clone())
    }

    fn stage_target_is_open(&self, target: &Target) -> bool {
        let Some(bar) = self.tab_bar_states.get(&PaneId::from(target.pane())) else { return false };
        match target {
            Target::Note { document, .. } => bar.tabs.iter().any(|tab| {
                tab.pane_type == PaneType::LoomWikiPage && tab.content_id.as_deref() == Some(document.as_str())
            }),
            Target::Canvas { canvas, .. } => {
                bar.tabs.iter().any(|tab| tab.pane_type == PaneType::AtelierEditor)
                    && self.shown_canvas().as_ref() == Some(canvas)
            }
        }
    }

    /// Keeps the first Stage tab and closes the others. A model finds Stage under one name.
    fn activate_unique_stage_tab(&mut self, stage: &PaneType) -> bool {
        let panes: BTreeSet<PaneId> = self.tab_bar_states.keys().cloned().collect();
        let mut kept = None;
        for pane in panes {
            let Some(bar) = self.tab_bar_states.get_mut(&pane) else { continue };
            let mut found: Vec<usize> = (0..bar.tabs.len())
                .filter(|&index| bar.tabs[index].pane_type == *stage && bar.tabs[index].content_id.is_none())
                .collect();
            let first = (kept.is_none() && !found.is_empty()).then(|| found.remove(0));
            for index in found.into_iter().rev() {
                let _ = bar.take_tab(index);
            }
            if let Some(index) = first {
                bar.activate(index);
                kept = Some(pane);
            }
        }
        let is_there = kept.is_some();
        if is_there {
            self.active_pane = kept;
        }
        is_there
    }

    pub(super) fn drive_stage(&mut self, ctx: &egui::Context, saves: NoteSaves) {
        let mut answer = None;
        while let Ok(arrived) = self.stage.arrived.try_recv() {
            match arrived {
                // There is never more than one.
                Arrived::Embed(arrived) => answer = Some(arrived),
                Arrived::Route { receipt, emitter, recorded } => {
                    if recorded {
                        self.tell_extensions(ctx, &receipt, &emitter);
                    }
                    self.stage().record.answered(&receipt.event_id, recorded, Instant::now());
                    ctx.request_repaint();
                }
            }
        }
        let mut acts = self.stage_saves(saves);
        loop {
            let asked = {
                let mut pane = self.stage();
                acts.append(&mut pane.acts);
                acts.iter().any(|act| matches!(act, Act::Embed { .. })) && pane.embed.is_unrecorded()
            };
            if asked {
                self.stage.emitter = None;
            }
            let inputs = Inputs {
                now: Instant::now(),
                workspace: &self.active_project_id,
                is_open: &|target| self.stage_target_is_open(target),
            };
            let update = self.stage().embed.update(std::mem::take(&mut acts), answer.take(), &inputs);
            if update.changed {
                ctx.request_repaint();
            }
            if let Some(at) = update.wake {
                ctx.request_repaint_after(at.saturating_duration_since(Instant::now()));
            }
            if let Some(embedded) = update.on_canvas {
                dispatch_event_from_frame(ctx, event_about(&embedded));
                if let Ok(mut events) = self.editor_mounts.secondary.canvas.events.lock() {
                    events.push(CanvasEvent::Retry);
                }
            }
            match update.ask {
                Some(Ask::Insert(embedded)) => match self.insert_capture(&embedded) {
                    Ok(()) => return,
                    Err(reason) => acts.push(Act::Lost(reason)),
                },
                Some(ask) => return self.ask_for_stage(ctx, ask),
                None => return,
            }
        }
    }

    fn stage_saves(&self, saves: NoteSaves) -> Vec<Act<NativeEditorEvent>> {
        let Some(embedded) = self.stage().embed.saving().cloned() else { return Vec::new() };
        if saves.done.is_empty() && !saves.waiting {
            return vec![Act::Lost("the note was closed before the capture in it was saved".to_owned())];
        }
        let act = |done| match done {
            StageEmbedSaveCompletion::Persisted => Act::Saved(event_about(&embedded)),
            StageEmbedSaveCompletion::Failed(reason) if saves.waiting => Act::SaveFailed(reason),
            StageEmbedSaveCompletion::Failed(reason) => Act::Lost(reason),
        };
        saves.done.into_iter().map(act).collect()
    }

    fn insert_capture(&self, embedded: &Embedded) -> Result<(), String> {
        let Target::Note { pane, document } = &embedded.target else {
            return Err("only a note takes a capture this way".to_owned());
        };
        self.editor_mounts.rich_documents.insert_stage_embed_at_view_and_request_canonical_save(
            document,
            pane,
            link_to(embedded),
        )
    }

    fn ask_for_stage(&mut self, ctx: &egui::Context, ask: Ask<NativeEditorEvent>) {
        let (backend, sender, repaint) = (self.loom_backend(), self.stage.sender.clone(), ctx.clone());
        let emitter = match &ask {
            Ask::Capture { workspace, .. } => {
                self.stage.emitter = emitter_of(ctx, workspace);
                None
            }
            Ask::Record(event) => {
                if self.stage.emitter.is_none() {
                    self.stage.emitter = emitter_of(ctx, &event.workspace_id);
                }
                self.stage.emitter.clone()
            }
            _ => None,
        };
        self.any_runtime().spawn(async move {
            use handshake_backend_stage as calls;
            let answer = match ask {
                Ask::Capture { workspace, capture, canvas } => {
                    Answer::Captured(calls::capture(&backend, &workspace, &capture, canvas).await)
                }
                Ask::TakeBack { board, created, artifact, action } => {
                    Answer::TakenBack(calls::take_back(&backend, &board, &created, &artifact, &action).await)
                }
                Ask::Record(event) => Answer::Recorded(record(emitter, event).await),
                Ask::Insert(_) => return,
            };
            if sender.send(Arrived::Embed(answer)).is_ok() {
                repaint.request_repaint();
            }
        });
    }

    fn tell_extensions(&self, ctx: &egui::Context, event: &NativeEditorEvent, emitter: &NativeEditorEventEmitter) {
        let bus = InteractionBus::get_or_init(ctx);
        let bus = bus.lock().unwrap_or_else(|error| error.into_inner());
        bus.surface_registry().dispatch_event_emitted(event, emitter);
    }

    /// Sends the entry about what is on Stage until the flight recorder has it.
    pub(super) fn record_stage_route(&mut self, ctx: &egui::Context) {
        let (event, wake) = self.stage().record.update(Instant::now());
        if let Some(at) = wake {
            ctx.request_repaint_after(at.saturating_duration_since(Instant::now()));
        }
        let Some(event) = event else { return };
        let Some(emitter) = emitter_of(ctx, &event.workspace_id) else {
            self.stage().record.answered(&event.event_id, false, Instant::now());
            return ctx.request_repaint_after(Duration::from_secs(1));
        };
        let (sender, repaint) = (self.stage.sender.clone(), ctx.clone());
        self.any_runtime().spawn(async move {
            let recorded = emitter.emit_persisted(event.clone(), RECORDER_LIMIT).await.is_ok();
            if sender.send(Arrived::Route { receipt: event, emitter, recorded }).is_ok() {
                repaint.request_repaint();
            }
        });
    }

    /// Puts what was sent on Stage. It waits while the entry about the previous one is not recorded.
    pub(super) fn take_stage_route(&mut self, ctx: &egui::Context, route: PendingStageRoute) {
        if self.stage().record.waiting().is_some() {
            return;
        }
        if let Some(receipt) = self.commit_stage_route(ctx, &route) {
            self.note_stage_route(&route, &receipt);
            self.stage().record.keep(receipt, Instant::now());
            self.record_stage_route(ctx);
        }
        self.open_stage_surface(ctx);
    }

    fn commit_stage_route(&self, ctx: &egui::Context, route: &PendingStageRoute) -> Option<NativeEditorEvent> {
        let mut pane = self.stage();
        let bus = InteractionBus::get_or_init(ctx);
        let taken = InteractionBus::with_try_lock(&bus, |bus| {
            let receipt = bus.ack_pending_stage_route(&route.receipt.event_id)?.receipt;
            let previous = pane.stage.clone();
            pane.stage.show(route.content.clone(), route.causal_action_id.clone());
            pane.acts.push(Act::Shown);
            let name = format!("sending {} to Stage", route.content.notice_name());
            push_route_to_stage_undo(bus, &self.stage_pane, previous, pane.stage.clone(), name);
            Some(receipt)
        });
        if taken.is_none() {
            ctx.request_repaint();
        }
        taken.flatten()
    }

    fn note_stage_route(&mut self, route: &PendingStageRoute, receipt: &NativeEditorEvent) {
        let action = route.causal_action_id.as_deref().unwrap_or("uncorrelated");
        let observed = &mut self.observed.stage_action;
        if !observed.matches_route_success(&receipt.event_id, action) {
            return;
        }
        let Some(target) = observed.target().map(str::to_owned) else { return };
        let detail = serde_json::json!({
            "route_receipt_event_id": receipt.event_id,
            "flight_recorder_action": receipt.action.as_str(),
            "causal_action_id": action,
            "actor_id": receipt.actor_id,
            "workspace_id": receipt.workspace_id,
            "content_kind": route.content_kind,
            "content_summary": route.content.summary(),
        });
        observed.applied_for(&target, detail.to_string());
    }

    pub(super) fn take_stage_error(&mut self, ctx: &egui::Context, error: PendingStageRouteError) {
        let observed = &mut self.observed.stage_action;
        if observed.target() == Some(PALETTE_ROUTE)
            && observed.matches_route_error(&error.request_id, &error.causal_action_id)
        {
            let detail = serde_json::json!({
                "typed_outcome": "route_unavailable",
                "route_error_request_id": error.request_id,
                "causal_action_id": error.causal_action_id,
                "correlation_generation": observed.generation(),
                "stage_content": "empty",
                "stage_visible_value": "(nothing routed to Stage)",
            });
            observed.failed_for(PALETTE_ROUTE, error.message.clone(), detail.to_string());
        }
        self.stage().fail(error.message);
        self.open_stage_surface(ctx);
    }

    /// The command "Route to Stage": the selection of the open note, or the whole note.
    pub(super) fn route_to_stage(&mut self, ctx: &egui::Context) -> bool {
        let target = self
            .dispatched_target()
            .filter(|target| target == "menu.editors.route-to-stage" || target == PALETTE_ROUTE);
        let content = self.active_rich_state().lock().ok().and_then(|state| state.stage_route_content());
        let action = format!("stage-route-{}", uuid::Uuid::now_v7().simple());
        let pane = self.active_pane.as_ref().map_or_else(|| "stage-route-source".to_owned(), ToString::to_string);
        let route = content.map(|content| {
            let kind = content.kind();
            PendingStageRoute::new(content, kind, Some(action.clone()), pane, self.active_project_id.clone())
        });
        let bus = InteractionBus::get_or_init(ctx);
        let sent = InteractionBus::with_try_lock(&bus, |bus| {
            bus.register_route_to_stage_command();
            match &route {
                Some(route) => bus.admit_stage_route(ctx, route.clone()).then_some(None),
                None => bus
                    .route_to_stage_error_correlated(ctx, NO_NOTE, Some(&action))
                    .then(|| bus.pending_stage_error().cloned()),
            }
        })
        .flatten();
        if let Some(target) = target {
            self.observe_stage_route(&target, sent.as_ref(), route.as_ref(), action);
        }
        let dispatched = sent.is_some();
        if !dispatched {
            match route {
                Some(route) => self.stage().refuse(route),
                None => self.stage().fail(NO_NOTE),
            }
        }
        self.open_stage_surface(ctx);
        dispatched
    }

    fn observe_stage_route(
        &mut self,
        target: &str,
        sent: Option<&Option<PendingStageRouteError>>,
        route: Option<&PendingStageRoute>,
        action: String,
    ) {
        let (now, semantic) = (Instant::now(), self.stage_route_semantic(target));
        let observed = &mut self.observed.stage_action;
        match (sent, route) {
            (Some(None), Some(route)) => {
                observed.begin_route_success(now, target, semantic, route.receipt.event_id.clone(), action);
            }
            (Some(Some(error)), _) => {
                let (request, action) = (error.request_id.clone(), error.causal_action_id.clone());
                observed.begin_route_error(now, target, semantic, request, action);
            }
            _ => {
                observed.begin(now, target, semantic);
                let detail = serde_json::json!({ "typed_outcome": "route_busy", "stage_content": "unchanged" });
                let reason = "Route to Stage is busy; another exact request is pending.".to_owned();
                observed.failed_for(target, reason, detail.to_string());
            }
        }
    }

    /// "Route to Stage" in the menu of a document in the list on the left.
    pub(super) fn route_document_to_stage(&mut self, ctx: &egui::Context, id: String, title: String) {
        let content = StageContent::Document(crate::stage_pane::StageDocument { id, title, content: None });
        let action = format!("stage-route-{}", uuid::Uuid::now_v7().simple());
        let workspace = self.active_project_id.clone();
        let route = PendingStageRoute::new(content, "document", Some(action), "left-rail", workspace);
        let bus = InteractionBus::get_or_init(ctx);
        let sent = InteractionBus::with_try_lock(&bus, |bus| {
            bus.register_route_to_stage_command();
            bus.admit_stage_route(ctx, route.clone())
        });
        if sent != Some(true) {
            self.stage().refuse(route);
            self.open_stage_surface(ctx);
        }
    }
}

async fn record(
    emitter: Option<NativeEditorEventEmitter>,
    event: NativeEditorEvent,
) -> Result<(), (String, bool)> {
    let Some(emitter) = emitter else {
        let reason = "no live same-workspace EventLedger emitter is bound; retry after runtime rebind";
        return Err((reason.to_owned(), false));
    };
    emitter.emit_persisted(event, RECORDER_LIMIT).await.map(drop).map_err(|error| {
        let again = matches!(
            error,
            EmitError::Backpressure(_) | EmitError::Transport(_) | EmitError::PersistenceTimeout { .. }
        );
        (error.to_string(), again)
    })
}
