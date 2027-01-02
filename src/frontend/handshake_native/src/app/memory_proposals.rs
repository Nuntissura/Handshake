//! Between the memory proposals crate and the egui host: what is selected, the dialog and the notice.

use std::sync::mpsc;

use handshake_app_state_memory_proposals::proposal::{Decision, DraftError, MemoryClass, Proposal, Source, Stage, Waiting};
use handshake_app_state_memory_proposals::status::Status;
use handshake_app_state_memory_proposals::{Act, Answer, Ask, Draft, Inputs, MemoryProposals, Origin, Question, Scope};
use handshake_backend_memory_proposals::MemoryProposalsBackend;
use sha2::{Digest, Sha256};

use super::{HandshakeApp, PaneId, PaneType};
use crate::accessibility::emit_interactive_node;
use crate::fems::memory_proposal as window;
use crate::interop::interaction_bus::PendingMemoryProposalRequest;
use crate::interop::{InteractionBus, SharedSelection};

const NOTICE: &str = "fems-propose-status";
const STRIP: &str = "fems-propose-status-strip";

pub(super) struct MemoryProposalsHost {
    pub(super) state: MemoryProposals,
    /// As the shared selection has it.
    pub(super) scope: Option<Scope>,
    acts: Vec<Act>,
    sender: mpsc::Sender<Answer>,
    answers: mpsc::Receiver<Answer>,
}

impl Default for MemoryProposalsHost {
    fn default() -> Self {
        let (sender, answers) = mpsc::channel();
        Self { state: MemoryProposals::default(), scope: None, acts: Vec::new(), sender, answers }
    }
}

impl MemoryProposalsHost {
    pub(super) fn status_value(&self) -> Option<String> {
        self.state.status.as_ref().map(|status| status.value.clone())
    }
}

/// The document a selected text is in.
pub(super) struct TextSource {
    pub(super) document_id: String,
    /// Of a code file, because the backend has only what was stored of it.
    pub(super) document_content: Option<String>,
}

impl HandshakeApp {
    pub(super) fn authoritative_text_source_for_pane(
        &self,
        pane_id: &PaneId,
        workspace_id: &str,
    ) -> Option<TextSource> {
        let tab_bar = self.tab_bar_states.get(pane_id.as_ref())?;
        let tab = tab_bar
            .active()
            .filter(|tab| matches!(tab.pane_type, PaneType::CodeSymbol | PaneType::LoomWikiPage))
            .or_else(|| {
                // Opening Relevant Memory activates that utility tab in the same pane. Resolve
                // proposal provenance from the exact editor context retained immediately before
                // that navigation, rather than misclassifying the still-valid selection as an
                // identity-less utility-pane selection.
                let (retained_pane, retained_context) = self.last_editor_memory_context.as_ref()?;
                if retained_pane != pane_id || retained_context.workspace_id != workspace_id {
                    return None;
                }
                let retained_document_id = retained_context.document_id.as_deref()?;
                tab_bar.tabs.iter().find(|tab| {
                    matches!(tab.pane_type, PaneType::CodeSymbol | PaneType::LoomWikiPage)
                        && tab
                            .content_id
                            .as_deref()
                            .is_some_and(|content_id| content_id.trim() == retained_document_id)
                })
            })?;
        let tab_document_id = tab
            .content_id
            .as_deref()
            .map(str::trim)
            .filter(|id| !id.is_empty() && !crate::editor_pane_factories::is_new_note_id(id))?;
        match tab.pane_type {
            PaneType::LoomWikiPage => Some(TextSource {
                document_id: tab_document_id.to_owned(),
                document_content: None,
            }),
            PaneType::CodeSymbol => {
                let source_id = self
                    .code_opening
                    .sources
                    .get(&workspace_id, &tab_document_id)?
                    .clone();
                let panel = self
                    .editor_mounts
                    .code_documents
                    .panel_for_content_id(Some(tab_document_id));
                Some(TextSource {
                    document_id: source_id,
                    document_content: Some(panel.buffer().to_string()),
                })
            }
            _ => None,
        }
    }

    /// A block or a node is a source by itself.
    fn selection_source(&self, selection: &SharedSelection, workspace: &str) -> Option<TextSource> {
        let id = match selection {
            SharedSelection::None => return None,
            SharedSelection::TextRange { pane_id, .. } => {
                return self.authoritative_text_source_for_pane(pane_id, workspace);
            }
            SharedSelection::BlockRef { block_id, .. } => block_id,
            SharedSelection::NodeRef { node_id, .. } => node_id,
        };
        (!id.trim().is_empty()).then(|| TextSource { document_id: id.clone(), document_content: None })
    }

    pub(super) fn draft_memory_proposal(&mut self, request: PendingMemoryProposalRequest) {
        let PendingMemoryProposalRequest { workspace_id: workspace, workspace_generation: generation, selection, emitter } =
            request;
        let actor = match (&emitter, selection.pane_id()) {
            (Some(emitter), _) => emitter.actor_id().to_owned(),
            (None, Some(pane)) => crate::event_emitter::native_editor_actor_id(pane.as_ref()),
            (None, None) => crate::event_emitter::DEFAULT_ACTOR_ID.to_owned(),
        };
        let source = self.selection_source(&selection, &workspace);
        let proposal = proposal(&selection, source, &workspace, actor);
        let operation = uuid::Uuid::new_v4().to_string();
        self.memory_proposals.acts.push(Act::Draft { scope: Scope { workspace, generation }, operation, proposal });
    }

    /// The text stays as it was when the dialog opened, but it must still be the pane and the document that are in use.
    /// `None` when the selection cannot be read now.
    fn memory_draft_origin(&self, ctx: &egui::Context, draft: &Draft) -> Option<Origin> {
        let bus = InteractionBus::get_or_init(ctx);
        let (selection, focused) =
            InteractionBus::with_try_lock(&bus, |bus| (bus.shared_selection().clone(), bus.focus_owner().cloned()))?;
        let Source { workspace_id, document_id, pane_id, .. } = &draft.proposal.source;
        // An edit in the code editor clears the selection while the editor stays in front.
        let (pane, source) = match &selection {
            SharedSelection::None => {
                let pane = focused.or_else(|| self.active_pane.clone());
                let source = pane.as_ref().and_then(|pane| self.authoritative_text_source_for_pane(pane, workspace_id));
                (pane, source)
            }
            selection => (selection.pane_id().cloned(), self.selection_source(selection, workspace_id)),
        };
        let same = pane.is_some_and(|pane| pane.as_ref() == pane_id)
            && source.is_some_and(|source| source.document_id == *document_id);
        Some(if same { Origin::Same } else { Origin::Moved })
    }

    /// After the panes, so that a pane or a document that was changed in this frame counts.
    pub(super) fn drive_memory_proposals(&mut self, ctx: &egui::Context) {
        if !self.step_memory_proposals(ctx) {
            return ctx.request_repaint();
        }
        let MemoryProposalsHost { state, acts, .. } = &mut self.memory_proposals;
        let mut decision = None;
        if let Some(draft) = &mut state.draft {
            let palette = self.current_theme.palette();
            egui::Window::new("Propose to Memory")
                .id(egui::Id::new("fems-propose-to-memory-dialog"))
                .collapsible(false)
                .resizable(false)
                .anchor(egui::Align2::CENTER_CENTER, egui::vec2(0.0, 0.0))
                .show(ctx, |ui| {
                    acts.extend(window::show_dialog(ui, &palette, &mut draft.proposal));
                    if let Some(status) = &state.status {
                        ui.separator();
                        let line = ui.colored_label(palette.error_text, &status.details);
                        name_status(ui, line.id, window::FEMS_PROPOSE_STATUS_AUTHOR_ID, "Propose to Memory outcome", status);
                    }
                });
        } else if let Some(status) = &state.status {
            let act = show_notice(ctx, state, status);
            if let Some(Act::Decide(chosen)) = act {
                decision = Some(chosen);
            }
            acts.extend(act);
        }
        if self.memory_proposals.acts.is_empty() {
            return;
        }
        self.step_memory_proposals(ctx);
        if let Some(decision) = decision.filter(|_| self.memory_proposals.state.is_deciding()) {
            let button = match decision {
                Decision::Approved => window::FEMS_REVIEW_APPROVE_AUTHOR_ID,
                Decision::Rejected => window::FEMS_REVIEW_REJECT_AUTHOR_ID,
            };
            crate::mcp::argus::acknowledge_action_effect_allow_target_transition(ctx, button);
        }
        ctx.request_repaint();
    }

    /// Returns false when it has to wait, because an open draft cannot be compared with the selection now.
    fn step_memory_proposals(&mut self, ctx: &egui::Context) -> bool {
        let origin = match &self.memory_proposals.state.draft {
            None => Origin::Same,
            Some(draft) => match self.memory_draft_origin(ctx, draft) {
                None => return false,
                Some(origin) => origin,
            },
        };
        let host = &mut self.memory_proposals;
        let inputs = Inputs { scope: host.scope.clone(), origin };
        let update = host.state.update(inputs, std::mem::take(&mut host.acts), host.answers.try_iter().collect());
        for ask in update.asks {
            self.send_memory_question(ctx, ask);
        }
        true
    }

    fn send_memory_question(&self, ctx: &egui::Context, ask: Ask) {
        let backend =
            MemoryProposalsBackend::new(self.rich_doc_base_url.clone(), self.local_account.context().cloned());
        let (sender, ctx) = (self.memory_proposals.sender.clone(), ctx.clone());
        let watched =
            matches!(ask.question, Question::Send(_)).then(crate::diagnostics::register_backend_operation);
        self.any_runtime().spawn(async move {
            let answer = backend.ask(ask).await;
            if let Some(operation) = watched {
                operation.complete();
            }
            if sender.send(answer).is_ok() {
                ctx.request_repaint();
            }
        });
    }

    /// The notice gets its own strip above the panes, so it covers no control of a pane. It is drawn there later in
    /// this frame.
    pub(super) fn reserve_memory_notice(&self, ctx: &egui::Context) {
        let state = &self.memory_proposals.state;
        if state.draft.is_some() || state.status.is_none() {
            return;
        }
        let drawn = ctx.memory(|memory| memory.area_rect(egui::Id::new(NOTICE)));
        let strip = egui::TopBottomPanel::top(STRIP)
            .exact_height(drawn.map_or(84.0, |notice| notice.height()))
            .frame(egui::Frame::new().fill(ctx.style().visuals.panel_fill))
            .show_separator_line(false)
            .show(ctx, |_| {})
            .response
            .rect;
        ctx.data_mut(|data| data.insert_temp(egui::Id::new(STRIP), Some(strip)));
    }
}

fn proposal(
    selection: &SharedSelection,
    source: Option<TextSource>,
    workspace: &str,
    actor_id: String,
) -> Result<Proposal, DraftError> {
    let (document_id, document) =
        source.map_or((String::new(), None), |source| (source.document_id, source.document_content));
    let (pane, range, content) = match selection {
        SharedSelection::None => return Err(DraftError::NoSelection),
        SharedSelection::TextRange { pane_id, start, end, text, .. } => (pane_id, Some((*start, *end)), text.clone()),
        SharedSelection::BlockRef { pane_id, block_id: id } | SharedSelection::NodeRef { pane_id, node_id: id, .. } => {
            (pane_id, None, format!("loom://{id}"))
        }
    };
    let (selection_start, selection_end) = range.unwrap_or((0, content.len()));
    let source = Source {
        document_id: document_id.trim().to_owned(),
        selection_start,
        selection_end,
        content_hash: window::content_hash_of_selection(&content),
        document_content_hash: document
            .as_ref()
            .map(|document| Sha256::digest(document.as_bytes()).iter().map(|byte| format!("{byte:02x}")).collect()),
        pane_id: pane.to_string(),
        workspace_id: workspace.to_owned(),
    };
    Proposal { class: MemoryClass::default(), content, source, document, actor_id }.checked()
}

fn name_status(ui: &egui::Ui, id: egui::Id, author_id: &str, label: &str, status: &Status) {
    ui.ctx().accesskit_node_builder(id, |node| {
        node.set_role(egui::accesskit::Role::Status);
        node.set_author_id(author_id.to_owned());
        node.set_label(label.to_owned());
        node.set_value(status.value.clone());
    });
}

/// It stays until a person closes it, so that the result is always seen.
fn show_notice(ctx: &egui::Context, state: &MemoryProposals, status: &Status) -> Option<Act> {
    // A notice that came up in this frame has no strip yet.
    let strip = ctx.data_mut(|data| data.remove_temp::<Option<egui::Rect>>(egui::Id::new(STRIP))).flatten();
    if strip.is_none() {
        ctx.request_repaint();
    }
    let top = strip.map_or(ctx.available_rect().top(), |strip| strip.top());
    let name_review =
        |ui: &egui::Ui, id| name_status(ui, id, window::FEMS_REVIEW_STATUS_AUTHOR_ID, "FEMS proposal review status", status);
    let mut act = None;
    egui::Window::new("Propose to Memory")
        .id(egui::Id::new(NOTICE))
        .constrain_to(ctx.content_rect().with_min_y(top))
        .collapsible(false)
        .resizable(false)
        .pivot(egui::Align2::CENTER_TOP)
        .fixed_pos(egui::pos2(ctx.content_rect().center().x, top))
        .show(ctx, |ui| {
            ui.set_max_width(480.0);
            let line = ui.label(&status.plain);
            name_status(ui, line.id, window::FEMS_PROPOSE_STATUS_AUTHOR_ID, "Propose to Memory outcome", status);
            let (target, enabled) = (state.target.as_ref(), !state.is_deciding());
            if let Some(target) = target {
                ui.separator();
                if let Some(content) = &target.content {
                    let question = ui.strong("Store this text in memory?");
                    name_review(ui, question.id);
                    egui::ScrollArea::vertical().max_height(240.0).show(ui, |ui| {
                        let text = ui.label(content);
                        emit_interactive_node(ui.ctx(), text.id, "fems-review.text");
                    });
                    act = review_buttons(ui, enabled, target);
                } else {
                    let missing = ui.label("The proposed text could not be loaded, so it cannot be approved here.");
                    name_review(ui, missing.id);
                }
            }
            if target.is_some() || status.about_review || status.plain != status.details {
                crate::waiting_items::details_fold(ui, "fems-review.details", |ui| {
                    ui.label(&status.details);
                    if let Some(target) = target {
                        let id = &target.proposal_id;
                        ui.label(match (enabled, target.stage == Stage::Approved) {
                            (false, true) => format!("Committing approved proposal {id}"),
                            (false, false) => format!("Reviewing proposal {id}"),
                            (true, true) => format!("Proposal {id} is approved and awaiting explicit commit"),
                            (true, false) => format!("Proposal {id} is pending operator review"),
                        });
                        if target.content.is_none() {
                            act = review_buttons(ui, enabled, target);
                        }
                    } else if status.about_review {
                        let line = ui.label("FEMS proposal review state");
                        name_review(ui, line.id);
                    }
                });
            }
            if target.is_none() {
                if state.can_retry() {
                    let retry = ui.button("Retry pending review refresh");
                    emit_interactive_node(ui.ctx(), retry.id, window::FEMS_REVIEW_REFRESH_RETRY_AUTHOR_ID);
                    if retry.clicked() {
                        act = Some(Act::Retry);
                    }
                } else if ui.button("OK").clicked() {
                    act = Some(Act::Dismiss);
                }
            }
        });
    act
}

fn review_buttons(ui: &mut egui::Ui, enabled: bool, target: &Waiting) -> Option<Act> {
    let approved = target.stage == Stage::Approved;
    let approve = if approved { "Store it now" } else { "Approve" };
    let mut act = None;
    ui.horizontal(|ui| {
        for (label, author_id, enabled, decision) in [
            (approve, window::FEMS_REVIEW_APPROVE_AUTHOR_ID, enabled, Decision::Approved),
            ("Reject", window::FEMS_REVIEW_REJECT_AUTHOR_ID, enabled && !approved, Decision::Rejected),
        ] {
            let button = ui.add_enabled(enabled, egui::Button::new(label));
            emit_interactive_node(ui.ctx(), button.id, author_id);
            ui.ctx().accesskit_node_builder(button.id, |node| match enabled {
                true => node.clear_disabled(),
                false => node.set_disabled(),
            });
            let by_model = enabled
                && ui.input(|input| {
                    input.accesskit_action_requests(button.id, egui::accesskit::Action::Click).next().is_some()
                });
            // The next proposal can take this place at once; a double click must not decide on it unread.
            let repeated = crate::accessibility::is_repeated_click(ui.ctx());
            if (button.clicked() && !repeated) || by_model {
                act = Some(Act::Decide(decision));
            }
        }
    });
    act
}
