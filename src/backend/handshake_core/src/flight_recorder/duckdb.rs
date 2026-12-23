use std::{
    str::FromStr,
    sync::{Arc, Mutex},
};

use async_trait::async_trait;
use chrono::{DateTime, NaiveDateTime, Utc};
use duckdb::{Connection as DuckDbConnection, ToSql};
use serde_json::Value;
use uuid::Uuid;

use crate::ace::ArtifactHandle;
use crate::diagnostics::{
    aggregate_grouped, apply_metadata, diagnostic_metadata, DiagFilter, Diagnostic,
    DiagnosticActor, DiagnosticSeverity, DiagnosticSource, DiagnosticSurface, DiagnosticsStore,
    LinkConfidence, ProblemGroup,
};
use crate::storage::StorageError;

use super::{
    canonical_json_sha256_hex, FlightRecorder, FlightRecorderActor, FlightRecorderEvent,
    FlightRecorderEventType, FrEvt003Diagnostic, RecorderError,
};

/// The scope that ingestion stamps into the payload of an event.
const EVENT_SCOPE_FIELDS: [&str; 5] = [
    "owner_account_id",
    "actor_principal_id",
    "authenticated_session_id",
    "access_space_id",
    "workspace_id",
];

pub struct DuckDbFlightRecorder {
    conn: Arc<Mutex<DuckDbConnection>>,
    retention_days: u32,
    #[cfg(all(feature = "test-utils", feature = "duckdb-flight-recorder"))]
    proof_control: Arc<super::shutdown_proof::RecorderProofControl>,
}

pub(crate) fn store_terminal_output_redacted(
    conn: &DuckDbConnection,
    event_id: Uuid,
    stdout_redacted: &str,
    stderr_redacted: &str,
) -> Result<(), RecorderError> {
    conn.execute(
        r#"
        INSERT INTO terminal_output (
            event_id,
            ts_utc,
            stdout_redacted,
            stderr_redacted
        ) VALUES (?, CURRENT_TIMESTAMP, ?, ?)
    "#,
        duckdb::params![event_id.to_string(), stdout_redacted, stderr_redacted],
    )
    .map_err(|e| RecorderError::SinkError(e.to_string()))?;

    Ok(())
}

pub(crate) fn store_tool_payload_redacted(
    conn: &DuckDbConnection,
    tool_call_id: Uuid,
    payload_kind: &str,
    payload_redacted: &Value,
) -> Result<(ArtifactHandle, String), RecorderError> {
    let payload_sha256 = canonical_json_sha256_hex(payload_redacted);
    let artifact_path =
        format!("data/flight_recorder/tool_payloads/{tool_call_id}/{payload_kind}.json");
    let payload_str = serde_json::to_string(payload_redacted)
        .map_err(|e| RecorderError::InvalidEvent(e.to_string()))?;

    conn.execute(
        r#"
        INSERT INTO tool_payloads (
            tool_call_id,
            payload_kind,
            ts_utc,
            artifact_path,
            payload,
            payload_sha256
        ) VALUES (?, ?, CURRENT_TIMESTAMP, ?, ?, ?)
    "#,
        duckdb::params![
            tool_call_id.to_string(),
            payload_kind,
            artifact_path.clone(),
            payload_str,
            payload_sha256.clone()
        ],
    )
    .map_err(|e| RecorderError::SinkError(e.to_string()))?;

    Ok((
        ArtifactHandle::new(tool_call_id, artifact_path),
        payload_sha256,
    ))
}

/// The login session and workspace of the signed-in request that records `event` right now, for an
/// event that names no author itself. The session never comes from the event.
///
/// The one workspace of the event must be the one the request is authorized for. A Loom block route
/// is authorized for the block instead; there the event must be about exactly that block. Memory
/// events are left out: their stored receipt names the author, see
/// [`DuckDbFlightRecorder::memory_event_receipts`].
fn request_owner(event: &FlightRecorderEvent) -> Option<(String, String)> {
    use super::FlightRecorderEventType as Kind;
    if matches!(
        event.event_type,
        Kind::MemoryWriteProposed
            | Kind::MemoryWriteReviewed
            | Kind::MemoryWriteCommitted
            | Kind::MemoryPackBuilt
            | Kind::MemoryItemStatusChanged
    ) || names_author(&event.payload)
    {
        return None;
    }
    let [workspace_id] = event.wsids.as_slice() else {
        return None;
    };
    if event
        .payload
        .get("workspace_id")
        .is_some_and(|named| named.as_str() != Some(workspace_id.as_str()))
    {
        return None;
    }
    let scope = crate::storage::surreal::current_record_user_scope()?;
    let authorized = scope.workspace_id?;
    let own_block = matches!(
        event.event_type,
        Kind::LoomBlockUpdated | Kind::LoomBlockDeleted
    ) && event.payload.get("block_id").and_then(Value::as_str)
        == Some(authorized.as_str());
    (authorized == *workspace_id || own_block).then(|| (scope.session_id, workspace_id.clone()))
}

/// The login session and workspace of the signed-in request that records `diagnostic` right now. A
/// diagnostic that names another workspace than the one the request is authorized for has no owner.
/// A request without any workspace, such as the creation of one, owns a diagnostic without one.
fn diagnostic_owner(diagnostic: &Diagnostic) -> Option<(String, Option<String>)> {
    let scope = crate::storage::surreal::current_record_user_scope()?;
    if diagnostic.wsid.is_some() && diagnostic.wsid != scope.workspace_id {
        return None;
    }
    Some((scope.session_id, scope.workspace_id))
}

/// Whose diagnostics are read: those recorded inside a request of one of `sessions` that was
/// authorized for `workspace_id` or that had no workspace at all. Both must come from the authorized login of the reader.
pub(crate) struct DiagnosticOwner {
    pub(crate) sessions: Vec<String>,
    pub(crate) workspace_id: String,
}

fn problem_groups(diagnostics: Vec<Diagnostic>, limit: Option<u32>) -> Vec<ProblemGroup> {
    let mut grouped = aggregate_grouped(diagnostics);
    if let Some(limit) = limit {
        grouped.truncate(limit as usize);
    }
    grouped
        .into_iter()
        .map(|diag| ProblemGroup {
            fingerprint: diag.fingerprint.clone(),
            count: diag.count.unwrap_or(1),
            first_seen: diag.first_seen.unwrap_or(diag.timestamp),
            last_seen: diag.last_seen.unwrap_or(diag.timestamp),
            sample: diag,
        })
        .collect()
}

/// Whether the payload itself carries a part of the author's scope.
fn names_author(payload: &Value) -> bool {
    EVENT_SCOPE_FIELDS
        .iter()
        .any(|field| *field != "workspace_id" && payload.get(field).is_some())
}

/// Deletes the events that match `condition` together with their owners.
fn delete_events(
    conn: &DuckDbConnection,
    condition: &str,
    params: impl duckdb::Params,
) -> Result<usize, RecorderError> {
    let delete = || -> duckdb::Result<usize> {
        let transaction = conn.unchecked_transaction()?;
        let deleted =
            transaction.execute(&format!("DELETE FROM events WHERE {condition}"), params)?;
        transaction.execute(
            "DELETE FROM event_owners WHERE NOT EXISTS (\
             SELECT 1 FROM events WHERE events.event_id = event_owners.event_id)",
            duckdb::params![],
        )?;
        transaction.commit()?;
        Ok(deleted)
    };
    delete().map_err(|error| RecorderError::SinkError(error.to_string()))
}

fn map_db_error(err: duckdb::Error) -> StorageError {
    StorageError::Database(err.to_string())
}

fn map_recorder_error(err: RecorderError) -> StorageError {
    StorageError::Database(err.to_string())
}

fn parse_timestamp(raw: String) -> Result<DateTime<Utc>, StorageError> {
    if let Ok(dt) = DateTime::parse_from_rfc3339(raw.trim()) {
        return Ok(dt.with_timezone(&Utc));
    }

    let trimmed = raw.trim();
    let formats = [
        "%Y-%m-%d %H:%M:%S%.f",
        "%Y-%m-%d %H:%M:%S",
        "%Y-%m-%dT%H:%M:%S%.f",
        "%Y-%m-%dT%H:%M:%S",
    ];
    for fmt in formats {
        if let Ok(naive) = NaiveDateTime::parse_from_str(trimmed, fmt) {
            return Ok(DateTime::<Utc>::from_naive_utc_and_offset(naive, Utc));
        }
    }

    Err(StorageError::Serialization(format!(
        "unparseable timestamp: {trimmed}"
    )))
}

fn format_duckdb_timestamp(timestamp: DateTime<Utc>) -> String {
    timestamp
        .naive_utc()
        .format("%Y-%m-%d %H:%M:%S%.f")
        .to_string()
}

fn actor_for_diagnostic(actor: Option<DiagnosticActor>) -> FlightRecorderActor {
    match actor {
        Some(DiagnosticActor::Human) => FlightRecorderActor::Human,
        Some(DiagnosticActor::Agent) => FlightRecorderActor::Agent,
        Some(DiagnosticActor::System) | None => FlightRecorderActor::System,
    }
}

fn map_diagnostic_row(row: &duckdb::Row) -> Result<Diagnostic, StorageError> {
    let id_str: String = row.get(0).map_err(map_db_error)?;
    let fingerprint: String = row.get(1).map_err(map_db_error)?;
    let title: String = row.get(2).map_err(map_db_error)?;
    let message: Option<String> = row.get(3).map_err(map_db_error)?;
    let severity_raw: String = row.get(4).map_err(map_db_error)?;
    let source_raw: String = row.get(5).map_err(map_db_error)?;
    let surface_raw: String = row.get(6).map_err(map_db_error)?;
    let tool: Option<String> = row.get(7).map_err(map_db_error)?;
    let code: Option<String> = row.get(8).map_err(map_db_error)?;
    let wsid: Option<String> = row.get(9).map_err(map_db_error)?;
    let job_id: Option<String> = row.get(10).map_err(map_db_error)?;
    let link_conf_raw: Option<String> = row.get(11).map_err(map_db_error)?;
    let timestamp_raw: String = row.get(12).map_err(map_db_error)?;
    let metadata_raw: Option<String> = row.get(13).map_err(map_db_error)?;

    let id = Uuid::parse_str(&id_str)
        .map_err(|e| StorageError::Serialization(format!("invalid diagnostic id: {e}")))?;
    let severity = DiagnosticSeverity::from_str(&severity_raw)
        .map_err(|e| StorageError::Serialization(e.to_string()))?;
    let source = DiagnosticSource::from_str(&source_raw)
        .map_err(|e| StorageError::Serialization(e.to_string()))?;
    let surface = DiagnosticSurface::from_str(&surface_raw)
        .map_err(|e| StorageError::Serialization(e.to_string()))?;
    let link_confidence = link_conf_raw
        .as_deref()
        .map(LinkConfidence::from_str)
        .transpose()
        .map_err(|e| StorageError::Serialization(e.to_string()))?
        .unwrap_or_default();
    let timestamp = parse_timestamp(timestamp_raw)?;

    let mut diagnostic = Diagnostic {
        id,
        fingerprint,
        title,
        message: message.unwrap_or_default(),
        severity,
        source,
        surface,
        tool,
        code,
        tags: None,
        wsid,
        job_id,
        model_id: None,
        actor: None,
        capability_id: None,
        policy_decision_id: None,
        locations: None,
        evidence_refs: None,
        link_confidence,
        status: None,
        count: None,
        first_seen: None,
        last_seen: None,
        timestamp,
        updated_at: None,
    };

    if let Some(meta_str) = metadata_raw {
        if let Ok(meta_val) = serde_json::from_str::<Value>(&meta_str) {
            apply_metadata(&mut diagnostic, &meta_val);
        }
    }

    Ok(diagnostic)
}

impl DuckDbFlightRecorder {
    pub fn new(
        conn: Arc<Mutex<DuckDbConnection>>,
        retention_days: u32,
    ) -> Result<Self, RecorderError> {
        let recorder = Self {
            conn,
            retention_days,
            #[cfg(all(feature = "test-utils", feature = "duckdb-flight-recorder"))]
            proof_control: Arc::new(super::shutdown_proof::RecorderProofControl::default()),
        };
        recorder.init_schema()?;
        Ok(recorder)
    }

    pub fn new_on_path(path: &std::path::Path, retention_days: u32) -> Result<Self, RecorderError> {
        let conn =
            DuckDbConnection::open(path).map_err(|e| RecorderError::SinkError(e.to_string()))?;
        Self::new(Arc::new(Mutex::new(conn)), retention_days)
    }

    pub fn new_in_memory(retention_days: u32) -> Result<Self, RecorderError> {
        let conn = DuckDbConnection::open_in_memory()
            .map_err(|e| RecorderError::SinkError(e.to_string()))?;
        Self::new(Arc::new(Mutex::new(conn)), retention_days)
    }

    pub fn connection(&self) -> Arc<Mutex<DuckDbConnection>> {
        self.conn.clone()
    }

    fn init_schema(&self) -> Result<(), RecorderError> {
        let conn = self.conn.lock().map_err(|_| RecorderError::LockError)?;

        conn.execute_batch(
            r#"
            CREATE SEQUENCE IF NOT EXISTS flight_recorder_ingest_seq START 1;
            CREATE TABLE IF NOT EXISTS events (
                event_id UUID PRIMARY KEY,
                trace_id UUID NOT NULL,
                timestamp TIMESTAMPTZ NOT NULL DEFAULT current_timestamp,
                ingest_sequence BIGINT DEFAULT nextval('flight_recorder_ingest_seq'),
                actor TEXT NOT NULL,
                actor_id TEXT NOT NULL,
                event_type TEXT NOT NULL,
                job_id TEXT,
                workflow_id TEXT,
                model_id TEXT,
                model_session_id TEXT,
                activity_span_id TEXT,
                session_span_id TEXT,
                capability_id TEXT,
                policy_decision_id TEXT,
                wsids JSON,
                payload JSON NOT NULL
            );
            CREATE TABLE IF NOT EXISTS event_owners (
                event_id UUID PRIMARY KEY,
                session_id TEXT NOT NULL,
                workspace_id TEXT NOT NULL
            );
        "#,
        )
        .map_err(|e| RecorderError::SinkError(e.to_string()))?;

        conn.execute_batch(
            r#"
            ALTER TABLE events ADD COLUMN IF NOT EXISTS actor_id TEXT;
            ALTER TABLE events ADD COLUMN IF NOT EXISTS actor TEXT;
            ALTER TABLE events ADD COLUMN IF NOT EXISTS trace_id UUID;
            ALTER TABLE events ADD COLUMN IF NOT EXISTS event_id UUID;
            ALTER TABLE events ADD COLUMN IF NOT EXISTS workflow_id TEXT;
            ALTER TABLE events ADD COLUMN IF NOT EXISTS model_id TEXT;
            ALTER TABLE events ADD COLUMN IF NOT EXISTS model_session_id TEXT;
            ALTER TABLE events ADD COLUMN IF NOT EXISTS activity_span_id TEXT;
            ALTER TABLE events ADD COLUMN IF NOT EXISTS session_span_id TEXT;
            ALTER TABLE events ADD COLUMN IF NOT EXISTS capability_id TEXT;
            ALTER TABLE events ADD COLUMN IF NOT EXISTS policy_decision_id TEXT;
            ALTER TABLE events ADD COLUMN IF NOT EXISTS wsids JSON;
            ALTER TABLE events ADD COLUMN IF NOT EXISTS payload JSON;
            ALTER TABLE events ADD COLUMN IF NOT EXISTS timestamp TIMESTAMPTZ;
            ALTER TABLE events ADD COLUMN IF NOT EXISTS event_type TEXT;
            ALTER TABLE events ADD COLUMN IF NOT EXISTS job_id TEXT;
            ALTER TABLE events ADD COLUMN IF NOT EXISTS ingest_sequence BIGINT;
            UPDATE events SET ingest_sequence = nextval('flight_recorder_ingest_seq') WHERE ingest_sequence IS NULL;
        "#,
        )
        .map_err(|e| RecorderError::SinkError(e.to_string()))?;

        conn.execute_batch(
            r#"
            CREATE INDEX IF NOT EXISTS idx_events_trace_id ON events(trace_id);
            CREATE INDEX IF NOT EXISTS idx_events_job_id ON events(job_id);
            CREATE INDEX IF NOT EXISTS idx_events_model_session_id ON events(model_session_id);
            CREATE INDEX IF NOT EXISTS idx_events_timestamp ON events(timestamp);
        "#,
        )
        .map_err(|e| RecorderError::SinkError(e.to_string()))?;

        conn.execute_batch(
            r#"
            CREATE TABLE IF NOT EXISTS diagnostics (
                id UUID PRIMARY KEY,
                fingerprint VARCHAR NOT NULL,
                title VARCHAR NOT NULL,
                message TEXT,
                severity ENUM('fatal', 'error', 'warning', 'info', 'hint'),
                source VARCHAR NOT NULL,
                surface VARCHAR NOT NULL,
                tool VARCHAR,
                code VARCHAR,
                wsid VARCHAR,
                job_id UUID,
                link_confidence ENUM('direct', 'inferred', 'ambiguous', 'unlinked'),
                timestamp TIMESTAMP NOT NULL,
                metadata JSON
            );
            CREATE INDEX IF NOT EXISTS idx_diag_fingerprint ON diagnostics(fingerprint);
            CREATE INDEX IF NOT EXISTS idx_diag_job_id ON diagnostics(job_id);
            CREATE TABLE IF NOT EXISTS diagnostic_owners (
                diagnostic_id UUID PRIMARY KEY,
                session_id TEXT NOT NULL,
                workspace_id TEXT
            );
        "#,
        )
        .map_err(|e| RecorderError::SinkError(e.to_string()))?;

        conn.execute_batch(
            r#"
            CREATE TABLE IF NOT EXISTS fr_events (
                event_id        BIGINT PRIMARY KEY,
                ts_utc          TIMESTAMP NOT NULL,
                session_id      TEXT,
                task_id         TEXT,
                job_id          TEXT,
                workflow_run_id TEXT,
                event_kind      TEXT NOT NULL,
                source          TEXT NOT NULL,
                level           TEXT,
                message         TEXT,
                payload         JSON
            );
            CREATE INDEX IF NOT EXISTS idx_fr_events_job_id ON fr_events(job_id);
            CREATE INDEX IF NOT EXISTS idx_fr_events_kind ON fr_events(event_kind);
        "#,
        )
        .map_err(|e| RecorderError::SinkError(e.to_string()))?;

        conn.execute_batch(
            r#"
            CREATE TABLE IF NOT EXISTS terminal_output (
                event_id UUID PRIMARY KEY,
                ts_utc TIMESTAMP NOT NULL,
                stdout_redacted TEXT,
                stderr_redacted TEXT
            );
            CREATE INDEX IF NOT EXISTS idx_terminal_output_ts ON terminal_output(ts_utc);
        "#,
        )
        .map_err(|e| RecorderError::SinkError(e.to_string()))?;

        conn.execute_batch(
            r#"
            CREATE TABLE IF NOT EXISTS tool_payloads (
                tool_call_id UUID NOT NULL,
                payload_kind TEXT NOT NULL,
                ts_utc TIMESTAMP NOT NULL,
                artifact_path TEXT NOT NULL,
                payload JSON NOT NULL,
                payload_sha256 TEXT NOT NULL,
                PRIMARY KEY(tool_call_id, payload_kind)
            );
            CREATE INDEX IF NOT EXISTS idx_tool_payloads_ts ON tool_payloads(ts_utc);
        "#,
        )
        .map_err(|e| RecorderError::SinkError(e.to_string()))?;

        Ok(())
    }

    fn insert_diagnostic_row(
        &self,
        diagnostic: &Diagnostic,
        metadata: &Value,
    ) -> Result<(), StorageError> {
        let meta_str = serde_json::to_string(metadata)?;
        let conn = self
            .conn
            .lock()
            .map_err(|_| StorageError::Database("lock error".into()))?;
        let job_uuid = match diagnostic.job_id.as_deref() {
            Some(raw) => Some(
                Uuid::parse_str(raw)
                    .map_err(|_| StorageError::Validation("invalid job_id uuid"))?,
            ),
            None => None,
        };

        // The row and its owner are stored together or not at all.
        let transaction = conn.unchecked_transaction().map_err(map_db_error)?;
        conn.execute(
            r#"
            INSERT INTO diagnostics (
                id,
                fingerprint,
                title,
                message,
                severity,
                source,
                surface,
                tool,
                code,
                wsid,
                job_id,
                link_confidence,
                timestamp,
                metadata
            ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
            "#,
            duckdb::params![
                diagnostic.id.to_string(),
                diagnostic.fingerprint,
                diagnostic.title,
                diagnostic.message,
                diagnostic.severity.as_str(),
                diagnostic.source.as_str(),
                diagnostic.surface.as_str(),
                diagnostic.tool.as_ref(),
                diagnostic.code.as_ref(),
                diagnostic.wsid.as_ref(),
                job_uuid.map(|j| j.to_string()),
                diagnostic.link_confidence.as_str(),
                format_duckdb_timestamp(diagnostic.timestamp),
                meta_str
            ],
        )
        .map_err(map_db_error)?;
        if let Some((session_id, workspace_id)) = diagnostic_owner(diagnostic) {
            conn.execute(
                "INSERT INTO diagnostic_owners (diagnostic_id, session_id, workspace_id) VALUES (?, ?, ?)",
                duckdb::params![diagnostic.id.to_string(), session_id, workspace_id],
            )
            .map_err(map_db_error)?;
        }
        transaction.commit().map_err(map_db_error)
    }

    fn query_diagnostics(&self, filter: DiagFilter) -> Result<Vec<Diagnostic>, StorageError> {
        let conn = self
            .conn
            .lock()
            .map_err(|_| StorageError::Database("lock error".into()))?;
        Self::select_diagnostics(&conn, filter, Vec::new(), Vec::new())
    }

    /// The diagnostics of `owner` that match `filter`.
    pub(crate) fn own_diagnostics(
        conn: &Mutex<DuckDbConnection>,
        filter: DiagFilter,
        owner: &DiagnosticOwner,
    ) -> Result<Vec<Diagnostic>, StorageError> {
        Self::select_own_diagnostics(conn, filter, owner, None)
    }

    /// The diagnostics of `owner` that match `filter`, grouped and counted without those of others.
    pub(crate) fn own_problems(
        conn: &Mutex<DuckDbConnection>,
        mut filter: DiagFilter,
        owner: &DiagnosticOwner,
    ) -> Result<Vec<ProblemGroup>, StorageError> {
        let limit = filter.limit.take();
        let diagnostics = Self::select_own_diagnostics(conn, filter, owner, None)?;
        Ok(problem_groups(diagnostics, limit))
    }

    /// The diagnostic `id`, if it exists and belongs to `owner`.
    pub(crate) fn own_diagnostic(
        conn: &Mutex<DuckDbConnection>,
        id: Uuid,
        owner: &DiagnosticOwner,
    ) -> Result<Option<Diagnostic>, StorageError> {
        let found = Self::select_own_diagnostics(conn, DiagFilter::default(), owner, Some(id))?;
        Ok(found.into_iter().next())
    }

    fn select_own_diagnostics(
        conn: &Mutex<DuckDbConnection>,
        mut filter: DiagFilter,
        owner: &DiagnosticOwner,
        id: Option<Uuid>,
    ) -> Result<Vec<Diagnostic>, StorageError> {
        if owner.sessions.is_empty() {
            return Ok(Vec::new());
        }
        // The owner binds the workspace. A diagnostic without one belongs to its person in every
        // workspace, so the filter must not drop it when it names the workspace of `owner`.
        filter.wsid.take_if(|named| *named == owner.workspace_id);
        let mut conditions = vec![format!(
            "id IN (SELECT o.diagnostic_id FROM diagnostic_owners AS o \
             WHERE (o.workspace_id = ? OR o.workspace_id IS NULL) AND o.session_id IN ({}))",
            vec!["?"; owner.sessions.len()].join(", ")
        )];
        let mut params: Vec<Box<dyn ToSql>> = vec![Box::new(owner.workspace_id.clone())];
        for session_id in &owner.sessions {
            params.push(Box::new(session_id.clone()));
        }
        if let Some(id) = id {
            conditions.push("id = ?".to_string());
            params.push(Box::new(id.to_string()));
        }
        let conn = conn
            .lock()
            .map_err(|_| StorageError::Database("lock error".into()))?;
        Self::select_diagnostics(&conn, filter, conditions, params)
    }

    /// The diagnostics that match `filter` and the given `conditions` with their `params`.
    fn select_diagnostics(
        conn: &DuckDbConnection,
        filter: DiagFilter,
        mut conditions: Vec<String>,
        mut params: Vec<Box<dyn ToSql>>,
    ) -> Result<Vec<Diagnostic>, StorageError> {
        if let Some(severity) = filter.severity {
            conditions.push("severity = ?".to_string());
            params.push(Box::new(severity.as_str().to_string()));
        }
        if let Some(source) = filter.source {
            conditions.push("source = ?".to_string());
            params.push(Box::new(source));
        }
        if let Some(surface) = filter.surface {
            conditions.push("surface = ?".to_string());
            params.push(Box::new(surface.as_str().to_string()));
        }
        if let Some(wsid) = filter.wsid {
            conditions.push("wsid = ?".to_string());
            params.push(Box::new(wsid));
        }
        if let Some(job_id) = filter.job_id {
            conditions.push("job_id = ?".to_string());
            params.push(Box::new(job_id.to_string()));
        }
        if let Some(from) = filter.from {
            conditions.push("timestamp >= ?".to_string());
            params.push(Box::new(format_duckdb_timestamp(from)));
        }
        if let Some(to) = filter.to {
            conditions.push("timestamp <= ?".to_string());
            params.push(Box::new(format_duckdb_timestamp(to)));
        }
        if let Some(fp) = filter.fingerprint {
            conditions.push("fingerprint = ?".to_string());
            params.push(Box::new(fp));
        }

        let mut query = String::from(
            "SELECT id, fingerprint, title, message, CAST(severity AS VARCHAR) AS severity, source, surface, tool, code, wsid, job_id, CAST(link_confidence AS VARCHAR) AS link_confidence, CAST(timestamp AS VARCHAR) AS timestamp, metadata FROM diagnostics",
        );
        if !conditions.is_empty() {
            query.push_str(" WHERE ");
            query.push_str(&conditions.join(" AND "));
        }
        query.push_str(" ORDER BY diagnostics.timestamp DESC");
        if let Some(limit) = filter.limit {
            query.push_str(" LIMIT ?");
            params.push(Box::new(limit as i64));
        }

        let mut stmt = conn.prepare(&query).map_err(map_db_error)?;
        let param_refs: Vec<&dyn ToSql> = params.iter().map(|p| p.as_ref()).collect();
        let mut rows = stmt
            .query(duckdb::params_from_iter(param_refs))
            .map_err(map_db_error)?;

        let mut diagnostics = Vec::new();
        while let Some(row) = rows.next().map_err(map_db_error)? {
            diagnostics.push(map_diagnostic_row(row)?);
        }

        Ok(diagnostics)
    }

    fn build_diagnostic_event(
        &self,
        diagnostic: &Diagnostic,
    ) -> Result<FlightRecorderEvent, StorageError> {
        let payload = FrEvt003Diagnostic {
            diagnostic_id: diagnostic.id.to_string(),
            wsid: diagnostic.wsid.clone(),
            severity: Some(diagnostic.severity.as_str().to_string()),
            source: Some(diagnostic.source.as_str()),
        };

        let mut event = FlightRecorderEvent::new(
            FlightRecorderEventType::Diagnostic,
            actor_for_diagnostic(diagnostic.actor.clone()),
            diagnostic.id,
            serde_json::to_value(&payload)?,
        )
        .with_actor_id("diagnostics_store");

        if let Some(job_id) = diagnostic.job_id.clone() {
            event = event.with_job_id(job_id);
        }
        if let Some(wsid) = diagnostic.wsid.clone() {
            event = event.with_wsids(vec![wsid]);
        }

        Ok(event)
    }

    fn insert_event(&self, event: FlightRecorderEvent) -> Result<(), RecorderError> {
        let payload_str = serde_json::to_string(&event.payload)
            .map_err(|e| RecorderError::InvalidEvent(e.to_string()))?;
        let wsids_json = if event.wsids.is_empty() {
            Value::Null
        } else {
            Value::Array(
                event
                    .wsids
                    .iter()
                    .map(|s| Value::String(s.clone()))
                    .collect(),
            )
        };
        let wsids_str = serde_json::to_string(&wsids_json)
            .map_err(|e| RecorderError::InvalidEvent(e.to_string()))?;

        let conn = self.conn.lock().map_err(|_| RecorderError::LockError)?;

        // Decided under the lock that also covers the INSERT, and before the proof control, so
        // that a repeated event never consumes a selected fault.
        match Self::stored_content_matches(&conn, &event, &wsids_str, &payload_str)? {
            Some(true) => return Ok(()),
            Some(false) => {
                return Err(RecorderError::InvalidEvent(format!(
                    "event_id {} is already recorded with divergent content",
                    event.event_id
                )));
            }
            None => {}
        }

        #[cfg(all(feature = "test-utils", feature = "duckdb-flight-recorder"))]
        let proof_snapshot = if self.proof_control.selected_fault(event.event_id) {
            match Self::proof_snapshot(&conn) {
                Ok(snapshot) => Some(snapshot),
                Err(error) => {
                    self.proof_control.disconnect(&format!("pre-fault metadata unavailable: {error}"));
                    return Err(error);
                }
            }
        } else { None };
        #[cfg(all(feature = "test-utils", feature = "duckdb-flight-recorder"))]
        if let Some(snapshot) = &proof_snapshot {
            if let Err(error) = Self::proof_arm_sequence(&conn, snapshot) {
                self.proof_control.disconnect(&format!("fault setup incomplete: {error}"));
                return Err(error);
            }
        }

        let event_id_str = event.event_id.to_string();
        let trace_id_str = event.trace_id.to_string();
        let timestamp_str = event.timestamp.to_rfc3339();

        let insert_row = || conn.execute(
            r#"
            INSERT INTO events (
                event_id,
                trace_id,
                timestamp,
                ingest_sequence,
                actor,
                actor_id,
                event_type,
                job_id,
                workflow_id,
                model_id,
                model_session_id,
                activity_span_id,
                session_span_id,
                capability_id,
                policy_decision_id,
                wsids,
                payload
            ) VALUES (?, ?, ?, nextval('flight_recorder_ingest_seq'), ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
        "#,
            duckdb::params![
                event_id_str,
                trace_id_str,
                timestamp_str,
                event.actor.to_string(),
                event.actor_id,
                event.event_type.to_string(),
                event.job_id.as_deref(),
                event.workflow_id.as_deref(),
                event.model_id.as_deref(),
                event.model_session_id.as_deref(),
                event.activity_span_id.as_deref(),
                event.session_span_id.as_deref(),
                event.capability_id.as_deref(),
                event.policy_decision_id.as_deref(),
                wsids_str,
                payload_str
            ],
        );
        // The row and its owner are stored together or not at all. A failed transaction is rolled
        // back before the proof control below reads the connection again.
        let insertion = match request_owner(&event) {
            None => insert_row(),
            Some((session_id, workspace_id)) => (|| -> duckdb::Result<usize> {
                let transaction = conn.unchecked_transaction()?;
                let inserted = insert_row()?;
                transaction.execute(
                    "INSERT INTO event_owners (event_id, session_id, workspace_id) VALUES (?, ?, ?)",
                    duckdb::params![event_id_str, session_id, workspace_id],
                )?;
                transaction.commit()?;
                Ok(inserted)
            })(),
        };

        #[cfg(all(feature = "test-utils", feature = "duckdb-flight-recorder"))]
        if let Some(snapshot) = &proof_snapshot {
            let restoration = Self::proof_restore_sequence(&conn, snapshot);
            match &insertion {
                Err(error) if Self::proof_is_expected_exhaustion(error) => self.proof_control.insert_failed(
                    event.event_id, error.to_string(), restoration.err().map(|error| error.to_string()),
                    super::shutdown_proof::ProofFailureClass::OwnedTemporarySequenceExhausted,
                ),
                Err(error) => self.proof_control.disconnect(&format!(
                    "unexpected selected INSERT error: {error}; restoration={restoration:?}",
                )),
                Ok(_) => self.proof_control.disconnect(&format!(
                    "selected original INSERT unexpectedly succeeded; restoration={restoration:?}",
                )),
            }
        }
        insertion.map_err(|error| RecorderError::SinkError(error.to_string()))?;

        Ok(())
    }

    /// Whether the row stored under this event id holds the same content; `None` without a row.
    ///
    /// `ingest_sequence` is the arrival order the recorder assigns itself and is not content.
    /// Both timestamps pass the same cast, so digits below the stored microsecond do not count.
    fn stored_content_matches(
        conn: &DuckDbConnection,
        event: &FlightRecorderEvent,
        wsids: &str,
        payload: &str,
    ) -> Result<Option<bool>, RecorderError> {
        let failure = |error: duckdb::Error| RecorderError::SinkError(error.to_string());
        let mut statement = conn
            .prepare(
                r#"
                SELECT
                    CAST(trace_id AS VARCHAR) IS NOT DISTINCT FROM ?
                    AND timestamp IS NOT DISTINCT FROM CAST(? AS TIMESTAMPTZ)
                    AND actor IS NOT DISTINCT FROM ?
                    AND actor_id IS NOT DISTINCT FROM ?
                    AND event_type IS NOT DISTINCT FROM ?
                    AND job_id IS NOT DISTINCT FROM ?
                    AND workflow_id IS NOT DISTINCT FROM ?
                    AND model_id IS NOT DISTINCT FROM ?
                    AND model_session_id IS NOT DISTINCT FROM ?
                    AND activity_span_id IS NOT DISTINCT FROM ?
                    AND session_span_id IS NOT DISTINCT FROM ?
                    AND capability_id IS NOT DISTINCT FROM ?
                    AND policy_decision_id IS NOT DISTINCT FROM ?
                    AND CAST(wsids AS VARCHAR) IS NOT DISTINCT FROM ?,
                    CAST(payload AS VARCHAR)
                FROM events
                WHERE event_id = CAST(? AS UUID)
            "#,
            )
            .map_err(failure)?;
        let mut rows = statement
            .query(duckdb::params![
                event.trace_id.to_string(),
                event.timestamp.to_rfc3339(),
                event.actor.to_string(),
                event.actor_id.as_str(),
                event.event_type.to_string(),
                event.job_id.as_deref(),
                event.workflow_id.as_deref(),
                event.model_id.as_deref(),
                event.model_session_id.as_deref(),
                event.activity_span_id.as_deref(),
                event.session_span_id.as_deref(),
                event.capability_id.as_deref(),
                event.policy_decision_id.as_deref(),
                wsids,
                event.event_id.to_string(),
            ])
            .map_err(failure)?;
        let Some(row) = rows.next().map_err(failure)? else {
            return Ok(None);
        };
        let columns_match: bool = row.get(0).map_err(failure)?;
        let stored_payload: String = row.get(1).map_err(failure)?;
        // A producer that repeats an event from its own JSON copy has parsed the payload once.
        // Parsing may move the last digit of a float, so the stored text is parsed likewise.
        let payload_matches = stored_payload == payload
            || serde_json::from_str::<Value>(&stored_payload)
                .is_ok_and(|stored| stored == event.payload);
        Ok(Some(columns_match && payload_matches))
    }

    #[cfg(all(feature = "test-utils", feature = "duckdb-flight-recorder"))]
    fn proof_is_expected_exhaustion(error: &duckdb::Error) -> bool {
        matches!(error, duckdb::Error::DuckDBFailure(_, Some(message))
            if message == "Sequence Error: nextval: reached maximum value of sequence \"flight_recorder_ingest_seq\" (9223372036854775806)")
    }

    #[cfg(all(feature = "test-utils", feature = "duckdb-flight-recorder"))]
    fn proof_snapshot(conn: &DuckDbConnection) -> Result<Value, RecorderError> {
        let failure = |error: duckdb::Error| RecorderError::SinkError(error.to_string());
        let mut identity = conn.prepare(
            "SELECT database_name,schema_name,table_name FROM duckdb_columns() \
             WHERE table_name = ? AND column_name = ? AND NOT internal",
        ).map_err(failure)?;
        let identities = identity.query_map(duckdb::params!["events", "ingest_sequence"], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?, row.get::<_, String>(2)?))
        }).map_err(failure)?.collect::<Result<Vec<_>, _>>().map_err(failure)?;
        let [(catalog, schema, table)] = identities.as_slice() else {
            return Err(RecorderError::SinkError("permanent recorder table identity is ambiguous".into()));
        };
        let temporary: i64 = conn.query_row(
            "SELECT count(*) FROM duckdb_sequences() WHERE temporary AND sequence_name = ?",
            duckdb::params!["flight_recorder_ingest_seq"], |row| row.get(0),
        ).map_err(failure)?;
        if temporary != 0 {
            return Err(RecorderError::SinkError("preexisting TEMP sequence is not proof-owned".into()));
        }
        let mut sequences = conn.prepare(
            "SELECT database_name,database_oid,schema_name,schema_oid,sequence_name,sequence_oid,\
             comment,CAST(to_json(tags) AS VARCHAR),temporary,start_value,min_value,max_value,\
             increment_by,cycle,last_value,sql FROM duckdb_sequences() \
             WHERE database_name = ? AND schema_name = ? AND sequence_name = ? AND NOT temporary",
        ).map_err(failure)?;
        let sequences = sequences.query_map(duckdb::params![catalog, schema, "flight_recorder_ingest_seq"], |row| {
            Ok((
                row.get::<_, String>(0)?, row.get::<_, i64>(1)?, row.get::<_, String>(2)?,
                row.get::<_, i64>(3)?, row.get::<_, String>(4)?, row.get::<_, i64>(5)?,
                row.get::<_, Option<String>>(6)?, row.get::<_, String>(7)?, row.get::<_, bool>(8)?,
                row.get::<_, i64>(9)?, row.get::<_, i64>(10)?, row.get::<_, i64>(11)?,
                row.get::<_, i64>(12)?, row.get::<_, bool>(13)?, row.get::<_, Option<i64>>(14)?,
                row.get::<_, Option<String>>(15)?,
            ))
        }).map_err(failure)?.collect::<Result<Vec<_>, _>>().map_err(failure)?;
        let [sequence] = sequences.as_slice() else {
            return Err(RecorderError::SinkError("permanent recorder sequence identity is ambiguous".into()));
        };
        let tags: Value = serde_json::from_str(&sequence.7)
            .map_err(|error| RecorderError::SinkError(error.to_string()))?;
        let expected_next = match sequence.14 {
            Some(last) => last.checked_add(sequence.12),
            None => Some(sequence.9),
        }.ok_or_else(|| RecorderError::SinkError("permanent sequence next value overflow".into()))?;
        let mut columns = conn.prepare(
            "SELECT database_name,database_oid,schema_name,schema_oid,table_name,table_oid,\
             column_name,column_index,comment,internal,column_default,is_nullable,data_type,\
             data_type_id,character_maximum_length,numeric_precision,numeric_precision_radix,numeric_scale \
             FROM duckdb_columns() WHERE database_name = ? AND schema_name = ? AND table_name = ? \
             ORDER BY column_index",
        ).map_err(failure)?;
        let columns = columns.query_map(duckdb::params![catalog, schema, table], |row| {
            Ok(serde_json::json!({
                "database_name":row.get::<_, String>(0)?, "database_oid":row.get::<_, i64>(1)?,
                "schema_name":row.get::<_, String>(2)?, "schema_oid":row.get::<_, i64>(3)?,
                "table_name":row.get::<_, String>(4)?, "table_oid":row.get::<_, i64>(5)?,
                "column_name":row.get::<_, String>(6)?, "column_index":row.get::<_, i32>(7)?,
                "comment":row.get::<_, Option<String>>(8)?, "internal":row.get::<_, bool>(9)?,
                "column_default":row.get::<_, Option<String>>(10)?, "is_nullable":row.get::<_, bool>(11)?,
                "data_type":row.get::<_, String>(12)?, "data_type_id":row.get::<_, i64>(13)?,
                "character_maximum_length":row.get::<_, Option<i32>>(14)?,
                "numeric_precision":row.get::<_, Option<i32>>(15)?,
                "numeric_precision_radix":row.get::<_, Option<i32>>(16)?,
                "numeric_scale":row.get::<_, Option<i32>>(17)?,
            }))
        }).map_err(failure)?.collect::<Result<Vec<_>, _>>().map_err(failure)?;
        Ok(serde_json::json!({
            "sequence": {
                "database_name":sequence.0,"database_oid":sequence.1,"schema_name":sequence.2,
                "schema_oid":sequence.3,"sequence_name":sequence.4,"sequence_oid":sequence.5,
                "comment":sequence.6,"tags":tags,"temporary":sequence.8,"start_value":sequence.9,
                "min_value":sequence.10,"max_value":sequence.11,"increment_by":sequence.12,
                "cycle":sequence.13,"last_value":sequence.14,"sql":sequence.15,
            },
            "columns":columns,"expected_next":expected_next,
        }))
    }

    #[cfg(all(feature = "test-utils", feature = "duckdb-flight-recorder"))]
    fn proof_arm_sequence(conn: &DuckDbConnection, before: &Value) -> Result<(), RecorderError> {
        conn.execute_batch(
            "CREATE TEMP SEQUENCE flight_recorder_ingest_seq INCREMENT BY 1 \
             MINVALUE 9223372036854775805 MAXVALUE 9223372036854775806 \
             START 9223372036854775806 NO CYCLE;",
        ).map_err(|error| RecorderError::SinkError(error.to_string()))?;
        let exhaustion = conn.query_row(
            "SELECT nextval('temp.main.flight_recorder_ingest_seq')", [], |row| row.get::<_, i64>(0),
        );
        match exhaustion {
            Ok(9223372036854775806) => Ok(()),
            result => {
                let restoration = Self::proof_restore_sequence(conn, before);
                Err(RecorderError::SinkError(format!(
                    "TEMP exhaustion setup failed: {result:?}; restoration={restoration:?}",
                )))
            }
        }
    }

    #[cfg(all(feature = "test-utils", feature = "duckdb-flight-recorder"))]
    fn proof_restore_sequence(conn: &DuckDbConnection, before: &Value) -> Result<(), RecorderError> {
        conn.execute_batch("DROP SEQUENCE temp.main.flight_recorder_ingest_seq;")
            .map_err(|error| RecorderError::SinkError(error.to_string()))?;
        let after = Self::proof_snapshot(conn)?;
        if &after != before {
            return Err(RecorderError::SinkError("permanent recorder metadata changed during TEMP interval".into()));
        }
        Ok(())
    }

    fn purge_retention(&self) -> Result<u64, RecorderError> {
        let conn = self.conn.lock().map_err(|_| RecorderError::LockError)?;

        // DuckDB doesn't support parameterized INTERVAL, so we construct the query directly.
        // retention_days is a u32 from trusted config, not user input.
        // The pinned DuckDB (1.4) types `CURRENT_TIMESTAMP` as TIMESTAMP WITH TIME ZONE and
        // only defines `TIMESTAMPTZ - INTERVAL` through the ICU extension, which the bundled
        // engine does not load; the arithmetic is done on the plain `TIMESTAMP` cast (the
        // recorder stores UTC wall time) so retention purges instead of failing with a
        // binder error (MT-141 V2 lib red: test_retention_purges_old_events).
        let expired = format!(
            "timestamp < (CURRENT_TIMESTAMP::TIMESTAMP - INTERVAL '{}' DAY)",
            self.retention_days
        );
        let affected_events = delete_events(&conn, &expired, duckdb::params![])?;

        let fr_query = format!(
            "DELETE FROM fr_events WHERE ts_utc < (CURRENT_TIMESTAMP::TIMESTAMP - INTERVAL '{}' DAY)",
            self.retention_days
        );
        let affected_fr_events = conn
            .execute(&fr_query, duckdb::params![])
            .map_err(|e| RecorderError::SinkError(e.to_string()))?;

        let terminal_query = format!(
            "DELETE FROM terminal_output WHERE ts_utc < (CURRENT_TIMESTAMP::TIMESTAMP - INTERVAL '{}' DAY)",
            self.retention_days
        );
        let affected_terminal_output = conn
            .execute(&terminal_query, duckdb::params![])
            .map_err(|e| RecorderError::SinkError(e.to_string()))?;

        let tool_payload_query = format!(
            "DELETE FROM tool_payloads WHERE ts_utc < (CURRENT_TIMESTAMP::TIMESTAMP - INTERVAL '{}' DAY)",
            self.retention_days
        );
        let affected_tool_payloads = conn
            .execute(&tool_payload_query, duckdb::params![])
            .map_err(|e| RecorderError::SinkError(e.to_string()))?;

        Ok((affected_events
            + affected_fr_events
            + affected_terminal_output
            + affected_tool_payloads) as u64)
    }

    fn query_events(
        &self,
        filter: super::EventFilter,
    ) -> Result<Vec<FlightRecorderEvent>, RecorderError> {
        Self::query_events_on(&self.conn, filter, None, &[])
    }

    /// Lists the events that `reader` recorded. Account and workspace replace any scope in `filter`;
    /// principal and access space are compared in SQL too, so the events of other principals cannot
    /// fill the bounded result window. The session is not compared: a person keeps the own history
    /// after a new login. `proven` names events without scope of which the caller has proven, with
    /// [`Self::memory_event_receipts`] or [`Self::events_of_sessions`], that `reader` caused them.
    pub(crate) fn list_events_of_reader(
        conn: &Mutex<DuckDbConnection>,
        mut filter: super::EventFilter,
        reader: &crate::swarm_orchestration::resource_scope::ExactResourceScopeAttribution,
        proven: &[Uuid],
    ) -> Result<Vec<FlightRecorderEvent>, RecorderError> {
        filter.resource_scope = Some(
            crate::swarm_orchestration::resource_scope::ResourceScopeQuery::for_owner(
                reader.owner_account_id,
            )
            .within_workspace(reader.workspace_id.clone()),
        );
        Self::query_events_on(conn, filter, Some(reader), proven)
    }

    /// The memory events 001 to 004 that match `filter` and carry no scope, newest first, each with
    /// the idempotency key of the receipt that the login of its author stored. Their payload is a
    /// closed contract without scope fields, so the receipt is the only proof of the author. The
    /// scope in `filter` is not used: this names rows of every author and is not for a caller.
    pub(crate) fn memory_event_receipts(
        conn: &Mutex<DuckDbConnection>,
        filter: super::EventFilter,
    ) -> Result<Vec<(Uuid, String)>, RecorderError> {
        let sink = |error: duckdb::Error| RecorderError::SinkError(error.to_string());
        let (mut conditions, params) = Self::filter_conditions(filter)?;
        conditions.push("json_array_length(wsids) = 1".to_string());
        for field in EVENT_SCOPE_FIELDS {
            conditions.push(format!("json_extract(payload, '$.{field}') IS NULL"));
        }
        conditions.push("receipt_key IS NOT NULL".to_string());
        // The pack event names its proposal only in its activity span; the commit built the pack.
        let query = format!(
            "SELECT CAST(event_id AS VARCHAR), receipt_key FROM (SELECT *, CASE event_type \
             WHEN 'memory_write_proposed' THEN 'fems-memory-proposal:' || json_extract_string(payload, '$.proposal_id') \
             WHEN 'memory_write_reviewed' THEN 'fems-memory-proposal-review:' || json_extract_string(payload, '$.proposal_id') \
             WHEN 'memory_write_committed' THEN 'fems-memory-commit:' || json_extract_string(payload, '$.proposal_id') \
             WHEN 'memory_pack_built' THEN CASE WHEN starts_with(activity_span_id, 'fems-memory-proposal:') \
                 THEN replace(activity_span_id, 'fems-memory-proposal:', 'fems-memory-commit:') END \
             END AS receipt_key FROM events) AS events WHERE {} \
             ORDER BY timestamp DESC, ingest_sequence DESC, event_id DESC",
            conditions.join(" AND ")
        );
        let conn = conn.lock().map_err(|_| RecorderError::LockError)?;
        let mut stmt = conn.prepare(&query).map_err(sink)?;
        let param_refs: Vec<&dyn duckdb::ToSql> = params.iter().map(|p| p.as_ref()).collect();
        let rows = stmt
            .query_map(duckdb::params_from_iter(param_refs), |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })
            .map_err(sink)?;
        let mut receipts = Vec::new();
        for row in rows {
            let (event_id, receipt_key) = row.map_err(sink)?;
            let event_id = Uuid::parse_str(&event_id)
                .map_err(|error| RecorderError::SinkError(error.to_string()))?;
            receipts.push((event_id, receipt_key));
        }
        Ok(receipts)
    }

    /// The newest events that match `filter` and were recorded inside a request of one of
    /// `sessions` for the workspace of `filter`, at most one result window. The scope in `filter`
    /// is not used: the caller must take the sessions from the authorized login.
    pub(crate) fn events_of_sessions(
        conn: &Mutex<DuckDbConnection>,
        filter: super::EventFilter,
        sessions: &[String],
    ) -> Result<Vec<Uuid>, RecorderError> {
        let sink = |error: duckdb::Error| RecorderError::SinkError(error.to_string());
        let Some(workspace_id) = filter.wsid.clone().filter(|_| !sessions.is_empty()) else {
            return Ok(Vec::new());
        };
        let (mut conditions, mut params) = Self::filter_conditions(filter)?;
        conditions.push(format!(
            "event_id IN (SELECT o.event_id FROM event_owners AS o \
             WHERE o.workspace_id = ? AND o.session_id IN ({}))",
            vec!["?"; sessions.len()].join(", ")
        ));
        params.push(Box::new(workspace_id));
        for session_id in sessions {
            params.push(Box::new(session_id.clone()));
        }
        let query = format!(
            "SELECT CAST(event_id AS VARCHAR) FROM events WHERE {} \
             ORDER BY timestamp DESC, ingest_sequence DESC, event_id DESC LIMIT 200",
            conditions.join(" AND ")
        );
        let conn = conn.lock().map_err(|_| RecorderError::LockError)?;
        let mut stmt = conn.prepare(&query).map_err(sink)?;
        let param_refs: Vec<&dyn duckdb::ToSql> = params.iter().map(|p| p.as_ref()).collect();
        let rows = stmt
            .query_map(duckdb::params_from_iter(param_refs), |row| {
                row.get::<_, String>(0)
            })
            .map_err(sink)?;
        rows.map(|row| {
            Uuid::parse_str(&row.map_err(sink)?)
                .map_err(|error| RecorderError::SinkError(error.to_string()))
        })
        .collect()
    }

    /// The conditions of `filter` on `events`, without its scope.
    fn filter_conditions(
        filter: super::EventFilter,
    ) -> Result<(Vec<String>, Vec<Box<dyn duckdb::ToSql>>), RecorderError> {
        let mut conditions = Vec::new();
        let mut params: Vec<Box<dyn duckdb::ToSql>> = Vec::new();

        if let Some(event_id) = filter.event_id {
            conditions.push("event_id = ?".to_string());
            params.push(Box::new(event_id.to_string()));
        }

        if let Some(job_id) = filter.job_id {
            conditions.push("job_id = ?".to_string());
            params.push(Box::new(job_id));
        }

        if let Some(trace_id) = filter.trace_id {
            conditions.push("trace_id = ?".to_string());
            params.push(Box::new(trace_id.to_string()));
        }

        if let Some(model_session_id) = filter.model_session_id {
            conditions.push("model_session_id = ?".to_string());
            params.push(Box::new(model_session_id));
        }

        if let Some(from) = filter.from {
            conditions.push("timestamp >= ?".to_string());
            params.push(Box::new(from.to_rfc3339()));
        }

        if let Some(to) = filter.to {
            conditions.push("timestamp <= ?".to_string());
            params.push(Box::new(to.to_rfc3339()));
        }

        if let Some(actor) = filter.actor {
            conditions.push("actor = ?".to_string());
            params.push(Box::new(actor));
        }

        if let Some(actor_id) = filter.actor_id {
            conditions.push("actor_id = ?".to_string());
            params.push(Box::new(actor_id));
        }

        if let Some(surface) = filter.surface {
            // Preserve the public API's event-kind-specific surface semantics *before* the bounded
            // result window. Applying this CASE after LIMIT 200 makes an older matching row disappear
            // behind newer rows from other surfaces.
            conditions.push(
                "(CASE \
                 WHEN event_type = 'diagnostic' THEN EXISTS (\
                     SELECT 1 FROM diagnostics d \
                     WHERE d.id = TRY_CAST(json_extract_string(events.payload, '$.diagnostic_id') AS UUID) \
                       AND d.surface = ?) \
                 WHEN event_type = 'terminal_command' THEN ? IN ('system', 'terminal') \
                 WHEN event_type = 'editor_edit' THEN (? = 'system' OR json_extract_string(payload, '$.editor_surface') = ?) \
                 WHEN event_type = 'system' THEN (? = 'system' OR (\
                     json_extract_string(payload, '$.event_family') = 'native_editor' \
                     AND json_extract_string(payload, '$.editor_surface') = ?)) \
                 ELSE ? = 'system' END)"
                    .to_string(),
            );
            for _ in 0..7 {
                params.push(Box::new(surface.clone()));
            }
        }

        if let Some(event_type) = filter.event_type {
            conditions.push("event_type = ?".to_string());
            params.push(Box::new(event_type));
        }

        if let Some(wsid) = filter.wsid {
            conditions.push("json_contains(wsids, ?)".to_string());
            params
                .push(Box::new(serde_json::to_string(&wsid).map_err(|error| {
                    RecorderError::InvalidEvent(error.to_string())
                })?));
        }

        Ok((conditions, params))
    }

    fn query_events_on(
        conn: &Mutex<DuckDbConnection>,
        filter: super::EventFilter,
        reader: Option<&crate::swarm_orchestration::resource_scope::ExactResourceScopeAttribution>,
        proven: &[Uuid],
    ) -> Result<Vec<FlightRecorderEvent>, RecorderError> {
        let conn = conn.lock().map_err(|_| RecorderError::LockError)?;
        let resource_scope = filter.resource_scope.clone();
        let (mut conditions, mut params) = Self::filter_conditions(filter)?;

        // First privacy layer: denied rows never leave DuckDB. JSON field
        // names match the flat five-field attribution stamped at ingestion.
        let mut scope_conditions = Vec::new();
        if let Some(scope) = resource_scope.as_ref() {
            scope_conditions.push("json_extract_string(payload, '$.owner_account_id') = ?");
            params.push(Box::new(scope.owner_account_id().as_uuid().to_string()));
            if let Some(workspace) = scope.workspace() {
                scope_conditions.push("json_extract_string(payload, '$.workspace_id') = ?");
                params.push(Box::new(workspace.as_str().to_owned()));
            }
        }
        if let Some(reader) = reader {
            scope_conditions.push("json_extract_string(payload, '$.actor_principal_id') = ?");
            params.push(Box::new(reader.actor_principal_id.to_string()));
            scope_conditions.push("json_extract_string(payload, '$.access_space_id') = ?");
            params.push(Box::new(reader.access_space_id.to_string()));
        }
        if !scope_conditions.is_empty() {
            let mut condition = format!("({})", scope_conditions.join(" AND "));
            if !proven.is_empty() {
                condition = format!(
                    "({condition} OR CAST(event_id AS VARCHAR) IN ({}))",
                    vec!["?"; proven.len()].join(", ")
                );
                for event_id in proven {
                    params.push(Box::new(event_id.to_string()));
                }
            }
            conditions.push(condition);
        }

        // Keep the timestamp on an integer path. `EXTRACT(EPOCH ...)` returns f64; at current Unix
        // epochs its precision is coarser than a TIMESTAMPTZ microsecond, so about half of exact
        // microsecond values can decode into the preceding microsecond. That breaks immutable-event
        // replay matching. DuckDB's epoch_us() preserves the authority column exactly.
        let mut query = String::from(
            "SELECT event_id, trace_id, epoch_us(timestamp), actor, actor_id, event_type, job_id, workflow_id, model_id, model_session_id, wsids, activity_span_id, session_span_id, capability_id, policy_decision_id, payload FROM events",
        );
        if !conditions.is_empty() {
            query.push_str(" WHERE ");
            query.push_str(&conditions.join(" AND "));
        }
        // `TIMESTAMPTZ` is microsecond-precision. The explicit ingest sequence preserves insertion
        // order when multiple accepted events share one microsecond; event_id is a final deterministic
        // tie-break for upgraded legacy rows.
        query.push_str(" ORDER BY timestamp DESC, ingest_sequence DESC, event_id DESC LIMIT 200");

        let mut stmt = conn
            .prepare(&query)
            .map_err(|e| RecorderError::SinkError(e.to_string()))?;

        // Convert Vec<Box<dyn ToSql>> to something duckdb can use
        let param_refs: Vec<&dyn duckdb::ToSql> = params.iter().map(|p| p.as_ref()).collect();

        let event_iter = stmt
            .query_map(duckdb::params_from_iter(param_refs), raw_event_from_row)
            .map_err(|e| RecorderError::SinkError(e.to_string()))?;

        let mut events = Vec::new();
        for raw_res in event_iter {
            let raw = raw_res.map_err(|e| RecorderError::SinkError(e.to_string()))?;
            let event = decode_raw_event(raw)?;
            let proven_author = proven.contains(&event.event_id)
                && !names_author(&event.payload);
            if let Some(scope) = resource_scope.as_ref().filter(|_| !proven_author) {
                // Second privacy layer: exact post-decode authorization. A
                // malformed or partially attributed payload fails closed.
                let Ok(attribution) = serde_json::from_value::<
                    crate::swarm_orchestration::resource_scope::ExactResourceScopeAttribution,
                >(event.payload.clone()) else {
                    continue;
                };
                if attribution.authorize(scope).is_err() {
                    continue;
                }
            }
            events.push(event);
        }

        Ok(events)
    }

    /// Session-scoped raw query (the "raw seam" for the unified transcript). See
    /// [`super::FlightRecorder::list_session_scoped_events`] for why this is
    /// necessary: it matches `session_span_id = id` OR
    /// `json_extract_string(payload,'$.instance_id') = id` with NO 200-row cap,
    /// ordered ascending. Reuses the SAME column list + row decode as
    /// [`Self::query_events`] so a stored-event shape change can't drift between
    /// the two read paths.
    fn query_session_scoped_events(
        &self,
        session_id: &str,
        from: Option<chrono::DateTime<chrono::Utc>>,
        to: Option<chrono::DateTime<chrono::Utc>>,
    ) -> Result<Vec<FlightRecorderEvent>, RecorderError> {
        let conn = self.conn.lock().map_err(|_| RecorderError::LockError)?;

        let mut params: Vec<Box<dyn duckdb::ToSql>> = Vec::new();
        // ?1 is reused by both OR branches.
        params.push(Box::new(session_id.to_string()));
        let mut query = String::from(
            "SELECT event_id, trace_id, epoch_us(timestamp), actor, actor_id, event_type, job_id, workflow_id, model_id, model_session_id, wsids, activity_span_id, session_span_id, capability_id, policy_decision_id, payload FROM events WHERE (session_span_id = ?1 OR json_extract_string(payload, '$.instance_id') = ?1)",
        );
        if let Some(from) = from {
            params.push(Box::new(from.to_rfc3339()));
            query.push_str(&format!(" AND timestamp >= ?{}", params.len()));
        }
        if let Some(to) = to {
            params.push(Box::new(to.to_rfc3339()));
            query.push_str(&format!(" AND timestamp <= ?{}", params.len()));
        }
        // No LIMIT: token-level replay must not silently truncate. Ascending so
        // the merge sees the natural session order.
        query.push_str(" ORDER BY timestamp ASC, ingest_sequence ASC, event_id ASC");

        let mut stmt = conn
            .prepare(&query)
            .map_err(|e| RecorderError::SinkError(e.to_string()))?;
        let param_refs: Vec<&dyn duckdb::ToSql> = params.iter().map(|p| p.as_ref()).collect();
        let event_iter = stmt
            .query_map(duckdb::params_from_iter(param_refs), raw_event_from_row)
            .map_err(|e| RecorderError::SinkError(e.to_string()))?;

        let mut events = Vec::new();
        for raw_res in event_iter {
            let raw = raw_res.map_err(|e| RecorderError::SinkError(e.to_string()))?;
            events.push(decode_raw_event(raw)?);
        }
        Ok(events)
    }

    fn query_session_events_for_scope(
        &self,
        session_id: &str,
        from: Option<chrono::DateTime<chrono::Utc>>,
        to: Option<chrono::DateTime<chrono::Utc>>,
        scope: crate::swarm_orchestration::resource_scope::ResourceScopeQuery,
    ) -> Result<Vec<FlightRecorderEvent>, RecorderError> {
        let conn = self.conn.lock().map_err(|_| RecorderError::LockError)?;
        let mut params: Vec<Box<dyn duckdb::ToSql>> = vec![
            Box::new(session_id.to_string()),
            Box::new(scope.owner_account_id().as_uuid().to_string()),
        ];
        let mut query = String::from(
            "SELECT event_id, trace_id, epoch_us(timestamp), actor, actor_id, event_type, job_id, workflow_id, model_id, model_session_id, wsids, activity_span_id, session_span_id, capability_id, policy_decision_id, payload FROM events WHERE (session_span_id = ?1 OR model_session_id = ?1 OR json_extract_string(payload, '$.instance_id') = ?1) AND json_extract_string(payload, '$.owner_account_id') = ?2",
        );
        if let Some(workspace) = scope.workspace() {
            params.push(Box::new(workspace.as_str().to_owned()));
            query.push_str(&format!(
                " AND json_extract_string(payload, '$.workspace_id') = ?{}",
                params.len()
            ));
        }
        if let Some(from) = from {
            params.push(Box::new(from.to_rfc3339()));
            query.push_str(&format!(" AND timestamp >= ?{}", params.len()));
        }
        if let Some(to) = to {
            params.push(Box::new(to.to_rfc3339()));
            query.push_str(&format!(" AND timestamp <= ?{}", params.len()));
        }
        query.push_str(" ORDER BY timestamp ASC, ingest_sequence ASC, event_id ASC");

        let mut stmt = conn
            .prepare(&query)
            .map_err(|error| RecorderError::SinkError(error.to_string()))?;
        let param_refs: Vec<&dyn duckdb::ToSql> =
            params.iter().map(|value| value.as_ref()).collect();
        let rows = stmt
            .query_map(duckdb::params_from_iter(param_refs), raw_event_from_row)
            .map_err(|error| RecorderError::SinkError(error.to_string()))?;
        let mut events = Vec::new();
        for row in rows {
            let event = decode_raw_event(
                row.map_err(|error| RecorderError::SinkError(error.to_string()))?,
            )?;
            let Ok(attribution) = serde_json::from_value::<
                crate::swarm_orchestration::resource_scope::ExactResourceScopeAttribution,
            >(event.payload.clone()) else {
                continue;
            };
            if attribution.authorize(&scope).is_ok() {
                events.push(event);
            }
        }
        Ok(events)
    }

    fn query_resource_scoped_events(
        &self,
        scope: crate::swarm_orchestration::resource_scope::ResourceScopeQuery,
    ) -> Result<Vec<FlightRecorderEvent>, RecorderError> {
        let conn = self.conn.lock().map_err(|_| RecorderError::LockError)?;
        let mut params: Vec<Box<dyn duckdb::ToSql>> =
            vec![Box::new(scope.owner_account_id().as_uuid().to_string())];
        let mut query = String::from(
            "SELECT event_id, trace_id, epoch_us(timestamp), actor, actor_id, event_type, job_id, workflow_id, model_id, model_session_id, wsids, activity_span_id, session_span_id, capability_id, policy_decision_id, payload FROM events WHERE json_extract_string(payload, '$.owner_account_id') = ?1",
        );
        if let Some(workspace) = scope.workspace() {
            params.push(Box::new(workspace.as_str().to_owned()));
            query.push_str(&format!(
                " AND json_extract_string(payload, '$.workspace_id') = ?{}",
                params.len()
            ));
        }
        query.push_str(" ORDER BY timestamp ASC, ingest_sequence ASC, event_id ASC");
        let mut stmt = conn
            .prepare(&query)
            .map_err(|error| RecorderError::SinkError(error.to_string()))?;
        let param_refs: Vec<&dyn duckdb::ToSql> =
            params.iter().map(|value| value.as_ref()).collect();
        let rows = stmt
            .query_map(duckdb::params_from_iter(param_refs), raw_event_from_row)
            .map_err(|error| RecorderError::SinkError(error.to_string()))?;
        let mut events = Vec::new();
        for row in rows {
            let event = decode_raw_event(
                row.map_err(|error| RecorderError::SinkError(error.to_string()))?,
            )?;
            let Ok(attribution) = serde_json::from_value::<
                crate::swarm_orchestration::resource_scope::ExactResourceScopeAttribution,
            >(event.payload.clone()) else {
                continue;
            };
            if attribution.authorize(&scope).is_ok() {
                events.push(event);
            }
        }
        Ok(events)
    }
}

/// One stored event row, decoded from the canonical 16-column SELECT used by
/// both [`DuckDbFlightRecorder::query_events`] and
/// [`DuckDbFlightRecorder::query_session_scoped_events`].
struct RawEvent {
    event_id: String,
    trace_id: String,
    timestamp_epoch_us: i64,
    actor: String,
    actor_id: String,
    event_type: String,
    job_id: Option<String>,
    workflow_id: Option<String>,
    model_id: Option<String>,
    model_session_id: Option<String>,
    wsids: Option<String>,
    activity_span_id: Option<String>,
    session_span_id: Option<String>,
    capability_id: Option<String>,
    policy_decision_id: Option<String>,
    payload: String,
}

/// Map a DuckDB row (in the canonical column order) into a [`RawEvent`].
fn raw_event_from_row(row: &duckdb::Row<'_>) -> duckdb::Result<RawEvent> {
    Ok(RawEvent {
        event_id: row.get(0)?,
        trace_id: row.get(1)?,
        timestamp_epoch_us: row.get(2)?,
        actor: row.get(3)?,
        actor_id: row.get(4)?,
        event_type: row.get(5)?,
        job_id: row.get(6)?,
        workflow_id: row.get(7)?,
        model_id: row.get(8)?,
        model_session_id: row.get(9)?,
        wsids: row.get(10)?,
        activity_span_id: row.get(11)?,
        session_span_id: row.get(12)?,
        capability_id: row.get(13)?,
        policy_decision_id: row.get(14)?,
        payload: row.get(15)?,
    })
}

/// Decode a [`RawEvent`] into a [`FlightRecorderEvent`], applying the stored
/// `event_type` string -> enum back-compat mapping table.
fn decode_raw_event(raw: RawEvent) -> Result<FlightRecorderEvent, RecorderError> {
    {
        let event_id = uuid::Uuid::parse_str(&raw.event_id)
            .map_err(|e| RecorderError::InvalidEvent(format!("invalid event_id: {}", e)))?;
        let trace_id = uuid::Uuid::parse_str(&raw.trace_id)
            .map_err(|e| RecorderError::InvalidEvent(format!("invalid trace_id: {}", e)))?;
        let timestamp = chrono::DateTime::from_timestamp_micros(raw.timestamp_epoch_us)
            .ok_or_else(|| RecorderError::InvalidEvent("invalid timestamp".into()))?;

        let actor = match raw.actor.as_str() {
            "human" => super::FlightRecorderActor::Human,
            "agent" => super::FlightRecorderActor::Agent,
            _ => super::FlightRecorderActor::System,
        };

        let wsids: Vec<String> = raw
            .wsids
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default();
        let payload: Value = serde_json::from_str(&raw.payload).unwrap_or(Value::Null);
        let payload_type = payload.get("type").and_then(|value| value.as_str());
        // Back-compat mapping table for stored event_type strings -> enum variants.
        let event_type = match raw.event_type.as_str() {
            "terminal_command" => super::FlightRecorderEventType::TerminalCommand,
            "editor_edit" => super::FlightRecorderEventType::EditorEdit,
            "llm_inference" => super::FlightRecorderEventType::LlmInference,
            "llm_infer.spec_accept" => super::FlightRecorderEventType::LlmInferenceSpecAccept,
            "llm_infer.spec_reject" => super::FlightRecorderEventType::LlmInferenceSpecReject,
            "tool_call" => super::FlightRecorderEventType::ToolCall,
            "diagnostic" => super::FlightRecorderEventType::Diagnostic,
            "micro_task_loop_started" => super::FlightRecorderEventType::MicroTaskLoopStarted,
            "micro_task_iteration_started" => {
                super::FlightRecorderEventType::MicroTaskIterationStarted
            }
            "micro_task_iteration_complete" => {
                super::FlightRecorderEventType::MicroTaskIterationComplete
            }
            "micro_task_complete" => super::FlightRecorderEventType::MicroTaskComplete,
            "micro_task_escalated" => super::FlightRecorderEventType::MicroTaskEscalated,
            "micro_task_hard_gate" => super::FlightRecorderEventType::MicroTaskHardGate,
            "micro_task_pause_requested" => super::FlightRecorderEventType::MicroTaskPauseRequested,
            "micro_task_resumed" => super::FlightRecorderEventType::MicroTaskResumed,
            "micro_task_loop_completed" => super::FlightRecorderEventType::MicroTaskLoopCompleted,
            "micro_task_loop_failed" => super::FlightRecorderEventType::MicroTaskLoopFailed,
            "micro_task_loop_cancelled" => super::FlightRecorderEventType::MicroTaskLoopCancelled,
            "micro_task_validation" => super::FlightRecorderEventType::MicroTaskValidation,
            "micro_task_lora_selection" => super::FlightRecorderEventType::MicroTaskLoraSelection,
            "micro_task_drop_back" => super::FlightRecorderEventType::MicroTaskDropBack,
            "micro_task_distillation_candidate" => {
                super::FlightRecorderEventType::MicroTaskDistillationCandidate
            }
            "micro_task_skipped" => super::FlightRecorderEventType::MicroTaskSkipped,
            "micro_task_blocked" => super::FlightRecorderEventType::MicroTaskBlocked,
            "work_packet_created" => super::FlightRecorderEventType::LocusWorkPacketCreated,
            "work_packet_updated" => super::FlightRecorderEventType::LocusWorkPacketUpdated,
            "work_packet_gated" => super::FlightRecorderEventType::LocusWorkPacketGated,
            "work_packet_completed" => super::FlightRecorderEventType::LocusWorkPacketCompleted,
            "work_packet_deleted" => super::FlightRecorderEventType::LocusWorkPacketDeleted,
            "micro_tasks_registered" => super::FlightRecorderEventType::LocusMicroTasksRegistered,
            "mt_iteration_completed" => super::FlightRecorderEventType::LocusMtIterationCompleted,
            "mt_started" => super::FlightRecorderEventType::LocusMtStarted,
            "mt_completed" => super::FlightRecorderEventType::LocusMtCompleted,
            "mt_escalated" => super::FlightRecorderEventType::LocusMtEscalated,
            "mt_failed" => super::FlightRecorderEventType::LocusMtFailed,
            "dependency_added" => super::FlightRecorderEventType::LocusDependencyAdded,
            "dependency_removed" => super::FlightRecorderEventType::LocusDependencyRemoved,
            "task_board_entry_added" => super::FlightRecorderEventType::LocusTaskBoardEntryAdded,
            "task_board_synced" => super::FlightRecorderEventType::LocusTaskBoardSynced,
            "task_board_status_changed" => {
                super::FlightRecorderEventType::LocusTaskBoardStatusChanged
            }
            "sync_started" => super::FlightRecorderEventType::LocusSyncStarted,
            "sync_completed" => super::FlightRecorderEventType::LocusSyncCompleted,
            "sync_failed" => super::FlightRecorderEventType::LocusSyncFailed,
            "work_query_executed" => super::FlightRecorderEventType::LocusWorkQueryExecuted,
            "debug_bundle_export" => super::FlightRecorderEventType::DebugBundleExport,
            "governance_pack_export" => super::FlightRecorderEventType::GovernancePackExport,
            "memory_write_proposed" => super::FlightRecorderEventType::MemoryWriteProposed,
            "memory_write_reviewed" => super::FlightRecorderEventType::MemoryWriteReviewed,
            "memory_write_committed" => super::FlightRecorderEventType::MemoryWriteCommitted,
            "memory_pack_built" => super::FlightRecorderEventType::MemoryPackBuilt,
            "memory_item_status_changed" => super::FlightRecorderEventType::MemoryItemStatusChanged,
            "runtime_chat_message_appended" => {
                super::FlightRecorderEventType::RuntimeChatMessageAppended
            }
            "runtime_chat_ans001_validation" => {
                super::FlightRecorderEventType::RuntimeChatAns001Validation
            }
            "runtime_chat_session_closed" => {
                super::FlightRecorderEventType::RuntimeChatSessionClosed
            }
            "workflow_recovery" => super::FlightRecorderEventType::WorkflowRecovery,
            "gov_mailbox_message_created" => {
                super::FlightRecorderEventType::GovMailboxMessageCreated
            }
            "gov_mailbox_exported" => super::FlightRecorderEventType::GovMailboxExported,
            "gov_mailbox_transcribed" => super::FlightRecorderEventType::GovMailboxTranscribed,
            "gov_gate_transition" => super::FlightRecorderEventType::GovGateTransition,
            "gov_work_packet_activated" => super::FlightRecorderEventType::GovWorkPacketActivated,
            "gov_decision_created" => super::FlightRecorderEventType::GovDecisionCreated,
            "gov_decision_applied" => super::FlightRecorderEventType::GovDecisionApplied,
            "gov_auto_signature_created" => super::FlightRecorderEventType::GovAutoSignatureCreated,
            "gov_human_intervention_requested" => {
                super::FlightRecorderEventType::GovHumanInterventionRequested
            }
            "gov_human_intervention_received" => {
                super::FlightRecorderEventType::GovHumanInterventionReceived
            }
            "governance.check.started" => super::FlightRecorderEventType::GovernanceCheckStarted,
            "governance.check.completed" => {
                super::FlightRecorderEventType::GovernanceCheckCompleted
            }
            "governance.check.blocked" => super::FlightRecorderEventType::GovernanceCheckBlocked,
            "cloud_escalation_requested" => {
                super::FlightRecorderEventType::CloudEscalationRequested
            }
            "cloud_escalation_approved" => super::FlightRecorderEventType::CloudEscalationApproved,
            "cloud_escalation_denied" => super::FlightRecorderEventType::CloudEscalationDenied,
            "cloud_escalation_executed" => super::FlightRecorderEventType::CloudEscalationExecuted,
            "security_violation" => super::FlightRecorderEventType::SecurityViolation,
            "data_bronze_created" => super::FlightRecorderEventType::DataBronzeCreated,
            "data_silver_created" => super::FlightRecorderEventType::DataSilverCreated,
            "data_silver_updated" => super::FlightRecorderEventType::DataSilverUpdated,
            "data_embedding_computed" => super::FlightRecorderEventType::DataEmbeddingComputed,
            "data_embedding_model_changed" => {
                super::FlightRecorderEventType::DataEmbeddingModelChanged
            }
            "data_index_updated" => super::FlightRecorderEventType::DataIndexUpdated,
            "data_index_rebuilt" => super::FlightRecorderEventType::DataIndexRebuilt,
            "data_validation_failed" => super::FlightRecorderEventType::DataValidationFailed,
            "data_retrieval_executed" => super::FlightRecorderEventType::DataRetrievalExecuted,
            "data_context_assembled" => super::FlightRecorderEventType::DataContextAssembled,
            "data_pollution_alert" => super::FlightRecorderEventType::DataPollutionAlert,
            "data_quality_degradation" => super::FlightRecorderEventType::DataQualityDegradation,
            "data_reembedding_triggered" => {
                super::FlightRecorderEventType::DataReembeddingTriggered
            }
            "data_relationship_extracted" => {
                super::FlightRecorderEventType::DataRelationshipExtracted
            }
            "data_golden_query_failed" => super::FlightRecorderEventType::DataGoldenQueryFailed,
            "loom_block_created" => super::FlightRecorderEventType::LoomBlockCreated,
            "loom_block_updated" => super::FlightRecorderEventType::LoomBlockUpdated,
            "loom_block_deleted" => super::FlightRecorderEventType::LoomBlockDeleted,
            "loom_edge_created" => super::FlightRecorderEventType::LoomEdgeCreated,
            "loom_edge_deleted" => super::FlightRecorderEventType::LoomEdgeDeleted,
            "loom_dedup_hit" => super::FlightRecorderEventType::LoomDedupHit,
            "loom_preview_generated" => super::FlightRecorderEventType::LoomPreviewGenerated,
            "loom_ai_tag_suggested" => super::FlightRecorderEventType::LoomAiTagSuggested,
            "loom_ai_tag_accepted" => super::FlightRecorderEventType::LoomAiTagAccepted,
            "loom_ai_tag_rejected" => super::FlightRecorderEventType::LoomAiTagRejected,
            "loom_view_queried" => super::FlightRecorderEventType::LoomViewQueried,
            "loom_search_executed" => super::FlightRecorderEventType::LoomSearchExecuted,
            "session_scheduler.enqueue" | "session_scheduler_enqueue" => {
                super::FlightRecorderEventType::SessionSchedulerEnqueue
            }
            "session_scheduler.dispatch" | "session_scheduler_dispatch" => {
                super::FlightRecorderEventType::SessionSchedulerDispatch
            }
            "session_scheduler.rate_limited" | "session_scheduler_rate_limited" => {
                super::FlightRecorderEventType::SessionSchedulerRateLimited
            }
            "session_scheduler.cancelled" | "session_scheduler_cancelled" => {
                super::FlightRecorderEventType::SessionSchedulerCancelled
            }
            "session.created" => super::FlightRecorderEventType::SessionCreated,
            "session.state_change" => super::FlightRecorderEventType::SessionStateChange,
            "session.message" => super::FlightRecorderEventType::SessionMessage,
            "session.completed" => super::FlightRecorderEventType::SessionCompleted,
            "session.budget_warning" => super::FlightRecorderEventType::SessionBudgetWarning,
            "session.spawn_requested" => super::FlightRecorderEventType::SessionSpawnRequested,
            "session.spawn_accepted" => super::FlightRecorderEventType::SessionSpawnAccepted,
            "session.spawn_rejected" => super::FlightRecorderEventType::SessionSpawnRejected,
            "session.announce_back" => super::FlightRecorderEventType::SessionSpawnAnnounceBack,
            "session.cascade_cancel" => super::FlightRecorderEventType::SessionCascadeCancel,
            "session_checkpoint_created" => {
                super::FlightRecorderEventType::SessionCheckpointCreated
            }
            "session_recovery_attempted" => {
                super::FlightRecorderEventType::SessionRecoveryAttempted
            }
            "workspace_isolation.denied" => {
                super::FlightRecorderEventType::WorkspaceIsolationDenied
            }
            "workspace_cross_session.denied" => {
                super::FlightRecorderEventType::WorkspaceCrossSessionDenied
            }
            "workspace_cross_session.approved" => {
                super::FlightRecorderEventType::WorkspaceCrossSessionApproved
            }
            "distill.pii_detected" => super::FlightRecorderEventType::DistillPiiDetected,
            "capability_action" => {
                if payload_type == Some("terminal_command") {
                    super::FlightRecorderEventType::TerminalCommand
                } else {
                    super::FlightRecorderEventType::CapabilityAction
                }
            }
            "system" => super::FlightRecorderEventType::System,
            _ => super::FlightRecorderEventType::System,
        };

        Ok(super::FlightRecorderEvent {
            event_id,
            trace_id,
            timestamp,
            actor,
            actor_id: raw.actor_id,
            event_type,
            job_id: raw.job_id,
            workflow_id: raw.workflow_id,
            model_id: raw.model_id,
            model_session_id: raw.model_session_id,
            wsids,
            activity_span_id: raw.activity_span_id,
            session_span_id: raw.session_span_id,
            capability_id: raw.capability_id,
            policy_decision_id: raw.policy_decision_id,
            payload,
        })
    }
}

#[async_trait]
impl FlightRecorder for DuckDbFlightRecorder {
    async fn record_event(&self, mut event: FlightRecorderEvent) -> Result<(), RecorderError> {
        // Validation gates ingestion only; stored events are not re-validated on read.
        event.validate()?;
        // HARDENED_INVARIANT: Apply NFC normalization to all string content
        // before persistence to prevent Unicode bypass attacks [§11.5].
        event.normalize_payload();
        #[cfg(all(feature = "test-utils", feature = "duckdb-flight-recorder"))]
        let _ = self.proof_control.before_insert(&event).await;
        #[cfg(all(feature = "test-utils", feature = "duckdb-flight-recorder"))]
        let observed_event = event.clone();
        let result = self.insert_event(event);
        #[cfg(all(feature = "test-utils", feature = "duckdb-flight-recorder"))]
        if result.is_ok() { self.proof_control.insert_succeeded(&observed_event); }
        result
    }

    #[cfg(all(feature = "test-utils", feature = "duckdb-flight-recorder"))]
    fn recorder_proof_control(&self) -> Option<Arc<super::shutdown_proof::RecorderProofControl>> {
        Some(self.proof_control.clone())
    }

    async fn delete_workspace_events(&self, workspace_id: &str) -> Result<u64, RecorderError> {
        let quoted_workspace = serde_json::to_string(workspace_id)
            .map_err(|error| RecorderError::InvalidEvent(error.to_string()))?;
        let conn = self.conn.lock().map_err(|_| RecorderError::LockError)?;
        delete_events(
            &conn,
            "json_array_length(wsids) = 1 AND strpos(CAST(wsids AS VARCHAR), ?) > 0",
            duckdb::params![quoted_workspace],
        )
        .map(|count| count as u64)
    }

    async fn enforce_retention(&self) -> Result<u64, RecorderError> {
        self.purge_retention()
    }

    async fn list_events(
        &self,
        filter: super::EventFilter,
    ) -> Result<Vec<FlightRecorderEvent>, RecorderError> {
        self.query_events(filter)
    }

    async fn list_session_scoped_events(
        &self,
        session_id: &str,
        from: Option<chrono::DateTime<chrono::Utc>>,
        to: Option<chrono::DateTime<chrono::Utc>>,
    ) -> Result<Vec<FlightRecorderEvent>, RecorderError> {
        self.query_session_scoped_events(session_id, from, to)
    }

    async fn list_session_events_for_scope(
        &self,
        session_id: &str,
        from: Option<chrono::DateTime<chrono::Utc>>,
        to: Option<chrono::DateTime<chrono::Utc>>,
        scope: crate::swarm_orchestration::resource_scope::ResourceScopeQuery,
    ) -> Result<Vec<FlightRecorderEvent>, RecorderError> {
        self.query_session_events_for_scope(session_id, from, to, scope)
    }

    async fn list_resource_scoped_events(
        &self,
        scope: crate::swarm_orchestration::resource_scope::ResourceScopeQuery,
    ) -> Result<Vec<FlightRecorderEvent>, RecorderError> {
        self.query_resource_scoped_events(scope)
    }

    fn duckdb_connection(&self) -> Option<Arc<Mutex<DuckDbConnection>>> {
        Some(self.conn.clone())
    }
}

#[async_trait]
impl DiagnosticsStore for DuckDbFlightRecorder {
    async fn record_diagnostic(&self, diagnostic: Diagnostic) -> Result<(), StorageError> {
        let metadata = diagnostic_metadata(&diagnostic);
        self.insert_diagnostic_row(&diagnostic, &metadata)?;

        let event = self.build_diagnostic_event(&diagnostic)?;
        FlightRecorder::record_event(self, event)
            .await
            .map_err(map_recorder_error)?;
        Ok(())
    }

    async fn list_problems(&self, filter: DiagFilter) -> Result<Vec<ProblemGroup>, StorageError> {
        let mut filter_all = filter.clone();
        filter_all.limit = None;
        let diagnostics = self.query_diagnostics(filter_all)?;
        Ok(problem_groups(diagnostics, filter.limit))
    }

    async fn get_diagnostic(&self, id: Uuid) -> Result<Diagnostic, StorageError> {
        let conn = self
            .conn
            .lock()
            .map_err(|_| StorageError::Database("lock error".into()))?;
        let mut stmt = conn
            .prepare(
                "SELECT id, fingerprint, title, message, CAST(severity AS VARCHAR) AS severity, source, surface, tool, code, wsid, job_id, CAST(link_confidence AS VARCHAR) AS link_confidence, CAST(timestamp AS VARCHAR) AS timestamp, metadata FROM diagnostics WHERE id = ?",
            )
            .map_err(map_db_error)?;

        let mut rows = stmt
            .query(duckdb::params![id.to_string()])
            .map_err(map_db_error)?;
        let row = rows.next().map_err(map_db_error)?;
        let row = row.ok_or(StorageError::NotFound("diagnostic"))?;
        map_diagnostic_row(row)
    }

    async fn list_diagnostics(&self, filter: DiagFilter) -> Result<Vec<Diagnostic>, StorageError> {
        self.query_diagnostics(filter)
    }
}

impl Clone for DuckDbFlightRecorder {
    fn clone(&self) -> Self {
        Self {
            conn: self.conn.clone(),
            retention_days: self.retention_days,
            #[cfg(all(feature = "test-utils", feature = "duckdb-flight-recorder"))]
            proof_control: self.proof_control.clone(),
        }
    }
}

/// Helper to generate a trace id with fallback when the provided value is not a UUID.
pub fn parse_or_new_trace_id(input: Option<&str>) -> uuid::Uuid {
    input
        .and_then(|raw| uuid::Uuid::parse_str(raw).ok())
        .unwrap_or_else(uuid::Uuid::now_v7)
}

/// Convenience for system-level events.
pub fn system_event(message: &str, component: &str) -> FlightRecorderEvent {
    FlightRecorderEvent::new(
        FlightRecorderEventType::System,
        FlightRecorderActor::System,
        uuid::Uuid::now_v7(),
        serde_json::json!({
            "component": component,
            "message": message,
            "level": "info"
        }),
    )
}

#[cfg(all(test, feature = "duckdb-flight-recorder"))]
mod tests {
    use super::*;
    use crate::diagnostics::{
        DiagFilter, DiagnosticActor, DiagnosticInput, DiagnosticSeverity, DiagnosticSource,
        DiagnosticSurface, LinkConfidence,
    };
    use crate::flight_recorder::{EventFilter, FlightRecorderActor, FlightRecorderEventType};
    use serde_json::json;
    use tempfile::tempdir;
    use uuid::Uuid;

    fn test_event(trace_id: Uuid, job_id: Option<&str>) -> FlightRecorderEvent {
        let mut event = FlightRecorderEvent::new(
            FlightRecorderEventType::System,
            FlightRecorderActor::System,
            trace_id,
            json!({
                "component": "test",
                "message": "test event",
                "level": "info"
            }),
        );
        if let Some(jid) = job_id {
            event = event.with_job_id(jid);
        }
        event
    }

    fn list_query_string_cells(
        conn: &DuckDbConnection,
        query: &str,
    ) -> Result<Vec<String>, Box<dyn std::error::Error>> {
        let mut stmt = conn.prepare(query)?;
        let mut rows = stmt.query(duckdb::params![])?;

        let mut values = Vec::new();
        while let Some(row) = rows.next()? {
            for col in 0..32 {
                if let Ok(value) = row.get::<usize, String>(col) {
                    values.push(value);
                }
            }
        }

        Ok(values)
    }

    fn list_index_introspection_values(
        conn: &DuckDbConnection,
    ) -> Result<Vec<String>, Box<dyn std::error::Error>> {
        #[cfg(not(windows))]
        {
            if let Ok(values) = list_query_string_cells(conn, "PRAGMA index_list('events')") {
                if !values.is_empty() {
                    return Ok(values);
                }
            }
        }

        for query in [
            "SELECT * FROM duckdb_indexes()",
            "SELECT * FROM duckdb_indexes",
        ] {
            if let Ok(values) = list_query_string_cells(conn, query) {
                if !values.is_empty() {
                    return Ok(values);
                }
            }
        }

        Err(std::io::Error::new(
            std::io::ErrorKind::Other,
            "duckdb index introspection not available",
        )
        .into())
    }

    #[tokio::test]
    async fn test_new_on_path_migrates_legacy_db_and_creates_indexes(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let tmp = tempdir()?;
        let db_path = tmp.path().join("legacy_flight_recorder.duckdb");

        {
            let conn = DuckDbConnection::open(&db_path)?;
            conn.execute_batch(
                r#"
                CREATE TABLE events (
                    event_id UUID PRIMARY KEY,
                    timestamp TIMESTAMPTZ,
                    actor TEXT,
                    actor_id TEXT,
                    event_type TEXT,
                    job_id TEXT,
                    payload JSON
                );
                INSERT INTO events VALUES
                    ('00000000-0000-0000-0000-000000000001', '2026-07-17T00:00:00Z', 'system', 'legacy-a', 'system', NULL, '{}'),
                    ('00000000-0000-0000-0000-000000000002', '2026-07-17T00:00:00Z', 'system', 'legacy-b', 'system', NULL, '{}');
            "#,
            )?;
        }

        let recorder = DuckDbFlightRecorder::new_on_path(&db_path, 7)?;

        let legacy_max = {
            let conn = recorder.connection();
            let conn = conn.lock().map_err(|_| RecorderError::LockError)?;
            let index_values = list_index_introspection_values(&conn)?;
            for expected in [
                "idx_events_trace_id",
                "idx_events_job_id",
                "idx_events_model_session_id",
                "idx_events_timestamp",
            ] {
                assert!(
                    index_values.iter().any(|value| value == expected),
                    "expected {expected} in DuckDB index introspection; got: {index_values:?}"
                );
            }
            let (count, distinct, nulls, maximum): (i64, i64, i64, i64) = conn.query_row(
                "SELECT COUNT(*), COUNT(DISTINCT ingest_sequence), COUNT(*) FILTER (WHERE ingest_sequence IS NULL), MAX(ingest_sequence) FROM events",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )?;
            assert_eq!((count, distinct, nulls), (2, 2, 0));
            maximum
        };

        recorder
            .record_event(test_event(Uuid::now_v7(), Some("post-migration")))
            .await?;
        let post_migration_max: i64 = {
            let conn = recorder.connection();
            let conn = conn.lock().map_err(|_| RecorderError::LockError)?;
            conn.query_row("SELECT MAX(ingest_sequence) FROM events", [], |row| {
                row.get(0)
            })?
        };
        assert!(post_migration_max > legacy_max);
        drop(recorder);

        let reopened = DuckDbFlightRecorder::new_on_path(&db_path, 7)?;
        reopened
            .record_event(test_event(Uuid::now_v7(), Some("post-reopen")))
            .await?;
        let post_reopen_max: i64 = {
            let conn = reopened.connection();
            let conn = conn.lock().map_err(|_| RecorderError::LockError)?;
            conn.query_row("SELECT MAX(ingest_sequence) FROM events", [], |row| {
                row.get(0)
            })?
        };
        assert!(post_reopen_max > post_migration_max);

        Ok(())
    }

    #[tokio::test]
    async fn test_record_and_list_events() -> Result<(), Box<dyn std::error::Error>> {
        let recorder = DuckDbFlightRecorder::new_in_memory(7)?;
        let trace_id = Uuid::now_v7();

        recorder
            .record_event(test_event(trace_id, Some("job-123")))
            .await?;

        let events = recorder.list_events(EventFilter::default()).await?;

        assert_eq!(events.len(), 1);
        assert_eq!(events[0].trace_id, trace_id);
        assert_eq!(events[0].job_id, Some("job-123".to_string()));
        Ok(())
    }

    fn fully_populated_event() -> FlightRecorderEvent {
        let mut event = test_event(Uuid::now_v7(), Some("job-repeat"))
            .with_actor_id("Cafe\u{301}-producer")
            .with_workflow_id("workflow-repeat")
            .with_model_id("model-repeat")
            .with_model_session_id("model-session-repeat")
            .with_activity_span("activity-span-repeat")
            .with_session_span("session-span-repeat")
            .with_capability("capability-repeat")
            .with_policy_decision("policy-repeat")
            .with_wsids(vec!["wsid-a".to_string(), "wsid-b".to_string()]);
        event.timestamp = DateTime::<Utc>::from_timestamp(1_784_200_521, 123_456_789)
            .expect("valid timestamp fixture");
        event.payload["message"] = json!("Cafe\u{301} \"quoted\"");
        event.payload["ratios"] = json!([0.1 + 0.2, 1.0 / 3.0, 1.2345678901234567e-7]);
        event
    }

    #[tokio::test]
    async fn identical_event_id_and_content_is_an_idempotent_success(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let recorder = DuckDbFlightRecorder::new_in_memory(7)?;
        let bare = test_event(Uuid::now_v7(), None);
        for event in [fully_populated_event(), bare] {
            recorder.record_event(event.clone()).await?;
            recorder.record_event(event.clone()).await?;
            // The swarm outbox repeats an event from the JSON copy that it keeps.
            let from_json: FlightRecorderEvent =
                serde_json::from_str(&serde_json::to_string(&event)?)?;
            recorder.record_event(from_json).await?;

            let filter = EventFilter {
                event_id: Some(event.event_id),
                ..EventFilter::default()
            };
            let stored = recorder.list_events(filter.clone()).await?;
            assert_eq!(stored.len(), 1, "an identical repeat must not add a row");
            assert_eq!(stored[0].job_id, event.job_id);
            assert_eq!(stored[0].wsids, event.wsids);

            // An event that was read back carries the stored microsecond and is the same event.
            recorder.record_event(stored[0].clone()).await?;
            assert_eq!(recorder.list_events(filter).await?.len(), 1);
        }
        Ok(())
    }

    #[tokio::test]
    async fn same_event_id_with_divergent_content_is_rejected_without_overwrite(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let recorder = DuckDbFlightRecorder::new_in_memory(7)?;
        let original = fully_populated_event();
        recorder.record_event(original.clone()).await?;
        let filter = EventFilter {
            event_id: Some(original.event_id),
            ..EventFilter::default()
        };
        let before = recorder.list_events(filter.clone()).await?;
        assert_eq!(before.len(), 1);

        let changes: [(&str, fn(&mut FlightRecorderEvent)); 18] = [
            ("trace_id", |event| event.trace_id = Uuid::now_v7()),
            ("timestamp", |event| {
                event.timestamp = event.timestamp + chrono::Duration::microseconds(1)
            }),
            ("actor", |event| event.actor = FlightRecorderActor::Agent),
            ("actor_id", |event| event.actor_id = "other".to_string()),
            ("event_type", |event| {
                event.event_type = FlightRecorderEventType::SessionCreated
            }),
            ("job_id", |event| event.job_id = Some("other".to_string())),
            ("job_id absent", |event| event.job_id = None),
            ("workflow_id", |event| event.workflow_id = None),
            ("model_id", |event| event.model_id = None),
            ("model_session_id", |event| event.model_session_id = None),
            ("activity_span_id", |event| event.activity_span_id = None),
            ("session_span_id", |event| event.session_span_id = None),
            ("capability_id", |event| event.capability_id = None),
            ("policy_decision_id", |event| event.policy_decision_id = None),
            ("wsids", |event| event.wsids.reverse()),
            ("wsids absent", |event| event.wsids.clear()),
            ("payload value", |event| {
                event.payload["message"] = json!("divergent event content")
            }),
            ("payload key", |event| event.payload["added"] = Value::Null),
        ];
        for (field, change) in changes {
            let mut divergent = original.clone();
            change(&mut divergent);
            let error = recorder
                .record_event(divergent)
                .await
                .expect_err("same event_id with divergent content must be rejected");
            assert!(
                matches!(error, RecorderError::InvalidEvent(ref message) if message.contains("divergent content")),
                "unexpected refusal for {field}: {error}"
            );
            let after = recorder.list_events(filter.clone()).await?;
            assert_eq!(
                serde_json::to_value(&after)?,
                serde_json::to_value(&before)?,
                "a refused {field} must leave the stored row unchanged"
            );
        }
        Ok(())
    }

    #[tokio::test]
    async fn event_timestamp_readback_preserves_exact_authority_microsecond_on_both_query_paths(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let recorder = DuckDbFlightRecorder::new_in_memory(7)?;
        let trace_id = Uuid::now_v7();
        // With the former `EXTRACT(EPOCH ...) -> f64` decoder, this exact 2026 timestamp decoded as
        // microsecond 0 instead of microsecond 1 because the floating-point value landed just below
        // the boundary. Keep the regression fixture on that boundary.
        let timestamp = DateTime::<Utc>::from_timestamp(1_784_200_521, 1_000)
            .ok_or("valid timestamp fixture")?;
        let session_id = "timestamp-precision-session";
        let mut event = test_event(trace_id, Some("timestamp-precision"))
            .with_session_span(session_id.to_owned());
        event.timestamp = timestamp;
        recorder.record_event(event).await?;

        let ordinary = recorder.list_events(EventFilter::default()).await?;
        assert_eq!(ordinary.len(), 1);
        assert_eq!(ordinary[0].timestamp, timestamp);

        let session = recorder
            .list_session_scoped_events(session_id, None, None)
            .await?;
        assert_eq!(session.len(), 1);
        assert_eq!(session[0].timestamp, timestamp);
        Ok(())
    }

    #[tokio::test]
    async fn storage_filters_before_limit_keep_matching_event_beyond_global_page(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let recorder = DuckDbFlightRecorder::new_in_memory(7)?;
        let trace_id = Uuid::now_v7();
        let target_actor = "native_editor_human";
        let target_workspace = "workspace-filter-boundary";
        let mut target = FlightRecorderEvent::new(
            FlightRecorderEventType::System,
            FlightRecorderActor::Human,
            trace_id,
            json!({"event_family":"native_editor","action":"document_saved","editor_surface":"rich_text"}),
        )
        .with_actor_id(target_actor)
        .with_wsids(vec![target_workspace.to_owned()]);
        target.timestamp = Utc::now() - chrono::Duration::hours(1);
        let target_id = target.event_id;
        recorder.record_event(target).await?;

        for index in 0..201 {
            let mut noise = FlightRecorderEvent::new(
                FlightRecorderEventType::System,
                FlightRecorderActor::Human,
                Uuid::now_v7(),
                json!({
                    "event_family":"native_editor",
                    "action":"document_saved",
                    "editor_surface":"code"
                }),
            )
            .with_job_id(format!("noise-{index}"))
            .with_actor_id(target_actor)
            .with_wsids(vec![target_workspace.to_owned()]);
            noise.timestamp = Utc::now() + chrono::Duration::microseconds(index);
            recorder.record_event(noise).await?;
        }

        let events = recorder
            .list_events(EventFilter {
                actor_id: Some(target_actor.to_owned()),
                surface: Some("rich_text".to_owned()),
                event_type: Some("system".to_owned()),
                wsid: Some(target_workspace.to_owned()),
                ..Default::default()
            })
            .await?;
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].event_id, target_id);
        Ok(())
    }

    #[tokio::test]
    async fn equal_microsecond_events_return_in_reverse_ingest_order(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let recorder = DuckDbFlightRecorder::new_in_memory(7)?;
        let timestamp = DateTime::<Utc>::from_timestamp(1_784_200_521, 123_456_000)
            .ok_or("valid equal-microsecond timestamp")?;
        let mut first = test_event(Uuid::now_v7(), Some("equal-microsecond-first"));
        first.session_span_id = Some("equal-microsecond-session".to_owned());
        first.timestamp = timestamp;
        let first_id = first.event_id;
        recorder.record_event(first).await?;
        let mut second = test_event(Uuid::now_v7(), Some("equal-microsecond-second"));
        second.session_span_id = Some("equal-microsecond-session".to_owned());
        second.timestamp = timestamp;
        let second_id = second.event_id;
        recorder.record_event(second).await?;

        let events = recorder.list_events(EventFilter::default()).await?;
        assert_eq!(
            events
                .iter()
                .map(|event| event.event_id)
                .collect::<Vec<_>>(),
            vec![second_id, first_id]
        );
        let session = recorder
            .list_session_scoped_events("equal-microsecond-session", None, None)
            .await?;
        assert_eq!(
            session
                .iter()
                .map(|event| event.event_id)
                .collect::<Vec<_>>(),
            vec![first_id, second_id]
        );
        Ok(())
    }

    #[tokio::test]
    async fn query_by_session() -> Result<(), Box<dyn std::error::Error>> {
        let recorder = DuckDbFlightRecorder::new_in_memory(7)?;
        let trace_id = Uuid::now_v7();

        recorder
            .record_event(test_event(trace_id, Some("job-a")).with_model_session_id("session-a"))
            .await?;
        recorder
            .record_event(test_event(trace_id, Some("job-b")).with_model_session_id("session-b"))
            .await?;

        let events = recorder
            .list_events(EventFilter {
                model_session_id: Some("session-a".to_string()),
                ..Default::default()
            })
            .await?;

        assert_eq!(events.len(), 1);
        assert_eq!(events[0].job_id, Some("job-a".to_string()));
        assert_eq!(events[0].model_session_id, Some("session-a".to_string()));
        Ok(())
    }

    #[tokio::test]
    async fn tripwire_session_scoped_events_require_model_session_id(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let recorder = DuckDbFlightRecorder::new_in_memory(7)?;
        let trace_id = Uuid::now_v7();
        let model_session_id = "session-tripwire";

        let session_events = vec![
            (
                FlightRecorderEventType::SessionSchedulerEnqueue,
                json!({
                    "type": "session_scheduler.enqueue",
                    "event_id": "FR-EVT-SESS-SCHED-001",
                    "session_id": "session-tripwire",
                    "job_id": "job-enqueue",
                    "job_kind": "model_run",
                    "lane": "PRIMARY",
                    "priority": 50,
                    "concurrency_group": "test",
                    "queue_depth": 1,
                    "attempt": 0,
                    "max_retries": 2,
                    "retry_backoff": "exponential",
                    "cancellation_token": "token",
                }),
            ),
            (
                FlightRecorderEventType::SessionSchedulerDispatch,
                json!({
                    "type": "session_scheduler.dispatch",
                    "event_id": "FR-EVT-SESS-SCHED-002",
                    "session_id": "session-tripwire",
                    "job_id": "job-dispatch",
                    "job_kind": "model_run",
                    "lane": "PRIMARY",
                    "priority": 50,
                    "concurrency_group": "test",
                    "queue_wait_ms": 10,
                    "attempt": 1,
                }),
            ),
            (
                FlightRecorderEventType::SessionSchedulerRateLimited,
                json!({
                    "type": "session_scheduler.rate_limited",
                    "event_id": "FR-EVT-SESS-SCHED-003",
                    "session_id": "session-tripwire",
                    "job_id": "job-rate-limited",
                    "provider": "provider",
                    "job_kind": "model_run",
                    "lane": "PRIMARY",
                    "priority": 50,
                    "concurrency_group": "test",
                    "queue_wait_ms": 20,
                    "attempt": 1,
                    "backoff_ms": 10,
                    "reason": "rate limit",
                }),
            ),
            (
                FlightRecorderEventType::SessionSchedulerCancelled,
                json!({
                    "type": "session_scheduler.cancelled",
                    "event_id": "FR-EVT-SESS-SCHED-004",
                    "session_id": "session-tripwire",
                    "job_id": "job-cancelled",
                    "job_kind": "model_run",
                    "lane": "PRIMARY",
                    "priority": 50,
                    "concurrency_group": "test",
                    "attempt": 1,
                    "cancelled_by": "scheduler",
                    "reason": "test path",
                }),
            ),
        ];

        for (event_type, payload) in session_events {
            recorder
                .record_event(
                    FlightRecorderEvent::new(
                        event_type,
                        FlightRecorderActor::System,
                        trace_id,
                        payload,
                    )
                    .with_model_session_id(model_session_id.to_string()),
                )
                .await?;
        }

        let events = recorder
            .list_events(EventFilter {
                model_session_id: Some(model_session_id.to_string()),
                ..Default::default()
            })
            .await?;

        assert_eq!(events.len(), 4);
        for event in events {
            match event.event_type {
                FlightRecorderEventType::SessionSchedulerEnqueue
                | FlightRecorderEventType::SessionSchedulerDispatch
                | FlightRecorderEventType::SessionSchedulerRateLimited
                | FlightRecorderEventType::SessionSchedulerCancelled => {
                    assert_eq!(event.model_session_id, Some(model_session_id.to_string()))
                }
                _ => {}
            }
        }

        Ok(())
    }

    #[tokio::test]
    async fn test_query_by_trace_id() -> Result<(), Box<dyn std::error::Error>> {
        let recorder = DuckDbFlightRecorder::new_in_memory(7)?;

        let trace_id_a = Uuid::now_v7();
        let trace_id_b = Uuid::now_v7();

        recorder
            .record_event(test_event(trace_id_a, Some("job-a")))
            .await?;
        recorder
            .record_event(test_event(trace_id_b, Some("job-b")))
            .await?;

        let events = recorder
            .list_events(EventFilter {
                trace_id: Some(trace_id_a),
                ..Default::default()
            })
            .await?;

        assert_eq!(events.len(), 1);
        assert_eq!(events[0].trace_id, trace_id_a);
        assert_eq!(events[0].job_id, Some("job-a".to_string()));
        Ok(())
    }

    #[tokio::test]
    async fn fr_model_session_id() -> Result<(), Box<dyn std::error::Error>> {
        let recorder = DuckDbFlightRecorder::new_in_memory(7)?;
        let trace_id = Uuid::now_v7();

        recorder
            .record_event(test_event(trace_id, Some("job-123")).with_model_session_id("session-x"))
            .await?;

        let events = recorder
            .list_events(EventFilter {
                model_session_id: Some("session-x".to_string()),
                ..Default::default()
            })
            .await?;

        assert_eq!(events.len(), 1);
        assert_eq!(events[0].model_session_id, Some("session-x".to_string()));
        Ok(())
    }

    #[tokio::test]
    async fn test_query_by_job_id() -> Result<(), Box<dyn std::error::Error>> {
        let recorder = DuckDbFlightRecorder::new_in_memory(7)?;

        let trace_id = Uuid::now_v7();
        recorder
            .record_event(test_event(trace_id, Some("target-job")))
            .await?;
        recorder
            .record_event(test_event(Uuid::now_v7(), Some("other-job")))
            .await?;

        let events = recorder
            .list_events(EventFilter {
                job_id: Some("target-job".to_string()),
                ..Default::default()
            })
            .await?;

        assert_eq!(events.len(), 1);
        assert_eq!(events[0].job_id, Some("target-job".to_string()));
        Ok(())
    }

    #[tokio::test]
    async fn test_retention_purges_old_events() -> Result<(), Box<dyn std::error::Error>> {
        let recorder = DuckDbFlightRecorder::new_in_memory(0)?;

        recorder
            .record_event(test_event(Uuid::now_v7(), None))
            .await?;

        let before = recorder.list_events(EventFilter::default()).await?;
        assert_eq!(before.len(), 1);

        let purged = recorder.enforce_retention().await?;
        assert_eq!(purged, 1);

        let after = recorder.list_events(EventFilter::default()).await?;
        assert_eq!(after.len(), 0);
        Ok(())
    }

    #[tokio::test]
    async fn test_nfc_normalization_applied() -> Result<(), Box<dyn std::error::Error>> {
        let recorder = DuckDbFlightRecorder::new_in_memory(7)?;
        let trace_id = Uuid::now_v7();

        let nfd_string = "cafe\u{0301}";
        let nfc_string = "caf\u{00E9}";

        let event = FlightRecorderEvent::new(
            FlightRecorderEventType::System,
            FlightRecorderActor::System,
            trace_id,
            json!({
                "message": nfd_string,
                "nested": {
                    "text": nfd_string
                }
            }),
        );

        recorder.record_event(event).await?;

        let events = recorder
            .list_events(EventFilter {
                trace_id: Some(trace_id),
                ..Default::default()
            })
            .await?;

        assert_eq!(events.len(), 1);

        let payload = &events[0].payload;
        assert_eq!(payload["message"].as_str().unwrap_or_default(), nfc_string);
        assert_eq!(
            payload["nested"]["text"].as_str().unwrap_or_default(),
            nfc_string
        );
        Ok(())
    }

    #[tokio::test]
    async fn test_validation_rejects_nil_uuid() -> Result<(), Box<dyn std::error::Error>> {
        let recorder = DuckDbFlightRecorder::new_in_memory(7)?;

        let mut event = test_event(Uuid::now_v7(), None);
        event.event_id = Uuid::nil();

        let result = recorder.record_event(event).await;
        assert!(matches!(result, Err(RecorderError::InvalidEvent(_))));
        Ok(())
    }

    #[tokio::test]
    async fn test_validation_rejects_nil_trace_id() -> Result<(), Box<dyn std::error::Error>> {
        let recorder = DuckDbFlightRecorder::new_in_memory(7)?;

        let mut event = test_event(Uuid::now_v7(), None);
        event.trace_id = Uuid::nil();

        let result = recorder.record_event(event).await;
        assert!(matches!(result, Err(RecorderError::InvalidEvent(_))));
        Ok(())
    }

    #[tokio::test]
    async fn test_fr_evt_shapes_persisted() -> Result<(), Box<dyn std::error::Error>> {
        let recorder = DuckDbFlightRecorder::new_in_memory(7)?;
        let trace_id = Uuid::now_v7();

        let system_event = FlightRecorderEvent::new(
            FlightRecorderEventType::System,
            FlightRecorderActor::System,
            trace_id,
            json!({
                "component": "workflow_engine",
                "message": "Workflow started",
                "level": "info",
                "details": { "workflow_id": "wf-123" }
            }),
        )
        .with_workflow_id("wf-123");

        recorder.record_event(system_event).await?;

        let llm_event = FlightRecorderEvent::new(
            FlightRecorderEventType::LlmInference,
            FlightRecorderActor::Agent,
            trace_id,
            json!({
                "type": "llm_inference",
                "trace_id": trace_id.to_string(),
                "model_id": "llama3",
                "token_usage": {
                    "prompt_tokens": 150,
                    "completion_tokens": 50,
                    "total_tokens": 200
                },
                "latency_ms": 1200,
                "prompt_hash": null,
                "response_hash": null
            }),
        )
        .with_model_id("llama3")
        .with_job_id("job-456");

        recorder.record_event(llm_event).await?;

        let events = recorder
            .list_events(EventFilter {
                trace_id: Some(trace_id),
                ..Default::default()
            })
            .await?;

        assert_eq!(events.len(), 2);

        let system = events
            .iter()
            .find(|e| matches!(e.event_type, FlightRecorderEventType::System));
        assert!(system.is_some());
        if let Some(system_event) = system {
            assert_eq!(system_event.payload["component"], "workflow_engine");
            assert_eq!(system_event.workflow_id, Some("wf-123".to_string()));
        }

        let llm = events
            .iter()
            .find(|e| matches!(e.event_type, FlightRecorderEventType::LlmInference));
        assert!(llm.is_some());
        if let Some(llm_event) = llm {
            assert_eq!(llm_event.payload["model_id"], "llama3");
            assert_eq!(llm_event.payload["type"], "llm_inference");
            assert_eq!(llm_event.payload["trace_id"], trace_id.to_string());
            assert_eq!(llm_event.payload["token_usage"]["prompt_tokens"], 150);
            assert_eq!(llm_event.model_id, Some("llama3".to_string()));
            assert_eq!(llm_event.job_id, Some("job-456".to_string()));
        }

        Ok(())
    }

    #[tokio::test]
    async fn flight_recorder_round_trip() -> Result<(), Box<dyn std::error::Error>> {
        let recorder = DuckDbFlightRecorder::new_in_memory(7)?;
        let trace_id = Uuid::now_v7();
        let expected_payload = json!({
            "type": "session_scheduler.enqueue",
            "event_id": "FR-EVT-SESS-SCHED-001",
            "session_id": "session-roundtrip",
            "job_id": "job-roundtrip",
            "job_kind": "model_run",
            "lane": "PRIMARY",
            "priority": 10,
            "concurrency_group": null,
            "queue_depth": 0,
            "attempt": 1,
            "max_retries": 3,
            "retry_backoff": "fixed",
            "cancellation_token": null
        });

        let event = FlightRecorderEvent::new(
            FlightRecorderEventType::SessionSchedulerEnqueue,
            FlightRecorderActor::Agent,
            trace_id,
            expected_payload,
        )
        .with_actor_id("agent")
        .with_job_id("job-roundtrip")
        .with_workflow_id("workflow-roundtrip")
        .with_model_id("model-roundtrip")
        .with_model_session_id("session-roundtrip")
        .with_wsids(vec!["ws-1".to_string()])
        .with_activity_span("activity-roundtrip")
        .with_session_span("session-span-roundtrip")
        .with_capability("capability-roundtrip")
        .with_policy_decision("policy-roundtrip");

        recorder.record_event(event).await?;

        let events = recorder
            .list_events(EventFilter {
                model_session_id: Some("session-roundtrip".to_string()),
                ..Default::default()
            })
            .await?;

        assert_eq!(events.len(), 1);
        let stored = &events[0];
        assert_eq!(stored.actor, FlightRecorderActor::Agent);
        assert_eq!(stored.actor_id, "agent".to_string());
        assert_eq!(
            stored.event_type,
            FlightRecorderEventType::SessionSchedulerEnqueue
        );
        assert_eq!(stored.trace_id, trace_id);
        assert_eq!(stored.job_id, Some("job-roundtrip".to_string()));
        assert_eq!(stored.workflow_id, Some("workflow-roundtrip".to_string()));
        assert_eq!(stored.model_id, Some("model-roundtrip".to_string()));
        assert_eq!(
            stored.model_session_id,
            Some("session-roundtrip".to_string())
        );
        assert_eq!(
            stored.activity_span_id,
            Some("activity-roundtrip".to_string())
        );
        assert_eq!(
            stored.session_span_id,
            Some("session-span-roundtrip".to_string())
        );
        assert_eq!(
            stored.capability_id,
            Some("capability-roundtrip".to_string())
        );
        assert_eq!(
            stored.policy_decision_id,
            Some("policy-roundtrip".to_string())
        );
        assert_eq!(stored.wsids, vec!["ws-1".to_string()]);
        assert_eq!(stored.payload["event_id"], "FR-EVT-SESS-SCHED-001");
        assert_eq!(stored.payload["session_id"], "session-roundtrip");
        assert_eq!(recorder.delete_workspace_events("ws-1").await?, 1);
        assert!(recorder
            .list_events(EventFilter {
                model_session_id: Some("session-roundtrip".to_string()),
                ..Default::default()
            })
            .await?
            .is_empty());
        Ok(())
    }

    #[tokio::test]
    async fn test_record_diagnostic_and_group() -> Result<(), Box<dyn std::error::Error>> {
        let recorder = DuckDbFlightRecorder::new_in_memory(7)?;
        let job_id = Uuid::now_v7();

        let diagnostic = DiagnosticInput {
            title: "Compiler error".to_string(),
            message: "Missing semicolon".to_string(),
            severity: DiagnosticSeverity::Error,
            source: DiagnosticSource::Validator,
            surface: DiagnosticSurface::Monaco,
            tool: Some("rustc".to_string()),
            code: Some("E001".to_string()),
            tags: None,
            wsid: Some("ws-1".to_string()),
            job_id: Some(job_id.to_string()),
            model_id: None,
            actor: Some(DiagnosticActor::System),
            capability_id: None,
            policy_decision_id: None,
            locations: None,
            evidence_refs: None,
            link_confidence: LinkConfidence::Direct,
            status: None,
            count: None,
            first_seen: None,
            last_seen: None,
            timestamp: None,
            updated_at: None,
        }
        .into_diagnostic()?;

        recorder.record_diagnostic(diagnostic.clone()).await?;

        let fetched = recorder.get_diagnostic(diagnostic.id).await?;
        assert_eq!(fetched.fingerprint, diagnostic.fingerprint);
        assert_eq!(fetched.job_id, diagnostic.job_id);

        let problems = recorder.list_problems(DiagFilter::default()).await?;
        assert_eq!(problems.len(), 1);
        assert_eq!(problems[0].count, 1);

        let events = recorder
            .list_events(EventFilter {
                job_id: diagnostic.job_id.clone(),
                ..Default::default()
            })
            .await?;
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].event_type, FlightRecorderEventType::Diagnostic);
        Ok(())
    }
}
