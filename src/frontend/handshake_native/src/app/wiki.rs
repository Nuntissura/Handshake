//! Between the wiki crate and the egui host: what the panes report goes in, questions go out.

use std::sync::{mpsc, Arc, Mutex};

use handshake_app_state_wiki::{Act, Answer, Inputs, Wiki};

use super::HandshakeApp;
use crate::editor_pane_factories::{placeholder_pane_type, WIKI_PAGE_PANE_LABEL};
use crate::graph::wiki_page_panel::WikiView;
use crate::quick_switcher::NavDispatchOutcome;

/// What the panes draw, and what they report.
#[derive(Default)]
pub(crate) struct WikiPages {
    pub(crate) state: Wiki,
    pub(crate) view: WikiView,
    pub(crate) acts: Vec<Act>,
    /// The pages that were drawn since the last update.
    pub(crate) drawn: Vec<String>,
}

pub(crate) type SharedWikiPages = Arc<Mutex<WikiPages>>;

pub(super) struct WikiHost {
    pub(super) pages: SharedWikiPages,
    /// The page that was drawn last in this workspace, for the command that opens it again.
    last: Option<String>,
    sender: mpsc::Sender<Answer>,
    answers: mpsc::Receiver<Answer>,
}

impl Default for WikiHost {
    fn default() -> Self {
        let (sender, answers) = mpsc::channel();
        Self { pages: SharedWikiPages::default(), last: None, sender, answers }
    }
}

impl HandshakeApp {
    pub(super) fn drive_wiki(&mut self, ctx: &egui::Context, workspace: &str) {
        let pane = placeholder_pane_type(WIKI_PAGE_PANE_LABEL);
        let tabs = self.tab_bar_states.values().flat_map(|bar| &bar.tabs).filter(|tab| tab.pane_type == pane);
        let mut open = tabs.filter_map(|tab| tab.content_id.clone()).collect::<Vec<_>>();
        let host = &mut self.editor_mounts.secondary.wiki;
        let answers = host.answers.try_iter().collect();
        let update = {
            let mut pages = host.pages.lock().unwrap_or_else(|error| error.into_inner());
            let pages = &mut *pages;
            let mut acts = std::mem::take(&mut pages.acts);
            let drawn = std::mem::take(&mut pages.drawn);
            if pages.state.workspace() != workspace {
                pages.view.clear();
                acts.clear();
                host.last = None;
            } else if let Some(last) = drawn.last() {
                host.last = Some(last.clone());
            }
            open.extend(drawn);
            let update = pages.state.update(Inputs { workspace, open: &open }, acts, answers);
            for news in &update.news {
                pages.view.take(workspace, news);
            }
            pages.view.keep(&pages.state);
            update
        };
        for ask in update.asks {
            let (backend, sender, wake) = (self.loom_backend(), self.editor_mounts.secondary.wiki.sender.clone(), ctx.clone());
            self.any_runtime().spawn(async move {
                let _ = sender.send(handshake_backend_wiki::ask(&backend, ask).await);
                wake.request_repaint();
            });
        }
        if update.changed {
            ctx.request_repaint();
        }
    }

    /// The page that was open last, or else the quick switcher to choose one.
    pub(super) fn open_last_wiki_page(&mut self, ctx: &egui::Context) -> bool {
        let host = &self.editor_mounts.secondary.wiki;
        let is_current = {
            let pages = host.pages.lock().unwrap_or_else(|error| error.into_inner());
            pages.state.workspace() == self.active_project_id.trim()
        };
        if let Some(page) = host.last.clone().filter(|_| is_current) {
            return self.open_content_on_active_pane(placeholder_pane_type(WIKI_PAGE_PANE_LABEL), Some(page));
        }
        self.open_quick_switcher();
        self.quick_switcher.acts.push(handshake_app_state_quick_switcher::Act::Type("wiki".to_owned()));
        self.quick_switcher_nav_status =
            Some("No active wiki projection. Choose a wiki page from Quick Switcher.".to_owned());
        true
    }

    pub(super) fn open_wiki_tab(&mut self, page: &str) -> NavDispatchOutcome {
        let label = self.nav_pending_label.clone().unwrap_or_else(|| page.to_owned());
        match self.open_navigator_tab(placeholder_pane_type(WIKI_PAGE_PANE_LABEL), page.to_owned(), &label) {
            Some(surface) => NavDispatchOutcome::Opened { surface },
            None => NavDispatchOutcome::NoTargetPane,
        }
    }
}
