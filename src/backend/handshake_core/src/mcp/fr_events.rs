use serde_json::{json, Value};
use std::sync::Arc;
use uuid::Uuid;

use crate::flight_recorder::surreal::FrBreadcrumb;
use crate::flight_recorder::FlightRecorder;

use super::client::McpLifecycleEvent;
use super::errors::{McpError, McpResult};
use super::gate::McpContext;
use super::transport::server_process::McpServerProcessStatus;

fn insert_fr_event(
    flight_recorder: &dyn FlightRecorder,
    ctx: Option<&McpContext>,
    event_kind: &str,
    source: &str,
    level: &str,
    message: &str,
    payload: Value,
) -> McpResult<()> {
    let Some(store) = flight_recorder.recorder_store() else {
        return Ok(());
    };
    store
        .record_breadcrumb(FrBreadcrumb {
            session_id: ctx.and_then(|c| c.session_id.clone()),
            task_id: ctx.and_then(|c| c.task_id.clone()),
            job_id: ctx.and_then(|c| c.job_id).map(|j| j.to_string()),
            workflow_run_id: ctx.and_then(|c| c.workflow_run_id.clone()),
            event_kind: event_kind.to_string(),
            source: source.to_string(),
            level: Some(level.to_string()),
            message: Some(message.to_string()),
            payload: Some(serde_json::to_string(&payload)?),
            ..FrBreadcrumb::default()
        })
        .map_err(|e| McpError::FlightRecorder(e.to_string()))
}

pub fn record_tool_call(
    flight_recorder: Arc<dyn FlightRecorder>,
    ctx: &McpContext,
    server_id: &str,
    tool_name: &str,
    tool_call_id: Uuid,
    tool_id: &str,
    tool_version: &str,
    capability_id: Option<&str>,
    args_ref: Option<&str>,
    args_hash: Option<&str>,
) -> McpResult<()> {
    let payload = json!({
        "tool_call_id": tool_call_id.to_string(),
        "tool_id": tool_id,
        "tool_name": format!("mcp:{server_id}:{tool_name}"),
        "tool_version": tool_version,
        "inputs": [],
        "outputs": [],
        "status": "success",
        "duration_ms": null,
        "error_code": null,
        "job_id": ctx.job_id.map(|j| j.to_string()),
        "workflow_run_id": ctx.workflow_run_id,
        "trace_id": ctx.trace_id.to_string(),
        "capability_id": capability_id,
        "server_id": server_id,
        "tool": tool_name,
        "args_ref": args_ref,
        "args_hash": args_hash,
    });
    insert_fr_event(
        flight_recorder.as_ref(),
        Some(ctx),
        "tool.call",
        server_id,
        "INFO",
        "mcp tool invocation started",
        payload,
    )?;

    let payload = json!({
        "tool_call_id": tool_call_id.to_string(),
        "tool_id": tool_id,
        "tool_name": format!("mcp:{server_id}:{tool_name}"),
        "tool_version": tool_version,
        "inputs": [],
        "outputs": [],
        "status": "success",
        "duration_ms": null,
        "error_code": null,
        "job_id": ctx.job_id.map(|j| j.to_string()),
        "workflow_run_id": ctx.workflow_run_id,
        "trace_id": ctx.trace_id.to_string(),
        "capability_id": capability_id,
        "server_id": server_id,
        "tool": tool_name,
        "args_ref": args_ref,
        "args_hash": args_hash,
    });
    insert_fr_event(
        flight_recorder.as_ref(),
        Some(ctx),
        "mcp.tool_call",
        server_id,
        "INFO",
        "mcp tool invocation started",
        payload,
    )
}

pub fn record_tool_result(
    flight_recorder: Arc<dyn FlightRecorder>,
    ctx: &McpContext,
    server_id: &str,
    tool_name: &str,
    tool_call_id: Uuid,
    tool_id: &str,
    tool_version: &str,
    capability_id: Option<&str>,
    status: &str,
    duration_ms: Option<u128>,
    error_code: Option<&str>,
    result_ref: Option<&str>,
    result_hash: Option<&str>,
) -> McpResult<()> {
    let payload = json!({
        "tool_call_id": tool_call_id.to_string(),
        "tool_id": tool_id,
        "tool_name": format!("mcp:{server_id}:{tool_name}"),
        "tool_version": tool_version,
        "inputs": [],
        "outputs": [],
        "status": status,
        "duration_ms": duration_ms.map(|d| d as u64),
        "error_code": error_code,
        "job_id": ctx.job_id.map(|j| j.to_string()),
        "workflow_run_id": ctx.workflow_run_id,
        "trace_id": ctx.trace_id.to_string(),
        "capability_id": capability_id,
        "server_id": server_id,
        "tool": tool_name,
        "result_ref": result_ref,
        "result_hash": result_hash,
    });
    let level = if status == "success" { "INFO" } else { "ERROR" };
    insert_fr_event(
        flight_recorder.as_ref(),
        Some(ctx),
        "tool.result",
        server_id,
        level,
        "mcp tool invocation finished",
        payload,
    )?;

    let payload = json!({
        "tool_call_id": tool_call_id.to_string(),
        "tool_id": tool_id,
        "tool_name": format!("mcp:{server_id}:{tool_name}"),
        "tool_version": tool_version,
        "inputs": [],
        "outputs": [],
        "status": status,
        "duration_ms": duration_ms.map(|d| d as u64),
        "error_code": error_code,
        "job_id": ctx.job_id.map(|j| j.to_string()),
        "workflow_run_id": ctx.workflow_run_id,
        "trace_id": ctx.trace_id.to_string(),
        "capability_id": capability_id,
        "server_id": server_id,
        "tool": tool_name,
        "result_ref": result_ref,
        "result_hash": result_hash,
    });
    insert_fr_event(
        flight_recorder.as_ref(),
        Some(ctx),
        "mcp.tool_result",
        server_id,
        level,
        "mcp tool invocation finished",
        payload,
    )
}

pub fn record_progress(
    flight_recorder: Arc<dyn FlightRecorder>,
    ctx: Option<&McpContext>,
    server_id: &str,
    token: &str,
    tool_name: Option<&str>,
    capability_id: Option<&str>,
    progress: Option<f64>,
    message: Option<&str>,
) -> McpResult<()> {
    let payload = json!({
        "token": token,
        "progress": progress,
        "message": message,
        "trace_id": ctx.map(|c| c.trace_id.to_string()),
        "job_id": ctx.and_then(|c| c.job_id).map(|j| j.to_string()),
        "workflow_run_id": ctx.and_then(|c| c.workflow_run_id.as_deref()),
        "server_id": server_id,
        "tool_name": tool_name.map(|t| format!("mcp:{server_id}:{t}")),
        "tool": tool_name,
        "capability_id": capability_id,
    });
    insert_fr_event(
        flight_recorder.as_ref(),
        ctx,
        "mcp.progress",
        server_id,
        "INFO",
        "mcp progress update",
        payload,
    )
}

pub fn record_logging_message(
    flight_recorder: Arc<dyn FlightRecorder>,
    server_id: &str,
    params: &Value,
) -> McpResult<()> {
    let level = params
        .get("level")
        .and_then(|v| v.as_str())
        .unwrap_or("INFO");
    let message = params.get("message").and_then(|v| v.as_str()).unwrap_or("");
    let logger = params
        .get("logger")
        .and_then(|v| v.as_str())
        .unwrap_or("mcp");

    let ctx = params.get("context").unwrap_or(&Value::Null);
    let fields = params.get("fields").unwrap_or(&Value::Null);

    let job_id = ctx.get("job_id").and_then(|v| v.as_str());
    let task_id = ctx.get("task_id").and_then(|v| v.as_str());
    let workflow_run_id = ctx.get("workflow_run_id").and_then(|v| v.as_str());
    let session_id = ctx.get("session_id").and_then(|v| v.as_str());

    let event_kind = fields
        .get("event_kind")
        .and_then(|v| v.as_str())
        .unwrap_or("mcp.logging");
    let source = fields
        .get("server_id")
        .and_then(|v| v.as_str())
        .unwrap_or(logger);

    let Some(store) = flight_recorder.recorder_store() else {
        return Ok(());
    };
    store
        .record_breadcrumb(FrBreadcrumb {
            session_id: session_id.map(str::to_owned),
            task_id: task_id.map(str::to_owned),
            job_id: job_id.map(str::to_owned),
            workflow_run_id: workflow_run_id.map(str::to_owned),
            event_kind: event_kind.to_string(),
            source: source.to_string(),
            level: Some(level.to_string()),
            message: Some(message.to_string()),
            payload: Some(serde_json::to_string(params)?),
            ..FrBreadcrumb::default()
        })
        .map_err(|e| McpError::FlightRecorder(e.to_string()))?;

    if event_kind != "mcp.logging" {
        let breadcrumb = json!({
            "logger": logger,
            "event_kind": event_kind,
            "server_id": server_id,
        });
        let _ = insert_fr_event(
            flight_recorder.as_ref(),
            None,
            "mcp.logging",
            server_id,
            level,
            message,
            breadcrumb,
        );
    }

    Ok(())
}

/// An admission refusal, timeout, cancellation request, connection loss, recovery or open
/// circuit. No arguments, results or configuration values are recorded.
pub fn record_lifecycle(
    flight_recorder: Arc<dyn FlightRecorder>,
    server_id: &str,
    event: &McpLifecycleEvent,
) -> McpResult<()> {
    let payload = json!({
        "server_id": server_id,
        "outcome": event.kind,
        "method": event.method,
        "request_id": event.request_id.as_ref().map(|id| id.to_value()),
        "connection_generation": event.generation,
        "detail": event.detail,
        "trace_id": event.ctx.as_ref().map(|ctx| ctx.trace_id.to_string()),
        "job_id": event.ctx.as_ref().and_then(|ctx| ctx.job_id).map(|id| id.to_string()),
    });
    insert_fr_event(
        flight_recorder.as_ref(),
        event.ctx.as_ref(),
        "mcp.lifecycle",
        server_id,
        "WARN",
        "mcp request or connection outcome",
        payload,
    )
}

/// Launch, unexpected exit, observed stop and unresolved clean-up of a server process. No program
/// arguments or environment are recorded.
pub fn record_server_state(
    flight_recorder: Arc<dyn FlightRecorder>,
    server_id: &str,
    status: &McpServerProcessStatus,
) -> McpResult<()> {
    let level = if status.problem.is_some() {
        "WARN"
    } else {
        "INFO"
    };
    insert_fr_event(
        flight_recorder.as_ref(),
        None,
        "mcp.server",
        server_id,
        level,
        "mcp server process state",
        json!({ "server_id": server_id, "process": status }),
    )
}

pub fn record_gate_decision(
    flight_recorder: Arc<dyn FlightRecorder>,
    ctx: &McpContext,
    server_id: &str,
    tool_name: Option<&str>,
    decision: &str,
    reason: &str,
    details: Value,
) -> McpResult<()> {
    let level = if decision == "allow" { "INFO" } else { "WARN" };
    let message = format!("mcp gate decision: {decision} ({reason})");
    let payload = json!({
        "server_id": server_id,
        "tool": tool_name,
        "decision": decision,
        "reason": reason,
        "trace_id": ctx.trace_id.to_string(),
        "job_id": ctx.job_id.map(|j| j.to_string()),
        "details": details,
    });
    insert_fr_event(
        flight_recorder.as_ref(),
        Some(ctx),
        "mcp.gate.decision",
        server_id,
        level,
        &message,
        payload,
    )
}
