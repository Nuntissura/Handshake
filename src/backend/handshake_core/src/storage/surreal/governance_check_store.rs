use surrealdb::types::{Datetime, RecordId, RecordIdKey, SurrealValue};

use super::SurrealStorage;
use crate::storage::{
    GovernanceCheckRun, MutationMetadata, NewGovernanceCheckRun, StorageError, StorageResult,
};

const TABLE: &str = "governance_check_runs";

#[derive(SurrealValue)]
struct GovernanceCheckRunRow {
    id: RecordId,
    check_id: String,
    session_id: String,
    check_name: String,
    check_kind: String,
    descriptor_hash: String,
    result_status: String,
    checks_duration_ms: i64,
    evidence_artifact_id: Option<String>,
    evidence_artifact_content_hash: Option<String>,
    created_at: Datetime,
    updated_at: Datetime,
}

#[derive(SurrealValue)]
struct GovernanceCheckRunContent {
    check_id: String,
    session_id: String,
    check_name: String,
    check_kind: String,
    descriptor_hash: String,
    result_status: String,
    checks_duration_ms: i64,
    evidence_artifact_id: Option<String>,
    evidence_artifact_content_hash: Option<String>,
    last_job_id: Option<String>,
    last_workflow_id: Option<String>,
    last_actor_id: Option<String>,
    edit_event_id: String,
    last_actor_kind: String,
    created_at: Datetime,
    updated_at: Datetime,
}

#[derive(SurrealValue)]
struct CreateBindings {
    record: RecordId,
    content: GovernanceCheckRunContent,
}

#[derive(SurrealValue)]
struct SessionBinding {
    session_id: String,
}

pub(crate) async fn create_governance_check_run(
    storage: &SurrealStorage,
    run_id: uuid::Uuid,
    run: NewGovernanceCheckRun,
    metadata: MutationMetadata,
) -> StorageResult<GovernanceCheckRun> {
    validate_required(&run.check_name, "governance check name must not be blank")?;
    validate_required(&run.check_kind, "governance check kind must not be blank")?;
    validate_required(
        &run.descriptor_hash,
        "governance check descriptor hash must not be blank",
    )?;
    validate_required(
        &run.result_status,
        "governance check result status must not be blank",
    )?;
    if metadata.resource_id != run_id.to_string() {
        return Err(StorageError::Guard(
            "governance check mutation resource mismatch",
        ));
    }
    let checks_duration_ms = i64::try_from(run.checks_duration_ms)
        .map_err(|_| StorageError::Validation("governance check duration exceeds i64"))?;
    let bindings = CreateBindings {
        record: RecordId::new(TABLE, run_id.to_string()),
        content: GovernanceCheckRunContent {
            check_id: run.check_id.to_string(),
            session_id: run.session_id.to_string(),
            check_name: run.check_name,
            check_kind: run.check_kind,
            descriptor_hash: run.descriptor_hash,
            result_status: run.result_status,
            checks_duration_ms,
            evidence_artifact_id: run.evidence_artifact_id,
            evidence_artifact_content_hash: run.evidence_artifact_content_hash,
            last_job_id: metadata.job_id.map(|id| id.to_string()),
            last_workflow_id: metadata.workflow_id.map(|id| id.to_string()),
            last_actor_id: metadata.actor_id,
            edit_event_id: metadata.edit_event_id.to_string(),
            last_actor_kind: metadata.actor_kind.as_str().to_owned(),
            created_at: Datetime::from(metadata.timestamp),
            updated_at: Datetime::from(metadata.timestamp),
        },
    };
    let rows: Vec<GovernanceCheckRunRow> = storage
        .with_data_operation(move |database| {
            Box::pin(async move {
                database
                    .query_values_at(
                        "BEGIN TRANSACTION; CREATE $record CONTENT $content; COMMIT TRANSACTION; SELECT id, check_id, session_id, check_name, check_kind, descriptor_hash, result_status, checks_duration_ms, evidence_artifact_id, evidence_artifact_content_hash, created_at, updated_at FROM $record;",
                        bindings,
                        3,
                    )
                    .await
            })
        })
        .await
        .map_err(StorageError::from)?;
    rows.into_iter()
        .next()
        .map(row_to_domain)
        .transpose()?
        .ok_or_else(|| {
            StorageError::Database("governance check run create returned no row".to_owned())
        })
}

pub(crate) async fn list_governance_check_runs(
    storage: &SurrealStorage,
    session_id: uuid::Uuid,
) -> StorageResult<Vec<GovernanceCheckRun>> {
    let rows: Vec<GovernanceCheckRunRow> = storage
        .with_data_operation(move |database| {
            Box::pin(async move {
                database
                    .query_values(
                        "SELECT id, check_id, session_id, check_name, check_kind, descriptor_hash, result_status, checks_duration_ms, evidence_artifact_id, evidence_artifact_content_hash, created_at, updated_at FROM governance_check_runs WHERE session_id = $session_id ORDER BY created_at ASC, id ASC;",
                        SessionBinding {
                            session_id: session_id.to_string(),
                        },
                    )
                    .await
            })
        })
        .await
        .map_err(StorageError::from)?;
    rows.into_iter().map(row_to_domain).collect()
}

fn validate_required(value: &str, label: &'static str) -> StorageResult<()> {
    if value.trim().is_empty() {
        Err(StorageError::Validation(label))
    } else {
        Ok(())
    }
}

fn row_to_domain(row: GovernanceCheckRunRow) -> StorageResult<GovernanceCheckRun> {
    let checks_duration_ms = u64::try_from(row.checks_duration_ms).map_err(|_| {
        StorageError::Database("governance check run has a negative duration".to_owned())
    })?;
    Ok(GovernanceCheckRun {
        id: record_uuid(row.id, "invalid governance check run id")?,
        check_id: parse_uuid(&row.check_id, "invalid governance check id")?,
        session_id: parse_uuid(&row.session_id, "invalid governance check session id")?,
        check_name: row.check_name,
        check_kind: row.check_kind,
        descriptor_hash: row.descriptor_hash,
        result_status: row.result_status,
        checks_duration_ms,
        evidence_artifact_id: row.evidence_artifact_id,
        evidence_artifact_content_hash: row.evidence_artifact_content_hash,
        created_at: row.created_at.into_inner(),
        updated_at: row.updated_at.into_inner(),
    })
}

fn record_uuid(record: RecordId, label: &'static str) -> StorageResult<uuid::Uuid> {
    match record.key {
        RecordIdKey::String(value) => parse_uuid(&value, label),
        _ => Err(StorageError::Database(label.to_owned())),
    }
}

fn parse_uuid(value: &str, label: &'static str) -> StorageResult<uuid::Uuid> {
    uuid::Uuid::parse_str(value).map_err(|_| StorageError::Database(label.to_owned()))
}
