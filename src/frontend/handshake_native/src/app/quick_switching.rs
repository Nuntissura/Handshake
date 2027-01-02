//! Between the quick switcher crate and the egui host.

use std::sync::mpsc;
use std::time::Instant;

use handshake_app_state_quick_switcher::{Act, Answer, Hit, QuickSwitcher};

use super::HandshakeApp;
use crate::quick_switcher::{dispatch_target, show, NavDispatchOutcome};

pub(super) struct QuickSwitcherHost {
    pub(super) state: QuickSwitcher,
    pub(super) acts: Vec<Act>,
    sender: mpsc::Sender<Answer>,
    answers: mpsc::Receiver<Answer>,
}

impl Default for QuickSwitcherHost {
    fn default() -> Self {
        let (sender, answers) = mpsc::channel();
        Self { state: QuickSwitcher::default(), acts: Vec::new(), sender, answers }
    }
}

impl QuickSwitcherHost {
    /// Another sign-in. An answer that still comes is not read.
    pub(super) fn forget(&mut self) {
        (self.sender, self.answers) = mpsc::channel();
        self.state.forget();
    }
}

impl HandshakeApp {
    pub(super) fn open_quick_switcher(&mut self) {
        let is_menu = |target: &String| {
            ["menu.edit.quick-switcher", "menu.view.open-quick-switcher", "menu.go.quick-switcher"]
                .contains(&target.as_str())
        };
        if let Some(target) = self.dispatched_target().filter(is_menu) {
            let state = &self.quick_switcher.state;
            let expected = state.openings().wrapping_add(u64::from(!state.is_open()));
            self.observed.switcher_open.begin(Instant::now(), &target, expected);
        }
        self.quick_switcher.acts.push(Act::Open);
    }

    pub(super) fn drive_quick_switcher(&mut self, ctx: &egui::Context) {
        let host = &mut self.quick_switcher;
        let (answers, acts) = (host.answers.try_iter().collect(), std::mem::take(&mut host.acts));
        self.update_quick_switcher(ctx, acts, answers);
        if self.quick_switcher.state.is_open() {
            let acts = show(ctx, &self.quick_switcher.state);
            if !acts.is_empty() {
                ctx.request_repaint();
                self.update_quick_switcher(ctx, acts, Vec::new());
            }
        }
    }

    fn update_quick_switcher(&mut self, ctx: &egui::Context, acts: Vec<Act>, answers: Vec<Answer>) {
        let now = Instant::now();
        let update = self.quick_switcher.state.update(now, &self.active_project_id, acts, answers);
        if let Some(moment) = update.wake {
            ctx.request_repaint_after(moment - now);
        }
        for ask in update.asks {
            let (backend, sender) = (self.loom_backend(), self.quick_switcher.sender.clone());
            let ctx = ctx.clone();
            self.any_runtime().spawn(async move {
                if sender.send(handshake_backend_search::ask(&backend, ask).await).is_ok() {
                    ctx.request_repaint();
                }
            });
        }
        if let Some(hit) = update.chosen {
            self.open_hit(&hit);
            ctx.request_repaint();
        }
    }

    /// Opens what a search found. The status bar says it when that is not possible.
    pub(super) fn open_hit(&mut self, hit: &Hit) {
        self.nav_pending_label = Some(hit.title.clone());
        let outcome = dispatch_target(self, &hit.target());
        self.nav_pending_label = None;
        self.quick_switcher_nav_status = match outcome {
            NavDispatchOutcome::Opened { .. } => None,
            other => Some(other.status_text()),
        };
    }
}
