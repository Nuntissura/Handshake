//! WP-1 MT-012 — native Operator Chat / Launch pane.
//!
//! An interactive operator work-surface: pick a model lane (LOCAL / CLOUD / CLI /
//! SUBAGENT), pick a folder/worktree working directory, type a prompt, and
//! launch a session through the backend `POST /operator-chat/launch` route.
//! Process-backed lanes resolve through `SwarmCoordinator::spawn_session`; the
//! subagent lane records a no-OS Dexterity ModelLane. The captured conversation /
//! thought / tool-calls land as ModelLaneMessage rows; this pane renders the
//! transcript.
//!
//! HBR-QUIET: every interactive control takes only in-app egui/AccessKit focus
//! (via `accesskit_node_builder`); no OS-window foreground call is ever made.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use egui::accesskit;
use serde::{Deserialize, Serialize};
use handshake_layout_snapshot::ChatChoice;

use crate::backend_client::{OperatorChatClient, OperatorChatRoutingFailure, EngineProfileSnapshotV1, EngineProfileIdentityV1};
use crate::pane_registry::{PaneFactory, PaneRenderContext, PaneType};
use crate::runtime_chat::live::{LiveAnswer, WrittenCell};

pub const SURFACE_CONTRACT_ID: &str = "native_operator_chat_launch";
pub const SURFACE_AUTHOR_ID: &str = "operator-chat.surface";
pub const MODEL_PICKER_AUTHOR_ID: &str = "operator-chat.picker.model";
/// Focus-safe production worktree selection. Argus can set this text field over
/// the authenticated socket; no native folder picker or foreground activation
/// is required.
pub const WORKTREE_SELECTION_AUTHOR_ID: &str = "operator-chat.picker.folder";
/// Under this name the model and the folder of this chat are kept.
const KEPT_CHAT: &str = "operator-chat";
/// Compatibility alias for existing in-process proofs and external clients.
pub const FOLDER_PICKER_AUTHOR_ID: &str = WORKTREE_SELECTION_AUTHOR_ID;
const CHOOSE_FOLDER_AUTHOR_ID: &str = "operator-chat.picker.choose-folder";
/// What an empty folder field of a chat is for.
pub(crate) const FOLDER_PURPOSE: &str = "The folder a model may work in.";
pub(crate) const CHOOSE_FOLDER_WIDTH: f32 = 120.0;
pub const PROMPT_INPUT_AUTHOR_ID: &str = "operator-chat.input.prompt";
pub const LAUNCH_AUTHOR_ID: &str = "operator-chat.action.launch";
pub const REFRESH_MODELS_AUTHOR_ID: &str = "operator-chat.action.refresh-models";
pub const REFRESH_TRANSCRIPT_AUTHOR_ID: &str = "operator-chat.action.refresh-transcript";
pub const LAUNCH_STATUS_AUTHOR_ID: &str = "operator-chat.launch.status";
pub const TRANSCRIPT_AUTHOR_ID: &str = "operator-chat.transcript";
pub const ERROR_AUTHOR_ID: &str = "operator-chat.error";
pub const ROUTING_REQUEST_AUTHOR_ID: &str = "operator-chat.routing.request";
pub const ROUTING_LIFECYCLE_AUTHOR_ID: &str = "operator-chat.routing.lifecycle";
pub const ROUTING_RECOVER_AUTHOR_ID: &str = "operator-chat.routing.recover";
pub const ROUTING_CANCEL_AUTHOR_ID: &str = "operator-chat.routing.cancel";
pub const ROUTING_AUTHORITY_AUTHOR_ID: &str = "operator-chat.routing.authority";
pub const ROUTING_STATUS_AUTHOR_ID: &str = "operator-chat.routing.status";
/// The fold over the routing request (JSON), its four actions and their status.
pub const DETAILS_AUTHOR_ID: &str = "operator-chat.details";
pub const LAUNCH_MISSING_AUTHOR_ID: &str = "operator-chat.action.launch-missing";
/// The line that says that the typed folder does not exist.
pub const FOLDER_MISSING_AUTHOR_ID: &str = "operator-chat.picker.folder-missing";
/// The line that says how to get a model, when none can answer.
pub const NO_MODEL_AUTHOR_ID: &str = "operator-chat.no-model";
/// The card of the work that waits for an approval or for the validator.
pub const WAITING_AUTHOR_ID: &str = "operator-chat.waiting";
pub const WAITING_TEXT_AUTHOR_ID: &str = "operator-chat.waiting.text";
pub const WAITING_WHOLE_AUTHOR_ID: &str = "operator-chat.waiting.whole";
/// The card of work that nobody can answer any more.
pub const WAITING_STOPPED_AUTHOR_ID: &str = "operator-chat.waiting.stopped";
/// What is true after the last answer.
pub const WAITING_TOLD_AUTHOR_ID: &str = "operator-chat.waiting.told";
/// What happened to the work that was on the card.
pub const WAITING_NOTE_AUTHOR_ID: &str = "operator-chat.waiting.note";
pub const WAITING_SHOW_NEXT_AUTHOR_ID: &str = "operator-chat.waiting.show-next";
pub const WAITING_COPY_AUTHOR_ID: &str = "operator-chat.waiting.copy";
pub const WAITING_NEXT_AUTHOR_ID: &str = "operator-chat.waiting.next";
pub const WAITING_APPROVE_AUTHOR_ID: &str = "operator-chat.waiting.approve";
pub const WAITING_REFUSE_AUTHOR_ID: &str = "operator-chat.waiting.refuse";
pub const WAITING_REFUSE_CONFIRM_AUTHOR_ID: &str = "operator-chat.waiting.refuse-confirm";
pub const WAITING_REFUSE_BACK_AUTHOR_ID: &str = "operator-chat.waiting.refuse-back";
pub const WAITING_CRITERIA_AUTHOR_ID: &str = "operator-chat.waiting.criteria";
pub const WAITING_REVIEW_AUTHOR_ID: &str = "operator-chat.waiting.review";
pub const WAITING_SEND_AGAIN_AUTHOR_ID: &str = "operator-chat.waiting.send-again";
/// The fold over the chats and runs of earlier logins.
pub const EARLIER_AUTHOR_ID: &str = "operator-chat.earlier";
/// Says whether the next message continues the chat.
pub const CONTINUES_AUTHOR_ID: &str = "operator-chat.continues";
pub const NEW_CHAT_AUTHOR_ID: &str = "operator-chat.action.new-chat";
/// What the model has written so far.
pub const WRITTEN_AUTHOR_ID: &str = "operator-chat.written";
/// Ends the answer that a model is writing.
pub const STOP_AUTHOR_ID: &str = "operator-chat.action.stop";
pub const EARLIER_REFRESH_AUTHOR_ID: &str = "operator-chat.earlier.refresh";
pub const EARLIER_MORE_AUTHOR_ID: &str = "operator-chat.earlier.more";

/// Stable author_id for one enumerated model row.
pub fn model_row_author_id(model_id: &str) -> String {
    format!("operator-chat.model.{}", token(model_id))
}

/// Stable author_id for one enumerated model row with lane/provider identity.
pub fn model_selection_author_id(
    lane_kind: &str,
    provider: Option<&str>,
    model_id: &str,
) -> String {
    format!(
        "operator-chat.model.{}.{}.{}",
        token(lane_kind),
        token(provider.unwrap_or("none")),
        token(model_id)
    )
}

pub fn profile_selection_author_id(profile: &EngineProfileSnapshotV1) -> String {
    format!("operator-chat.profile.{}", profile.fingerprint)
}

pub fn session_selection_author_id(session_id: &str) -> String {
    format!("operator-chat.session.{}", token(session_id))
}

/// Stable author_id of "Read" at one earlier chat.
pub fn earlier_read_author_id(run_id: &str) -> String {
    format!("operator-chat.earlier.read.{}", token(run_id))
}

/// Stable author_id for one transcript row.
pub fn transcript_row_author_id(index: usize) -> String {
    format!("operator-chat.transcript.row.{index}")
}

/// Stable author_id for one transcript row. Backend message ids win over render
/// position so a refresh/reflow does not change the addressable row target.
pub fn transcript_row_author_id_for(index: usize, message_id: Option<&str>) -> String {
    match message_id.filter(|id| !id.trim().is_empty()) {
        Some(message_id) => format!("operator-chat.transcript.message.{}", token(message_id)),
        None => transcript_row_author_id(index),
    }
}

/// Fold any character outside `[A-Za-z0-9_-]` to `-` so an author_id is a stable,
/// addressable token (mirrors the swarm-lane-diagnostics `token` helper).
fn token(raw: &str) -> String {
    raw.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                c
            } else {
                '-'
            }
        })
        .collect()
}

// ---------------------------------------------------------------------------
// Frontend-local mirrors of the backend enumeration/launch JSON (the native
// crate does not depend on handshake_core).
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Deserialize, Default)]
pub struct OperatorChatModelRow {
    #[serde(default)]
    pub model_id: String,
    #[serde(default)]
    pub display_name: String,
    #[serde(default)]
    pub runtime_binding: String,
    #[serde(default)]
    pub ready: bool,
    #[serde(default)]
    pub engine_profile: Option<EngineProfileSnapshotV1>,
    /// For a loaded model without a profile: the profile with ordinary settings that one click makes.
    #[serde(default)]
    pub standard_engine_profile: Option<EngineProfileSnapshotV1>,
    #[serde(default)]
    pub no_engine_profile_reason: Option<String>,
}

#[derive(Debug, Clone, Deserialize, Default)]
pub struct OperatorChatSessionRow {
    #[serde(default)]
    pub session_id: String,
    #[serde(default)]
    pub parent_session_id: Option<String>,
    #[serde(default)]
    pub label: String,
    #[serde(default)]
    pub status: String,
}

#[derive(Debug, Clone, Deserialize, Default)]
pub struct OperatorChatCloudRow {
    #[serde(default)]
    pub provider: String,
    #[serde(default)]
    pub model_id: String,
    #[serde(default)]
    pub label: String,
    #[serde(default)]
    pub status: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct OperatorChatLaunchSelection {
    pub lane_kind: String,
    pub model_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cloud_provider: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cli_provider: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub engine_profile: Option<EngineProfileSnapshotV1>,
}

impl OperatorChatLaunchSelection {
    pub fn local(profile: EngineProfileSnapshotV1) -> Self {
        Self {
            lane_kind: "local".to_string(),
            model_id: profile.profile.model.id.clone(),
            cloud_provider: None,
            cli_provider: None,
            engine_profile: Some(profile),
        }
    }

    pub fn cloud(model_id: impl Into<String>, provider: impl Into<String>) -> Self {
        Self {
            lane_kind: "cloud".to_string(),
            model_id: model_id.into(),
            cloud_provider: Some(provider.into()),
            cli_provider: None,
            engine_profile: None,
        }
    }

    pub fn cli(model_id: impl Into<String>, provider: impl Into<String>) -> Self {
        Self {
            lane_kind: "cli".to_string(),
            model_id: model_id.into(),
            cloud_provider: None,
            cli_provider: Some(provider.into()),
            engine_profile: None,
        }
    }

    pub fn subagent(model_id: impl Into<String>) -> Self {
        Self {
            lane_kind: "subagent".to_string(),
            model_id: model_id.into(),
            cloud_provider: None,
            cli_provider: None,
            engine_profile: None,
        }
    }
}

#[derive(Debug, Clone, Deserialize, Default)]
pub struct OperatorChatModelInventory {
    #[serde(default)]
    pub active_engine_profile: Option<EngineProfileIdentityV1>,
    #[serde(default)]
    pub inventory_source: String,
    /// The chat session of this person in this workspace. The backend opens it at the first launch.
    #[serde(default)]
    pub own_session_id: Option<String>,
    #[serde(default)]
    pub sessions: Vec<OperatorChatSessionRow>,
    #[serde(default)]
    pub local: Vec<OperatorChatModelRow>,
    #[serde(default)]
    pub cloud_byok: Vec<OperatorChatCloudRow>,
    #[serde(default)]
    pub cloud_cli_bridge: Vec<OperatorChatCloudRow>,
    #[serde(default)]
    pub subagents: Vec<OperatorChatSubagentRow>,
    #[serde(default)]
    pub excluded: Vec<String>,
}

#[derive(Debug, Clone, Deserialize, Default)]
pub struct OperatorChatSubagentRow {
    #[serde(default)]
    pub role: String,
    #[serde(default)]
    pub model_id: String,
    #[serde(default)]
    pub label: String,
    #[serde(default)]
    pub status: String,
}

#[derive(Debug, Clone, Deserialize, Default)]
pub struct OperatorChatLaunched {
    #[serde(default)]
    pub engine_profile: Option<EngineProfileSnapshotV1>,
    #[serde(default)]
    pub instance_id: String,
    #[serde(default)]
    pub run_id: String,
    #[serde(default)]
    pub lane_id: String,
    /// Set when the message continued an earlier one.
    #[serde(default)]
    pub history: Option<ChatHistoryUse>,
}

/// What of the earlier turns of its chat went to the model.
#[derive(Debug, Clone, Deserialize)]
pub struct ChatHistoryUse {
    pub older_left_out: bool,
}

impl OperatorChatLaunched {
    pub(crate) fn left_out_older_turns(&self) -> bool {
        self.history.as_ref().is_some_and(|history| history.older_left_out)
    }
}

pub(crate) const OLDER_LEFT_OUT: &str = "The oldest messages of this chat no longer went along to the model.";
pub(crate) const PREVIOUS_CHAT_UNAVAILABLE: &str = "previous_chat_unavailable";
/// How the backend says that the person stopped the answer.
pub(crate) const CHAT_STOPPED: &str = "chat_stopped";
pub(crate) const STOPPED_ANSWER: &str =
    "You stopped the answer. The chat goes on: the model gets your message and what it had written of the answer.";
pub(crate) const STOPPED_UNSTORED: &str =
    "You stopped the answer before your message was stored. Send it again if you still want it.";

/// The run that holds a stopped message, from the words of the refusal.
pub(crate) fn stopped_run(error: &str) -> Option<&str> {
    error.split_once(" for run ")?.1.split_whitespace().next()
}
pub(crate) const BEGINS_NEW_CHAT: &str =
    "The next message begins a new chat. Chats of an earlier sign-in can be read, but not continued.";
pub(crate) const CONTINUES_CHAT: &str = "The model also gets the earlier messages of this chat.";

/// A model that can answer a chat now.
pub(crate) struct UsableModel {
    pub selection: OperatorChatLaunchSelection,
    pub label: String,
    pub author_id: String,
}

/// How a local model is named in Runtime Chat and in the list of Operator Chat.
fn local_model_label(display_name: &str, profile_id: Option<&str>) -> String {
    match profile_id {
        Some(profile_id) => format!("Local: {display_name} (profile {profile_id})"),
        None => format!("Local: {display_name}"),
    }
}

/// The models of the inventory that can answer now. A subagent is not among them, because it only stores the prompt.
pub(crate) fn usable_models(inventory: &OperatorChatModelInventory) -> Vec<UsableModel> {
    let local = inventory.local.iter().filter(|row| row.ready).filter_map(|row| {
        let profile = row.engine_profile.clone()?;
        Some(UsableModel {
            label: local_model_label(&row.display_name, Some(&profile.profile.id)),
            author_id: profile_selection_author_id(&profile),
            selection: OperatorChatLaunchSelection::local(profile),
        })
    });
    let cloud = inventory.cloud_byok.iter().filter(|row| byok_row_state(row).0).map(|row| UsableModel {
        label: format!("Cloud: {} ({})", row.label, row.model_id),
        author_id: model_selection_author_id("cloud", Some(&row.provider), &row.model_id),
        selection: OperatorChatLaunchSelection::cloud(row.model_id.clone(), row.provider.clone()),
    });
    let cli = inventory.cloud_cli_bridge.iter().filter(|row| cli_row_state(row).0).map(|row| UsableModel {
        label: format!("Command line: {} ({})", row.label, row.model_id),
        author_id: model_selection_author_id("cli", Some(&row.provider), &row.model_id),
        selection: OperatorChatLaunchSelection::cli(row.model_id.clone(), row.provider.clone()),
    });
    local.chain(cloud).chain(cli).collect()
}

/// The model that was chosen before: the very same one, or else the same model under a newer profile.
pub(crate) fn same_model(
    inventory: &OperatorChatModelInventory,
    chosen: &OperatorChatLaunchSelection,
) -> Option<UsableModel> {
    let mut models = usable_models(inventory);
    let same_name = |model: &OperatorChatLaunchSelection| {
        model.lane_kind == chosen.lane_kind
            && model.model_id == chosen.model_id
            && model.cloud_provider == chosen.cloud_provider
            && model.cli_provider == chosen.cli_provider
    };
    let at = models.iter().position(|model| &model.selection == chosen)
        .or_else(|| models.iter().position(|model| same_name(&model.selection)))?;
    Some(models.swap_remove(at))
}

/// What is said when the model chosen before cannot be chosen again.
pub(crate) fn model_gone(label: &str) -> String {
    format!("The model chosen last time, {label}, is not available any more. Choose a model.")
}

/// While the model of the last time is not there, a chat reads the list again by itself after each of these seconds.
/// The gaps grow, because every read also asks the command line tools whether they are signed in.
const WANTED_READS_AFTER: [u64; 6] = [3, 3, 6, 10, 16, 24];

/// The model of the last time, until it is chosen again or the person chooses another one. It can be loaded, or its
/// provider signed in, after the list was read, so the list is then read again without a word on the screen.
#[derive(Default)]
pub(crate) struct WantedModel {
    model: Option<(OperatorChatLaunchSelection, String)>,
    /// The chat has said that it is not there.
    told: bool,
    reads: usize,
    read_at: Option<Instant>,
    reading: Option<ModelsCell>,
}

impl WantedModel {
    pub(crate) fn new(model: Option<(OperatorChatLaunchSelection, String)>) -> Self {
        Self { model, ..Self::default() }
    }

    pub(crate) fn selection(&self) -> Option<&OperatorChatLaunchSelection> {
        self.model.as_ref().map(|(selection, _)| selection)
    }

    /// The person reads the list; all tries are there again.
    pub(crate) fn begin_again(&mut self) {
        *self = Self::new(self.model.take());
    }

    /// A list that the chat itself is reading comes later than this one.
    fn drop_read(&mut self) {
        self.reading = None;
    }

    /// The list that was read again, once. `read` starts a read that is due.
    pub(crate) fn read_again(
        &mut self,
        ctx: &egui::Context,
        read: impl FnOnce(ModelsCell),
    ) -> Option<OperatorChatModelInventory> {
        if let Some(cell) = &self.reading {
            let answer = cell.lock().ok()?.take();
            if answer.is_some() {
                self.reading = None;
            } else {
                ctx.request_repaint_after(Duration::from_millis(250));
            }
            return answer?.ok();
        }
        if self.read_at.is_some_and(|at| Instant::now() >= at) {
            self.read_at = None;
            let cell = ModelsCell::default();
            self.reading = Some(cell.clone());
            read(cell);
            ctx.request_repaint_after(Duration::from_millis(250));
        }
        None
    }

    /// The model to choose now, when the list has it (`listed`: the caller found the very same one). When not, `said`
    /// tells so once, and the next read is planned while tries are left.
    pub(crate) fn find(
        &mut self,
        ctx: &egui::Context,
        inventory: &OperatorChatModelInventory,
        listed: bool,
        said: &mut Option<String>,
    ) -> Option<(OperatorChatLaunchSelection, String)> {
        let (chosen, label) = self.model.as_ref()?;
        let gone = model_gone(label);
        let found = if listed {
            Some((chosen.clone(), label.clone()))
        } else {
            same_model(inventory, chosen).map(|model| (model.selection, model.label))
        };
        if found.is_some() {
            if said.as_ref() == Some(&gone) {
                *said = None;
            }
            *self = Self::default();
            return found;
        }
        if !inventory.inventory_source.is_empty() && !std::mem::replace(&mut self.told, true) {
            *said = Some(gone);
        }
        if self.read_at.is_none() && self.reading.is_none() {
            self.read_at = WANTED_READS_AFTER.get(self.reads).map(|after| Instant::now() + Duration::from_secs(*after));
            self.reads += 1;
        }
        if let Some(at) = self.read_at {
            ctx.request_repaint_after(at.saturating_duration_since(Instant::now()));
        }
        None
    }
}

/// The button at a loaded model that has no engine profile yet.
pub(crate) struct ProfileOffer {
    pub profile: EngineProfileSnapshotV1,
    pub label: String,
    pub author_id: String,
}

pub(crate) fn profile_offers(inventory: &OperatorChatModelInventory) -> Vec<ProfileOffer> {
    inventory.local.iter().filter(|row| row.engine_profile.is_none()).filter_map(|row| {
        let profile = row.standard_engine_profile.clone()?;
        Some(ProfileOffer {
            label: format!("Local: {} needs a profile. Make one with the standard settings", row.display_name),
            author_id: format!("operator-chat.needs-profile.{}",
                profile.profile.model.content_sha256.chars().take(12).collect::<String>()),
            profile,
        })
    }).collect()
}

/// Why a loaded model can have no engine profile, one sentence for each such model.
pub(crate) fn models_that_cannot_have_a_profile(inventory: &OperatorChatModelInventory) -> Vec<String> {
    inventory.local.iter().filter_map(|row| {
        let name = &row.display_name;
        Some(match row.no_engine_profile_reason.as_deref()? {
            "context_length_unknown" => format!("{name} cannot answer in a chat yet: it does not state how much text it can take, and an engine profile needs that number. This is so for Mamba2 and RWKV models."),
            "model_files_unreadable" => format!("{name} cannot answer in a chat now: its files could not be read, so no engine profile can be made."),
            _ => return None,
        })
    }).collect()
}

pub(crate) const NO_MODEL_HINT: &str = "No model can answer yet. A local model needs an engine profile (Settings > \
Engine Profiles) and must be loaded. A cloud model needs a key, and Claude Code or Codex needs a sign-in \
(Settings > Cloud Models). Then read the models again.";

/// Why the backend refused a launch, in plain words, for the code words that are known here.
pub(crate) fn launch_refusal_reason(error: &str) -> Option<&'static str> {
    if error.contains("request transport failed") {
        return Some("No answer came. The launch may still go on: look under \"Earlier chats and runs\" in Operator Chat before you ask again.");
    }
    let code = error.strip_suffix(')')?.rsplit_once('(')?.1;
    Some(match code {
        "HSK-403-PROTECTED-RESOURCE" => "This sign-in may not start it. A cloud model, a command-line tool and a model inside the backend start only for the Owner of the workspace, signed in as a person.",
        "workspace_activation_required" => "The workspace is not open yet. Wait a moment and try again.",
        "launch_failed_closed" => "The model could not be started, or it ended with an error.",
        "limit_of_sessions_at_once_reached" => "As many model sessions are running as Settings > Swarm allows at the same time. Wait until one ends, or raise the number there.",
        "limit_of_sessions_started_in_total_reached" => "The limit on model sessions started in total is reached (Settings > Swarm). Raise or clear it there, or restart the app.",
        "token_limit_reached" => "The token limit is used up (Settings > Swarm). Raise or clear it there, or restart the app.",
        "cost_limit_reached" => "The cost limit is used up (Settings > Swarm). Raise or clear it there.",
        "cost_limit_set_and_this_provider_reports_no_cost" => "A cost limit is set (Settings > Swarm), and this provider does not report what a call costs, so it cannot be started. Clear the cost limit to use it.",
        "memory_limit_reached" => "This model does not fit into the memory limit (Settings > Swarm). Stop another model, or raise the limit there.",
        "memory_limit_set_and_model_size_unknown" => "A memory limit is set (Settings > Swarm), and the size of this model cannot be told, so it is not started. Clear the memory limit to use it.",
        "limit_of_microtasks_at_once_reached" => "As many microtasks are being worked on as Settings > Swarm > Advanced allows. Wait until one ends, or raise the number there.",
        "limit_of_models_starting_at_once_reached" => "As many models are starting as Settings > Swarm > Advanced allows. Try again in a moment.",
        "resource_limit_reached" => "A resource limit is reached (Settings > Swarm).",
        "folder_in_use" => "Another chat is still answering in this folder or in the same Git repository, and one of the two may change files there. Nothing was sent. Wait until the other one has ended, or name another folder.",
        PREVIOUS_CHAT_UNAVAILABLE => "The earlier messages of this chat cannot go along any more, and nothing was sent. Send the message again to begin a new chat.",
        "invalid_owner_session" => "The chosen session has ended. Choose \"Your chat in this workspace\".",
        "chat_session_not_opened" => "Your chat session could not be opened. Try again.",
        "model_selection_unavailable" => "This model is not available any more. Read the models again and choose one.",
        "bad_request" => "The backend did not accept the folder, the model or the text.",
        "launch_not_wired" => "This backend cannot start chats.",
        "role_authority_authentication_unavailable" => "The backend could not check your sign-in. Try again.",
        "engine_profile_prompt_too_long" => "The text is too long for this engine profile, and nothing was sent to the model. Shorten the text, or choose a profile with a larger context limit.",
        code if code.starts_with("engine_profile_") => "The engine profile has changed or cannot be used. Read the models again and choose one.",
        _ => return None,
    })
}

/// Whether a typed folder is known to be missing. The disk is asked only when the text has changed, and never for
/// a network path, which could hold up the window.
#[derive(Default)]
pub(crate) struct FolderCheck(Option<(String, bool)>);

impl FolderCheck {
    pub(crate) fn is_missing(&mut self, folder: &str) -> bool {
        let folder = folder.trim();
        if folder.is_empty() || folder.starts_with("\\\\") || folder.starts_with("//") {
            return false;
        }
        if self.0.as_ref().is_none_or(|(checked, _)| checked != folder) {
            self.0 = Some((folder.to_owned(), !std::path::Path::new(folder).is_dir()));
        }
        self.0.as_ref().is_some_and(|(_, missing)| *missing)
    }
}

/// The folder of the workspace, offered once to a chat whose folder field is still empty.
#[derive(Default)]
pub(crate) struct FolderOffer {
    given: bool,
    asked: Option<Instant>,
    /// "Choose folder" was pressed and the shell has not opened the folder dialog yet.
    choosing: bool,
}

impl FolderOffer {
    /// Whether the shell should look for the folder now; at most once in two seconds.
    pub(crate) fn wanted(&mut self, folder: &str) -> bool {
        if self.given || !folder.is_empty()
            || self.asked.is_some_and(|asked| asked.elapsed() < Duration::from_secs(2))
        {
            return false;
        }
        self.asked = Some(Instant::now());
        true
    }

    pub(crate) fn give(&mut self, field: &mut String, folder: String) {
        if !self.given && field.is_empty() {
            *field = folder;
            self.given = true;
        }
    }

    /// The person wants to choose the folder of an empty field: the workspace gets it, and it is offered again.
    pub(crate) fn choose(&mut self) {
        *self = Self { choosing: true, ..Self::default() };
    }

    pub(crate) fn take_choice(&mut self) -> bool {
        std::mem::take(&mut self.choosing)
    }
}

/// One rendered transcript row.
#[derive(Debug, Clone)]
pub struct TranscriptRow {
    pub role: String,
    pub text: String,
    pub message_id: Option<String>,
    pub ordered_index: Option<u64>,
}

pub type ModelsCell = Arc<Mutex<Option<Result<OperatorChatModelInventory, String>>>>;
pub type LaunchCell = Arc<Mutex<Option<Result<OperatorChatLaunched, String>>>>;
pub type SelectionCell = Arc<Mutex<Option<Result<(), String>>>>;
/// One-slot cell the async transcript fetch delivers captured rows into (F8).
pub type TranscriptCell = Arc<Mutex<Option<Result<Vec<TranscriptRow>, String>>>>;

struct RunTranscript {
    run_id: String,
    rows: Vec<TranscriptRow>,
}

#[derive(Default)]
struct Transcripts {
    runs: Vec<RunTranscript>,
    current: Option<usize>,
    pending: Option<TranscriptCell>,
}

impl Transcripts {
    fn select(&mut self, run_id: String) {
        let index = self.runs.iter().position(|run| run.run_id == run_id).unwrap_or_else(|| {
            self.runs.push(RunTranscript { run_id, rows: Vec::new() });
            self.runs.len() - 1
        });
        self.current = Some(index);
        self.pending = None;
    }

    fn request(&mut self) -> Option<(String, TranscriptCell)> {
        if self.pending.is_some() {
            return None;
        }
        let run = &self.runs[self.current?];
        let cell = TranscriptCell::default();
        self.pending = Some(cell.clone());
        Some((run.run_id.clone(), cell))
    }

    fn drain(&mut self) -> Option<Result<(), String>> {
        let reply = self.pending.as_ref()?.lock().ok()?.take()?;
        self.pending = None;
        let run = &mut self.runs[self.current?];
        Some(reply.map(|rows| run.rows = rows))
    }

    fn rows(&self) -> impl Iterator<Item = &TranscriptRow> {
        self.runs.iter().flat_map(|run| &run.rows)
    }
}

const TRANSCRIPT_ERROR: &str = "Captured transcript could not be loaded from the backend.";

/// One page of `GET /operator-chat/routing/waiting`: the stages that wait for an answer, each with its work.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct WaitingPage {
    pub waiting: Vec<WaitingWork>,
    /// Requests whose state could not be read, so that nobody knows whether they still wait.
    pub unreadable: Vec<serde_json::Value>,
    pub next: Option<i64>,
}

impl WaitingPage {
    fn find(&self, execution_id: &str, stage_id: &str) -> Option<&WaitingWork> {
        self.waiting.iter().find(|work| work.is(execution_id, stage_id))
    }

    /// The work that can still be answered, and behind it the stopped work.
    fn in_order(&self) -> Vec<&WaitingWork> {
        let (stopped, waiting): (Vec<_>, Vec<_>) = self.waiting.iter().partition(|work| work.lease_has_ended);
        waiting.into_iter().chain(stopped).collect()
    }

    /// Whether work that is not in the list surely does not wait.
    fn is_complete(&self) -> bool {
        self.next.is_none() && self.unreadable.is_empty()
    }
}

/// The list of the waiting work, which the app reads once for all its places.
pub trait WaitingList: Send + Sync {
    /// The last list that was read, and whether the last reading failed. A new list is a new `Arc`. `None` until the
    /// open workspace was read, and after [`Self::read_waiting_work_again`] until that reading has ended.
    fn waiting_work(&self) -> (Option<Arc<WaitingPage>>, bool);
    /// Drops the list, also a reading on its way, and reads at once.
    fn read_waiting_work_again(&self);
}

#[derive(Debug, Clone, Deserialize)]
pub struct WaitingWork {
    pub execution_id: String,
    pub stage_id: String,
    /// `operator` or `validator`.
    pub waits_for: String,
    pub lease_has_ended: bool,
    pub request: WaitingText,
    pub work: WaitingText,
    pub model: Option<WaitingModel>,
    /// Read together with the text of the work; it goes back unchanged, as `routing_request` does.
    pub candidate: Option<serde_json::Value>,
    pub routing_request: Option<serde_json::Value>,
    pub validator: Option<WaitingValidator>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct WaitingText {
    /// `None` when it could not be read.
    pub text: Option<String>,
    pub shortened: bool,
    /// The length of the whole text, when it is known.
    pub characters: Option<u64>,
}

/// The longest text that the question for one item still gives whole.
const WHOLE_TEXT_LIMIT: u64 = 8_388_608;

impl WaitingText {
    fn can_be_shown_whole(&self) -> bool {
        self.shortened && self.characters.is_some_and(|characters| characters <= WHOLE_TEXT_LIMIT)
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct WaitingModel {
    pub name: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct WaitingValidator {
    pub designation_ref: String,
    /// `ready`, `busy` or `ended`.
    pub state: String,
    pub model: Option<WaitingModel>,
}

impl WaitingWork {
    fn is(&self, execution_id: &str, stage_id: &str) -> bool {
        self.execution_id == execution_id && self.stage_id == stage_id
    }

    fn is_for_validator(&self) -> bool {
        self.waits_for == "validator"
    }

    /// Whether this card still shows what `listed` has. The list gives long texts shortened and then has no candidate.
    fn is_same_version(&self, listed: &WaitingWork) -> bool {
        match (&self.candidate, &listed.candidate, &self.work.text, &listed.work.text) {
            (Some(shown), Some(listed), ..) => shown == listed,
            (_, _, Some(shown), Some(listed)) => shown.starts_with(listed.as_str()),
            (_, _, shown, listed) => shown.is_none() && listed.is_none(),
        }
    }

    /// How a sentence names this work, so that nobody reads it as said of another one.
    fn name(&self) -> String {
        let asked = self.request.text.as_deref().unwrap_or_default().split_whitespace().collect::<Vec<_>>().join(" ");
        if asked.is_empty() {
            return format!("The work of {}", model_name(self.model.as_ref()));
        }
        let short = asked.chars().take(60).collect::<String>();
        let more = if short.len() < asked.len() { "..." } else { "" };
        format!("\"{short}{more}\"")
    }

    /// The approval of exactly the work that is shown whole; `None` when it cannot be approved here.
    fn approval(&self) -> Option<serde_json::Value> {
        let shown = self.work.text.is_some() && !self.work.shortened;
        if !shown || self.lease_has_ended || self.waits_for != "operator" {
            return None;
        }
        Some(serde_json::json!({
            "execution_id": self.execution_id, "stage_id": self.stage_id,
            "candidate": self.candidate.as_ref()?, "routing_request": self.routing_request.as_ref()?,
        }))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WaitingAct {
    /// `POST /operator-chat/routing/authority`
    Approve,
    /// `POST /operator-chat/routing/cancel`
    Refuse,
    /// `POST /operator-chat/routing/validator-review`
    Review,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WaitingFailure {
    NotSent,
    /// The answer of the backend did not arrive or cannot be read.
    Unclear,
    Refused { status: u16, code: String },
}

pub type WaitingCell = Arc<Mutex<Option<Result<WaitingPage, String>>>>;
pub type WaitingAnswerCell = Arc<Mutex<Option<Result<serde_json::Value, WaitingFailure>>>>;

/// The last answer that was sent. It stays as long as sending exactly the same again makes sense.
struct SentAnswer {
    act: WaitingAct,
    request: serde_json::Value,
    /// The name of the work, for the sentence about the answer.
    name: String,
    /// `None` when the backend has answered.
    cell: Option<WaitingAnswerCell>,
}

#[derive(Default)]
struct WaitingCards {
    page: Option<Arc<WaitingPage>>,
    failed: bool,
    /// What was read is out of date.
    read_again: bool,
    /// The work on the card, as the person saw it. Only the person puts other work in its place.
    shown: Option<WaitingWork>,
    /// A card was shown before, so the next one comes only on a click.
    held: bool,
    /// The work that was on the card and has changed.
    changed: Option<(String, String)>,
    /// These belong to the card: the question before the end of the run, the points for the validator, and the parts of
    /// the two texts that are drawn.
    refusing: bool,
    criteria: String,
    parts: [usize; 2],
    /// The work that is asked for alone, with its whole texts. The cell is `None` until the question is sent.
    whole: Option<((String, String), Option<WaitingCell>)>,
    /// The card that another place of the app wants to be opened.
    wanted: Option<(String, String)>,
    /// Since when the card is to be scrolled into view. More than one frame, because pictures of the window are drawn too.
    scroll: Option<Instant>,
    sent: Option<SentAnswer>,
    /// The requests of reviews without a clear end. Only the same request can take a review that is already signed, so
    /// each stays until it is answered, and no new review of this work begins before.
    reviews: Vec<serde_json::Value>,
    /// What is true after the last answer.
    told: Option<String>,
    note: Option<String>,
    /// The last refusal in the words of the backend, for "Details".
    code: Option<String>,
}

const NOT_WAITING: &str = "this work does not wait for an answer any more.";
const HAS_CHANGED: &str = "this work has changed since it was shown.";
const WANTED_IS_GONE: &str = "The work that you wanted to see does not wait for an answer any more.";

impl WaitingCards {
    fn is_sending(&self) -> bool {
        self.sent.as_ref().is_some_and(|sent| sent.cell.is_some())
    }

    fn show(&mut self, work: WaitingWork) {
        self.close();
        self.shown = Some(work);
        self.changed = None;
        self.note = None;
    }

    fn close(&mut self) {
        self.shown = None;
        self.held = true;
        self.refusing = false;
        self.criteria.clear();
        self.parts = [0; 2];
        self.whole = None;
    }

    /// Closes the card and says why.
    fn close_with(&mut self, why: &str) {
        let Some(shown) = self.shown.as_ref() else { return; };
        self.note = Some(format!("{}: {why}", shown.name()));
        self.changed = (why == HAS_CHANGED).then(|| (shown.execution_id.clone(), shown.stage_id.clone()));
        self.close();
    }

    fn take_list(&mut self, page: Option<Arc<WaitingPage>>, failed: bool) {
        self.failed = failed;
        let same = match (&self.page, &page) {
            (Some(old), Some(new)) => Arc::ptr_eq(old, new),
            (None, None) => true,
            _ => false,
        };
        self.page = page;
        // While an answer is on its way its card stays; the list is read again after it.
        if self.wanted.is_some() || (!same && !self.is_sending()) {
            self.settle();
        }
    }

    /// Compares the card with the list.
    fn settle(&mut self) {
        let Some(page) = self.page.clone() else { return; };
        if let Some(wanted) = self.wanted.take() {
            if self.shown.as_ref().is_some_and(|work| work.is(&wanted.0, &wanted.1)) {
                self.scroll = Some(Instant::now());
            } else if let Some(work) = page.find(&wanted.0, &wanted.1) {
                self.show(work.clone());
                self.scroll = Some(Instant::now());
            } else if page.is_complete() {
                self.close();
                self.note = Some(WANTED_IS_GONE.to_owned());
            } else {
                self.close();
                self.whole = Some((wanted, None));
            }
        }
        let Some(shown) = self.shown.as_mut() else {
            if !self.held {
                if let Some(first) = page.in_order().into_iter().next() {
                    self.show(first.clone());
                }
            }
            return;
        };
        match page.find(&shown.execution_id, &shown.stage_id) {
            Some(listed) if shown.is_same_version(listed) => {
                shown.lease_has_ended = listed.lease_has_ended;
                shown.validator = listed.validator.clone();
            }
            Some(_) => self.close_with(HAS_CHANGED),
            None if page.is_complete() => self.close_with(NOT_WAITING),
            // It can stand behind the part of the list that was read. The backend checks each answer.
            None => {}
        }
    }

    fn request_whole(&mut self) -> Option<((String, String), WaitingCell)> {
        let (item, cell) = self.whole.as_mut()?;
        if cell.is_some() {
            return None;
        }
        Some((item.clone(), cell.insert(WaitingCell::default()).clone()))
    }

    fn drain_whole(&mut self) {
        let reply = self.whole.as_ref().and_then(|(_, cell)| cell.as_ref()?.lock().ok()?.take());
        let Some(reply) = reply else { return; };
        let Some((item, _)) = self.whole.take() else { return; };
        let Ok(answer) = reply else {
            self.note = Some("The whole text could not be loaded. Please try again.".to_owned());
            return;
        };
        let Some(whole) = answer.find(&item.0, &item.1).cloned() else {
            if !answer.unreadable.is_empty() {
                self.note = Some("This work could not be read.".to_owned());
            } else if self.shown.is_some() {
                self.close_with(NOT_WAITING);
                self.read_again = true;
            } else {
                self.note = Some(WANTED_IS_GONE.to_owned());
            }
            return;
        };
        match self.shown.as_mut() {
            Some(shown) if whole.is_same_version(shown) => *shown = whole,
            Some(_) => {
                self.close_with(HAS_CHANGED);
                self.read_again = true;
            }
            None => {
                self.show(whole);
                self.scroll = Some(Instant::now());
            }
        }
    }

    fn send(&mut self, act: WaitingAct, request: serde_json::Value) -> WaitingAnswerCell {
        let name = match self.sent.take() {
            Some(sent) if sent.request == request => sent.name,
            _ => self.shown.as_ref().map(WaitingWork::name).unwrap_or_default(),
        };
        let cell = WaitingAnswerCell::default();
        self.sent = Some(SentAnswer { act, request, name, cell: Some(cell.clone()) });
        self.told = None;
        self.note = None;
        self.code = None;
        cell
    }

    fn drain(&mut self) {
        self.drain_whole();
        let answer = self.sent.as_ref().and_then(|sent| sent.cell.as_ref()?.lock().ok()?.take());
        let Some(answer) = answer else { return; };
        let Some(sent) = self.sent.take() else { return; };
        let act = sent.act;
        let (told, again) = match &answer {
            Ok(answer) => (told_answer(act, answer), false),
            Err(failure) => told_failure(act, failure),
        };
        self.told = Some(format!("{}: {told}", sent.name));
        let mut changed = false;
        if let Err(WaitingFailure::Refused { status, code }) = &answer {
            self.code = Some(format!("{status} {code}"));
            changed = code == "routing_approval_candidate_changed";
        }
        // Only the card of this work is closed, and only when the stage has its answer.
        let is_shown = self.shown.as_ref().is_some_and(|work| sent.request["execution_id"] == work.execution_id);
        if is_shown && changed {
            self.close_with(HAS_CHANGED);
            // The answer says it already.
            self.note = None;
        } else if is_shown && answer.is_ok_and(|answer| act != WaitingAct::Review
            || answer["review"]["report"]["recommendation"].as_str().is_some_and(|said| said.starts_with("recommend_")))
        {
            self.close();
        }
        self.refusing = false;
        self.reviews.retain(|review| review["operation_id"] != sent.request["operation_id"]);
        match (again, act) {
            (true, WaitingAct::Review) => self.reviews.push(sent.request),
            (true, _) => self.sent = Some(SentAnswer { cell: None, ..sent }),
            (false, _) => {}
        }
        self.read_again = true;
    }
}

/// What is true now, from the answer of the backend.
fn told_answer(act: WaitingAct, answer: &serde_json::Value) -> String {
    let status = answer.get("execution").unwrap_or(answer)["status"].as_str();
    let run = match status {
        Some("succeeded") => "The run has ended successfully.",
        Some("failed") => "The run has ended as failed.",
        Some("cancelled") => "The run has ended.",
        Some("awaiting_authority") => "The run waits for the next answer.",
        Some("running") => "The run goes on.",
        _ => "The state of the run is not known.",
    };
    match act {
        WaitingAct::Approve => format!("You approved the work. {run}"),
        WaitingAct::Refuse if status == Some("cancelled") => "You ended the run.".to_owned(),
        WaitingAct::Refuse => format!("The run was not ended by you. {run}"),
        WaitingAct::Review => {
            let report = &answer["review"]["report"];
            let still_waits = if answer["validator_runner"]["ended"] == true {
                "The work still waits, but the validator has ended. You can only end the run."
            } else {
                "The work still waits. You can start a new review."
            };
            if report.is_null() {
                return format!("The validator gave no usable answer. {still_waits}");
            }
            // What the validator recommends decides. It also signs when it asks for changes.
            let judged = match report["recommendation"].as_str() {
                Some("recommend_accept") => format!("The validator accepted the work. {run}"),
                Some("recommend_changes") if status == Some("failed") =>
                    "The validator did not accept the work. The run has ended.".to_owned(),
                Some("recommend_changes") => format!("The validator did not accept the work. {run}"),
                Some("unable_to_review") => format!("The validator could not review the work. {still_waits}"),
                _ => format!("What the validator answered is not known. {run}"),
            };
            let findings = report["findings"].as_array().into_iter().flatten()
                .filter_map(|finding| finding["detail"].as_str())
                .map(|detail| format!("\n- {detail}")).collect::<String>();
            format!("{judged}\n{}{findings}", report["summary"].as_str().unwrap_or_default())
        }
    }
}

/// What a person can do after a failure, and whether sending the same again makes sense.
fn told_failure(act: WaitingAct, failure: &WaitingFailure) -> (String, bool) {
    let refused = |text: &str| (text.to_owned(), false);
    let again = |text: &str| (format!("{text} Press \"Send again\"."), true);
    let WaitingFailure::Refused { status, code } = failure else {
        return if *failure == WaitingFailure::NotSent {
            refused("You are not signed in, so nothing was sent.")
        } else {
            told_unclear(act)
        };
    };
    match (code.as_str(), *status) {
        ("routing_approval_candidate_changed", _) =>
            refused("The work has changed since it was shown. Nothing was approved. Please read it again."),
        ("routing_approval_already_used", _) if act == WaitingAct::Review =>
            refused("The review of this work is already completed."),
        ("routing_approval_already_used", _) => refused("This work was already approved."),
        ("routing_execution_changed", _) =>
            again("Something else was stored at the same moment, so this is not completed yet."),
        ("routing_cancel_cleanup_incomplete", _) => again("The run is not cleaned up completely yet."),
        ("runner_is_busy", _) => refused("The validator is still working, so no review was started. Try again later."),
        ("no_validator_route" | "runner_has_ended" | "runner_ends_too_early", _) =>
            refused("The validator has ended or ends too soon for a review. You can end the run."),
        ("signed_review_waits", _) => refused("The validator has already answered, but Handshake no longer has the \
            request that takes this answer. You can only end the run."),
        ("review_without_result", _) => refused("The last review gave no result."),
        // The sign-in is checked again on the way, also after an answer is stored.
        (_, 401 | 403) => {
            let (unclear, again) = told_unclear(act);
            (format!("Your sign-in has ended or may not do this now. {unclear}"), again)
        }
        // The review may be signed already.
        ("bad_request", _) if act == WaitingAct::Review => told_unclear(act),
        (_, 400 | 409) => refused("Handshake refused this. The work may not wait any more; the list was read again."),
        _ => told_unclear(act),
    }
}

fn told_unclear(act: WaitingAct) -> (String, bool) {
    let place = if act == WaitingAct::Review { "If the work still waits, press" } else { "Press" };
    (format!("It is not known whether this arrived. {place} \"Send again\"; the same answer never counts twice."), true)
}

/// One chat of `GET /operator-chat/earlier-chats`.
#[derive(Debug, Clone, Deserialize)]
pub struct EarlierChat {
    pub run_id: String,
    pub started_at: chrono::DateTime<chrono::Utc>,
    pub model: Option<String>,
    pub ended: String,
}

/// One run of `GET /swarm/model-lanes/navigation/earlier-runs`. A run whose record cannot be read has no start.
#[derive(Debug, Clone, Deserialize)]
pub struct EarlierRun {
    pub run_id: Option<String>,
    pub started_at: Option<chrono::DateTime<chrono::Utc>>,
    pub work_packet_id: Option<String>,
    pub micro_task_id: Option<String>,
    pub lanes: Vec<EarlierRunLane>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct EarlierRunLane {
    pub model_id: Option<String>,
    /// Set while the lane has no end.
    pub open_because: Option<String>,
}

/// Where the next page of each list begins; `None` at the end of the list.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct EarlierNext {
    pub chats: Option<i64>,
    pub runs: Option<i64>,
}

/// One page of both lists.
#[derive(Debug, Clone, Default)]
pub struct EarlierPage {
    pub chats: Vec<EarlierChat>,
    pub runs: Vec<EarlierRun>,
    pub next: EarlierNext,
}

pub type EarlierCell = Arc<Mutex<Option<Result<EarlierPage, String>>>>;

/// The chats and runs of earlier logins, and the text of the one that is read.
#[derive(Default)]
struct EarlierWork {
    page: Option<EarlierPage>,
    /// The request on its way, and whether its answer goes behind the rows that are shown.
    pending: Option<(bool, EarlierCell)>,
    failed: bool,
    text: Transcripts,
    text_failed: bool,
}

impl EarlierWork {
    /// Asks for the first page, or with `more` for the page behind the rows that are shown.
    fn request(&mut self, more: bool) -> Option<(Option<EarlierNext>, EarlierCell)> {
        if self.pending.is_some() {
            return None;
        }
        let before = if more { Some(self.page.as_ref()?.next) } else { None };
        let cell = EarlierCell::default();
        self.pending = Some((more, cell.clone()));
        self.failed = false;
        Some((before, cell))
    }

    fn read(&mut self, run_id: String) -> Option<(String, TranscriptCell)> {
        self.text = Transcripts::default();
        self.text_failed = false;
        self.text.select(run_id);
        self.text.request()
    }

    fn drain(&mut self) {
        let reply = self.pending.as_ref()
            .and_then(|(more, cell)| Some((*more, cell.lock().ok()?.take()?)));
        if let Some((more, reply)) = reply {
            self.pending = None;
            match reply {
                Ok(page) => match self.page.as_mut().filter(|_| more) {
                    Some(shown) => {
                        shown.chats.extend(page.chats);
                        shown.runs.extend(page.runs);
                        shown.next = page.next;
                    }
                    None => self.page = Some(page),
                },
                Err(_) => self.failed = true,
            }
        }
        if let Some(reply) = self.text.drain() {
            self.text_failed = reply.is_err();
        }
    }
}

impl EarlierPage {
    /// One line for each chat, with its run to read, and for each run that is no chat of the list.
    fn lines(&self) -> Vec<(Option<&str>, String)> {
        let chats = self.chats.iter().map(|chat| {
            let ended = match chat.ended.as_str() {
                "completed" => "finished",
                "failed" => "failed",
                "cancelled" => "cancelled",
                "cut_off" => "cut off",
                "no_end_recorded" => "no end recorded",
                _ => "its record cannot be read",
            };
            let model = chat.model.as_deref().unwrap_or("model not recorded");
            (Some(chat.run_id.as_str()), format!("{}, {model}: {ended}", local_time(chat.started_at)))
        });
        let runs = self.runs.iter()
            .filter(|run| !self.chats.iter().any(|chat| run.run_id.as_ref() == Some(&chat.run_id)))
            .map(|run| {
                let Some(started_at) = run.started_at else {
                    return (None, "A run whose record cannot be read".to_owned());
                };
                let model = run.lanes.iter().find_map(|lane| lane.model_id.as_deref()).unwrap_or("model not recorded");
                let work = [&run.work_packet_id, &run.micro_task_id].into_iter().flatten()
                    .map(|name| format!(", {name}")).collect::<String>();
                let ended = if run.lanes.iter().any(|lane| lane.open_because.is_some()) { "no end recorded" } else { "cut off" };
                (None, format!("{}, {model}{work}: {ended}", local_time(started_at)))
            });
        chats.chain(runs).collect()
    }

    /// What the person has to know of the list as a whole.
    fn told(&self) -> &'static str {
        if self.chats.is_empty() && self.runs.is_empty() {
            "There are no earlier chats or runs."
        } else if self.chats.iter().any(|chat| chat.ended == "no_end_recorded")
            || self.runs.iter().any(|run| run.lanes.iter().any(|lane| lane.open_because.is_some()))
        {
            "Nothing is asked of you. Where no end is recorded, the work may still be running."
        } else {
            "Handshake has cleaned these up. Nothing is asked of you."
        }
    }
}

fn local_time(at: chrono::DateTime<chrono::Utc>) -> String {
    at.with_timezone(&chrono::Local).format("%d %b %H:%M").to_string()
}

/// The backend seam the Operator Chat pane drives. `OperatorChatClient` is the
/// production HTTP implementation; tests inject a recording fake to prove the
/// wiring (F6 selection audit, F8 transcript render) without a live backend.
pub trait OperatorChatBackend: Send + Sync {
    /// Enumerate the picker inventory into `cell` (`GET /operator-chat/models`).
    fn fetch_models(&self, cell: ModelsCell);
    /// Store a new engine profile in the workspace, after a click of the person.
    fn make_engine_profile(&self, _workspace_id: &str, _profile: EngineProfileSnapshotV1, cell: MadeProfileCell) {
        if let Ok(mut slot) = cell.lock() {
            *slot = Some(Err(()));
        }
    }
    /// Accept an operator model selection (F6). The pane takes the choice only after an `Ok`. In production the
    /// launch stores its audit, because the audit belongs to a run.
    fn record_selection(
        &self,
        selection: OperatorChatLaunchSelection,
        working_dir: Option<String>,
        cell: SelectionCell,
    );
    /// Launch a CLI session for the operator selection into `cell`. The model also gets the earlier turns of the chat whose
    /// last run is `previous_run_id`. Under the new id `launch_id` the answer can be read
    /// while it is written, and stopped.
    fn launch(
        &self,
        launch_id: uuid::Uuid,
        selection: OperatorChatLaunchSelection,
        owner_session_id: &str,
        working_dir: &str,
        prompt: &str,
        previous_run_id: Option<&str>,
        cell: LaunchCell,
    );
    /// Ask the backend to end the answer of the launch `launch_id`. The launch itself then reports the end.
    fn stop_launch(&self, _launch_id: uuid::Uuid) {}
    /// Read what the model has written so far for the launch `launch_id` into `cell`.
    fn read_written_answer(&self, _launch_id: uuid::Uuid, _cell: WrittenCell) {}
    /// Fetch the captured transcript rows for a launched run into `cell` (F8,
    /// `GET /operator-chat/transcript/:run_id`).
    fn fetch_transcript(&self, run_id: &str, cell: TranscriptCell);
    /// Read one item of the waiting work, named by execution and stage, with its whole texts into `cell`
    /// (`GET /operator-chat/routing/waiting`).
    fn fetch_waiting_work(&self, _item: (String, String), cell: WaitingCell) {
        if let Ok(mut slot) = cell.lock() {
            *slot = Some(Ok(WaitingPage::default()));
        }
    }
    /// Send `request` to the route of `act`.
    fn answer_waiting_work(&self, _act: WaitingAct, _request: serde_json::Value, cell: WaitingAnswerCell) {
        if let Ok(mut slot) = cell.lock() {
            *slot = Some(Err(WaitingFailure::NotSent));
        }
    }
    /// Read the chats and runs of earlier logins into `cell`: the first page, or the page at `before` of each list
    /// that has one (`GET /operator-chat/earlier-chats`, `GET /swarm/model-lanes/navigation/earlier-runs`).
    fn fetch_earlier_work(&self, _before: Option<EarlierNext>, cell: EarlierCell) {
        if let Ok(mut slot) = cell.lock() {
            *slot = Some(Ok(EarlierPage::default()));
        }
    }
    fn record_diagnostic_observation(&self, _run_id: &str, _lane_id: &str) {}
    /// Production checks the captured authenticated context; component backends own their scope.
    fn launch_recovery_scope_is_active(&self) -> bool { true }
    fn routing_action(
        &self,
        action: OperatorChatRoutingAction,
        request_json: String,
        cell: RoutingCell,
    );
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum OperatorChatRoutingAction {
    Lifecycle,
    Recover,
    Cancel,
    Authority,
}

impl OperatorChatRoutingAction {
    fn label(self) -> &'static str {
        match self {
            Self::Lifecycle => "Execute lifecycle",
            Self::Recover => "Recover lifecycle",
            Self::Cancel => "Cancel execution",
            Self::Authority => "Complete authority",
        }
    }
}

pub type MadeProfileCell = Arc<Mutex<Option<Result<(), ()>>>>;
pub(crate) const PROFILE_NOT_MADE: &str =
    "The profile was not made. You need a sign-in that may change this workspace. Read the models again and try once more.";

pub type RoutingCell = Arc<Mutex<Option<Result<serde_json::Value, OperatorChatRoutingFailure>>>>;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
enum RoutingExecutionStatus {
    Running, AwaitingAuthority, Succeeded, Failed, Cancelled,
}

impl RoutingExecutionStatus {
    fn label(self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::AwaitingAuthority => "awaiting authority",
            Self::Succeeded => "succeeded",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
        }
    }
}

// Project only mechanical state and canonical references; never retain graph, output or reasons.
#[derive(Clone, PartialEq, Eq, Deserialize)]
struct RoutingExecutionProjection {
    schema_id: String,
    execution_id: String,
    run_id: String,
    status: RoutingExecutionStatus,
    revision: u64,
    event_ledger_event_id: String,
    event_ledger_seq: i64,
}

#[derive(Deserialize)]
struct RoutingBatchProjection {
    execution: RoutingExecutionProjection,
}

struct PendingRouting {
    action: OperatorChatRoutingAction,
    workspace_id: String,
    request_json: String,
    execution_id: String,
    run_id: Option<String>,
    cell: RoutingCell,
}

impl PendingRouting {
    fn from_request(action: OperatorChatRoutingAction, workspace_id: String, request_json: String) -> Option<Self> {
        let request: serde_json::Value = serde_json::from_str(&request_json).ok()?;
        let execution_id = request.get("execution_id")?.as_str()?.to_owned();
        if execution_id.trim().is_empty() { return None; }
        let run_id = match action {
            OperatorChatRoutingAction::Cancel => None,
            OperatorChatRoutingAction::Authority => {
                let routing = request.get("routing_request")?;
                if routing.get("execution_id")?.as_str()? != execution_id { return None; }
                Some(routing.get("context")?.get("run_id")?.as_str()?.to_owned())
            }
            _ => Some(request.get("context")?.get("run_id")?.as_str()?.to_owned()),
        };
        if run_id.as_ref().is_some_and(|id| id.trim().is_empty()) { return None; }
        Some(Self { action, workspace_id, request_json, execution_id, run_id,
            cell: Arc::new(Mutex::new(None)) })
    }

    fn outcome(&self, value: serde_json::Value) -> Option<RoutingExecutionProjection> {
        let execution = match self.action {
            OperatorChatRoutingAction::Cancel => serde_json::from_value(value).ok()?,
            _ => serde_json::from_value::<RoutingBatchProjection>(value).ok()?.execution,
        };
        if execution.schema_id != "hsk.model_lane_routing_execution@5"
            || execution.execution_id != self.execution_id
            || execution.run_id.trim().is_empty()
            || self.run_id.as_ref().is_some_and(|run| run != &execution.run_id)
            || execution.event_ledger_event_id.trim().is_empty()
            || execution.event_ledger_seq <= 0
        { return None; }
        Some(execution)
    }
}

struct PendingLaunch {
    selection: OperatorChatLaunchSelection,
    display: String,
    workspace_id: String,
    owner_session_id: String,
    working_dir: String,
    prompt: String,
    cell: LaunchCell,
    live: LiveAnswer,
}

struct PendingSelection {
    selection: OperatorChatLaunchSelection,
    display: String,
    workspace_id: String,
    owner_session_id: Option<String>,
    working_dir: String,
    prompt: String,
    /// The chat chose it by itself, because it is the model of the last time.
    remembered: bool,
    cell: SelectionCell,
}

#[derive(Default)]
struct OperatorChatUiState {
    workspace_id: String,
    models_cell: ModelsCell,
    inventory: OperatorChatModelInventory,
    selected_model: String,
    selected: Option<OperatorChatLaunchSelection>,
    selected_owner_session_id: Option<String>,
    folder: String,
    folder_check: FolderCheck,
    folder_offer: FolderOffer,
    prompt: String,
    /// The last run of the chat that the next message continues, and its owner session.
    continues: Option<(String, String)>,
    launch_status: Option<String>,
    transcript: Transcripts,
    waiting: WaitingCards,
    earlier: EarlierWork,
    error: Option<String>,
    pending_models: bool,
    /// When the pane reads the models by itself, and how often it may still try after a failure.
    load_models_at: Option<Instant>,
    loads_left: u8,
    profile_inventory_stale: bool,
    pending_selection: Option<PendingSelection>,
    pending_launch: bool,
    pending_launch_request: Option<PendingLaunch>,
    local_candidate: Option<(OperatorChatLaunchSelection, String)>,
    /// The profile that is being made, and then the one to choose when the models are read again.
    making_profile: Option<(EngineProfileSnapshotV1, MadeProfileCell)>,
    choose_profile: Option<EngineProfileSnapshotV1>,
    routing_request_json: String,
    routing_results: std::collections::BTreeMap<OperatorChatRoutingAction, RoutingExecutionProjection>,
    routing_errors: std::collections::BTreeMap<OperatorChatRoutingAction, String>,
    routing_observed: std::collections::BTreeMap<(String, String), RoutingExecutionProjection>,
    pending_routing: Vec<PendingRouting>,
    /// What the stored layout holds for this chat, as far as it was taken over.
    kept: ChatChoice,
    wanted_model: WantedModel,
    saved_model: Option<OperatorChatLaunchSelection>,
}

impl OperatorChatUiState {
    /// The run that the next message continues: only within the same owner session.
    fn previous_run(&self) -> Option<&str> {
        let (run_id, owner) = self.continues.as_ref()?;
        (self.selected_owner_session_id.as_ref() == Some(owner)).then_some(run_id)
    }

    fn prune_routing_observations(&mut self) {
        let pending = &self.pending_routing;
        let visible = &self.routing_results;
        self.routing_observed.retain(|(execution_id, run_id), _| {
            pending.iter().any(|request| &request.execution_id == execution_id
                && request.run_id.as_ref().is_none_or(|run| run == run_id))
                || visible.values().any(|result| &result.execution_id == execution_id && &result.run_id == run_id)
        });
    }

    /// Whether a session can be chosen, and what its row says. The own session has no parent.
    fn session_state(&self, row: &OperatorChatSessionRow) -> (bool, &'static str) {
        if self.inventory.own_session_id.as_deref() == Some(row.session_id.as_str()) && row.status == "available" {
            (true, "available")
        } else {
            session_row_state(row)
        }
    }

    fn models_are_known(&self) -> bool {
        !self.pending_models && !self.pending_launch && !self.profile_inventory_stale
            && !self.inventory.inventory_source.is_empty()
    }

    fn waits_for_an_answer(&self) -> bool {
        self.pending_models || self.pending_selection.is_some() || self.pending_launch
            || self.transcript.pending.is_some() || self.making_profile.is_some()
    }

    fn choose_local(&mut self, selection: OperatorChatLaunchSelection, display: String) {
        self.wanted_model = WantedModel::default();
        self.pending_selection = None;
        self.selected = None;
        self.selected_model = display.clone();
        self.local_candidate = Some((selection, display));
        self.choose_profile = None;
        self.error = None;
    }

    fn owner_session_is_canonical_and_available(&self) -> bool {
        self.selected_owner_session_id
            .as_deref()
            .is_some_and(|selected| {
                self.inventory
                    .sessions
                    .iter()
                    .any(|row| row.session_id == selected && row.status == "available")
            })
    }

    fn selected_model_is_canonical_and_available(&self) -> bool {
        self.selected
            .as_ref()
            .is_some_and(|selected| self.selection_is_canonical_and_available(selected))
    }

    fn selection_is_canonical_and_available(&self, selected: &OperatorChatLaunchSelection) -> bool {
        match selected.lane_kind.as_str() {
            "local" => selected.engine_profile.as_ref().is_some_and(|profile| {
                self.inventory.local.iter().any(|row| {
                    row.ready && row.model_id == selected.model_id
                        && row.model_id == profile.profile.model.id
                        && row.engine_profile.as_ref() == Some(profile)
                })
            }),
            "cloud" => self.inventory.cloud_byok.iter().any(|row| {
                row.model_id == selected.model_id
                    && selected.cloud_provider.as_deref() == Some(row.provider.as_str())
                    && row.status == "configured"
            }),
            "cli" => self.inventory.cloud_cli_bridge.iter().any(|row| {
                row.model_id == selected.model_id
                    && selected.cli_provider.as_deref() == Some(row.provider.as_str())
                    && row.status == "logged_in"
            }),
            "subagent" => self
                .inventory
                .subagents
                .iter()
                .any(|row| row.model_id == selected.model_id && row.status == "available"),
            _ => false,
        }
    }

    fn selection_is_ready_to_launch(&self, selected: &OperatorChatLaunchSelection) -> bool {
        (selected.lane_kind != "local" || !self.profile_inventory_stale)
            && self.selection_is_canonical_and_available(selected)
    }

    /// What "Launch session" still needs, in the order of the screen.
    fn missing_for_launch(&self) -> Vec<&'static str> {
        let choice = self.local_candidate.as_ref().map(|(selection, _)| selection).or(self.selected.as_ref());
        [
            (self.owner_session_is_canonical_and_available(), "a session"),
            (choice.is_some_and(|selection| self.selection_is_ready_to_launch(selection)), "a model"),
            (!self.folder.trim().is_empty(), "a folder"),
            (!self.prompt.trim().is_empty(), "a prompt"),
        ].into_iter().filter_map(|(given, name)| (!given).then_some(name)).collect()
    }

    fn reconcile_with_refreshed_inventory(&mut self, inventory: OperatorChatModelInventory) {
        self.profile_inventory_stale = false;
        self.inventory = inventory;
        let mut invalidated = Vec::new();
        if self.selected_owner_session_id.is_some()
            && !self.owner_session_is_canonical_and_available()
        {
            self.selected_owner_session_id = None;
            invalidated.push("selected governed session is no longer available");
        }
        if self.selected.is_some() && !self.selected_model_is_canonical_and_available() {
            self.selected = None;
            self.selected_model.clear();
            invalidated.push("selected model is no longer ready or available");
        }
        if self
            .pending_selection
            .as_ref()
            .is_some_and(|pending| !self.selection_is_canonical_and_available(&pending.selection))
        {
            self.pending_selection = None;
            invalidated.push("pending model selection is no longer ready or available");
        }
        if self.local_candidate.as_ref().is_some_and(|(selection, _)|
            !self.selection_is_canonical_and_available(selection))
        {
            self.local_candidate = None;
            self.selected_model.clear();
            invalidated.push("candidate profile is no longer available");
        }
        // The own session is the usual choice; another one can still be chosen.
        if self.selected_owner_session_id.is_none() {
            self.selected_owner_session_id = self.inventory.own_session_id.clone();
        }
        if !invalidated.is_empty() {
            self.error = Some(format!(
                "Inventory refresh cleared selection: {}. Select an available row before launch.",
                invalidated.join("; ")
            ));
        }
        if let Some(made) = self.choose_profile.take().filter(|_| !self.pending_launch) {
            let display = made.profile.preset.name.clone();
            let selection = OperatorChatLaunchSelection::local(made);
            if self.selection_is_canonical_and_available(&selection) {
                self.choose_local(selection, display);
            }
        }
    }

    fn fail_inventory_refresh(&mut self) {
        self.inventory = OperatorChatModelInventory::default();
        self.selected = None;
        self.selected_model.clear();
        self.selected_owner_session_id = None;
        self.pending_selection = None;
        self.local_candidate = None;
        self.error = Some(
            "Model inventory refresh failed; all model and session selections were cleared."
                .to_owned(),
        );
    }
}

fn session_row_state(row: &OperatorChatSessionRow) -> (bool, &'static str) {
    if row.status == "available"
        && !row.session_id.trim().is_empty()
        && row
            .parent_session_id
            .as_deref()
            .is_some_and(|parent| !parent.trim().is_empty())
    {
        (true, "available")
    } else {
        (false, "governed owner/parent lineage unavailable")
    }
}

fn byok_row_state(row: &OperatorChatCloudRow) -> (bool, &'static str) {
    if row.status == "configured" {
        (true, "configured")
    } else {
        (false, "key not configured or keychain unavailable")
    }
}

fn cli_row_state(row: &OperatorChatCloudRow) -> (bool, &'static str) {
    match row.status.as_str() {
        "logged_in" => (true, "logged in"),
        "logged_out" => (false, "official CLI sign-in required"),
        "expired" => (false, "official CLI sign-in expired"),
        _ => (false, "official CLI unavailable"),
    }
}

fn subagent_row_state(row: &OperatorChatSubagentRow) -> (bool, &'static str) {
    if row.status == "available" {
        (true, "available")
    } else {
        (false, "subagent manager unavailable")
    }
}

const LAUNCH_RECOVERY_CAPACITY: usize = 8;
/// After the sign-in the workspace needs some seconds to open, and until then the backend refuses the model list.
const LOADS_BY_ITSELF: u8 = 10;
const LOAD_AGAIN_AFTER: Duration = Duration::from_secs(2);

struct LaunchRecoveryEntry {
    ui_key: u64,
    workspace_id: String,
    cell: LaunchCell,
    returned: Option<OperatorChatLaunched>,
}

pub(crate) struct EngineProfileInventoryRefresh {
    state: Arc<Mutex<OperatorChatUiState>>,
    client: Arc<dyn OperatorChatBackend>,
    account: Arc<crate::local_account::AuthenticatedContext>,
}

impl EngineProfileInventoryRefresh {
    pub(crate) fn refresh(&self, workspace_id: &str, account: &Arc<crate::local_account::AuthenticatedContext>) {
        if !Arc::ptr_eq(account, &self.account) || !account.is_active() { return; }
        let cell = {
            let Ok(mut state) = self.state.lock() else { return; };
            if state.workspace_id != workspace_id { return; }
            state.profile_inventory_stale = true;
            state.pending_models = true;
            state.models_cell = Arc::new(Mutex::new(None));
            state.models_cell.clone()
        };
        self.client.fetch_models(cell);
    }

    /// Whether the folder field of this workspace waits for the folder of the workspace.
    pub(crate) fn wants_folder(&self, workspace_id: &str) -> bool {
        self.account.is_active() && self.state.lock().is_ok_and(|mut state| {
            let state = &mut *state;
            state.workspace_id == workspace_id && !state.pending_launch && state.folder_offer.wanted(&state.folder)
        })
    }

    pub(crate) fn take_folder_choice(&self) -> bool {
        self.state.lock().is_ok_and(|mut state| state.folder_offer.take_choice())
    }

    pub(crate) fn offer_folder(&self, workspace_id: &str, folder: String) {
        if let Ok(mut state) = self.state.lock() {
            let state = &mut *state;
            if state.workspace_id == workspace_id && !state.pending_launch {
                state.folder_offer.give(&mut state.folder, folder);
            }
        }
    }

    /// The pane shows the card of this work first, as soon as it is on the screen. It takes no focus and answers nothing.
    pub(crate) fn open_waiting_approval(&self, execution_id: &str, stage_id: &str) {
        if !self.account.is_active() { return; }
        if let Ok(mut state) = self.state.lock() {
            state.waiting.wanted = Some((execution_id.to_owned(), stage_id.to_owned()));
            state.waiting.read_again = true;
        }
    }
}

/// The Operator Chat / Launch pane factory.
pub struct OperatorChatLaunchPaneFactory {
    state: Arc<Mutex<OperatorChatUiState>>,
    client: Option<Arc<dyn OperatorChatBackend>>,
    waiting_list: Option<Arc<dyn WaitingList>>,
    /// The pane reads the models of a new workspace without a click.
    loads_by_itself: bool,
    // Account lifetime is the factory lifetime. Workspace changes retain only bounded receipts.
    launch_recovery: Mutex<Vec<LaunchRecoveryEntry>>,
    launch_recovery_ui_sequence: Mutex<u64>,
}

impl OperatorChatLaunchPaneFactory {
    /// Offline factory (no backend client): renders every control (for Argus
    /// drive and layout) but launch/enumerate report "backend not wired".
    pub fn offline() -> Self {
        Self {
            state: Arc::new(Mutex::new(OperatorChatUiState::default())),
            client: None,
            waiting_list: None,
            loads_by_itself: false,
            launch_recovery: Mutex::new(Vec::new()),
            launch_recovery_ui_sequence: Mutex::new(0),
        }
    }

    /// Production factory wired to the backend operator-chat routes.
    pub fn with_client(client: Arc<OperatorChatClient>) -> Self {
        Self { loads_by_itself: true, ..Self::with_backend(client) }
    }

    /// Factory wired to any [`OperatorChatBackend`] (production HTTP client, or a
    /// recording fake in tests).
    pub fn with_backend(client: Arc<dyn OperatorChatBackend>) -> Self {
        Self {
            state: Arc::new(Mutex::new(OperatorChatUiState::default())),
            client: Some(client),
            waiting_list: None,
            loads_by_itself: false,
            launch_recovery: Mutex::new(Vec::new()),
            launch_recovery_ui_sequence: Mutex::new(0),
        }
    }

    /// Without a list the pane shows no waiting work.
    pub fn with_waiting_list(mut self, list: Arc<dyn WaitingList>) -> Self {
        self.waiting_list = Some(list);
        self
    }

    pub(crate) fn inventory_refresh_handle(
        &self, account: Arc<crate::local_account::AuthenticatedContext>,
    ) -> Option<EngineProfileInventoryRefresh> {
        Some(EngineProfileInventoryRefresh {
            state: self.state.clone(), client: self.client.clone()?, account,
        })
    }

    fn recovery_scope_is_active(&self) -> bool {
        self.client.as_ref().is_some_and(|client| client.launch_recovery_scope_is_active())
    }

    fn forget_launch_receipt(&self, cell: &LaunchCell) {
        if let Ok(mut entries) = self.launch_recovery.lock() {
            entries.retain(|entry| !Arc::ptr_eq(&entry.cell, cell));
        }
    }

    fn retain_launch_result(&self, cell: &LaunchCell, result: &Result<OperatorChatLaunched, String>) {
        if !self.recovery_scope_is_active() {
            if let Ok(mut entries) = self.launch_recovery.lock() { entries.clear(); }
            return;
        }
        match result {
            Ok(returned) => {
                if let Ok(mut entries) = self.launch_recovery.lock() {
                    if let Some(entry) = entries.iter_mut().find(|entry| Arc::ptr_eq(&entry.cell, cell)) {
                        entry.returned = Some(returned.clone());
                    }
                }
            }
            Err(_) => self.forget_launch_receipt(cell),
        }
    }

    fn drain_detached_launches(&self, active: Option<&LaunchCell>) {
        let Ok(mut entries) = self.launch_recovery.lock() else { return; };
        if !self.recovery_scope_is_active() { entries.clear(); return; }
        entries.retain_mut(|entry| {
            if entry.returned.is_some() || active.is_some_and(|cell| Arc::ptr_eq(cell, &entry.cell)) {
                return true;
            }
            let result = entry.cell.lock().ok().and_then(|mut slot| slot.take());
            match result {
                Some(Ok(returned)) => { entry.returned = Some(returned); true }
                Some(Err(_)) => false,
                None => true,
            }
        });
    }

    /// After the profile is made, the models are read anew: a read that is under way may not know it yet.
    fn drain_made_profile(&self) {
        {
            let Ok(mut state) = self.state.lock() else { return; };
            let result = state.making_profile.as_ref()
                .and_then(|(_, cell)| cell.lock().ok().and_then(|mut cell| cell.take()));
            let Some(result) = result else { return; };
            let made = state.making_profile.take().map(|(profile, _)| profile);
            if result.is_err() {
                state.error = Some(PROFILE_NOT_MADE.to_owned());
                return;
            }
            state.choose_profile = made;
            state.models_cell = ModelsCell::default();
            state.pending_models = false;
        }
        self.refresh_models();
    }

    fn drain_cells(&self) {
        self.drain_made_profile();
        let (models_cell, launch_cell, routing_cells) = {
            let Ok(state) = self.state.lock() else { return; };
            (state.models_cell.clone(),
             state.pending_launch_request.as_ref().map(|pending| pending.cell.clone()),
             state.pending_routing.iter().map(|pending| pending.cell.clone()).collect::<Vec<_>>())
        };
        self.drain_detached_launches(launch_cell.as_ref());
        if let Ok(mut slot) = models_cell.lock() {
            if let Some(result) = slot.take() {
                if let Ok(mut state) = self.state.lock() {
                    if Arc::ptr_eq(&state.models_cell, &models_cell) {
                        if state.profile_inventory_stale && state.pending_launch {
                            *slot = Some(result);
                        } else {
                            state.pending_models = false;
                            match result {
                                Ok(inventory) => {
                                    state.loads_left = 0;
                                    state.reconcile_with_refreshed_inventory(inventory);
                                }
                                Err(_) if state.loads_left > 0 => {
                                    state.loads_left -= 1;
                                    state.load_models_at = Some(Instant::now() + LOAD_AGAIN_AFTER);
                                }
                                Err(_) if state.profile_inventory_stale => {
                                    state.error = Some("Engine profiles changed, but the model inventory could not be refreshed. Refresh models before another local launch.".to_owned());
                                }
                                Err(_) => state.fail_inventory_refresh(),
                            }
                        }
                    }
                }
            }
        }
        let selection_cell = self.state.lock().ok().and_then(|state|
            state.pending_selection.as_ref().map(|pending| pending.cell.clone()));
        if let Some(cell) = selection_cell {
            let result = cell.lock().ok().and_then(|mut cell| cell.take());
            if let Some(result) = result {
                if let Ok(mut state) = self.state.lock() {
                    if !state.pending_selection.as_ref().is_some_and(|pending|
                        Arc::ptr_eq(&pending.cell, &cell)) { return; }
                    if let Some(pending) = state.pending_selection.take() {
                        let current = pending.workspace_id == state.workspace_id
                            && pending.owner_session_id == state.selected_owner_session_id
                            && pending.working_dir == state.folder
                            && pending.prompt == state.prompt
                            && state.selection_is_canonical_and_available(&pending.selection);
                        if result.is_ok() && current {
                            state.selected_model = pending.display;
                            state.selected = Some(pending.selection);
                            state.error = None;
                        } else if result.is_ok() && pending.remembered {
                            // Only the inputs are others now. A refusal is not tried again.
                            state.wanted_model = WantedModel::new(Some((pending.selection, pending.display)));
                        } else {
                            state.error = Some(
                                "Model selection was not accepted. Complete the current inputs and retry."
                                    .to_owned(),
                            );
                        }
                    }
                }
            }
        }
        // A successful launch triggers a transcript fetch so the pane renders the
        // captured ModelLaneMessage rows (F8), not just a local echo.
        let mut fetch = None;
        if let Some(cell) = launch_cell {
            let result = cell.lock().ok().and_then(|mut cell| cell.take());
            if let Some(result) = result {
                self.retain_launch_result(&cell, &result);
                if let Ok(mut state) = self.state.lock() {
                    if !state.pending_launch_request.as_ref().is_some_and(|pending|
                        Arc::ptr_eq(&pending.cell, &cell)) { return; }
                    if let Some(pending) = state.pending_launch_request.take() {
                        state.pending_launch = false;
                        let current_context = pending.workspace_id == state.workspace_id
                            && Some(pending.owner_session_id.as_str())
                                == state.selected_owner_session_id.as_deref()
                            && pending.working_dir == state.folder
                            && pending.prompt == state.prompt;
                        if current_context {
                            match result {
                                Ok(launched) => {
                                    let current_choice = state.local_candidate.as_ref()
                                        .is_some_and(|(selection, _)| selection == &pending.selection)
                                        || state.selected.as_ref() == Some(&pending.selection);
                                    let accepted = self.recovery_scope_is_active() && current_choice
                                        && state.selection_is_canonical_and_available(&pending.selection)
                                        && launched.engine_profile == pending.selection.engine_profile
                                        && !launched.run_id.trim().is_empty()
                                        && !launched.lane_id.trim().is_empty()
                                        && !launched.instance_id.trim().is_empty();
                                    if accepted {
                                        self.forget_launch_receipt(&cell);
                                        // A subagent only stores the prompt, so there is no answer to go on from.
                                        if pending.selection.lane_kind != "subagent" {
                                            state.continues =
                                                Some((launched.run_id.clone(), pending.owner_session_id.clone()));
                                        }
                                        state.selected = Some(pending.selection.clone());
                                        state.selected_model = pending.display;
                                        state.local_candidate = None;
                                    }
                                    state.launch_status = Some(if accepted {
                                        let left_out = if launched.left_out_older_turns() {
                                            format!(". {OLDER_LEFT_OUT}")
                                        } else {
                                            String::new()
                                        };
                                        format!("launched run {} lane {} (instance {}){left_out}",
                                            launched.run_id, launched.lane_id, launched.instance_id)
                                    } else {
                                        format!("Backend returned run {} lane {} (instance {})",
                                            launched.run_id, launched.lane_id, launched.instance_id)
                                    });
                                    if accepted {
                                        state.transcript.select(launched.run_id.clone());
                                        fetch = state.transcript.request();
                                        if let Some(client) = &self.client {
                                            client.record_diagnostic_observation(
                                                &launched.run_id, &launched.lane_id,
                                            );
                                        }
                                        state.error = None;
                                    } else {
                                        state.error = Some(
                                            "Launch response did not match the current complete request and profile. Returned run references are shown for recovery; selection remains pending."
                                                .to_owned(),
                                        );
                                    }
                                }
                                Err(error) if error.contains(CHAT_STOPPED) => {
                                    let written = split_thinking(pending.live.text(), false).answer;
                                    let said = match stopped_run(&error) {
                                        Some(run_id) => {
                                            state.continues =
                                                Some((run_id.to_owned(), pending.owner_session_id.clone()));
                                            STOPPED_ANSWER
                                        }
                                        None => STOPPED_UNSTORED,
                                    };
                                    state.launch_status = Some(format!("{said}\n\n{written}").trim_end().to_owned());
                                    state.error = None;
                                }
                                Err(error) => {
                                    if error.contains(PREVIOUS_CHAT_UNAVAILABLE) {
                                        state.continues = None;
                                    }
                                    if pending.selection.lane_kind == "local" {
                                        state.local_candidate = None;
                                        state.selected = None;
                                        state.selected_model.clear();
                                    }
                                    let refused =
                                        "Launch was not accepted; no audited local selection was applied.";
                                    state.error = Some(match launch_refusal_reason(&error) {
                                        Some(reason) => format!("{refused} {reason}"),
                                        None => refused.to_owned(),
                                    });
                                }
                            }
                        }
                    }
                }
            }
        }
        if let Some(request) = fetch {
            self.fetch_transcript(request);
        }
        if let Ok(mut state) = self.state.lock() {
            if self.recovery_scope_is_active() {
                match state.transcript.drain() {
                    Some(Err(_)) => state.error = Some(TRANSCRIPT_ERROR.to_owned()),
                    Some(Ok(())) if state.error.as_deref() == Some(TRANSCRIPT_ERROR) => state.error = None,
                    _ => {}
                }
                state.waiting.drain();
                state.earlier.drain();
            }
        }
        for cell in routing_cells {
            let result = cell.lock().ok().and_then(|mut slot| slot.take());
            if let Some(result) = result {
                if let Ok(mut state) = self.state.lock() {
                    let Some(index) = state.pending_routing.iter().position(|pending| Arc::ptr_eq(&pending.cell, &cell)) else { continue; };
                    let pending = state.pending_routing.remove(index);
                    let current = pending.workspace_id == state.workspace_id && self.recovery_scope_is_active();
                    let result = if current { result } else { Err(OperatorChatRoutingFailure::SessionChanged) };
                    match result {
                        Ok(value) => match pending.outcome(value) {
                            Some(execution) => {
                                let identity = (execution.execution_id.clone(), execution.run_id.clone());
                                let conflict = state.routing_observed.keys().any(|(id, run)|
                                    id == &execution.execution_id && run != &execution.run_id);
                                let previous = state.routing_observed.get(&identity);
                                if conflict || previous.is_some_and(|previous|
                                    previous.revision == execution.revision && previous != &execution)
                                {
                                    state.routing_errors.insert(pending.action, "Conflicting execution readback; inspect the canonical execution before retrying.".to_owned());
                                } else if previous.is_some_and(|previous| previous.revision > execution.revision) {
                                    state.routing_errors.insert(pending.action, "Older execution readback ignored; the newer observed revision remains retained for this view.".to_owned());
                                } else {
                                    state.routing_observed.insert(identity, execution.clone());
                                    state.routing_results.retain(|_, previous| previous.execution_id != execution.execution_id);
                                    state.routing_results.insert(pending.action, execution);
                                    state.routing_errors.remove(&pending.action);
                                }
                            }
                            None => {
                                state.routing_errors.insert(pending.action, OperatorChatRoutingFailure::ResponseInvalid.safe_message());
                            }
                        },
                        Err(failure) => {
                            state.routing_errors.insert(pending.action, failure.safe_message());
                        }
                    }
                    // At most four pending requests plus four visible per-action readbacks retain observations.
                    state.prune_routing_observations();
                }
            }
        }
    }

    /// Hand the operator's model selection to the backend, which accepts or refuses it (F6).
    fn record_selection(
        &self,
        selection: OperatorChatLaunchSelection,
        working_dir: Option<String>,
        cell: SelectionCell,
    ) {
        if let Some(client) = &self.client {
            client.record_selection(selection, working_dir, cell);
        }
    }

    fn fetch_transcript(&self, (run_id, cell): (String, TranscriptCell)) -> bool {
        let Some(client) = self.client.as_ref().filter(|client| client.launch_recovery_scope_is_active()) else {
            return false;
        };
        if !self.state.lock().is_ok_and(|state| [&state.transcript, &state.earlier.text].into_iter()
            .any(|text| text.pending.as_ref().is_some_and(|pending| Arc::ptr_eq(pending, &cell)))) {
            return false;
        }
        client.fetch_transcript(&run_id, cell);
        true
    }

    fn ask_waiting_work(&self, ctx: &egui::Context) {
        let Some(client) = self.client.as_ref().filter(|_| self.recovery_scope_is_active()) else { return; };
        let Some(list) = &self.waiting_list else { return; };
        let read_again = self.state.lock().is_ok_and(|mut state| std::mem::take(&mut state.waiting.read_again));
        if read_again {
            list.read_waiting_work_again();
        }
        let (page, failed) = list.waiting_work();
        let (whole, expects) = {
            let Ok(mut state) = self.state.lock() else { return; };
            let waiting = &mut state.waiting;
            waiting.take_list(page, failed);
            let whole = waiting.request_whole();
            (whole, waiting.whole.is_some() || waiting.is_sending())
        };
        if let Some((item, cell)) = whole {
            client.fetch_waiting_work(item, cell);
        }
        if expects {
            ctx.request_repaint_after(Duration::from_millis(250));
        }
    }

    fn answer_waiting_work(&self, act: WaitingAct, request: serde_json::Value) -> bool {
        let Some(client) = self.client.as_ref().filter(|_| self.recovery_scope_is_active()) else { return false; };
        let cell = {
            let Ok(mut state) = self.state.lock() else { return false; };
            state.waiting.send(act, request.clone())
        };
        client.answer_waiting_work(act, request, cell);
        true
    }

    /// Reads the models of a new workspace once, and again after a failure while tries are left.
    fn load_models_by_itself(&self, ctx: &egui::Context) {
        let Some(client) = &self.client else { return; };
        let cell = {
            let Ok(mut state) = self.state.lock() else { return; };
            let Some(at) = state.load_models_at.filter(|_| !state.pending_models) else { return; };
            let wait = at.saturating_duration_since(Instant::now());
            if !wait.is_zero() {
                ctx.request_repaint_after(wait);
                return;
            }
            state.load_models_at = None;
            state.pending_models = true;
            state.models_cell.clone()
        };
        client.fetch_models(cell);
    }

    /// Reads the models again while the model of the last time is not there. The list stays usable meanwhile.
    fn read_wanted_model_again(&self, ctx: &egui::Context) {
        let Some(client) = self.client.as_ref().filter(|_| self.recovery_scope_is_active()) else { return; };
        let mut due = None;
        {
            let Ok(mut state) = self.state.lock() else { return; };
            if !state.models_are_known() {
                state.wanted_model.drop_read();
                return;
            }
            if let Some(inventory) = state.wanted_model.read_again(ctx, |cell| due = Some(cell)) {
                state.reconcile_with_refreshed_inventory(inventory);
            }
        }
        if let Some(cell) = due {
            client.fetch_models(cell);
        }
    }

    fn refresh_models(&self) {
        match &self.client {
            Some(client) => {
                let cell = {
                    let Ok(mut state) = self.state.lock() else { return; };
                    if state.pending_models { return; }
                    state.pending_models = true;
                    state.load_models_at = None;
                    state.loads_left = 0;
                    state.error = None;
                    state.wanted_model.begin_again();
                    state.models_cell.clone()
                };
                client.fetch_models(cell);
            }
            None => {
                if let Ok(mut state) = self.state.lock() {
                    state.error = Some("backend not wired (offline pane)".to_string());
                }
            }
        }
    }

    fn launch(&self) -> bool {
        let pending = {
            let Ok(mut state) = self.state.lock() else { return false; };
            if state.pending_launch || state.pending_selection.is_some() {
                return false;
            }
            let choice = state.local_candidate.clone().or_else(||
                state.selected.clone().map(|selection| (selection, state.selected_model.clone())));
            let Some((selection, display)) = choice else { return false; };
            if !state.owner_session_is_canonical_and_available()
                || !state.selection_is_ready_to_launch(&selection)
                || state.folder.trim().is_empty() || state.prompt.trim().is_empty()
            {
                state.error = Some("Choose an available profile and owner, folder and prompt.".to_owned());
                return false;
            }
            let Some(owner_session_id) = state.selected_owner_session_id.clone() else { return false; };
            let pending = PendingLaunch {
                selection, display, workspace_id: state.workspace_id.clone(),
                owner_session_id, working_dir: state.folder.clone(), prompt: state.prompt.clone(),
                cell: Arc::new(Mutex::new(None)),
                live: LiveAnswer::new(),
            };
            let launch_id = pending.live.launch_id;
            let args = (pending.selection.clone(), pending.owner_session_id.clone(),
                pending.working_dir.clone(), pending.prompt.clone(), pending.cell.clone(),
                state.previous_run().map(str::to_owned), launch_id);
            if !self.recovery_scope_is_active() {
                state.error = Some("The captured launch account is no longer active.".to_owned());
                return false;
            }
            let Ok(mut entries) = self.launch_recovery.lock() else { return false; };
            if entries.len() >= LAUNCH_RECOVERY_CAPACITY {
                state.error = Some("Launch recovery is full. Review and dismiss completed returned references in their original workspaces before launching again.".to_owned());
                return false;
            }
            let Ok(mut next_ui_key) = self.launch_recovery_ui_sequence.lock() else { return false; };
            let Some(following_ui_key) = next_ui_key.checked_add(1) else {
                state.error = Some("Launch recovery UI identity is exhausted. No new launch was dispatched.".to_owned());
                return false;
            };
            let ui_key = *next_ui_key;
            *next_ui_key = following_ui_key;
            entries.push(LaunchRecoveryEntry {
                ui_key,
                workspace_id: pending.workspace_id.clone(), cell: pending.cell.clone(), returned: None,
            });
            state.pending_launch_request = Some(pending);
            state.pending_launch = true;
            state.error = None;
            state.launch_status = None;
            args
        };
        if let Some(client) = &self.client {
            client.launch(pending.6, pending.0, &pending.1, &pending.2, &pending.3, pending.5.as_deref(), pending.4);
            return true;
        }
        if let Ok(mut state) = self.state.lock() {
            state.pending_launch = false;
            state.pending_launch_request = None;
            self.forget_launch_receipt(&pending.4);
            state.error = Some("backend not wired (offline pane)".to_owned());
        }
        false
    }

    fn routing_action(&self, action: OperatorChatRoutingAction) -> bool {
        let Some(client) = self.client.as_ref().filter(|_| self.recovery_scope_is_active()) else {
            if let Ok(mut state) = self.state.lock() {
                state.routing_errors.insert(action, OperatorChatRoutingFailure::AuthenticationRequired.safe_message());
            }
            return false;
        };
        let request = {
            let Ok(mut state) = self.state.lock() else { return false; };
            if state.pending_routing.iter().any(|pending| pending.action == action) { return false; }
            let Some(pending) = PendingRouting::from_request(action,
                state.workspace_id.clone(), state.routing_request_json.clone()) else {
                state.routing_errors.insert(action, OperatorChatRoutingFailure::RequestInvalid.safe_message());
                return false;
            };
            let request = (pending.request_json.clone(), pending.cell.clone());
            state.pending_routing.push(pending);
            state.routing_errors.remove(&action);
            request
        };
        client.routing_action(action, request.0, request.1);
        true
    }
}

fn labelled_text_edit(
    ui: &mut egui::Ui,
    egui_id: egui::Id,
    author_id: &str,
    label: &str,
    buffer: &mut String,
    multiline: bool,
    width: f32,
) {
    let mut response = if multiline {
        ui.add(
            egui::TextEdit::multiline(&mut *buffer)
                .id_source(egui_id.with(author_id))
                .desired_width(width)
                .desired_rows(3),
        )
    } else {
        ui.add(
            egui::TextEdit::singleline(&mut *buffer)
                .id_source(egui_id.with(author_id))
                .desired_width(width),
        )
    };
    crate::mcp::accesskit_text_field(ui, &mut response, buffer);
    ui.ctx().accesskit_node_builder(response.id, |node| {
        node.set_author_id(author_id.to_owned());
        node.set_label(label.to_owned());
    });
}

fn labelled_button(ui: &mut egui::Ui, author_id: &str, label: &str) -> bool {
    author_button(ui, author_id, label, egui::Button::new(label))
}

/// The one main button of a card. It ignores a repeated click: its place can be the one of another button a
/// moment before, for example of "Show the whole text".
fn main_button(ui: &mut egui::Ui, author_id: &str, label: &str) -> bool {
    let button = egui::Button::new(egui::RichText::new(label).strong()).fill(ui.visuals().selection.bg_fill);
    author_button(ui, author_id, label, button) && !crate::accessibility::is_repeated_click(ui.ctx())
}

fn author_button(ui: &mut egui::Ui, author_id: &str, label: &str, button: egui::Button<'_>) -> bool {
    let response = ui.add(button);
    response.widget_info(|| {
        egui::WidgetInfo::labeled(egui::WidgetType::Button, ui.is_enabled(), label)
    });
    ui.ctx().accesskit_node_builder(response.id, |node| {
        node.set_role(accesskit::Role::Button);
        node.add_action(accesskit::Action::Click);
        node.set_author_id(author_id.to_owned());
        node.set_label(label.to_owned());
    });
    response.clicked()
}

fn labelled_disabled_button(ui: &mut egui::Ui, author_id: &str, label: &str) {
    let response = ui.add_enabled(false, egui::Button::new(label));
    response.widget_info(|| egui::WidgetInfo::labeled(egui::WidgetType::Button, false, label));
    ui.ctx().accesskit_node_builder(response.id, |node| {
        node.set_role(accesskit::Role::Button);
        node.set_author_id(author_id.to_owned());
        node.set_label(label.to_owned());
    });
}

/// A line of text that wraps and that a test can find by its author id.
fn labelled_line(ui: &mut egui::Ui, author_id: &str, text: &str) {
    let response = ui.add(egui::Label::new(text).wrap());
    ui.ctx().accesskit_node_builder(response.id, |node| {
        node.set_author_id(author_id.to_owned());
        node.set_label(text.to_owned());
    });
}

const THINK_OPEN: &str = "<think>";
const THINK_CLOSE: &str = "</think>";

/// A model's text with what it thought set apart from what it answers.
#[derive(Debug, PartialEq, Eq)]
pub struct ModelText<'a> {
    pub thoughts: &'a str,
    pub answer: &'a str,
    /// The model has not closed its thoughts yet.
    pub thinking: bool,
}

/// `finished`: nothing more is written. A finished text that never closed its thoughts is the answer, so that a
/// model that leaves the closing tag out stays readable.
pub fn split_thinking(text: &str, finished: bool) -> ModelText<'_> {
    let plain = |answer| ModelText { thoughts: "", answer, thinking: false };
    let start = text.trim_start();
    if let Some(rest) = start.strip_prefix(THINK_OPEN) {
        return match rest.split_once(THINK_CLOSE) {
            Some((thoughts, answer)) => ModelText {
                thoughts: thoughts.trim(),
                answer: answer.trim_start(),
                thinking: false,
            },
            None if !finished => ModelText { thoughts: rest.trim(), answer: "", thinking: true },
            None => plain(rest.trim_start()),
        };
    }
    // The opening tag itself is still being written.
    if !finished && !start.is_empty() && THINK_OPEN.starts_with(start) {
        return ModelText { thoughts: "", answer: "", thinking: true };
    }
    // A chat template can write the opening tag into the question; the answer then only closes it, on its own line.
    match text.split_once(THINK_CLOSE) {
        Some((thoughts, answer)) if thoughts.ends_with('\n') && !thoughts.contains(THINK_OPEN) => {
            ModelText { thoughts: thoughts.trim(), answer: answer.trim_start(), thinking: false }
        }
        _ => plain(text),
    }
}

/// A model's text: the answer, and the thoughts before it folded away. `prefix` stands before the answer.
pub(crate) fn model_text(
    ui: &mut egui::Ui,
    author_id: &str,
    prefix: &str,
    text: &str,
    finished: bool,
    color: Option<egui::Color32>,
) {
    let parts = split_thinking(text, finished);
    let shown = |text: String| match color {
        Some(color) => egui::RichText::new(text).color(color),
        None => egui::RichText::new(text),
    };
    let line = |ui: &mut egui::Ui, author_id: String, text: String| {
        let response = ui.add(egui::Label::new(shown(text.clone())).wrap());
        ui.ctx().accesskit_node_builder(response.id, |node| {
            node.set_author_id(author_id);
            node.set_label(text);
        });
    };
    ui.vertical(|ui| {
        if parts.thinking {
            line(ui, format!("{author_id}.thinking"), "The model is thinking...".to_owned());
        }
        if !parts.thoughts.is_empty() {
            fold(ui, &format!("{author_id}.thoughts"), "Thoughts", |ui| {
                line(ui, format!("{author_id}.thoughts.text"), parts.thoughts.to_owned());
            });
        }
        if !parts.answer.is_empty() {
            line(ui, author_id.to_owned(), format!("{prefix}{}", parts.answer));
        }
    });
}

/// A closed fold with a stable author id on its header.
fn fold(ui: &mut egui::Ui, author_id: &str, title: &str, body: impl FnOnce(&mut egui::Ui)) {
    let header = egui::CollapsingHeader::new(title).id_salt(author_id).show(ui, body).header_response;
    if header.clicked() {
        crate::mcp::argus::acknowledge_action_effect(ui.ctx(), author_id);
    }
    crate::accessibility::emit_interactive_node(ui.ctx(), header.id, author_id);
}

fn transcript_row(ui: &mut egui::Ui, author_id: String, row: &TranscriptRow) {
    if matches!(row.role.as_str(), "text" | "assistant") {
        // The role stands before the answer, as for every other row.
        let parts = split_thinking(&row.text, true);
        if !parts.thoughts.is_empty() {
            let prefix = format!("[{}] ", row.role);
            model_text(ui, &author_id, &prefix, &row.text, true, None);
            return;
        }
    }
    let resp = ui.label(format!("[{}] {}", row.role, row.text));
    ui.ctx().accesskit_node_builder(resp.id, |node| {
        node.set_author_id(author_id);
        node.set_label(format!("{}: {}", row.role, row.text));
    });
}

/// A button that only changes the card.
fn card_button(ui: &mut egui::Ui, author_id: &str, label: &str) -> bool {
    let clicked = labelled_button(ui, author_id, label);
    if clicked {
        crate::mcp::argus::acknowledge_action_effect_allow_target_transition(ui.ctx(), author_id);
    }
    clicked
}

fn model_name(model: Option<&WaitingModel>) -> &str {
    model.and_then(|model| model.name.as_deref()).unwrap_or("a model that was not recorded")
}

/// How much of a text is drawn at a time, in bytes.
const TEXT_PART: usize = 20_000;

fn parts_of(text: &str) -> usize {
    text.len().div_ceil(TEXT_PART).max(1)
}

/// The text as the model wrote it, a long one in parts, with a mark for each character that the screen cannot show.
fn shown_text(ui: &mut egui::Ui, author_id: &str, text: &str, part: &mut usize) {
    let parts = parts_of(text);
    *part = (*part).min(parts - 1);
    if parts > 1 {
        ui.horizontal_wrapped(|ui| {
            ui.label(format!("Part {} of {parts}", *part + 1));
            if *part > 0 && card_button(ui, &format!("{author_id}.back"), "Part before") {
                *part -= 1;
            } else if *part + 1 < parts && card_button(ui, &format!("{author_id}.on"), "Next part") {
                *part += 1;
            }
        });
    }
    let edge = |part: usize| {
        let mut at = (part * TEXT_PART).min(text.len());
        while !text.is_char_boundary(at) {
            at -= 1;
        }
        at
    };
    let text = text[edge(*part)..edge(*part + 1)].replace(|c: char| c.is_control() && !matches!(c, '\n' | '\r' | '\t'), "\u{FFFD}");
    egui::ScrollArea::vertical().id_salt((author_id, *part)).max_height(260.0)
        .show(ui, |ui| { labelled_line(ui, author_id, &text); });
}

/// What the person sends from a card, and the button it came from.
type WaitingStep = (WaitingAct, serde_json::Value, &'static str);

/// The work that waits for an answer: what is true after the last one, and the card of one item. Other work takes the
/// place of the card only after a click, so that nobody answers work that he did not choose to see.
fn waiting_work(ui: &mut egui::Ui, waiting: &mut WaitingCards) -> Option<WaitingStep> {
    let mut step = None;
    if let Some(told) = &waiting.told {
        labelled_line(ui, WAITING_TOLD_AUTHOR_ID, told);
    }
    if let Some(note) = &waiting.note {
        labelled_line(ui, WAITING_NOTE_AUTHOR_ID, note);
    }
    if let Some(sent) = &waiting.sent {
        match (&sent.cell, sent.act) {
            (Some(_), WaitingAct::Review) => {
                ui.label(format!("{}: the validator is reviewing this work. This can take several minutes.", sent.name));
            }
            (Some(_), _) => { ui.label(format!("{}: sending your answer.", sent.name)); }
            (None, act) => if main_button(ui, WAITING_SEND_AGAIN_AUTHOR_ID, "Send again") {
                step = Some((act, sent.request.clone(), WAITING_SEND_AGAIN_AUTHOR_ID));
            },
        }
    }
    if waiting.failed {
        ui.label("Handshake could not look whether work waits for you. It tries again by itself.");
    }
    let page = waiting.page.clone();
    if let Some(page) = &page {
        if !page.unreadable.is_empty() {
            ui.label(format!("Work that cannot be read: {}. It is not known whether it still waits for an answer.", page.unreadable.len()));
        }
        if page.next.is_some() {
            ui.label("There are more old requests than Handshake looks at here.");
        }
    }
    let works = page.as_ref().map(|page| page.in_order()).unwrap_or_default();
    let open = works.iter().filter(|work| !work.lease_has_ended).count();
    if let Some(work) = waiting.shown.take() {
        let place = works.iter().position(|listed| listed.is(&work.execution_id, &work.stage_id));
        // Nothing is sent for work that was not looked at again since the last answer.
        let enabled = page.is_some() && !waiting.read_again && !waiting.is_sending();
        let mut next = None;
        let card = ui.push_id((&work.execution_id, &work.stage_id), |ui| {
            egui::Frame::group(ui.style()).show(ui, |ui| {
                // Above the texts, so that a second click never meets a button of the next card.
                if works.iter().any(|listed| !listed.is(&work.execution_id, &work.stage_id)) {
                    ui.horizontal_wrapped(|ui| {
                        if let Some(place) = place {
                            ui.label(if work.lease_has_ended {
                                format!("Stopped: {} of {}", (place + 1).saturating_sub(open), works.len() - open)
                            } else {
                                format!("Waiting: {} of {open}", place + 1)
                            });
                        }
                        if card_button(ui, WAITING_NEXT_AUTHOR_ID, "Next") {
                            next = works.get(place.map_or(0, |place| (place + 1) % works.len())).map(|work| (*work).clone());
                        }
                    });
                }
                if let Some(sent) = waiting_card(ui, &work, waiting, enabled) {
                    step = Some(sent);
                }
            });
        });
        match waiting.scroll {
            Some(since) if since.elapsed() < Duration::from_millis(500) => {
                card.response.scroll_to_me(Some(egui::Align::TOP));
            }
            _ => waiting.scroll = None,
        }
        waiting.shown = Some(work);
        if let Some(next) = next {
            waiting.show(next);
        }
    } else if !works.is_empty() {
        let changed = waiting.changed.as_ref()
            .and_then(|changed| works.iter().find(|work| work.is(&changed.0, &changed.1)));
        let label = if changed.is_some() { "Show the changed work" } else { "Show the next work" };
        let next = changed.or(works.first()).map(|work| (*work).clone());
        ui.horizontal_wrapped(|ui| {
            if card_button(ui, WAITING_SHOW_NEXT_AUTHOR_ID, label) {
                if let Some(next) = next {
                    waiting.show(next);
                }
            }
            ui.label(match open {
                0 => "Only stopped work is left.".to_owned(),
                1 => "1 more is waiting.".to_owned(),
                many => format!("{many} more are waiting."),
            });
        });
    }
    let nothing_open = page.as_ref().is_some_and(|page| page.is_complete()) && open == 0;
    if nothing_open && !waiting.failed && !waiting.is_sending() && waiting.shown.as_ref().map_or(true, |work| work.lease_has_ended) {
        labelled_line(ui, WAITING_AUTHOR_ID, "Nothing waits for you.");
    }
    step
}

fn waiting_card(ui: &mut egui::Ui, work: &WaitingWork, waiting: &mut WaitingCards, enabled: bool) -> Option<WaitingStep> {
    let mut step = None;
    let for_validator = work.is_for_validator();
    if work.lease_has_ended {
        ui.strong("Stopped, cannot go on here");
        let answered = if for_validator { "reviewed" } else { "approved" };
        labelled_line(ui, WAITING_STOPPED_AUTHOR_ID, &format!("Handshake was restarted or interrupted, so this work can no \
            longer be {answered}. You can still read and copy it. End it, and ask again to get new work."));
    } else if for_validator {
        labelled_line(ui, WAITING_AUTHOR_ID, "This work waits for the separate validator, not for you.");
    } else {
        labelled_line(ui, WAITING_AUTHOR_ID, "This work waits for your approval.");
    }
    ui.label(format!("Made by {}.", model_name(work.model.as_ref())));
    ui.strong("What was asked");
    match &work.request.text {
        Some(text) => shown_text(ui, "operator-chat.waiting.request", text, &mut waiting.parts[0]),
        None => { ui.label("This could not be read."); }
    }
    if work.request.shortened {
        ui.label("Only the beginning is shown.");
    }
    ui.strong("The work");
    match &work.work.text {
        Some(text) => shown_text(ui, WAITING_TEXT_AUTHOR_ID, text, &mut waiting.parts[1]),
        None => { ui.label("The work could not be read."); }
    }
    let is_loading = waiting.whole.as_ref().is_some_and(|(item, _)| work.is(&item.0, &item.1));
    if is_loading {
        ui.label("Loading the whole text...");
    } else if work.work.can_be_shown_whole() {
        ui.label("Only the beginning is shown.");
        if card_button(ui, WAITING_WHOLE_AUTHOR_ID, "Show the whole text") {
            waiting.whole = Some(((work.execution_id.clone(), work.stage_id.clone()), None));
            ui.ctx().request_repaint();
        }
    } else if work.work.shortened {
        ui.label("Only the beginning is shown, because the work is too long.");
    }
    let approval = work.approval();
    ui.add_enabled_ui(enabled, |ui| {
        if waiting.refusing {
            ui.label("End this run? It cannot go on afterwards. The work stays stored, but you can no longer read it here.");
            copy_line(ui, work);
            if card_button(ui, WAITING_REFUSE_BACK_AUTHOR_ID, "Go back") {
                waiting.refusing = false;
            }
            if labelled_button(ui, WAITING_REFUSE_CONFIRM_AUTHOR_ID, "End the run")
                && !crate::accessibility::is_repeated_click(ui.ctx())
            {
                let reason = if for_validator || work.lease_has_ended { "ended in Operator Chat" } else { "refused in Operator Chat" };
                step = Some((WaitingAct::Refuse, serde_json::json!({
                    "execution_id": work.execution_id, "reason": reason,
                }), WAITING_REFUSE_CONFIRM_AUTHOR_ID));
            }
            return;
        }
        if work.lease_has_ended {
            copy_line(ui, work);
        } else if for_validator {
            let unfinished = waiting.reviews.iter()
                .find(|review| review["execution_id"] == work.execution_id && review["stage_id"] == work.stage_id);
            step = validator_part(ui, work, &mut waiting.criteria, unfinished);
        } else if approval.is_some() {
            ui.label("If you approve, this work becomes the result of this step of the run.");
        } else if work.work.can_be_shown_whole() {
            ui.label("To approve this work, show the whole text first.");
        } else {
            ui.label("The whole work cannot be shown, so it cannot be approved here. You can end the run.");
        }
        ui.horizontal_wrapped(|ui| {
            if let Some(approval) = approval {
                if main_button(ui, WAITING_APPROVE_AUTHOR_ID, "Approve") {
                    step = Some((WaitingAct::Approve, approval, WAITING_APPROVE_AUTHOR_ID));
                }
                let parts = work.work.text.as_deref().map_or(1, parts_of);
                if parts > 1 {
                    ui.label(format!("You are looking at part {} of {parts}. Your approval counts for all parts.", waiting.parts[1] + 1));
                }
            }
            let refuse = match (work.lease_has_ended, for_validator) {
                (true, _) => "End this",
                (false, true) => "End this run",
                (false, false) => "Refuse and end this run",
            };
            if labelled_button(ui, WAITING_REFUSE_AUTHOR_ID, refuse)
                && !crate::accessibility::is_repeated_click(ui.ctx())
            {
                crate::mcp::argus::acknowledge_action_effect_allow_target_transition(ui.ctx(), WAITING_REFUSE_AUTHOR_ID);
                waiting.refusing = true;
            }
        });
    });
    step
}

/// Before the end of a run, because its text cannot be read here afterwards.
fn copy_line(ui: &mut egui::Ui, work: &WaitingWork) {
    let Some(text) = &work.work.text else { return; };
    ui.horizontal_wrapped(|ui| {
        ui.label("Copy the text first if you need it.");
        let label = if work.work.shortened { "Copy the shown beginning" } else { "Copy the text" };
        if card_button(ui, WAITING_COPY_AUTHOR_ID, label) {
            ui.ctx().copy_text(text.clone());
        }
    });
}

/// Who reviews the work, and the start of the review.
fn validator_part(
    ui: &mut egui::Ui,
    work: &WaitingWork,
    criteria: &mut String,
    unfinished: Option<&serde_json::Value>,
) -> Option<WaitingStep> {
    if let Some(review) = unfinished {
        ui.label("It is not known how the last review of this work ended.");
        return main_button(ui, WAITING_SEND_AGAIN_AUTHOR_ID, "Send again")
            .then(|| (WaitingAct::Review, review.clone(), WAITING_SEND_AGAIN_AUTHOR_ID));
    }
    let Some(validator) = &work.validator else {
        ui.label("No validator is there for this work, and none can be chosen for it any more. You can only end the run.");
        return None;
    };
    if validator.state == "ended" {
        ui.label("The validator of this work has ended. You can only end the run.");
        return None;
    }
    ui.label(format!("Validator: {}.", model_name(validator.model.as_ref())));
    if validator.state != "ready" {
        ui.label("The validator is working now.");
        return None;
    }
    ui.label("If the validator does not accept the work, the run ends.");
    ui.label("What is to be checked, one point in each line, at most 128");
    let id = ui.id();
    labelled_text_edit(ui, id, WAITING_CRITERIA_AUTHOR_ID, "What is to be checked", criteria, true, 480.0);
    let points = criteria.lines().map(str::trim).filter(|point| !point.is_empty()).collect::<Vec<_>>();
    if points.is_empty() || points.len() > 128 {
        labelled_disabled_button(ui, WAITING_REVIEW_AUTHOR_ID, "Start the review");
        return None;
    }
    main_button(ui, WAITING_REVIEW_AUTHOR_ID, "Start the review").then(|| (WaitingAct::Review, serde_json::json!({
        "execution_id": work.execution_id, "stage_id": work.stage_id,
        "designation_ref": validator.designation_ref,
        "operation_id": uuid::Uuid::now_v7().to_string(), "criteria": points,
    }), WAITING_REVIEW_AUTHOR_ID))
}

/// What the person asked for in the fold of the earlier work.
enum EarlierAction {
    Refresh,
    More,
    Read(String),
}

fn earlier_work(ui: &mut egui::Ui, earlier: &EarlierWork) -> Option<EarlierAction> {
    let mut action = None;
    if earlier.failed {
        ui.label("The earlier chats could not be loaded. Press \"Refresh\" to ask again.");
    } else if earlier.pending.is_some() {
        ui.label("Loading...");
    }
    if earlier.pending.is_none() && labelled_button(ui, EARLIER_REFRESH_AUTHOR_ID, "Refresh") {
        action = Some(EarlierAction::Refresh);
    }
    let Some(page) = &earlier.page else {
        // Opened for the first time.
        return action.or((earlier.pending.is_none() && !earlier.failed).then_some(EarlierAction::Refresh));
    };
    ui.add(egui::Label::new(page.told()).wrap());
    let reading = earlier.text.current.map(|index| &earlier.text.runs[index]);
    for (run_id, line) in page.lines() {
        ui.horizontal_wrapped(|ui| {
            ui.label(line);
            if let Some(run_id) = run_id {
                if labelled_button(ui, &earlier_read_author_id(run_id), "Read") {
                    action = Some(EarlierAction::Read(run_id.to_owned()));
                }
            }
        });
        let Some(reading) = reading.filter(|reading| Some(reading.run_id.as_str()) == run_id) else { continue };
        ui.indent("operator-chat-earlier-text", |ui| {
            if earlier.text.pending.is_some() {
                ui.label("Loading...");
            } else if earlier.text_failed {
                ui.label("This chat could not be loaded. Press \"Read\" to ask again.");
            } else if reading.rows.is_empty() {
                ui.label("No text of this chat is stored.");
            }
            for (index, row) in reading.rows.iter().enumerate() {
                transcript_row(ui, format!("operator-chat.earlier.text.{index}"), row);
            }
        });
    }
    if page.next != EarlierNext::default() && earlier.pending.is_none()
        && labelled_button(ui, EARLIER_MORE_AUTHOR_ID, "Show more")
    {
        action = Some(EarlierAction::More);
    }
    action
}

impl PaneFactory for OperatorChatLaunchPaneFactory {
    fn pane_type(&self) -> PaneType {
        PaneType::OperatorChatLaunch
    }

    fn render(&self, ui: &mut egui::Ui, ctx: &PaneRenderContext) {
        if let Ok(mut state) = self.state.lock() {
            if state.workspace_id != ctx.record.project_id
                || (self.client.is_some() && !self.recovery_scope_is_active())
            {
                // A card that was wanted before the pane was ever on the screen stays wanted.
                let wanted = state.waiting.wanted.take().filter(|_| state.workspace_id.is_empty());
                let loads = self.loads_by_itself && self.recovery_scope_is_active()
                    && !ctx.record.project_id.is_empty();
                *state = OperatorChatUiState {
                    workspace_id: ctx.record.project_id.clone(),
                    waiting: WaitingCards { read_again: wanted.is_some(), wanted, ..Default::default() },
                    load_models_at: loads.then(Instant::now),
                    loads_left: if loads { LOADS_BY_ITSELF } else { 0 },
                    ..Default::default()
                };
            }
        }
        self.drain_cells();
        self.load_models_by_itself(ui.ctx());
        // A capture pass has a memory of its own, without what the person chose.
        let keeps_choices = !crate::accessibility::is_capture_context(ui.ctx());
        if keeps_choices {
            self.read_wanted_model_again(ui.ctx());
        }
        self.ask_waiting_work(ui.ctx());
        if self.state.lock().is_ok_and(|state| state.waits_for_an_answer()) {
            ui.ctx().request_repaint_after(Duration::from_millis(250));
        }

        let surface_id = ctx.egui_id.with("operator-chat-surface");
        ui.ctx().accesskit_node_builder(surface_id, |node| {
            node.set_role(accesskit::Role::Group);
            node.set_author_id(SURFACE_AUTHOR_ID.to_owned());
            node.set_label("Operator Chat / Launch".to_owned());
        });

        let mut do_refresh = false;
        let mut refresh_transcript = None;
        let mut do_launch = false;
        let mut routing_action = None;
        let mut waiting_step = None;
        let mut earlier_action = None;
        let mut select_model: Option<(OperatorChatLaunchSelection, String)> = None;
        let mut local_click_author: Option<String> = None;
        let mut selection_click_author: Option<String> = None;
        let mut make_profile: Option<ProfileOffer> = None;
        let mut made_request = None;
        let mut select_session: Option<String> = None;
        let mut audit_selection: Option<(OperatorChatLaunchSelection, Option<String>, SelectionCell)> = None;

        let Ok(mut state) = self.state.lock() else {
            ui.label("Operator chat state unavailable");
            return;
        };

        // The model and the folder of the last time; what is no longer there is not chosen, and that is said.
        if keeps_choices {
            let state = &mut *state;
            let stored = crate::person_view::chat(ui.ctx(), KEPT_CHAT);
            if stored != state.kept && !state.pending_launch {
                if !stored.folder.is_empty() {
                    state.folder = stored.folder.clone();
                }
                state.wanted_model = WantedModel::new(crate::person_view::chat_model(&stored));
                state.saved_model = state.wanted_model.selection().cloned();
                state.kept = stored;
            }
            if state.models_are_known() {
                if state.local_candidate.is_some() || state.selected.is_some() || state.pending_selection.is_some() {
                    state.wanted_model = WantedModel::default();
                }
                let listed = state.wanted_model.selection()
                    .is_some_and(|chosen| state.selection_is_canonical_and_available(chosen));
                select_model = state.wanted_model.find(ui.ctx(), &state.inventory, listed, &mut state.error);
            }
        }
        let remembered = select_model.as_ref().map(|(selection, _)| selection.clone());

        let previous_owner = state.selected_owner_session_id.clone();
        let previous_folder = state.folder.clone();
        let previous_prompt = state.prompt.clone();
        egui::ScrollArea::vertical().id_salt(ctx.egui_id.with("operator-chat-scroll")).auto_shrink([false, false]).show(ui, |ui| {
            ui.heading("Operator Chat / Launch");
            if self.waiting_list.is_some() && self.recovery_scope_is_active() {
                waiting_step = waiting_work(ui, &mut state.waiting);
                ui.separator();
            }

            ui.label("Governed owner session");
            for row in &state.inventory.sessions {
                let author = session_selection_author_id(&row.session_id);
                let (available, status) = state.session_state(row);
                let label = format!("SESSION  {}  [{}]", row.label, status);
                if available && !state.pending_launch && labelled_button(ui, &author, &label) {
                    // Applied effect: the owner session is selected below (unconditional). Ack so an
                    // out-of-process argus.click on this row resolves Applied.
                    crate::mcp::argus::acknowledge_action_effect(ui.ctx(), &author);
                    select_session = Some(row.session_id.clone());
                } else if !available || state.pending_launch {
                    labelled_disabled_button(ui, &author, &label);
                }
            }

            if state.profile_inventory_stale {
                if !state.pending_models {
                    ui.label("Engine profiles changed. Refresh models before another local launch.");
                }
            }
            // Model picker: a local row is a candidate until ordinary launch succeeds.
            ui.horizontal_wrapped(|ui| {
                ui.label("Model");
                labelled_text_edit(
                    ui,
                    ctx.egui_id,
                    MODEL_PICKER_AUTHOR_ID,
                    "Selected model",
                    &mut state.selected_model,
                    false,
                    260.0,
                );
                if labelled_button(ui, REFRESH_MODELS_AUTHOR_ID, "Refresh models") {
                    crate::mcp::argus::acknowledge_action_effect(
                        ui.ctx(),
                        REFRESH_MODELS_AUTHOR_ID,
                    );
                    do_refresh = true;
                }
            });
            if state.pending_models {
                ui.label("Enumerating models...");
            }
            for offer in profile_offers(&state.inventory) {
                let free = !state.pending_models && !state.pending_launch && state.making_profile.is_none();
                if free && labelled_button(ui, &offer.author_id, &offer.label) {
                    make_profile = Some(offer);
                } else if !free {
                    labelled_disabled_button(ui, &offer.author_id, &offer.label);
                }
            }
            if state.making_profile.is_some() {
                ui.label("Making the engine profile...");
            }
            for reason in models_that_cannot_have_a_profile(&state.inventory) {
                ui.add(egui::Label::new(reason).wrap());
            }
            // The lines above speak for a model that is loaded and has no profile.
            for row in state.inventory.local.iter()
                .filter(|row| row.standard_engine_profile.is_none() && row.no_engine_profile_reason.is_none())
            {
                let author = row.engine_profile.as_ref().map(profile_selection_author_id)
                    .unwrap_or_else(|| model_selection_author_id("local", None, &row.model_id));
                let row_ready = !state.profile_inventory_stale && row.ready && row.engine_profile.is_some();
                let status = if state.profile_inventory_stale {
                    if state.pending_models { "refreshing" } else { "refresh required" }
                } else if row_ready {
                    "ready"
                } else {
                    "runtime not ready"
                };
                let active = !state.profile_inventory_stale && row.engine_profile.as_ref().is_some_and(|snapshot|
                    state.inventory.active_engine_profile.as_ref().is_some_and(|active|
                        active.profile_id == snapshot.profile.id
                        && active.revision == snapshot.profile.revision
                        && active.fingerprint == snapshot.fingerprint));
                let name = local_model_label(&row.display_name,
                    row.engine_profile.as_ref().map(|snapshot| snapshot.profile.id.as_str()));
                let label = format!("{name}  [{status}]{}", if active { " [active]" } else { "" });
                if row_ready && !state.pending_launch && labelled_button(ui, &author, &label) {
                    if let Some(profile) = row.engine_profile.clone() {
                        select_model = Some((
                            OperatorChatLaunchSelection::local(profile),
                            name,
                        ));
                        local_click_author = Some(author);
                    }
                } else if !row_ready || state.pending_launch {
                    labelled_disabled_button(ui, &author, &label);
                }
            }
            let selection_busy = state.pending_launch || state.pending_selection.is_some();
            for row in &state.inventory.cloud_byok {
                let author =
                    model_selection_author_id("cloud", Some(&row.provider), &row.model_id);
                let (available, status) = byok_row_state(row);
                let label = format!("CLOUD  {}  [{}]", row.label, status);
                if !available || selection_busy {
                    labelled_disabled_button(ui, &author, &label);
                } else if labelled_button(ui, &author, &label) {
                    selection_click_author = Some(author);
                    select_model = Some((
                        OperatorChatLaunchSelection::cloud(
                            row.model_id.clone(),
                            row.provider.clone(),
                        ),
                        format!("{} / {}", row.provider, row.model_id),
                    ));
                }
            }
            for row in &state.inventory.cloud_cli_bridge {
                let author = model_selection_author_id("cli", Some(&row.provider), &row.model_id);
                let (available, status) = cli_row_state(row);
                let label = format!("CLI  {}  [{}]", row.label, status);
                if !available || selection_busy {
                    labelled_disabled_button(ui, &author, &label);
                } else if labelled_button(ui, &author, &label) {
                    selection_click_author = Some(author);
                    select_model = Some((
                        OperatorChatLaunchSelection::cli(
                            row.model_id.clone(),
                            row.provider.clone(),
                        ),
                        format!("{} / {}", row.provider, row.model_id),
                    ));
                }
            }
            for row in &state.inventory.subagents {
                let author = model_selection_author_id("subagent", Some(&row.role), &row.model_id);
                let (available, status) = subagent_row_state(row);
                let label = format!("SUBAGENT  {}  [{}]", row.label, status);
                if !available || selection_busy {
                    labelled_disabled_button(ui, &author, &label);
                } else if labelled_button(ui, &author, &label) {
                    selection_click_author = Some(author);
                    select_model = Some((
                        OperatorChatLaunchSelection::subagent(row.model_id.clone()),
                        format!("{} / {}", row.role, row.model_id),
                    ));
                }
            }

            if !state.inventory.inventory_source.is_empty() && !state.pending_models
                && usable_models(&state.inventory).is_empty() && profile_offers(&state.inventory).is_empty()
            {
                labelled_line(ui, NO_MODEL_AUTHOR_ID, NO_MODEL_HINT);
            }

            // Keep the complete ordinary request immutable while awaiting its result.
            ui.add_enabled_ui(!state.pending_launch, |ui| {
            // Focus-safe folder/worktree injection; this is an ordinary text
            // field and never invokes a native foreground picker.
            let empty = state.folder.is_empty();
            ui.horizontal_wrapped(|ui| {
                ui.label("Folder / worktree");
                // The field leaves room for the button beside it.
                let width = if empty { (ui.available_width() - CHOOSE_FOLDER_WIDTH).clamp(80.0, 360.0) } else { 360.0 };
                labelled_text_edit(
                    ui,
                    ctx.egui_id,
                    WORKTREE_SELECTION_AUTHOR_ID,
                    "Working directory",
                    &mut state.folder,
                    false,
                    width,
                );
                if empty && labelled_button(ui, CHOOSE_FOLDER_AUTHOR_ID, "Choose folder") {
                    crate::mcp::argus::acknowledge_action_effect_allow_target_transition(ui.ctx(), CHOOSE_FOLDER_AUTHOR_ID);
                    state.folder_offer.choose();
                    ui.ctx().request_repaint();
                }
            });
            if empty {
                ui.label(FOLDER_PURPOSE);
            }

            let state = &mut *state;
            if state.folder_check.is_missing(&state.folder) {
                labelled_line(ui, FOLDER_MISSING_AUTHOR_ID, "This folder does not exist on this computer.");
            }

            // Prompt input.
            ui.label("Prompt");
            labelled_text_edit(
                ui,
                ctx.egui_id,
                PROMPT_INPUT_AUTHOR_ID,
                "Operator prompt",
                &mut state.prompt,
                true,
                480.0,
            );

            });
            // Launch.
            let missing = state.missing_for_launch();
            let recording = state.pending_selection.is_some() || state.pending_launch;
            ui.horizontal_wrapped(|ui| {
                ui.add_enabled_ui(missing.is_empty() && !recording, |ui| {
                    if labelled_button(ui, LAUNCH_AUTHOR_ID, "Launch session") {
                        do_launch = true;
                    }
                });
                if let (Some(client), Some(pending)) = (&self.client, &mut state.pending_launch_request) {
                    pending.live.follow(client.as_ref());
                    ui.ctx().request_repaint_after(Duration::from_millis(250));
                    if pending.live.is_stopping() {
                        labelled_disabled_button(ui, STOP_AUTHOR_ID, "Stopping...");
                    } else if labelled_button(ui, STOP_AUTHOR_ID, "Stop") {
                        pending.live.stop(client.as_ref());
                        crate::mcp::argus::acknowledge_action_effect_allow_target_transition(ui.ctx(), STOP_AUTHOR_ID);
                    }
                }
                if !missing.is_empty() && !recording {
                    let load = if state.pending_models || state.load_models_at.is_some() {
                        " The sessions and models are being read."
                    } else if state.inventory.inventory_source.is_empty() {
                        " Press \"Refresh models\" to see the sessions and models."
                    } else {
                        ""
                    };
                    labelled_line(ui, LAUNCH_MISSING_AUTHOR_ID, &format!("Still missing: {}.{load}", missing.join(", ")));
                }
            });
            let subagent = state.selected.as_ref().is_some_and(|selection| selection.lane_kind == "subagent");
            if self.recovery_scope_is_active() && !recording && !subagent {
                ui.horizontal_wrapped(|ui| {
                    if state.previous_run().is_none() {
                        labelled_line(ui, CONTINUES_AUTHOR_ID, BEGINS_NEW_CHAT);
                    } else {
                        labelled_line(ui, CONTINUES_AUTHOR_ID, CONTINUES_CHAT);
                        if labelled_button(ui, NEW_CHAT_AUTHOR_ID, "New chat") {
                            state.continues = None;
                            crate::mcp::argus::acknowledge_action_effect_allow_target_transition(
                                ui.ctx(), NEW_CHAT_AUTHOR_ID,
                            );
                        }
                    }
                });
            }
            if state.pending_launch {
                ui.label("Launching and recording the selection audit...");
            }
            if let Some(pending) = state.pending_launch_request.as_ref().filter(|pending| !pending.live.text().is_empty()) {
                model_text(ui, WRITTEN_AUTHOR_ID, "", pending.live.text(), false, None);
            }
            if state.pending_selection.is_some() {
                ui.label("Accepting the selection...");
            }
            if self.recovery_scope_is_active() {
                if let Ok(mut entries) = self.launch_recovery.lock() {
                    entries.retain(|entry| {
                        if entry.workspace_id != state.workspace_id { return true; }
                        let Some(returned) = entry.returned.as_ref() else { return true; };
                        ui.label(format!("Unaccepted launch response: run {} lane {} (instance {}). Selection was not activated; execution was not cancelled.",
                            returned.run_id, returned.lane_id, returned.instance_id));
                        let author = format!("operator-chat.launch-recovery.dismiss.{}", entry.ui_key);
                        !labelled_button(ui, &author, "Dismiss returned launch references")
                    });
                }
            }
            if let Some(status) = state.launch_status.clone() {
                let resp = ui.label(status.clone());
                ui.ctx().accesskit_node_builder(resp.id, |node| {
                    node.set_author_id(LAUNCH_STATUS_AUTHOR_ID.to_owned());
                    node.set_label(status);
                });
            }
            if let Some(error) = state.error.clone() {
                let resp = ui.colored_label(ui.visuals().error_fg_color, &error);
                ui.ctx().accesskit_node_builder(resp.id, |node| {
                    node.set_author_id(ERROR_AUTHOR_ID.to_owned());
                    node.set_label(error);
                });
            }

            ui.separator();
            let scope_active = self.recovery_scope_is_active();
            fold(ui, DETAILS_AUTHOR_ID, "Details", |ui| {
                ui.label(format!(
                    "Inventory authority: {}",
                    if state.inventory.inventory_source == "operator_chat_backend" {
                        "operator_chat_backend"
                    } else {
                        "not loaded"
                    }
                ));
                if state.local_candidate.is_some() && !state.pending_launch && !state.profile_inventory_stale {
                    ui.label("Pending profile. Complete owner, folder and prompt, then launch.");
                }
                if let Some(active) = state.inventory.active_engine_profile.as_ref()
                    .filter(|_| !state.profile_inventory_stale)
                {
                    ui.label(format!(
                        "Workspace active profile: {} / revision {}",
                        active.profile_id, active.revision,
                    ));
                }
                for row in &state.inventory.local {
                    let detail = row.engine_profile.as_ref().map(|snapshot| format!(
                        "{} / revision {} / {:?} / {:?} / {}",
                        snapshot.profile.id, snapshot.profile.revision,
                        snapshot.profile.engine, snapshot.profile.device,
                        snapshot.profile.preset.name,
                    )).unwrap_or_else(|| row.runtime_binding.clone());
                    ui.label(format!("{}: {detail}", row.display_name));
                }
                ui.label("Persisted routing lifecycle request (JSON)");
                labelled_text_edit(
                    ui,
                    ctx.egui_id,
                    ROUTING_REQUEST_AUTHOR_ID,
                    "Canonical routing lifecycle request",
                    &mut state.routing_request_json,
                    true,
                    480.0,
                );
                ui.horizontal_wrapped(|ui| {
                    for (action, author) in [
                        (OperatorChatRoutingAction::Lifecycle, ROUTING_LIFECYCLE_AUTHOR_ID),
                        (OperatorChatRoutingAction::Recover, ROUTING_RECOVER_AUTHOR_ID),
                        (OperatorChatRoutingAction::Cancel, ROUTING_CANCEL_AUTHOR_ID),
                        (OperatorChatRoutingAction::Authority, ROUTING_AUTHORITY_AUTHOR_ID),
                    ] {
                        if scope_active && !state.pending_routing.iter().any(|pending| pending.action == action) {
                            if labelled_button(ui, author, action.label()) {
                                routing_action = Some((action, author));
                            }
                        } else {
                            labelled_disabled_button(ui, author, action.label());
                        }
                    }
                });
                let mut observations = Vec::new();
                if !scope_active {
                    observations.push("Routing unavailable: active authenticated backend required.".to_owned());
                }
                for pending in &state.pending_routing {
                    observations.push(format!("{} pending for execution {}; outcome unconfirmed.",
                        pending.action.label(), pending.execution_id));
                }
                for (action, execution) in &state.routing_results {
                    observations.push(format!(
                        "{} last readback: {} for execution {} / run {}, revision {}. EventLedger {} (sequence {}).",
                        action.label(), execution.status.label(), execution.execution_id, execution.run_id,
                        execution.revision, execution.event_ledger_event_id, execution.event_ledger_seq));
                }
                for (action, error) in &state.routing_errors {
                    observations.push(format!("{}: {error}", action.label()));
                }
                if let Some(code) = &state.waiting.code {
                    observations.push(format!("Last answer to waiting work was refused: {code}."));
                }
                if !observations.is_empty() {
                    observations.push("Execution readback does not establish process shutdown or drain.".to_owned());
                    let status = observations.join("\n");
                    let response = ui.label(&status);
                    ui.ctx().accesskit_node_builder(response.id, |node| {
                        node.set_author_id(ROUTING_STATUS_AUTHOR_ID.to_owned());
                        node.set_label(status);
                    });
                }
            });
            if scope_active {
                fold(ui, EARLIER_AUTHOR_ID, "Earlier chats and runs", |ui| earlier_action = earlier_work(ui, &state.earlier));
            }

            // Transcript.
            ui.separator();
            let transcript_id = ctx.egui_id.with("operator-chat-transcript");
            ui.ctx().accesskit_node_builder(transcript_id, |node| {
                node.set_role(accesskit::Role::Group);
                node.set_author_id(TRANSCRIPT_AUTHOR_ID.to_owned());
                node.set_label("Transcript".to_owned());
            });
            ui.horizontal_wrapped(|ui| {
                ui.label("Transcript");
                let ready = scope_active && state.transcript.current.is_some() && state.transcript.pending.is_none();
                ui.add_enabled_ui(ready, |ui| {
                    if labelled_button(ui, REFRESH_TRANSCRIPT_AUTHOR_ID, "Refresh transcript") {
                        refresh_transcript = state.transcript.request();
                    }
                });
            });
            if state.transcript.current.is_none() {
                ui.label("No captured turns yet. Launch a session to capture the conversation, thought, and tool calls.");
            } else if state.transcript.rows().next().is_none() {
                ui.label("No captured turns yet.");
            }
            for (index, row) in state.transcript.rows().enumerate() {
                transcript_row(ui, transcript_row_author_id_for(index, row.message_id.as_deref()), row);
            }
        });

        if let Some(session_id) = select_session {
            state.selected_owner_session_id = Some(session_id);
        }
        if previous_owner != state.selected_owner_session_id
            || previous_folder != state.folder || previous_prompt != state.prompt
        {
            if let Some(dropped) = state.pending_selection.take().filter(|pending| pending.remembered) {
                state.wanted_model = WantedModel::new(Some((dropped.selection, dropped.display)));
                ui.ctx().request_repaint();
            }
        }
        if let Some((selection, display)) = select_model {
            if !state.pending_launch && selection.lane_kind == "local" {
                state.choose_local(selection, display);
                if let Some(author) = local_click_author {
                    crate::mcp::argus::acknowledge_action_effect(ui.ctx(), &author);
                }
            } else if !state.pending_launch && state.pending_selection.is_none() {
                state.wanted_model = WantedModel::default();
                state.choose_profile = None;
                state.selected = None;
                state.selected_model.clear();
                state.local_candidate = None;
                let cell = Arc::new(Mutex::new(None));
                let working_dir = (!state.folder.trim().is_empty()).then(|| state.folder.clone());
                audit_selection = Some((selection.clone(), working_dir, cell.clone()));
                state.pending_selection = Some(PendingSelection {
                    remembered: remembered.as_ref() == Some(&selection), selection, display, workspace_id: state.workspace_id.clone(),
                    owner_session_id: state.selected_owner_session_id.clone(),
                    working_dir: state.folder.clone(), prompt: state.prompt.clone(), cell,
                });
                state.error = None;
            }
        }
        if keeps_choices {
            let state = &mut *state;
            if previous_folder != state.folder {
                state.kept = crate::person_view::keep_chat_folder(ui.ctx(), KEPT_CHAT, &state.folder);
            }
            let chosen = state.local_candidate.as_ref().map(|(selection, label)| (selection, label))
                .or_else(|| state.selected.as_ref().map(|selection| (selection, &state.selected_model)));
            if let Some((selection, label)) =
                chosen.filter(|(selection, _)| state.saved_model.as_ref() != Some(*selection))
            {
                state.kept = crate::person_view::keep_chat_model(ui.ctx(), KEPT_CHAT, selection, label);
                state.saved_model = Some(selection.clone());
            }
        }
        if let Some(offer) = make_profile {
            let cell = MadeProfileCell::default();
            state.making_profile = Some((offer.profile.clone(), cell.clone()));
            state.error = None;
            made_request = Some((offer, state.workspace_id.clone(), cell));
        }
        let earlier = &mut state.earlier;
        let (earlier_request, earlier_text, earlier_author) = match earlier_action {
            Some(EarlierAction::Refresh) => (earlier.request(false), None, EARLIER_REFRESH_AUTHOR_ID.to_owned()),
            Some(EarlierAction::More) => (earlier.request(true), None, EARLIER_MORE_AUTHOR_ID.to_owned()),
            Some(EarlierAction::Read(run_id)) => {
                let author = earlier_read_author_id(&run_id);
                (None, earlier.read(run_id), author)
            }
            None => (None, None, String::new()),
        };
        drop(state);

        if let (Some((offer, workspace, cell)), Some(client)) = (made_request, &self.client) {
            client.make_engine_profile(&workspace, offer.profile, cell);
            crate::mcp::argus::acknowledge_action_effect_allow_target_transition(ui.ctx(), &offer.author_id);
        }
        if let Some((act, request, author)) = waiting_step {
            if self.answer_waiting_work(act, request) {
                crate::mcp::argus::acknowledge_action_effect_allow_target_transition(ui.ctx(), author);
            }
        }
        if let (Some((before, cell)), Some(client)) = (earlier_request, &self.client) {
            client.fetch_earlier_work(before, cell);
            crate::mcp::argus::acknowledge_action_effect_allow_target_transition(ui.ctx(), &earlier_author);
        }
        if let Some(request) = earlier_text {
            if self.fetch_transcript(request) {
                crate::mcp::argus::acknowledge_action_effect(ui.ctx(), &earlier_author);
            }
        }
        if audit_selection.is_some() || do_refresh || do_launch || refresh_transcript.is_some() {
            ui.ctx().request_repaint_after(Duration::from_millis(50));
        }
        if let Some((selection, working_dir, cell)) = audit_selection {
            self.record_selection(selection, working_dir, cell);
            // Only a backend records the choice. The clicked row is then drawn disabled until the answer is in.
            if let (Some(_), Some(author)) = (&self.client, selection_click_author) {
                crate::mcp::argus::acknowledge_action_effect_allow_target_transition(ui.ctx(), &author);
            }
        }
        if do_refresh {
            self.refresh_models();
        }
        if let Some(request) = refresh_transcript {
            if self.fetch_transcript(request) {
                crate::mcp::argus::acknowledge_action_effect_allow_target_transition(ui.ctx(), REFRESH_TRANSCRIPT_AUTHOR_ID);
            }
        }
        if do_launch && self.launch() {
            crate::mcp::argus::acknowledge_action_effect_allow_target_transition(ui.ctx(), LAUNCH_AUTHOR_ID);
        }
        if let Some((action, author)) = routing_action {
            if self.routing_action(action) {
                crate::mcp::argus::acknowledge_action_effect_allow_target_transition(ui.ctx(), author);
            }
        }
    }

    fn accesskit_role(&self) -> accesskit::Role {
        accesskit::Role::Pane
    }
}

#[cfg(test)]
mod client_safety_tests {
    use super::*;

    #[test]
    fn argus_launch_acknowledges_only_dispatched_choice() {
        use crate::mcp::argus::register_action_effect;
        use crate::pane_registry::{DirtyState, LockState, PaneAuthority, PaneRecord};
        use std::time::{Duration, Instant};

        #[derive(Default)]
        struct Backend {
            selections: Mutex<Vec<SelectionCell>>,
            launches: Mutex<Vec<OperatorChatLaunchSelection>>,
            launch_result: Mutex<Option<LaunchCell>>,
            transcripts: Mutex<Vec<(String, TranscriptCell)>>,
            signed_out: std::sync::atomic::AtomicBool,
        }

        impl OperatorChatBackend for Backend {
            fn fetch_models(&self, _: ModelsCell) {
                panic!("no model refresh expected");
            }

            fn record_selection(
                &self,
                _: OperatorChatLaunchSelection,
                _: Option<String>,
                cell: SelectionCell,
            ) {
                self.selections.lock().unwrap().push(cell);
            }

            fn launch(
                &self,
                _: uuid::Uuid,
                selection: OperatorChatLaunchSelection,
                _: &str,
                _: &str,
                _: &str,
                _: Option<&str>,
                cell: LaunchCell,
            ) {
                self.launches.lock().unwrap().push(selection);
                *self.launch_result.lock().unwrap() = Some(cell);
            }

            fn fetch_transcript(&self, run: &str, cell: TranscriptCell) {
                self.transcripts.lock().unwrap().push((run.to_owned(), cell));
            }

            fn launch_recovery_scope_is_active(&self) -> bool {
                !self.signed_out.load(std::sync::atomic::Ordering::SeqCst)
            }

            fn routing_action(&self, _: OperatorChatRoutingAction, _: String, _: RoutingCell) {
                panic!("no routing action expected");
            }
        }

        let backend = Arc::new(Backend::default());
        let factory = OperatorChatLaunchPaneFactory::with_backend(backend.clone());
        {
            let mut state = factory.state.lock().unwrap();
            state.workspace_id = "workspace".to_owned();
            state.selected = Some(OperatorChatLaunchSelection::cli("previous", "codex"));
            state.selected_model = "previous".to_owned();
            state.selected_owner_session_id = Some("owner".to_owned());
            state.folder = "component-worktree".to_owned();
            state.prompt = "component prompt".to_owned();
            state.inventory.sessions.push(OperatorChatSessionRow {
                session_id: "owner".to_owned(),
                status: "available".to_owned(),
                ..Default::default()
            });
            state.inventory.cloud_cli_bridge = ["previous", "replacement"]
                .map(|model_id| OperatorChatCloudRow {
                    provider: "codex".to_owned(),
                    model_id: model_id.to_owned(),
                    label: model_id.to_owned(),
                    status: "logged_in".to_owned(),
                })
                .into();
        }

        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        let record = PaneRecord::new(
            Arc::from("launch-ticket"),
            PaneType::OperatorChatLaunch,
            "workspace",
            None,
            LockState::Unlocked,
            DirtyState::Clean,
            PaneAuthority::Human,
        );
        let draw = |events| {
            ctx.run(
                egui::RawInput {
                    events,
                    focused: true,
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(1280.0, 900.0),
                    )),
                    ..Default::default()
                },
                |ctx| {
                    egui::CentralPanel::default().show(ctx, |ui| {
                        factory.render(
                            ui,
                            &PaneRenderContext {
                                record: &record,
                                egui_id: egui::Id::new("launch-ticket"),
                            },
                        );
                    });
                },
            )
            .platform_output
            .accesskit_update
            .expect("mounted Operator Chat frame")
        };
        let click = |tree: &accesskit::TreeUpdate, author: &str| {
            let target = tree
                .nodes
                .iter()
                .find(|(_, node)| {
                    node.author_id() == Some(author)
                        && !node.is_disabled()
                        && node.supports_action(accesskit::Action::Click)
                })
                .expect("enabled pane action")
                .0;
            accesskit::ActionRequest {
                action: accesskit::Action::Click,
                target,
                data: None,
            }
        };
        let begin_launch_ticket = |receipt, request: &accesskit::ActionRequest| {
            register_action_effect(
                &ctx,
                egui::ViewportId::ROOT,
                receipt,
                LAUNCH_AUTHOR_ID,
                request,
                Instant::now() + Duration::from_secs(10),
            )
            .expect("exact launch effect ticket")
        };

        let frame = draw(Vec::new());
        let launch_click = click(&frame, LAUNCH_AUTHOR_ID);
        let replacement = model_selection_author_id("cli", Some("codex"), "replacement");
        let refused_ticket = begin_launch_ticket(1, &launch_click);
        draw(vec![
            egui::Event::AccessKitActionRequest(click(&frame, &replacement)),
            egui::Event::AccessKitActionRequest(launch_click),
        ]);
        assert!(backend.launches.lock().unwrap().is_empty());
        assert!(!refused_ticket.acknowledged_after_frame(&ctx, 1));
        refused_ticket.release();

        let audit = backend.selections.lock().unwrap()[0].clone();
        *audit.lock().unwrap() = Some(Ok(()));
        let frame = draw(Vec::new());
        let launch_click = click(&frame, LAUNCH_AUTHOR_ID);
        let accepted_ticket = begin_launch_ticket(2, &launch_click);
        draw(vec![egui::Event::AccessKitActionRequest(launch_click)]);
        assert!(accepted_ticket.acknowledged_after_frame(&ctx, 2));
        // The accepted launch disables its own button while it is recorded, so its signal says so.
        assert!(accepted_ticket.allows_target_transition());
        assert_eq!(
            backend.launches.lock().unwrap().as_slice(),
            &[OperatorChatLaunchSelection::cli("replacement", "codex")],
        );

        let accept = |run: &str| {
            let cell = backend.launch_result.lock().unwrap().take().unwrap();
            *cell.lock().unwrap() = Some(Ok(OperatorChatLaunched {
                run_id: run.to_owned(), lane_id: "lane".to_owned(), instance_id: "instance".to_owned(),
                ..Default::default()
            }));
            draw(Vec::new());
        };
        let request = |run: &str| {
            let mut requests = backend.transcripts.lock().unwrap();
            assert_eq!(requests.len(), 1);
            let (id, reply) = requests.pop().unwrap();
            assert_eq!(id, run);
            reply
        };
        let row = |text: &str| TranscriptRow {
            role: "assistant".to_owned(), text: text.to_owned(), message_id: None, ordered_index: None,
        };
        let visible = || factory.state.lock().unwrap().transcript.rows().map(|row| row.text.clone()).collect::<Vec<_>>();
        let activate = |author: &str| {
            let frame = draw(Vec::new());
            draw(vec![egui::Event::AccessKitActionRequest(click(&frame, author))]);
        };
        accept("run-A");
        *request("run-A").lock().unwrap() = Some(Ok(vec![row("first")]));
        let frame = draw(Vec::new());
        let refresh_click = click(&frame, REFRESH_TRANSCRIPT_AUTHOR_ID);
        let refresh_ticket = register_action_effect(
            &ctx,
            egui::ViewportId::ROOT,
            3,
            REFRESH_TRANSCRIPT_AUTHOR_ID,
            &refresh_click,
            Instant::now() + Duration::from_secs(10),
        )
        .expect("exact refresh effect ticket");
        draw(vec![egui::Event::AccessKitActionRequest(refresh_click)]);
        assert!(refresh_ticket.acknowledged_after_frame(&ctx, 3));
        assert!(refresh_ticket.allows_target_transition());
        refresh_ticket.release();
        *request("run-A").lock().unwrap() = Some(Ok(vec![row("first"), row("second")]));
        draw(Vec::new());
        assert_eq!(visible(), ["first", "second"]);

        activate(REFRESH_TRANSCRIPT_AUTHOR_ID);
        *request("run-A").lock().unwrap() = Some(Err("offline".to_owned()));
        draw(Vec::new());
        assert_eq!(visible(), ["first", "second"]);
        assert_eq!(factory.state.lock().unwrap().error.as_deref(), Some(TRANSCRIPT_ERROR));
        activate(REFRESH_TRANSCRIPT_AUTHOR_ID);
        let stale_a = request("run-A");
        activate(LAUNCH_AUTHOR_ID);
        accept("run-B");
        *stale_a.lock().unwrap() = Some(Ok(vec![row("late A")]));
        *request("run-B").lock().unwrap() = Some(Ok(vec![row("third")]));
        draw(Vec::new());
        assert_eq!(visible(), ["first", "second", "third"]);

        activate(REFRESH_TRANSCRIPT_AUTHOR_ID);
        let stale_scope = request("run-B");
        backend.signed_out.store(true, std::sync::atomic::Ordering::SeqCst);
        *stale_scope.lock().unwrap() = Some(Ok(vec![row("late after sign-out")]));
        draw(Vec::new());
        assert!(visible().is_empty());
    }

    #[test]
    fn argus_model_row_click_is_applied_only_when_its_selection_is_recorded() {
        use crate::pane_registry::{DirtyState, LockState, PaneAuthority, PaneRecord};

        #[derive(Default)]
        struct Backend(Mutex<Vec<SelectionCell>>);

        let remembered = OperatorChatLaunchSelection::cli("remembered", "codex");
        let row = |model_id: &str| OperatorChatCloudRow {
            provider: "codex".to_owned(),
            model_id: model_id.to_owned(),
            label: model_id.to_owned(),
            status: "logged_in".to_owned(),
        };

        impl OperatorChatBackend for Backend {
            fn fetch_models(&self, _: ModelsCell) {
                panic!("no model refresh expected");
            }
            fn record_selection(&self, _: OperatorChatLaunchSelection, _: Option<String>, cell: SelectionCell) {
                self.0.lock().unwrap().push(cell);
            }
            fn launch(&self, _: uuid::Uuid, _: OperatorChatLaunchSelection, _: &str, _: &str, _: &str, _: Option<&str>, _: LaunchCell) {
                panic!("no launch expected");
            }
            fn fetch_transcript(&self, _: &str, _: TranscriptCell) {
                panic!("no transcript expected");
            }
            fn routing_action(&self, _: OperatorChatRoutingAction, _: String, _: RoutingCell) {
                panic!("no routing action expected");
            }
        }

        let author = model_selection_author_id("cli", Some("codex"), "replacement");
        for recorded in [true, false] {
            let backend = Arc::new(Backend::default());
            let factory = if recorded {
                OperatorChatLaunchPaneFactory::with_backend(backend.clone())
            } else {
                OperatorChatLaunchPaneFactory::offline()
            };
            {
                let mut state = factory.state.lock().unwrap();
                state.workspace_id = "workspace".to_owned();
                state.inventory.cloud_cli_bridge = vec![row("replacement")];
                // The list is being read when the row is clicked.
                state.pending_models = true;
            }
            let ctx = egui::Context::default();
            crate::person_view::keep_chat_model(&ctx, KEPT_CHAT, &remembered, "Remembered");
            ctx.enable_accesskit();
            let record = PaneRecord::new(
                Arc::from("model-row"),
                PaneType::OperatorChatLaunch,
                "workspace",
                None,
                LockState::Unlocked,
                DirtyState::Clean,
                PaneAuthority::Human,
            );
            let draw = |events| {
                let output = ctx.run(
                    egui::RawInput {
                        events,
                        focused: true,
                        screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1280.0, 900.0))),
                        ..Default::default()
                    },
                    |ctx| {
                        egui::CentralPanel::default().show(ctx, |ui| {
                            factory.render(ui, &PaneRenderContext { record: &record, egui_id: egui::Id::new("model-row") });
                        });
                    },
                );
                crate::accessibility::collect_ui_tree_snapshot(
                    &output.platform_output.accesskit_update.expect("mounted Operator Chat frame"),
                )
            };
            let shown = draw(Vec::new());
            let mut channel = crate::mcp::ActionChannel::new();
            channel.enqueue(&shown, &author, crate::mcp::UiAction::Click).expect("the row takes a click");
            let events = channel.drain_revalidated_into_live_events(&shown, &ctx, egui::ViewportId::ROOT);
            draw(events);
            // The frame after the click draws the row disabled while the choice is pending.
            let busy = draw(Vec::new());
            assert!(busy.find_unique_by_author_id(&author).is_some_and(|row| row.disabled));
            channel.acknowledge_after_live_render(&busy, Some(&ctx));
            assert!(factory.state.lock().unwrap().pending_selection.is_some(), "the pane took the click");
            assert_eq!(backend.0.lock().unwrap().len(), usize::from(recorded));
            let status = channel.receipts()[0].status.clone();
            if recorded {
                assert_eq!(status, crate::mcp::ActionReceiptStatus::Applied);
            } else {
                assert_ne!(status, crate::mcp::ActionReceiptStatus::Applied);
                assert_eq!(status, crate::mcp::ActionReceiptStatus::Indeterminate);
                continue;
            }

            // The new list has the remembered model, not the clicked one. The click is the newer choice.
            let asked = || backend.0.lock().unwrap().len();
            let answer = |answer| *backend.0.lock().unwrap().last().unwrap().lock().unwrap() = Some(answer);
            let selected = || factory.state.lock().unwrap().selected.clone();
            let want = || {
                let mut state = factory.state.lock().unwrap();
                state.selected = None;
                state.wanted_model = WantedModel::new(Some((remembered.clone(), "Remembered".to_owned())));
            };
            let models = factory.state.lock().unwrap().models_cell.clone();
            *models.lock().unwrap() = Some(Ok(OperatorChatModelInventory {
                inventory_source: "operator_chat_backend".to_owned(),
                cloud_cli_bridge: vec![row("remembered")],
                ..Default::default()
            }));
            draw(Vec::new());
            draw(Vec::new());
            assert_eq!((asked(), selected()), (1, None), "the remembered model does not replace a newer choice");
            want();
            factory.state.lock().unwrap().choose_local(remembered.clone(), "Newer".to_owned());
            assert!(factory.state.lock().unwrap().wanted_model.selection().is_none());
            factory.state.lock().unwrap().local_candidate = None;

            // The person types while the remembered model waits to be recorded: it is chosen again.
            want();
            let shown = draw(Vec::new());
            assert_eq!(asked(), 2);
            let mut channel = crate::mcp::ActionChannel::new();
            channel.enqueue(&shown, PROMPT_INPUT_AUTHOR_ID, crate::mcp::UiAction::SetValue { text: "Hello".to_owned() })
                .expect("the prompt takes a text");
            draw(channel.drain_revalidated_into_live_events(&shown, &ctx, egui::ViewportId::ROOT));
            assert_eq!(factory.state.lock().unwrap().prompt, "Hello");
            draw(Vec::new());
            assert_eq!(asked(), 3);
            // The folder of the workspace arrives before the answer.
            factory.state.lock().unwrap().folder = "component-worktree".to_owned();
            answer(Ok(()));
            draw(Vec::new());
            assert_eq!(asked(), 4);
            answer(Ok(()));
            draw(Vec::new());
            assert_eq!(selected().as_ref(), Some(&remembered));

            // A refusal is not tried again.
            want();
            draw(Vec::new());
            assert_eq!(asked(), 5);
            answer(Err("refused".to_owned()));
            draw(Vec::new());
            draw(Vec::new());
            assert_eq!((asked(), selected()), (5, None));
        }
    }

    #[test]
    fn settings_refresh_fences_old_inventory_and_preserves_started_launch() {
        #[derive(Default)]
        struct Backend {
            models: Mutex<Vec<ModelsCell>>,
            launches: Mutex<Vec<LaunchCell>>,
        }
        impl OperatorChatBackend for Backend {
            fn fetch_models(&self, cell: ModelsCell) { self.models.lock().unwrap().push(cell); }
            fn record_selection(&self, _: OperatorChatLaunchSelection, _: Option<String>, _: SelectionCell) {
                panic!("local selection belongs to launch");
            }
            fn launch(&self, _: uuid::Uuid, _: OperatorChatLaunchSelection, _: &str, _: &str, _: &str, _: Option<&str>, cell: LaunchCell) {
                self.launches.lock().unwrap().push(cell);
            }
            fn fetch_transcript(&self, _: &str, cell: TranscriptCell) {
                *cell.lock().unwrap() = Some(Ok(Vec::new()));
            }
            fn routing_action(&self, _: OperatorChatRoutingAction, _: String, _: RoutingCell) {
                panic!("no routing action expected");
            }
        }
        let profile = handshake_dexterity::EngineProfile {
            id: "component-profile".to_owned(), revision: 1,
            model: handshake_dexterity::Model {
                id: "component-model".to_owned(), format: handshake_dexterity::ModelFormat::GgufQ4_0,
                content_sha256: "1".repeat(64), compiled_context: None,
            },
            engine: handshake_dexterity::Engine::GenieXLlamaCpp,
            device: handshake_dexterity::Device::Cpu,
            preset: handshake_dexterity::Preset {
                name: "component-fixture".to_owned(), context_limit: 2048, max_tokens: 128,
                sampling: handshake_dexterity::Sampling::LlamaCpp {
                    temperature: 0.7, top_k: 40, top_p: 0.95, min_p: 0.05,
                },
            },
        };
        let resolved = handshake_dexterity::Registry::new(vec![profile.clone()])
            .and_then(|registry| registry.resolve(&profile.id)).unwrap();
        let snapshot = EngineProfileSnapshotV1 { profile, fingerprint: resolved.fingerprint().to_owned() };
        let selection = OperatorChatLaunchSelection::local(snapshot.clone());
        let backend = Arc::new(Backend::default());
        let factory = OperatorChatLaunchPaneFactory::with_backend(backend.clone());
        let account: Arc<crate::local_account::AuthenticatedContext> = Arc::new(serde_json::from_value(
            serde_json::json!({"account_id":"account", "principal_id":"principal", "session_id":"session",
                "access_space_id":"space", "session_token":"component-only"})
        ).unwrap());
        let refresh = factory.inventory_refresh_handle(account.clone()).unwrap();
        let inventory = OperatorChatModelInventory {
            active_engine_profile: Some(EngineProfileIdentityV1 {
                profile_id: snapshot.profile.id.clone(), revision: 1, fingerprint: snapshot.fingerprint.clone(),
            }),
            sessions: vec![OperatorChatSessionRow { session_id: "owner".to_owned(),
                parent_session_id: Some("root".to_owned()), label: "Owner".to_owned(), status: "available".to_owned() }],
            local: vec![OperatorChatModelRow { model_id: snapshot.profile.model.id.clone(),
                engine_profile: Some(snapshot.clone()), display_name: "Profile".to_owned(),
                runtime_binding: "genie_x".to_owned(), ready: true, ..Default::default() }],
            ..Default::default()
        };
        let old_cell = {
            let mut state = factory.state.lock().unwrap();
            state.workspace_id = "workspace".to_owned();
            state.inventory = inventory.clone();
            state.local_candidate = Some((selection.clone(), "Profile".to_owned()));
            state.selected_owner_session_id = Some("owner".to_owned());
            state.folder = "component-worktree".to_owned(); state.prompt = "component prompt".to_owned();
            state.models_cell.clone()
        };
        factory.launch();
        let launch_cell = backend.launches.lock().unwrap()[0].clone();
        refresh.refresh("other-workspace", &account);
        refresh.refresh("workspace", &Arc::new((*account).clone()));
        assert!(backend.models.lock().unwrap().is_empty());
        refresh.refresh("workspace", &account);
        let fresh_cell = backend.models.lock().unwrap()[0].clone();
        assert!(!Arc::ptr_eq(&old_cell, &fresh_cell));
        *old_cell.lock().unwrap() = Some(Ok(inventory.clone()));
        factory.drain_cells();
        {
            let state = factory.state.lock().unwrap();
            assert!(state.profile_inventory_stale && state.pending_launch);
            assert!(state.selection_is_canonical_and_available(&selection));
            assert!(!state.selection_is_ready_to_launch(&selection));
        }
        let mut changed = inventory.clone();
        changed.active_engine_profile = None; changed.local.clear();
        *fresh_cell.lock().unwrap() = Some(Ok(changed));
        factory.drain_cells();
        assert!(fresh_cell.lock().unwrap().is_some());
        assert_eq!(factory.state.lock().unwrap().local_candidate.as_ref().map(|row| &row.0), Some(&selection));
        *launch_cell.lock().unwrap() = Some(Ok(OperatorChatLaunched {
            engine_profile: Some(snapshot), instance_id: "instance".to_owned(),
            run_id: "run".to_owned(), lane_id: "lane".to_owned(), history: None,
        }));
        factory.drain_cells();
        {
            let state = factory.state.lock().unwrap();
            assert!(!state.pending_launch);
            assert_eq!(state.selected.as_ref(), Some(&selection));
            assert!(state.profile_inventory_stale);
        }
        let launched_status = factory.state.lock().unwrap().launch_status.clone();
        assert!(launched_status.is_some());
        factory.drain_cells();
        {
            let state = factory.state.lock().unwrap();
            assert!(!state.profile_inventory_stale);
            assert!(state.selected.is_none());
            assert_eq!(state.launch_status, launched_status);
        }
        {
            let mut state = factory.state.lock().unwrap();
            state.inventory = inventory;
            state.local_candidate = Some((selection.clone(), "Profile".to_owned()));
        }
        refresh.refresh("workspace", &account);
        let failed_cell = backend.models.lock().unwrap()[1].clone();
        *failed_cell.lock().unwrap() = Some(Err("component failure".to_owned()));
        factory.drain_cells();
        factory.launch();
        {
            let state = factory.state.lock().unwrap();
            assert!(state.profile_inventory_stale && !state.pending_models);
            assert_eq!(state.local_candidate.as_ref().map(|row| &row.0), Some(&selection));
            assert_eq!(state.selected_owner_session_id.as_deref(), Some("owner"));
            assert_eq!(state.folder, "component-worktree"); assert_eq!(state.prompt, "component prompt");
            assert_eq!(state.launch_status, launched_status);
        }
        assert_eq!(backend.launches.lock().unwrap().len(), 1);
        factory.refresh_models();
        assert_eq!(backend.models.lock().unwrap().len(), 3);
        account.invalidate();
        refresh.refresh("workspace", &account);
        assert_eq!(backend.models.lock().unwrap().len(), 3);
    }

    #[test]
    fn inventory_refresh_failure_clears_stale_launch_identity() {
        let mut state = OperatorChatUiState {
            inventory: OperatorChatModelInventory {
                inventory_source: "operator_chat_backend".to_owned(),
                ..Default::default()
            },
            selected_model: "gpt-5-codex".to_owned(),
            selected: Some(OperatorChatLaunchSelection::cli("gpt-5-codex", "codex")),
            selected_owner_session_id: Some("owner".to_owned()),
            pending_selection: Some(PendingSelection {
                selection: OperatorChatLaunchSelection::cli("gpt-5-codex", "codex"),
                display: "GPT/Codex subscription".to_owned(),
                workspace_id: String::new(), owner_session_id: None,
                working_dir: String::new(), prompt: String::new(), remembered: false,
                cell: Arc::new(Mutex::new(None)),
            }),
            ..Default::default()
        };

        state.fail_inventory_refresh();

        assert!(state.inventory.inventory_source.is_empty());
        assert!(state.selected.is_none());
        assert!(state.selected_model.is_empty());
        assert!(state.selected_owner_session_id.is_none());
        assert!(state.pending_selection.is_none());
        assert!(!state.owner_session_is_canonical_and_available());
        assert!(!state.selected_model_is_canonical_and_available());
    }

    #[test]
    fn successful_refresh_clears_a_pending_selection_that_became_unavailable() {
        let mut state = OperatorChatUiState {
            pending_selection: Some(PendingSelection {
                selection: OperatorChatLaunchSelection::cli("gpt-5-codex", "codex"),
                display: "GPT/Codex subscription".to_owned(),
                workspace_id: String::new(), owner_session_id: None,
                working_dir: String::new(), prompt: String::new(), remembered: false,
                cell: Arc::new(Mutex::new(None)),
            }),
            ..Default::default()
        };
        let inventory = OperatorChatModelInventory {
            inventory_source: "operator_chat_backend".to_owned(),
            cloud_cli_bridge: vec![OperatorChatCloudRow {
                provider: "codex".to_owned(),
                model_id: "gpt-5-codex".to_owned(),
                label: "GPT/Codex subscription".to_owned(),
                status: "unavailable".to_owned(),
            }],
            ..Default::default()
        };

        state.reconcile_with_refreshed_inventory(inventory);

        assert!(state.pending_selection.is_none());
        assert!(state
            .error
            .as_deref()
            .is_some_and(|error| error.contains("pending model selection")));
    }

    #[test]
    fn disabled_reasons_do_not_echo_untrusted_status_values() {
        let canary = "canary-secret-status";
        let byok = OperatorChatCloudRow {
            status: canary.to_owned(),
            ..Default::default()
        };
        let cli = OperatorChatCloudRow {
            status: canary.to_owned(),
            ..Default::default()
        };
        let session = OperatorChatSessionRow {
            status: canary.to_owned(),
            ..Default::default()
        };
        let subagent = OperatorChatSubagentRow {
            status: canary.to_owned(),
            ..Default::default()
        };

        for (available, reason) in [
            byok_row_state(&byok),
            cli_row_state(&cli),
            session_row_state(&session),
            subagent_row_state(&subagent),
        ] {
            assert!(!available);
            assert!(!reason.contains(canary));
        }
    }
}

#[cfg(test)]
mod thinking_tests {
    use super::{split_thinking, ModelText};

    #[test]
    fn thoughts_are_set_apart_and_a_missing_tag_hides_nothing() {
        let said = |thoughts, answer, thinking| ModelText { thoughts, answer, thinking };
        let closed = "<think>\nLet me see.\n</think>\n\nParis.";
        assert_eq!(split_thinking(closed, true), said("Let me see.", "Paris.", false));
        assert_eq!(split_thinking("<think>\nLet me", false), said("Let me", "", true));
        assert_eq!(split_thinking("<thi", false), said("", "", true));
        assert_eq!(split_thinking("<think>\nParis.", true), said("", "Paris.", false));
        assert_eq!(split_thinking("Let me see.\n</think>\n\nParis.", true), said("Let me see.", "Paris.", false));
        // An answer that talks about the tag is left as it is.
        let about = "Close it with `</think>` at the end.";
        assert_eq!(split_thinking(about, true), said("", about, false));
    }
}
