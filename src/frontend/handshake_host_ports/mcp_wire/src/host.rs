//! What the wire port needs from a host on top of the action port: the account and workspace owners, durable action
//! receipts, the windows it captures and draws, the running app's diagnostics, and one connection-owned protocol
//! extension. Every method names something the egui host did inline before the move.

use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Instant;

use action_port::ActionHost;
use frame_capture::{ScreenshotError, ScreenshotResult};
use semantic_snapshot::WindowGeometry;
use tokio::io::AsyncWrite;
use uuid::Uuid;

use crate::argus::{RegisteredWindow, WindowCaptureTicket, WindowSnapshotRegistry, MAIN_WINDOW_ID};
use crate::diagnostics::{ArgusOperation, ArgusOutcome};
use crate::session::{McpSession, SwarmSafetyState};
use crate::tools::{McpError, McpRequest, McpResponse, ERR_INVALID_PARAMS, ERR_UNAUTHORIZED};

pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// The fields of one durable action receipt, as the server knows them.
#[derive(Clone, Copy, Debug)]
pub struct ReceiptFields<'a> {
    pub diagnostics_session_id: Uuid,
    pub action_id: &'a str,
    pub action: &'a str,
    pub connection_id: &'a str,
    pub agent_id: &'a str,
    pub agent_label: &'a str,
    pub window_id: &'a str,
    pub author_id: &'a str,
    pub before_revision: u64,
    pub after_revision: Option<u64>,
    pub status: &'a str,
}

/// What a host knows about its signed diagnostics owner. The server checks it against its own process identity.
#[derive(Clone, Debug)]
pub struct OwnerFacts {
    pub session_id: String,
    pub ring_path: PathBuf,
    /// The session is the process's current one and it has a ring writer.
    pub session_is_current: bool,
    /// The values of the watcher's signed ready handshake.
    pub signed_session_id: Uuid,
    pub signed_parent_pid: u32,
    pub signed_watcher_pid: u32,
    /// The process id of the watcher child the host started.
    pub watcher_child_pid: u32,
    pub signed_parent_creation_time_100ns: u64,
    pub signed_process_instance_id: Uuid,
    pub signed_ring_version: u32,
    pub signed_record_size: u32,
}

/// The reply of a connection-owned extension request. The host writes it itself, so it can bound the delivery.
pub trait ExtensionReply: Send {
    fn write<'a>(
        self: Box<Self>,
        writer: &'a mut (dyn AsyncWrite + Unpin + Send),
    ) -> BoxFuture<'a, std::io::Result<()>>;
}

pub enum ExtensionDispatch {
    /// An ordinary JSON-RPC response; the connection stays ordinary.
    Rejected(McpResponse),
    /// The extension's own reply.
    Reply(Box<dyn ExtensionReply>),
}

pub const DIVIDER_WITNESS_METHOD: &str = "argus.divider_witness";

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

pub enum DividerAxis {
    Horizontal,
    Vertical,
}

/// Only the renderer can arm a witness. Finish consumes the same connection's witness.
pub enum DividerAdmission<H: WireHost, W> {
    Rejected(McpResponse),
    Arm {
        window: RegisteredWindow<H>,
        privacy: WindowCaptureTicket<H>,
        window_epoch: u64,
        expected_revision: u64,
        axis: DividerAxis,
    },
    Finish {
        witness: W,
        window_id: String,
        window_epoch: u64,
        expected_revision: u64,
        witness_id: Uuid,
    },
}

pub fn admit_divider_witness<H: WireHost, W>(
    request: &McpRequest,
    safety: &SwarmSafetyState<H>,
    owned: &mut Option<W>,
) -> std::io::Result<DividerAdmission<H, W>> {
    let reject = |code, message: String| Ok(DividerAdmission::Rejected(McpResponse::error(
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
                return Err(std::io::Error::new(std::io::ErrorKind::PermissionDenied, "This connection already owns a divider witness"));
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
            Ok(DividerAdmission::Arm { window, privacy, window_epoch, expected_revision, axis })
        }
        DividerWitnessParams::Finish { window_id, window_epoch, expected_revision, witness_id } => {
            let Some(witness) = owned.take() else {
                return reject(ERR_INVALID_PARAMS, "This connection has no armed divider witness".to_owned());
            };
            Ok(DividerAdmission::Finish { witness, window_id, window_epoch, expected_revision, witness_id })
        }
    }
}

pub trait WireHost: ActionHost {
    /// The signed-in account whose revocation fences captures.
    type Account: Send + Sync + 'static;
    /// The admitted original of one workspace activation.
    type Readback: Send + Sync + 'static;
    /// The client that stores a durable action receipt.
    type ReceiptClient: Clone + Send + Sync + 'static;
    /// The signed receipt as it is sent.
    type ReceiptEnvelope: Clone + Send + Sync + 'static;
    /// The host's own state of one window registry.
    type WindowState: Default + Send + Sync + 'static;
    /// The state one connection holds for the protocol extension.
    type ExtensionState: Default + Send + 'static;
    /// The host's diagnostics session and watcher handle.
    type DiagSession;
    type Watcher;

    /// The one method name the extension owns, if the host has one.
    const EXTENSION_METHOD: Option<&'static str> = None;

    fn account_is_active(account: &Self::Account) -> bool;

    fn bind_readback(
        account: Arc<Self::Account>,
        workspace_id: String,
        operation_id: Uuid,
        generation: u64,
        backend: String,
    ) -> Option<Self::Readback>;
    fn readback_matches_owner(readback: &Self::Readback, account: &Arc<Self::Account>, workspace_id: &str) -> bool;
    fn readback_matches_original(
        readback: &Self::Readback,
        account: &Arc<Self::Account>,
        workspace_id: &str,
        operation_id: Uuid,
        generation: u64,
        backend: &str,
    ) -> bool;
    fn fetch_readback(readback: &Self::Readback) -> BoxFuture<'_, serde_json::Value>;

    /// Build and sign the envelope. `Err` is the reason stored as the receipt's `durability_error`.
    fn seal_receipt(fields: ReceiptFields<'_>, secret: &[u8; 32]) -> Result<Self::ReceiptEnvelope, String>;
    fn receipt_fields(envelope: &Self::ReceiptEnvelope) -> ReceiptFields<'_>;
    /// One store attempt. `Ok` is the event ledger id.
    fn persist_receipt(
        client: Self::ReceiptClient,
        envelope: Self::ReceiptEnvelope,
    ) -> BoxFuture<'static, Result<String, String>>;
    /// Read back whether the receipt is stored. `Ok(Some(..))` is the event ledger id.
    fn reconcile_receipt(
        client: Self::ReceiptClient,
        envelope: Self::ReceiptEnvelope,
    ) -> BoxFuture<'static, Result<Option<String>, String>>;
    fn same_receipt_authority(current: &Self::ReceiptClient, original: &Self::ReceiptClient) -> bool;

    /// The capture of the main window. Called from a blocking worker.
    fn capture_main_window() -> Result<ScreenshotResult, ScreenshotError>;
    /// The capture of a registered detached window. Called from a blocking worker.
    fn capture_window(
        window: &RegisteredWindow<Self>,
        state: &Self::WindowState,
    ) -> Result<ScreenshotResult, ScreenshotError>;
    /// Called only inside the admitted capture ticket's validation pair.
    fn capture_admitted(
        window: &RegisteredWindow<Self>,
        state: &Self::WindowState,
        main: &dyn Fn() -> Result<ScreenshotResult, ScreenshotError>,
        _attribution: frame_capture::CaptureAttribution,
    ) -> Result<ScreenshotResult, ScreenshotError> {
        if window.descriptor.window_id == MAIN_WINDOW_ID { main() } else { Self::capture_window(window, state) }
    }
    /// The window was closed: drop whatever the host kept for it.
    fn forget_window(window: &RegisteredWindow<Self>, state: &Self::WindowState);
    /// A model action was queued for this window: a host that draws only on demand wakes its loop.
    fn action_queued(_state: &Self::WindowState, _window_id: &str) {}
    /// The real geometry of the window whose tree was presented last, for a host that owns its windows (AC215-3).
    /// A host that states none keeps its `argus.inspect` answer unchanged.
    fn window_geometry(_state: &Self::WindowState, _window_id: &str) -> Option<WindowGeometry> {
        None
    }
    /// What an Argus request came to (AC215-10): the host records it in its internal diagnostics.
    fn observed(_state: Option<&Self::WindowState>, _operation: ArgusOperation, _outcome: ArgusOutcome) {}
    /// Publish detached windows' trees from the host's own frame output, if it works that way.
    fn install_output_plugin(registry: &WindowSnapshotRegistry<Self>, frame: &Self::Frame);
    /// Ask for one more frame of a window.
    fn request_repaint(frame: &Self::Frame, viewport: Self::Viewport);
    /// The Operator typed, clicked or moved in the frame being drawn.
    fn has_operator_input(frame: &Self::Frame) -> bool;
    /// Put revalidated action events into the frame being drawn.
    fn push_events(frame: &Self::Frame, events: Vec<Self::Event>);

    /// The last diagnostics events that may leave the process, and the dropped count.
    fn diagnostics_observation() -> (serde_json::Value, serde_json::Value);
    fn owner_facts(session: &Self::DiagSession, watcher: &Self::Watcher) -> std::io::Result<OwnerFacts>;

    fn extension_armed(_state: &Self::ExtensionState) -> bool {
        false
    }
    fn extension_deadline(_state: &Self::ExtensionState) -> Option<Instant> {
        None
    }
    /// Only called for [`Self::EXTENSION_METHOD`].
    fn dispatch_extension<'a>(
        request: &'a McpRequest,
        session: &'a McpSession<Self>,
        safety: &'a SwarmSafetyState<Self>,
        state: &'a mut Self::ExtensionState,
    ) -> BoxFuture<'a, std::io::Result<ExtensionDispatch>> {
        let _ = (session, state);
        Box::pin(async move {
            if request.method == DIVIDER_WITNESS_METHOD && Self::EXTENSION_METHOD == Some(DIVIDER_WITNESS_METHOD) {
                // A host without a divider renderer can never own an armed witness.
                let mut owned = None::<std::convert::Infallible>;
                let response = match admit_divider_witness(request, safety, &mut owned)? {
                    DividerAdmission::Rejected(error) => error,
                    DividerAdmission::Arm { .. } => McpResponse::error(
                        request.id.clone(),
                        McpError::general(ERR_INVALID_PARAMS, "Argus main window has no registered live renderer"),
                    ),
                    DividerAdmission::Finish { witness, .. } => match witness {},
                };
                return Ok(ExtensionDispatch::Rejected(response));
            }
            Ok(ExtensionDispatch::Rejected(McpResponse::error(
                request.id.clone(),
                crate::tools::McpError::general(crate::tools::ERR_METHOD_NOT_FOUND, "Method not found"),
            )))
        })
    }
}
