use serde_json::{json, Value};
use std::sync::Arc;
use uuid::Uuid;

use crate::flight_recorder::FlightRecorder;

use super::client::McpLifecycleEvent;
use super::errors::{McpError, McpResult};
use super::gate::McpContext;
use super::transport::server_process::McpServerProcessStatus;

fn next_event_id(conn: &duckdb::Connection) -> McpResult<i64> {
    conn.prepare("SELECT COALESCE(MAX(event_id), 0) + 1 FROM fr_events")
        .map_err(|e| McpError::FlightRecorder(e.to_string()))?
        .query_row(duckdb::params![], |row| row.get(0))
        .map_err(|e| McpError::FlightRecorder(e.to_string()))
}

fn insert_fr_event(
    flight_recorder: &dyn FlightRecorder,
    ctx: Option<&McpContext>,
    event_kind: &str,
    source: &str,
    level: &str,
    message: &str,
    payload: Value,
) -> McpResult<()> {
    let Some(conn) = flight_recorder.duckdb_connection() else {
        return Ok(());
    };
    let conn = conn
        .lock()
        .map_err(|_| McpError::FlightRecorder("duckdb connection lock error".to_string()))?;
    let next_id = next_event_id(&conn)?;
    let payload_str = serde_json::to_string(&payload)?;

    let (session_id, task_id, job_id, workflow_run_id) = ctx
        .map(|c| {
            (
                c.session_id.as_deref(),
                c.task_id.as_deref(),
                c.job_id.map(|j| j.to_string()),
                c.workflow_run_id.as_deref(),
            )
        })
        .unwrap_or((None, None, None, None));

    conn.execute(
        r#"
        INSERT INTO fr_events (
            event_id,
            ts_utc,
            session_id,
            task_id,
            job_id,
            workflow_run_id,
            event_kind,
            source,
            level,
            message,
            payload
        ) VALUES (?, CURRENT_TIMESTAMP, ?, ?, ?, ?, ?, ?, ?, ?, ?)
    "#,
        duckdb::params![
            next_id,
            session_id,
            task_id,
            job_id.as_deref(),
            workflow_run_id,
            event_kind,
            source,
            level,
            message,
            payload_str
        ],
    )
    .map_err(|e| McpError::FlightRecorder(e.to_string()))?;

    Ok(())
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

    let Some(conn) = flight_recorder.duckdb_connection() else {
        return Ok(());
    };
    let conn = conn
        .lock()
        .map_err(|_| McpError::FlightRecorder("duckdb connection lock error".to_string()))?;
    let next_id = next_event_id(&conn)?;
    let payload_str = serde_json::to_string(params)?;

    conn.execute(
        r#"
        INSERT INTO fr_events (
            event_id,
            ts_utc,
            session_id,
            task_id,
            job_id,
            workflow_run_id,
            event_kind,
            source,
            level,
            message,
            payload
        ) VALUES (?, CURRENT_TIMESTAMP, ?, ?, ?, ?, ?, ?, ?, ?, ?)
    "#,
        duckdb::params![
            next_id,
            session_id,
            task_id,
            job_id,
            workflow_run_id,
            event_kind,
            source,
            level,
            message,
            payload_str
        ],
    )
    .map_err(|e| McpError::FlightRecorder(e.to_string()))?;

    drop(conn);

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
