//! Between the layout crate and the egui host: says what is on the screen, sends the requests, and puts a stored layout
//! on the screen.

use std::sync::mpsc;
use std::time::{Duration, Instant};

use handshake_app_state_layout::{Answer, Inputs, LayoutSaving, Request, SaveError, Stored};
use handshake_backend_layout::LayoutBackend;
use serde_json::Value;
use tokio::task::JoinHandle;

use super::{HandshakeApp, LayoutSnapshot, UNSAVED_TEXT_WAIT};
use crate::layout_persistence::{validate_snapshot, LayoutError};

/// The layout of the open workspace, with its way to the backend.
pub(super) struct LayoutHost {
    pub(super) state: LayoutSaving,
    backend: LayoutBackend,
    sender: mpsc::Sender<Answer>,
    answers: mpsc::Receiver<Answer>,
    /// The requests on their way.
    pub(super) tasks: Vec<JoinHandle<()>>,
    /// A change that the next frame stores even if it does not see it.
    announced: bool,
}

impl LayoutHost {
    pub(super) fn new(backend: LayoutBackend) -> Self {
        let (sender, answers) = mpsc::channel();
        Self { state: LayoutSaving::default(), backend, sender, answers, tasks: Vec::new(), announced: false }
    }
}

impl HandshakeApp {
    /// A change of the layout happened that the next frame has to store.
    pub fn signal_layout_changed(&mut self) {
        self.layout.announced = true;
    }

    pub(super) fn drive_layout_saving(&mut self, ctx: &egui::Context) {
        if self.capturing_snapshot {
            return;
        }
        self.poll_restored_tab_contents();
        let now = Instant::now();
        let snapshot = self.capture_layout_snapshot();
        let in_use = ctx.input(|input| {
            input.events.iter().any(|event| {
                matches!(
                    event,
                    egui::Event::Key { .. } | egui::Event::Text(_) | egui::Event::Paste(_) | egui::Event::Cut
                        | egui::Event::PointerButton { .. } | egui::Event::AccessKitActionRequest(_)
                )
            })
        });
        let inputs = Inputs {
            workspace: &self.active_project_id,
            layout: snapshot.to_layout_state(),
            announced: std::mem::take(&mut self.layout.announced),
            in_use,
            may_ask: !self.backend_down
                && (!self.workspace_activation.required() || self.workspace_activation_is_admitted()),
        };
        let answers = self.layout.answers.try_iter().collect();
        let update = self.layout.state.update(now, inputs, answers);
        if let Some(stored) = update.stored {
            self.show_stored_layout(now, stored);
            ctx.request_repaint();
        }
        if let Some(request) = update.request {
            self.layout.tasks.retain(|task| !task.is_finished());
            let task = self.send_layout_request(request, &snapshot);
            self.layout.tasks.extend(task);
        }
        if let Some(wake) = update.wake {
            ctx.request_repaint_after(wake.after);
        }
        if self.layout.state.is_known() {
            self.open_launch_pages();
        }
    }

    fn send_layout_request(&self, request: Request, snapshot: &LayoutSnapshot) -> Option<JoinHandle<()>> {
        let runtime = self.runtime_handle.as_ref()?;
        let (backend, sender, wake) = (self.layout.backend.clone(), self.layout.sender.clone(), self.frame_ctx.clone());
        // What this app could not read back is not stored.
        let refusal = match (&request, validate_snapshot(snapshot)) {
            (Request::Save { .. }, Err(error)) => Some(error.to_string()),
            _ => None,
        };
        Some(runtime.spawn(async move {
            let answer = match (request, refusal) {
                (Request::Save { workspace, layout }, Some(why)) => {
                    Answer::Saved { workspace, layout, result: Err(SaveError::Refused(why)) }
                }
                (request, _) => {
                    let operation = crate::diagnostics::register_backend_operation();
                    let answer = backend.run(request).await;
                    operation.complete();
                    answer
                }
            };
            if let Answer::Saved { result: Err(SaveError::Refused(why) | SaveError::Unreached(why)), .. } = &answer {
                tracing::warn!(%why, "the window layout could not be saved");
            }
            let _ = sender.send(answer);
            if let Some(ctx) = wake {
                ctx.request_repaint();
            }
        }))
    }

    /// The stored layout wins; what somebody opened before it came stays open with it.
    fn show_stored_layout(&mut self, now: Instant, stored: Stored) {
        let mut changed = stored.changed;
        let mut read = None;
        if let Some(layout) = stored.layout {
            let shown = self.show_layout(&layout).map(|kept| (layout, kept)).or_else(|error| {
                tracing::warn!(%error, "the stored window layout cannot be shown");
                let good = self.layout.state.last_good().ok_or(error)?;
                self.show_layout(&good).map(|kept| (good, kept))
            });
            if let Ok((layout, kept)) = shown {
                changed |= kept;
                read = Some(layout);
            }
        }
        let layout = self.capture_layout_snapshot().to_layout_state();
        self.layout.state.shown(now, layout, read, changed);
    }

    /// Returns whether something of the window before it is in the layout now.
    fn show_layout(&mut self, layout: &Value) -> Result<bool, LayoutError> {
        let snapshot = LayoutSnapshot::from_layout_state(layout.clone())?;
        if snapshot.project_id != self.active_project_id {
            return Err(LayoutError::ProjectMismatch {
                requested: self.active_project_id.clone(),
                snapshot: snapshot.project_id,
            });
        }
        let opened = self.tabs_with_content();
        let active_pane = self.active_pane.clone();
        let folder = snapshot.workspace_folder.clone();
        self.apply_layout_snapshot(snapshot, self.monitor_extent)?;
        let mut kept = self.open_tabs_again(opened, active_pane);
        if let Some(folder) = folder {
            kept |= self.restore_workspace_folder(&folder);
        }
        self.restore_tab_contents();
        Ok(kept)
    }

    /// The pages that the settings open at the start, once the stored layout is here.
    fn open_launch_pages(&mut self) {
        let Some((workspace, pages)) = &mut self.launch_pages else { return };
        let pages = std::mem::take(pages);
        if *workspace != self.active_project_id {
            return;
        }
        for page in pages {
            let pane = self.tab_bar_states.iter()
                .find(|(_, bar)| bar.tabs.iter().any(|tab| tab.pane_type == page))
                .map(|(pane, _)| pane.clone());
            match pane {
                Some(pane) => self.open_content_on_pane(pane, page, None),
                None => self.open_content_on_active_pane(page, None),
            };
        }
    }

    /// Store the waiting change of the open workspace. The backend takes it only until another one opens.
    pub(super) fn send_waiting_layout(&mut self) -> Option<JoinHandle<()>> {
        if self.workspace_activation.required() && !self.workspace_activation_is_admitted() {
            return None;
        }
        let snapshot = self.capture_layout_snapshot();
        if snapshot.project_id != self.active_project_id {
            return None;
        }
        let announced = std::mem::take(&mut self.layout.announced);
        let request = self.layout.state.take_waiting(snapshot.to_layout_state(), announced)?;
        self.send_layout_request(request, &snapshot)
    }

    /// Store a change that the delayed save has not stored yet. The wait is bounded.
    pub(super) fn store_layout_before_exit(&mut self) {
        // A note that got its document just now is stored under that document.
        if let Some(ctx) = self.frame_ctx.clone() {
            self.drive_new_note_saves(&ctx);
        }
        let mut tasks = std::mem::take(&mut self.layout.tasks);
        tasks.extend(self.send_waiting_layout());
        self.end_layout_requests(tasks, UNSAVED_TEXT_WAIT);
    }

    pub(super) fn end_layout_requests(&self, tasks: Vec<JoinHandle<()>>, wait: Duration) {
        let deadline = Instant::now() + wait;
        for task in tasks {
            Self::drain_runtime_task(self.runtime(), task, deadline.saturating_duration_since(Instant::now()));
        }
    }

    /// The one line about a layout that could not be loaded or stored. It stays until that succeeds.
    pub(super) fn layout_save_status_segment(&mut self, ui: &mut egui::Ui) {
        // Without a server the bar says so already.
        if self.backend_down {
            return;
        }
        let text = if self.layout.state.load_failed() {
            "The saved window layout could not be loaded. Handshake tries again, and saves no changes of the window until then."
        } else if self.layout.state.save_failed() {
            "The window layout could not be saved. The last changes may be missing after a restart."
        } else {
            return;
        };
        let color = self.current_theme.palette().text_subtle;
        let response = ui.add(egui::Label::new(egui::RichText::new(text).color(color)));
        ui.ctx().accesskit_node_builder(response.id, |node| {
            node.set_role(egui::accesskit::Role::Status);
            node.set_author_id("layout.save-failed".to_owned());
            node.set_label(text.to_owned());
        });
    }
}
