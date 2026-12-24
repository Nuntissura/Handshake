//! WP-KERNEL-012 MT-098: Runtime Chat pane mounted beside the native editor work surface.
//!
//! For a signed-in person the pane sends through the same routes as Operator Chat
//! (`POST /operator-chat/launch`, then `GET /operator-chat/transcript/:run_id`), shows what the model has written so far
//! (`GET /operator-chat/launch/:launch_id/answer`) and then the stored answer.
//! Without a sign-in the production client probes `POST /chat` through the local HTTP transport and maps
//! handshake_core's real 404 fallback to the typed [`ChatSendError::EndpointMissing`] blocker. It never
//! fabricates an assistant turn or misuses Flight Recorder runtime-chat event ingestion as a chat backend.

pub mod live;
mod panel;
mod route;

pub use panel::{
    runtime_chat_turn_body_author_id, runtime_chat_turn_role_author_id, ChatPaneFactory, ChatRole,
    ChatSendError, ChatTurn, RuntimeChatClient, RuntimeChatPanel, RUNTIME_CHAT_CANCEL_AUTHOR_ID,
    RUNTIME_CHAT_INPUT_AUTHOR_ID, RUNTIME_CHAT_OPEN_OPERATOR_CHAT_AUTHOR_ID,
    RUNTIME_CHAT_PANEL_AUTHOR_ID, RUNTIME_CHAT_SEND_AUTHOR_ID, RUNTIME_CHAT_STATUS_AUTHOR_ID,
};
