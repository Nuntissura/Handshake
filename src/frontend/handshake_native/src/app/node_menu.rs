//! What an entry of the menu on a graph node or a canvas card does.

use super::{page_of, HandshakeApp, PaneType};
use crate::context_menu_surfaces::{node_navigation_target, NodeMenuAction};
use crate::editor_pane_factories::{placeholder_pane_type, GRAPH_VIEW_PANE_LABEL};
use crate::graph::canvas_board::CanvasPlacementCard;
use handshake_app_state_atelier_item::atelier_open_targets;
use crate::interop::{build_from_canvas_node_live, AtelierRef, CanvasNodeRef, InteractionBus, PendingStageRoute};
use crate::navigation_bus::NavError;
use crate::pane_registry::PaneId;
use crate::rich_editor::save::save_manager::RichDocLoad;
use crate::stage_pane::StageContent;

/// Where the menu was opened. The tab may have been closed since.
pub(super) enum NodeMenuSource {
    Canvas { pane_id: Option<PaneId>, workspace_id: String, canvas_block_id: String },
    Graph { pane_id: Option<PaneId>, workspace_id: String },
}

impl HandshakeApp {
    /// What went wrong is shown where the quick switcher shows it.
    pub(super) fn route_node_menu_action(
        &mut self,
        ctx: &egui::Context,
        action: NodeMenuAction,
        node_id: &str,
        source: NodeMenuSource,
        unresolved_link_title: Option<&str>,
    ) {
        self.quick_switcher_nav_status = None;
        let result = match self.live_menu_pane(&source) {
            Ok(pane_id) => self.run_node_menu_action(ctx, action, node_id, pane_id, source, unresolved_link_title),
            Err(error) => Err(error),
        };
        if let Err(error) = result {
            self.quick_switcher_nav_status = Some(error);
        }
        ctx.request_repaint();
    }

    fn live_menu_pane(&self, source: &NodeMenuSource) -> Result<PaneId, String> {
        let gone = |pane_id: String| NavError::PaneNotFound { pane_id }.message();
        let has_tab = |pane_id: &PaneId, page: PaneType, content: Option<&str>| {
            self.tab_bar_states.get(pane_id).is_some_and(|bar| {
                bar.tabs.iter().any(|tab| {
                    tab.pane_type == page && (content.is_none() || tab.content_id.as_deref().is_none_or(|id| Some(id) == content))
                })
            })
        };
        match source {
            NodeMenuSource::Canvas { pane_id, workspace_id, canvas_block_id } => {
                let pane_id = pane_id.clone().ok_or_else(|| gone("<unattributed-canvas-pane>".to_owned()))?;
                if !has_tab(&pane_id, PaneType::AtelierEditor, Some(canvas_block_id.as_str())) {
                    return Err(gone(pane_id.to_string()));
                }
                let board = self.editor_mounts.secondary.canvas.view.lock().unwrap_or_else(|error| error.into_inner());
                let is_live = board.workspace_id == *workspace_id
                    && board.canvas_block_id == *canvas_block_id
                    && board.projection_is_confirmed();
                match is_live {
                    true => Ok(pane_id),
                    false => Err("node menu: source Canvas projection is pending, failed, or stale".to_owned()),
                }
            }
            NodeMenuSource::Graph { pane_id, workspace_id } => {
                let pane_id = pane_id.clone().ok_or_else(|| gone("<unattributed-graph-pane>".to_owned()))?;
                let view = self.editor_mounts.secondary.graph.view.lock().unwrap_or_else(|error| error.into_inner());
                match has_tab(&pane_id, placeholder_pane_type(GRAPH_VIEW_PANE_LABEL), None) && view.state.workspace == *workspace_id {
                    true => Ok(pane_id),
                    false => Err(gone(pane_id.to_string())),
                }
            }
        }
    }

    fn run_node_menu_action(
        &mut self,
        ctx: &egui::Context,
        action: NodeMenuAction,
        node_id: &str,
        pane_id: PaneId,
        source: NodeMenuSource,
        unresolved_link_title: Option<&str>,
    ) -> Result<(), String> {
        let canvas = match source {
            NodeMenuSource::Canvas { workspace_id, canvas_block_id, .. } => Some((workspace_id, canvas_block_id)),
            NodeMenuSource::Graph { .. } => None,
        };
        let card = canvas.as_ref().and_then(|_| {
            let board = self.editor_mounts.secondary.canvas.view.lock().unwrap_or_else(|error| error.into_inner());
            let card = board.placements.iter().find(|card| card.placed_block_id == node_id).cloned();
            card
        });
        match action {
            NodeMenuAction::OpenInAtelier(index) => {
                let item = atelier_item(card.as_ref(), index).ok_or("node menu: this card names no Atelier item")?;
                self.open_atelier_item(&item);
                Ok(())
            }
            NodeMenuAction::RouteToStage => {
                let canvas = canvas.ok_or("Route to Stage unavailable: this node has no live Canvas context.")?;
                self.route_card_to_stage(ctx, node_id, pane_id, canvas, card)
            }
            _ => match node_navigation_target(action, &pane_id, node_id, Some(node_id)) {
                Some(target) => crate::navigation_bus::dispatch(self, &target).map_err(|error| error.message()),
                None if action == NodeMenuAction::CreateNoteFromLink => {
                    let title = unresolved_link_title
                        .map(str::trim)
                        .filter(|title| !title.is_empty())
                        .ok_or("node menu: create-note requires a confirmed unresolved-link title")?;
                    let editor = self.active_rich_state();
                    let mut editor = editor.lock().unwrap_or_else(|error| error.into_inner());
                    match editor.wikilinks.dispatch_create_note(title) {
                        true => Ok(()),
                        false => Err("node menu: create-note intent was rejected by the live resolver".to_owned()),
                    }
                }
                None => Err("node menu: no navigable target for this entry".to_owned()),
            },
        }
    }

    /// The Stage gets what the card stands for: its Atelier item, or its document. A card with neither is named by
    /// its node.
    fn route_card_to_stage(
        &mut self,
        ctx: &egui::Context,
        node_id: &str,
        pane_id: PaneId,
        (workspace_id, canvas_id): (String, String),
        card: Option<CanvasPlacementCard>,
    ) -> Result<(), String> {
        let node = CanvasNodeRef {
            workspace_id: workspace_id.clone(),
            canvas_id: canvas_id.clone(),
            node_id: node_id.to_owned(),
            node_kind: "loom_block".to_owned(),
            pane_id: pane_id.to_string(),
        };
        let payload =
            build_from_canvas_node_live(&node, std::slice::from_ref(&pane_id)).map_err(|error| error.to_string())?;
        let content = match atelier_item(card.as_ref(), 0) {
            Some(item) => StageContent::AtelierItem(AtelierRef { loom_block_id: Some(node_id.to_owned()), ..item }),
            None if page_of(PaneType::LoomBlock, Some(node_id)) == PaneType::LoomWikiPage => {
                StageContent::Document(RichDocLoad {
                    rich_document_id: node_id.to_owned(),
                    doc_version: 0,
                    title: card.as_ref().map(|card| card.display_title().to_owned()).unwrap_or_default(),
                    content_json: None,
                    updated_at: None,
                })
            }
            None => StageContent::Selection(format!("canvas node {node_id}"), format!("node://{canvas_id}/{node_id}")),
        };
        let bus = InteractionBus::get_or_init(ctx);
        let routed = InteractionBus::with_try_lock(&bus, |bus| {
            bus.register_route_to_stage_command();
            bus.route_to_stage_correlated_with_kind(ctx, content.clone(), "canvas_node", Some(&payload.correlation_id))
        });
        if routed == Some(true) {
            return Ok(());
        }
        let route =
            PendingStageRoute::new(content, "canvas_node", Some(payload.correlation_id), pane_id.to_string(), &workspace_id);
        self.stage_pane.lock().unwrap_or_else(|error| error.into_inner()).set_route_busy(route);
        self.open_stage_surface(ctx);
        Err("Route to Stage is busy; the exact Canvas request was retained in Stage.".to_owned())
    }
}

fn atelier_item(card: Option<&CanvasPlacementCard>, index: usize) -> Option<AtelierRef> {
    let card = card?;
    let target = atelier_open_targets(&card.atelier_refs).into_iter().nth(index)?;
    AtelierRef::from_stored_ref(&target, card.display_title())
}
