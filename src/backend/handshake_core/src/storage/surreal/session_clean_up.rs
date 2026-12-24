//! The reads and the one write statement of the clean-up after a crash. `swarm_orchestration::model_lane::session_clean_up`
//! decides what is written; the rules of the purpose `lane_cleanup` in `model_lane_schema.surql` prove it again.

use surrealdb::types::SurrealValue;

use super::model_lane::{stable_record_id, ModelLaneRecordKind, ModelLaneScope};
use super::retry::{classify_surreal_storage_error, RetryClass};
use super::{current_record_user_scope, SurrealStorage, SurrealStorageError};

/// How many rows [`rows_of_earlier_logins`] returns at most.
pub(crate) const ROWS_PER_PAGE: usize = 64;

/// A stored lane or clean-up receipt.
#[derive(Clone, Debug, SurrealValue)]
pub(crate) struct EarlierRow {
    pub(crate) record_kind: String,
    pub(crate) aggregate_id: String,
    pub(crate) run_id: String,
    pub(crate) idempotency_key: String,
    pub(crate) record_json: String,
    pub(crate) event_id: String,
    pub(crate) event_seq: i64,
    pub(crate) event_stream_version: i64,
    pub(crate) transaction_seq: i64,
    pub(crate) authenticated_session_id: String,
    /// The last event names the right under which it was written. For a receipt this means a consent revocation.
    pub(crate) names_a_right: bool,
}

#[derive(Debug, SurrealValue)]
struct EarlierRowsBindings {
    owner_account_id: String,
    actor_principal_id: String,
    acting_session_id: String,
    access_space_id: String,
    workspace_id: String,
    after: i64,
    row_limit: i64,
}

#[derive(Debug, SurrealValue)]
struct EarlierRowBindings {
    record_id: String,
}

const ROWS_OF_EARLIER_LOGINS: &str = "\
SELECT record_kind, aggregate_id, run_id, idempotency_key, record_json, event_id, event_seq, event_stream_version, \
    transaction_seq, authenticated_session_id, event_ledger_event_id.authority_session_id != NONE AS names_a_right \
FROM model_lane_authority \
WHERE record_kind IN ['lane', 'session_cleanup_receipt'] \
    AND owner_account_id = $owner_account_id AND actor_principal_id = $actor_principal_id \
    AND access_space_id = $access_space_id AND workspace_id = $workspace_id \
    AND authenticated_session_id != $acting_session_id AND event_seq > $after \
ORDER BY event_seq ASC LIMIT $row_limit;";

const ROW_OF_AN_EARLIER_LOGIN: &str = "\
SELECT record_kind, aggregate_id, run_id, idempotency_key, record_json, event_id, event_seq, event_stream_version, \
    transaction_seq, authenticated_session_id, event_ledger_event_id.authority_session_id != NONE AS names_a_right \
FROM type::record('model_lane_authority', $record_id);";

/// These reads need the rights of the program. A login would get no rows and no error, and that would look like "nothing
/// is open".
fn refuse_signed_in_reader() -> Result<(), SurrealStorageError> {
    if current_record_user_scope().is_some() {
        return Err(SurrealStorageError::InvalidModelLaneRecord {
            reason: "the clean-up after a crash reads as the program and not inside a login",
        });
    }
    Ok(())
}

/// The next lanes and clean-up receipts, after the event sequence `after`, that the other logins of the person of
/// `acting` stored in the same workspace. The caller checks first that `acting` has a live right there.
pub(crate) async fn rows_of_earlier_logins(
    storage: &SurrealStorage,
    acting: &ModelLaneScope,
    after: i64,
) -> Result<Vec<EarlierRow>, SurrealStorageError> {
    refuse_signed_in_reader()?;
    let bindings = EarlierRowsBindings {
        owner_account_id: acting.owner_account_id.clone(),
        actor_principal_id: acting.actor_principal_id.clone(),
        acting_session_id: acting.authenticated_session_id.clone(),
        access_space_id: acting.access_space_id.clone(),
        workspace_id: acting.workspace_id.clone(),
        after,
        row_limit: ROWS_PER_PAGE as i64,
    };
    storage
        .with_data_operation(|database| {
            Box::pin(async move { database.query_values::<EarlierRow, _>(ROWS_OF_EARLIER_LOGINS, bindings).await })
        })
        .await
}

/// The lane or receipt `aggregate_id` as it is stored now.
pub(crate) async fn row_of_an_earlier_login(
    storage: &SurrealStorage,
    kind: ModelLaneRecordKind,
    aggregate_id: &str,
    scope: &ModelLaneScope,
) -> Result<Option<EarlierRow>, SurrealStorageError> {
    row_with_key(storage, record_key(kind, aggregate_id, scope)).await
}

/// The same by the key of its row, for a caller that does not know which login stored it.
pub(crate) async fn row_with_key(
    storage: &SurrealStorage,
    record_id: String,
) -> Result<Option<EarlierRow>, SurrealStorageError> {
    refuse_signed_in_reader()?;
    let bindings = EarlierRowBindings { record_id };
    let rows = storage
        .with_data_operation(|database| {
            Box::pin(async move { database.query_values::<EarlierRow, _>(ROW_OF_AN_EARLIER_LOGIN, bindings).await })
        })
        .await?;
    Ok(rows.into_iter().next())
}

pub(crate) fn record_key(kind: ModelLaneRecordKind, aggregate_id: &str, scope: &ModelLaneScope) -> String {
    stable_record_id(kind.as_str(), aggregate_id, scope)
}

/// What the rules will ask about a STOP and about the program that owned the process.
#[derive(Clone, Debug, SurrealValue)]
pub(crate) struct StopFacts {
    pub(crate) owner_seen_dead: bool,
    /// The stored reason, or `other` when it is no known word.
    pub(crate) stop_word: String,
}

#[derive(Debug, SurrealValue)]
struct StopFactsBindings {
    owner: String,
    stop_reason: Option<String>,
}

const STOP_FACTS: &str = "\
RETURN { owner_seen_dead: record::exists(type::record('wp012_runtime_instance_seen_dead', $owner)), \
    stop_word: fn::wp012_cleanup_stop_word($stop_reason) };";

pub(crate) async fn stop_facts(
    storage: &SurrealStorage,
    owner: uuid::Uuid,
    stop_reason: Option<String>,
) -> Result<StopFacts, SurrealStorageError> {
    refuse_signed_in_reader()?;
    let bindings = StopFactsBindings { owner: owner.to_string(), stop_reason };
    storage
        .with_data_operation(|database| {
            Box::pin(async move { database.query_first::<StopFacts, _>(STOP_FACTS, bindings).await })
        })
        .await?
        .ok_or(SurrealStorageError::InvalidModelLaneRecord { reason: "the facts of a STOP returned no row" })
}

/// One row that the clean-up writes, with its event in the ledger. The rules read `record_id`, `event_id`,
/// `record_json`, `expected_event_stream_version` and `cleanup_lane` under exactly these names.
#[derive(Clone, Debug, SurrealValue)]
pub(crate) struct CleanUpWrite {
    pub(crate) record_id: String,
    pub(crate) event_id: String,
    pub(crate) record_kind: String,
    pub(crate) aggregate_id: String,
    pub(crate) run_id: String,
    /// `None` for a receipt: its stream is its run.
    pub(crate) event_ledger_stream_id: Option<String>,
    /// 0 for a row that is not stored yet.
    pub(crate) expected_event_stream_version: i64,
    pub(crate) record_json: String,
    pub(crate) event_payload_json: String,
    pub(crate) event_payload_hash: String,
    /// Those of a lane stay as they are.
    pub(crate) search_terms: Vec<String>,
    /// The record key of the lane whose end the receipt takes over in the same transaction.
    pub(crate) cleanup_lane: Option<String>,
    pub(crate) owner_account_id: String,
    pub(crate) actor_principal_id: String,
    pub(crate) authenticated_session_id: String,
    pub(crate) access_space_id: String,
    pub(crate) workspace_id: String,
}

const CHANGED: &str = "HSK-CLEANUP-CHANGED";

/// The event names none of the five `authority_*` fields, because the earlier login allowed nothing.
/// A write that a rule refuses returns an empty list and no error, so the last statement reads the row again.
const WRITE_ROW: &str = "\
LET $target = type::record('model_lane_authority', $record_id);\
LET $current = (SELECT * FROM ONLY $target);\
IF ($current.event_stream_version ?? 0) != $expected_event_stream_version OR ($current != NONE AND $current.record_json = NONE) { THROW 'HSK-CLEANUP-CHANGED'; };\
LET $ledger = CREATE type::record('kernel_event_ledger', $event_id) CONTENT { event_id: $event_id, event_version: 'kernel_event_v1', kernel_task_run_id: $run_id, session_run_id: $event_ledger_stream_id ?? $run_id, aggregate_type: $record_kind, aggregate_id: $aggregate_id, idempotency_key: $event_id, event_type: IF $current = NONE { 'MODEL_LANE_AUTHORITY_RECORDED' } ELSE { 'MODEL_LANE_AUTHORITY_REPLACED' }, actor_kind: 'principal', actor_id: $actor_principal_id, causation_id: $current.event_id, correlation_id: NONE, payload_hash: $event_payload_hash, source_component: 'model_lane', payload: { record_kind: $record_kind, run_id: $run_id, event_stream_version: $expected_event_stream_version + 1, event_payload_json: $event_payload_json }, wsids: [$workspace_id], owner_account_id: $owner_account_id, actor_principal_id: $actor_principal_id, authenticated_session_id: $authenticated_session_id, access_space_id: $access_space_id, workspace_id: $workspace_id };\
IF array::len($ledger) != 1 { THROW 'HSK-CLEANUP-REFUSED'; };\
LET $seq = $ledger[0].event_sequence;\
IF $current = NONE {\
  CREATE $target CONTENT { record_kind: $record_kind, aggregate_id: $aggregate_id, run_id: $run_id, idempotency_key: string::concat('session-cleanup:', $aggregate_id), record_json: $record_json, search_terms: $search_terms, event_id: $event_id, event_ledger_event_id: type::record('kernel_event_ledger', $event_id), event_seq: $seq, event_stream_version: 1, transaction_seq: $seq, owner_account_id: $owner_account_id, actor_principal_id: $actor_principal_id, authenticated_session_id: $authenticated_session_id, access_space_id: $access_space_id, workspace_id: $workspace_id };\
} ELSE IF $record_kind = 'lane' {\
  UPDATE $target SET record_json = $record_json, event_id = $event_id, event_ledger_event_id = type::record('kernel_event_ledger', $event_id), event_seq = $seq, event_stream_version += 1, transaction_seq = $seq;\
} ELSE {\
  UPDATE $target SET record_json = $record_json, search_terms = $search_terms, event_id = $event_id, event_ledger_event_id = type::record('kernel_event_ledger', $event_id), event_seq = $seq, event_stream_version += 1, transaction_seq = $seq;\
};\
SELECT VALUE event_id FROM $target WHERE event_id = $event_id AND record_json = $record_json;";
const READ_BACK: usize = 7;

#[derive(Debug)]
pub(crate) enum CleanUpWriteError {
    /// Somebody else changed a row first, or the acting login cannot read it. Nothing was written.
    Changed,
    /// The rules of the database refused a write. Nothing was written.
    Refused,
    Storage(SurrealStorageError),
}

impl From<SurrealStorageError> for CleanUpWriteError {
    fn from(error: SurrealStorageError) -> Self {
        if !matches!(classify_surreal_storage_error(&error), RetryClass::Terminal)
            || error.to_string().contains(CHANGED)
        {
            return Self::Changed;
        }
        match error {
            SurrealStorageError::Database(_) => Self::Refused,
            other => Self::Storage(other),
        }
    }
}

/// Writes all rows in one transaction of the current login, or none. Each has its own bindings, because the rules read
/// them for one row at a time.
pub(crate) async fn write_clean_up(
    storage: &SurrealStorage,
    writes: Vec<CleanUpWrite>,
) -> Result<(), CleanUpWriteError> {
    storage
        .with_authenticated_transaction(uuid::Uuid::now_v7(), move |transaction| {
            Box::pin(async move {
                for write in writes {
                    let event_id = write.event_id.clone();
                    let stored = transaction.query_values_at::<String, _>(WRITE_ROW, write, READ_BACK).await?;
                    if stored != [event_id] {
                        return Err(CleanUpWriteError::Refused);
                    }
                }
                Ok(())
            })
        })
        .await
}
