//! Between the folders crate and the egui host: what the pane reports goes in, questions go out.

use std::sync::{mpsc, Arc, Mutex};

use handshake_app_state_folders::{Answer, Folders, Inputs, Reading};

use super::{HandshakeApp, PaneType};
use crate::diagnostics::gui_events::{record_gui_observation, GuiDiagnosticOperation, GuiDiagnosticPhase};
use crate::graph::folder_tree::{FoldersEvent, FoldersView};

/// What the pane draws, and what it reports.
#[derive(Default)]
pub(crate) struct FoldersPage {
    pub(crate) state: Folders,
    pub(crate) view: FoldersView,
    pub(crate) events: Vec<FoldersEvent>,
}

pub(crate) type SharedFoldersPage = Arc<Mutex<FoldersPage>>;

pub(super) struct FoldersHost {
    pub(super) page: SharedFoldersPage,
    sender: mpsc::Sender<Answer>,
    answers: mpsc::Receiver<Answer>,
}

impl Default for FoldersHost {
    fn default() -> Self {
        let (sender, answers) = mpsc::channel();
        Self { page: SharedFoldersPage::default(), sender, answers }
    }
}

impl HandshakeApp {
    /// The block of the active tab.
    fn active_block(&self) -> Option<String> {
        let bar = self.tab_bar_states.get(self.active_pane.as_ref()?)?;
        let tab = bar.tabs.get(bar.active_index)?;
        tab.content_id.clone().filter(|_| tab.pane_type == PaneType::LoomBlock)
    }

    pub(super) fn drive_folders(&mut self, ctx: &egui::Context, workspace: &str) {
        let pane = crate::editor_pane_factories::placeholder_pane_type(crate::editor_pane_factories::FOLDER_TREE_PANE_LABEL);
        let block = self.active_block();
        let inputs = Inputs { workspace, open: self.any_tab_of_type(&pane), block: block.as_deref() };
        let host = &self.editor_mounts.secondary.folders;
        let answers = host.answers.try_iter().collect();
        let (mut acts, mut opened) = (Vec::new(), None);
        let update = {
            let mut page = host.page.lock().unwrap_or_else(|error| error.into_inner());
            for event in std::mem::take(&mut page.events) {
                match event {
                    FoldersEvent::Act(act) => acts.push(act),
                    FoldersEvent::OpenBlock(block) => opened = Some(block),
                }
            }
            if page.state.workspace() != workspace {
                page.view = FoldersView::default();
                acts.clear();
                opened = None;
            }
            page.state.update(inputs, acts, answers)
        };
        for reading in update.readings {
            let phase = match reading {
                Reading::Started => GuiDiagnosticPhase::Pending,
                Reading::Done => GuiDiagnosticPhase::Completed,
                Reading::Failed => GuiDiagnosticPhase::Failed,
            };
            record_gui_observation(GuiDiagnosticOperation::CabinetChildRead, phase);
        }
        for ask in update.asks {
            let (backend, sender, wake) = (self.loom_backend(), self.editor_mounts.secondary.folders.sender.clone(), ctx.clone());
            self.any_runtime().spawn(async move {
                let _ = sender.send(handshake_backend_folders::ask(&backend, ask).await);
                wake.request_repaint();
            });
        }
        if let Some(block) = opened {
            self.open_content_on_active_pane(PaneType::LoomBlock, Some(block));
        }
        if update.changed {
            ctx.request_repaint();
        }
    }
}
