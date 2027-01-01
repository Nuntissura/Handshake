use surrealdb::types::{Datetime, RecordId, RecordIdKey, SurrealValue};

use super::SurrealStorage;
use crate::storage::{AiJobMcpFields, AiJobMcpUpdate, StorageError, StorageResult};

const AI_JOB_MCP_FIELDS: &str = "ai_job_mcp_fields";

#[derive(SurrealValue)]
struct McpUpdateBindings {
    job: RecordId,
    mcp_record: RecordId,
    mcp_server_id: Option<String>,
    mcp_call_id: Option<String>,
    mcp_progress_token: Option<String>,
    now: Datetime,
}

#[derive(SurrealValue)]
struct McpFieldsRow {
    mcp_server_id: Option<String>,
    mcp_call_id: Option<String>,
    mcp_progress_token: Option<String>,
}

#[derive(SurrealValue)]
struct McpReadBindings {
    job: RecordId,
    mcp_record: RecordId,
}

#[derive(SurrealValue)]
struct TokenBinding {
    progress_token: String,
}

#[derive(SurrealValue)]
struct JobReferenceRow {
    job_id: RecordId,
}

pub(crate) async fn update_ai_job_mcp_fields(
    storage: &SurrealStorage,
    job_id: uuid::Uuid,
    update: AiJobMcpUpdate,
) -> StorageResult<()> {
    let mcp_progress_token = update.mcp_progress_token.clone();
    let bindings = McpUpdateBindings {
        job: RecordId::new("ai_jobs", job_id.to_string()),
        mcp_record: RecordId::new(AI_JOB_MCP_FIELDS, job_id.to_string()),
        mcp_server_id: update.mcp_server_id,
        mcp_call_id: update.mcp_call_id,
        mcp_progress_token: update.mcp_progress_token,
        now: Datetime::from(chrono::Utc::now()),
    };
    let result = storage
        .with_data_operation(move |database| {
            Box::pin(async move {
                database
                    .query_values_at::<surrealdb::types::Value, _>(
                        "BEGIN TRANSACTION; \
                         IF !record::exists($job) { THROW 'HSK-AI-JOB-MISSING'; }; \
                         UPSERT $mcp_record SET job_id = $job, \
                           mcp_server_id = $mcp_server_id ?? mcp_server_id, \
                           mcp_call_id = $mcp_call_id ?? mcp_call_id, \
                           mcp_progress_token = $mcp_progress_token ?? mcp_progress_token \
                           RETURN AFTER; \
                         UPDATE $job SET updated_at = $now; \
                         COMMIT TRANSACTION;",
                        bindings,
                        2,
                    )
                    .await
            })
        })
        .await;

    match result {
        Ok(rows) if rows.len() == 1 => Ok(()),
        Ok(_) => Err(StorageError::Database(
            "AI job MCP upsert returned no row".to_owned(),
        )),
        Err(error) => {
            let message = error.to_string();
            if message.contains("HSK-AI-JOB-MISSING") || message.contains("record::exists") {
                return Err(StorageError::NotFound("ai_job"));
            }
            if let Some(progress_token) = mcp_progress_token {
                if matches!(
                    find_ai_job_id_by_mcp_progress_token(storage, &progress_token).await?,
                    Some(existing_job_id) if existing_job_id != job_id
                ) {
                    return Err(StorageError::Conflict("mcp_progress_token already mapped"));
                }
                // Preserve the conflict classification even if the unique
                // winner is deleted between the failed write and the re-read.
                if message.contains("idx_ai_job_mcp_fields_progress_token")
                    || (message.contains("already contains")
                        && message.contains("mcp_progress_token"))
                {
                    return Err(StorageError::Conflict("mcp_progress_token already mapped"));
                }
            }
            Err(StorageError::from(error))
        }
    }
}

pub(crate) async fn get_ai_job_mcp_fields(
    storage: &SurrealStorage,
    job_id: uuid::Uuid,
) -> StorageResult<AiJobMcpFields> {
    // Preserve the existing contract atomically: an existing job without an
    // MCP sidecar yields defaults, while a missing job is an explicit NotFound.
    let result = storage
        .with_data_operation(move |database| {
            Box::pin(async move {
                database
                    .query_values_at::<McpFieldsRow, _>(
                        "BEGIN TRANSACTION; \
                         IF !record::exists($job) { THROW 'HSK-AI-JOB-MISSING'; }; \
                         SELECT mcp_server_id, mcp_call_id, mcp_progress_token \
                           FROM $mcp_record; \
                         COMMIT TRANSACTION;",
                        McpReadBindings {
                            job: RecordId::new("ai_jobs", job_id.to_string()),
                            mcp_record: RecordId::new(AI_JOB_MCP_FIELDS, job_id.to_string()),
                        },
                        2,
                    )
                    .await
            })
        })
        .await;
    let rows = match result {
        Ok(rows) => rows,
        Err(error) if error.to_string().contains("HSK-AI-JOB-MISSING") => {
            return Err(StorageError::NotFound("ai_job"));
        }
        Err(error) => return Err(StorageError::from(error)),
    };
    let row = rows.into_iter().next();
    Ok(row
        .map(|row| AiJobMcpFields {
            mcp_server_id: row.mcp_server_id,
            mcp_call_id: row.mcp_call_id,
            mcp_progress_token: row.mcp_progress_token,
        })
        .unwrap_or_default())
}

pub(crate) async fn find_ai_job_id_by_mcp_progress_token(
    storage: &SurrealStorage,
    progress_token: &str,
) -> StorageResult<Option<uuid::Uuid>> {
    let row: Option<JobReferenceRow> = storage
        .with_data_operation({
            let progress_token = progress_token.to_owned();
            move |database| {
                Box::pin(async move {
                    database
                        .query_first(
                            "SELECT job_id FROM ai_job_mcp_fields \
                             WHERE mcp_progress_token = $progress_token LIMIT 1;",
                            TokenBinding { progress_token },
                        )
                        .await
                })
            }
        })
        .await
        .map_err(StorageError::from)?;
    row.map(|row| match row.job_id.key {
        RecordIdKey::String(value) => uuid::Uuid::parse_str(&value)
            .map_err(|_| StorageError::Validation("invalid job_id uuid")),
        _ => Err(StorageError::Validation("invalid job_id uuid")),
    })
    .transpose()
}
