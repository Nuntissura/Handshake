use std::collections::VecDeque;
use std::fmt;
use std::sync::{Arc, Mutex};

use egui::accesskit;

use super::route::{ChatRoute, End, Finished};
use crate::operator_chat_pane::{model_text, split_thinking, OperatorChatBackend};
use crate::pane_registry::{PaneFactory, PaneRenderContext, PaneType};
use crate::theme::HsPalette;

/// Stable AccessKit author_id for the Runtime Chat pane container.
pub const RUNTIME_CHAT_PANEL_AUTHOR_ID: &str = "runtime-chat-panel";
/// Stable AccessKit author_id for the Runtime Chat text input.
pub const RUNTIME_CHAT_INPUT_AUTHOR_ID: &str = "runtime-chat-input";
/// Stable AccessKit author_id for the Runtime Chat endpoint/status node.
pub const RUNTIME_CHAT_STATUS_AUTHOR_ID: &str = "runtime-chat-status";
/// Stable AccessKit author_id for the Runtime Chat send button.
pub const RUNTIME_CHAT_SEND_AUTHOR_ID: &str = "runtime-chat-send";
/// Stable AccessKit author_id of the button that stops the running answer, or the request without a sign-in.
pub const RUNTIME_CHAT_CANCEL_AUTHOR_ID: &str = "runtime-chat-cancel";
/// Stable author_id for one transcript role label.
pub fn runtime_chat_turn_role_author_id(index: usize) -> String {
    format!("runtime-chat-turn-{index}-role")
}
/// Stable author_id of the button that leads to the connected chat.
pub const RUNTIME_CHAT_OPEN_OPERATOR_CHAT_AUTHOR_ID: &str = "runtime-chat-open-operator-chat";
const RUNTIME_CHAT_NOT_CONNECTED: &str = "Sign in and open a workspace to chat here.";

/// Stable author_id for one transcript body label.
pub fn runtime_chat_turn_body_author_id(index: usize) -> String {
    format!("runtime-chat-turn-{index}-body")
}

/// Without a sign-in the pane probes `POST /chat`. handshake_core has no matching router entry, so a real
/// request to this path receives the router's 404 fallback.
const PRODUCTION_CHAT_ENDPOINT: &str = "/chat";
/// Width of Send and of Cancel.
const ACTION_WIDTH: f32 = 64.0;
/// Margin and border of the frame around the message input, left and right together.
const INPUT_FRAME_WIDTH: f32 = 14.0;
/// With less room than this beside the buttons, the buttons go below the message input.
const MIN_INPUT_WIDTH: f32 = 120.0;
/// Deliberately unsupported method used to ask the composed HTTP router whether `/chat` is registered.
/// Axum returns 404 when the path is absent and 405 when a path-specific method router exists. Using a
/// method capability signal keeps a real POST handler's own bare 404 distinct from router absence.
const ROUTE_CAPABILITY_METHOD: &[u8] = b"HSK-CAPABILITY";
const ENDPOINT_MISSING_SUMMARY: &str =
    "Runtime Chat endpoint missing. No assistant reply was generated.";

type RuntimeChatDeliveryCell = Arc<Mutex<VecDeque<RuntimeChatDelivery>>>;

#[derive(Debug)]
struct RuntimeChatDelivery {
    generation: u64,
    result: Result<(), ChatSendError>,
}

#[derive(Debug)]
struct ActiveRuntimeChatSend {
    generation: u64,
    task: tokio::task::JoinHandle<()>,
}

/// Role of a chat transcript turn.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChatRole {
    User,
    Assistant,
    System,
}

/// One local chat transcript turn.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChatTurn {
    pub role: ChatRole,
    pub body: String,
}

/// Typed send failure for the production Runtime Chat client.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ChatSendError {
    /// The caller attempted to send an empty/whitespace-only draft.
    EmptyMessage,
    /// A send is already active. Runtime Chat permits exactly one request at a time so a stale or
    /// reordered completion cannot clear or overwrite the current request's visible state.
    AlreadyInFlight { generation: u64 },
    /// The frontend inspected the native backend surface and there is no HTTP chat route to call.
    EndpointMissing { probed_path: String },
    /// The local backend could not be reached or did not complete the bounded request.
    Transport { probed_path: String, detail: String },
    /// The path exists or a non-fallback response was returned, but it rejected the probe.
    HttpStatus { probed_path: String, status: u16 },
    /// A success status cannot be treated as a chat round-trip until handshake_core defines a response
    /// contract. This prevents an unrelated catch-all route from fabricating assistant success.
    ResponseContractMissing { probed_path: String, status: u16 },
}

impl ChatSendError {
    pub fn endpoint_missing() -> Self {
        Self::EndpointMissing {
            probed_path: PRODUCTION_CHAT_ENDPOINT.to_owned(),
        }
    }

    pub fn is_endpoint_missing(&self) -> bool {
        matches!(self, Self::EndpointMissing { .. })
    }

    pub fn is_empty_message(&self) -> bool {
        matches!(self, Self::EmptyMessage)
    }

    pub fn is_already_in_flight(&self) -> bool {
        matches!(self, Self::AlreadyInFlight { .. })
    }

    pub fn probed_path(&self) -> Option<&str> {
        match self {
            Self::EmptyMessage | Self::AlreadyInFlight { .. } => None,
            Self::EndpointMissing { probed_path }
            | Self::Transport { probed_path, .. }
            | Self::HttpStatus { probed_path, .. }
            | Self::ResponseContractMissing { probed_path, .. } => Some(probed_path),
        }
    }
}

impl fmt::Display for ChatSendError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::EmptyMessage => write!(f, "EmptyMessage: Runtime Chat draft is empty"),
            Self::AlreadyInFlight { generation } => {
                write!(
                    f,
                    "AlreadyInFlight: Runtime Chat send {generation} is still active"
                )
            }
            Self::EndpointMissing { probed_path } => {
                write!(f, "EndpointMissing: {probed_path}")
            }
            Self::Transport {
                probed_path,
                detail,
            } => write!(f, "Transport: POST {probed_path}: {detail}"),
            Self::HttpStatus {
                probed_path,
                status,
            } => write!(f, "HttpStatus: POST {probed_path} returned {status}"),
            Self::ResponseContractMissing {
                probed_path,
                status,
            } => write!(
                f,
                "ResponseContractMissing: POST {probed_path} returned {status}"
            ),
        }
    }
}

/// Production client for Runtime Chat.
///
/// It intentionally does not target Flight Recorder runtime-chat event ingestion: observability is not
/// an assistant chat send/receive route. With [`Self::with_operator_chat`] a message goes through the routes
/// of Operator Chat. Without it `send` performs a real, bounded POST off the UI thread. The
/// current handshake_core router has no `/chat` entry, so its real 404 becomes `EndpointMissing`.
#[derive(Clone)]
pub struct RuntimeChatClient {
    client: reqwest::Client,
    base_url: String,
    runtime: tokio::runtime::Handle,
    probed_path: String,
    operator_chat: Option<Arc<dyn OperatorChatBackend>>,
}

impl fmt::Debug for RuntimeChatClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RuntimeChatClient")
            .field("base_url", &self.base_url)
            .field("probed_path", &self.probed_path)
            .field("signed_in", &self.operator_chat.is_some())
            .finish()
    }
}

impl RuntimeChatClient {
    pub fn new(base_url: impl Into<String>, runtime: tokio::runtime::Handle) -> Self {
        Self {
            client: crate::backend_client::shared_http_client(),
            base_url: base_url.into().trim_end_matches('/').to_owned(),
            runtime,
            probed_path: PRODUCTION_CHAT_ENDPOINT.to_owned(),
            operator_chat: None,
        }
    }

    /// Send through the routes of Operator Chat, with the sign-in that `backend` holds.
    pub fn with_operator_chat(mut self, backend: Arc<dyn OperatorChatBackend>) -> Self {
        self.operator_chat = Some(backend);
        self
    }

    pub fn production(runtime: tokio::runtime::Handle) -> Self {
        Self::new(crate::backend_client::BACKEND_BASE_URL, runtime)
    }

    pub fn probed_path(&self) -> &str {
        &self.probed_path
    }

    fn endpoint_url(&self) -> String {
        format!("{}{}", self.base_url, self.probed_path)
    }

    /// Dispatch the real local transport probe. The payload uses `prompt`, the authoritative legacy
    /// `kernel_swarm_chat_generate(instance_id, prompt)` message field, but does not claim that the
    /// absent HTTP route has a response schema. Completion is delivered to the panel's frame-drained
    /// queue so the egui thread never blocks on network I/O.
    fn send(
        &self,
        message: &str,
        generation: u64,
        delivery: RuntimeChatDeliveryCell,
        repaint: Option<egui::Context>,
    ) -> Result<tokio::task::JoinHandle<()>, ChatSendError> {
        if message.trim().is_empty() {
            return Err(ChatSendError::EmptyMessage);
        }

        let client = self.client.clone();
        let url = self.endpoint_url();
        let probed_path = self.probed_path.clone();
        let prompt = message.to_owned();
        let task = self.runtime.spawn(async move {
            let result = match client
                .post(&url)
                .json(&serde_json::json!({ "prompt": prompt }))
                .send()
                .await
            {
                Err(error) => Err(ChatSendError::Transport {
                    probed_path: probed_path.clone(),
                    detail: error.to_string(),
                }),
                Ok(response) if response.status() == reqwest::StatusCode::NOT_FOUND => {
                    // A bare route-handler 404 is byte-for-byte indistinguishable from Axum's
                    // unmatched-route response. Ask the composed router with a deliberately unsupported
                    // method instead: absent paths remain 404, while a registered POST method router
                    // answers 405. Any non-404 probe is conservatively treated as route-present so
                    // Runtime Chat never claims EndpointMissing without an explicit router signal.
                    let capability_method = reqwest::Method::from_bytes(ROUTE_CAPABILITY_METHOD)
                        .expect("static Runtime Chat capability method is valid HTTP");
                    match client.request(capability_method, &url).send().await {
                        Ok(capability) if capability.status() == reqwest::StatusCode::NOT_FOUND => {
                            Err(ChatSendError::EndpointMissing {
                                probed_path: probed_path.clone(),
                            })
                        }
                        Ok(_) => Err(ChatSendError::HttpStatus {
                            probed_path: probed_path.clone(),
                            status: reqwest::StatusCode::NOT_FOUND.as_u16(),
                        }),
                        Err(error) => Err(ChatSendError::Transport {
                            probed_path: probed_path.clone(),
                            detail: format!("route capability probe failed: {error}"),
                        }),
                    }
                }
                Ok(response) if response.status().is_success() => {
                    Err(ChatSendError::ResponseContractMissing {
                        probed_path: probed_path.clone(),
                        status: response.status().as_u16(),
                    })
                }
                Ok(response) => Err(ChatSendError::HttpStatus {
                    probed_path: probed_path.clone(),
                    status: response.status().as_u16(),
                }),
            };
            delivery
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .push_back(RuntimeChatDelivery { generation, result });
            if let Some(ctx) = repaint {
                ctx.request_repaint();
            }
        });
        Ok(task)
    }
}

/// The live Runtime Chat pane state.
#[derive(Debug)]
pub struct RuntimeChatPanel {
    client: RuntimeChatClient,
    /// The connected chat of a signed-in person.
    route: Option<ChatRoute>,
    palette: HsPalette,
    draft: String,
    turns: Vec<ChatTurn>,
    last_error: Option<ChatSendError>,
    last_cancelled_generation: Option<u64>,
    deliveries: RuntimeChatDeliveryCell,
    next_send_generation: u64,
    active_send: Option<ActiveRuntimeChatSend>,
    terminal_send_generation: Option<u64>,
    terminal_send_outcome: Option<String>,
    focus_owner_author_id: Option<String>,
    /// The user asked for Operator Chat; the shell opens it in the same frame.
    open_operator_chat: bool,
}

/// The turns of a new chat.
fn first_turns(connected: bool) -> Vec<ChatTurn> {
    if connected {
        return Vec::new();
    }
    vec![ChatTurn {
        role: ChatRole::System,
        body: "Nobody is signed in, so no model can answer here.".to_owned(),
    }]
}

impl RuntimeChatPanel {
    pub fn new(client: RuntimeChatClient, palette: HsPalette) -> Self {
        let route = client.operator_chat.clone().map(ChatRoute::new);
        Self {
            turns: first_turns(route.is_some()),
            client,
            route,
            palette,
            draft: String::new(),
            last_error: None,
            last_cancelled_generation: None,
            deliveries: Arc::new(Mutex::new(VecDeque::new())),
            next_send_generation: 0,
            active_send: None,
            terminal_send_generation: None,
            terminal_send_outcome: None,
            focus_owner_author_id: None,
            open_operator_chat: false,
        }
    }

    pub fn production(palette: HsPalette, runtime: tokio::runtime::Handle) -> Self {
        Self::new(RuntimeChatClient::production(runtime), palette)
    }

    pub fn take_open_operator_chat(&mut self) -> bool {
        std::mem::take(&mut self.open_operator_chat)
    }

    pub fn set_palette(&mut self, palette: HsPalette) {
        self.palette = palette;
    }

    pub(crate) fn is_connected(&self) -> bool {
        self.route.is_some()
    }

    /// The workspace that is open now. Another one begins an empty chat. The answer is whether the folder field
    /// waits for the folder of the workspace.
    pub(crate) fn set_workspace(&mut self, workspace_id: Option<&str>) -> bool {
        let Some(route) = &mut self.route else {
            return false;
        };
        if route.set_workspace(workspace_id) {
            self.turns = first_turns(true);
            self.last_cancelled_generation = None;
        }
        route.wants_folder()
    }

    pub(crate) fn take_folder_choice(&mut self) -> bool {
        self.route.as_mut().is_some_and(ChatRoute::take_folder_choice)
    }

    pub(crate) fn offer_folder(&mut self, folder: String) {
        if let Some(route) = &mut self.route {
            route.offer_folder(folder);
        }
    }

    /// Replace the transport while preserving the mounted panel/factory identity. Used at every change of the
    /// sign-in and by the live app test seam.
    pub fn rebind_client(&mut self, client: RuntimeChatClient) {
        self.cancel_active_send();
        // What one person wrote and read here is not for the next one.
        if self.route.is_some() {
            self.draft.clear();
        }
        if self.route.is_some() || client.operator_chat.is_some() {
            self.turns = first_turns(client.operator_chat.is_some());
        }
        self.route = client.operator_chat.clone().map(ChatRoute::new);
        self.client = client;
        self.last_error = None;
        self.last_cancelled_generation = None;
        self.terminal_send_generation = None;
        self.terminal_send_outcome = None;
    }

    pub fn set_draft_for_test(&mut self, draft: impl Into<String>) {
        self.draft = draft.into();
    }

    pub fn turns_for_test(&self) -> &[ChatTurn] {
        &self.turns
    }

    pub fn last_error_for_test(&self) -> Option<&ChatSendError> {
        self.last_error.as_ref()
    }

    pub fn send_current_message_for_test(&mut self) -> Result<(), ChatSendError> {
        self.send_current_message(None)
    }

    pub fn drain_deliveries_for_test(&mut self) {
        self.drain_deliveries();
    }

    /// The request that runs now: the probe, or the message that a model answers.
    fn active_generation(&self) -> Option<u64> {
        self.active_send
            .as_ref()
            .map(|active| active.generation)
            .or_else(|| self.route.as_ref().and_then(ChatRoute::active_generation))
    }

    pub fn send_in_flight_for_test(&self) -> bool {
        self.active_generation().is_some()
    }

    pub fn active_send_generation_for_test(&self) -> Option<u64> {
        self.active_generation()
    }

    /// Most recently allocated request generation, retained after terminal delivery/cancellation so
    /// canonical interaction proofs can bind a submitted user turn to the exact request that owned it.
    pub fn last_started_generation_for_test(&self) -> u64 {
        self.next_send_generation
    }

    pub fn inject_delivery_for_test(&mut self, generation: u64, result: Result<(), ChatSendError>) {
        self.deliveries
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .push_back(RuntimeChatDelivery { generation, result });
    }

    fn cancel_active_send(&mut self) -> Option<u64> {
        let cancelled_generation = self
            .active_send
            .take()
            .map(|active| {
                active.task.abort();
                active.generation
            })
            .or_else(|| self.route.as_mut().and_then(ChatRoute::forget));
        self.deliveries
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clear();
        cancelled_generation
    }

    fn drain_route(&mut self) {
        let Some(Finished {
            generation,
            message,
            end,
        }) = self.route.as_mut().and_then(ChatRoute::drain)
        else {
            return;
        };
        self.terminal_send_generation = Some(generation);
        let outcome = match end {
            End::Answer(answer) => {
                self.turns.push(ChatTurn {
                    role: ChatRole::Assistant,
                    body: answer,
                });
                "completed"
            }
            End::Stopped(mut written) => {
                if !written.is_empty() {
                    // Stopped while it was still thinking: what is there are thoughts, not an answer.
                    if split_thinking(&written, false).thinking {
                        written.push_str("\n</think>");
                    }
                    self.turns.push(ChatTurn {
                        role: ChatRole::Assistant,
                        body: written,
                    });
                }
                self.last_cancelled_generation = Some(generation);
                "cancelled"
            }
            End::NoAnswer => {
                if self.draft.is_empty() {
                    self.draft = message;
                }
                "no_answer"
            }
        };
        self.terminal_send_outcome = Some(outcome.to_owned());
    }

    fn drain_deliveries(&mut self) {
        self.drain_route();
        loop {
            let delivered = self
                .deliveries
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .pop_front();
            let Some(delivered) = delivered else {
                return;
            };
            let Some(active_generation) = self.active_send.as_ref().map(|active| active.generation)
            else {
                continue;
            };
            if delivered.generation != active_generation {
                continue;
            }
            self.active_send.take();
            self.terminal_send_generation = Some(active_generation);
            match delivered.result {
                Ok(()) => {
                    self.last_error = None;
                    self.terminal_send_outcome = Some("completed".to_owned());
                }
                Err(error) => {
                    self.terminal_send_outcome = Some(
                        match &error {
                            ChatSendError::EndpointMissing { .. } => "endpoint_missing",
                            ChatSendError::EmptyMessage => "input_required",
                            ChatSendError::AlreadyInFlight { .. } => "already_in_flight",
                            ChatSendError::Transport { .. } => "transport_error",
                            ChatSendError::HttpStatus { .. } => "backend_rejected",
                            ChatSendError::ResponseContractMissing { .. } => "contract_missing",
                        }
                        .to_owned(),
                    );
                    self.last_error = Some(error);
                }
            }
        }
    }

    fn send_current_message(
        &mut self,
        repaint: Option<egui::Context>,
    ) -> Result<(), ChatSendError> {
        if let Some(generation) = self.active_generation() {
            return Err(ChatSendError::AlreadyInFlight { generation });
        }
        let message = self.draft.trim();
        if message.is_empty() {
            let err = ChatSendError::EmptyMessage;
            self.last_error = Some(err.clone());
            return Err(err);
        }
        self.next_send_generation = self.next_send_generation.wrapping_add(1).max(1);
        let generation = self.next_send_generation;
        self.last_cancelled_generation = None;
        self.terminal_send_generation = None;
        self.terminal_send_outcome = None;
        if let Some(route) = &mut self.route {
            if route.send(message, generation) {
                self.turns.push(ChatTurn {
                    role: ChatRole::User,
                    body: message.to_owned(),
                });
                self.draft.clear();
            }
            return Ok(());
        }
        match self
            .client
            .send(message, generation, Arc::clone(&self.deliveries), repaint)
        {
            Ok(task) => {
                self.turns.push(ChatTurn {
                    role: ChatRole::User,
                    body: message.to_owned(),
                });
                self.draft.clear();
                self.last_error = None;
                self.active_send = Some(ActiveRuntimeChatSend { generation, task });
                Ok(())
            }
            Err(err) => {
                self.last_error = Some(err.clone());
                Err(err)
            }
        }
    }

    fn endpoint_status_text(&self) -> String {
        if self.active_send.is_some() {
            return format!(
                "Probing POST {} through the local handshake_core transport...",
                self.client.probed_path()
            );
        }
        if let Some(generation) = self.last_cancelled_generation {
            return format!(
                "Cancelled: Runtime Chat send generation {generation} was cancelled. No assistant turn was appended."
            );
        }
        match &self.last_error {
            Some(ChatSendError::EndpointMissing { .. }) | None => format!(
                "EndpointMissing: {}; {ENDPOINT_MISSING_SUMMARY}",
                self.client.probed_path()
            ),
            Some(error) => format!("{error}. No assistant reply was generated."),
        }
    }

    fn endpoint_state_label(&self) -> &'static str {
        if self.active_send.is_some() {
            return "Probing";
        }
        if self.last_cancelled_generation.is_some() {
            return "Cancelled";
        }
        match self.last_error.as_ref() {
            None | Some(ChatSendError::EndpointMissing { .. }) => "EndpointMissing",
            Some(ChatSendError::EmptyMessage) => "InputRequired",
            Some(ChatSendError::AlreadyInFlight { .. }) => "Probing",
            Some(ChatSendError::Transport { .. }) => "TransportError",
            Some(ChatSendError::HttpStatus { .. }) => "BackendRejected",
            Some(ChatSendError::ResponseContractMissing { .. }) => "ContractMissing",
        }
    }

    fn action_state_value(&self) -> String {
        let assistant_turn_count = self
            .turns
            .iter()
            .filter(|turn| turn.role == ChatRole::Assistant)
            .count();
        serde_json::json!({
            "schema": "handshake.runtime-chat-action-state/v1",
            "pane_author_id": RUNTIME_CHAT_PANEL_AUTHOR_ID,
            "focus_owner_author_id": self.focus_owner_author_id,
            "active_request_generation": self.active_generation(),
            "last_started_generation": self.next_send_generation,
            "terminal_request_generation": self.terminal_send_generation,
            "terminal_outcome": self.terminal_send_outcome,
            "turn_count": self.turns.len(),
            "assistant_turn_count": assistant_turn_count,
        })
        .to_string()
    }

    /// The input and its buttons; the buttons stand beside the input, or below it when the pane is too narrow.
    fn show_input_row(&mut self, ui: &mut egui::Ui, palette: &HsPalette, ready: bool) {
        let draft_ready = ready && !self.draft.trim().is_empty();
        let buttons = if self.active_generation().is_some() {
            2.0
        } else {
            1.0
        };
        let action_area = buttons * (ACTION_WIDTH + ui.spacing().item_spacing.x);
        let room = ui.available_width() - INPUT_FRAME_WIDTH;
        let below = room - action_area < MIN_INPUT_WIDTH;
        let input_width = if below {
            room.max(0.0)
        } else {
            room - action_area
        };
        ui.horizontal(|ui| {
            self.show_draft_input(ui, palette, input_width);
            if !below {
                self.show_send_buttons(ui, palette, draft_ready);
            }
        });
        if below {
            ui.horizontal_wrapped(|ui| self.show_send_buttons(ui, palette, draft_ready));
        }
    }

    fn show_turns(&self, ui: &mut egui::Ui, palette: &HsPalette) {
        // The answer that is being written stands where the complete one will stand.
        let written = self.route.as_ref().and_then(ChatRoute::written).map(|text| ChatTurn {
            role: ChatRole::Assistant,
            body: text.to_owned(),
        });
        for (index, turn) in self.turns.iter().chain(&written).enumerate() {
            let label = match turn.role {
                ChatRole::User => "You",
                ChatRole::Assistant => "Assistant",
                ChatRole::System => "System",
            };
            ui.horizontal_wrapped(|ui| {
                let role = ui.label(
                    egui::RichText::new(format!("{label}:"))
                        .strong()
                        .color(palette.text),
                );
                ui.ctx().accesskit_node_builder(role.id, |node| {
                    node.set_author_id(runtime_chat_turn_role_author_id(index));
                    node.set_label(format!("{label}:"));
                });
                let author_id = runtime_chat_turn_body_author_id(index);
                if turn.role == ChatRole::Assistant {
                    let finished = index < self.turns.len();
                    model_text(ui, &author_id, "", &turn.body, finished, Some(palette.text));
                } else {
                    let body = ui.label(egui::RichText::new(&turn.body).color(palette.text));
                    ui.ctx().accesskit_node_builder(body.id, |node| {
                        node.set_author_id(author_id);
                        node.set_label(turn.body.clone());
                    });
                }
            });
        }
    }

    /// The chat of a signed-in person: the model, the folder, the turns and the input.
    fn show_connected(&mut self, ui: &mut egui::Ui, palette: &HsPalette) {
        let Some(route) = &mut self.route else { return };
        route.show_choices(ui, palette);
        let ready = route.can_send();
        ui.add_space(8.0);
        // The turns take the room above the input row.
        let height = (ui.available_height() - 80.0).max(60.0);
        egui::ScrollArea::vertical()
            .id_salt("runtime-chat-turns")
            .max_height(height)
            .auto_shrink([false, true])
            .stick_to_bottom(true)
            .show(ui, |ui| self.show_turns(ui, palette));
        ui.add_space(8.0);
        self.show_input_row(ui, palette, ready);
        // The first look at the input reads the models; before that nothing is asked.
        let begins = self.focus_owner_author_id.as_deref() == Some(RUNTIME_CHAT_INPUT_AUTHOR_ID);
        if let Some(route) = &mut self.route {
            if begins {
                route.read_models_once();
            }
            if route.waits_for_an_answer() {
                ui.ctx()
                    .request_repaint_after(std::time::Duration::from_millis(250));
            }
        }
    }

    fn show_draft_input(&mut self, ui: &mut egui::Ui, palette: &HsPalette, input_width: f32) {
        let input = egui::Frame::new()
            .fill(palette.bg)
            .stroke(egui::Stroke::new(1.0_f32, palette.border))
            .inner_margin(egui::Margin::symmetric(6, 3))
            .show(ui, |ui| {
                ui.add_sized(
                    [input_width, 20.0_f32],
                    egui::TextEdit::singleline(&mut self.draft)
                        .id_salt(RUNTIME_CHAT_INPUT_AUTHOR_ID)
                        .hint_text("Message")
                        .text_color(palette.text)
                        .frame(false),
                )
            })
            .inner;
        ui.ctx().accesskit_node_builder(input.id, |node| {
            node.set_role(accesskit::Role::TextInput);
            node.set_author_id(RUNTIME_CHAT_INPUT_AUTHOR_ID.to_owned());
            node.set_label("Runtime Chat message".to_owned());
            node.set_value(self.draft.clone());
            node.add_action(accesskit::Action::Focus);
            node.add_action(accesskit::Action::SetValue);
        });
        let mut native_value = None;
        let mut native_focus = false;
        ui.input(|state| {
            native_focus = state
                .accesskit_action_requests(input.id, accesskit::Action::Click)
                .next()
                .is_some()
                || state
                    .accesskit_action_requests(input.id, accesskit::Action::Focus)
                    .next()
                    .is_some();
            for request in state.accesskit_action_requests(input.id, accesskit::Action::SetValue) {
                if let Some(accesskit::ActionData::Value(value)) = &request.data {
                    native_value = Some(value.to_string());
                }
            }
        });
        if native_focus {
            input.request_focus();
            self.focus_owner_author_id = Some(RUNTIME_CHAT_INPUT_AUTHOR_ID.to_owned());
            ui.ctx().request_repaint();
        }
        if input.has_focus() {
            self.focus_owner_author_id = Some(RUNTIME_CHAT_INPUT_AUTHOR_ID.to_owned());
        }
        if let Some(value) = native_value {
            self.draft = value;
            ui.ctx().request_repaint();
        }
    }

    fn show_send_buttons(&mut self, ui: &mut egui::Ui, palette: &HsPalette, draft_ready: bool) {
        let idle = self.active_generation().is_none();
        let send = ui.add_enabled(
            draft_ready && idle,
            egui::Button::new(egui::RichText::new("Send").color(palette.text))
                .fill(if draft_ready && idle {
                    palette.accent_soft
                } else {
                    palette.surface
                })
                .wrap_mode(egui::TextWrapMode::Extend)
                .min_size(egui::vec2(ACTION_WIDTH, 28.0_f32)),
        );
        ui.ctx().accesskit_node_builder(send.id, |node| {
            node.set_author_id(RUNTIME_CHAT_SEND_AUTHOR_ID.to_owned());
            node.set_label("Send Runtime Chat message".to_owned());
        });
        if send.clicked() && draft_ready && idle {
            self.focus_owner_author_id = Some(RUNTIME_CHAT_SEND_AUTHOR_ID.to_owned());
            let _ = self.send_current_message(Some(ui.ctx().clone()));
        }
        if self.active_generation().is_some() {
            let (name, label, enabled) = match &self.route {
                Some(route) => ("Stop", "Stop the answer", route.can_stop()),
                None => ("Cancel", "Cancel active Runtime Chat request", true),
            };
            let cancel = ui.add_enabled(
                enabled,
                egui::Button::new(egui::RichText::new(name).color(palette.text))
                    .fill(palette.surface)
                    .wrap_mode(egui::TextWrapMode::Extend)
                    .min_size(egui::vec2(ACTION_WIDTH, 28.0)),
            );
            ui.ctx().accesskit_node_builder(cancel.id, |node| {
                node.set_author_id(RUNTIME_CHAT_CANCEL_AUTHOR_ID.to_owned());
                node.set_label(label.to_owned());
            });
            if cancel.clicked() {
                self.focus_owner_author_id = Some(RUNTIME_CHAT_CANCEL_AUTHOR_ID.to_owned());
                ui.ctx().request_repaint();
                if let Some(route) = &mut self.route {
                    route.stop();
                    return;
                }
                self.last_cancelled_generation = self.cancel_active_send();
                self.terminal_send_generation = self.last_cancelled_generation;
                self.terminal_send_outcome = self
                    .last_cancelled_generation
                    .map(|_| "cancelled".to_owned());
                self.last_error = None;
            }
        }
    }

    pub fn show(&mut self, ui: &mut egui::Ui) {
        self.drain_deliveries();
        let palette = self.palette.clone();
        let connected = self.route.as_ref().map(ChatRoute::status_text);
        let endpoint_status = match connected {
            Some(_) => String::new(),
            None => self.endpoint_status_text(),
        };
        let status_text = connected.unwrap_or(RUNTIME_CHAT_NOT_CONNECTED);
        let endpoint_state = self.endpoint_state_label();
        let region = egui::Frame::new()
            .fill(palette.surface)
            .stroke(egui::Stroke::new(1.0_f32, palette.border))
            .inner_margin(egui::Margin::same(10))
            .show(ui, |ui| {
                ui.set_min_width(ui.available_width());
                ui.set_min_height(ui.available_height());
                ui.vertical(|ui| {
                    ui.heading(egui::RichText::new("Runtime Chat").color(palette.text));
                    let status = ui.label(egui::RichText::new(status_text).color(palette.text));
                    let open = ui.button("Open Operator Chat");
                    crate::accessibility::emit_interactive_node(
                        ui.ctx(),
                        open.id,
                        RUNTIME_CHAT_OPEN_OPERATOR_CHAT_AUTHOR_ID,
                    );
                    if open.clicked() {
                        self.open_operator_chat = true;
                    }
                    ui.add_space(8.0_f32);
                    if connected.is_some() {
                        self.show_connected(ui, &palette);
                    } else {
                        crate::waiting_items::details_fold(ui, "runtime-chat.details", |ui| {
                            ui.label(
                                egui::RichText::new(endpoint_state)
                                    .color(palette.error_text)
                                    .background_color(palette.error_bg),
                            );
                            ui.label(
                                egui::RichText::new(&endpoint_status).color(palette.text_subtle),
                            );
                            ui.add_space(8.0_f32);
                            self.show_input_row(ui, &palette, true);
                            ui.add_space(8.0);
                            self.show_turns(ui, &palette);
                            if let Some(err) = &self.last_error {
                                ui.add_space(6.0);
                                let err_text = match err.probed_path() {
                                    Some(path) => {
                                        format!(
                                            "{err}; probed {path}. No assistant turn was appended."
                                        )
                                    }
                                    None => err.to_string(),
                                };
                                ui.label(egui::RichText::new(err_text).color(palette.error_text));
                            }
                        });
                    }
                    let action_state = self.action_state_value();
                    ui.ctx().accesskit_node_builder(status.id, |node| {
                        node.set_role(accesskit::Role::Status);
                        node.set_author_id(RUNTIME_CHAT_STATUS_AUTHOR_ID.to_owned());
                        node.set_label(
                            format!("{status_text} {endpoint_status}")
                                .trim_end()
                                .to_owned(),
                        );
                        node.set_value(action_state);
                    });
                });
            });

        ui.ctx().accesskit_node_builder(region.response.id, |node| {
            node.set_role(accesskit::Role::Region);
            node.set_author_id(RUNTIME_CHAT_PANEL_AUTHOR_ID.to_owned());
            node.set_label("Runtime Chat".to_owned());
        });
    }
}

impl Drop for RuntimeChatPanel {
    fn drop(&mut self) {
        self.cancel_active_send();
    }
}

/// Pane factory that renders the shared Runtime Chat panel state.
pub struct ChatPaneFactory {
    panel: Arc<Mutex<RuntimeChatPanel>>,
}

impl ChatPaneFactory {
    pub fn new(panel: Arc<Mutex<RuntimeChatPanel>>) -> Self {
        Self { panel }
    }
}

impl PaneFactory for ChatPaneFactory {
    fn pane_type(&self) -> PaneType {
        PaneType::RuntimeChat
    }

    fn render(&self, ui: &mut egui::Ui, _ctx: &PaneRenderContext<'_>) {
        match self.panel.lock() {
            Ok(mut panel) => panel.show(ui),
            Err(_) => {
                ui.label("Runtime Chat unavailable: panel state lock poisoned");
            }
        }
    }

    fn accesskit_role(&self) -> accesskit::Role {
        accesskit::Role::Region
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::operator_chat_pane::{
        LaunchCell, ModelsCell, OperatorChatLaunchSelection, OperatorChatRoutingAction, RoutingCell, SelectionCell,
        OperatorChatCloudRow, OperatorChatModelInventory, TranscriptCell,
    };
    use crate::runtime_chat::live::{WrittenAnswer, WrittenCell};
    use egui_kittest::{kittest::NodeT, Harness};
    use uuid::Uuid;

    /// A model that has written its first words and waits.
    #[derive(Default)]
    struct WaitingModel {
        launched: Mutex<Option<(Uuid, LaunchCell)>>,
        stopped: Mutex<Vec<Uuid>>,
        /// What it has written so far; "The first words" when nothing is set.
        written: &'static str,
    }

    impl OperatorChatBackend for WaitingModel {
        fn fetch_models(&self, _: ModelsCell) {}
        fn record_selection(&self, _: OperatorChatLaunchSelection, _: Option<String>, _: SelectionCell) {}
        fn launch(
            &self, launch_id: Uuid, _: OperatorChatLaunchSelection, _: &str, _: &str, _: &str, _: Option<&str>,
            cell: LaunchCell,
        ) {
            *self.launched.lock().unwrap() = Some((launch_id, cell));
        }
        fn stop_launch(&self, launch_id: Uuid) {
            self.stopped.lock().unwrap().push(launch_id);
        }
        fn read_written_answer(&self, _: Uuid, cell: WrittenCell) {
            let text = if self.written.is_empty() { "The first words" } else { self.written };
            *cell.lock().unwrap() = Some(Ok(WrittenAnswer { text: text.to_owned(), end: None }));
        }
        fn fetch_transcript(&self, _: &str, _: TranscriptCell) {
            panic!("a stopped answer has no complete text");
        }
        fn routing_action(&self, _: OperatorChatRoutingAction, _: String, _: RoutingCell) {}
    }

    /// Only its list of models is asked for. A `None` is a list that could not be read.
    #[derive(Default)]
    struct ListedModels(Mutex<Option<OperatorChatModelInventory>>);

    impl OperatorChatBackend for ListedModels {
        fn fetch_models(&self, cell: ModelsCell) {
            *cell.lock().unwrap() = Some(self.0.lock().unwrap().clone().ok_or_else(|| "refused".to_owned()));
        }
        fn record_selection(&self, _: OperatorChatLaunchSelection, _: Option<String>, _: SelectionCell) {}
        fn launch(
            &self, _: Uuid, _: OperatorChatLaunchSelection, _: &str, _: &str, _: &str, _: Option<&str>, _: LaunchCell,
        ) {}
        fn fetch_transcript(&self, _: &str, _: TranscriptCell) {}
        fn routing_action(&self, _: OperatorChatRoutingAction, _: String, _: RoutingCell) {}
    }

    #[test]
    fn the_model_of_the_last_time_is_chosen_when_it_comes_later() {
        let models = Arc::new(ListedModels::default());
        let runtime = tokio::runtime::Builder::new_current_thread().build().expect("runtime");
        let mut panel = RuntimeChatPanel::new(
            RuntimeChatClient::new("http://127.0.0.1:0", runtime.handle().clone()).with_operator_chat(models.clone()),
            HsPalette::dark(),
        );
        let mut route = ChatRoute::new(models.clone());
        route.set_workspace(Some("workspace"));
        panel.route = Some(route);
        let mut harness = Harness::new_ui_state(
            |ui, panel: &mut RuntimeChatPanel| {
                let model = OperatorChatLaunchSelection::cli("a-model", "codex");
                if crate::person_view::chat(ui.ctx(), "runtime-chat") == Default::default() {
                    crate::person_view::keep_chat_model(ui.ctx(), "runtime-chat", &model, "My model");
                }
                panel.show(ui);
            },
            panel,
        );
        let shows = |harness: &Harness<'_, RuntimeChatPanel>, text: &str| {
            harness.root().children_recursive().any(|node| {
                let node = node.accesskit_node();
                node.label().or_else(|| node.value()).is_some_and(|label| label.contains(text))
            })
        };
        // The list cannot be read, then the provider is signed out, then it is signed in. Nobody presses anything.
        for (status, says, chosen) in [
            (None, "The models could not be read", false),
            (Some("logged_out"), "is not available any more", false),
            (Some("logged_in"), "Command line: Codex (a-model)", true),
        ] {
            *models.0.lock().unwrap() = status.map(|status| OperatorChatModelInventory {
                inventory_source: "operator_chat_backend".to_owned(),
                cloud_cli_bridge: vec![OperatorChatCloudRow {
                    provider: "codex".to_owned(),
                    model_id: "a-model".to_owned(),
                    label: "Codex".to_owned(),
                    status: status.to_owned(),
                }],
                ..Default::default()
            });
            if status.is_some() {
                std::thread::sleep(std::time::Duration::from_millis(3_100));
            }
            harness.run_steps(4);
            assert!(shows(&harness, says), "{says}");
            assert_eq!(shows(&harness, "Another model"), chosen);
        }
        assert!(!shows(&harness, "is not available any more"));
    }

    #[test]
    fn a_thinking_model_says_so_and_its_thoughts_are_no_answer() {
        let model = Arc::new(WaitingModel { written: "<think>\nLet me see.", ..WaitingModel::default() });
        let runtime = tokio::runtime::Builder::new_current_thread().build().expect("runtime");
        let mut panel = RuntimeChatPanel::new(
            RuntimeChatClient::new("http://127.0.0.1:0", runtime.handle().clone()).with_operator_chat(model.clone()),
            HsPalette::dark(),
        );
        panel.route = Some(ChatRoute::ready_for_test(model.clone()));
        panel.set_draft_for_test("Tell me something");
        panel.send_current_message_for_test().expect("the message is sent");

        let mut harness = Harness::new_ui_state(|ui, panel: &mut RuntimeChatPanel| panel.show(ui), panel);
        let has = |harness: &Harness<'_, RuntimeChatPanel>, author: &str| {
            harness.root().children_recursive().any(|node| node.accesskit_node().author_id() == Some(author))
        };
        let answer = runtime_chat_turn_body_author_id(1);
        let thinking = format!("{answer}.thinking");
        let end = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while !has(&harness, &thinking) {
            assert!(std::time::Instant::now() < end, "the thinking was never shown");
            std::thread::sleep(std::time::Duration::from_millis(20));
            harness.step();
        }
        assert!(!has(&harness, &answer), "the thoughts are not an answer");
        assert!(has(&harness, &format!("{answer}.thoughts")), "and can be opened");
    }

    #[test]
    fn the_first_words_are_shown_before_the_end_and_stop_ends_the_answer() {
        let model = Arc::new(WaitingModel::default());
        let runtime = tokio::runtime::Builder::new_current_thread().build().expect("runtime");
        let mut panel = RuntimeChatPanel::new(
            RuntimeChatClient::new("http://127.0.0.1:0", runtime.handle().clone()).with_operator_chat(model.clone()),
            HsPalette::dark(),
        );
        panel.route = Some(ChatRoute::ready_for_test(model.clone()));
        panel.set_draft_for_test("Tell me something");
        panel.send_current_message_for_test().expect("the message is sent");
        let (launch_id, launch) = model.launched.lock().unwrap().clone().expect("one launch");

        let mut harness = Harness::new_ui_state(|ui, panel: &mut RuntimeChatPanel| panel.show(ui), panel);
        let label = |harness: &Harness<'_, RuntimeChatPanel>, author: &str| {
            harness.root().children_recursive().find_map(|node| {
                let node = node.accesskit_node();
                (node.author_id() == Some(author)).then(|| node.label().unwrap_or_default())
            })
        };
        let answer = runtime_chat_turn_body_author_id(1);
        let end = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while label(&harness, &answer).is_none() {
            assert!(std::time::Instant::now() < end, "the first words never came");
            std::thread::sleep(std::time::Duration::from_millis(20));
            harness.step();
        }
        assert_eq!(label(&harness, &answer).as_deref(), Some("The first words"));
        assert!(harness.state().send_in_flight_for_test(), "the answer is not complete");

        harness
            .root()
            .children_recursive()
            .find(|node| node.accesskit_node().author_id() == Some(RUNTIME_CHAT_CANCEL_AUTHOR_ID))
            .expect("the Stop button")
            .click_accesskit();
        harness.step();
        harness.step();
        assert_eq!(*model.stopped.lock().unwrap(), [launch_id]);
        assert!(harness.state().send_in_flight_for_test(), "the backend has not ended it yet");
        *launch.lock().unwrap() = Some(Err("operator-chat request failed with status 409 Conflict (chat_stopped)".into()));
        harness.step();
        let panel = harness.state();
        assert!(!panel.send_in_flight_for_test());
        assert_eq!(panel.terminal_send_outcome.as_deref(), Some("cancelled"));
        let turns = panel.turns_for_test().iter().map(|turn| turn.body.as_str()).collect::<Vec<_>>();
        assert_eq!(turns, ["Tell me something", "The first words"]);
    }
}
