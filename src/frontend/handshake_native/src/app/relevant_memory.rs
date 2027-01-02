//! Between the relevant memory crate and the egui host.

use std::sync::{mpsc, Arc, Mutex, MutexGuard};

use handshake_app_state_relevant_memory::{Answer, Place, Source};

use super::HandshakeApp;
use crate::editor_pane_factories::{
    is_new_note_id, placeholder_pane_type, RelevantMemoryPaneMount, SharedPalette, RELEVANT_MEMORY_PANE_LABEL,
};
use crate::fems::relevant_memory_panel::RelevantMemoryPanel;
use crate::interop::{InteractionBus, SharedSelection};
use crate::pane_registry::{PaneId, PaneType};
use crate::quick_switcher::ShellNavigator;
use crate::rich_editor::document_model::{absolute_offset, Selection};
use crate::tab_bar::TabBarState;

pub(super) struct RelevantMemoryHost {
    panel: Arc<Mutex<RelevantMemoryPanel>>,
    sender: mpsc::Sender<Answer>,
    answers: mpsc::Receiver<Answer>,
}

impl Default for RelevantMemoryHost {
    fn default() -> Self {
        let (sender, answers) = mpsc::channel();
        Self { panel: Arc::default(), sender, answers }
    }
}

impl RelevantMemoryHost {
    pub(super) fn mount(&self, palette: &SharedPalette) -> RelevantMemoryPaneMount {
        RelevantMemoryPaneMount { panel: Arc::clone(&self.panel), palette: Arc::clone(palette) }
    }

    pub(super) fn panel(&self) -> MutexGuard<'_, RelevantMemoryPanel> {
        self.panel.lock().unwrap_or_else(|error| error.into_inner())
    }
}

impl HandshakeApp {
    pub(super) fn drive_relevant_memory(&mut self, ctx: &egui::Context) {
        if self.capturing_snapshot {
            return;
        }
        let place = self.remembered_place(ctx);
        let is_open = self.any_tab_of_type(&placeholder_pane_type(RELEVANT_MEMORY_PANE_LABEL));
        let host = &self.editor_mounts.secondary.relevant_memory;
        let answers = host.answers.try_iter().collect();
        let (update, opened) = {
            let mut panel = host.panel();
            let acts = std::mem::take(&mut panel.acts);
            let place = Some(&place).filter(|place| is_open && !place.workspace.is_empty());
            (panel.state.update(acts, answers, place), panel.opened.take())
        };
        if update.changed {
            ctx.request_repaint();
        }
        if let Some(ask) = update.ask {
            let (backend, sender, ctx) = (self.loom_backend(), host.sender.clone(), ctx.clone());
            self.any_runtime().spawn(async move {
                if sender.send(handshake_backend_relevant_memory::ask(&backend, ask).await).is_ok() {
                    ctx.request_repaint();
                }
            });
        }
        if let Some(source) = opened {
            let outcome = match source {
                Source::Document { id, .. } => ShellNavigator::open_document(self, &id),
                Source::Address(address) => {
                    let block = address.strip_prefix("loom://block/").unwrap_or(&address);
                    ShellNavigator::open_loom_block(self, block)
                }
                Source::Event(id) => ShellNavigator::open_loom_block(self, &id),
            };
            self.surface_nav_outcome(&outcome);
            ctx.request_repaint();
        }
    }

    /// Where the person is in the active editor, or was before going to another kind of page.
    fn remembered_place(&mut self, ctx: &egui::Context) -> Place {
        let workspace = self.left_rail.project_tree.workspace_id().unwrap_or(&self.active_project_id).to_owned();
        let active = self.active_pane.clone().map(|pane| {
            let tab = self.tab_bar_states.get(&pane).and_then(TabBarState::active);
            (pane, tab.map(|tab| (tab.pane_type.clone(), tab.content_id.clone())))
        });
        match active {
            Some((_, None)) => Place::workspace(&workspace),
            Some((pane, Some((kind @ (PaneType::CodeSymbol | PaneType::LoomWikiPage), id)))) => {
                let place = self.editor_place(ctx, &workspace, &pane, &kind, id);
                self.last_editor_memory_context = Some((pane, place.clone()));
                place
            }
            _ => match &self.last_editor_memory_context {
                Some((_, place)) if place.workspace == workspace => place.clone(),
                _ => Place::workspace(&workspace),
            },
        }
    }

    fn editor_place(
        &self,
        ctx: &egui::Context,
        workspace: &str,
        pane: &PaneId,
        kind: &PaneType,
        id: Option<String>,
    ) -> Place {
        let id = id.map(|id| id.trim().to_owned()).filter(|id| !id.is_empty() && !is_new_note_id(id));
        let bus = InteractionBus::get_or_init(ctx);
        let selection = InteractionBus::with_try_lock(&bus, |bus| match bus.shared_selection() {
            SharedSelection::TextRange { pane_id, text, .. } if pane_id == pane && !text.is_empty() => Some(text.clone()),
            _ => None,
        });
        let cursor = id.as_deref().and_then(|id| match kind {
            PaneType::CodeSymbol => {
                let panel = self.editor_mounts.code_documents.panel_for_content_id(Some(id));
                let head = panel.cursors().primary().head;
                Some(head)
            }
            _ => {
                let state = self.rich_state_for_document(Some(id));
                let state = state.lock().ok()?;
                match &state.selection {
                    Selection::Text { head, .. } => {
                        state.with_document(|document| absolute_offset(document, head)).ok()
                    }
                    Selection::Node { .. } => None,
                }
            }
        });
        Place::new(workspace, id, selection.flatten(), cursor)
    }
}
