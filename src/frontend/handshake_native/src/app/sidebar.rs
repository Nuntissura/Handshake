//! Between the sidebar crate and the egui host: what the pane reports goes in, questions go out.

use std::sync::{mpsc, Arc, Mutex};
use std::time::Instant;

use handshake_app_state_sidebar::{Act, Answer, Inputs, News, Section, Sidebar};
use serde_json::Value;

use super::{HandshakeApp, PaneType};
use crate::event_bus::ShellEvent;
use crate::graph::sidebar_panel::{SidebarEvent, SidebarView};

/// What the pane draws, and what it reports.
#[derive(Default)]
pub(crate) struct SidebarPage {
    pub(crate) state: Sidebar,
    pub(crate) view: SidebarView,
    pub(crate) events: Vec<SidebarEvent>,
}

pub(crate) type SharedSidebarPage = Arc<Mutex<SidebarPage>>;

pub(super) struct SidebarHost {
    pub(super) page: SharedSidebarPage,
    sender: mpsc::Sender<Answer>,
    answers: mpsc::Receiver<Answer>,
}

impl Default for SidebarHost {
    fn default() -> Self {
        let (sender, answers) = mpsc::channel();
        Self { page: SharedSidebarPage::default(), sender, answers }
    }
}

impl SidebarHost {
    fn page(&self) -> std::sync::MutexGuard<'_, SidebarPage> {
        self.page.lock().unwrap_or_else(|error| error.into_inner())
    }

    pub(super) fn show_block(&self, block: &str) {
        self.page().events.push(SidebarEvent::Act(Act::Show(block.to_owned())));
    }

    /// For the block of the active tab, which is told every frame.
    pub(super) fn follow_block(&self, block: &str) {
        let mut page = self.page();
        let act = SidebarEvent::Act(Act::Show(block.to_owned()));
        if page.state.block() != Some(block) && !page.events.contains(&act) {
            page.events.push(act);
        }
    }

    /// The workspace and the block of the pin with this Remove button.
    pub(super) fn pin_of(&self, button: &str) -> Option<(String, String)> {
        let page = self.page();
        let workspace = Some(page.state.workspace()).filter(|workspace| !workspace.is_empty())?;
        let mut pins = page.state.pins.rows.iter();
        let pin = pins.find(|pin| crate::graph::sidebar_panel::pin_remove_author_id(&pin.id) == button)?;
        Some((workspace.to_owned(), pin.id.clone()))
    }
}

impl HandshakeApp {
    pub(super) fn drive_sidebar(&mut self, ctx: &egui::Context, workspace: &str) {
        let pane = crate::editor_pane_factories::placeholder_pane_type(crate::editor_pane_factories::SIDEBAR_PANE_LABEL);
        let inputs = Inputs { workspace, open: self.any_tab_of_type(&pane) };
        let host = &self.editor_mounts.secondary.sidebar;
        let answers = host.answers.try_iter().collect();
        let (mut acts, mut opened) = (Vec::new(), None);
        let mut page = host.page();
        for event in std::mem::take(&mut page.events) {
            match event {
                // One observer follows one removal; another pin waits until that one ended.
                SidebarEvent::Act(Act::RemovePin(block))
                    if !self.observed.pin_removal.allows_dispatch(workspace, &block) => {}
                SidebarEvent::Act(act) => acts.push(act),
                SidebarEvent::Open(crumb) => {
                    opened = Some(crumb.id.clone());
                    acts.push(Act::Visited(crumb));
                }
            }
        }
        let entered = page.state.workspace() != workspace;
        let update = page.state.update(Instant::now(), inputs, acts, answers);
        if entered {
            page.view = SidebarView::default();
        }
        drop(page);
        if entered {
            self.observed.pin_removal.reset_for_workspace_change(workspace);
        }
        for ask in update.asks {
            let (backend, wake) = (self.loom_backend(), ctx.clone());
            let sender = self.editor_mounts.secondary.sidebar.sender.clone();
            self.any_runtime().spawn(async move {
                let _ = sender.send(handshake_backend_sidebar::ask(&backend, ask).await);
                wake.request_repaint();
            });
        }
        for news in update.news {
            self.tell_sidebar_news(workspace, news);
        }
        if let Some(block) = opened {
            self.open_content_on_active_pane(PaneType::LoomBlock, Some(block));
        }
        if update.changed {
            ctx.request_repaint();
        }
        if let Some(wake) = update.wake {
            ctx.request_repaint_after(wake.after);
        }
    }

    /// A removed pin counts as done for a model only when the fresh list no longer has it.
    fn tell_sidebar_news(&mut self, workspace: &str, news: News) {
        match news {
            News::PinLeaves(block) => self.begin_sidebar_pin_removal(workspace, &block),
            News::Removed { section: Section::Pins, block, receipt } => {
                self.observed.pin_removal.record_backend_receipt(&block, receipt);
                self.event_bus_tx.send(ShellEvent::BookmarkRemoved { block_id: block });
            }
            News::Removed { block, .. } => {
                self.event_bus_tx.send(ShellEvent::FavoriteRemoved { block_id: block });
            }
            News::Refused { section: Section::Pins, block, failure } => {
                if self.observed.pin_removal.record_backend_receipt(&block, failure.receipt) {
                    let detail = self.pin_removal_detail(None, None, None);
                    self.observed.pin_removal.complete_failed(Self::bounded_text(&failure.message, 512), detail);
                }
            }
            News::Refused { .. } => {}
            News::Pins(list) => self.confirm_pin_removal(list),
        }
    }

    fn confirm_pin_removal(&mut self, list: Result<Vec<String>, String>) {
        let removal = &self.observed.pin_removal;
        let Some(block) = removal.block_id().filter(|_| removal.is_pending() && removal.receipt().is_some()) else {
            return;
        };
        match list {
            Ok(pins) => {
                let listed = pins.iter().any(|pin| pin == block);
                let detail = self.pin_removal_detail(Some(pins.len()), Some(listed), None);
                if listed {
                    let text = "authoritative pin refresh still lists the removed block".to_owned();
                    self.observed.pin_removal.complete_failed(text, detail);
                } else {
                    self.observed.pin_removal.complete_applied(detail);
                }
            }
            Err(error) => {
                let detail = self.pin_removal_detail(None, None, Some(&error));
                let text = Self::bounded_text(&format!("authoritative pin refresh failed: {error}"), 512);
                self.observed.pin_removal.complete_failed(text, detail);
            }
        }
    }

    /// The proof for a model. Counts instead of the list, and short texts, so that it fits in one value.
    fn pin_removal_detail(&self, count: Option<usize>, listed: Option<bool>, error: Option<&str>) -> String {
        let removal = &self.observed.pin_removal;
        let mut receipt = removal.receipt().cloned();
        if let Some(Value::String(failure)) = receipt.as_mut().and_then(|receipt| receipt.get_mut("failure")) {
            *failure = Self::bounded_text(failure, 320);
        }
        serde_json::json!({
            "schema_id": "hsk.wp_kernel_012.mt_024.pin_removal_terminal_detail@1",
            "target_author_id": removal.target(),
            "workspace_id": removal.workspace_id(),
            "block_id": removal.block_id(),
            "operation_receipt": receipt,
            "authoritative_refreshed_pin_count": count,
            "authoritative_refresh_contains_block": listed,
            "authoritative_refresh_error": error.map(|error| Self::bounded_text(error, 320)),
        })
        .to_string()
    }
}
