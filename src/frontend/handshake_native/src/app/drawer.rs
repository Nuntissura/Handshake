//! Between the drawer counts crate and the egui host, and the place of the drawer in the window.

use std::sync::mpsc;

use handshake_app_state_drawer_counts::{Answer, Card, DrawerCounts, Inputs};

use super::{HandshakeApp, PaneType};
use crate::stash_shelf::{DrawerCardKind, DrawerColors, DrawerEvent, DrawerStashShelf, DRAWER_PANEL_ID};

pub(super) struct DrawerHost {
    shelf: DrawerStashShelf,
    counts: DrawerCounts,
    sender: mpsc::Sender<Answer>,
    answers: mpsc::Receiver<Answer>,
}

impl Default for DrawerHost {
    fn default() -> Self {
        let (sender, answers) = mpsc::channel();
        Self { shelf: DrawerStashShelf::new(), counts: DrawerCounts::default(), sender, answers }
    }
}

impl HandshakeApp {
    /// Call it after the search rail: egui puts a later bottom panel above an earlier one, and the drawer
    /// belongs above the rail.
    pub(super) fn drive_drawer(&mut self, ctx: &egui::Context) {
        self.read_drawer_counts(ctx);
        let palette = self.current_theme.palette();
        let colors = DrawerColors {
            panel_bg: palette.bg,
            card_bg: palette.surface,
            card_text: palette.text,
            muted_text: palette.text_subtle,
            badge_bg: palette.accent_soft,
            badge_text: palette.text,
            error_text: palette.error_text,
            affordance_bg: palette.raised_bg(),
            affordance_hover_bg: palette.accent_soft,
            affordance_text: palette.text,
            resize_idle: palette.divider_idle,
            resize_hover: palette.divider_hover,
        };
        let open = self.bottom_drawer_open;
        let DrawerHost { shelf, counts, .. } = &mut self.drawer;
        let mut event = None;
        if open {
            let available = ctx.available_rect().height();
            shelf.use_kept_height(ctx);
            // The rail and the status bar stay below the drawer.
            shelf.clamp_height(available, crate::search_rail::RAIL_HEIGHT + 24.0);
            event = egui::TopBottomPanel::bottom(DRAWER_PANEL_ID)
                .exact_height(shelf.height)
                .frame(egui::Frame::new().fill(colors.panel_bg))
                .show(ctx, |ui| shelf.show_open_panel(ui, counts, colors))
                .inner;
        }
        if shelf.show_affordance(ctx, open, colors) {
            self.bottom_drawer_open = !open;
            ctx.request_repaint();
        }
        if let Some(DrawerEvent::OpenCard(kind)) = event {
            let page = match kind {
                DrawerCardKind::Agenda => PaneType::LoomDailyJournal,
                DrawerCardKind::Lists => Self::block_collections_pane_type(),
                DrawerCardKind::Notes => PaneType::LoomWikiPage,
                DrawerCardKind::Mail => return,
            };
            self.open_content_on_active_pane(page, None);
            ctx.request_repaint();
        }
    }

    fn read_drawer_counts(&mut self, ctx: &egui::Context) {
        let inputs = Inputs { open: self.bottom_drawer_open, workspace: &self.active_project_id };
        let answers = self.drawer.answers.try_iter().collect();
        let update = self.drawer.counts.update(answers, inputs);
        if update.changed {
            ctx.request_repaint();
        }
        for ask in update.asks {
            let (backend, sender, ctx) = (self.loom_backend(), self.drawer.sender.clone(), ctx.clone());
            self.any_runtime().spawn(async move {
                let answer = handshake_backend_drawer_counts::ask(&backend, ask, &handshake_app_state_drawer_counts::utc_date(std::time::SystemTime::now())).await;
                if sender.send(answer).is_ok() {
                    ctx.request_repaint();
                }
            });
        }
    }
}

/// Mail has no numbers: nothing reads mail yet.
pub(crate) fn counted(kind: DrawerCardKind) -> Option<Card> {
    match kind {
        DrawerCardKind::Agenda => Some(Card::Agenda),
        DrawerCardKind::Lists => Some(Card::Lists),
        DrawerCardKind::Notes => Some(Card::Notes),
        DrawerCardKind::Mail => None,
    }
}
