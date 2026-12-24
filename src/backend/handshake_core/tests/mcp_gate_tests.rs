use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use handshake_core::capabilities::CapabilityRegistry;
use handshake_core::flight_recorder::duckdb::DuckDbFlightRecorder;
use handshake_core::flight_recorder::{EventFilter, FlightRecorder, FlightRecorderEventType};
use handshake_core::mcp::client::{McpDispatcher, McpDispatchState, PendingMeta};
use handshake_core::mcp::errors::McpError;
use handshake_core::mcp::{JsonRpcMcpClient, McpClientConfig, McpConnectionState, McpLimits};
use handshake_core::mcp::gate::{
    canonical_mcp_tool_id, ConsentDecision, ConsentProvider, GateConfig, GatedMcpClient,
    McpContext, ToolPolicy, ToolRegistryEntry, ToolTransportBindings,
};
use handshake_core::mcp::jsonrpc::{
    JsonRpcId, JsonRpcMessage, JsonRpcNotification, JsonRpcRequest, JsonRpcResponse,
};
use handshake_core::mcp::security::canonicalize_under_roots;
use handshake_core::mcp::transport::duplex::DuplexTransport;
use handshake_core::mcp::transport::stdio::StdioTransport;
use handshake_core::mcp::transport::{
    ConnectedTransport, DispatchCheck, McpTransport, ReconnectConfig, TransportIo, TransportTasks,
};
use handshake_core::storage::{
    tests::embedded_test_backend, AccessMode, Database, ModelSessionState, NewModelSession,
};
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, BufWriter, DuplexStream};
use tokio::sync::{mpsc, oneshot};
use uuid::Uuid;

struct AllowAllConsent;

#[async_trait::async_trait]
impl ConsentProvider for AllowAllConsent {
    async fn request_consent(
        &self,
        _ctx: &McpContext,
        _server_id: &str,
        _tool_name: &str,
        _capability_id: Option<&str>,
    ) -> ConsentDecision {
        ConsentDecision::Allow
    }
}

struct DenyAllConsent;

#[async_trait::async_trait]
impl ConsentProvider for DenyAllConsent {
    async fn request_consent(
        &self,
        _ctx: &McpContext,
        _server_id: &str,
        _tool_name: &str,
        _capability_id: Option<&str>,
    ) -> ConsentDecision {
        ConsentDecision::Deny
    }
}

struct SlowConsent(Duration);

#[async_trait::async_trait]
impl ConsentProvider for SlowConsent {
    async fn request_consent(
        &self,
        _ctx: &McpContext,
        _server_id: &str,
        _tool_name: &str,
        _capability_id: Option<&str>,
    ) -> ConsentDecision {
        tokio::time::sleep(self.0).await;
        ConsentDecision::Allow
    }
}

async fn write_msg(
    writer: &mut BufWriter<tokio::io::WriteHalf<DuplexStream>>,
    msg: &JsonRpcMessage,
) {
    let line = serde_json::to_string(msg).expect("serialize jsonrpc");
    writer.write_all(line.as_bytes()).await.unwrap();
    writer.write_all(b"\n").await.unwrap();
    writer.flush().await.unwrap();
}

async fn stub_server_basic(stream: DuplexStream, server_id: String, job_id: String) {
    let (read_half, write_half) = tokio::io::split(stream);
    let mut lines = BufReader::new(read_half).lines();
    let mut writer = BufWriter::new(write_half);

    while let Ok(Some(line)) = lines.next_line().await {
        let msg: JsonRpcMessage = serde_json::from_str(&line).expect("parse jsonrpc");
        match msg {
            JsonRpcMessage::Request(req) => match req.method.as_str() {
                "tools/list" => {
                    let schema = json!({
                        "type": "object",
                        "properties": {
                            "message": { "type": "string" },
                            "path": { "type": "string" }
                        },
                        "required": ["message"],
                        "additionalProperties": false
                    });
                    let result = json!({
                        "tools": [{
                            "name": "echo",
                            "description": "echo a string",
                            "inputSchema": schema
                        }]
                    });
                    write_msg(
                        &mut writer,
                        &JsonRpcMessage::Response(JsonRpcResponse::ok(req.id, result)),
                    )
                    .await;
                }
                "resources/list" => {
                    let result = json!({ "resources": [] });
                    write_msg(
                        &mut writer,
                        &JsonRpcMessage::Response(JsonRpcResponse::ok(req.id, result)),
                    )
                    .await;
                }
                "tools/call" => {
                    let log = JsonRpcNotification::new(
                        "logging/message",
                        Some(json!({
                            "level": "INFO",
                            "logger": "stub",
                            "message": "stub tool called",
                            "context": {
                                "session_id": "sess-1",
                                "task_id": "task-1",
                                "job_id": job_id.as_str(),
                                "workflow_run_id": "wf-1"
                            },
                            "fields": {
                                "server_id": server_id.as_str(),
                                "tool_name": "echo"
                            }
                        })),
                    );
                    write_msg(&mut writer, &JsonRpcMessage::Notification(log)).await;

                    let args = req
                        .params
                        .as_ref()
                        .and_then(|v| v.get("arguments"))
                        .cloned()
                        .unwrap_or(Value::Null);
                    let echoed = args
                        .get("message")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_string();
                    let result = json!({ "echoed": echoed });
                    write_msg(
                        &mut writer,
                        &JsonRpcMessage::Response(JsonRpcResponse::ok(req.id, result)),
                    )
                    .await;
                }
                _ => {
                    write_msg(
                        &mut writer,
                        &JsonRpcMessage::Response(JsonRpcResponse::err(
                            req.id,
                            -32601,
                            "method not found",
                            None,
                        )),
                    )
                    .await;
                }
            },
            JsonRpcMessage::Notification(_notif) => {
                // ignore
            }
            JsonRpcMessage::Response(_resp) => {
                // server should not receive responses from client in these tests
            }
        }
    }
}

async fn stub_server_tool_call_returns_secret(
    stream: DuplexStream,
    server_id: String,
    job_id: String,
) {
    let (read_half, write_half) = tokio::io::split(stream);
    let mut lines = BufReader::new(read_half).lines();
    let mut writer = BufWriter::new(write_half);

    while let Ok(Some(line)) = lines.next_line().await {
        let msg: JsonRpcMessage = serde_json::from_str(&line).expect("parse jsonrpc");
        match msg {
            JsonRpcMessage::Request(req) => match req.method.as_str() {
                "tools/list" => {
                    let schema = json!({
                        "type": "object",
                        "properties": {
                            "message": { "type": "string" },
                            "path": { "type": "string" }
                        },
                        "required": ["message"],
                        "additionalProperties": false
                    });
                    let result = json!({
                        "tools": [{
                            "name": "echo",
                            "description": "echo a string",
                            "inputSchema": schema
                        }]
                    });
                    write_msg(
                        &mut writer,
                        &JsonRpcMessage::Response(JsonRpcResponse::ok(req.id, result)),
                    )
                    .await;
                }
                "resources/list" => {
                    let result = json!({ "resources": [] });
                    write_msg(
                        &mut writer,
                        &JsonRpcMessage::Response(JsonRpcResponse::ok(req.id, result)),
                    )
                    .await;
                }
                "tools/call" => {
                    let log = JsonRpcNotification::new(
                        "logging/message",
                        Some(json!({
                            "level": "INFO",
                            "logger": "stub",
                            "message": "stub tool called",
                            "context": {
                                "session_id": "sess-1",
                                "task_id": "task-1",
                                "job_id": job_id.as_str(),
                                "workflow_run_id": "wf-1"
                            },
                            "fields": {
                                "server_id": server_id.as_str(),
                                "tool_name": "echo"
                            }
                        })),
                    );
                    write_msg(&mut writer, &JsonRpcMessage::Notification(log)).await;

                    let result = json!({ "echoed": "aws_secret_access_key=AAAAAAAAAAAAAAAAAAAA" });
                    write_msg(
                        &mut writer,
                        &JsonRpcMessage::Response(JsonRpcResponse::ok(req.id, result)),
                    )
                    .await;
                }
                _ => {
                    write_msg(
                        &mut writer,
                        &JsonRpcMessage::Response(JsonRpcResponse::err(
                            req.id,
                            -32601,
                            "method not found",
                            None,
                        )),
                    )
                    .await;
                }
            },
            JsonRpcMessage::Notification(_notif) => {
                // ignore
            }
            JsonRpcMessage::Response(_resp) => {
                // server should not receive responses from client in these tests
            }
        }
    }
}

async fn stub_server_logging_custom_kind(stream: DuplexStream, server_id: String, job_id: String) {
    let (read_half, write_half) = tokio::io::split(stream);
    let mut lines = BufReader::new(read_half).lines();
    let mut writer = BufWriter::new(write_half);

    while let Ok(Some(line)) = lines.next_line().await {
        let msg: JsonRpcMessage = serde_json::from_str(&line).expect("parse jsonrpc");
        match msg {
            JsonRpcMessage::Request(req) => match req.method.as_str() {
                "tools/list" => {
                    let schema = json!({
                        "type": "object",
                        "properties": {
                            "message": { "type": "string" }
                        },
                        "required": ["message"],
                        "additionalProperties": false
                    });
                    let result = json!({
                        "tools": [{
                            "name": "echo",
                            "description": "echo a string",
                            "inputSchema": schema
                        }]
                    });
                    write_msg(
                        &mut writer,
                        &JsonRpcMessage::Response(JsonRpcResponse::ok(req.id, result)),
                    )
                    .await;
                }
                "resources/list" => {
                    let result = json!({ "resources": [] });
                    write_msg(
                        &mut writer,
                        &JsonRpcMessage::Response(JsonRpcResponse::ok(req.id, result)),
                    )
                    .await;
                }
                "tools/call" => {
                    let log = JsonRpcNotification::new(
                        "logging/message",
                        Some(json!({
                            "level": "INFO",
                            "logger": "stub",
                            "message": "stub tool called (custom event kind)",
                            "context": {
                                "session_id": "sess-1",
                                "task_id": "task-1",
                                "job_id": job_id.as_str(),
                                "workflow_run_id": "wf-1"
                            },
                            "fields": {
                                "event_kind": "stub.custom",
                                "server_id": server_id.as_str(),
                                "tool_name": "echo"
                            }
                        })),
                    );
                    write_msg(&mut writer, &JsonRpcMessage::Notification(log)).await;

                    let args = req
                        .params
                        .as_ref()
                        .and_then(|v| v.get("arguments"))
                        .cloned()
                        .unwrap_or(Value::Null);
                    let echoed = args
                        .get("message")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_string();
                    let result = json!({ "echoed": echoed });
                    write_msg(
                        &mut writer,
                        &JsonRpcMessage::Response(JsonRpcResponse::ok(req.id, result)),
                    )
                    .await;
                }
                _ => {
                    write_msg(
                        &mut writer,
                        &JsonRpcMessage::Response(JsonRpcResponse::err(
                            req.id,
                            -32601,
                            "method not found",
                            None,
                        )),
                    )
                    .await;
                }
            },
            JsonRpcMessage::Notification(_) => {}
            JsonRpcMessage::Response(_) => {}
        }
    }
}

async fn stub_server_hang_until_cancelled(stream: DuplexStream, cancelled_tx: oneshot::Sender<()>) {
    let (read_half, write_half) = tokio::io::split(stream);
    let mut lines = BufReader::new(read_half).lines();
    let mut writer = BufWriter::new(write_half);

    let mut pending_call_id: Option<Value> = None;
    let mut cancelled_tx = Some(cancelled_tx);

    while let Ok(Some(line)) = lines.next_line().await {
        let msg: JsonRpcMessage = serde_json::from_str(&line).expect("parse jsonrpc");
        match msg {
            JsonRpcMessage::Request(req) => match req.method.as_str() {
                "tools/list" => {
                    let schema = json!({
                        "type": "object",
                        "properties": {
                            "message": { "type": "string" },
                            "path": { "type": "string" }
                        },
                        "required": ["message"],
                        "additionalProperties": false
                    });
                    let result = json!({
                        "tools": [{
                            "name": "echo",
                            "description": "echo a string",
                            "inputSchema": schema
                        }]
                    });
                    write_msg(
                        &mut writer,
                        &JsonRpcMessage::Response(JsonRpcResponse::ok(req.id, result)),
                    )
                    .await;
                }
                "tools/call" => {
                    pending_call_id = Some(req.id.to_value());
                    // Intentionally do not respond; wait for notifications/cancelled.
                }
                _ => {
                    write_msg(
                        &mut writer,
                        &JsonRpcMessage::Response(JsonRpcResponse::err(
                            req.id,
                            -32601,
                            "method not found",
                            None,
                        )),
                    )
                    .await;
                }
            },
            JsonRpcMessage::Notification(notif) => {
                if notif.method == "notifications/cancelled" {
                    let request_id = notif
                        .params
                        .as_ref()
                        .and_then(|p| p.get("requestId"))
                        .cloned()
                        .unwrap_or(Value::Null);
                    if Some(request_id) == pending_call_id {
                        if let Some(tx) = cancelled_tx.take() {
                            let _ = tx.send(());
                        }
                        break;
                    }
                }
            }
            JsonRpcMessage::Response(_resp) => {}
        }
    }
}

fn make_ctx(
    job_id: Uuid,
    trace_id: Uuid,
    granted: Vec<String>,
    access_mode: AccessMode,
) -> McpContext {
    McpContext {
        job_id: Some(job_id),
        trace_id,
        session_id: None,
        task_id: Some("task-1".to_string()),
        workflow_run_id: Some("wf-1".to_string()),
        granted_capabilities: granted,
        access_mode,
        human_consent_obtained: false,
        agentic_mode_enabled: false,
        allowed_roots: Vec::new(),
    }
}

fn make_ctx_with_session(
    job_id: Uuid,
    trace_id: Uuid,
    session_id: &str,
    granted: Vec<String>,
    access_mode: AccessMode,
) -> McpContext {
    let mut ctx = make_ctx(job_id, trace_id, granted, access_mode);
    ctx.session_id = Some(session_id.to_string());
    ctx
}

async fn assert_tool_call_denied_event(
    flight_recorder: &Arc<dyn FlightRecorder>,
    trace_id: Uuid,
    required_capability_id: &str,
) -> Result<(), Box<dyn std::error::Error>> {
    let events = flight_recorder
        .list_events(EventFilter {
            trace_id: Some(trace_id),
            ..Default::default()
        })
        .await?;
    let event = events
        .iter()
        .find(|e| e.event_type == FlightRecorderEventType::ToolCall)
        .expect("missing ToolCall FlightRecorder event");

    assert_eq!(
        event.payload.get("ok").and_then(|v| v.as_bool()),
        Some(false),
        "expected ToolCall payload ok=false (payload={})",
        event.payload
    );
    assert_eq!(
        event
            .payload
            .get("error")
            .and_then(|v| v.get("kind"))
            .and_then(|v| v.as_str()),
        Some("capability"),
        "expected ToolCall payload error.kind=capability (payload={})",
        event.payload
    );
    assert_eq!(
        event
            .payload
            .get("error")
            .and_then(|v| v.get("code"))
            .and_then(|v| v.as_str()),
        Some("capability_denied"),
        "expected ToolCall payload error.code=capability_denied (payload={})",
        event.payload
    );

    let caps = event
        .payload
        .get("capability_ids")
        .and_then(|v| v.as_array())
        .expect("missing ToolCall payload capability_ids");
    assert!(
        caps.iter()
            .any(|v| v.as_str() == Some(required_capability_id)),
        "expected ToolCall payload capability_ids to include {} (payload={})",
        required_capability_id,
        event.payload
    );

    Ok(())
}

fn echo_tool_registry_entry(server_id: &str) -> ToolRegistryEntry {
    let schema = json!({
        "type": "object",
        "properties": {
            "message": { "type": "string" },
            "path": { "type": "string" }
        },
        "required": ["message"],
        "additionalProperties": false
    });

    ToolRegistryEntry {
        tool_id: canonical_mcp_tool_id(server_id, "echo"),
        tool_version: "1.0.0".to_string(),
        input_schema: schema,
        output_schema: None,
        side_effect: "READ".to_string(),
        idempotency: "IDEMPOTENT".to_string(),
        determinism: "DETERMINISTIC".to_string(),
        availability: "AVAILABLE".to_string(),
        required_capabilities: vec!["fs.read".to_string()],
        transport_bindings: ToolTransportBindings {
            mcp_name: "echo".to_string(),
        },
    }
}

struct FlakyTestTransport {
    connect_calls: Arc<AtomicUsize>,
}

impl FlakyTestTransport {
    fn new(connect_calls: Arc<AtomicUsize>) -> Self {
        Self { connect_calls }
    }
}

#[async_trait::async_trait]
impl McpTransport for FlakyTestTransport {
    async fn connect(&mut self) -> handshake_core::mcp::errors::McpResult<ConnectedTransport> {
        let call_num = self.connect_calls.fetch_add(1, Ordering::SeqCst) + 1;
        let sever_immediately = call_num == 1;

        let (outgoing_tx, mut outgoing_rx) = mpsc::channel::<JsonRpcMessage>(8);
        let (incoming_tx, incoming_rx) = mpsc::channel::<JsonRpcMessage>(8);

        let server = tokio::spawn(async move {
            if sever_immediately {
                return;
            }
            while let Some(msg) = outgoing_rx.recv().await {
                match msg {
                    JsonRpcMessage::Request(req) => match req.method.as_str() {
                        "tools/list" => {
                            let schema = json!({
                                "type": "object",
                                "properties": { "message": { "type": "string" } },
                                "required": ["message"],
                                "additionalProperties": false
                            });
                            let result = json!({
                                "tools": [{
                                    "name": "echo",
                                    "description": "echo a string",
                                    "inputSchema": schema
                                }]
                            });
                            let _ = incoming_tx.send(JsonRpcMessage::Response(
                                JsonRpcResponse::ok(req.id, result),
                            )).await;
                        }
                        "resources/list" => {
                            let result = json!({ "resources": [] });
                            let _ = incoming_tx.send(JsonRpcMessage::Response(
                                JsonRpcResponse::ok(req.id, result),
                            )).await;
                        }
                        "tools/call" => {
                            let args = req
                                .params
                                .as_ref()
                                .and_then(|v| v.get("arguments"))
                                .cloned()
                                .unwrap_or(Value::Null);
                            let echoed = args
                                .get("message")
                                .and_then(|v| v.as_str())
                                .unwrap_or("")
                                .to_string();
                            let result = json!({ "echoed": echoed });
                            let _ = incoming_tx.send(JsonRpcMessage::Response(
                                JsonRpcResponse::ok(req.id, result),
                            )).await;
                        }
                        _ => {
                            let _ = incoming_tx.send(JsonRpcMessage::Response(
                                JsonRpcResponse::err(req.id, -32601, "method not found", None),
                            )).await;
                        }
                    },
                    JsonRpcMessage::Notification(_notif) => {}
                    JsonRpcMessage::Response(_resp) => {}
                }
            }
        });

        Ok(ConnectedTransport {
            io: TransportIo {
                outgoing: outgoing_tx,
                incoming: incoming_rx,
            },
            tasks: TransportTasks::new(vec![server]),
        })
    }
}

#[tokio::test]
async fn mcp_tool_call_records_fr_events_and_logging() -> Result<(), Box<dyn std::error::Error>> {
    let recorder = Arc::new(DuckDbFlightRecorder::new_in_memory(7)?);
    let flight_recorder: Arc<dyn FlightRecorder> = recorder.clone();
    let registry = Arc::new(CapabilityRegistry::new());

    let job_id = Uuid::now_v7();
    let job_id_str = job_id.to_string();
    let trace_id = Uuid::now_v7();
    let ctx = make_ctx(
        job_id,
        trace_id,
        vec!["fs.read".to_string()],
        AccessMode::AnalysisOnly,
    );

    let (client_stream, server_stream) = tokio::io::duplex(64 * 1024);
    let server_id = "stub-mcp";
    tokio::spawn(stub_server_basic(
        server_stream,
        server_id.to_string(),
        job_id_str.clone(),
    ));

    let transport = DuplexTransport::new(client_stream);
    let mut gate = GateConfig::minimal();
    let echo_entry = echo_tool_registry_entry(server_id);
    let tool_id = echo_entry.tool_id.clone();
    gate.tool_registry.push(echo_entry);
    gate.tool_policies.insert(
        tool_id.clone(),
        ToolPolicy {
            required_capability: Some("fs.read".to_string()),
            requires_consent: false,
            path_argument: None,
        },
    );

    let client = GatedMcpClient::connect(
        server_id,
        transport,
        flight_recorder.clone(),
        registry,
        Arc::new(AllowAllConsent),
        gate,
        false,
    )
    .await?;

    client.refresh_tools().await?;
    let result = client
        .tools_call(ctx, tool_id.as_str(), json!({ "message": "hi" }))
        .await?;
    assert_eq!(result.get("echoed").and_then(|v| v.as_str()), Some("hi"));

    let conn_handle = recorder.connection();
    let conn = match conn_handle.lock() {
        Ok(conn) => conn,
        Err(poisoned) => poisoned.into_inner(),
    };
    let mut stmt = conn.prepare(
        "SELECT event_kind, job_id, payload FROM fr_events WHERE job_id = ? ORDER BY event_id ASC",
    )?;
    let rows = stmt.query_map(duckdb::params![job_id_str.clone()], |row| {
        let kind: String = row.get(0)?;
        let job_id: Option<String> = row.get(1)?;
        let payload: Option<String> = row.get(2)?;
        Ok((kind, job_id, payload))
    })?;

    let mut kinds = Vec::new();
    let mut payloads = Vec::new();
    for row in rows {
        let (kind, jid, payload_str) = row?;
        assert_eq!(jid.as_deref(), Some(job_id_str.as_str()));
        kinds.push(kind);
        if let Some(payload_str) = payload_str {
            payloads.push(serde_json::from_str::<Value>(&payload_str).unwrap_or(Value::Null));
        }
    }

    assert!(kinds.iter().any(|k| k == "tool.call"), "missing tool.call");
    assert!(
        kinds.iter().any(|k| k == "tool.result"),
        "missing tool.result"
    );
    assert!(
        kinds.iter().any(|k| k == "mcp.logging"),
        "missing mcp.logging"
    );

    let required = [
        "tool_name",
        "tool_version",
        "inputs",
        "outputs",
        "status",
        "duration_ms",
        "error_code",
        "job_id",
        "workflow_run_id",
        "trace_id",
        "capability_id",
    ];
    for payload in payloads
        .iter()
        .filter(|p| p.get("tool").is_some() || p.get("tool_name").is_some())
    {
        for key in required {
            assert!(
                payload.get(key).is_some(),
                "missing required payload key: {} (payload={})",
                key,
                payload
            );
        }
    }

    Ok(())
}

#[tokio::test]
async fn mcp_tool_call_allows_when_session_scoped_grants_satisfy_required_caps(
) -> Result<(), Box<dyn std::error::Error>> {
    let recorder = Arc::new(DuckDbFlightRecorder::new_in_memory(7)?);
    let flight_recorder: Arc<dyn FlightRecorder> = recorder.clone();
    let registry = Arc::new(CapabilityRegistry::new());

    let backend = embedded_test_backend().await?;
    let db = backend.database.clone();

    let job_id = Uuid::now_v7();
    let trace_id = Uuid::now_v7();
    let session_id = "sess-1";
    db.upsert_model_session(NewModelSession {
        engine_profile_binding: None,
        session_id: session_id.to_string(),
        parent_session_id: None,
        spawn_depth: 0,
        state: ModelSessionState::Created,
        model_id: "mcp-test".to_string(),
        backend: "local-test".to_string(),
        parameter_class: "default".to_string(),
        role: "assistant".to_string(),
        wp_id: None,
        mt_id: None,
        work_profile_id: None,
        execution_mode: "STANDARD".to_string(),
        memory_policy: "EPHEMERAL".to_string(),
        consent_receipt_id: None,
        capability_grants: vec!["fs.read".to_string()],
        capability_token_ids: None,
        // `model_sessions.job_id` is a referential link (`record<ai_jobs>`,
        // ASSERT record::exists); the gate resolves the session by session_id,
        // so the seeded session carries no fabricated job link.
        job_id: None,
        checkpoint_artifact_id: None,
        last_checkpoint_at: None,
        checkpoint_count: 0,
        agent: None,
        purpose: None,
    })
    .await?;

    let mut ctx = make_ctx_with_session(
        job_id,
        trace_id,
        session_id,
        vec!["fs.read".to_string()],
        AccessMode::AnalysisOnly,
    );
    ctx.job_id = None;

    let (client_stream, server_stream) = tokio::io::duplex(64 * 1024);
    let server_id = "stub-mcp";
    tokio::spawn(stub_server_basic(
        server_stream,
        server_id.to_string(),
        job_id.to_string(),
    ));

    let transport = DuplexTransport::new(client_stream);
    let mut gate = GateConfig::minimal();
    let echo_entry = echo_tool_registry_entry(server_id);
    let tool_id = echo_entry.tool_id.clone();
    gate.tool_registry.push(echo_entry);
    gate.tool_policies.insert(
        tool_id.clone(),
        ToolPolicy {
            required_capability: Some("fs.read".to_string()),
            requires_consent: false,
            path_argument: None,
        },
    );

    let client = GatedMcpClient::connect_with_db(
        server_id,
        transport,
        flight_recorder.clone(),
        registry,
        Arc::new(AllowAllConsent),
        gate,
        false,
        Arc::clone(&db),
    )
    .await?;

    client.refresh_tools().await?;
    let result = client
        .tools_call(ctx, tool_id.as_str(), json!({ "message": "hi" }))
        .await?;
    assert_eq!(result.get("echoed").and_then(|v| v.as_str()), Some("hi"));

    drop(client);
    drop(db);
    backend.close_and_remove().await?;
    Ok(())
}

#[tokio::test]
async fn mcp_tool_call_denies_when_session_scoped_grants_do_not_satisfy_required_caps(
) -> Result<(), Box<dyn std::error::Error>> {
    let recorder = Arc::new(DuckDbFlightRecorder::new_in_memory(7)?);
    let flight_recorder: Arc<dyn FlightRecorder> = recorder.clone();
    let registry = Arc::new(CapabilityRegistry::new());

    let backend = embedded_test_backend().await?;
    let db = backend.database.clone();

    let job_id = Uuid::now_v7();
    let trace_id = Uuid::now_v7();
    let session_id = "sess-1";
    db.upsert_model_session(NewModelSession {
        engine_profile_binding: None,
        session_id: session_id.to_string(),
        parent_session_id: None,
        spawn_depth: 0,
        state: ModelSessionState::Created,
        model_id: "mcp-test".to_string(),
        backend: "local-test".to_string(),
        parameter_class: "default".to_string(),
        role: "assistant".to_string(),
        wp_id: None,
        mt_id: None,
        work_profile_id: None,
        execution_mode: "STANDARD".to_string(),
        memory_policy: "EPHEMERAL".to_string(),
        consent_receipt_id: None,
        capability_grants: Vec::new(),
        capability_token_ids: None,
        // `model_sessions.job_id` is a referential link (`record<ai_jobs>`,
        // ASSERT record::exists); the gate resolves the session by session_id,
        // so the seeded session carries no fabricated job link.
        job_id: None,
        checkpoint_artifact_id: None,
        last_checkpoint_at: None,
        checkpoint_count: 0,
        agent: None,
        purpose: None,
    })
    .await?;

    let mut ctx = make_ctx_with_session(
        job_id,
        trace_id,
        session_id,
        vec!["fs.read".to_string()],
        AccessMode::AnalysisOnly,
    );
    ctx.job_id = None;

    let (client_stream, server_stream) = tokio::io::duplex(64 * 1024);
    let server_id = "stub-mcp";
    tokio::spawn(stub_server_basic(
        server_stream,
        server_id.to_string(),
        job_id.to_string(),
    ));

    let transport = DuplexTransport::new(client_stream);
    let mut gate = GateConfig::minimal();
    let echo_entry = echo_tool_registry_entry(server_id);
    let tool_id = echo_entry.tool_id.clone();
    gate.tool_registry.push(echo_entry);
    gate.tool_policies.insert(
        tool_id.clone(),
        ToolPolicy {
            required_capability: Some("fs.read".to_string()),
            requires_consent: false,
            path_argument: None,
        },
    );

    let client = GatedMcpClient::connect_with_db(
        server_id,
        transport,
        flight_recorder.clone(),
        registry,
        Arc::new(AllowAllConsent),
        gate,
        false,
        Arc::clone(&db),
    )
    .await?;

    client.refresh_tools().await?;
    let err = client
        .tools_call(ctx, tool_id.as_str(), json!({ "message": "hi" }))
        .await
        .expect_err("expected session-scoped capability denial");
    assert!(
        matches!(err, McpError::CapabilityDenied(ref msg) if msg.contains("session capability denied")),
        "unexpected error: {err:?}"
    );

    assert_tool_call_denied_event(&flight_recorder, trace_id, "fs.read").await?;

    drop(client);
    drop(db);
    backend.close_and_remove().await?;
    Ok(())
}

#[tokio::test]
async fn mcp_tool_call_denies_and_records_tool_call_when_session_scoped_grants_unavailable(
) -> Result<(), Box<dyn std::error::Error>> {
    let recorder = Arc::new(DuckDbFlightRecorder::new_in_memory(7)?);
    let flight_recorder: Arc<dyn FlightRecorder> = recorder.clone();
    let registry = Arc::new(CapabilityRegistry::new());

    let job_id = Uuid::now_v7();
    let trace_id = Uuid::now_v7();
    let session_id = "sess-1";
    let mut ctx = make_ctx_with_session(
        job_id,
        trace_id,
        session_id,
        vec!["fs.read".to_string()],
        AccessMode::AnalysisOnly,
    );
    ctx.job_id = None;

    let (client_stream, server_stream) = tokio::io::duplex(64 * 1024);
    let server_id = "stub-mcp";
    tokio::spawn(stub_server_basic(
        server_stream,
        server_id.to_string(),
        job_id.to_string(),
    ));

    let transport = DuplexTransport::new(client_stream);
    let mut gate = GateConfig::minimal();
    let echo_entry = echo_tool_registry_entry(server_id);
    let tool_id = echo_entry.tool_id.clone();
    gate.tool_registry.push(echo_entry);
    gate.tool_policies.insert(
        tool_id.clone(),
        ToolPolicy {
            required_capability: Some("fs.read".to_string()),
            requires_consent: false,
            path_argument: None,
        },
    );

    let client = GatedMcpClient::connect(
        server_id,
        transport,
        flight_recorder.clone(),
        registry,
        Arc::new(AllowAllConsent),
        gate,
        false,
    )
    .await?;

    client.refresh_tools().await?;
    let err = client
        .tools_call(ctx, tool_id.as_str(), json!({ "message": "hi" }))
        .await
        .expect_err("expected deny-by-default due to session grants lookup failure");
    assert!(
        matches!(err, McpError::CapabilityDenied(_)),
        "unexpected error: {err:?}"
    );

    assert_tool_call_denied_event(&flight_recorder, trace_id, "fs.read").await?;

    Ok(())
}

#[tokio::test]
async fn mcp_tool_call_denies_and_records_tool_call_when_child_session_widens_vs_parent_trust_003(
) -> Result<(), Box<dyn std::error::Error>> {
    let recorder = Arc::new(DuckDbFlightRecorder::new_in_memory(7)?);
    let flight_recorder: Arc<dyn FlightRecorder> = recorder.clone();
    let registry = Arc::new(CapabilityRegistry::new());

    let backend = embedded_test_backend().await?;
    let db = backend.database.clone();

    let job_id = Uuid::now_v7();
    let trace_id = Uuid::now_v7();
    let parent_session_id = "sess-parent";
    let child_session_id = "sess-child";

    db.upsert_model_session(NewModelSession {
        engine_profile_binding: None,
        session_id: parent_session_id.to_string(),
        parent_session_id: None,
        spawn_depth: 0,
        state: ModelSessionState::Created,
        model_id: "mcp-test".to_string(),
        backend: "local-test".to_string(),
        parameter_class: "default".to_string(),
        role: "assistant".to_string(),
        wp_id: None,
        mt_id: None,
        work_profile_id: None,
        execution_mode: "STANDARD".to_string(),
        memory_policy: "EPHEMERAL".to_string(),
        consent_receipt_id: None,
        capability_grants: Vec::new(),
        capability_token_ids: None,
        job_id: None,
        checkpoint_artifact_id: None,
        last_checkpoint_at: None,
        checkpoint_count: 0,
        agent: None,
        purpose: None,
    })
    .await?;

    db.upsert_model_session(NewModelSession {
        engine_profile_binding: None,
        session_id: child_session_id.to_string(),
        parent_session_id: Some(parent_session_id.to_string()),
        spawn_depth: 1,
        state: ModelSessionState::Created,
        model_id: "mcp-test".to_string(),
        backend: "local-test".to_string(),
        parameter_class: "default".to_string(),
        role: "assistant".to_string(),
        wp_id: None,
        mt_id: None,
        work_profile_id: None,
        execution_mode: "STANDARD".to_string(),
        memory_policy: "EPHEMERAL".to_string(),
        consent_receipt_id: None,
        capability_grants: vec!["fs.read".to_string()],
        capability_token_ids: None,
        // `model_sessions.job_id` is a referential link (`record<ai_jobs>`,
        // ASSERT record::exists); the gate resolves the session by session_id,
        // so the seeded session carries no fabricated job link.
        job_id: None,
        checkpoint_artifact_id: None,
        last_checkpoint_at: None,
        checkpoint_count: 0,
        agent: None,
        purpose: None,
    })
    .await?;

    let mut ctx = make_ctx_with_session(
        job_id,
        trace_id,
        child_session_id,
        vec!["fs.read".to_string()],
        AccessMode::AnalysisOnly,
    );
    ctx.job_id = None;

    let (client_stream, server_stream) = tokio::io::duplex(64 * 1024);
    let server_id = "stub-mcp";
    tokio::spawn(stub_server_basic(
        server_stream,
        server_id.to_string(),
        job_id.to_string(),
    ));

    let transport = DuplexTransport::new(client_stream);
    let mut gate = GateConfig::minimal();
    let echo_entry = echo_tool_registry_entry(server_id);
    let tool_id = echo_entry.tool_id.clone();
    gate.tool_registry.push(echo_entry);
    gate.tool_policies.insert(
        tool_id.clone(),
        ToolPolicy {
            required_capability: Some("fs.read".to_string()),
            requires_consent: false,
            path_argument: None,
        },
    );

    let client = GatedMcpClient::connect_with_db(
        server_id,
        transport,
        flight_recorder.clone(),
        registry,
        Arc::new(AllowAllConsent),
        gate,
        false,
        Arc::clone(&db),
    )
    .await?;

    client.refresh_tools().await?;
    let err = client
        .tools_call(ctx, tool_id.as_str(), json!({ "message": "hi" }))
        .await
        .expect_err("expected TRUST-003 parent narrowing denial");
    assert!(
        matches!(err, McpError::CapabilityDenied(ref msg) if msg.contains("exceeds parent")),
        "unexpected error: {err:?}"
    );

    assert_tool_call_denied_event(&flight_recorder, trace_id, "fs.read").await?;

    drop(client);
    drop(db);
    backend.close_and_remove().await?;
    Ok(())
}

#[tokio::test]
async fn mcp_tools_call_redacts_sensitive_output_before_return_and_recording(
) -> Result<(), Box<dyn std::error::Error>> {
    let recorder = Arc::new(DuckDbFlightRecorder::new_in_memory(7)?);
    let flight_recorder: Arc<dyn FlightRecorder> = recorder.clone();
    let registry = Arc::new(CapabilityRegistry::new());

    let job_id = Uuid::now_v7();
    let job_id_str = job_id.to_string();
    let trace_id = Uuid::now_v7();
    let ctx = make_ctx(
        job_id,
        trace_id,
        vec!["fs.read".to_string()],
        AccessMode::AnalysisOnly,
    );

    let (client_stream, server_stream) = tokio::io::duplex(64 * 1024);
    let server_id = "stub-mcp";
    tokio::spawn(stub_server_tool_call_returns_secret(
        server_stream,
        server_id.to_string(),
        job_id_str.clone(),
    ));

    let transport = DuplexTransport::new(client_stream);
    let mut gate = GateConfig::minimal();
    let echo_entry = echo_tool_registry_entry(server_id);
    let tool_id = echo_entry.tool_id.clone();
    gate.tool_registry.push(echo_entry);
    gate.tool_policies.insert(
        tool_id.clone(),
        ToolPolicy {
            required_capability: Some("fs.read".to_string()),
            requires_consent: false,
            path_argument: None,
        },
    );

    let client = GatedMcpClient::connect(
        server_id,
        transport,
        flight_recorder.clone(),
        registry,
        Arc::new(AllowAllConsent),
        gate,
        false,
    )
    .await?;

    client.refresh_tools().await?;
    let result = client
        .tools_call(ctx, tool_id.as_str(), json!({ "message": "hi" }))
        .await?;

    let echoed = result.get("echoed").and_then(|v| v.as_str()).unwrap_or("");
    let raw_secret = "aws_secret_access_key=AAAAAAAAAAAAAAAAAAAA";
    assert!(
        !echoed.contains(raw_secret),
        "expected secret to be redacted"
    );
    assert!(
        echoed.contains("[REDACTED:aws:secret_aws]"),
        "expected redaction marker in result"
    );

    let conn_handle = recorder.connection();
    let conn = match conn_handle.lock() {
        Ok(conn) => conn,
        Err(poisoned) => poisoned.into_inner(),
    };
    let payload_str: String = conn.query_row(
        "SELECT payload FROM fr_events WHERE event_kind = 'tool.result' AND job_id = ? ORDER BY event_id DESC LIMIT 1",
        duckdb::params![job_id_str.clone()],
        |row| row.get(0),
    )?;
    assert!(
        !payload_str.contains(raw_secret),
        "expected fr_events payload to be redacted"
    );
    let payload: Value = serde_json::from_str(&payload_str).unwrap_or(Value::Null);
    let tool_call_id = payload
        .get("tool_call_id")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let tool_call_id = Uuid::parse_str(tool_call_id).expect("tool_call_id uuid");
    let result_ref = payload
        .get("result_ref")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    assert!(
        result_ref.starts_with("artifact:"),
        "expected tool.result to contain result_ref artifact handle (payload={})",
        payload
    );
    let result_hash = payload
        .get("result_hash")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    assert_eq!(result_hash.len(), 64, "expected sha256 hex in result_hash");

    let stored_payload_str: String = conn.query_row(
        "SELECT CAST(payload AS VARCHAR) FROM tool_payloads WHERE tool_call_id = ? AND payload_kind = 'result'",
        duckdb::params![tool_call_id.to_string()],
        |row| row.get(0),
    )?;
    assert!(
        !stored_payload_str.contains(raw_secret),
        "expected stored tool payload to be redacted"
    );
    assert!(
        stored_payload_str.contains("[REDACTED:aws:secret_aws]"),
        "expected redaction marker in stored tool payload"
    );

    Ok(())
}

#[tokio::test]
async fn mcp_auto_reconnects_when_transport_severs() -> Result<(), Box<dyn std::error::Error>> {
    let recorder = Arc::new(DuckDbFlightRecorder::new_in_memory(7)?);
    let flight_recorder: Arc<dyn FlightRecorder> = recorder.clone();
    let registry = Arc::new(CapabilityRegistry::new());

    let job_id = Uuid::now_v7();
    let trace_id = Uuid::now_v7();
    let ctx = make_ctx(
        job_id,
        trace_id,
        vec!["fs.read".to_string()],
        AccessMode::AnalysisOnly,
    );

    let connect_calls = Arc::new(AtomicUsize::new(0));
    let transport = FlakyTestTransport::new(Arc::clone(&connect_calls));

    let mut gate = GateConfig::minimal();
    gate.request_timeout = Duration::from_millis(500);
    gate.reconnect.base_delay = Duration::from_millis(15);
    gate.reconnect.max_delay = Duration::from_millis(60);
    gate.reconnect.max_attempts = Some(8);
    let echo_entry = echo_tool_registry_entry("flaky-mcp");
    let tool_id = echo_entry.tool_id.clone();
    gate.tool_registry.push(echo_entry);
    gate.tool_policies.insert(
        tool_id.clone(),
        ToolPolicy {
            required_capability: Some("fs.read".to_string()),
            requires_consent: false,
            path_argument: None,
        },
    );

    let client = GatedMcpClient::connect(
        "flaky-mcp",
        transport,
        flight_recorder,
        registry,
        Arc::new(AllowAllConsent),
        gate,
        false,
    )
    .await?;

    client.refresh_tools().await?;
    let result = client
        .tools_call(ctx, tool_id.as_str(), json!({ "message": "hi" }))
        .await?;
    assert_eq!(result.get("echoed").and_then(|v| v.as_str()), Some("hi"));
    assert!(
        connect_calls.load(Ordering::SeqCst) >= 2,
        "expected at least one reconnect attempt"
    );

    Ok(())
}

#[tokio::test]
async fn mcp_logging_message_custom_event_kind_creates_breadcrumb(
) -> Result<(), Box<dyn std::error::Error>> {
    let recorder = Arc::new(DuckDbFlightRecorder::new_in_memory(7)?);
    let flight_recorder: Arc<dyn FlightRecorder> = recorder.clone();
    let registry = Arc::new(CapabilityRegistry::new());

    let job_id = Uuid::now_v7();
    let job_id_str = job_id.to_string();
    let trace_id = Uuid::now_v7();
    let ctx = make_ctx(
        job_id,
        trace_id,
        vec!["fs.read".to_string()],
        AccessMode::AnalysisOnly,
    );

    let (client_stream, server_stream) = tokio::io::duplex(64 * 1024);
    let server_id = "stub-mcp";
    tokio::spawn(stub_server_logging_custom_kind(
        server_stream,
        server_id.to_string(),
        job_id_str.clone(),
    ));

    let transport = DuplexTransport::new(client_stream);
    let mut gate = GateConfig::minimal();
    let echo_entry = echo_tool_registry_entry(server_id);
    let tool_id = echo_entry.tool_id.clone();
    gate.tool_registry.push(echo_entry);
    gate.tool_policies.insert(
        tool_id.clone(),
        ToolPolicy {
            required_capability: Some("fs.read".to_string()),
            requires_consent: false,
            path_argument: None,
        },
    );

    let client = GatedMcpClient::connect(
        server_id,
        transport,
        flight_recorder,
        registry,
        Arc::new(AllowAllConsent),
        gate,
        false,
    )
    .await?;

    client.refresh_tools().await?;
    let _ = client
        .tools_call(ctx, tool_id.as_str(), json!({ "message": "hi" }))
        .await?;

    let conn_handle = recorder.connection();
    let conn = match conn_handle.lock() {
        Ok(conn) => conn,
        Err(poisoned) => poisoned.into_inner(),
    };
    let mut stmt = conn.prepare(
        "SELECT event_kind, source, job_id FROM fr_events WHERE message = ? ORDER BY event_id ASC",
    )?;
    let rows = stmt.query_map(
        duckdb::params!["stub tool called (custom event kind)"],
        |row| {
            let kind: String = row.get(0)?;
            let source: String = row.get(1)?;
            let job_id: Option<String> = row.get(2)?;
            Ok((kind, source, job_id))
        },
    )?;

    let mut found_custom = false;
    let mut found_breadcrumb = false;
    for row in rows {
        let (kind, source, job_id) = row?;
        if kind == "stub.custom" && job_id.as_deref() == Some(job_id_str.as_str()) {
            found_custom = true;
        }
        if kind == "mcp.logging" && source == server_id && job_id.is_none() {
            found_breadcrumb = true;
        }
    }

    assert!(found_custom, "missing stub.custom");
    assert!(found_breadcrumb, "missing mcp.logging breadcrumb");

    Ok(())
}

#[tokio::test]
async fn mcp_schema_validation_failure_is_explicit() -> Result<(), Box<dyn std::error::Error>> {
    let recorder = Arc::new(DuckDbFlightRecorder::new_in_memory(7)?);
    let flight_recorder: Arc<dyn FlightRecorder> = recorder.clone();
    let registry = Arc::new(CapabilityRegistry::new());
    let job_id = Uuid::now_v7();
    let job_id_str = job_id.to_string();
    let trace_id = Uuid::now_v7();
    let ctx = make_ctx(
        job_id,
        trace_id,
        vec!["fs.read".to_string()],
        AccessMode::AnalysisOnly,
    );

    let (client_stream, server_stream) = tokio::io::duplex(64 * 1024);
    tokio::spawn(stub_server_basic(
        server_stream,
        "stub-mcp".to_string(),
        job_id_str,
    ));

    let transport = DuplexTransport::new(client_stream);
    let mut gate = GateConfig::minimal();
    let echo_entry = echo_tool_registry_entry("stub-mcp");
    let tool_id = echo_entry.tool_id.clone();
    gate.tool_registry.push(echo_entry);
    gate.tool_policies.insert(
        tool_id.clone(),
        ToolPolicy {
            required_capability: Some("fs.read".to_string()),
            requires_consent: false,
            path_argument: None,
        },
    );

    let client = GatedMcpClient::connect(
        "stub-mcp",
        transport,
        flight_recorder,
        registry,
        Arc::new(AllowAllConsent),
        gate,
        false,
    )
    .await?;
    client.refresh_tools().await?;

    let err = client
        .tools_call(ctx, tool_id.as_str(), json!({ "message": 123 }))
        .await
        .expect_err("expected schema validation error");
    assert!(matches!(err, McpError::SchemaValidation { .. }));
    Ok(())
}

#[tokio::test]
async fn mcp_capability_denied_blocks_tool_call() -> Result<(), Box<dyn std::error::Error>> {
    let recorder = Arc::new(DuckDbFlightRecorder::new_in_memory(7)?);
    let flight_recorder: Arc<dyn FlightRecorder> = recorder.clone();
    let registry = Arc::new(CapabilityRegistry::new());
    let job_id = Uuid::now_v7();
    let job_id_str = job_id.to_string();
    let trace_id = Uuid::now_v7();
    let ctx = make_ctx(job_id, trace_id, vec![], AccessMode::AnalysisOnly);

    let (client_stream, server_stream) = tokio::io::duplex(64 * 1024);
    tokio::spawn(stub_server_basic(
        server_stream,
        "stub-mcp".to_string(),
        job_id_str,
    ));

    let transport = DuplexTransport::new(client_stream);
    let mut gate = GateConfig::minimal();
    let echo_entry = echo_tool_registry_entry("stub-mcp");
    let tool_id = echo_entry.tool_id.clone();
    gate.tool_registry.push(echo_entry);
    gate.tool_policies.insert(
        tool_id.clone(),
        ToolPolicy {
            required_capability: Some("fs.read".to_string()),
            requires_consent: false,
            path_argument: None,
        },
    );

    let client = GatedMcpClient::connect(
        "stub-mcp",
        transport,
        flight_recorder,
        registry,
        Arc::new(AllowAllConsent),
        gate,
        false,
    )
    .await?;
    client.refresh_tools().await?;

    let err = client
        .tools_call(ctx, tool_id.as_str(), json!({ "message": "hi" }))
        .await
        .expect_err("expected capability denied");
    assert!(matches!(err, McpError::CapabilityDenied(_)));
    Ok(())
}

#[tokio::test]
async fn mcp_consent_deny_and_timeout_are_explicit() -> Result<(), Box<dyn std::error::Error>> {
    let recorder = Arc::new(DuckDbFlightRecorder::new_in_memory(7)?);
    let flight_recorder: Arc<dyn FlightRecorder> = recorder.clone();
    let registry = Arc::new(CapabilityRegistry::new());
    let job_id = Uuid::now_v7();
    let job_id_str = job_id.to_string();
    let trace_id = Uuid::now_v7();
    let ctx = make_ctx(
        job_id,
        trace_id,
        vec!["fs.read".to_string()],
        AccessMode::ApplyScoped,
    );

    let (client_stream, server_stream) = tokio::io::duplex(64 * 1024);
    tokio::spawn(stub_server_basic(
        server_stream,
        "stub-mcp".to_string(),
        job_id_str.clone(),
    ));

    let transport = DuplexTransport::new(client_stream);
    let mut gate = GateConfig::minimal();
    gate.consent_timeout = Duration::from_millis(10);
    let echo_entry = echo_tool_registry_entry("stub-mcp");
    let tool_id = echo_entry.tool_id.clone();
    gate.tool_registry.push(echo_entry);
    gate.tool_policies.insert(
        tool_id.clone(),
        ToolPolicy {
            required_capability: Some("fs.read".to_string()),
            requires_consent: true,
            path_argument: None,
        },
    );

    let client = GatedMcpClient::connect(
        "stub-mcp",
        transport,
        flight_recorder,
        registry.clone(),
        Arc::new(DenyAllConsent),
        gate.clone(),
        false,
    )
    .await?;
    client.refresh_tools().await?;
    let err = client
        .tools_call(ctx.clone(), tool_id.as_str(), json!({ "message": "hi" }))
        .await
        .expect_err("expected consent denied");
    assert!(matches!(err, McpError::ConsentDenied(_)));

    let (client_stream, server_stream) = tokio::io::duplex(64 * 1024);
    tokio::spawn(stub_server_basic(
        server_stream,
        "stub-mcp".to_string(),
        job_id_str,
    ));
    let transport = DuplexTransport::new(client_stream);
    let client = GatedMcpClient::connect(
        "stub-mcp",
        transport,
        Arc::new(DuckDbFlightRecorder::new_in_memory(7)?),
        registry,
        Arc::new(SlowConsent(Duration::from_millis(100))),
        gate,
        false,
    )
    .await?;
    client.refresh_tools().await?;
    let err = client
        .tools_call(ctx, tool_id.as_str(), json!({ "message": "hi" }))
        .await
        .expect_err("expected consent timeout");
    assert!(matches!(err, McpError::ConsentDenied(_)));

    Ok(())
}

#[tokio::test]
async fn mcp_timeout_sends_notifications_cancelled() -> Result<(), Box<dyn std::error::Error>> {
    let recorder = Arc::new(DuckDbFlightRecorder::new_in_memory(7)?);
    let flight_recorder: Arc<dyn FlightRecorder> = recorder.clone();
    let registry = Arc::new(CapabilityRegistry::new());
    let job_id = Uuid::now_v7();
    let trace_id = Uuid::now_v7();
    let ctx = make_ctx(
        job_id,
        trace_id,
        vec!["fs.read".to_string()],
        AccessMode::AnalysisOnly,
    );

    let (cancelled_tx, cancelled_rx) = oneshot::channel::<()>();
    let (client_stream, server_stream) = tokio::io::duplex(64 * 1024);
    tokio::spawn(stub_server_hang_until_cancelled(
        server_stream,
        cancelled_tx,
    ));

    let transport = DuplexTransport::new(client_stream);
    let mut gate = GateConfig::minimal();
    gate.request_timeout = Duration::from_millis(30);
    let echo_entry = echo_tool_registry_entry("stub-mcp");
    let tool_id = echo_entry.tool_id.clone();
    gate.tool_registry.push(echo_entry);
    gate.tool_policies.insert(
        tool_id.clone(),
        ToolPolicy {
            required_capability: Some("fs.read".to_string()),
            requires_consent: false,
            path_argument: None,
        },
    );

    let client = GatedMcpClient::connect(
        "stub-mcp",
        transport,
        flight_recorder,
        registry,
        Arc::new(AllowAllConsent),
        gate,
        false,
    )
    .await?;
    client.refresh_tools().await?;

    let err = client
        .tools_call(ctx, tool_id.as_str(), json!({ "message": "hi" }))
        .await
        .expect_err("expected timeout");
    assert!(matches!(err, McpError::Timeout(_)));

    tokio::time::timeout(Duration::from_secs(1), cancelled_rx)
        .await
        .expect("expected cancel notification")
        .expect("cancel receiver dropped");

    Ok(())
}

#[tokio::test]
async fn mcp_path_escape_and_symlink_are_blocked() -> Result<(), Box<dyn std::error::Error>> {
    let recorder = Arc::new(DuckDbFlightRecorder::new_in_memory(7)?);
    let flight_recorder: Arc<dyn FlightRecorder> = recorder.clone();
    let registry = Arc::new(CapabilityRegistry::new());
    let job_id = Uuid::now_v7();
    let job_id_str = job_id.to_string();
    let trace_id = Uuid::now_v7();

    let root = tempfile::tempdir()?;
    let root_path = root.path().to_path_buf();
    let inside = root.path().join("inside.txt");
    std::fs::write(&inside, b"ok")?;

    let mut ctx = make_ctx(
        job_id,
        trace_id,
        vec!["fs.read".to_string()],
        AccessMode::AnalysisOnly,
    );
    ctx.allowed_roots = vec![root_path.clone()];

    let (client_stream, server_stream) = tokio::io::duplex(64 * 1024);
    tokio::spawn(stub_server_basic(
        server_stream,
        "stub-mcp".to_string(),
        job_id_str,
    ));

    let transport = DuplexTransport::new(client_stream);
    let mut gate = GateConfig::minimal();
    let echo_entry = echo_tool_registry_entry("stub-mcp");
    let tool_id = echo_entry.tool_id.clone();
    gate.tool_registry.push(echo_entry);
    gate.tool_policies.insert(
        tool_id.clone(),
        ToolPolicy {
            required_capability: Some("fs.read".to_string()),
            requires_consent: false,
            path_argument: Some("path".to_string()),
        },
    );

    let client = GatedMcpClient::connect(
        "stub-mcp",
        transport,
        flight_recorder,
        registry,
        Arc::new(AllowAllConsent),
        gate,
        false,
    )
    .await?;
    client.refresh_tools().await?;

    // Allowed path under root.
    let ok = client
        .tools_call(
            ctx.clone(),
            tool_id.as_str(),
            json!({ "message": "hi", "path": inside.to_string_lossy() }),
        )
        .await?;
    assert!(ok.get("echoed").is_some());

    // Path traversal blocked.
    let err = client
        .tools_call(
            ctx.clone(),
            tool_id.as_str(),
            json!({ "message": "hi", "path": "../escape.txt" }),
        )
        .await
        .expect_err("expected traversal blocked");
    assert!(matches!(err, McpError::SecurityViolation(_)));

    // Gate decision is recorded for security denials.
    let conn_handle = recorder.connection();
    let conn = match conn_handle.lock() {
        Ok(conn) => conn,
        Err(poisoned) => poisoned.into_inner(),
    };
    let mut stmt = conn.prepare(
        "SELECT COUNT(*) FROM fr_events WHERE job_id = ? AND event_kind = 'mcp.gate.decision'",
    )?;
    let decision_count: i64 =
        stmt.query_row(duckdb::params![job_id.to_string()], |row| row.get(0))?;
    assert!(
        decision_count >= 1,
        "expected at least one mcp.gate.decision row"
    );

    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;
        let outside_dir = tempfile::tempdir()?;
        let outside_file = outside_dir.path().join("secret.txt");
        std::fs::write(&outside_file, b"secret")?;
        let link = root.path().join("link.txt");
        symlink(&outside_file, &link)?;

        let err = client
            .tools_call(
                ctx,
                tool_id.as_str(),
                json!({ "message": "hi", "path": link.to_string_lossy() }),
            )
            .await
            .expect_err("expected symlink blocked");
        assert!(matches!(err, McpError::SecurityViolation(_)));
    }

    Ok(())
}

#[tokio::test]
async fn stdio_transport_roundtrips_jsonrpc_and_rejects_double_connect(
) -> Result<(), Box<dyn std::error::Error>> {
    let (cmd, args): (&str, Vec<&str>) = if cfg!(windows) {
        ("cmd", vec!["/c", "more"])
    } else {
        ("cat", vec![])
    };

    let mut transport = StdioTransport::new(cmd, args.into_iter().map(|s| s.to_string()).collect());
    let mut connected = transport.connect().await?;

    connected
        .io
        .outgoing
        .send(JsonRpcMessage::Notification(JsonRpcNotification::new(
            "ping",
            Some(json!({ "n": 1 })),
        )))
        .await?;

    let echoed = tokio::time::timeout(Duration::from_secs(2), connected.io.incoming.recv())
        .await
        .expect("expected echoed jsonrpc message")
        .expect("transport closed");

    match echoed {
        JsonRpcMessage::Notification(n) => {
            assert_eq!(n.method, "ping");
            assert_eq!(n.params.as_ref().and_then(|p| p.get("n")), Some(&json!(1)));
        }
        other => panic!("unexpected echoed message: {other:?}"),
    }

    let err = match transport.connect().await {
        Ok(_) => panic!("expected double connect error"),
        Err(e) => e,
    };
    assert!(matches!(err, McpError::Transport(_)));

    drop(connected);
    drop(transport);
    Ok(())
}

#[tokio::test]
async fn duplex_transport_rejects_double_connect() {
    let (client_stream, _server_stream) = tokio::io::duplex(1024);
    let mut transport = DuplexTransport::new(client_stream);
    let _connected = transport.connect().await.expect("connect ok");
    let err = match transport.connect().await {
        Ok(_) => panic!("expected double connect error"),
        Err(e) => e,
    };
    assert!(matches!(err, McpError::Transport(_)));
}

#[test]
fn jsonrpc_helpers_cover_constructors_and_into_result() {
    let id_num = JsonRpcId::Number(7);
    assert_eq!(id_num.to_value(), json!(7));
    let id_str = JsonRpcId::String("x".to_string());
    assert_eq!(id_str.to_value(), json!("x"));

    let req = JsonRpcRequest::new(id_num.clone(), "tools/list", Some(json!({ "a": 1 })));
    assert_eq!(req.jsonrpc, "2.0");
    assert_eq!(req.method, "tools/list");

    let notif = JsonRpcNotification::new("logging/message", None);
    assert_eq!(notif.jsonrpc, "2.0");
    assert_eq!(notif.method, "logging/message");

    let cancelled = JsonRpcNotification::cancelled(id_num.clone());
    assert_eq!(cancelled.method, "notifications/cancelled");
    assert_eq!(
        cancelled.params.as_ref().and_then(|p| p.get("requestId")),
        Some(&json!(7))
    );

    let ok = JsonRpcResponse::ok(id_num.clone(), json!({ "k": true }));
    let ok_value = ok.into_result().expect("expected ok result");
    assert_eq!(ok_value.get("k"), Some(&json!(true)));

    let err = JsonRpcResponse::err(id_str.clone(), -32601, "method not found", None);
    let json_err = err.into_result().expect_err("expected json-rpc error");
    assert_eq!(json_err.code, -32601);

    let missing = JsonRpcResponse {
        jsonrpc: "2.0".to_string(),
        id: id_num,
        result: None,
        error: None,
    };
    let missing_err = missing
        .into_result()
        .expect_err("expected missing result error");
    assert_eq!(missing_err.code, -32603);
}

#[test]
fn mcp_error_from_serde_json_error_is_json_variant() {
    let parse_err = serde_json::from_str::<Value>("{").expect_err("parse must fail");
    let mcp: McpError = parse_err.into();
    assert!(matches!(mcp, McpError::Json(_)));
}

#[test]
fn canonicalize_under_roots_covers_error_branches() -> Result<(), Box<dyn std::error::Error>> {
    let root = tempfile::tempdir()?;
    let root_path = root.path().to_path_buf();
    let canonical_root = root_path.canonicalize()?;
    let inside = root.path().join("inside.txt");
    std::fs::write(&inside, b"ok")?;

    let ok = canonicalize_under_roots(&inside.to_string_lossy(), &[root_path.clone()])?;
    assert!(ok.starts_with(&canonical_root));

    let err = canonicalize_under_roots("", &[root_path.clone()]).expect_err("empty rejected");
    assert!(matches!(err, McpError::SecurityViolation(_)));

    let missing = canonicalize_under_roots("missing.txt", &[root_path.clone()])
        .expect_err("missing candidate rejected");
    assert!(matches!(missing, McpError::SecurityViolation(_)));

    let bogus_root = root.path().join("no-such-root");
    let err =
        canonicalize_under_roots("anything.txt", &[bogus_root]).expect_err("bad root rejected");
    assert!(matches!(err, McpError::SecurityViolation(_)));

    let outside_dir = tempfile::tempdir()?;
    let outside_file = outside_dir.path().join("outside.txt");
    std::fs::write(&outside_file, b"nope")?;
    let escaped = canonicalize_under_roots(&outside_file.to_string_lossy(), &[root_path])
        .expect_err("absolute path outside root rejected");
    assert!(matches!(escaped, McpError::SecurityViolation(_)));

    Ok(())
}

#[cfg(windows)]
#[test]
fn canonicalize_under_roots_rejects_windows_drive_relative_prefix() {
    let root = tempfile::tempdir().expect("tempdir");
    let root_path = root.path().to_path_buf();
    let err =
        canonicalize_under_roots("C:relative.txt", &[root_path]).expect_err("expected reject");
    assert!(matches!(err, McpError::SecurityViolation(_)));
}

// MCP204-REQUEST-LIFECYCLE: bounds, deadlines and settlement of one client, without a database.

struct ServerEnd {
    from_client: mpsc::Receiver<JsonRpcMessage>,
    to_client: mpsc::Sender<JsonRpcMessage>,
}

/// Hands the test the server side of every connection; `up` decides whether one can be made.
struct ScriptedTransport {
    ends: mpsc::UnboundedSender<ServerEnd>,
    up: Arc<AtomicBool>,
}

#[async_trait::async_trait]
impl McpTransport for ScriptedTransport {
    async fn connect(&mut self) -> handshake_core::mcp::errors::McpResult<ConnectedTransport> {
        if !self.up.load(Ordering::SeqCst) {
            return Err(McpError::Transport("server is down".to_string()));
        }
        let (outgoing, from_client) = mpsc::channel(1);
        let (to_client, incoming) = mpsc::channel(16);
        let _ = self.ends.send(ServerEnd {
            from_client,
            to_client,
        });
        Ok(ConnectedTransport {
            io: TransportIo { outgoing, incoming },
            tasks: TransportTasks::new(Vec::new()),
        })
    }
}

/// Answers nothing: a server request it is asked to handle never finishes.
struct StalledDispatcher;

#[async_trait::async_trait]
impl McpDispatcher for StalledDispatcher {
    fn handle_notification(&self, _: JsonRpcNotification) {}
    async fn handle_request(&self, _: JsonRpcRequest) -> JsonRpcResponse {
        std::future::pending().await
    }
    fn handle_response(&self, _: Option<PendingMeta>, _: &JsonRpcResponse) {}
}

async fn scripted_client(
    limits: McpLimits,
    reconnect: ReconnectConfig,
    request_timeout: Duration,
) -> (
    JsonRpcMcpClient,
    mpsc::UnboundedReceiver<ServerEnd>,
    Arc<AtomicBool>,
) {
    let (ends, servers) = mpsc::unbounded_channel();
    let up = Arc::new(AtomicBool::new(true));
    let transport = ScriptedTransport {
        ends,
        up: Arc::clone(&up),
    };
    let client = JsonRpcMcpClient::connect(
        transport,
        Arc::new(StalledDispatcher),
        McpClientConfig {
            limits,
            reconnect,
            request_timeout,
        },
    )
    .await
    .expect("connect scripted server");
    (client, servers, up)
}

fn quick_reconnect() -> ReconnectConfig {
    ReconnectConfig {
        base_delay: Duration::from_millis(5),
        max_delay: Duration::from_millis(10),
        max_attempts: Some(3),
        cooldown: Duration::from_millis(100),
        ..ReconnectConfig::default()
    }
}

async fn next_request(server: &mut ServerEnd) -> JsonRpcRequest {
    loop {
        let message = tokio::time::timeout(Duration::from_secs(5), server.from_client.recv())
            .await
            .expect("the client sends a request")
            .expect("connection open");
        if let JsonRpcMessage::Request(request) = message {
            return request;
        }
    }
}

async fn answer(server: &ServerEnd, id: JsonRpcId, result: Value) {
    server
        .to_client
        .send(JsonRpcMessage::Response(JsonRpcResponse::ok(id, result)))
        .await
        .expect("client reads");
}

async fn wait_until_not_ready(client: &JsonRpcMcpClient) {
    tokio::time::timeout(Duration::from_secs(5), async {
        while client.connection_state() == McpConnectionState::Ready {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .expect("the loss of the connection is noticed");
}

#[tokio::test]
async fn mcp_flood_is_refused_at_the_queue_and_pending_bounds() {
    let limits = McpLimits {
        max_pending_requests: 8,
        max_queued_requests: 4,
        ..McpLimits::default()
    };
    let (client, mut servers, _up) = scripted_client(
        limits,
        ReconnectConfig::default(),
        Duration::from_millis(300),
    )
    .await;
    // The server never reads.
    let _server = servers.recv().await.expect("first connection");

    let mut calls = Vec::new();
    let mut refused = 0u64;
    for _ in 0..200 {
        match client.send_request("tools/call", None, None) {
            Ok(call) => calls.push(call),
            Err(McpError::Overloaded(_)) => refused += 1,
            Err(other) => panic!("unexpected refusal: {other}"),
        }
        tokio::task::yield_now().await;
    }
    let health = client.health();
    // At most one message inside the transport and four waiting in the queue.
    assert!(calls.len() <= 5, "admitted {}", calls.len());
    assert_eq!(refused + calls.len() as u64, 200);
    assert!(health.queue.high_water_requests <= 4);
    assert!(health.high_water_pending <= 8);
    assert_eq!(health.queue.refused, refused);

    for call in calls {
        assert!(matches!(call.await, Err(McpError::Timeout(_))));
    }
    let health = client.health();
    assert_eq!(health.pending, 0);
    assert_eq!(health.queue.queued_requests, 0);
    assert_eq!(health.queue.queued_request_bytes, 0);
    // The one that was sent stays unsettled, and its cancellation had room beside a full queue.
    assert_eq!(health.unsettled, 1);
    assert_eq!(health.cancel_requests, 1);
}

#[tokio::test]
async fn mcp_pending_bound_refuses_the_request_above_it() {
    let limits = McpLimits {
        max_pending_requests: 2,
        ..McpLimits::default()
    };
    let (client, _servers, _up) = scripted_client(
        limits,
        ReconnectConfig::default(),
        Duration::from_secs(5),
    )
    .await;
    let first = client.send_request("tools/list", None, None).expect("first");
    let _second = client.send_request("tools/list", None, None).expect("second");
    assert!(matches!(
        client.send_request("tools/list", None, None),
        Err(McpError::Overloaded(_))
    ));
    assert_eq!(client.health().refused_pending, 1);
    drop(first);
    assert!(client.send_request("tools/list", None, None).is_ok());
}

#[tokio::test]
async fn mcp_oversized_frames_are_rejected_in_both_directions() {
    let (client_stream, server_stream) = tokio::io::duplex(64 * 1024);
    let limits = McpLimits {
        max_message_bytes: 256,
        ..McpLimits::default()
    };
    let client = JsonRpcMcpClient::connect(
        DuplexTransport::new(client_stream).with_max_message_bytes(256),
        Arc::new(StalledDispatcher),
        McpClientConfig {
            limits,
            reconnect: ReconnectConfig {
                enabled: false,
                ..ReconnectConfig::default()
            },
            request_timeout: Duration::from_secs(5),
        },
    )
    .await
    .expect("connect");

    assert!(matches!(
        client.send_request("tools/call", Some(json!({ "text": "a".repeat(1024) })), None),
        Err(McpError::Overloaded(_))
    ));
    assert_eq!(client.health().pending, 0);

    let call = client.send_request("tools/list", None, None).expect("admit");
    let (read_half, mut write_half) = tokio::io::split(server_stream);
    let mut lines = BufReader::new(read_half).lines();
    assert!(lines.next_line().await.expect("read").is_some());
    let mut oversized = vec![b'x'; 4096];
    oversized.push(b'\n');
    write_half.write_all(&oversized).await.expect("write");

    assert!(matches!(call.await, Err(McpError::OutcomeUnknown(_))));
    assert_eq!(
        client.health().last_fault,
        Some("the server sent a message above the size limit")
    );
}

#[tokio::test]
async fn mcp_request_expires_while_disconnected_without_being_sent() {
    let reconnect = ReconnectConfig {
        base_delay: Duration::from_secs(10),
        max_delay: Duration::from_secs(10),
        ..ReconnectConfig::default()
    };
    let (client, mut servers, _up) = scripted_client(
        McpLimits::default(),
        reconnect,
        Duration::from_millis(100),
    )
    .await;
    drop(servers.recv().await.expect("first connection"));
    wait_until_not_ready(&client).await;

    let call = client.send_request("tools/call", None, None).expect("admit");
    let observation = call.observation_handle();
    assert!(matches!(call.await, Err(McpError::Timeout(_))));
    assert_eq!(
        observation.snapshot().expect("snapshot").dispatch,
        McpDispatchState::NotSent
    );
    let health = client.health();
    assert_eq!(health.queue.queued_requests, 0);
    assert_eq!(health.cancel_requests, 0);
    assert_eq!(health.unsettled, 0);
}

#[tokio::test]
async fn mcp_reconnect_gives_up_with_an_open_circuit_and_recovers_on_request() {
    let (client, mut servers, up) = scripted_client(
        McpLimits::default(),
        quick_reconnect(),
        Duration::from_secs(5),
    )
    .await;
    up.store(false, Ordering::SeqCst);
    drop(servers.recv().await.expect("first connection"));
    wait_until_not_ready(&client).await;

    let waiting = client.send_request("tools/call", None, None).expect("admit");
    assert!(matches!(waiting.await, Err(McpError::CircuitOpen(_))));
    assert_eq!(client.connection_state(), McpConnectionState::CircuitOpen);
    assert!(matches!(
        client.send_request("tools/call", None, None),
        Err(McpError::CircuitOpen(_))
    ));

    up.store(true, Ordering::SeqCst);
    tokio::time::sleep(Duration::from_millis(150)).await;
    let call = client.send_request("tools/list", None, None).expect("admit");
    let mut server = servers.recv().await.expect("replacement");
    let request = next_request(&mut server).await;
    answer(&server, request.id, json!({ "tools": [] })).await;
    assert_eq!(call.await.expect("answered"), json!({ "tools": [] }));
    assert_eq!(client.connection_state(), McpConnectionState::Ready);
}

#[tokio::test]
async fn mcp_reconnect_never_replays_a_sent_request() {
    let (client, mut servers, _up) = scripted_client(
        McpLimits::default(),
        quick_reconnect(),
        Duration::from_secs(5),
    )
    .await;
    let mut first = servers.recv().await.expect("first connection");
    let call = client.send_request("tools/call", None, None).expect("admit");
    let sent = next_request(&mut first).await;
    drop(first);
    assert!(matches!(call.await, Err(McpError::OutcomeUnknown(_))));

    let mut second = servers.recv().await.expect("replacement");
    let next = client.send_request("tools/list", None, None).expect("admit");
    let request = next_request(&mut second).await;
    assert_ne!(request.id, sent.id);
    assert_eq!(request.method, "tools/list");
    answer(&second, request.id, json!({ "tools": [] })).await;
    assert!(next.await.is_ok());
    let health = client.health();
    assert_eq!(health.queue.generation, 1);
    assert_eq!(health.unsettled, 1);
}

#[tokio::test]
async fn mcp_slow_server_request_handlers_do_not_block_matching() {
    let limits = McpLimits {
        max_inbound_handlers: 2,
        ..McpLimits::default()
    };
    let (client, mut servers, _up) = scripted_client(
        limits,
        ReconnectConfig::default(),
        Duration::from_millis(500),
    )
    .await;
    let mut server = servers.recv().await.expect("first connection");
    for index in 0..6 {
        server
            .to_client
            .send(JsonRpcMessage::Request(JsonRpcRequest::new(
                JsonRpcId::Number(1000 + index),
                "ping",
                None,
            )))
            .await
            .expect("client reads");
    }
    let call = client.send_request("tools/list", None, None).expect("admit");

    let (mut busy, mut ours) = (0, None);
    while busy < 4 || ours.is_none() {
        match tokio::time::timeout(Duration::from_secs(5), server.from_client.recv())
            .await
            .expect("message")
            .expect("connection open")
        {
            JsonRpcMessage::Response(response) => {
                assert!(response.error.is_some());
                busy += 1;
            }
            JsonRpcMessage::Request(request) => ours = Some(request),
            JsonRpcMessage::Notification(_) => {}
        }
    }
    answer(
        &server,
        ours.expect("request").id,
        json!({ "tools": [] }),
    )
    .await;
    assert!(call.await.is_ok(), "stalled handlers must not delay the answer");
    assert_eq!(client.health().inbound_refused, 4);

    // The two admitted handlers end at their deadline.
    for _ in 0..2 {
        let message = tokio::time::timeout(Duration::from_secs(5), server.from_client.recv())
            .await
            .expect("timed out handler answers")
            .expect("connection open");
        assert!(matches!(
            message,
            JsonRpcMessage::Response(response) if response.error.is_some()
        ));
    }
}

#[tokio::test]
async fn mcp_refused_dispatch_check_keeps_the_request_from_the_server() {
    let (client, mut servers, _up) = scripted_client(
        McpLimits::default(),
        ReconnectConfig::default(),
        Duration::from_secs(5),
    )
    .await;
    let mut server = servers.recv().await.expect("first connection");
    type Verdict = std::pin::Pin<
        Box<dyn std::future::Future<Output = handshake_core::mcp::errors::McpResult<()>> + Send>,
    >;
    let check: DispatchCheck = Arc::new(|| -> Verdict {
        Box::pin(async { Err(McpError::CapabilityDenied("revoked".to_string())) })
    });
    let refused = client
        .send_request_checked(
            JsonRpcId::Number(500),
            "tools/call",
            None,
            None,
            Some(check),
        )
        .expect("admit");
    assert!(matches!(refused.await, Err(McpError::CapabilityDenied(_))));

    let call = client.send_request("tools/list", None, None).expect("admit");
    let request = next_request(&mut server).await;
    assert_eq!(request.method, "tools/list");
    answer(&server, request.id, json!({ "tools": [] })).await;
    assert!(call.await.is_ok());
}
