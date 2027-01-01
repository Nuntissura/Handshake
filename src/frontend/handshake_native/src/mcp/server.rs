//! The egui host's MCP server: `mcp_wire::server` bound to egui, plus the divider witness protocol, which reads egui's
//! own paint callbacks and so stays here as the host's one protocol extension.

use mcp_wire::{BoxFuture, ExtensionDispatch, ExtensionReply};

use crate::mcp::host::EguiHost;
use crate::mcp::session::{McpSession, SwarmSafetyState};
use crate::mcp::tools::{McpRequest, McpResponse, ERR_INVALID_PARAMS};
pub use mcp_wire::server::{MAX_LINE_BYTES, MAX_REQUESTS_PER_SEC};

pub type SwarmMcpServer = mcp_wire::server::SwarmMcpServer<EguiHost>;
pub type ArgusDurabilityBinding = mcp_wire::server::ArgusDurabilityBinding<EguiHost>;
pub type SharedArgusDurabilityBinding = mcp_wire::server::SharedArgusDurabilityBinding<EguiHost>;

pub(crate) use mcp_wire::DIVIDER_WITNESS_METHOD;

pub(crate) struct ConnectionDividerWitness {
    id: uuid::Uuid,
    agent_id: String,
    agent_label: String,
    epoch: u64,
    revision: u64,
    privacy: super::argus::WindowCaptureTicket,
    pub(crate) capture: super::screenshot::divider_frame::DividerWitness,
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
    use super::tools::McpError;
    use mcp_wire::DividerAdmission;

    let reject = |code, message: String| Ok(ExtensionDispatch::Rejected(McpResponse::error(
        request.id.clone(), McpError::general(code, message),
    )));
    match mcp_wire::admit_divider_witness(request, safety, owned)? {
        DividerAdmission::Rejected(response) => Ok(ExtensionDispatch::Rejected(response)),
        DividerAdmission::Arm { window, privacy, window_epoch, expected_revision, axis } => {
            let axis = match axis {
                mcp_wire::DividerAxis::Horizontal => DividerAxis::Horizontal,
                mcp_wire::DividerAxis::Vertical => DividerAxis::Vertical,
            };
            let ctx = match super::screenshot::divider_live_root_context(&window) {
                Ok(ctx) => ctx,
                Err(error) => return reject(ERR_INVALID_PARAMS, error),
            };
            let mut capture = match privacy.window_state().witness.arm(privacy.clone(), window_epoch, axis) {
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
        DividerAdmission::Finish { witness, window_id, window_epoch, expected_revision, witness_id } => {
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
