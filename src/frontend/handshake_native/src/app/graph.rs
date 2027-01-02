//! Between the graph crate and the egui host: what the pane reports goes in, questions go out.

use std::collections::{HashMap, HashSet};
use std::sync::{mpsc, Arc, Mutex, MutexGuard};
use std::time::Instant;

use handshake_app_state_graph::{Act, Answer, Inputs, News, Question};

use super::node_menu::NodeMenuSource;
use super::{DispatchGate, HandshakeApp, PaneType};
use crate::editor_pane_factories::{placeholder_pane_type, GRAPH_VIEW_PANE_LABEL};
use crate::graph::graph_view::{node_author_id, GraphEvent, LoomGraphView, RETRY_AUTHOR_ID};

const ADD: &str = "graph.add-edge";
const REMOVE: &str = "graph.remove-edge";

pub(super) struct GraphHost {
    pub(super) view: Arc<Mutex<LoomGraphView>>,
    pub(super) events: Arc<Mutex<Vec<GraphEvent>>>,
    acts: Vec<Act>,
    sender: mpsc::Sender<Answer>,
    answers: mpsc::Receiver<Answer>,
}

impl GraphHost {
    pub(super) fn new(view: LoomGraphView) -> Self {
        let (sender, answers) = mpsc::channel();
        Self { view: Arc::new(Mutex::new(view)), events: Arc::default(), acts: Vec::new(), sender, answers }
    }

    fn view(&self) -> MutexGuard<'_, LoomGraphView> {
        self.view.lock().unwrap_or_else(|error| error.into_inner())
    }

    /// Goes up with every question for a graph.
    pub(super) fn generation(&self) -> u64 {
        self.view().state.generation()
    }
}

impl HandshakeApp {
    /// Before anything is drawn: the graph of another workspace is never shown, also not in a hidden tab.
    pub(super) fn bind_graph(&self, workspace: &str) {
        let mut view = self.editor_mounts.secondary.graph.view();
        if view.state.workspace != workspace {
            view.reset_for_workspace(workspace);
        }
    }

    pub(super) fn route_graph_events(&mut self, events: Vec<GraphEvent>, ctx: &egui::Context) {
        for event in events {
            match event {
                GraphEvent::Act(act) => {
                    let gate = match &act {
                        Act::Retry => self.begin_dispatched_action(RETRY_AUTHOR_ID),
                        Act::AddEdge { .. } => self.begin_dispatched_action(ADD),
                        Act::RemoveEdge(_) => self.begin_dispatched_action(REMOVE),
                        Act::Depth | Act::Mode { .. } => DispatchGate::NoModelActivation,
                    };
                    if gate != DispatchGate::RejectedStale {
                        self.editor_mounts.secondary.graph.acts.push(act);
                    }
                }
                GraphEvent::OpenNode { block_id } => {
                    if self.begin_dispatched_action(&node_author_id(&block_id)) == DispatchGate::RejectedStale {
                        continue;
                    }
                    let is_note = {
                        let view = self.editor_mounts.secondary.graph.view();
                        view.nodes.iter().any(|node| node.block_id == block_id && node.content_type == "note")
                    };
                    let page = if is_note { PaneType::LoomWikiPage } else { PaneType::LoomBlock };
                    self.open_content_on_active_pane(page, Some(block_id));
                    ctx.request_repaint();
                }
                GraphEvent::NodeMenu { block_id, source_pane_id, source_workspace_id, action } => {
                    let source = NodeMenuSource::Graph { pane_id: source_pane_id, workspace_id: source_workspace_id };
                    self.route_node_menu_action(ctx, action, &block_id, source, None);
                }
                GraphEvent::Relayout => {}
            }
        }
    }

    pub(super) fn drive_graph(&mut self, ctx: &egui::Context, workspace: &str) {
        let pane = placeholder_pane_type(GRAPH_VIEW_PANE_LABEL);
        let (open, shown) = (self.any_tab_of_type(&pane), self.is_shown(&pane));
        let links_revision = crate::rich_editor::wikilinks::runtime::backlinks_revision(ctx, workspace);
        self.bind_graph(workspace);
        let graph = &mut self.editor_mounts.secondary.graph;
        let acts = std::mem::take(&mut graph.acts);
        let answers = graph.answers.try_iter().collect();
        let update = {
            let mut view = graph.view();
            let inputs = Inputs { open, shown, links_revision, depth: view.controls.link_depth, selected: view.selection() };
            view.state.update(Instant::now(), inputs, acts, answers)
        };
        for ask in update.asks {
            let own = match &ask.question {
                Question::Link { .. } => Some(ADD),
                Question::Unlink(_) => Some(REMOVE),
                Question::Global | Question::Local { .. } => None,
            };
            if own.is_some() && self.observed.graph_action.target() == own {
                self.observed.graph_action.await_cell(ask.number as usize);
            }
            let (backend, sender, wake) = (self.loom_backend(), self.editor_mounts.secondary.graph.sender.clone(), ctx.clone());
            self.any_runtime().spawn(async move {
                let _ = sender.send(handshake_backend_graph::ask(&backend, ask).await);
                wake.request_repaint();
            });
        }
        for news in update.news {
            match news {
                News::Picture { picture, refresh } => {
                    let changed = self.editor_mounts.secondary.graph.view().take(picture, refresh);
                    if changed {
                        self.color_graph_groups();
                    }
                }
                News::Changed { number, result } => {
                    if let Err(error) = &result {
                        tracing::warn!("a link in the graph was not changed: {error}");
                    }
                    let action = &mut self.observed.graph_action;
                    if matches!(action.target(), Some(ADD | REMOVE)) && action.owns_cell(number as usize) {
                        action.progress.operation_result_identity = result.as_ref().ok().cloned().flatten();
                        action.progress.operation_outcome = Some(result.map(drop));
                    }
                }
            }
        }
        if update.changed {
            ctx.request_repaint();
        }
        if let Some(wake) = update.wake {
            ctx.request_repaint_after(wake);
        }
    }

    /// Groups by folder and tag need to know what is in them. Only folders that were unfolded and the open tag page
    /// are known here; other nodes keep the colour of their kind.
    fn color_graph_groups(&self) {
        let mut folders: HashMap<String, HashSet<String>> = HashMap::new();
        {
            let page = self.editor_mounts.secondary.folders.page.lock().unwrap_or_else(|error| error.into_inner());
            for folder in page.state.all() {
                if let Some(blocks) = folder.blocks.as_ref().filter(|blocks| !blocks.is_empty()) {
                    let members = folders.entry(page.state.path(folder)).or_default();
                    members.extend(blocks.iter().map(|block| block.id.clone()));
                }
            }
        }
        let mut tags: HashMap<String, HashSet<String>> = HashMap::new();
        {
            let page = self.editor_mounts.secondary.tags.page.lock().unwrap_or_else(|error| error.into_inner());
            if let Some(hub) = page.state.hub.as_ref().filter(|hub| !hub.members.is_empty()) {
                tags.insert(hub.title.clone(), hub.members.iter().map(|member| member.id.clone()).collect());
            }
        }
        if !folders.is_empty() || !tags.is_empty() {
            self.editor_mounts.secondary.graph.view().apply_group_identity(&tags, &folders);
        }
    }
}
