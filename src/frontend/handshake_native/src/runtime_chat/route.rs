//! The connected Runtime Chat: one message is one launch of Operator Chat, and its stored text is the answer.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use super::live::LiveAnswer;
use crate::backend_client::EngineProfileSnapshotV1;
use handshake_layout_snapshot::ChatChoice;
use crate::operator_chat_pane::{
    launch_refusal_reason, model_gone, models_that_cannot_have_a_profile, profile_offers, usable_models, WantedModel,
    FolderCheck, FolderOffer, LaunchCell, MadeProfileCell, ModelsCell, OperatorChatBackend,
    OperatorChatLaunchSelection, OperatorChatModelInventory, TranscriptCell, CHOOSE_FOLDER_WIDTH,
    BEGINS_NEW_CHAT, CHAT_STOPPED, CONTINUES_CHAT, FOLDER_PURPOSE, NO_MODEL_HINT, OLDER_LEFT_OUT,
    PREVIOUS_CHAT_UNAVAILABLE, PROFILE_NOT_MADE, STOPPED_ANSWER, STOPPED_UNSTORED, stopped_run,
};
use crate::theme::HsPalette;

const CHOOSE_MODEL_AUTHOR_ID: &str = "runtime-chat-choose-model";
const FOLDER_AUTHOR_ID: &str = "runtime-chat-folder";
const CHOOSE_FOLDER_AUTHOR_ID: &str = "runtime-chat-choose-folder";
const NEW_CHAT_AUTHOR_ID: &str = "runtime-chat-new-chat";
const NOTE_AUTHOR_ID: &str = "runtime-chat-note";
/// Under this name the model and the folder of this chat are kept.
const KEPT_CHAT: &str = "runtime-chat";
/// The answer is stored with the end of the turn. A read that comes too early is repeated.
const READS: u8 = 4;
const READ_AGAIN_AFTER: Duration = Duration::from_secs(1);
const MODELS_NOT_READ: &str = "The models could not be read. Choose a model to try again.";
const SEE_EARLIER: &str =
    "Look under \"Earlier chats and runs\" in Operator Chat before you send it again.";

enum Step {
    Launch(LaunchCell),
    /// The run is known; its text is asked for at `at`.
    Read {
        run_id: String,
        left: u8,
        at: Instant,
        cell: Option<TranscriptCell>,
    },
}

struct Pending {
    generation: u64,
    message: String,
    step: Step,
    live: LiveAnswer,
}

pub(super) struct Finished {
    pub generation: u64,
    pub message: String,
    pub end: End,
}

/// The end of one message. The note says why there is no answer.
pub(super) enum End {
    Answer(String),
    /// The person stopped it after the model had written this.
    Stopped(String),
    NoAnswer,
}

pub(super) struct ChatRoute {
    backend: Arc<dyn OperatorChatBackend>,
    workspace_id: Option<String>,
    /// The workspace can close for a moment, for example when the backend is away. The chat stays then.
    open: bool,
    models: Option<ModelsCell>,
    asked_for_models: bool,
    inventory: OperatorChatModelInventory,
    choosing: bool,
    choice: Option<(OperatorChatLaunchSelection, String)>,
    /// The profile that is being made, and then the one to choose when the models are read again.
    making: Option<(EngineProfileSnapshotV1, MadeProfileCell)>,
    choose: Option<EngineProfileSnapshotV1>,
    folder: String,
    folder_offer: FolderOffer,
    folder_check: FolderCheck,
    pending: Option<Pending>,
    /// The last run of the chat that the next message continues. A new sign-in begins with none.
    previous_run_id: Option<String>,
    note: Option<String>,
    /// What the stored layout holds for this chat, as far as it was taken over.
    kept: ChatChoice,
    wanted: WantedModel,
    saved: Option<OperatorChatLaunchSelection>,
}

impl std::fmt::Debug for ChatRoute {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ChatRoute")
            .field("workspace_id", &self.workspace_id)
            .field("active_generation", &self.active_generation())
            .finish_non_exhaustive()
    }
}

impl ChatRoute {
    pub(super) fn new(backend: Arc<dyn OperatorChatBackend>) -> Self {
        Self {
            backend,
            workspace_id: None,
            open: false,
            models: None,
            asked_for_models: false,
            inventory: OperatorChatModelInventory::default(),
            choosing: false,
            choice: None,
            making: None,
            choose: None,
            folder: String::new(),
            folder_offer: FolderOffer::default(),
            folder_check: FolderCheck::default(),
            pending: None,
            previous_run_id: None,
            note: None,
            kept: ChatChoice::default(),
            wanted: WantedModel::default(),
            saved: None,
        }
    }

    /// Whether the workspace is another one than before. Nothing of the old one stays.
    pub(super) fn set_workspace(&mut self, workspace_id: Option<&str>) -> bool {
        self.open = workspace_id.is_some();
        if !self.open || self.workspace_id.as_deref() == workspace_id {
            return false;
        }
        *self = Self {
            workspace_id: workspace_id.map(str::to_owned),
            open: true,
            ..Self::new(Arc::clone(&self.backend))
        };
        true
    }

    pub(super) fn wants_folder(&mut self) -> bool {
        self.open && self.folder_offer.wanted(&self.folder)
    }

    pub(super) fn take_folder_choice(&mut self) -> bool {
        self.folder_offer.take_choice()
    }

    pub(super) fn offer_folder(&mut self, folder: String) {
        self.folder_offer.give(&mut self.folder, folder);
    }

    pub(super) fn active_generation(&self) -> Option<u64> {
        self.pending.as_ref().map(|pending| pending.generation)
    }

    pub(super) fn waits_for_an_answer(&self) -> bool {
        self.pending.is_some() || self.models.is_some() || self.making.is_some()
    }

    /// Reads the models at the first use of the chat in this workspace.
    pub(super) fn read_models_once(&mut self) {
        if !self.asked_for_models {
            self.read_models();
        }
    }

    fn read_models(&mut self) {
        if !self.open || self.models.is_some() {
            return;
        }
        self.asked_for_models = true;
        self.choosing = true;
        self.note = None;
        self.wanted.begin_again();
        let cell: ModelsCell = Arc::new(Mutex::new(None));
        self.models = Some(Arc::clone(&cell));
        self.backend.fetch_models(cell);
    }

    pub(super) fn can_send(&self) -> bool {
        self.open
            && self.pending.is_none()
            && self.choice.is_some()
            && self.inventory.own_session_id.is_some()
            && !self.folder.trim().is_empty()
    }

    /// Starts the launch for one message. The person's own chat session of the workspace owns it.
    pub(super) fn send(&mut self, message: &str, generation: u64) -> bool {
        if !self.can_send() {
            return false;
        }
        let (Some((selection, _)), Some(session)) = (&self.choice, &self.inventory.own_session_id)
        else {
            return false;
        };
        let cell: LaunchCell = Arc::new(Mutex::new(None));
        let live = LiveAnswer::new();
        self.backend.launch(
            live.launch_id,
            selection.clone(),
            session,
            self.folder.trim(),
            message,
            self.previous_run_id.as_deref(),
            Arc::clone(&cell),
        );
        self.note = None;
        self.pending = Some(Pending {
            generation,
            message: message.to_owned(),
            step: Step::Launch(cell),
            live,
        });
        true
    }

    /// Forgets the running message here, because the pane or its sign-in goes away. The model goes on.
    pub(super) fn forget(&mut self) -> Option<u64> {
        self.pending.take().map(|pending| pending.generation)
    }

    /// Whether a model is working whose answer can still be stopped.
    pub(super) fn can_stop(&self) -> bool {
        matches!(&self.pending, Some(Pending { step: Step::Launch(_), live, .. }) if !live.is_stopping())
    }

    /// What the model has written so far of the answer that is not complete yet.
    pub(super) fn written(&self) -> Option<&str> {
        self.pending.as_ref().map(|pending| pending.live.text()).filter(|text| !text.is_empty())
    }

    /// Asks the backend to end the running answer. The message ends when the launch has.
    pub(super) fn stop(&mut self) {
        if let Some(Pending { step: Step::Launch(_), live, .. }) = &mut self.pending {
            live.stop(self.backend.as_ref());
        }
    }

    /// Takes the answers that have come; the end of a message is returned once.
    pub(super) fn drain(&mut self) -> Option<Finished> {
        let made = self
            .making
            .as_ref()
            .and_then(|(_, cell)| cell.lock().ok()?.take());
        if let Some(made) = made {
            let profile = self.making.take().map(|(profile, _)| profile);
            if made.is_ok() {
                // A read that is under way may not know the profile yet.
                self.models = None;
                self.read_models();
                self.choose = profile;
            } else {
                self.note = Some(PROFILE_NOT_MADE.to_owned());
            }
        }
        let models = self
            .models
            .as_ref()
            .and_then(|cell| cell.lock().ok()?.take());
        if let Some(result) = models {
            self.models = None;
            match result {
                Ok(inventory) => {
                    self.inventory = inventory;
                    let usable = usable_models(&self.inventory);
                    if let Some((_, label)) = self.choice.as_ref().filter(|(chosen, _)| {
                        !usable.iter().any(|model| &model.selection == chosen)
                    }) {
                        self.note = Some(model_gone(label));
                        self.choice = None;
                    }
                    let wanted = self.choose.take();
                    if let Some(model) = usable.into_iter().find(|model| {
                        wanted.is_some() && model.selection.engine_profile == wanted
                    }) {
                        self.choice = Some((model.selection, model.label));
                        self.choosing = false;
                    }
                }
                Err(_) => {
                    self.note = Some(MODELS_NOT_READ.to_owned())
                }
            }
        }
        let pending = self.pending.as_mut()?;
        let result = match &mut pending.step {
            Step::Launch(cell) => {
                pending.live.follow(self.backend.as_ref());
                let answer = cell.lock().ok()?.take()?;
                match answer {
                    Ok(launched) if !launched.run_id.trim().is_empty() => {
                        self.note = launched
                            .left_out_older_turns()
                            .then(|| OLDER_LEFT_OUT.to_owned());
                        self.previous_run_id = Some(launched.run_id.clone());
                        pending.step = Step::Read {
                            run_id: launched.run_id,
                            left: READS,
                            at: Instant::now(),
                            cell: None,
                        };
                        self.ask_for_text();
                        return None;
                    }
                    Ok(_) => Err(format!(
                        "The backend did not say which run this was. {SEE_EARLIER}"
                    )),
                    Err(error) if error.contains(CHAT_STOPPED) => {
                        self.note = Some(match stopped_run(&error) {
                            Some(run_id) => {
                                self.previous_run_id = Some(run_id.to_owned());
                                STOPPED_ANSWER.to_owned()
                            }
                            None => STOPPED_UNSTORED.to_owned(),
                        });
                        Ok(End::Stopped(pending.live.text().to_owned()))
                    }
                    Err(error) => {
                        if error.contains(PREVIOUS_CHAT_UNAVAILABLE) {
                            self.previous_run_id = None;
                        }
                        Err(launch_refusal_reason(&error)
                            .unwrap_or("The message was not accepted, and no model has answered.")
                            .to_owned())
                    }
                }
            }
            Step::Read {
                left,
                at,
                cell: waiting,
                ..
            } => {
                let Some(cell) = waiting else {
                    self.ask_for_text();
                    return None;
                };
                let answer = cell.lock().ok()?.take()?;
                *waiting = None;
                let failed = answer.is_err();
                let text = answer
                    .unwrap_or_default()
                    .into_iter()
                    .filter(|row| row.role == "text" && !row.text.trim().is_empty())
                    .map(|row| row.text)
                    .collect::<Vec<_>>()
                    .join("\n");
                if !text.is_empty() {
                    Ok(End::Answer(text))
                } else if *left > 0 {
                    *at = Instant::now() + READ_AGAIN_AFTER;
                    return None;
                } else if failed {
                    Err(format!(
                        "The model has ended, but its answer could not be read. {SEE_EARLIER}"
                    ))
                } else {
                    Err("The model ended without an answer.".to_owned())
                }
            }
        };
        let pending = self.pending.take()?;
        Some(Finished {
            generation: pending.generation,
            message: pending.message,
            end: result.unwrap_or_else(|note| {
                self.note = Some(note);
                End::NoAnswer
            }),
        })
    }

    /// Takes over what was chosen the last time. A model that is no longer there is not chosen, and the chat
    /// says so. It is still chosen when it comes later.
    fn take_over_kept(&mut self, ctx: &egui::Context) {
        // A capture pass has a memory of its own, without what the person chose.
        if crate::accessibility::is_capture_context(ctx) {
            return;
        }
        let stored = crate::person_view::chat(ctx, KEPT_CHAT);
        if stored != self.kept {
            if !stored.folder.is_empty() {
                self.folder = stored.folder.clone();
            }
            self.wanted = WantedModel::new(crate::person_view::chat_model(&stored));
            self.saved = self.wanted.selection().cloned();
            self.kept = stored;
        }
        if self.choice.is_some() {
            self.wanted = WantedModel::default();
        }
        if self.wanted.selection().is_none() || !self.open {
            return;
        }
        self.read_models_once();
        if self.models.is_some() {
            return;
        }
        if let Some(inventory) = self.wanted.read_again(ctx, |cell| self.backend.fetch_models(cell)) {
            self.inventory = inventory;
            if self.note.as_deref() == Some(MODELS_NOT_READ) {
                self.note = None;
            }
        }
        if let Some(choice) = self.wanted.find(ctx, &self.inventory, false, &mut self.note) {
            self.choice = Some(choice);
            self.choosing = false;
        }
    }

    /// Writes the chosen model down for the next time.
    fn keep_model(&mut self, ctx: &egui::Context) {
        if let Some((selection, label)) = &self.choice {
            if self.saved.as_ref() != Some(selection) && !crate::accessibility::is_capture_context(ctx) {
                self.kept = crate::person_view::keep_chat_model(ctx, KEPT_CHAT, selection, label);
                self.saved = Some(selection.clone());
            }
        }
    }

    fn ask_for_text(&mut self) {
        let Some(Pending {
            step:
                Step::Read {
                    run_id,
                    left,
                    at,
                    cell,
                },
            ..
        }) = &mut self.pending
        else {
            return;
        };
        if cell.is_some() || Instant::now() < *at {
            return;
        }
        *left = left.saturating_sub(1);
        let asked: TranscriptCell = Arc::new(Mutex::new(None));
        *cell = Some(Arc::clone(&asked));
        self.backend.fetch_transcript(run_id, asked);
    }

    pub(super) fn status_text(&self) -> &'static str {
        if !self.open {
            "Open a workspace to chat here."
        } else if matches!(&self.pending, Some(Pending { step: Step::Launch(_), live, .. }) if live.is_stopping()) {
            "Stopping the answer..."
        } else if self.pending.is_some() {
            "The model is working. Its answer appears while it writes."
        } else if self.making.is_some() {
            "Making the engine profile..."
        } else if self.models.is_some() {
            "Reading the models..."
        } else if self.choice.is_some() && self.inventory.own_session_id.is_none() {
            "This backend offers no chat session here."
        } else if self.choice.is_none() {
            "Choose a model, then write a message."
        } else if self.folder.trim().is_empty() {
            "Name the folder in which the model works."
        } else if self.previous_run_id.is_some() {
            CONTINUES_CHAT
        } else {
            BEGINS_NEW_CHAT
        }
    }

    pub(super) fn show_choices(&mut self, ui: &mut egui::Ui, palette: &HsPalette) {
        self.take_over_kept(ui.ctx());
        let free = self.open && self.pending.is_none();
        let mut read = false;
        ui.add_enabled_ui(free, |ui| {
            ui.horizontal_wrapped(|ui| {
                if let Some((_, label)) = &self.choice {
                    ui.label(egui::RichText::new(label).color(palette.text));
                }
                let name = if self.choice.is_some() {
                    "Another model"
                } else {
                    "Choose a model"
                };
                let choose = ui.add_enabled(
                    self.models.is_none() && self.making.is_none(),
                    egui::Button::new(name),
                );
                crate::accessibility::emit_interactive_node(
                    ui.ctx(),
                    choose.id,
                    CHOOSE_MODEL_AUTHOR_ID,
                );
                read = choose.clicked();
                if self.previous_run_id.is_some() {
                    let new_chat = ui.button("New chat");
                    crate::accessibility::emit_interactive_node(ui.ctx(), new_chat.id, NEW_CHAT_AUTHOR_ID);
                    if new_chat.clicked() {
                        crate::mcp::argus::acknowledge_action_effect_allow_target_transition(
                            ui.ctx(),
                            NEW_CHAT_AUTHOR_ID,
                        );
                        self.previous_run_id = None;
                        self.note = None;
                    }
                }
            });
            if self.choosing
                && self.models.is_none()
                && self.making.is_none()
                && !self.inventory.inventory_source.is_empty()
            {
                let usable = usable_models(&self.inventory);
                let offers = profile_offers(&self.inventory);
                if usable.is_empty() && offers.is_empty() {
                    ui.add(
                        egui::Label::new(egui::RichText::new(NO_MODEL_HINT).color(palette.text))
                            .wrap(),
                    );
                }
                for model in usable {
                    let row = ui.button(&model.label);
                    let author_id = format!("runtime-chat.{}", model.author_id);
                    crate::accessibility::emit_interactive_node(ui.ctx(), row.id, &author_id);
                    if row.clicked() {
                        crate::mcp::argus::acknowledge_action_effect_allow_target_transition(
                            ui.ctx(),
                            &author_id,
                        );
                        self.choice = Some((model.selection, model.label));
                        self.choosing = false;
                        self.note = None;
                    }
                }
                for offer in offers {
                    let button = ui.button(&offer.label);
                    let author_id = format!("runtime-chat.{}", offer.author_id);
                    crate::accessibility::emit_interactive_node(ui.ctx(), button.id, &author_id);
                    if let (true, None, Some(workspace)) =
                        (button.clicked(), &self.making, &self.workspace_id)
                    {
                        crate::mcp::argus::acknowledge_action_effect_allow_target_transition(
                            ui.ctx(),
                            &author_id,
                        );
                        let cell = MadeProfileCell::default();
                        self.backend.make_engine_profile(
                            workspace,
                            offer.profile.clone(),
                            Arc::clone(&cell),
                        );
                        self.making = Some((offer.profile, cell));
                        self.note = None;
                    }
                }
                for reason in models_that_cannot_have_a_profile(&self.inventory) {
                    ui.add(
                        egui::Label::new(egui::RichText::new(reason).color(palette.text)).wrap(),
                    );
                }
            }
            let empty = self.folder.is_empty();
            ui.horizontal_wrapped(|ui| {
                ui.label(egui::RichText::new("Folder").color(palette.text));
                // The field leaves room for the button beside it.
                let width = if empty { (ui.available_width() - CHOOSE_FOLDER_WIDTH).max(80.0) } else { f32::INFINITY };
                let mut folder = ui.add(
                    egui::TextEdit::singleline(&mut self.folder)
                        .id_salt(FOLDER_AUTHOR_ID)
                        .desired_width(width),
                );
                crate::mcp::accesskit_text_field(ui, &mut folder, &mut self.folder);
                if folder.changed() {
                    self.kept = crate::person_view::keep_chat_folder(ui.ctx(), KEPT_CHAT, &self.folder);
                }
                ui.ctx().accesskit_node_builder(folder.id, |node| {
                    node.set_author_id(FOLDER_AUTHOR_ID.to_owned());
                    node.set_label("Folder in which the model works".to_owned());
                });
                if empty {
                    let choose = ui.button("Choose folder");
                    crate::accessibility::emit_interactive_node(ui.ctx(), choose.id, CHOOSE_FOLDER_AUTHOR_ID);
                    if choose.clicked() {
                        crate::mcp::argus::acknowledge_action_effect_allow_target_transition(
                            ui.ctx(),
                            CHOOSE_FOLDER_AUTHOR_ID,
                        );
                        self.folder_offer.choose();
                        ui.ctx().request_repaint();
                    }
                }
            });
            if empty {
                ui.label(egui::RichText::new(FOLDER_PURPOSE).color(palette.text));
            }
        });
        self.keep_model(ui.ctx());
        if read {
            crate::mcp::argus::acknowledge_action_effect_allow_target_transition(
                ui.ctx(),
                CHOOSE_MODEL_AUTHOR_ID,
            );
            self.read_models();
        }
        if self.folder_check.is_missing(&self.folder) {
            ui.label(
                egui::RichText::new("This folder does not exist on this computer.")
                    .color(palette.error_text),
            );
        }
        if let Some(note) = &self.note {
            let line = ui
                .add(egui::Label::new(egui::RichText::new(note).color(palette.error_text)).wrap());
            ui.ctx().accesskit_node_builder(line.id, |node| {
                node.set_author_id(NOTE_AUTHOR_ID.to_owned());
                node.set_label(note.clone());
            });
        }
    }
}

#[cfg(test)]
impl ChatRoute {
    /// A route with a chosen model and folder.
    pub(super) fn ready_for_test(backend: Arc<dyn OperatorChatBackend>) -> Self {
        Self {
            open: true,
            asked_for_models: true,
            choice: Some((OperatorChatLaunchSelection::cli("a model", "codex"), "a model".to_owned())),
            inventory: OperatorChatModelInventory {
                own_session_id: Some("own".to_owned()),
                ..OperatorChatModelInventory::default()
            },
            folder: ".".to_owned(),
            ..Self::new(backend)
        }
    }
}
