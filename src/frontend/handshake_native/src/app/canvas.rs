//! Between the canvas crate and the egui host: what the pane reports goes in, questions go out.

use std::collections::HashMap;
use std::sync::{mpsc, Arc, Mutex, MutexGuard};

use handshake_app_state_canvas::{Act, Answer, Board, Canvas, Change, Created, Done, Frame, Inputs, News, Question, Section, Settled};
use handshake_backend_loom::LoomBackend;
use tokio::task::JoinHandle;

use super::node_menu::NodeMenuSource;
use super::{DispatchGate, HandshakeApp, PaneType};
use crate::event_emitter::{native_editor_actor_id, NativeEditorEvent};
use crate::graph::canvas_board::{CanvasEvent, LoomCanvasBoard, DEFAULT_CARD_H, DEFAULT_CARD_W, NO_CANVAS_BLOCK_ID};
use crate::interop::InteractionBus;
use crate::undo_stack::{AsyncUndoDirection, UndoAction, UndoAsyncFn, UndoResult};

const PLACE: &str = "canvas.place-block";
const REMOVE: &str = "canvas.remove-placement";

pub(super) struct CanvasHost {
    pub(super) view: Arc<Mutex<LoomCanvasBoard>>,
    pub(super) events: Arc<Mutex<Vec<CanvasEvent>>>,
    pub(super) state: Canvas,
    acts: Vec<Act>,
    sender: mpsc::Sender<Answer>,
    answers: mpsc::Receiver<Answer>,
    /// The action in the view that waits for the answer to this change, by the number of the change.
    proofs: HashMap<u64, (String, u64)>,
    /// Views of the canvas that are on their way. Closing waits for them.
    pub(super) sends: Vec<JoinHandle<()>>,
    /// New cards whose undo step is not recorded yet.
    unrecorded: Vec<NewCard>,
    undo_sender: mpsc::Sender<Undone>,
    undone: mpsc::Receiver<Undone>,
    /// Finished undo steps that the bus had no time for.
    unfinished: Vec<Undone>,
}

struct NewCard {
    board: Board,
    created: Created,
    is_text_card: bool,
    description: String,
}

struct Undone {
    action: String,
    direction: AsyncUndoDirection,
    board: Board,
    result: Result<(), String>,
}

impl CanvasHost {
    pub(super) fn new(view: LoomCanvasBoard) -> Self {
        let (sender, answers) = mpsc::channel();
        let (undo_sender, undone) = mpsc::channel();
        Self {
            view: Arc::new(Mutex::new(view)),
            events: Arc::default(),
            state: Canvas::default(),
            acts: Vec::new(),
            sender,
            answers,
            proofs: HashMap::new(),
            sends: Vec::new(),
            unrecorded: Vec::new(),
            undo_sender,
            undone,
            unfinished: Vec::new(),
        }
    }

    pub(super) fn view(&self) -> MutexGuard<'_, LoomCanvasBoard> {
        self.view.lock().unwrap_or_else(|error| error.into_inner())
    }

    /// A card was added to this canvas outside its pane.
    pub(super) fn reload(&mut self, board: Board) {
        self.acts.push(Act::Reload(board));
    }
}

fn frame(x: f32, y: f32) -> Frame {
    Frame { x, y, w: DEFAULT_CARD_W, h: DEFAULT_CARD_H }
}

fn section(group: Option<String>) -> Section {
    group.map_or(Section::Out, Section::In)
}

impl HandshakeApp {
    pub(super) fn route_canvas_events(&mut self, events: Vec<CanvasEvent>, ctx: &egui::Context) {
        // One action of a model can be one click, so all cards of this frame share its answer.
        let gate = |app: &mut Self, action: &str, asked: bool| asked && app.begin_dispatched_action(action) == DispatchGate::RejectedStale;
        let placing = events.iter().any(|event| matches!(event, CanvasEvent::PlaceBlock { .. }));
        let removing = events.iter().any(|event| matches!(event, CanvasEvent::RemovePlacement { .. }));
        let allowed = self.editor_mounts.secondary.canvas.view().mutation_interactions_allowed();
        let (stale_place, stale_remove) = match allowed {
            true => (gate(self, PLACE, placing), gate(self, REMOVE, removing)),
            false => (false, false),
        };
        for event in events {
            let change = match event {
                CanvasEvent::NodeMenu {
                    block_id,
                    source_pane_id,
                    source_workspace_id,
                    source_canvas_block_id,
                    unresolved_link_title,
                    action,
                    ..
                } => {
                    let source = NodeMenuSource::Canvas {
                        pane_id: source_pane_id,
                        workspace_id: source_workspace_id,
                        canvas_block_id: source_canvas_block_id,
                    };
                    self.route_node_menu_action(ctx, action, &block_id, source, unresolved_link_title.as_deref());
                    continue;
                }
                CanvasEvent::Retry => {
                    self.editor_mounts.secondary.canvas.acts.push(Act::Retry);
                    continue;
                }
                _ if !allowed => {
                    self.editor_mounts.secondary.canvas.view().status =
                        "Canvas mutation blocked until an authoritative revision is loaded".to_owned();
                    continue;
                }
                CanvasEvent::PlaceBlock { .. } if stale_place => continue,
                CanvasEvent::RemovePlacement { .. } if stale_remove => continue,
                CanvasEvent::TextCardEditBlocked { placement_id, attempted_route, required_route, .. } => {
                    // The backend has no way to store the text of such a card.
                    self.editor_mounts.secondary.canvas.view().status = format!(
                        "Text-card edit NOT persisted (typed blocker, {placement_id}): \
                         attempted {attempted_route}; requires {required_route}"
                    );
                    continue;
                }
                CanvasEvent::Group { placement_ids, group_id } => {
                    let assigned = placement_ids
                        .into_iter()
                        .map(|placement| Act::Change(Change::Assign { placement, section: Section::In(group_id.clone()) }));
                    self.editor_mounts.secondary.canvas.acts.extend(assigned);
                    continue;
                }
                CanvasEvent::ResizePlacement { placement_id, w, h } => Change::Resize { placement: placement_id, w, h },
                CanvasEvent::AssignSection { placement_id, group_id } => {
                    Change::Assign { placement: placement_id, section: section(group_id) }
                }
                CanvasEvent::MovePlacement { placement_id, x, y, group_id } => {
                    Change::Move { placement: placement_id, x, y, section: section(group_id) }
                }
                CanvasEvent::PlaceBlock { placed_block_id, x, y } => {
                    Change::Place { block: placed_block_id, frame: frame(x, y) }
                }
                CanvasEvent::ResolveAtelierAndPlace { atelier_ref, x, y } => {
                    Change::PlaceAtelier { item: atelier_ref, frame: frame(x, y) }
                }
                CanvasEvent::AddCard { title, x, y } => Change::AddCard { title, frame: frame(x, y) },
                CanvasEvent::RemovePlacement { placement_id } => Change::Remove { placement: placement_id },
                CanvasEvent::SemanticEdge { source_block_id, target_block_id } => {
                    Change::Link { source: source_block_id, target: target_block_id }
                }
                CanvasEvent::VisualEdgeAdded { from_placement_id, to_placement_id } => {
                    Change::Connect { from: from_placement_id, to: to_placement_id }
                }
                CanvasEvent::RemoveEdge { edge_id } => {
                    let view = self.editor_mounts.secondary.canvas.view();
                    match view.visual_edges.iter().any(|edge| edge.visual_edge_id == edge_id) {
                        true => Change::Disconnect(edge_id),
                        false => Change::Unlink(edge_id),
                    }
                }
                CanvasEvent::ViewportChanged { pan_x, pan_y, zoom } => {
                    let view = self.editor_mounts.secondary.canvas.view();
                    let last_event = view.authoritative_event_ledger_event_id().unwrap_or_default().to_owned();
                    Change::Viewport { pan_x, pan_y, zoom, last_event }
                }
            };
            self.editor_mounts.secondary.canvas.acts.push(Act::Change(change));
        }
        ctx.request_repaint();
    }

    pub(super) fn drive_canvas(&mut self, ctx: &egui::Context, workspace: &str) {
        self.finish_canvas_undo(ctx);
        let open = self.any_tab_of_type(&PaneType::AtelierEditor);
        let canvas = &mut self.editor_mounts.secondary.canvas;
        let chosen = {
            let mut view = canvas.view();
            let chosen = view.canvas_block_id.clone();
            if open && chosen == NO_CANVAS_BLOCK_ID && view.workspace_id != workspace {
                view.begin_projection_load(workspace, chosen.clone());
            }
            Some(chosen).filter(|id| id != NO_CANVAS_BLOCK_ID)
        };
        let board = chosen.map(|canvas| Board { workspace: workspace.to_owned(), canvas });
        let acts = std::mem::take(&mut canvas.acts);
        let answers = canvas.answers.try_iter().collect();
        let update = canvas.state.update(Inputs { open, board }, acts, answers);
        for news in update.news {
            match news {
                News::Loading(board) => {
                    self.editor_mounts.secondary.canvas.view().begin_projection_load(board.workspace, board.canvas);
                }
                News::Loaded(loaded) => self.editor_mounts.secondary.canvas.view().set_authoritative_board(loaded),
                News::LoadFailed(error) => self.editor_mounts.secondary.canvas.view().fail_projection(error),
                News::Block { id, result } => {
                    if let Err(error) = &result {
                        tracing::warn!("the block {id} of a card could not be read: {error:?}");
                    }
                    self.editor_mounts.secondary.canvas.view().apply_live_block_resolution(&id, &result);
                }
                News::Settled(settled) => self.settle_canvas_change(settled),
            }
        }
        for ask in update.asks {
            self.send_canvas_question(ctx, ask);
        }
        self.record_canvas_undo(ctx);
        if update.changed {
            let canvas = &self.editor_mounts.secondary.canvas;
            canvas.view().error = canvas.state.error().map(str::to_owned);
            ctx.request_repaint();
        }
    }

    fn send_canvas_question(&mut self, ctx: &egui::Context, ask: handshake_app_state_canvas::Ask) {
        let (mut own, mut proof, mut is_viewport) = (None, None, false);
        {
            let view = self.editor_mounts.secondary.canvas.view();
            match &ask.question {
                Question::Change(Change::Place { .. }) => own = Some(PLACE),
                Question::Change(Change::Remove { placement }) => {
                    own = Some(REMOVE);
                    proof = view.pending_removal_correlation(placement);
                }
                Question::Change(Change::Viewport { pan_x, pan_y, zoom, .. }) => {
                    is_viewport = true;
                    proof = view.pending_viewport_correlation(*pan_x, *pan_y, *zoom);
                }
                _ => {}
            }
        }
        if own.is_some() && self.observed.graph_action.target() == own {
            self.observed.graph_action.await_cell(ask.number as usize);
        }
        let (backend, runtime, wake) = (self.loom_backend(), self.any_runtime(), ctx.clone());
        let canvas = &mut self.editor_mounts.secondary.canvas;
        if let Some(proof) = proof {
            canvas.proofs.insert(ask.number, proof);
        }
        let sender = canvas.sender.clone();
        let sent = runtime.spawn(async move {
            let _ = sender.send(handshake_backend_canvas::ask(&backend, ask).await);
            wake.request_repaint();
        });
        if is_viewport {
            canvas.sends.retain(|sent| !sent.is_finished());
            canvas.sends.push(sent);
        }
    }

    /// The view holds the actions of a model until their effect is proven. This hands it the receipt or the refusal.
    fn settle_canvas_change(&mut self, settled: Settled) {
        let Settled { number, board, change, result, shown, newest } = settled;
        let canvas = &mut self.editor_mounts.secondary.canvas;
        let proof = canvas.proofs.remove(&number).filter(|(action, generation)| {
            let view = canvas.view.lock().unwrap_or_else(|error| error.into_inner());
            let now = match &change {
                Change::Viewport { pan_x, pan_y, zoom, .. } => view.pending_viewport_correlation(*pan_x, *pan_y, *zoom),
                Change::Remove { placement } => view.pending_removal_correlation(placement),
                _ => None,
            };
            shown && now.as_ref().is_some_and(|(id, now)| id == action && now == generation)
        });
        let result = match (result, &proof) {
            (Ok(Done::Viewport(receipt)), Some((action, generation))) => {
                let applied = canvas.view().apply_viewport_mutation_receipt(action, *generation, receipt.clone());
                applied.map(|_| Done::Viewport(receipt))
            }
            (Ok(Done::Removed(receipt)), Some(_)) => {
                let applied = canvas.view().apply_placement_removal_receipt(receipt.clone());
                applied.map(|_| Done::Removed(receipt))
            }
            (result, _) => {
                if let Err(error) = &result {
                    tracing::warn!("a change on the canvas was refused, so the canvas is loaded again: {error}");
                }
                result
            }
        };
        if let (Err(error), Some((action, generation))) = (&result, &proof) {
            let mut view = canvas.view();
            match &change {
                Change::Remove { placement } => view.fail_pending_removal(
                    &board.workspace, &board.canvas, placement, action, *generation, error.clone(),
                ),
                _ => view.fail_pending_viewport(&board.workspace, &board.canvas, action, *generation, error.clone()),
            };
            drop(view);
            canvas.state.refuse(board.clone(), error.clone());
        }
        let own = match &change {
            Change::Place { .. } => Some(PLACE),
            Change::Remove { .. } => Some(REMOVE),
            _ => None,
        };
        let action = &mut self.observed.graph_action;
        if own.is_some() && action.target() == own && action.owns_cell(number as usize) {
            action.progress.operation_outcome = Some(match &result {
                Ok(Done::Created(created)) if shown && newest => {
                    action.progress.operation_result_identity = Some(created.placement.clone());
                    Ok(())
                }
                Ok(Done::Created(_)) => Err("another canvas is shown or another card was placed since".to_owned()),
                Ok(_) => Ok(()),
                Err(error) => Err(error.clone()),
            });
        }
        let Ok(Done::Created(created)) = result else { return };
        if !created.by_request {
            return;
        }
        let (is_text_card, description) = match &change {
            Change::AddCard { title, .. } => (true, format!("adding the card \"{title}\"")),
            Change::PlaceAtelier { item, .. } => (false, format!("placing \"{}\" on the canvas", item.display_label())),
            _ => match canvas.view().block_name(&created.block) {
                Some(name) => (false, format!("placing \"{name}\" on the canvas")),
                None => (false, format!("placing block {} on the canvas", created.block)),
            },
        };
        canvas.unrecorded.push(NewCard { board, created, is_text_card, description });
    }

    /// Records how each new card is taken away again. While the bus is busy the cards wait for the next frame.
    fn record_canvas_undo(&mut self, ctx: &egui::Context) {
        let cards = std::mem::take(&mut self.editor_mounts.secondary.canvas.unrecorded);
        if cards.is_empty() {
            return;
        }
        let (backend, runtime) = (self.loom_backend(), self.any_runtime());
        let sender = self.editor_mounts.secondary.canvas.undo_sender.clone();
        let bus = InteractionBus::get_or_init(ctx);
        let recorded = InteractionBus::with_try_lock(&bus, |bus| {
            bus.set_undo_runtime(runtime.clone());
            bus.register_undo_commands();
            for card in &cards {
                bus.push_undo_cross_pane(undo_step(&backend, card, &sender, ctx));
                let pane = format!("canvas:{}", card.board.canvas);
                let kind = if card.is_text_card { "text_card" } else { "block_ref" };
                let _ = bus.emit_event(NativeEditorEvent::canvas_node_placed(
                    card.board.canvas.clone(),
                    card.created.placement.clone(),
                    kind,
                    &pane,
                    native_editor_actor_id(&pane),
                    card.board.workspace.clone(),
                ));
            }
        });
        if recorded.is_none() {
            self.editor_mounts.secondary.canvas.unrecorded = cards;
            ctx.request_repaint();
        }
    }

    /// An undo step counts only after the backend answered. A failed one goes back to where it was in the history.
    fn finish_canvas_undo(&mut self, ctx: &egui::Context) {
        let canvas = &mut self.editor_mounts.secondary.canvas;
        let mut finished = std::mem::take(&mut canvas.unfinished);
        finished.extend(canvas.undone.try_iter());
        if finished.is_empty() {
            return;
        }
        let bus = InteractionBus::get_or_init(ctx);
        for undone in finished {
            let taken = InteractionBus::with_try_lock(&bus, |bus| {
                bus.complete_cross_pane_async(&undone.action, undone.direction, undone.result.is_ok())
            });
            match taken {
                None => canvas.unfinished.push(undone),
                Some(false) => tracing::warn!(action = %undone.action, "an undo step on the canvas was answered too late"),
                Some(true) => {
                    if let (Err(error), true) = (&undone.result, canvas.state.board.as_ref() == Some(&undone.board)) {
                        canvas.view().status =
                            format!("Canvas {:?} failed; undo history restored: {error}", undone.direction);
                    }
                    canvas.acts.push(Act::Undone { board: undone.board, result: undone.result });
                }
            }
        }
        ctx.request_repaint();
    }
}

/// The card as it lies there now. Doing the step again gives it a new id.
struct Placed {
    placement: String,
    atelier: Vec<String>,
}

fn undo_step(backend: &LoomBackend, card: &NewCard, sender: &mpsc::Sender<Undone>, ctx: &egui::Context) -> UndoAction {
    let action = uuid::Uuid::new_v4().to_string();
    let placed = Arc::new(Mutex::new(Placed { placement: card.created.placement.clone(), atelier: Vec::new() }));
    let step = |direction: AsyncUndoDirection| -> UndoAsyncFn {
        let (backend, board, created) = (backend.clone(), card.board.clone(), card.created.clone());
        let (action, placed, sender, wake) = (action.clone(), Arc::clone(&placed), sender.clone(), ctx.clone());
        Arc::new(move || {
            let (backend, board, created) = (backend.clone(), board.clone(), created.clone());
            let (action, placed, sender, wake) = (action.clone(), Arc::clone(&placed), sender.clone(), wake.clone());
            Box::pin(async move {
                let result = move_card(&backend, &board, &created, &placed, direction).await;
                let _ = sender.send(Undone { action, direction, board, result: result.clone() });
                wake.request_repaint();
                match result {
                    Ok(()) => UndoResult::ok(),
                    Err(error) => UndoResult::err(format!("the card on the canvas: {error}")),
                }
            })
        })
    };
    let (undo, redo) = (step(AsyncUndoDirection::Undo), step(AsyncUndoDirection::Redo));
    // The step runs in the backend only, so there is nothing to do at once.
    let nothing = || Arc::new(UndoResult::ok);
    UndoAction::async_compensating(action, card.description.clone(), nothing(), nothing(), undo, redo)
}

async fn move_card(
    backend: &LoomBackend,
    board: &Board,
    created: &Created,
    placed: &Mutex<Placed>,
    direction: AsyncUndoDirection,
) -> Result<(), String> {
    use handshake_backend_canvas::undo;
    let lock = || placed.lock().unwrap_or_else(|error| error.into_inner());
    match direction {
        AsyncUndoDirection::Undo => {
            let placement = lock().placement.clone();
            let atelier = undo::take_away(backend, board, &placement).await?;
            lock().atelier = atelier;
        }
        AsyncUndoDirection::Redo => {
            let atelier = lock().atelier.clone();
            let again = undo::put_back(backend, board, &created.block, created.frame, &atelier).await?;
            lock().placement = again.placement;
        }
    }
    Ok(())
}
