//! The egui host's MCP server: `mcp_wire::server` bound to egui, plus the divider witness protocol, which reads egui's
//! own paint callbacks and so stays here as the host's one protocol extension.

// The tests below read these through `use super::*`.

use std::sync::{Arc, Mutex};

use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;
use tokio::sync::watch;

use mcp_wire::{BoxFuture, ExtensionDispatch, ExtensionReply};

use crate::accessibility::UiTreeSnapshot;
use crate::mcp::action::ActionChannel;
use crate::mcp::attribution::ActionLog;
use crate::mcp::binding::{self, McpBinding};
use crate::mcp::host::EguiHost;
use crate::mcp::leases::LeaseRegistry;
use crate::mcp::screenshot::{capture_handshake_window, ScreenshotError, ScreenshotResult};
use crate::mcp::session::{McpSession, SwarmSafetyState};
use crate::mcp::tools::{
    McpRequest, McpResponse, SessionToken, ERR_INVALID_PARAMS, ERR_RATE_LIMITED,
};

pub use mcp_wire::server::*;

pub type SwarmMcpServer = mcp_wire::server::SwarmMcpServer<EguiHost>;
pub type ArgusDurabilityBinding = mcp_wire::server::ArgusDurabilityBinding<EguiHost>;
pub type SharedArgusDurabilityBinding = mcp_wire::server::SharedArgusDurabilityBinding<EguiHost>;
pub(crate) type ServerState = mcp_wire::server::ServerState<EguiHost>;
pub(crate) type PendingDurableReceipt = mcp_wire::server::PendingDurableReceipt<EguiHost>;

pub(crate) const DIVIDER_WITNESS_METHOD: &str = "argus.divider_witness";

pub(crate) struct ConnectionDividerWitness {
    id: uuid::Uuid,
    agent_id: String,
    agent_label: String,
    epoch: u64,
    revision: u64,
    privacy: super::argus::WindowCaptureTicket,
    pub(crate) capture: super::screenshot::divider_frame::DividerWitness,
}

#[derive(serde::Deserialize)]
#[serde(tag = "phase", rename_all = "snake_case", deny_unknown_fields)]
enum DividerWitnessParams {
    Arm {
        window_id: String,
        window_epoch: u64,
        expected_revision: u64,
        axis: String,
    },
    Finish {
        window_id: String,
        window_epoch: u64,
        expected_revision: u64,
        witness_id: uuid::Uuid,
    },
}

struct DividerReply {
    deadline: std::time::Instant,
    epoch: u64,
    privacy: super::argus::WindowCaptureTicket,
    id: serde_json::Value,
    result: serde_json::Value,
}

fn divider_expired() -> std::io::Error {
    std::io::Error::new(std::io::ErrorKind::TimedOut, "Divider witness deadline expired")
}

fn divider_connection_error(message: impl Into<String>) -> std::io::Error {
    std::io::Error::new(std::io::ErrorKind::PermissionDenied, message.into())
}

fn validate_divider_delivery(
    privacy: &super::argus::WindowCaptureTicket,
    epoch: u64,
    deadline: std::time::Instant,
) -> std::io::Result<()> {
    if std::time::Instant::now() >= deadline {
        return Err(divider_expired());
    }
    privacy.validate_main_window_epoch(epoch).map_err(divider_connection_error)?;
    if std::time::Instant::now() >= deadline {
        return Err(divider_expired());
    }
    Ok(())
}

pub(crate) async fn dispatch_divider_witness(
    request: &McpRequest,
    session: &McpSession,
    safety: &SwarmSafetyState,
    owned: &mut Option<ConnectionDividerWitness>,
) -> std::io::Result<ExtensionDispatch> {
    use super::argus::MAIN_WINDOW_ID;
    use super::screenshot::divider_frame::DividerAxis;
    use super::tools::{McpError, ERR_UNAUTHORIZED};

    let reject = |code, message: String| Ok(ExtensionDispatch::Rejected(McpResponse::error(
        request.id.clone(), McpError::general(code, message),
    )));
    if !safety.token.matches(&request.session_token) {
        return reject(ERR_UNAUTHORIZED, "Unauthorized".to_owned());
    }
    let Some(windows) = &safety.windows else {
        return reject(ERR_INVALID_PARAMS, "Divider witness requires a registered live window".to_owned());
    };
    let params = match serde::Deserialize::deserialize(&request.params) {
        Ok(params) => params,
        Err(error) => return reject(ERR_INVALID_PARAMS, format!("Invalid divider witness selectors: {error}")),
    };
    match params {
        DividerWitnessParams::Arm { window_id, window_epoch, expected_revision, axis } => {
            if owned.is_some() {
                return Err(divider_connection_error("This connection already owns a divider witness"));
            }
            if window_id != MAIN_WINDOW_ID {
                return reject(ERR_INVALID_PARAMS, "Divider witness requires the explicit main window".to_owned());
            }
            let axis = match axis.as_str() {
                "horizontal" => DividerAxis::Horizontal,
                "vertical" => DividerAxis::Vertical,
                _ => return reject(ERR_INVALID_PARAMS, "Divider axis must be horizontal or vertical".to_owned()),
            };
            let window = match windows.get(MAIN_WINDOW_ID) {
                Ok(window) => window,
                Err(error) => return reject(ERR_INVALID_PARAMS, error),
            };
            let privacy = match windows.admit_capture(&window, expected_revision) {
                Ok(ticket) => ticket,
                Err(error) => return reject(ERR_INVALID_PARAMS, error),
            };
            if let Err(error) = privacy.validate_main_window_epoch(window_epoch) {
                return reject(ERR_INVALID_PARAMS, error);
            }
            let ctx = match super::screenshot::divider_live_root_context(&window) {
                Ok(ctx) => ctx,
                Err(error) => return reject(ERR_INVALID_PARAMS, error),
            };
            let mut capture = match windows.divider_witness.witness.arm(privacy.clone(), window_epoch, axis) {
                Ok(capture) => capture,
                Err(error) => return reject(ERR_INVALID_PARAMS, error),
            };
            let deadline = capture.deadline();
            ctx.request_repaint_of(egui::ViewportId::ROOT);
            capture.ready().await.map_err(divider_connection_error)?;
            validate_divider_delivery(&privacy, window_epoch, deadline)?;
            let id = uuid::Uuid::new_v4();
            let result = serde_json::json!({
                "status": "ready", "window_id": MAIN_WINDOW_ID, "window_epoch": window_epoch,
                "admitted_revision": expected_revision, "witness_id": id,
            });
            *owned = Some(ConnectionDividerWitness {
                id, agent_id: session.agent_id().to_owned(), agent_label: session.agent_label().to_owned(),
                epoch: window_epoch, revision: expected_revision, privacy: privacy.clone(), capture,
            });
            Ok(ExtensionDispatch::Reply(Box::new(DividerReply { deadline, epoch: window_epoch, privacy, id: request.id.clone(), result })))
        }
        DividerWitnessParams::Finish { window_id, window_epoch, expected_revision, witness_id } => {
            let Some(witness) = owned.take() else {
                return reject(ERR_INVALID_PARAMS, "This connection has no armed divider witness".to_owned());
            };
            if window_id != MAIN_WINDOW_ID || witness.epoch != window_epoch
                || witness.revision != expected_revision || witness.id != witness_id
                || witness.agent_id != session.agent_id() || witness.agent_label != session.agent_label()
            {
                return Err(divider_connection_error("Divider witness owner or selectors changed"));
            }
            let deadline = witness.capture.deadline();
            validate_divider_delivery(&witness.privacy, window_epoch, deadline)?;
            let result = witness.capture.finish().await.map_err(divider_connection_error)?;
            let (returned_deadline, value) = result.into_response().map_err(divider_connection_error)?;
            if returned_deadline != deadline {
                return Err(divider_connection_error("Divider witness deadline changed"));
            }
            Ok(ExtensionDispatch::Reply(Box::new(DividerReply {
                deadline, epoch: window_epoch, privacy: witness.privacy, id: request.id.clone(), result: value,
            })))
        }
    }
}

async fn write_divider_reply<W: tokio::io::AsyncWrite + Unpin + ?Sized>(
    writer: &mut W,
    reply: DividerReply,
) -> std::io::Result<()> {
    use std::{future::poll_fn, pin::Pin, task::Poll};

    let DividerReply { deadline, epoch, privacy, id, result } = reply;
    validate_divider_delivery(&privacy, epoch, deadline)?;
    let mut encoding = tokio::task::spawn_blocking(move || {
        #[derive(serde::Serialize)]
        struct Envelope { jsonrpc: &'static str, id: serde_json::Value, result: serde_json::Value }
        let mut bytes = serde_json::to_vec(&Envelope { jsonrpc: "2.0", id, result })
            .map_err(std::io::Error::other)?;
        bytes.push(b'\n');
        Ok::<_, std::io::Error>(bytes)
    });
    let bytes = match tokio::time::timeout_at(deadline.into(), &mut encoding).await {
        Ok(result) => result.map_err(std::io::Error::other)??,
        Err(_) => {
            encoding.abort();
            return Err(divider_expired());
        }
    };
    tokio::time::timeout_at(deadline.into(), async {
        let mut rest = bytes.as_slice();
        while !rest.is_empty() {
            let count = poll_fn(|cx| {
                if let Err(error) = validate_divider_delivery(&privacy, epoch, deadline) {
                    return Poll::Ready(Err(error));
                }
                Pin::new(&mut *writer).poll_write(cx, rest)
            }).await?;
            if count == 0 {
                return Err(std::io::ErrorKind::WriteZero.into());
            }
            rest = &rest[count..];
        }
        poll_fn(|cx| {
            if let Err(error) = validate_divider_delivery(&privacy, epoch, deadline) {
                return Poll::Ready(Err(error));
            }
            Pin::new(&mut *writer).poll_flush(cx)
        }).await?;
        validate_divider_delivery(&privacy, epoch, deadline)
    }).await.map_err(|_| divider_expired())?
}

impl ExtensionReply for DividerReply {
    fn write<'a>(
        self: Box<Self>,
        writer: &'a mut (dyn tokio::io::AsyncWrite + Unpin + Send),
    ) -> BoxFuture<'a, std::io::Result<()>> {
        Box::pin(async move { write_divider_reply(writer, *self).await })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn workspace_activation_readback_is_explicit_read_only_and_alias_consistent() {
        let mut request = McpRequest { id: serde_json::json!(1), method:"argus.inspect".into(),
            params:serde_json::json!({}),session_token:String::new() };
        assert_eq!(workspace_activation_readback_requested(&request), Ok(false));
        request.params = serde_json::json!({"include_workspace_activation_readback":false});
        assert_eq!(workspace_activation_readback_requested(&request), Ok(false));
        for method in ["argus.inspect", "list_widgets"] {
            request.method = method.into();
            request.params = serde_json::json!({"include_workspace_activation_readback":true});
            assert_eq!(workspace_activation_readback_requested(&request), Ok(true));
        }
        for method in ["argus.click", "click_widget", "argus.set_value", "set_value", "argus.screenshot", "unknown"] {
            request.method = method.into();
            assert!(workspace_activation_readback_requested(&request).is_err());
        }
        request.method = "argus.inspect".into();
        for invalid in [serde_json::Value::Null, serde_json::json!(1), serde_json::json!("true"), serde_json::json!({})] {
            request.params = serde_json::json!({"include_workspace_activation_readback":invalid});
            assert!(workspace_activation_readback_requested(&request).is_err());
        }
    }
    use crate::accessibility::{UiTreeNode, UiTreeSnapshot};

    fn snap() -> UiTreeSnapshot {
        let button = UiTreeNode {
            id: "btn".to_owned(),
            author_id: Some("btn".to_owned()),
            node_id: 10,
            role: "Button".to_owned(),
            label: Some("Go".to_owned()),
            value: None,
            disabled: false,
            actions: vec!["Click".to_owned(), "Focus".to_owned()],
            bounds: None,
            children: Vec::new(),
        };
        let root = UiTreeNode {
            id: "node:1".to_owned(),
            author_id: None,
            node_id: 1,
            role: "Window".to_owned(),
            label: None,
            value: None,
            disabled: false,
            actions: Vec::new(),
            bounds: None,
            children: vec![button],
        };
        UiTreeSnapshot {
            root,
            captured_at_utc: "0Z".to_owned(),
            viewport: None,
            widget_count: 2,
        }
    }

    fn test_state(token: &str) -> ServerState {
        let safety = SwarmSafetyState::new(
            SessionToken::from_hex(token),
            Arc::new(Mutex::new(snap())),
            Arc::new(Mutex::new(ActionChannel::new())),
        );
        ServerState {
            safety,
            capture: Arc::new(|| Ok(crate::mcp::screenshot::screenshot_from_png(b"foobar", 4, 3))),
            connection_counter: Arc::new(std::sync::atomic::AtomicU64::new(1)),
            attribute_each_connection: true,
            durability: Arc::new(Mutex::new(None)),
            pending_receipts: Arc::new(Mutex::new(std::collections::HashMap::new())),
            receipt_slots: Arc::new(tokio::sync::Semaphore::new(crate::mcp::action::DEFAULT_ACTION_CAPACITY)),
            diagnostic_owner: Arc::new(Mutex::new(None)),
        }
    }

    #[tokio::test]
    async fn handle_line_dispatches_authed_list_widgets() {
        let state = test_state("secret-token-1234567890");
        let session = state.safety.session();
        let mut limiter = RateLimiter::new(MAX_REQUESTS_PER_SEC);
        let line = r#"{"jsonrpc":"2.0","id":1,"method":"argus.inspect","params":{},"session_token":"secret-token-1234567890"}"#;
        let resp = handle_line(line, &state, &session, &mut limiter).await;
        assert_eq!(resp["result"]["widget_count"], 2);
        assert_eq!(resp["result"]["root"]["role"], "Window");
    }

    #[tokio::test]
    async fn handle_line_rejects_bad_token_over_wire_shape() {
        let state = test_state("secret-token-1234567890");
        let session = state.safety.session();
        let mut limiter = RateLimiter::new(MAX_REQUESTS_PER_SEC);
        let line = r#"{"jsonrpc":"2.0","id":2,"method":"list_widgets","params":{},"session_token":"WRONG"}"#;
        let resp = handle_line(line, &state, &session, &mut limiter).await;
        assert_eq!(resp["error"]["code"], -32001);
        assert_eq!(resp["error"]["message"], "Unauthorized");
        assert!(resp.get("result").is_none());
    }

    #[tokio::test]
    async fn handle_line_click_enqueues_into_shared_channel_and_attributes() {
        let state = test_state("secret-token-1234567890");
        let session = state.safety.session();
        let mut limiter = RateLimiter::new(MAX_REQUESTS_PER_SEC);
        let line = r#"{"jsonrpc":"2.0","id":3,"method":"argus.click","params":{"target":"btn"},"session_token":"secret-token-1234567890","agent_label":"caller-display-label"}"#;
        let resp = handle_line(line, &state, &session, &mut limiter).await;
        assert_eq!(resp["result"]["queued"], true);
        // MAJOR #2 / AC#2: the success result carries the acting agent_id over the wire shape.
        assert_eq!(
            resp["result"]["agent_id"],
            session.agent_id(),
            "the click result is stamped with the acting agent_id"
        );
        assert_eq!(
            state.safety.channel.lock().unwrap().pending(),
            1,
            "action landed in the shared channel"
        );
        // MT-028: the click is attributed in the shared log with this connection's agent_id.
        let entries = state.safety.log().drain_log();
        assert_eq!(
            entries.len(),
            1,
            "the click is recorded in the attribution log"
        );
        assert_eq!(entries[0].agent_id, session.agent_id());
        assert_eq!(entries[0].target_key, "btn");
        assert_eq!(entries[0].agent_label, "caller-display-label");
        assert_eq!(resp["result"]["agent_label"], "caller-display-label");
        for invalid in [
            serde_json::Value::Null,
            serde_json::json!(1),
            serde_json::json!(""),
            serde_json::json!("contains space"),
            serde_json::json!("nonascii-\u{e9}"),
            serde_json::json!("a".repeat(97)),
        ] {
            let mut request: serde_json::Value = serde_json::from_str(line).unwrap();
            request["agent_label"] = invalid;
            let rejected = handle_line(&request.to_string(), &state, &session, &mut limiter).await;
            assert_eq!(rejected["error"]["code"], ERR_INVALID_PARAMS);
            assert!(rejected["error"]["message"].as_str().unwrap().contains("agent_label"));
            assert_eq!(state.safety.channel.lock().unwrap().pending(), 1);
            let retained = state.safety.log().drain_log();
            assert_eq!(retained.len(), entries.len());
            assert_eq!(retained[0].agent_id, entries[0].agent_id);
            assert_eq!(retained[0].agent_label, entries[0].agent_label);
            assert_eq!(retained[0].target_key, entries[0].target_key);
        }
    }

    #[tokio::test]
    async fn changed_label_retry_preserves_original_pending_receipt_before_cleanup() {
        let token = "secret-token-1234567890";
        let mut state = test_state(token);
        state.safety.windows = Some(super::super::argus::WindowSnapshotRegistry::new(
            state.safety.snapshot.clone(),
            state.safety.channel.clone(),
        ));
        let session = state.safety.session_for_client("component-client");
        let action_id = format!("argus-action-{}", uuid::Uuid::now_v7());
        // This local fixture has no account, grant, signing key, transport or authentic durable proof.
        let binding = ArgusDurabilityBinding {
            generation: 1,
            diagnostics_session_id: uuid::Uuid::now_v7(),
            client: crate::backend_client::ArgusActionReceiptClient::new("http://component-only.invalid"),
            signing_secret: Arc::new(|| None),
        };
        let envelope = crate::backend_client::ArgusActionReceiptEnvelope {
            diagnostics_session_id: binding.diagnostics_session_id,
            action_id: action_id.clone(),
            action: "argus.click".to_owned(),
            connection_id: session.agent_id().to_owned(),
            agent_id: session.agent_id().to_owned(),
            agent_label: "original-display-label".to_owned(),
            window_id: "main".to_owned(),
            author_id: "btn".to_owned(),
            before_revision: 0,
            after_revision: Some(1),
            status: "applied".to_owned(),
            proof: "component-only-opaque-proof-not-a-signature".to_owned(),
        };
        let original_envelope = serde_json::to_value(&envelope).unwrap();
        let original_value = serde_json::json!({
            "action_id": action_id,
            "agent_label": "original-display-label",
            "durability_error": "component-only pending receipt",
        });
        let reservation = state.receipt_slots.clone().try_acquire_owned().unwrap();
        let available_permits = state.receipt_slots.available_permits();
        state.pending_receipts.lock().unwrap().insert(action_id.clone(), PendingDurableReceipt {
            envelope,
            binding,
            receipt_value: original_value.clone(),
            reservation: Some(reservation),
        });
        let request = serde_json::json!({
            "jsonrpc": "2.0", "id": 18, "method": "argus.click",
            "session_token": token, "client_session_id": "component-client",
            "agent_label": "replacement-display-label",
            "params": { "window_id": "main", "action_id": action_id, "target": "btn", "expected_revision": 0 },
        });
        let response = handle_line(
            &request.to_string(), &state, &session, &mut RateLimiter::new(MAX_REQUESTS_PER_SEC),
        ).await;
        assert_eq!(response["id"], 18);
        assert_eq!(response["error"]["code"], ERR_INVALID_PARAMS);
        assert_eq!(response["error"]["message"], "agent_label does not match the original pending action; no reconciliation dispatched");
        assert!(response.get("result").is_none());
        let pending = state.pending_receipts.lock().unwrap();
        assert_eq!(pending.len(), 1);
        let original = pending.get(&action_id).unwrap();
        assert_eq!(serde_json::to_value(&original.envelope).unwrap(), original_envelope);
        assert_eq!(original.receipt_value, original_value);
        assert!(original.reservation.is_some());
        assert_eq!(state.receipt_slots.available_permits(), available_permits);
        assert_eq!(state.safety.channel.lock().unwrap().pending(), 0);
        assert!(state.safety.log().drain_log().is_empty());
    }

    #[tokio::test]
    async fn stable_client_session_id_survives_connection_replacement() {
        let state = test_state("secret-token-1234567890");
        let line = r#"{"jsonrpc":"2.0","id":1,"method":"argus.click","params":{"target":"btn"},"session_token":"secret-token-1234567890","client_session_id":"agent-alpha"}"#;

        let first_connection = state.safety.session_for_connection(1);
        let first = handle_line(
            line,
            &state,
            &first_connection,
            &mut RateLimiter::new(MAX_REQUESTS_PER_SEC),
        )
        .await;
        let stable_id = first["result"]["agent_id"]
            .as_str()
            .expect("first response carries stable agent id")
            .to_owned();
        assert!(stable_id.ends_with(":client:agent-alpha"));
        state.safety.channel.lock().unwrap().drain_into_events();

        let second_connection = state.safety.session_for_connection(2);
        let second = handle_line(
            line,
            &state,
            &second_connection,
            &mut RateLimiter::new(MAX_REQUESTS_PER_SEC),
        )
        .await;
        assert_eq!(second["result"]["agent_id"], stable_id);
        let entries = state.safety.log().drain_log();
        assert_eq!(entries.len(), 2);
        assert!(entries.iter().all(|entry| entry.agent_id == stable_id));
    }

    #[tokio::test]
    async fn buffered_request_is_not_dispatched_after_shutdown_is_durable() {
        use tokio::io::AsyncWriteExt as _;

        let state = test_state("secret-token-1234567890");
        let (mut client, server) = tokio::io::duplex(4096);
        client
            .write_all(
                b"{\"jsonrpc\":\"2.0\",\"id\":9,\"method\":\"argus.click\",\"params\":{\"target\":\"btn\"},\"session_token\":\"secret-token-1234567890\"}\n",
            )
            .await
            .expect("buffer complete request before shutdown");

        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        shutdown_tx
            .send(true)
            .expect("publish durable shutdown while request is buffered");
        serve_connection(server, state.clone(), shutdown_rx)
            .await
            .expect("connection exits cleanly");

        assert_eq!(
            state.safety.channel.lock().unwrap().pending(),
            0,
            "a request buffered before durable shutdown must never dispatch"
        );
    }

    #[tokio::test]
    async fn handle_line_invalid_json_is_minus_32602() {
        let state = test_state("secret-token-1234567890");
        let session = state.safety.session();
        let mut limiter = RateLimiter::new(MAX_REQUESTS_PER_SEC);
        let resp = handle_line("not json at all", &state, &session, &mut limiter).await;
        assert_eq!(resp["error"]["code"], -32602);
    }

    #[test]
    fn rate_limiter_rejects_burst_beyond_capacity() {
        let mut rl = RateLimiter::new(5);
        let mut allowed = 0;
        for _ in 0..20 {
            if rl.allow() {
                allowed += 1;
            }
        }
        // The bucket starts full at capacity (5) and barely refills within a tight loop, so far fewer
        // than 20 are allowed.
        assert!(allowed <= 6, "burst was rate-limited; allowed {allowed}");
        assert!(
            allowed >= 5,
            "the initial full bucket is honored; allowed {allowed}"
        );
    }

    fn fixture_capture_result() -> ScreenshotResult {
        use image::ImageEncoder;
        let mut png = Vec::new();
        image::codecs::png::PngEncoder::new(&mut png)
            .write_image(&[0; 4 * 3 * 4], 4, 3, image::ExtendedColorType::Rgba8).unwrap();
        crate::mcp::screenshot::screenshot_from_png(&png, 4, 3)
    }

    fn registered_capture_state() -> (ServerState, crate::mcp::argus::WindowSnapshotRegistry, u64) {
        let mut state = test_state("secret-token-1234567890");
        let windows = crate::mcp::argus::WindowSnapshotRegistry::new(
            state.safety.snapshot.clone(), state.safety.channel.clone());
        windows.note_root_publication_locked(None);
        let revision = windows.list()[0].revision;
        state.safety.windows = Some(windows.clone());
        (state, windows, revision)
    }

    async fn registered_screenshot(state: &ServerState, revision: u64) -> serde_json::Value {
        let session = state.safety.session();
        let line = serde_json::json!({
            "jsonrpc": "2.0", "id": 71, "method": "argus.screenshot",
            "params": {"window_id": "main", "expected_revision": revision},
            "session_token": "secret-token-1234567890",
            "client_session_id": "capture-regression", "agent_label": "capture-regression",
        }).to_string();
        handle_line(&line, state, &session, &mut RateLimiter::new(MAX_REQUESTS_PER_SEC)).await
    }

    #[tokio::test]
    async fn screenshot_next_publication_succeeds_with_truthful_revision_association() {
        let (mut state, windows, before) = registered_capture_state();
        state.capture = Arc::new(move || {
            windows.note_root_publication_locked(None);
            Ok(fixture_capture_result())
        });
        let response = registered_screenshot(&state, before).await;
        assert!(response.get("error").is_none(), "{response}");
        let value = &response["result"];
        assert_eq!(value["admitted_revision"], before);
        assert_eq!(value["publication_revision"], before + 1);
        assert_eq!(value["revision"], before + 1, "legacy revision remains a UI-publication CAS value");
        assert!(value["captured_revision"].is_null(), "the capture API provides no exact UI-image revision");
        assert_eq!(value["width"], 4);
        assert_eq!(value["height"], 3);
    }

    #[tokio::test]
    async fn screenshot_initial_stale_revision_does_not_start_capture() {
        let (mut state, windows, before) = registered_capture_state();
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let observed = calls.clone();
        state.capture = Arc::new(move || {
            observed.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(fixture_capture_result())
        });
        windows.note_root_publication_locked(None);
        let response = registered_screenshot(&state, before).await;
        assert_eq!(response["error"]["code"], ERR_INVALID_PARAMS);
        assert!(response["error"]["message"].as_str().unwrap().contains("revision is stale"));
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn screenshot_privacy_retirement_and_republish_rejects_in_flight_capture() {
        let (mut state, windows, before) = registered_capture_state();
        assert!(state.durability.lock().unwrap().is_none(), "privacy fencing must work without a durable account binding");
        state.capture = Arc::new(move || {
            windows.retire_capture_context();
            windows.note_root_publication_locked(None);
            Ok(fixture_capture_result())
        });
        let response = registered_screenshot(&state, before).await;
        assert_eq!(response["error"]["code"], crate::mcp::tools::ERR_TOOL_FAILED);
        assert!(response.get("result").is_none(), "no image escapes the retired privacy context");
    }

    #[tokio::test]
    async fn screenshot_window_close_during_capture_rejects_image() {
        let (mut state, windows, before) = registered_capture_state();
        state.capture = Arc::new(move || {
            windows.begin_close(crate::mcp::argus::MAIN_WINDOW_ID);
            Ok(fixture_capture_result())
        });
        let response = registered_screenshot(&state, before).await;
        assert_eq!(response["error"]["code"], crate::mcp::tools::ERR_TOOL_FAILED);
        assert!(response.get("result").is_none());
    }


    #[tokio::test]
    async fn screenshot_account_revocation_without_reset_rejects_in_flight_image() {
        let (mut state, windows, _) = registered_capture_state();
        let account = crate::local_account::mock_account_context("http://127.0.0.1:9911");
        windows.bind_capture_owner(Some(account.clone()), "workspace");
        windows.note_root_publication_locked(None);
        let before = windows.list()[0].revision;
        state.capture = Arc::new(move || {
            // The blocking capture worker sees the same revocation guard as the real authority client.
            // No UI reset or registry retirement occurs before this ordinary publication.
            account.invalidate();
            windows.note_root_publication_locked(None);
            Ok(fixture_capture_result())
        });
        let response = registered_screenshot(&state, before).await;
        assert_eq!(response["error"]["code"], crate::mcp::tools::ERR_TOOL_FAILED);
        assert!(response.get("result").is_none());
    }


    async fn selectorless_screenshot(state: &ServerState, method: &str) -> serde_json::Value {
        let session = state.safety.session();
        let line = serde_json::json!({
            "jsonrpc": "2.0", "id": 72, "method": method, "params": {},
            "session_token": "secret-token-1234567890",
            "client_session_id": "capture-regression", "agent_label": "capture-regression",
        }).to_string();
        handle_line(&line, state, &session, &mut RateLimiter::new(MAX_REQUESTS_PER_SEC)).await
    }

    #[tokio::test]
    async fn selectorless_screenshot_aliases_admit_current_main_without_new_wire_requirements() {
        for method in [crate::mcp::argus::ARGUS_SCREENSHOT_METHOD, crate::mcp::argus::LEGACY_SCREENSHOT_METHOD] {
            let (mut state, windows, _) = registered_capture_state();
            state.capture = Arc::new(move || {
                windows.note_root_publication_locked(None);
                Ok(fixture_capture_result())
            });
            let response = selectorless_screenshot(&state, method).await;
            assert!(response.get("error").is_none(), "{response}");
            assert_eq!(response["result"]["window_id"], crate::mcp::argus::MAIN_WINDOW_ID);
            assert_eq!(response["result"]["width"], 4);
            assert_eq!(response["result"]["height"], 3);
            assert!(response["result"]["captured_revision"].is_null());
            assert!(response["result"]["publication_revision"].as_u64().unwrap()
                > response["result"]["admitted_revision"].as_u64().unwrap());
        }
    }

    #[tokio::test]
    async fn selectorless_screenshot_aliases_cannot_bypass_retirement_and_republication() {
        for method in [crate::mcp::argus::ARGUS_SCREENSHOT_METHOD, crate::mcp::argus::LEGACY_SCREENSHOT_METHOD] {
            let (mut state, windows, _) = registered_capture_state();
            state.capture = Arc::new(move || {
                windows.retire_capture_context();
                windows.note_root_publication_locked(None);
                Ok(fixture_capture_result())
            });
            let response = selectorless_screenshot(&state, method).await;
            assert_eq!(response["error"]["code"], crate::mcp::tools::ERR_TOOL_FAILED);
            assert!(response.get("result").is_none(), "a missing selector cannot bypass the production privacy ticket");
        }
    }

}
