//! Between the collections crate and the egui host: what the pane reports goes in, questions go out.

use std::sync::{mpsc, Arc, Mutex};

use handshake_app_state_collections::{Act, Answer, News};

use super::observed_actions::DispatchGate;
use super::{HandshakeApp, PaneType};
use crate::editor_pane_factories::{placeholder_pane_type, BLOCK_COLLECTIONS_PANE_LABEL};
use crate::graph::block_collection_view::{BlockCollectionView, BlockViewEvent, COLLECTION_KANBAN_MOVE_AUTHOR_ID};

/// What the pane draws, and what it reports.
pub(crate) struct CollectionPage {
    pub(crate) view: BlockCollectionView,
    pub(crate) events: Vec<BlockViewEvent>,
}

pub(crate) type SharedCollectionPage = Arc<Mutex<CollectionPage>>;

pub(super) struct CollectionHost {
    pub(super) page: SharedCollectionPage,
    sender: mpsc::Sender<Answer>,
    answers: mpsc::Receiver<Answer>,
}

impl CollectionHost {
    pub(super) fn new(view: BlockCollectionView) -> Self {
        let (sender, answers) = mpsc::channel();
        Self { page: Arc::new(Mutex::new(CollectionPage { view, events: Vec::new() })), sender, answers }
    }

    /// The next update opens the view, after it has taken over the workspace.
    pub(super) fn show(&self, view: &str) {
        let mut page = self.page.lock().unwrap_or_else(|error| error.into_inner());
        page.events.push(BlockViewEvent::Act(Act::Show(view.to_owned())));
    }
}

impl HandshakeApp {
    pub(super) fn block_collections_pane_type() -> PaneType {
        placeholder_pane_type(BLOCK_COLLECTIONS_PANE_LABEL)
    }

    pub(super) fn drive_collection(&mut self, ctx: &egui::Context, workspace: &str) {
        let page = Arc::clone(&self.editor_mounts.secondary.collection.page);
        let events = std::mem::take(&mut page.lock().unwrap_or_else(|error| error.into_inner()).events);
        let mut acts = Vec::new();
        for event in events {
            match event {
                BlockViewEvent::Act(Act::Move { .. })
                    if self.begin_dispatched_action(COLLECTION_KANBAN_MOVE_AUTHOR_ID) == DispatchGate::RejectedStale => {}
                BlockViewEvent::Act(act) => acts.push(act),
                BlockViewEvent::OpenBlock { block_id } => {
                    self.open_content_on_active_pane(PaneType::LoomBlock, Some(block_id));
                    ctx.request_repaint();
                }
            }
        }
        let answers = self.editor_mounts.secondary.collection.answers.try_iter().collect();
        let update = {
            let mut page = page.lock().unwrap_or_else(|error| error.into_inner());
            let update = page.view.state.update(workspace, acts, answers);
            for news in &update.news {
                page.view.take(news);
            }
            update
        };
        let action = &mut self.observed.graph_action;
        let is_observed = action.is_pending() && action.target() == Some(COLLECTION_KANBAN_MOVE_AUTHOR_ID);
        for ask in update.asks {
            if is_observed && matches!(ask.question, handshake_app_state_collections::Question::Move { .. }) {
                self.observed.graph_action.progress.operation_generation = Some(self.observed.graph_action.generation());
            }
            let (backend, sender, wake) =
                (self.loom_backend(), self.editor_mounts.secondary.collection.sender.clone(), ctx.clone());
            self.any_runtime().spawn(async move {
                let _ = sender.send(handshake_backend_collections::ask(&backend, ask).await);
                wake.request_repaint();
            });
        }
        for news in update.news {
            if let News::Moved(outcome) = news {
                if is_observed {
                    self.observed.graph_action.progress.operation_outcome = Some(outcome);
                }
            }
        }
        if update.changed {
            ctx.request_repaint();
        }
    }
}
