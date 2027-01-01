//! Between the tags crate and the egui host: what the pane reports goes in, questions go out.

use std::sync::{mpsc, Arc, Mutex};
use std::time::Instant;

use handshake_app_state_tags::{Act, Answer, Inputs, Navigation, Reference, Tags};
use handshake_backend_loom::LoomBackend;

use super::{HandshakeApp, PaneType};
use crate::graph::tags_panel::{TagsEvent, TagsView};

/// What the pane draws, and what it reports.
#[derive(Default)]
pub(crate) struct TagsPage {
    pub(crate) state: Tags,
    pub(crate) view: TagsView,
    pub(crate) events: Vec<TagsEvent>,
}

pub(crate) type SharedTagsPage = Arc<Mutex<TagsPage>>;

pub(super) struct TagsHost {
    pub(super) page: SharedTagsPage,
    sender: mpsc::Sender<Answer>,
    answers: mpsc::Receiver<Answer>,
}

impl Default for TagsHost {
    fn default() -> Self {
        let (sender, answers) = mpsc::channel();
        Self { page: SharedTagsPage::default(), sender, answers }
    }
}

impl HandshakeApp {
    /// The workspace routes for the account that is signed in now.
    pub(super) fn loom_backend(&self) -> LoomBackend {
        LoomBackend::new(self.rich_doc_base_url.clone(), self.local_account.context().cloned())
    }

    pub(super) fn drive_tags(&mut self, ctx: &egui::Context, workspace: &str) {
        let pane = crate::editor_pane_factories::placeholder_pane_type(crate::editor_pane_factories::TAGS_PANE_LABEL);
        let inputs = Inputs {
            workspace,
            open: self.any_tab_of_type(&pane),
            shown: self.is_shown(&pane),
            links_revision: crate::rich_editor::wikilinks::runtime::backlinks_revision(ctx, workspace),
        };
        let answers = self.editor_mounts.secondary.tags.answers.try_iter().collect();
        let mut opened = None;
        let update = {
            let mut page = self.editor_mounts.secondary.tags.page.lock().unwrap_or_else(|error| error.into_inner());
            let mut acts = Vec::new();
            for event in std::mem::take(&mut page.events) {
                match event {
                    TagsEvent::Act(act) => acts.push(act),
                    TagsEvent::OpenMember(block) => opened = Some(block),
                }
            }
            let update = page.state.update(Instant::now(), inputs, acts, answers);
            let visit = page.state.visit();
            page.view.observe(workspace, visit);
            for navigation in &update.navigation {
                match *navigation {
                    Navigation::Reached(action) => page.view.reached(action),
                    Navigation::Left(action) => page.view.left(action),
                }
            }
            update
        };
        for ask in update.asks {
            let (backend, sender, wake) = (self.loom_backend(), self.editor_mounts.secondary.tags.sender.clone(), ctx.clone());
            self.any_runtime().spawn(async move {
                let _ = sender.send(handshake_backend_tags::ask(&backend, ask).await);
                wake.request_repaint();
            });
        }
        if let Some(status) = update.status {
            self.quick_switcher_nav_status = status;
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

    /// From a tag in a note to the page of that tag.
    pub(super) fn follow_tag(&mut self, link: &crate::rich_editor::document_model::HsLinkNode) {
        use crate::rich_editor::document_model::TagReference;
        let reference = match link.tag_reference() {
            Some(TagReference::HubId { id, .. }) => Reference::Hub(id.to_owned()),
            Some(TagReference::NormalizedName { canonical_name, raw_label }) => {
                Reference::Name { canonical: canonical_name.to_owned(), label: raw_label.to_owned() }
            }
            Some(TagReference::Unclassified { .. }) => Reference::Unclear,
            None => Reference::NotATag,
        };
        let mut page = self.editor_mounts.secondary.tags.page.lock().unwrap_or_else(|error| error.into_inner());
        page.events.push(TagsEvent::Act(Act::Follow(reference)));
        drop(page);
        let pane = crate::editor_pane_factories::placeholder_pane_type(crate::editor_pane_factories::TAGS_PANE_LABEL);
        self.open_content_on_active_pane(pane, None);
    }
}
