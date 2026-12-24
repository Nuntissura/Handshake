use std::collections::BTreeMap;

use chrono::{DateTime, Utc};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use surrealdb::types::{RecordId, SurrealValue};

use crate::{
    kernel::{
        KernelActor, KernelEventType, NewKernelEvent,
    },
    model_runtime::{
        artifact_locator_for_sha256, ensure_runtime_binding_matches, ensure_selection_matches,
        parse_provider, parse_runtime_binding, parse_runtime_role, provider_token,
        require_active_registration, runtime_binding_token, validate_rebind_request,
        validate_role_bound_registration_set, validate_selection, validate_selection_set,
        BaseModelTag, ExplicitModelRuntimeRebind, ModelCapabilities, ModelId, ModelRegistration,
        ModelRegistryLifecycleState, ModelRegistryPersistenceError, ModelRuntimeRole,
        ModelRuntimeSelection, ModelRuntimeSelectionPurpose, OperatorId,
        PersistedActiveModelSelection, PersistedModelRegistration, RoleBoundModelRegistration,
        MODEL_REGISTRY_INPUT_TEXT_BYTE_CAP, MODEL_REGISTRY_ROW_CAP,
        MODEL_RUNTIME_ACTIVE_SELECTION_EVENT_SCHEMA_ID, MODEL_RUNTIME_ACTIVE_SELECTION_SCHEMA_ID,
        MODEL_RUNTIME_CAPABILITIES_SCHEMA_ID, MODEL_RUNTIME_REGISTRY_SCHEMA_ID,
        MODEL_RUNTIME_SELECTION_EVENT_SCHEMA_ID,
    },
    swarm_orchestration::resource_scope::ExactResourceScopeAttribution,
};

use super::{SurrealStorage, SurrealStorageError};

const SCHEMA: &str = include_str!("model_registry_schema.surql");

#[cfg(test)]
mod tests {
    use surrealdb::{engine::local::Mem, types::Value, Surreal};

    use super::SCHEMA;

    #[tokio::test]
    async fn model_registry_optional_info_preserves_none_null_and_equality() {
        let start = SCHEMA
            .find("DEFINE FUNCTION OVERWRITE fn::wp012_model_registry_optional(")
            .expect("production optional-value function");
        let definition = &SCHEMA[start..];
        let end = definition.find("\n};").expect("function terminator") + "\n};".len();
        let client = Surreal::new::<Mem>(()).await.expect("open isolated Mem store");
        client
            .use_ns("optional_info")
            .use_db("optional_info")
            .await
            .expect("select Mem context");
        client
            .query(&definition[..end])
            .await
            .expect("install production function")
            .check()
            .expect("production function definition succeeds");

        let mut response = client
            .query("INFO FOR DB STRUCTURE;")
            .await
            .expect("read actual structured database INFO")
            .check()
            .expect("stored function survives INFO decoding");
        let info: Value = response.take(0).expect("decode structured database INFO");
        let Value::Object(info) = info else {
            panic!("database INFO must be an object");
        };
        let Some(Value::Array(functions)) = info.get("functions") else {
            panic!("structured INFO must contain the installed function");
        };
        assert_eq!(functions.len(), 1);

        for (actual, expected, matches) in [
            ("NONE", "NONE", true),
            ("NULL", "NONE", true),
            ("0", "NONE", false),
            ("false", "NONE", false),
            ("''", "NONE", false),
            ("NULL", "NULL", true),
            ("NONE", "NULL", false),
            ("1", "1", true),
            ("2", "1", false),
            ("'1'", "1", false),
            ("'same'", "'same'", true),
            ("'other'", "'same'", false),
            ("true", "true", true),
            ("false", "true", false),
            ("[1, 2]", "[1, 2]", true),
            ("[2, 1]", "[1, 2]", false),
            ("{ key: 'value' }", "{ key: 'value' }", true),
            ("{ key: 'other' }", "{ key: 'value' }", false),
            ("model_runtime_registry:one", "model_runtime_registry:one", true),
            ("model_runtime_registry:two", "model_runtime_registry:one", false),
            ("'alpha'", "/alp.*/", true),
            ("'beta'", "/alp.*/", false),
        ] {
            let mut response = client
                .query(format!(
                    "RETURN fn::wp012_model_registry_optional({actual}, {expected});"
                ))
                .await
                .expect("evaluate production optional-value function")
                .check()
                .expect("optional-value evaluation succeeds");
            let observed: Value = response.take(0).expect("decode function result");
            assert_eq!(observed, Value::Bool(matches), "actual={actual}, expected={expected}");
        }
    }

    /// PT-ARRAYLEN-2 (MT-172, MT-173): SurrealDB 3.2.0 evaluates a branch block whose only expression is a
    /// SELECT to NONE for no rows, to the bare row object for exactly one row, and to an array only for two
    /// or more, so the read query's `array::len($receipts)` failed whenever a registration row existed
    /// (one row, one receipt). The production read query now binds the subquery with an inner LET: with one
    /// stored row and its one receipt it returns exactly that row. The pre-fix text, rebuilt below from the
    /// production text, fails on this engine, which ties the test to the bug.
    #[tokio::test]
    async fn read_registration_query_returns_the_stored_row_through_its_receipt_branches() {
        use super::{ExactScopeBindings, ReadRegistrationBindings, READ_REGISTRATION_QUERY};
        use surrealdb::types::{RecordId, SurrealValue};

        let client = Surreal::new::<Mem>(()).await.expect("open isolated Mem store");
        client.use_ns("read_registration").use_db("read_registration").await.expect("select Mem context");
        client
            .query(
                "CREATE kernel_event_ledger:ev1 SET event_id = 'ev1', event_type = 'MODEL_RUNTIME_SELECTION_RECORDED',
                    aggregate_type = 'model_runtime_registry', aggregate_id = 'row1',
                    payload = { mutation_fingerprint: 'mf', selection_revision: 1 },
                    owner_account_id = 'owner', actor_principal_id = 'actor',
                    authenticated_session_id = 'session', access_space_id = 'space', workspace_id = 'ws';
                 CREATE model_runtime_registry:row1 SET registry_row_id = 'row1', artifact_sha256 = 'aa',
                    lifecycle_state = 'active', selection_revision = 1,
                    selection_created_event_id = kernel_event_ledger:ev1,
                    selection_updated_event_id = kernel_event_ledger:ev1,
                    mutation_fingerprint = 'mf', latest_mutation_fingerprint = 'mf',
                    current_selection_fingerprint = 'cf',
                    owner_account_id = 'owner', actor_principal_id = 'actor',
                    authenticated_session_id = 'session', access_space_id = 'space',
                    workspace_id = workspaces:ws;",
            )
            .await
            .expect("seed the registry row and its receipt")
            .check()
            .expect("seed statements succeed");
        let bindings = || {
            ReadRegistrationBindings {
                scope: ExactScopeBindings {
                    owner_account_id: "owner".to_owned(),
                    actor_principal_id: "actor".to_owned(),
                    authenticated_session_id: "session".to_owned(),
                    access_space_id: "space".to_owned(),
                    workspace_id: RecordId::new("workspaces", "ws"),
                },
                artifact_sha256: "aa".to_owned(),
            }
            .into_value()
        };

        let mut response = client
            .query(READ_REGISTRATION_QUERY)
            .bind(bindings())
            .await
            .expect("run the production read query")
            .check()
            .expect("the production read query succeeds when a row exists");
        // Statement 12 is the query's `RETURN $rows` (see `load_by_artifact_sha256`).
        let rows: Value = response.take(12).expect("decode the returned rows");
        let Value::Array(rows) = rows else {
            panic!("the read query must return an array, got {rows:?}");
        };
        assert_eq!(rows.len(), 1, "the stored registration row is returned");

        // The pre-fix text: the subqueries as the lone expression of their branch blocks.
        let unfixed = READ_REGISTRATION_QUERY
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
            .replace("LET $hsk_rows = (", "(")
            .replace("LIMIT 2); $hsk_rows }", "LIMIT 2) }");
        assert!(!unfixed.contains("$hsk_rows"), "the pre-fix rebuild removed the inner LET");
        let outcome = client.query(unfixed).bind(bindings()).await.expect("send the pre-fix query").check();
        assert!(outcome.is_err(), "the pre-fix form no longer fails on this engine: the inner LET may be retired");
    }
}

#[derive(Clone)]
pub struct SurrealModelRegistryStore {
    storage: SurrealStorage,
    #[cfg(feature = "test-utils")]
    precommit_failure_for_tests: bool,
    #[cfg(feature = "test-utils")]
    active_selection_audit_fault: std::sync::Arc<std::sync::Mutex<Option<String>>>,
    #[cfg(feature = "test-utils")]
    lifecycle_fixture_identity: std::sync::Arc<()>,
    #[cfg(feature = "test-utils")]
    lifecycle_counterfactuals: std::sync::Arc<std::sync::Mutex<Vec<RegistrationLifecycleCounterfactual>>>,
}

#[cfg(feature = "test-utils")]
#[derive(Clone)]
struct RegistrationLifecycleCounterfactual {
    owner: std::sync::Arc<()>,
    scope: ExactResourceScopeAttribution,
    artifact_sha256: [u8; 32],
    selected: PersistedModelRegistration,
    state: ModelRegistryLifecycleState,
}
#[derive(Debug, SurrealValue)]
struct ExactScopeBindings {
    owner_account_id: String,
    actor_principal_id: String,
    authenticated_session_id: String,
    access_space_id: String,
    workspace_id: RecordId,
}

#[derive(Clone, Debug, SurrealValue)]
struct KernelReceiptWrite {
    event_id: String,
    event_version: String,
    kernel_task_run_id: String,
    session_run_id: String,
    aggregate_type: String,
    aggregate_id: String,
    idempotency_key: String,
    event_type: String,
    actor_kind: String,
    actor_id: String,
    causation_id: Option<String>,
    correlation_id: Option<String>,
    payload_hash: String,
    source_component: String,
    payload: Value,
    owner_account_id: String,
    actor_principal_id: String,
    authenticated_session_id: String,
    access_space_id: String,
    workspace_id: String,
    wsids: Vec<String>,
    authority_resource_id: Option<RecordId>,
    authority_session_id: Option<RecordId>,
    authority_capability_id: Option<String>,
    authority_action: Option<String>,
    created_at: DateTime<Utc>,
}

#[derive(Clone, Debug, SurrealValue)]
struct RegistrationContent {
    registry_row_id: String,
    schema_id: String,
    owner_account_id: String,
    actor_principal_id: String,
    authenticated_session_id: String,
    access_space_id: String,
    workspace_id: RecordId,
    artifact_sha256: String,
    artifact_locator: String,
    last_observed_runtime_model_id: String,
    runtime_binding: String,
    runtime_role: String,
    capabilities_schema_id: String,
    capabilities: Value,
    provider: String,
    base_model_tag: String,
    last_observed_by: String,
    embedding_space_id: Option<String>,
    embedding_dimension: Option<i64>,
    lifecycle_state: String,
    selection_revision: i64,
    selection_event_id: RecordId,
    selection_created_event_id: RecordId,
    selection_updated_event_id: RecordId,
    current_selection_fingerprint: String,
    latest_mutation_fingerprint: String,
    mutation_fingerprint: String,
    last_rebind_request_fingerprint: Option<String>,
    registered_at_utc: DateTime<Utc>,
    selection_created_at_utc: DateTime<Utc>,
    selection_updated_at_utc: DateTime<Utc>,
    last_observed_at_utc: DateTime<Utc>,
}

#[derive(Clone, Debug, SurrealValue)]
struct BootMutation {
    record: RecordId,
    content: RegistrationContent,
    event: KernelReceiptWrite,
}

#[derive(Debug, SurrealValue)]
struct BootSetBindings {
    initial_only: bool,
    rows: Vec<BootMutation>,
    scope: ExactScopeBindings,
    artifact_sha256: Vec<String>,
}

#[derive(Clone, Debug, SurrealValue)]
struct StoredRegistration {
    registry_row_id: String,
    schema_id: String,
    artifact_sha256: String,
    artifact_locator: String,
    last_observed_runtime_model_id: String,
    runtime_binding: String,
    runtime_role: String,
    capabilities_schema_id: String,
    capabilities: Value,
    provider: String,
    base_model_tag: String,
    last_observed_by: String,
    lifecycle_state: String,
    selection_revision: i64,
    selection_created_event_id: String,
    selection_updated_event_id: String,
    selection_created_at_utc: DateTime<Utc>,
    selection_updated_at_utc: DateTime<Utc>,
    last_observed_at_utc: DateTime<Utc>,
    mutation_fingerprint: String,
    current_selection_fingerprint: String,
    latest_mutation_fingerprint: String,
    last_rebind_request_fingerprint: Option<String>,
}

#[derive(Debug, SurrealValue)]
struct ReadRegistrationBindings {
    scope: ExactScopeBindings,
    artifact_sha256: String,
}

#[derive(Debug, SurrealValue)]
struct ReadSetBindings {
    scope: ExactScopeBindings,
    artifact_sha256: Vec<String>,
}

#[derive(Debug, SurrealValue)]
struct RebindBindings {
    scope: ExactScopeBindings,
    artifact_sha256: String,
    expected_revision: i64,
    runtime_binding: String,
    runtime_role: String,
    capabilities: Value,
    provider: String,
    current_selection_fingerprint: String,
    request_fingerprint: String,
    event: KernelReceiptWrite,
}

#[derive(Clone, Debug, SurrealValue)]
struct ActiveSelectionContent {
    selection_id: String,
    schema_id: String,
    owner_account_id: String,
    actor_principal_id: String,
    authenticated_session_id: String,
    access_space_id: String,
    workspace_id: RecordId,
    purpose: String,
    runtime_role: String,
    artifact_sha256: String,
    lifecycle_state: String,
    selection_revision: i64,
    selection_created_event_id: RecordId,
    selection_updated_event_id: RecordId,
    latest_mutation_fingerprint: String,
    last_request_fingerprint: Option<String>,
    selection_created_at_utc: DateTime<Utc>,
    selection_updated_at_utc: DateTime<Utc>,
}

#[derive(Clone, Debug, SurrealValue)]
struct ActiveDefaultMutation {
    record: RecordId,
    content: ActiveSelectionContent,
    event: KernelReceiptWrite,
}

#[derive(Debug, SurrealValue)]
struct ActiveDefaultsBindings {
    rows: Vec<ActiveDefaultMutation>,
    scope: ExactScopeBindings,
    purposes: Vec<String>,
}

#[derive(Clone, Debug, SurrealValue)]
struct StoredActiveSelection {
    purpose: String,
    runtime_role: String,
    artifact_sha256: String,
    lifecycle_state: String,
    selection_revision: i64,
    selection_created_event_id: String,
    selection_updated_event_id: String,
    selection_created_at_utc: DateTime<Utc>,
    selection_updated_at_utc: DateTime<Utc>,
    latest_mutation_fingerprint: String,
    last_request_fingerprint: Option<String>,
}

#[derive(Debug, SurrealValue)]
struct ActiveReadBindings {
    scope: ExactScopeBindings,
}

#[derive(Debug, SurrealValue)]
struct PriorSelectionBindings {
    scope: ExactScopeBindings,
    purpose: String,
    runtime_role: String,
}

#[derive(Clone, Debug, SurrealValue)]
struct PriorActiveSelection {
    selection_id: String,
    artifact_sha256: String,
}

#[derive(Debug, SurrealValue)]
struct ActiveSelectBindings {
    scope: ExactScopeBindings,
    purpose: String,
    runtime_role: String,
    target_artifact_sha256: String,
    expected_revision: i64,
    request_fingerprint: String,
    event: KernelReceiptWrite,
}

#[cfg(feature = "test-utils")]
#[derive(Debug, SurrealValue)]
struct TestArtifactBindings {
    scope: ExactScopeBindings,
    artifact_sha256: String,
}

#[cfg(feature = "test-utils")]
#[derive(Debug, SurrealValue)]
struct TestOrphanReceiptBindings {
    event: KernelReceiptWrite,
}

/// The reads of this file name their keys by a LET. The engine uses an index for a literal, a parameter or such
/// a name, not for `$scope.x`, `$rows[0].x` or `$event.x`; without it a login pays the select rule of the
/// table for every scanned row.
const READ_REGISTRATION_QUERY: &str = r#"
BEGIN TRANSACTION;
LET $scope_owner_account_id = $scope.owner_account_id;
LET $scope_actor_principal_id = $scope.actor_principal_id;
LET $scope_authenticated_session_id = $scope.authenticated_session_id;
LET $scope_access_space_id = $scope.access_space_id;
LET $scope_workspace_id = $scope.workspace_id;
LET $rows = (SELECT registry_row_id, schema_id, artifact_sha256, artifact_locator,
    last_observed_runtime_model_id, runtime_binding, runtime_role,
    capabilities_schema_id, capabilities, provider, base_model_tag,
    last_observed_by, lifecycle_state, selection_revision,
    record::id(selection_created_event_id) AS selection_created_event_id,
    record::id(selection_updated_event_id) AS selection_updated_event_id,
    selection_created_at_utc, selection_updated_at_utc,
    last_observed_at_utc, mutation_fingerprint, current_selection_fingerprint,
    latest_mutation_fingerprint, last_rebind_request_fingerprint
FROM model_runtime_registry
WHERE owner_account_id = $scope_owner_account_id
  AND actor_principal_id = $scope_actor_principal_id
  AND authenticated_session_id = $scope_authenticated_session_id
  AND access_space_id = $scope_access_space_id
  AND workspace_id = $scope_workspace_id
  AND artifact_sha256 = $artifact_sha256
LIMIT 2);
LET $latest_event_id = $rows[0].selection_updated_event_id;
LET $created_event_id = $rows[0].selection_created_event_id;
LET $receipts = IF array::len($rows) = 1 {
    LET $hsk_rows = (SELECT event_id FROM kernel_event_ledger
     WHERE event_id = $latest_event_id
       AND aggregate_type = 'model_runtime_registry'
       AND aggregate_id = $rows[0].registry_row_id
       AND payload.mutation_fingerprint = $rows[0].latest_mutation_fingerprint
       AND payload.selection_revision = $rows[0].selection_revision
       AND owner_account_id = $scope.owner_account_id
       AND actor_principal_id = $scope.actor_principal_id
       AND authenticated_session_id = $scope.authenticated_session_id
       AND access_space_id = $scope.access_space_id
       AND workspace_id = record::id($scope.workspace_id)
     LIMIT 2);
    $hsk_rows
} ELSE { [] };
LET $created_receipts = IF array::len($rows) = 1 {
    LET $hsk_rows = (SELECT event_id FROM kernel_event_ledger
     WHERE event_id = $created_event_id
       AND event_type = 'MODEL_RUNTIME_SELECTION_RECORDED'
       AND aggregate_type = 'model_runtime_registry'
       AND aggregate_id = $rows[0].registry_row_id
       AND payload.mutation_fingerprint = $rows[0].mutation_fingerprint
       AND payload.selection_revision = 1
       AND owner_account_id = $scope.owner_account_id
       AND actor_principal_id = $scope.actor_principal_id
       AND authenticated_session_id = $scope.authenticated_session_id
       AND access_space_id = $scope.access_space_id
       AND workspace_id = record::id($scope.workspace_id)
     LIMIT 2);
    $hsk_rows
} ELSE { [] };
IF array::len($rows) > 1 OR array::len($receipts) > 1
   OR array::len($created_receipts) > 1 {
    THROW 'model registry exact-scope identity or receipt is ambiguous';
} ELSE IF array::len($rows) = 1
   AND (array::len($receipts) != 1 OR array::len($created_receipts) != 1) {
    THROW 'model registry mutation exists without canonical latest receipt';
};
RETURN $rows;
COMMIT TRANSACTION;
"#;

const READ_REGISTRATION_SET_QUERY: &str = r#"
BEGIN TRANSACTION;
LET $scope_owner_account_id = $scope.owner_account_id;
LET $scope_actor_principal_id = $scope.actor_principal_id;
LET $scope_authenticated_session_id = $scope.authenticated_session_id;
LET $scope_access_space_id = $scope.access_space_id;
LET $scope_workspace_id = $scope.workspace_id;
LET $rows = (SELECT registry_row_id, schema_id, artifact_sha256, artifact_locator,
    last_observed_runtime_model_id, runtime_binding, runtime_role,
    capabilities_schema_id, capabilities, provider, base_model_tag,
    last_observed_by, lifecycle_state, selection_revision,
    record::id(selection_created_event_id) AS selection_created_event_id,
    record::id(selection_updated_event_id) AS selection_updated_event_id,
    selection_created_at_utc, selection_updated_at_utc,
    last_observed_at_utc, mutation_fingerprint, current_selection_fingerprint,
    latest_mutation_fingerprint, last_rebind_request_fingerprint
FROM model_runtime_registry
WHERE owner_account_id = $scope_owner_account_id
  AND actor_principal_id = $scope_actor_principal_id
  AND authenticated_session_id = $scope_authenticated_session_id
  AND access_space_id = $scope_access_space_id
  AND workspace_id = $scope_workspace_id
  AND artifact_sha256 IN $artifact_sha256
ORDER BY artifact_sha256 ASC
LIMIT 4097);
IF array::len($rows) > 4096 {
    THROW 'model registry exact-scope enumeration exceeds bounded row cap';
};
FOR $row IN $rows {
    LET $latest_event_id = $row.selection_updated_event_id;
    LET $receipts = (SELECT event_id FROM kernel_event_ledger
     WHERE event_id = $latest_event_id
       AND aggregate_type = 'model_runtime_registry'
       AND aggregate_id = $row.registry_row_id
       AND payload.mutation_fingerprint = $row.latest_mutation_fingerprint
       AND payload.selection_revision = $row.selection_revision
       AND owner_account_id = $scope.owner_account_id
       AND actor_principal_id = $scope.actor_principal_id
       AND authenticated_session_id = $scope.authenticated_session_id
       AND access_space_id = $scope.access_space_id
       AND workspace_id = record::id($scope.workspace_id)
     LIMIT 2);
    LET $created_event_id = $row.selection_created_event_id;
    LET $created_receipts = (SELECT event_id FROM kernel_event_ledger
     WHERE event_id = $created_event_id
       AND event_type = 'MODEL_RUNTIME_SELECTION_RECORDED'
       AND aggregate_type = 'model_runtime_registry'
       AND aggregate_id = $row.registry_row_id
       AND payload.mutation_fingerprint = $row.mutation_fingerprint
       AND payload.selection_revision = 1
       AND owner_account_id = $scope.owner_account_id
       AND actor_principal_id = $scope.actor_principal_id
       AND authenticated_session_id = $scope.authenticated_session_id
       AND access_space_id = $scope.access_space_id
       AND workspace_id = record::id($scope.workspace_id)
     LIMIT 2);
    IF array::len($receipts) != 1 OR array::len($created_receipts) != 1 {
        THROW 'model registry set contains missing or ambiguous receipt evidence';
    };
};
RETURN $rows;
COMMIT TRANSACTION;
"#;

const PERSIST_BOOT_SET_QUERY: &str = r#"
BEGIN TRANSACTION;
FOR $item IN $rows {
    LET $item_owner_account_id = $item.content.owner_account_id;
    LET $item_actor_principal_id = $item.content.actor_principal_id;
    LET $item_authenticated_session_id = $item.content.authenticated_session_id;
    LET $item_access_space_id = $item.content.access_space_id;
    LET $item_workspace_id = $item.content.workspace_id;
    LET $item_artifact_sha256 = $item.content.artifact_sha256;
    LET $existing = (SELECT id, registry_row_id, lifecycle_state,
        mutation_fingerprint, current_selection_fingerprint, latest_mutation_fingerprint,
        selection_revision,
        record::id(selection_created_event_id) AS selection_created_event_id,
        record::id(selection_updated_event_id) AS selection_updated_event_id
    FROM model_runtime_registry
    WHERE owner_account_id = $item_owner_account_id
      AND actor_principal_id = $item_actor_principal_id
      AND authenticated_session_id = $item_authenticated_session_id
      AND access_space_id = $item_access_space_id
      AND workspace_id = $item_workspace_id
      AND artifact_sha256 = $item_artifact_sha256
    LIMIT 2);
    LET $latest_receipt = IF array::len($existing) = 1 {
        LET $latest_event_id = $existing[0].selection_updated_event_id;
        LET $hsk_rows = (SELECT event_id FROM kernel_event_ledger
         WHERE event_id = $latest_event_id
           AND aggregate_type = 'model_runtime_registry'
           AND aggregate_id = $existing[0].registry_row_id
           AND payload.mutation_fingerprint = $existing[0].latest_mutation_fingerprint
           AND payload.selection_revision = $existing[0].selection_revision
           AND owner_account_id = $item.content.owner_account_id
           AND actor_principal_id = $item.content.actor_principal_id
           AND authenticated_session_id = $item.content.authenticated_session_id
           AND access_space_id = $item.content.access_space_id
           AND workspace_id = record::id($item.content.workspace_id)
         LIMIT 2);
        $hsk_rows
    } ELSE { [] };
    LET $created_receipt = IF array::len($existing) = 1 {
        LET $created_event_id = $existing[0].selection_created_event_id;
        LET $hsk_rows = (SELECT event_id FROM kernel_event_ledger
         WHERE event_id = $created_event_id
           AND event_type = 'MODEL_RUNTIME_SELECTION_RECORDED'
           AND aggregate_type = 'model_runtime_registry'
           AND aggregate_id = $existing[0].registry_row_id
           AND payload.mutation_fingerprint = $existing[0].mutation_fingerprint
           AND payload.selection_revision = 1
           AND owner_account_id = $item.content.owner_account_id
           AND actor_principal_id = $item.content.actor_principal_id
           AND authenticated_session_id = $item.content.authenticated_session_id
           AND access_space_id = $item.content.access_space_id
           AND workspace_id = record::id($item.content.workspace_id)
         LIMIT 2);
        $hsk_rows
    } ELSE { [] };
    LET $receipt_key = $item.event.idempotency_key;
    LET $event_existing = (SELECT event_id FROM kernel_event_ledger
     WHERE idempotency_key = $receipt_key LIMIT 2);
    IF array::len($existing) > 1 OR array::len($latest_receipt) > 1
       OR array::len($created_receipt) > 1
       OR array::len($event_existing) > 1 {
        THROW 'model registry boot-set identity or receipt is ambiguous';
    } ELSE IF array::len($existing) = 1 {
        IF $existing[0].lifecycle_state != 'active' {
            THROW 'model registry boot-set selected stale or revoked authority';
        } ELSE IF $existing[0].current_selection_fingerprint != $item.content.current_selection_fingerprint {
            THROW 'model registry boot-set immutable selection conflict';
        } ELSE IF array::len($latest_receipt) != 1
           OR array::len($created_receipt) != 1 {
            THROW 'model registry boot-set mutation exists without canonical receipt';
        };
        IF !$initial_only {
        UPDATE $existing[0].id SET
            last_observed_runtime_model_id = $item.content.last_observed_runtime_model_id,
            base_model_tag = $item.content.base_model_tag,
            last_observed_by = $item.content.last_observed_by,
            last_observed_at_utc = $item.content.last_observed_at_utc;
        };
    } ELSE {
        IF array::len($event_existing) != 0 {
            THROW 'model registry boot receipt exists without its mutation';
        };
        CREATE type::record('kernel_event_ledger', $item.event.event_id) CONTENT $item.event;
        CREATE $item.record CONTENT $item.content;
    };
};
LET $scope_owner_account_id = $scope.owner_account_id;
LET $scope_actor_principal_id = $scope.actor_principal_id;
LET $scope_authenticated_session_id = $scope.authenticated_session_id;
LET $scope_access_space_id = $scope.access_space_id;
LET $scope_workspace_id = $scope.workspace_id;
RETURN SELECT registry_row_id, schema_id, artifact_sha256, artifact_locator,
    last_observed_runtime_model_id, runtime_binding, runtime_role,
    capabilities_schema_id, capabilities, provider, base_model_tag,
    last_observed_by, lifecycle_state, selection_revision,
    record::id(selection_created_event_id) AS selection_created_event_id,
    record::id(selection_updated_event_id) AS selection_updated_event_id,
    selection_created_at_utc, selection_updated_at_utc,
    last_observed_at_utc, mutation_fingerprint, current_selection_fingerprint,
    latest_mutation_fingerprint, last_rebind_request_fingerprint
FROM model_runtime_registry
WHERE owner_account_id = $scope_owner_account_id
  AND actor_principal_id = $scope_actor_principal_id
  AND authenticated_session_id = $scope_authenticated_session_id
  AND access_space_id = $scope_access_space_id
  AND workspace_id = $scope_workspace_id
  AND artifact_sha256 IN $artifact_sha256
ORDER BY artifact_sha256 ASC;
COMMIT TRANSACTION;
"#;

#[cfg(feature = "test-utils")]
static PERSIST_BOOT_SET_PRECOMMIT_FAILURE_QUERY: std::sync::LazyLock<String> =
    std::sync::LazyLock::new(|| {
        PERSIST_BOOT_SET_QUERY
            .replacen("RETURN SELECT registry_row_id", "SELECT registry_row_id", 1)
            .replace("COMMIT TRANSACTION;", "SLEEP 1500ms;\nTHROW 'MT014_FORCED_PRECOMMIT_REGISTRY_FAILURE after registry/audit DML and read-back 1500 ms';\nCOMMIT TRANSACTION;")
    });

const REBIND_SELECTION_QUERY: &str = r#"
BEGIN TRANSACTION;
LET $scope_owner_account_id = $scope.owner_account_id;
LET $scope_actor_principal_id = $scope.actor_principal_id;
LET $scope_authenticated_session_id = $scope.authenticated_session_id;
LET $scope_access_space_id = $scope.access_space_id;
LET $scope_workspace_id = $scope.workspace_id;
LET $rows = (SELECT id, registry_row_id, lifecycle_state, runtime_role,
    selection_revision, current_selection_fingerprint,
    latest_mutation_fingerprint, last_rebind_request_fingerprint,
    record::id(selection_updated_event_id) AS selection_updated_event_id
FROM model_runtime_registry
WHERE owner_account_id = $scope_owner_account_id
  AND actor_principal_id = $scope_actor_principal_id
  AND authenticated_session_id = $scope_authenticated_session_id
  AND access_space_id = $scope_access_space_id
  AND workspace_id = $scope_workspace_id
  AND artifact_sha256 = $artifact_sha256
LIMIT 2);
LET $latest_receipt = IF array::len($rows) = 1 {
    LET $latest_event_id = $rows[0].selection_updated_event_id;
    LET $hsk_rows = (SELECT event_id FROM kernel_event_ledger
     WHERE event_id = $latest_event_id
       AND aggregate_type = 'model_runtime_registry'
       AND aggregate_id = $rows[0].registry_row_id
       AND payload.mutation_fingerprint = $rows[0].latest_mutation_fingerprint
       AND payload.selection_revision = $rows[0].selection_revision
       AND owner_account_id = $scope.owner_account_id
       AND actor_principal_id = $scope.actor_principal_id
       AND authenticated_session_id = $scope.authenticated_session_id
       AND access_space_id = $scope.access_space_id
       AND workspace_id = record::id($scope.workspace_id)
     LIMIT 2);
    $hsk_rows
} ELSE { [] };
LET $request_receipt = {
    LET $receipt_key = $event.idempotency_key;
    LET $hsk_rows = (SELECT event_id FROM kernel_event_ledger
     WHERE idempotency_key = $receipt_key LIMIT 2);
    $hsk_rows
};
IF array::len($rows) > 1 OR array::len($latest_receipt) > 1
   OR array::len($request_receipt) > 1 {
    THROW 'model registry rebind identity or receipt is ambiguous';
} ELSE IF array::len($rows) = 0 {
    THROW 'model registry rebind selection is absent';
} ELSE IF array::len($latest_receipt) != 1 {
    THROW 'model registry rebind source lacks canonical receipt';
} ELSE IF $rows[0].last_rebind_request_fingerprint = $request_fingerprint
   AND $rows[0].selection_revision = $expected_revision + 1
   AND $rows[0].current_selection_fingerprint = $current_selection_fingerprint {
    IF array::len($request_receipt) != 1
       OR $request_receipt[0].event_id != $rows[0].selection_updated_event_id {
        THROW 'model registry identical rebind retry has orphan or mismatched receipt';
    };
    RETURN SELECT registry_row_id, schema_id, artifact_sha256, artifact_locator,
        last_observed_runtime_model_id, runtime_binding, runtime_role,
        capabilities_schema_id, capabilities, provider, base_model_tag,
        last_observed_by, lifecycle_state, selection_revision,
        record::id(selection_created_event_id) AS selection_created_event_id,
        record::id(selection_updated_event_id) AS selection_updated_event_id,
        selection_created_at_utc, selection_updated_at_utc,
        last_observed_at_utc, mutation_fingerprint, current_selection_fingerprint,
        latest_mutation_fingerprint, last_rebind_request_fingerprint
    FROM $rows[0].id;
} ELSE {
    IF array::len($request_receipt) != 0 {
        THROW 'model registry rebind receipt exists without matching mutation';
    } ELSE IF $rows[0].lifecycle_state != 'active' {
        THROW 'model registry rebind denied stale or revoked selection';
    } ELSE IF $rows[0].runtime_role != $runtime_role {
        THROW 'model registry rebind cannot change runtime role';
    } ELSE IF $rows[0].selection_revision != $expected_revision {
        THROW 'model registry rebind revision mismatch';
    } ELSE IF $rows[0].current_selection_fingerprint = $current_selection_fingerprint {
        THROW 'model registry rebind target is unchanged';
    };
    CREATE type::record('kernel_event_ledger', $event.event_id) CONTENT $event;
    UPDATE $rows[0].id SET
        runtime_binding = $runtime_binding,
        capabilities = $capabilities,
        provider = $provider,
        selection_revision = $expected_revision + 1,
        selection_updated_event_id = type::record('kernel_event_ledger', $event.event_id),
        selection_updated_at_utc = $event.created_at,
        current_selection_fingerprint = $current_selection_fingerprint,
        latest_mutation_fingerprint = $request_fingerprint,
        last_rebind_request_fingerprint = $request_fingerprint;
    RETURN SELECT registry_row_id, schema_id, artifact_sha256, artifact_locator,
        last_observed_runtime_model_id, runtime_binding, runtime_role,
        capabilities_schema_id, capabilities, provider, base_model_tag,
        last_observed_by, lifecycle_state, selection_revision,
        record::id(selection_created_event_id) AS selection_created_event_id,
        record::id(selection_updated_event_id) AS selection_updated_event_id,
        selection_created_at_utc, selection_updated_at_utc,
        last_observed_at_utc, mutation_fingerprint, current_selection_fingerprint,
        latest_mutation_fingerprint, last_rebind_request_fingerprint
    FROM $rows[0].id;
};
COMMIT TRANSACTION;
"#;

const ACTIVE_SELECTION_READ_QUERY: &str = r#"
BEGIN TRANSACTION;
LET $scope_owner_account_id = $scope.owner_account_id;
LET $scope_actor_principal_id = $scope.actor_principal_id;
LET $scope_authenticated_session_id = $scope.authenticated_session_id;
LET $scope_access_space_id = $scope.access_space_id;
LET $scope_workspace_id = $scope.workspace_id;
LET $rows = (SELECT purpose, runtime_role, artifact_sha256, lifecycle_state,
    selection_revision,
    record::id(selection_created_event_id) AS selection_created_event_id,
    record::id(selection_updated_event_id) AS selection_updated_event_id,
    selection_created_at_utc, selection_updated_at_utc,
    latest_mutation_fingerprint, last_request_fingerprint
FROM model_runtime_active_selection
WHERE owner_account_id = $scope_owner_account_id
  AND actor_principal_id = $scope_actor_principal_id
  AND authenticated_session_id = $scope_authenticated_session_id
  AND access_space_id = $scope_access_space_id
  AND workspace_id = $scope_workspace_id
ORDER BY purpose ASC
LIMIT 3);
IF array::len($rows) > 2 {
    THROW 'model registry active selection authority has too many purposes';
};
FOR $row IN $rows {
    LET $latest_event_id = $row.selection_updated_event_id;
    LET $receipt = (SELECT event_id FROM kernel_event_ledger
     WHERE event_id = $latest_event_id
       AND aggregate_type = 'model_runtime_active_selection'
       AND aggregate_id = $row.purpose
       AND payload.mutation_fingerprint = $row.latest_mutation_fingerprint
       AND payload.selection_revision = $row.selection_revision
       AND owner_account_id = $scope.owner_account_id
       AND actor_principal_id = $scope.actor_principal_id
       AND authenticated_session_id = $scope.authenticated_session_id
       AND access_space_id = $scope.access_space_id
       AND workspace_id = record::id($scope.workspace_id)
     LIMIT 2);
    LET $created_event_id = $row.selection_created_event_id;
    LET $created_receipt = (SELECT event_id FROM kernel_event_ledger
     WHERE event_id = $created_event_id
       AND event_type = 'MODEL_RUNTIME_SELECTION_RECORDED'
       AND aggregate_type = 'model_runtime_active_selection'
       AND aggregate_id = $row.purpose
       AND payload.purpose = $row.purpose
       AND payload.runtime_role = $row.runtime_role
       AND payload.selection_revision = 1
       AND owner_account_id = $scope.owner_account_id
       AND actor_principal_id = $scope.actor_principal_id
       AND authenticated_session_id = $scope.authenticated_session_id
       AND access_space_id = $scope.access_space_id
       AND workspace_id = record::id($scope.workspace_id)
     LIMIT 2);
    LET $row_artifact_sha256 = $row.artifact_sha256;
    LET $selected = (SELECT runtime_role, lifecycle_state FROM model_runtime_registry
     WHERE owner_account_id = $scope_owner_account_id
       AND actor_principal_id = $scope_actor_principal_id
       AND authenticated_session_id = $scope_authenticated_session_id
       AND access_space_id = $scope_access_space_id
       AND workspace_id = $scope_workspace_id
       AND artifact_sha256 = $row_artifact_sha256
     LIMIT 2);
    IF array::len($receipt) != 1 OR array::len($created_receipt) != 1
       OR array::len($selected) != 1
       OR $selected[0].lifecycle_state != 'active'
       OR $selected[0].runtime_role != $row.runtime_role {
        THROW 'model registry active selection lacks canonical active role-bound authority';
    };
};
RETURN $rows;
COMMIT TRANSACTION;
"#;

/// The newest choice of an earlier login of the same account, principal, access space and workspace. It is
/// offered only while the present login has no row for the purpose and has the chosen model registered.
///
/// A choice is a row that `select_active_model` changed, so its revision is above 1. A start writes revision 1,
/// for its own candidate and for a carried-over choice, and that never counts: a login that had to start without
/// the chosen model does not replace the choice. The row of the choice stays stored, so later logins still find it.
const PRIOR_ACTIVE_SELECTION_QUERY: &str = r#"
BEGIN TRANSACTION;
LET $scope_owner_account_id = $scope.owner_account_id;
LET $scope_actor_principal_id = $scope.actor_principal_id;
LET $scope_authenticated_session_id = $scope.authenticated_session_id;
LET $scope_access_space_id = $scope.access_space_id;
LET $scope_workspace_id = $scope.workspace_id;
LET $own = (SELECT id FROM model_runtime_active_selection
WHERE owner_account_id = $scope_owner_account_id
  AND actor_principal_id = $scope_actor_principal_id
  AND authenticated_session_id = $scope_authenticated_session_id
  AND access_space_id = $scope_access_space_id
  AND workspace_id = $scope_workspace_id
  AND purpose = $purpose
LIMIT 1);
LET $prior = (SELECT id, selection_id, artifact_sha256, selection_updated_at_utc
FROM model_runtime_active_selection
WHERE owner_account_id = $scope_owner_account_id
  AND actor_principal_id = $scope_actor_principal_id
  AND authenticated_session_id != $scope_authenticated_session_id
  AND access_space_id = $scope_access_space_id
  AND workspace_id = $scope_workspace_id
  AND purpose = $purpose
  AND runtime_role = $runtime_role
  AND lifecycle_state = 'active'
  AND selection_revision > 1
ORDER BY selection_updated_at_utc DESC, id DESC
LIMIT 1);
LET $prior_artifact_sha256 = $prior[0].artifact_sha256;
LET $registered = (SELECT id FROM model_runtime_registry
WHERE owner_account_id = $scope_owner_account_id
  AND actor_principal_id = $scope_actor_principal_id
  AND authenticated_session_id = $scope_authenticated_session_id
  AND access_space_id = $scope_access_space_id
  AND workspace_id = $scope_workspace_id
  AND artifact_sha256 = $prior_artifact_sha256
  AND runtime_role = $runtime_role
  AND lifecycle_state = 'active'
LIMIT 2);
RETURN IF array::len($own) = 0 AND array::len($prior) = 1 AND array::len($registered) = 1 {
    [{ selection_id: $prior[0].selection_id, artifact_sha256: $prior[0].artifact_sha256 }]
} ELSE { [] };
COMMIT TRANSACTION;
"#;

const ENSURE_ACTIVE_DEFAULTS_QUERY: &str = r#"
BEGIN TRANSACTION;
FOR $item IN $rows {
    LET $item_owner_account_id = $item.content.owner_account_id;
    LET $item_actor_principal_id = $item.content.actor_principal_id;
    LET $item_authenticated_session_id = $item.content.authenticated_session_id;
    LET $item_access_space_id = $item.content.access_space_id;
    LET $item_workspace_id = $item.content.workspace_id;
    LET $item_artifact_sha256 = $item.content.artifact_sha256;
    LET $item_purpose = $item.content.purpose;
    LET $candidate = (SELECT runtime_role, lifecycle_state FROM model_runtime_registry
     WHERE owner_account_id = $item_owner_account_id
       AND actor_principal_id = $item_actor_principal_id
       AND authenticated_session_id = $item_authenticated_session_id
       AND access_space_id = $item_access_space_id
       AND workspace_id = $item_workspace_id
       AND artifact_sha256 = $item_artifact_sha256
     LIMIT 2);
    LET $existing = (SELECT id, purpose, artifact_sha256, runtime_role,
        lifecycle_state, selection_revision, latest_mutation_fingerprint,
        record::id(selection_created_event_id) AS selection_created_event_id,
        record::id(selection_updated_event_id) AS selection_updated_event_id
     FROM model_runtime_active_selection
     WHERE owner_account_id = $item_owner_account_id
       AND actor_principal_id = $item_actor_principal_id
       AND authenticated_session_id = $item_authenticated_session_id
       AND access_space_id = $item_access_space_id
       AND workspace_id = $item_workspace_id
       AND purpose = $item_purpose
     LIMIT 2);
    LET $selected = IF array::len($existing) = 1 {
        LET $existing_artifact_sha256 = $existing[0].artifact_sha256;
        LET $hsk_rows = (SELECT runtime_role, lifecycle_state FROM model_runtime_registry
         WHERE owner_account_id = $item_owner_account_id
           AND actor_principal_id = $item_actor_principal_id
           AND authenticated_session_id = $item_authenticated_session_id
           AND access_space_id = $item_access_space_id
           AND workspace_id = $item_workspace_id
           AND artifact_sha256 = $existing_artifact_sha256
         LIMIT 2);
        $hsk_rows
    } ELSE { [] };
    LET $existing_receipt = IF array::len($existing) = 1 {
        LET $latest_event_id = $existing[0].selection_updated_event_id;
        LET $hsk_rows = (SELECT event_id FROM kernel_event_ledger
         WHERE event_id = $latest_event_id
           AND aggregate_type = 'model_runtime_active_selection'
           AND aggregate_id = $existing[0].purpose
           AND payload.mutation_fingerprint = $existing[0].latest_mutation_fingerprint
           AND payload.selection_revision = $existing[0].selection_revision
           AND owner_account_id = $item.content.owner_account_id
           AND actor_principal_id = $item.content.actor_principal_id
           AND authenticated_session_id = $item.content.authenticated_session_id
           AND access_space_id = $item.content.access_space_id
           AND workspace_id = record::id($item.content.workspace_id)
         LIMIT 2);
        $hsk_rows
    } ELSE { [] };
    LET $created_receipt = IF array::len($existing) = 1 {
        LET $created_event_id = $existing[0].selection_created_event_id;
        LET $hsk_rows = (SELECT event_id FROM kernel_event_ledger
         WHERE event_id = $created_event_id
           AND event_type = 'MODEL_RUNTIME_SELECTION_RECORDED'
           AND aggregate_type = 'model_runtime_active_selection'
           AND aggregate_id = $existing[0].purpose
           AND payload.purpose = $existing[0].purpose
           AND payload.runtime_role = $existing[0].runtime_role
           AND payload.selection_revision = 1
           AND owner_account_id = $item.content.owner_account_id
           AND actor_principal_id = $item.content.actor_principal_id
           AND authenticated_session_id = $item.content.authenticated_session_id
           AND access_space_id = $item.content.access_space_id
           AND workspace_id = record::id($item.content.workspace_id)
         LIMIT 2);
        $hsk_rows
    } ELSE { [] };
    LET $receipt_key = $item.event.idempotency_key;
    LET $event_existing = (SELECT event_id FROM kernel_event_ledger
     WHERE idempotency_key = $receipt_key LIMIT 2);
    IF array::len($candidate) != 1 OR $candidate[0].lifecycle_state != 'active'
       OR $candidate[0].runtime_role != $item.content.runtime_role {
        THROW 'model registry active default candidate is absent, inactive, or role-incompatible';
    } ELSE IF array::len($existing) > 1 OR array::len($existing_receipt) > 1
       OR array::len($created_receipt) > 1
       OR array::len($event_existing) > 1 {
        THROW 'model registry active default identity or receipt is ambiguous';
    } ELSE IF array::len($existing) = 1 {
        IF $existing[0].lifecycle_state != 'active'
           OR $existing[0].runtime_role != $item.content.runtime_role
           OR array::len($selected) != 1
           OR $selected[0].lifecycle_state != 'active'
           OR $selected[0].runtime_role != $item.content.runtime_role
           OR array::len($existing_receipt) != 1
           OR array::len($created_receipt) != 1 {
            THROW 'model registry active default is inactive, role-invalid, or unaudited';
        };
    } ELSE {
        IF array::len($event_existing) != 0 {
            THROW 'model registry active-default receipt exists without mutation';
        };
        CREATE type::record('kernel_event_ledger', $item.event.event_id) CONTENT $item.event;
        CREATE $item.record CONTENT $item.content;
    };
};
LET $scope_owner_account_id = $scope.owner_account_id;
LET $scope_actor_principal_id = $scope.actor_principal_id;
LET $scope_authenticated_session_id = $scope.authenticated_session_id;
LET $scope_access_space_id = $scope.access_space_id;
LET $scope_workspace_id = $scope.workspace_id;
RETURN SELECT purpose, runtime_role, artifact_sha256, lifecycle_state,
    selection_revision,
    record::id(selection_created_event_id) AS selection_created_event_id,
    record::id(selection_updated_event_id) AS selection_updated_event_id,
    selection_created_at_utc, selection_updated_at_utc,
    latest_mutation_fingerprint, last_request_fingerprint
FROM model_runtime_active_selection
WHERE owner_account_id = $scope_owner_account_id
  AND actor_principal_id = $scope_actor_principal_id
  AND authenticated_session_id = $scope_authenticated_session_id
  AND access_space_id = $scope_access_space_id
  AND workspace_id = $scope_workspace_id
  AND purpose IN $purposes
ORDER BY purpose ASC;
COMMIT TRANSACTION;
"#;

macro_rules! select_active_model_query {
    ($audit_append:literal) => {
        concat!(r#"
BEGIN TRANSACTION;
LET $scope_owner_account_id = $scope.owner_account_id;
LET $scope_actor_principal_id = $scope.actor_principal_id;
LET $scope_authenticated_session_id = $scope.authenticated_session_id;
LET $scope_access_space_id = $scope.access_space_id;
LET $scope_workspace_id = $scope.workspace_id;
LET $target = (SELECT runtime_role, lifecycle_state FROM model_runtime_registry
 WHERE owner_account_id = $scope_owner_account_id
   AND actor_principal_id = $scope_actor_principal_id
   AND authenticated_session_id = $scope_authenticated_session_id
   AND access_space_id = $scope_access_space_id
   AND workspace_id = $scope_workspace_id
   AND artifact_sha256 = $target_artifact_sha256
 LIMIT 2);
LET $rows = (SELECT id, purpose, runtime_role, artifact_sha256,
    lifecycle_state, selection_revision, latest_mutation_fingerprint,
    last_request_fingerprint,
    record::id(selection_updated_event_id) AS selection_updated_event_id
 FROM model_runtime_active_selection
 WHERE owner_account_id = $scope_owner_account_id
   AND actor_principal_id = $scope_actor_principal_id
   AND authenticated_session_id = $scope_authenticated_session_id
   AND access_space_id = $scope_access_space_id
   AND workspace_id = $scope_workspace_id
   AND purpose = $purpose
 LIMIT 2);
LET $latest_receipt = IF array::len($rows) = 1 {
    LET $latest_event_id = $rows[0].selection_updated_event_id;
    LET $hsk_rows = (SELECT event_id FROM kernel_event_ledger
     WHERE event_id = $latest_event_id
       AND aggregate_type = 'model_runtime_active_selection'
       AND aggregate_id = $rows[0].purpose
       AND payload.mutation_fingerprint = $rows[0].latest_mutation_fingerprint
       AND payload.selection_revision = $rows[0].selection_revision
       AND owner_account_id = $scope.owner_account_id
       AND actor_principal_id = $scope.actor_principal_id
       AND authenticated_session_id = $scope.authenticated_session_id
       AND access_space_id = $scope.access_space_id
       AND workspace_id = record::id($scope.workspace_id)
     LIMIT 2);
    $hsk_rows
} ELSE { [] };
LET $request_receipt = {
    LET $receipt_key = $event.idempotency_key;
    LET $hsk_rows = (SELECT event_id FROM kernel_event_ledger
     WHERE idempotency_key = $receipt_key LIMIT 2);
    $hsk_rows
};
IF array::len($target) != 1 OR $target[0].lifecycle_state != 'active'
   OR $target[0].runtime_role != $runtime_role {
    THROW 'model registry active selection target is absent, inactive, or role-incompatible';
} ELSE IF array::len($rows) != 1 OR array::len($latest_receipt) > 1
   OR array::len($request_receipt) > 1 {
    THROW 'model registry active selection identity or receipt is invalid';
} ELSE IF array::len($latest_receipt) != 1 {
    THROW 'model registry active selection source lacks canonical receipt';
} ELSE IF $rows[0].last_request_fingerprint = $request_fingerprint
   AND $rows[0].selection_revision = $expected_revision + 1
   AND $rows[0].artifact_sha256 = $target_artifact_sha256 {
    IF array::len($request_receipt) != 1
       OR $request_receipt[0].event_id != $rows[0].selection_updated_event_id {
        THROW 'model registry identical active-selection retry has mismatched receipt';
    };
    RETURN SELECT purpose, runtime_role, artifact_sha256, lifecycle_state,
        selection_revision,
        record::id(selection_created_event_id) AS selection_created_event_id,
        record::id(selection_updated_event_id) AS selection_updated_event_id,
        selection_created_at_utc, selection_updated_at_utc,
        latest_mutation_fingerprint, last_request_fingerprint
    FROM $rows[0].id;
} ELSE {
    IF array::len($request_receipt) != 0 {
        THROW 'model registry active-selection receipt exists without mutation';
    } ELSE IF $rows[0].lifecycle_state != 'active' {
        THROW 'model registry active selection is stale or revoked';
    } ELSE IF $rows[0].selection_revision != $expected_revision {
        THROW 'model registry active selection revision mismatch';
    } ELSE IF $rows[0].artifact_sha256 = $target_artifact_sha256 {
        THROW 'model registry active selection target is unchanged';
    };
    "#, $audit_append, r#"
    UPDATE $rows[0].id SET
        artifact_sha256 = $target_artifact_sha256,
        selection_revision = $expected_revision + 1,
        selection_updated_event_id = type::record('kernel_event_ledger', $event.event_id),
        selection_updated_at_utc = $event.created_at,
        latest_mutation_fingerprint = $request_fingerprint,
        last_request_fingerprint = $request_fingerprint;
    RETURN SELECT purpose, runtime_role, artifact_sha256, lifecycle_state,
        selection_revision,
        record::id(selection_created_event_id) AS selection_created_event_id,
        record::id(selection_updated_event_id) AS selection_updated_event_id,
        selection_created_at_utc, selection_updated_at_utc,
        latest_mutation_fingerprint, last_request_fingerprint
    FROM $rows[0].id;
};
COMMIT TRANSACTION;
"#)
    };
}

const SELECT_ACTIVE_MODEL_QUERY: &str = select_active_model_query!(
    "CREATE type::record('kernel_event_ledger', $event.event_id) CONTENT $event;"
);

#[cfg(feature = "test-utils")]
const SELECT_ACTIVE_MODEL_AUDIT_FAULT_QUERY: &str = select_active_model_query!(
    "THROW 'MODEL_SELECTION_FIXTURE_AUDIT_APPEND_FAILURE';"
);

const LIST_REGISTRATIONS_QUERY: &str = r#"
BEGIN TRANSACTION;
LET $rows = (SELECT registry_row_id, schema_id, artifact_sha256, artifact_locator,
    last_observed_runtime_model_id, runtime_binding, runtime_role,
    capabilities_schema_id, capabilities, provider, base_model_tag,
    last_observed_by, lifecycle_state, selection_revision,
    record::id(selection_created_event_id) AS selection_created_event_id,
    record::id(selection_updated_event_id) AS selection_updated_event_id,
    selection_created_at_utc, selection_updated_at_utc,
    last_observed_at_utc, mutation_fingerprint, current_selection_fingerprint,
    latest_mutation_fingerprint, last_rebind_request_fingerprint
FROM model_runtime_registry
WHERE owner_account_id = $owner_account_id
  AND actor_principal_id = $actor_principal_id
  AND authenticated_session_id = $authenticated_session_id
  AND access_space_id = $access_space_id
  AND workspace_id = $workspace_id
ORDER BY artifact_sha256 ASC
LIMIT 4097);
IF array::len($rows) > 4096 {
    THROW 'model registry exact-scope enumeration exceeds bounded row cap';
};
FOR $row IN $rows {
    LET $latest_event_id = $row.selection_updated_event_id;
    LET $receipt = (SELECT event_id FROM kernel_event_ledger
     WHERE event_id = $latest_event_id
       AND aggregate_type = 'model_runtime_registry'
       AND aggregate_id = $row.registry_row_id
       AND payload.mutation_fingerprint = $row.latest_mutation_fingerprint
       AND payload.selection_revision = $row.selection_revision
       AND owner_account_id = $owner_account_id
       AND actor_principal_id = $actor_principal_id
       AND authenticated_session_id = $authenticated_session_id
       AND access_space_id = $access_space_id
       AND workspace_id = record::id($workspace_id)
     LIMIT 2);
    LET $created_event_id = $row.selection_created_event_id;
    LET $created_receipt = (SELECT event_id FROM kernel_event_ledger
     WHERE event_id = $created_event_id
       AND event_type = 'MODEL_RUNTIME_SELECTION_RECORDED'
       AND aggregate_type = 'model_runtime_registry'
       AND aggregate_id = $row.registry_row_id
       AND payload.mutation_fingerprint = $row.mutation_fingerprint
       AND payload.selection_revision = 1
       AND owner_account_id = $owner_account_id
       AND actor_principal_id = $actor_principal_id
       AND authenticated_session_id = $authenticated_session_id
       AND access_space_id = $access_space_id
       AND workspace_id = record::id($workspace_id)
     LIMIT 2);
    IF array::len($receipt) != 1 OR array::len($created_receipt) != 1 {
        THROW 'model registry enumeration found missing or ambiguous receipt';
    };
};
RETURN $rows;
COMMIT TRANSACTION;
"#;

impl SurrealModelRegistryStore {
    pub fn new(storage: SurrealStorage) -> Self {
        Self {
            storage,
            #[cfg(feature = "test-utils")]
            precommit_failure_for_tests: false,
            #[cfg(feature = "test-utils")]
            active_selection_audit_fault: Default::default(),
            #[cfg(feature = "test-utils")]
            lifecycle_fixture_identity: Default::default(),
            #[cfg(feature = "test-utils")]
            lifecycle_counterfactuals: Default::default(),
        }
    }

    #[cfg(feature = "test-utils")]
    pub fn with_precommit_failure_for_tests(mut self) -> Self {
        self.precommit_failure_for_tests = true;
        self
    }

    #[cfg(feature = "test-utils")]
    pub(crate) fn arm_active_selection_audit_fault(
        &self,
        scope: &ExactResourceScopeAttribution,
        purpose: ModelRuntimeSelectionPurpose,
        target: [u8; 32],
        expected_revision: u64,
        actor: &KernelActor,
        reason: &str,
    ) -> Result<(), ModelRegistryPersistenceError> {
        let fingerprint = active_selection_request_fingerprint(
            scope, purpose, &target, expected_revision, actor, reason,
        )?;
        let mut pending = self.active_selection_audit_fault.lock().map_err(|_| {
            ModelRegistryPersistenceError::AuthorityUnavailable("fixture audit fault lock".into())
        })?;
        if pending.is_some() {
            return Err(ModelRegistryPersistenceError::AuthorityUnavailable(
                "fixture audit fault is already armed".into(),
            ));
        }
        *pending = Some(fingerprint);
        Ok(())
    }
    #[cfg(feature = "test-utils")]
    fn require_fixture_registration_active(
        &self, scope: &ExactResourceScopeAttribution, row: &PersistedModelRegistration,
    ) -> Result<(), ModelRegistryPersistenceError> {
        let entries = self.lifecycle_counterfactuals.lock().map_err(|_| {
            ModelRegistryPersistenceError::AuthorityUnavailable("lifecycle fixture lock poisoned".into())
        })?;
        if let Some(entry) = entries.iter().find(|entry| entry.scope == *scope && entry.artifact_sha256 == row.artifact_sha256) {
            let current = super::current_record_user_scope().ok_or_else(|| {
                ModelRegistryPersistenceError::AuthorityUnavailable("lifecycle consumption requires original issued scope".into())
            })?;
            use super::resource_authority::ResourceAction;
            if current.grant_id.is_none()
                || current.session_id != scope.authenticated_session_id.as_uuid().to_string()
                || current.workspace_id.as_deref() != Some(scope.workspace_id.as_str())
                || !((current.capability_id == "fs.read" && current.action == ResourceAction::Read)
                    || (current.capability_id == "fs.write" && matches!(current.action, ResourceAction::Create | ResourceAction::Update)))
            {
                return Err(ModelRegistryPersistenceError::AuthorityUnavailable("lifecycle consumption original scope mismatch".into()));
            }
            if !std::sync::Arc::ptr_eq(&entry.owner, &self.lifecycle_fixture_identity) || entry.selected != *row {
                return Err(ModelRegistryPersistenceError::AuthorityUnavailable("lifecycle counterfactual canonical snapshot changed".into()));
            }
            return Err(ModelRegistryPersistenceError::SelectionInactive {
                artifact_sha256: hex::encode(row.artifact_sha256), state: entry.state.as_str().into(),
            });
        }
        Ok(())
    }

    #[cfg(feature = "test-utils")]
    async fn check_fixture_lifecycle_before_mutation(
        &self, scope: &ExactResourceScopeAttribution, artifact_sha256: &[u8; 32],
    ) -> Result<(), ModelRegistryPersistenceError> {
        let present = self.lifecycle_counterfactuals.lock().map_err(|_| {
            ModelRegistryPersistenceError::AuthorityUnavailable("lifecycle fixture lock poisoned".into())
        })?.iter().any(|entry| entry.scope == *scope && entry.artifact_sha256 == *artifact_sha256);
        if present {
            let row = self.load_by_artifact_sha256(scope, artifact_sha256).await?
                .ok_or_else(|| ModelRegistryPersistenceError::AuthorityUnavailable("lifecycle counterfactual canonical row absent".into()))?;
            self.require_fixture_registration_active(scope, &row)?;
        }
        Ok(())
    }
    pub fn storage(&self) -> &SurrealStorage {
        &self.storage
    }

    pub async fn ensure_authority_available(
        &self,
        scope: &ExactResourceScopeAttribution,
    ) -> Result<(), ModelRegistryPersistenceError> {
        self.list_recoverable(scope).await.map(|_| ())
    }

    pub async fn recover_configured_selection_set(
        &self,
        scope: &ExactResourceScopeAttribution,
        configured: &[ModelRuntimeSelection],
    ) -> Result<Vec<Option<PersistedModelRegistration>>, ModelRegistryPersistenceError> {
        validate_selection_set(configured)?;
        let hashes = configured
            .iter()
            .map(|selection| hex::encode(selection.artifact_sha256))
            .collect::<Vec<_>>();
        let rows = self.read_registration_set(scope, hashes).await?;
        let by_hash = rows
            .into_iter()
            .map(|row| (row.artifact_sha256, row))
            .collect::<BTreeMap<_, _>>();
        configured
            .iter()
            .map(|selection| {
                let row = by_hash.get(&selection.artifact_sha256).cloned();
                if let Some(row) = &row {
                    #[cfg(feature = "test-utils")]
                    self.require_fixture_registration_active(scope, row)?;
                    ensure_selection_matches(row, selection)?;
                }
                Ok(row)
            })
            .collect()
    }

    pub async fn recover_configured_runtime_binding_set(
        &self,
        scope: &ExactResourceScopeAttribution,
        configured: &[ModelRuntimeSelection],
    ) -> Result<Vec<Option<PersistedModelRegistration>>, ModelRegistryPersistenceError> {
        validate_selection_set(configured)?;
        let hashes = configured
            .iter()
            .map(|selection| hex::encode(selection.artifact_sha256))
            .collect::<Vec<_>>();
        let rows = self.read_registration_set(scope, hashes).await?;
        let by_hash = rows
            .into_iter()
            .map(|row| (row.artifact_sha256, row))
            .collect::<BTreeMap<_, _>>();
        configured
            .iter()
            .map(|selection| {
                let row = by_hash.get(&selection.artifact_sha256).cloned();
                if let Some(row) = &row {
                    #[cfg(feature = "test-utils")]
                    self.require_fixture_registration_active(scope, row)?;
                    ensure_runtime_binding_matches(row, selection)?;
                }
                Ok(row)
            })
            .collect()
    }

    pub async fn recover_configured_selection(
        &self,
        scope: &ExactResourceScopeAttribution,
        configured: &ModelRuntimeSelection,
    ) -> Result<Option<PersistedModelRegistration>, ModelRegistryPersistenceError> {
        let mut rows = self
            .recover_configured_selection_set(scope, std::slice::from_ref(configured))
            .await?;
        Ok(rows.pop().expect("single selection preserves cardinality"))
    }

    pub async fn persist_boot_set_and_read_back(
        &self,
        scope: &ExactResourceScopeAttribution,
        registrations: &[ModelRegistration],
    ) -> Result<Vec<PersistedModelRegistration>, ModelRegistryPersistenceError> {
        let role_bound = registrations
            .iter()
            .cloned()
            .map(RoleBoundModelRegistration::completion)
            .collect::<Vec<_>>();
        self.persist_role_bound_boot_set_and_read_back(scope, &role_bound)
            .await
    }

    pub async fn persist_role_bound_boot_set_and_read_back(
        &self,
        scope: &ExactResourceScopeAttribution,
        registrations: &[RoleBoundModelRegistration],
    ) -> Result<Vec<PersistedModelRegistration>, ModelRegistryPersistenceError> {
        self.persist_role_bound_set(scope, registrations, false).await
    }

    pub(crate) async fn persist_initial_role_bound_set_and_read_back(
        &self,
        scope: &ExactResourceScopeAttribution,
        registrations: &[RoleBoundModelRegistration],
    ) -> Result<Vec<PersistedModelRegistration>, ModelRegistryPersistenceError> {
        self.persist_role_bound_set(scope, registrations, true).await
    }

    async fn persist_role_bound_set(
        &self,
        scope: &ExactResourceScopeAttribution,
        registrations: &[RoleBoundModelRegistration],
        initial_only: bool,
    ) -> Result<Vec<PersistedModelRegistration>, ModelRegistryPersistenceError> {
        let selections = validate_role_bound_registration_set(registrations)?;
        if registrations.is_empty() {
            return Ok(Vec::new());
        }
        #[cfg(feature = "test-utils")]
        for selection in &selections {
            self.check_fixture_lifecycle_before_mutation(scope, &selection.artifact_sha256).await?;
        }
        let mut rows = Vec::with_capacity(registrations.len());
        let mut hashes = Vec::with_capacity(registrations.len());
        for (role_bound, selection) in registrations.iter().zip(&selections) {
            let selection_fingerprint = selection_fingerprint(scope, selection)?;
            let registry_row_id = registry_row_id(scope, selection)?;
            let event = initial_registration_event(
                scope,
                &registry_row_id,
                role_bound,
                &selection_fingerprint,
            )?;
            let receipt = scoped_receipt_write(event, scope)?;
            let event_record = RecordId::new("kernel_event_ledger", receipt.event_id.clone());
            let (embedding_space_id, embedding_dimension) = embedding_identity(selection)?;
            let now = receipt.created_at.to_owned();
            let artifact_sha256 = hex::encode(selection.artifact_sha256);
            hashes.push(artifact_sha256.clone());
            rows.push(BootMutation {
                record: RecordId::new("model_runtime_registry", registry_row_id.clone()),
                content: RegistrationContent {
                    registry_row_id,
                    schema_id: MODEL_RUNTIME_REGISTRY_SCHEMA_ID.to_owned(),
                    owner_account_id: scope.owner_account_id.to_string(),
                    actor_principal_id: scope.actor_principal_id.to_string(),
                    authenticated_session_id: scope.authenticated_session_id.to_string(),
                    access_space_id: scope.access_space_id.to_string(),
                    workspace_id: workspace_record(scope),
                    artifact_sha256,
                    artifact_locator: artifact_locator_for_sha256(selection.artifact_sha256),
                    last_observed_runtime_model_id: role_bound.registration.model_id.to_string(),
                    runtime_binding: runtime_binding_token(selection.runtime_binding).to_owned(),
                    runtime_role: selection.runtime_role.as_str().to_owned(),
                    capabilities_schema_id: MODEL_RUNTIME_CAPABILITIES_SCHEMA_ID.to_owned(),
                    capabilities: serde_json::to_value(&selection.declared_capabilities)?,
                    provider: provider_token(selection.provider).to_owned(),
                    base_model_tag: role_bound.registration.base_model_tag.as_str().to_owned(),
                    last_observed_by: role_bound.registration.registered_by.as_str().to_owned(),
                    embedding_space_id,
                    embedding_dimension,
                    lifecycle_state: ModelRegistryLifecycleState::Active.as_str().to_owned(),
                    selection_revision: 1,
                    selection_event_id: event_record.clone(),
                    selection_created_event_id: event_record.clone(),
                    selection_updated_event_id: event_record,
                    current_selection_fingerprint: selection_fingerprint.clone(),
                    latest_mutation_fingerprint: selection_fingerprint.clone(),
                    mutation_fingerprint: selection_fingerprint,
                    last_rebind_request_fingerprint: None,
                    registered_at_utc: role_bound.registration.registered_at_utc.to_owned(),
                    selection_created_at_utc: now.to_owned(),
                    selection_updated_at_utc: now,
                    last_observed_at_utc: Utc::now(),
                },
                event: receipt,
            });
        }
        let scope_bindings = exact_scope_bindings(scope);
        let statement = PERSIST_BOOT_SET_QUERY;
        #[cfg(feature = "test-utils")]
        let statement = if self.precommit_failure_for_tests {
            PERSIST_BOOT_SET_PRECOMMIT_FAILURE_QUERY.as_str()
        } else { statement };
        let stored = self
            .storage
            .with_data_operation(|database| {
                Box::pin(async move {
                    database
                        .query_values_at::<StoredRegistration, _>(
                            statement,
                            BootSetBindings {
                                initial_only,
                                rows,
                                scope: scope_bindings,
                                artifact_sha256: hashes,
                            },
                            7,
                        )
                        .await
                })
            })
            .await
            .map_err(storage_error)?;
        if stored.len() != registrations.len() {
            return Err(ModelRegistryPersistenceError::AuthorityUnavailable(
                format!(
                    "boot-set readback returned {} rows for {} registrations",
                    stored.len(),
                    registrations.len()
                ),
            ));
        }
        let decoded = stored
            .into_iter()
            .map(|row| decode_registration(row, scope))
            .collect::<Result<Vec<_>, _>>()?;
        let by_hash = decoded
            .into_iter()
            .map(|row| (row.artifact_sha256, row))
            .collect::<BTreeMap<_, _>>();
        registrations
            .iter()
            .zip(&selections)
            .map(|(registration, selection)| {
                let row = by_hash
                    .get(&selection.artifact_sha256)
                    .cloned()
                    .ok_or_else(|| {
                        ModelRegistryPersistenceError::AuthorityUnavailable(format!(
                            "boot-set readback omitted artifact {}",
                            hex::encode(selection.artifact_sha256)
                        ))
                    })?;
                ensure_selection_matches(&row, selection)?;
                if row.last_observed_runtime_model_id != registration.registration.model_id
                    || row.base_model_tag != registration.registration.base_model_tag
                    || row.last_observed_by != registration.registration.registered_by
                {
                    return Err(ModelRegistryPersistenceError::ObservationMismatch(format!(
                        "artifact {} observation readback differs from the current boot",
                        hex::encode(selection.artifact_sha256)
                    )));
                }
                Ok(row)
            })
            .collect()
    }

    /// The model that an earlier login of the same person chose for `purpose`, with the row that says so.
    /// The start never fails on it: without a usable earlier choice the caller keeps its own candidate.
    async fn prior_active_choice(
        &self,
        scope: &ExactResourceScopeAttribution,
        purpose: ModelRuntimeSelectionPurpose,
    ) -> Option<(String, [u8; 32])> {
        let bindings = PriorSelectionBindings {
            scope: exact_scope_bindings(scope),
            purpose: purpose.as_str().to_owned(),
            runtime_role: purpose.runtime_role().as_str().to_owned(),
        };
        let rows = self
            .storage
            .with_data_operation(|database| {
                Box::pin(async move {
                    database
                        .query_values_at::<PriorActiveSelection, _>(
                            PRIOR_ACTIVE_SELECTION_QUERY,
                            bindings,
                            10,
                        )
                        .await
                })
            })
            .await;
        let prior = match rows {
            Ok(rows) => rows.into_iter().next()?,
            Err(error) => {
                tracing::warn!(
                    target: "handshake_core::model_registry",
                    purpose = purpose.as_str(),
                    error = %error,
                    "the model choice of an earlier login could not be read; the first candidate is used"
                );
                return None;
            }
        };
        let artifact_sha256 = hex::decode(&prior.artifact_sha256).ok()?.try_into().ok()?;
        Some((prior.selection_id, artifact_sha256))
    }

    /// Gives every purpose without a row of this login its first row. The model is the newest choice of an
    /// earlier login while it is registered here, otherwise the candidate of the caller.
    pub async fn ensure_active_defaults(
        &self,
        scope: &ExactResourceScopeAttribution,
        candidates: &[(ModelRuntimeSelectionPurpose, [u8; 32])],
    ) -> Result<Vec<PersistedActiveModelSelection>, ModelRegistryPersistenceError> {
        #[cfg(feature = "test-utils")]
        for (_, artifact_sha256) in candidates {
            self.check_fixture_lifecycle_before_mutation(scope, artifact_sha256).await?;
        }
        let mut seen = BTreeMap::new();
        for (purpose, artifact_sha256) in candidates {
            if seen.insert(*purpose, *artifact_sha256).is_some() {
                return Err(ModelRegistryPersistenceError::InvalidRegistration(format!(
                    "active default candidate set contains duplicate purpose {}",
                    purpose.as_str()
                )));
            }
        }
        if candidates.is_empty() {
            return Ok(Vec::new());
        }
        let mut rows = Vec::with_capacity(candidates.len());
        let mut purposes = Vec::with_capacity(candidates.len());
        for (purpose, candidate) in candidates {
            let (artifact_sha256, reason) = match self.prior_active_choice(scope, *purpose).await {
                Some((selection_id, chosen)) if chosen != *candidate => (
                    chosen,
                    format!("active default carried over from selection {selection_id}"),
                ),
                _ => (*candidate, "initial active default selected during boot".to_owned()),
            };
            let artifact_sha256 = &artifact_sha256;
            let mutation_fingerprint =
                active_default_fingerprint(scope, *purpose, artifact_sha256)?;
            let selection_id = active_selection_id(scope, *purpose);
            let event = active_selection_event(
                scope,
                *purpose,
                None,
                artifact_sha256,
                1,
                &mutation_fingerprint,
                KernelActor::System("model-runtime-registry".to_owned()),
                &reason,
            )?;
            let receipt = scoped_receipt_write(event, scope)?;
            let event_record = RecordId::new("kernel_event_ledger", receipt.event_id.clone());
            let now = receipt.created_at.to_owned();
            purposes.push(purpose.as_str().to_owned());
            rows.push(ActiveDefaultMutation {
                record: RecordId::new("model_runtime_active_selection", selection_id.clone()),
                content: ActiveSelectionContent {
                    selection_id,
                    schema_id: MODEL_RUNTIME_ACTIVE_SELECTION_SCHEMA_ID.to_owned(),
                    owner_account_id: scope.owner_account_id.to_string(),
                    actor_principal_id: scope.actor_principal_id.to_string(),
                    authenticated_session_id: scope.authenticated_session_id.to_string(),
                    access_space_id: scope.access_space_id.to_string(),
                    workspace_id: workspace_record(scope),
                    purpose: purpose.as_str().to_owned(),
                    runtime_role: purpose.runtime_role().as_str().to_owned(),
                    artifact_sha256: hex::encode(artifact_sha256),
                    lifecycle_state: ModelRegistryLifecycleState::Active.as_str().to_owned(),
                    selection_revision: 1,
                    selection_created_event_id: event_record.clone(),
                    selection_updated_event_id: event_record,
                    latest_mutation_fingerprint: mutation_fingerprint,
                    last_request_fingerprint: None,
                    selection_created_at_utc: now.to_owned(),
                    selection_updated_at_utc: now,
                },
                event: receipt,
            });
        }
        let scope_bindings = exact_scope_bindings(scope);
        let stored = self
            .storage
            .with_data_operation(|database| {
                Box::pin(async move {
                    database
                        .query_values_at::<StoredActiveSelection, _>(
                            ENSURE_ACTIVE_DEFAULTS_QUERY,
                            ActiveDefaultsBindings {
                                rows,
                                scope: scope_bindings,
                                purposes,
                            },
                            7,
                        )
                        .await
                })
            })
            .await
            .map_err(storage_error)?;
        if stored.len() != candidates.len() {
            return Err(ModelRegistryPersistenceError::AuthorityUnavailable(
                format!(
                    "active-default readback returned {} rows for {} purposes",
                    stored.len(),
                    candidates.len()
                ),
            ));
        }
        stored.into_iter().map(decode_active_selection).collect()
    }

    pub async fn list_active_selections(
        &self,
        scope: &ExactResourceScopeAttribution,
    ) -> Result<Vec<PersistedActiveModelSelection>, ModelRegistryPersistenceError> {
        let scope_bindings = exact_scope_bindings(scope);
        let rows = self
            .storage
            .with_data_operation(|database| {
                Box::pin(async move {
                    database
                        .query_values_at::<StoredActiveSelection, _>(
                            ACTIVE_SELECTION_READ_QUERY,
                            ActiveReadBindings {
                                scope: scope_bindings,
                            },
                            9,
                        )
                        .await
                })
            })
            .await
            .map_err(storage_error)?;
        rows.into_iter().map(decode_active_selection).collect()
    }

    pub async fn select_active_model(
        &self,
        scope: &ExactResourceScopeAttribution,
        purpose: ModelRuntimeSelectionPurpose,
        target_artifact_sha256: [u8; 32],
        expected_revision: u64,
        actor: KernelActor,
        reason: &str,
    ) -> Result<PersistedActiveModelSelection, ModelRegistryPersistenceError> {
        #[cfg(feature = "test-utils")]
        self.check_fixture_lifecycle_before_mutation(scope, &target_artifact_sha256).await?;
        validate_operator_mutation(&actor, reason, expected_revision)?;
        let current = self
            .list_active_selections(scope)
            .await?
            .into_iter()
            .find(|selection| selection.purpose == purpose)
            .ok_or_else(|| {
                ModelRegistryPersistenceError::SelectionNotFound(purpose.as_str().to_owned())
            })?;
        let request_fingerprint = active_selection_request_fingerprint(
            scope,
            purpose,
            &target_artifact_sha256,
            expected_revision,
            &actor,
            reason,
        )?;
        if current.selection_revision != expected_revision
            && !(current.selection_revision == expected_revision.saturating_add(1)
                && current.artifact_sha256 == target_artifact_sha256)
        {
            return Err(ModelRegistryPersistenceError::SelectionRevisionMismatch {
                expected: expected_revision,
                actual: current.selection_revision,
            });
        }
        let event = active_selection_event(
            scope,
            purpose,
            Some(&current),
            &target_artifact_sha256,
            expected_revision.checked_add(1).ok_or_else(|| {
                ModelRegistryPersistenceError::InvalidRebind(
                    "active selection revision cannot be incremented".to_owned(),
                )
            })?,
            &request_fingerprint,
            actor,
            reason,
        )?;
        let expected_revision_i64 = i64::try_from(expected_revision).map_err(|_| {
            ModelRegistryPersistenceError::InvalidRebind(
                "active selection revision exceeds i64".to_owned(),
            )
        })?;
        let scope_bindings = exact_scope_bindings(scope);
        let purpose_token = purpose.as_str().to_owned();
        let runtime_role_token = purpose.runtime_role().as_str().to_owned();
        let target_artifact_sha256_hex = hex::encode(target_artifact_sha256);
        let event_write = scoped_receipt_write(event, scope)?;
        let query = SELECT_ACTIVE_MODEL_QUERY;
        #[cfg(feature = "test-utils")]
        let query = {
            let mut pending = self.active_selection_audit_fault.lock().map_err(|_| {
                ModelRegistryPersistenceError::AuthorityUnavailable("fixture audit fault lock".into())
            })?;
            if pending.as_deref() == Some(request_fingerprint.as_str()) {
                pending.take();
                SELECT_ACTIVE_MODEL_AUDIT_FAULT_QUERY
            } else {
                query
            }
        };
        let rows = self
            .storage
            .with_data_operation(|database| {
                Box::pin(async move {
                    database
                        .query_values_at::<StoredActiveSelection, _>(
                            query,
                            ActiveSelectBindings {
                                scope: scope_bindings,
                                purpose: purpose_token,
                                runtime_role: runtime_role_token,
                                target_artifact_sha256: target_artifact_sha256_hex,
                                expected_revision: expected_revision_i64,
                                request_fingerprint,
                                event: event_write,
                            },
                            10,
                        )
                        .await
                })
            })
            .await
            .map_err(storage_error)?;
        decode_active_selection(one(rows, "active selection mutation")?)
    }

    pub async fn persist_and_read_back(
        &self,
        scope: &ExactResourceScopeAttribution,
        registration: &ModelRegistration,
    ) -> Result<PersistedModelRegistration, ModelRegistryPersistenceError> {
        let mut rows = self
            .persist_boot_set_and_read_back(scope, std::slice::from_ref(registration))
            .await?;
        Ok(rows
            .pop()
            .expect("single registration preserves cardinality"))
    }

    pub async fn rebind_selection_after_verified_unload(
        &self,
        scope: &ExactResourceScopeAttribution,
        target: &ModelRuntimeSelection,
        request: ExplicitModelRuntimeRebind,
    ) -> Result<PersistedModelRegistration, ModelRegistryPersistenceError> {
        validate_selection(target)?;
        validate_rebind_request(&request)?;
        let existing = self
            .load_by_artifact_sha256(scope, &target.artifact_sha256)
            .await?
            .ok_or_else(|| {
                ModelRegistryPersistenceError::SelectionNotFound(hex::encode(
                    target.artifact_sha256,
                ))
            })?;
        #[cfg(feature = "test-utils")]
        self.require_fixture_registration_active(scope, &existing)?;
        require_active_registration(&existing)?;
        if existing.runtime_role != target.runtime_role {
            return Err(ModelRegistryPersistenceError::InvalidRebind(
                "runtime role is artifact authority and cannot be rebound".to_owned(),
            ));
        }
        let request_fingerprint = rebind_request_fingerprint(scope, target, &request)?;
        let retry = existing.selection_revision
            == request.expected_selection_revision().saturating_add(1)
            && existing.selection() == *target
            && existing.last_rebind_request_fingerprint.as_deref()
                == Some(request_fingerprint.as_str());
        if existing.selection_revision != request.expected_selection_revision() && !retry {
            return Err(ModelRegistryPersistenceError::SelectionRevisionMismatch {
                expected: request.expected_selection_revision(),
                actual: existing.selection_revision,
            });
        }
        if existing.selection() == *target && !retry {
            return Err(ModelRegistryPersistenceError::InvalidRebind(
                "target immutable selection is unchanged".to_owned(),
            ));
        }
        let next_revision = request
            .expected_selection_revision()
            .checked_add(1)
            .ok_or_else(|| {
                ModelRegistryPersistenceError::InvalidRebind(
                    "selection revision cannot be incremented".to_owned(),
                )
            })?;
        let event = rebind_event(
            scope,
            &existing,
            target,
            &request,
            next_revision,
            &request_fingerprint,
        )?;
        let expected_revision =
            i64::try_from(request.expected_selection_revision()).map_err(|_| {
                ModelRegistryPersistenceError::InvalidRebind(
                    "expected selection revision exceeds i64".to_owned(),
                )
            })?;
        let capabilities = serde_json::to_value(&target.declared_capabilities)?;
        let current_selection_fingerprint = selection_fingerprint(scope, target)?;
        let scope_bindings = exact_scope_bindings(scope);
        let target_artifact_sha256_hex = hex::encode(target.artifact_sha256);
        let runtime_binding_value = runtime_binding_token(target.runtime_binding).to_owned();
        let runtime_role_value = target.runtime_role.as_str().to_owned();
        let provider_value = provider_token(target.provider).to_owned();
        let event_write = scoped_receipt_write(event, scope)?;
        let rows = self
            .storage
            .with_data_operation(|database| {
                Box::pin(async move {
                    database
                        .query_values_at::<StoredRegistration, _>(
                            REBIND_SELECTION_QUERY,
                            RebindBindings {
                                scope: scope_bindings,
                                artifact_sha256: target_artifact_sha256_hex,
                                expected_revision,
                                runtime_binding: runtime_binding_value,
                                runtime_role: runtime_role_value,
                                capabilities,
                                provider: provider_value,
                                current_selection_fingerprint,
                                request_fingerprint,
                                event: event_write,
                            },
                            9,
                        )
                        .await
                })
            })
            .await
            .map_err(storage_error)?;
        let committed = decode_registration(one(rows, "selection rebind")?, scope)?;
        ensure_selection_matches(&committed, target)?;
        if committed.selection_revision != next_revision {
            return Err(ModelRegistryPersistenceError::AuthorityUnavailable(
                "selection rebind returned an unstable revision".to_owned(),
            ));
        }
        Ok(committed)
    }

    #[cfg(feature = "test-utils")]
    pub async fn rebind_selection_for_tests(
        &self,
        scope: &ExactResourceScopeAttribution,
        target: &ModelRuntimeSelection,
        request: ExplicitModelRuntimeRebind,
    ) -> Result<PersistedModelRegistration, ModelRegistryPersistenceError> {
        self.rebind_selection_after_verified_unload(scope, target, request)
            .await
    }

    /// Creates the exact workspace predecessor required by registry records.
    /// This bounded seam exists only for integration tests; production callers
    /// must resolve an existing workspace through normal composition.
    #[cfg(feature = "test-utils")]
    pub async fn ensure_workspace_for_tests(
        &self,
        scope: &ExactResourceScopeAttribution,
    ) -> Result<(), ModelRegistryPersistenceError> {
        #[derive(Debug, SurrealValue)]
        struct WorkspaceFixture {
            name: String,
            updated_at: DateTime<Utc>,
        }

        let workspace_id = scope.workspace_id.as_str().to_owned();
        self.storage
            .with_data_operation(|database| {
                Box::pin(async move {
                    database
                        .upsert_one::<surrealdb::types::Value, _>(
                            "workspaces",
                            &workspace_id,
                            WorkspaceFixture {
                                name: "model registry embedded test workspace".to_owned(),
                                updated_at: Utc::now(),
                            },
                        )
                        .await
                })
            })
            .await
            .map_err(storage_error)?;
        Ok(())
    }

    /// Injects the canonical initial receipt without its registry mutation.
    /// The next identical boot write must fail closed as an orphan receipt.
    #[cfg(feature = "test-utils")]
    pub async fn inject_orphan_initial_receipt_for_tests(
        &self,
        scope: &ExactResourceScopeAttribution,
        registration: &RoleBoundModelRegistration,
    ) -> Result<String, ModelRegistryPersistenceError> {
        let selections = validate_role_bound_registration_set(std::slice::from_ref(registration))?;
        let selection = selections
            .into_iter()
            .next()
            .expect("single validated registration preserves cardinality");
        let mutation_fingerprint = selection_fingerprint(scope, &selection)?;
        let row_id = registry_row_id(scope, &selection)?;
        let event = scoped_receipt_write(
            initial_registration_event(scope, &row_id, registration, &mutation_fingerprint)?,
            scope,
        )?;
        let event_id = event.event_id.clone();
        let rows = self
            .storage
            .with_data_operation(|database| {
                Box::pin(async move {
                    database
                        .query_values::<surrealdb::types::Value, _>(
                            "CREATE type::record('kernel_event_ledger', $event.event_id) CONTENT $event;",
                            TestOrphanReceiptBindings { event },
                        )
                        .await
                })
            })
            .await
            .map_err(storage_error)?;
        if rows.len() != 1 {
            return Err(ModelRegistryPersistenceError::AuthorityUnavailable(
                "orphan-receipt test seam did not create exactly one receipt".to_owned(),
            ));
        }
        Ok(event_id)
    }

    /// Component counterfactual only: replaces the retired unreceipted lifecycle UPDATE.
    /// The canonical row and ledger remain unchanged; only this store instance's actual
    /// lifecycle-consuming boundaries observe Stale/Revoked after fresh canonical validation.
    #[cfg(feature = "test-utils")]
    pub async fn set_registration_lifecycle_for_tests(
        &self, scope: &ExactResourceScopeAttribution, artifact_sha256: &[u8; 32],
        state: ModelRegistryLifecycleState,
    ) -> Result<(), ModelRegistryPersistenceError> {
        use super::resource_authority::ResourceAction;
        if !matches!(state, ModelRegistryLifecycleState::Stale | ModelRegistryLifecycleState::Revoked) {
            return Err(ModelRegistryPersistenceError::InvalidRegistration("lifecycle counterfactual only permits Stale or Revoked".into()));
        }
        let authority = super::current_record_user_scope().ok_or_else(|| {
            ModelRegistryPersistenceError::AuthorityUnavailable("lifecycle fixture requires original issued Read".into())
        })?;
        if authority.action != ResourceAction::Read || authority.capability_id != "fs.read"
            || authority.grant_id.is_none()
            || authority.session_id != scope.authenticated_session_id.as_uuid().to_string()
            || authority.workspace_id.as_deref() != Some(scope.workspace_id.as_str())
        {
            return Err(ModelRegistryPersistenceError::AuthorityUnavailable("lifecycle fixture original Read mismatch".into()));
        }
        let selected = self.load_by_artifact_sha256(scope, artifact_sha256).await?
            .ok_or_else(|| ModelRegistryPersistenceError::SelectionNotFound(hex::encode(artifact_sha256)))?;
        require_active_registration(&selected)?;
        let mut entries = self.lifecycle_counterfactuals.lock().map_err(|_| {
            ModelRegistryPersistenceError::AuthorityUnavailable("lifecycle fixture lock poisoned".into())
        })?;
        let entry = RegistrationLifecycleCounterfactual {
            owner: self.lifecycle_fixture_identity.clone(), scope: scope.clone(), artifact_sha256: *artifact_sha256,
            selected, state,
        };
        if let Some(old) = entries.iter_mut().find(|old| old.scope == *scope && old.artifact_sha256 == *artifact_sha256) {
            if !std::sync::Arc::ptr_eq(&old.owner, &self.lifecycle_fixture_identity) || old.selected != entry.selected {
                return Err(ModelRegistryPersistenceError::AuthorityUnavailable("lifecycle fixture selected row changed".into()));
            }
            *old = entry;
        } else { entries.push(entry); }
        Ok(())
    }
    /// Corrupts the latest canonical receipt while preserving its referenced
    /// record, proving readers validate receipt semantics rather than presence.
    #[cfg(feature = "test-utils")]
    pub async fn corrupt_latest_receipt_for_tests(
        &self,
        scope: &ExactResourceScopeAttribution,
        artifact_sha256: &[u8; 32],
    ) -> Result<(), ModelRegistryPersistenceError> {
        let bindings = TestArtifactBindings {
            scope: exact_scope_bindings(scope),
            artifact_sha256: hex::encode(artifact_sha256),
        };
        let rows = self
            .storage
            .with_data_operation(|database| {
                Box::pin(async move {
                    database
                        .query_values_at::<surrealdb::types::Value, _>(
                            "BEGIN TRANSACTION; \
                             LET $rows = (SELECT record::id(selection_updated_event_id) AS event_id \
                               FROM model_runtime_registry \
                               WHERE owner_account_id = $scope.owner_account_id \
                                 AND actor_principal_id = $scope.actor_principal_id \
                                 AND authenticated_session_id = $scope.authenticated_session_id \
                                 AND access_space_id = $scope.access_space_id \
                                 AND workspace_id = $scope.workspace_id \
                                 AND artifact_sha256 = $artifact_sha256 LIMIT 2); \
                             IF array::len($rows) != 1 { THROW 'receipt tamper target is not unique'; }; \
                             UPDATE type::record('kernel_event_ledger', $rows[0].event_id) \
                               SET aggregate_id = 'tampered-model-registry-aggregate' RETURN AFTER; \
                             COMMIT TRANSACTION;",
                            bindings,
                            3,
                        )
                        .await
                })
            })
            .await
            .map_err(storage_error)?;
        require_single_test_mutation(rows, "latest receipt")
    }

    /// Advances the projection revision without changing its receipt. A read
    /// must reject the resulting mutation-without-receipt inconsistency.
    #[cfg(feature = "test-utils")]
    pub async fn advance_projection_without_receipt_for_tests(
        &self,
        scope: &ExactResourceScopeAttribution,
        artifact_sha256: &[u8; 32],
    ) -> Result<(), ModelRegistryPersistenceError> {
        let bindings = TestArtifactBindings {
            scope: exact_scope_bindings(scope),
            artifact_sha256: hex::encode(artifact_sha256),
        };
        let rows = self
            .storage
            .with_data_operation(|database| {
                Box::pin(async move {
                    database
                        .query_values::<surrealdb::types::Value, _>(
                            "UPDATE model_runtime_registry SET selection_revision += 1 \
                             WHERE owner_account_id = $scope.owner_account_id \
                               AND actor_principal_id = $scope.actor_principal_id \
                               AND authenticated_session_id = $scope.authenticated_session_id \
                               AND access_space_id = $scope.access_space_id \
                               AND workspace_id = $scope.workspace_id \
                               AND artifact_sha256 = $artifact_sha256 RETURN AFTER;",
                            bindings,
                        )
                        .await
                })
            })
            .await
            .map_err(storage_error)?;
        require_single_test_mutation(rows, "projection revision")
    }

    pub async fn load_by_artifact_sha256(
        &self,
        scope: &ExactResourceScopeAttribution,
        artifact_sha256: &[u8; 32],
    ) -> Result<Option<PersistedModelRegistration>, ModelRegistryPersistenceError> {
        let scope_bindings = exact_scope_bindings(scope);
        let artifact_sha256_hex = hex::encode(artifact_sha256);
        let rows = self
            .storage
            .with_data_operation(|database| {
                Box::pin(async move {
                    database
                        .query_values_at::<StoredRegistration, _>(
                            READ_REGISTRATION_QUERY,
                            ReadRegistrationBindings {
                                scope: scope_bindings,
                                artifact_sha256: artifact_sha256_hex,
                            },
                            12,
                        )
                        .await
                })
            })
            .await
            .map_err(storage_error)?;
        match rows.len() {
            0 => Ok(None),
            1 => decode_registration(rows.into_iter().next().expect("length checked"), scope)
                .map(Some),
            _ => Err(ModelRegistryPersistenceError::CorruptRow(
                "exact-scope artifact identity returned more than one row".to_owned(),
            )),
        }
    }

    pub async fn list_recoverable(
        &self,
        scope: &ExactResourceScopeAttribution,
    ) -> Result<Vec<PersistedModelRegistration>, ModelRegistryPersistenceError> {
        let scope_bindings = exact_scope_bindings(scope);
        let rows = self
            .storage
            .with_data_operation(|database| {
                Box::pin(async move {
                    database
                        .query_values_at::<StoredRegistration, _>(
                            LIST_REGISTRATIONS_QUERY,
                            scope_bindings,
                            4,
                        )
                        .await
                })
            })
            .await
            .map_err(storage_error)?;
        if rows.len() > MODEL_REGISTRY_ROW_CAP {
            return Err(ModelRegistryPersistenceError::AuthorityUnavailable(
                "model registry enumeration exceeded bounded row cap".to_owned(),
            ));
        }
        rows.into_iter()
            .map(|row| decode_registration(row, scope))
            .collect()
    }

    async fn read_registration_set(
        &self,
        scope: &ExactResourceScopeAttribution,
        artifact_sha256: Vec<String>,
    ) -> Result<Vec<PersistedModelRegistration>, ModelRegistryPersistenceError> {
        if artifact_sha256.is_empty() {
            return Ok(Vec::new());
        }
        let scope_bindings = exact_scope_bindings(scope);
        let rows = self
            .storage
            .with_data_operation(|database| {
                Box::pin(async move {
                    database
                        .query_values_at::<StoredRegistration, _>(
                            READ_REGISTRATION_SET_QUERY,
                            ReadSetBindings {
                                scope: scope_bindings,
                                artifact_sha256,
                            },
                            9,
                        )
                        .await
                })
            })
            .await
            .map_err(storage_error)?;
        rows.into_iter()
            .map(|row| decode_registration(row, scope))
            .collect()
    }
}

pub async fn bootstrap_model_registry_schema(
    storage: &SurrealStorage,
) -> Result<(), SurrealStorageError> {
    storage
        .with_admin_operation(|database| Box::pin(async move { database.query(SCHEMA).await }))
        .await?;
    Ok(())
}

fn exact_scope_bindings(scope: &ExactResourceScopeAttribution) -> ExactScopeBindings {
    ExactScopeBindings {
        owner_account_id: scope.owner_account_id.to_string(),
        actor_principal_id: scope.actor_principal_id.to_string(),
        authenticated_session_id: scope.authenticated_session_id.to_string(),
        access_space_id: scope.access_space_id.to_string(),
        workspace_id: workspace_record(scope),
    }
}

fn workspace_record(scope: &ExactResourceScopeAttribution) -> RecordId {
    RecordId::new("workspaces", scope.workspace_id.as_str().to_owned())
}

fn scope_json(scope: &ExactResourceScopeAttribution) -> Value {
    json!({
        "owner_account_id": scope.owner_account_id.to_string(),
        "actor_principal_id": scope.actor_principal_id.to_string(),
        "authenticated_session_id": scope.authenticated_session_id.to_string(),
        "access_space_id": scope.access_space_id.to_string(),
        "workspace_id": scope.workspace_id.as_str(),
    })
}

/// The registry rules compute these hashes again in the database.
fn fingerprint(value: &Value) -> String {
    super::database_json_sha256(value)
}

fn selection_json(selection: &ModelRuntimeSelection) -> Result<Value, serde_json::Error> {
    Ok(json!({
        "artifact_sha256": hex::encode(selection.artifact_sha256),
        "runtime_binding": runtime_binding_token(selection.runtime_binding),
        "runtime_role": selection.runtime_role.as_str(),
        "capabilities_schema_id": MODEL_RUNTIME_CAPABILITIES_SCHEMA_ID,
        "declared_capabilities": serde_json::to_value(&selection.declared_capabilities)?,
        "provider": provider_token(selection.provider),
    }))
}

fn selection_fingerprint(
    scope: &ExactResourceScopeAttribution,
    selection: &ModelRuntimeSelection,
) -> Result<String, ModelRegistryPersistenceError> {
    Ok(fingerprint(&json!({
        "scope": scope_json(scope),
        "selection": selection_json(selection)?,
    })))
}

fn embedding_identity(
    selection: &ModelRuntimeSelection,
) -> Result<(Option<String>, Option<i64>), ModelRegistryPersistenceError> {
    if selection.runtime_role != ModelRuntimeRole::Embedding {
        return Ok((None, None));
    }
    let dimension = selection
        .declared_capabilities
        .embedding_dimension
        .expect("embedding role validation requires a dimension");
    let artifact_sha256 = hex::encode(selection.artifact_sha256);
    let digest = format!(
        "{:x}",
        Sha256::digest(format!("{artifact_sha256}\0{dimension}").as_bytes())
    );
    let dimension_i64 = i64::try_from(dimension).map_err(|_| {
        ModelRegistryPersistenceError::InvalidRegistration(
            "embedding dimension exceeds embedded database integer range".to_owned(),
        )
    })?;
    Ok((Some(format!("EMS-{digest}")), Some(dimension_i64)))
}

fn registry_row_id(
    scope: &ExactResourceScopeAttribution,
    selection: &ModelRuntimeSelection,
) -> Result<String, ModelRegistryPersistenceError> {
    let identity = embedding_identity(selection)?
        .0
        .unwrap_or_else(|| format!("completion:{}", hex::encode(selection.artifact_sha256)));
    let digest = format!(
        "{:x}",
        Sha256::digest(
            format!(
                "{}\0{}\0{}\0{}\0{}\0{}",
                scope.owner_account_id,
                scope.actor_principal_id,
                scope.authenticated_session_id,
                scope.access_space_id,
                scope.workspace_id.as_str(),
                identity
            )
            .as_bytes()
        )
    );
    Ok(format!("MRR-{digest}"))
}

fn active_selection_id(
    scope: &ExactResourceScopeAttribution,
    purpose: ModelRuntimeSelectionPurpose,
) -> String {
    let digest = format!(
        "{:x}",
        Sha256::digest(
            format!(
                "{}\0{}\0{}\0{}\0{}\0{}",
                scope.owner_account_id,
                scope.actor_principal_id,
                scope.authenticated_session_id,
                scope.access_space_id,
                scope.workspace_id.as_str(),
                purpose.as_str()
            )
            .as_bytes()
        )
    );
    format!("MRAS-{digest}")
}

fn active_default_fingerprint(
    scope: &ExactResourceScopeAttribution,
    purpose: ModelRuntimeSelectionPurpose,
    artifact_sha256: &[u8; 32],
) -> Result<String, ModelRegistryPersistenceError> {
    Ok(fingerprint(&json!({
        "schema_id": MODEL_RUNTIME_ACTIVE_SELECTION_EVENT_SCHEMA_ID,
        "scope": scope_json(scope),
        "purpose": purpose.as_str(),
        "runtime_role": purpose.runtime_role().as_str(),
        "target_artifact_sha256": hex::encode(artifact_sha256),
        "selection_revision": 1,
    })))
}

fn rebind_request_fingerprint(
    scope: &ExactResourceScopeAttribution,
    target: &ModelRuntimeSelection,
    request: &ExplicitModelRuntimeRebind,
) -> Result<String, ModelRegistryPersistenceError> {
    Ok(fingerprint(&json!({
        "scope": scope_json(scope),
        "target": selection_json(target)?,
        "expected_selection_revision": request.expected_selection_revision(),
        "actor_kind": request.actor().actor_kind(),
        "actor_id": request.actor().actor_id(),
        "reason": request.reason(),
    })))
}

fn active_selection_request_fingerprint(
    scope: &ExactResourceScopeAttribution,
    purpose: ModelRuntimeSelectionPurpose,
    target_artifact_sha256: &[u8; 32],
    expected_revision: u64,
    actor: &KernelActor,
    reason: &str,
) -> Result<String, ModelRegistryPersistenceError> {
    Ok(fingerprint(&json!({
        "scope": scope_json(scope),
        "purpose": purpose.as_str(),
        "target_artifact_sha256": hex::encode(target_artifact_sha256),
        "expected_selection_revision": expected_revision,
        "actor_kind": actor.actor_kind(),
        "actor_id": actor.actor_id(),
        "reason": reason,
    })))
}

fn initial_registration_event(
    scope: &ExactResourceScopeAttribution,
    registry_row_id: &str,
    registration: &RoleBoundModelRegistration,
    mutation_fingerprint: &str,
) -> Result<NewKernelEvent, ModelRegistryPersistenceError> {
    let selection = registration.selection();
    NewKernelEvent::builder(
        format!("MODELREG-{mutation_fingerprint}"),
        scope.authenticated_session_id.to_string(),
        KernelEventType::ModelRuntimeSelectionRecorded,
        KernelActor::System("model-runtime-registry".to_owned()),
    )
    .aggregate("model_runtime_registry", registry_row_id)
    .idempotency_key(format!(
        "model-runtime-registry:initial:{mutation_fingerprint}"
    ))
    .source_component("model_runtime_registry")
    .payload(json!({
        "schema_id": MODEL_RUNTIME_SELECTION_EVENT_SCHEMA_ID,
        "action": "model_runtime_selection_recorded",
        "registry_row_id": registry_row_id,
        "artifact_sha256": hex::encode(selection.artifact_sha256),
        "selection": selection_json(&selection)?,
        "base_model_tag": registration.registration.base_model_tag.as_str(),
        "last_observed_by": registration.registration.registered_by.as_str(),
        "selection_revision": 1,
        "mutation_fingerprint": mutation_fingerprint,
    }))
    .build()
    .map_err(|error| ModelRegistryPersistenceError::Audit(error.to_string()))
}

fn rebind_event(
    scope: &ExactResourceScopeAttribution,
    existing: &PersistedModelRegistration,
    target: &ModelRuntimeSelection,
    request: &ExplicitModelRuntimeRebind,
    next_revision: u64,
    mutation_fingerprint: &str,
) -> Result<NewKernelEvent, ModelRegistryPersistenceError> {
    NewKernelEvent::builder(
        format!("MODELREG-REBIND-{mutation_fingerprint}"),
        scope.authenticated_session_id.to_string(),
        KernelEventType::ModelRuntimeSelectionRebound,
        request.actor().clone(),
    )
    .aggregate("model_runtime_registry", &existing.registry_row_id)
    .idempotency_key(format!(
        "model-runtime-registry:rebind:{mutation_fingerprint}"
    ))
    .source_component("model_runtime_registry")
    .causation_id(existing.selection_updated_event_id.clone())
    .correlation_id(existing.selection_created_event_id.clone())
    .payload(json!({
        "schema_id": MODEL_RUNTIME_SELECTION_EVENT_SCHEMA_ID,
        "action": "model_runtime_selection_rebound_after_verified_unload",
        "artifact_sha256": hex::encode(target.artifact_sha256),
        "runtime_role": target.runtime_role.as_str(),
        "previous_selection": selection_json(&existing.selection())?,
        "target_selection": selection_json(target)?,
        "previous_selection_revision": request.expected_selection_revision(),
        "selection_revision": next_revision,
        "reason": request.reason(),
        "mutation_fingerprint": mutation_fingerprint,
    }))
    .build()
    .map_err(|error| ModelRegistryPersistenceError::Audit(error.to_string()))
}

#[allow(clippy::too_many_arguments)]
fn active_selection_event(
    scope: &ExactResourceScopeAttribution,
    purpose: ModelRuntimeSelectionPurpose,
    previous: Option<&PersistedActiveModelSelection>,
    target_artifact_sha256: &[u8; 32],
    next_revision: u64,
    mutation_fingerprint: &str,
    actor: KernelActor,
    reason: &str,
) -> Result<NewKernelEvent, ModelRegistryPersistenceError> {
    let event_type = if previous.is_some() {
        KernelEventType::ModelRuntimeSelectionRebound
    } else {
        KernelEventType::ModelRuntimeSelectionRecorded
    };
    let mut builder = NewKernelEvent::builder(
        format!("MODELREG-ACTIVE-{mutation_fingerprint}"),
        scope.authenticated_session_id.to_string(),
        event_type,
        actor,
    )
    .aggregate("model_runtime_active_selection", purpose.as_str())
    .idempotency_key(format!("model-runtime-active:{mutation_fingerprint}"))
    .source_component("model_runtime_registry")
    .payload(json!({
        "schema_id": MODEL_RUNTIME_ACTIVE_SELECTION_EVENT_SCHEMA_ID,
        "action": if previous.is_some() { "active_default_changed" } else { "active_default_initialized" },
        "purpose": purpose.as_str(),
        "runtime_role": purpose.runtime_role().as_str(),
        "previous_artifact_sha256": previous.map(|row| hex::encode(row.artifact_sha256)),
        "target_artifact_sha256": hex::encode(target_artifact_sha256),
        "previous_selection_revision": previous.map(|row| row.selection_revision),
        "selection_revision": next_revision,
        "reason": reason,
        "mutation_fingerprint": mutation_fingerprint,
    }));
    if let Some(previous) = previous {
        builder = builder
            .causation_id(previous.selection_updated_event_id.clone())
            .correlation_id(previous.selection_created_event_id.clone());
    }
    builder
        .build()
        .map_err(|error| ModelRegistryPersistenceError::Audit(error.to_string()))
}

fn scoped_receipt_write(
    event: NewKernelEvent,
    scope: &ExactResourceScopeAttribution,
) -> Result<KernelReceiptWrite, ModelRegistryPersistenceError> {
    let (event, authority) = super::event_ledger::prepare_scoped_loom_event(event, scope)
        .map_err(|error| ModelRegistryPersistenceError::Audit(error.to_string()))?;
    Ok(KernelReceiptWrite {
        event_id: event.event_id,
        event_version: event.event_version,
        kernel_task_run_id: event.kernel_task_run_id,
        session_run_id: event.session_run_id,
        aggregate_type: event.aggregate_type,
        aggregate_id: event.aggregate_id,
        idempotency_key: event.idempotency_key,
        event_type: event.event_type.as_str().to_owned(),
        actor_kind: event.actor.actor_kind().to_owned(),
        actor_id: event.actor.actor_id().to_owned(),
        causation_id: event.causation_id,
        correlation_id: event.correlation_id,
        payload_hash: fingerprint(&event.payload),
        source_component: event.source_component,
        payload: event.payload,
        owner_account_id: scope.owner_account_id.to_string(),
        actor_principal_id: scope.actor_principal_id.to_string(),
        authenticated_session_id: scope.authenticated_session_id.to_string(),
        access_space_id: scope.access_space_id.to_string(),
        workspace_id: scope.workspace_id.as_str().to_owned(),
        created_at: event.created_at,
        wsids: authority.wsids,
        authority_resource_id: authority.authority_resource_id,
        authority_session_id: authority.authority_session_id,
        authority_capability_id: authority.authority_capability_id,
        authority_action: authority.authority_action,
    })
}

fn decode_registration(
    row: StoredRegistration,
    scope: &ExactResourceScopeAttribution,
) -> Result<PersistedModelRegistration, ModelRegistryPersistenceError> {
    if row.schema_id != MODEL_RUNTIME_REGISTRY_SCHEMA_ID {
        return Err(ModelRegistryPersistenceError::CorruptRow(format!(
            "registry schema is `{}`, expected `{MODEL_RUNTIME_REGISTRY_SCHEMA_ID}`",
            row.schema_id
        )));
    }
    if row.capabilities_schema_id != MODEL_RUNTIME_CAPABILITIES_SCHEMA_ID {
        return Err(ModelRegistryPersistenceError::CorruptRow(
            "registry capabilities schema is not canonical".to_owned(),
        ));
    }
    let artifact_bytes = hex::decode(&row.artifact_sha256).map_err(|_| {
        ModelRegistryPersistenceError::CorruptRow(
            "registry artifact SHA-256 is not lowercase hexadecimal".to_owned(),
        )
    })?;
    let artifact_sha256: [u8; 32] = artifact_bytes.try_into().map_err(|bytes: Vec<u8>| {
        ModelRegistryPersistenceError::CorruptRow(format!(
            "registry artifact SHA-256 is {} bytes",
            bytes.len()
        ))
    })?;
    let lifecycle_state = parse_lifecycle(&row.lifecycle_state)?;
    let selection_revision = u64::try_from(row.selection_revision).map_err(|_| {
        ModelRegistryPersistenceError::CorruptRow(
            "registry selection revision is not positive".to_owned(),
        )
    })?;
    if selection_revision == 0
        || row.selection_created_event_id.trim().is_empty()
        || row.selection_updated_event_id.trim().is_empty()
        || row.mutation_fingerprint.len() != 64
        || row.latest_mutation_fingerprint.len() != 64
        || row.current_selection_fingerprint.len() != 64
    {
        return Err(ModelRegistryPersistenceError::CorruptRow(
            "registry revision, fingerprint, or receipt identity is invalid".to_owned(),
        ));
    }
    let persisted = PersistedModelRegistration {
        schema_id: row.schema_id,
        registry_row_id: row.registry_row_id,
        artifact_sha256,
        artifact_locator: row.artifact_locator,
        last_observed_runtime_model_id: ModelId::from(parse_uuid(
            &row.last_observed_runtime_model_id,
            "last observed model id",
        )?),
        runtime_binding: parse_runtime_binding(&row.runtime_binding)?,
        runtime_role: parse_runtime_role(&row.runtime_role)?,
        capabilities_schema_id: row.capabilities_schema_id,
        declared_capabilities: serde_json::from_value::<ModelCapabilities>(row.capabilities)?,
        provider: parse_provider(&row.provider)?,
        base_model_tag: BaseModelTag::try_new(row.base_model_tag)
            .map_err(|error| ModelRegistryPersistenceError::CorruptRow(error.to_string()))?,
        last_observed_by: OperatorId::try_new(row.last_observed_by)
            .map_err(|error| ModelRegistryPersistenceError::CorruptRow(error.to_string()))?,
        lifecycle_state,
        selection_revision,
        current_selection_fingerprint: row.current_selection_fingerprint.clone(),
        latest_mutation_fingerprint: row.latest_mutation_fingerprint.clone(),
        last_rebind_request_fingerprint: row.last_rebind_request_fingerprint.clone(),
        selection_created_event_id: row.selection_created_event_id,
        selection_updated_event_id: row.selection_updated_event_id,
        selection_created_at_utc: row.selection_created_at_utc,
        selection_updated_at_utc: row.selection_updated_at_utc,
        last_observed_at_utc: row.last_observed_at_utc,
    };
    crate::model_runtime::validate_artifact_locator(
        persisted.artifact_sha256,
        &persisted.artifact_locator,
    )?;
    let expected_fingerprint = selection_fingerprint(scope, &persisted.selection())?;
    if expected_fingerprint != row.current_selection_fingerprint {
        return Err(ModelRegistryPersistenceError::CorruptRow(
            "registry current selection fingerprint does not match exact scope and selection"
                .to_owned(),
        ));
    }
    require_active_registration(&persisted)?;
    Ok(persisted)
}

fn decode_active_selection(
    row: StoredActiveSelection,
) -> Result<PersistedActiveModelSelection, ModelRegistryPersistenceError> {
    let purpose = match row.purpose.as_str() {
        "application/default" => ModelRuntimeSelectionPurpose::ApplicationDefault,
        "embeddings/default" => ModelRuntimeSelectionPurpose::EmbeddingsDefault,
        other => {
            return Err(ModelRegistryPersistenceError::CorruptRow(format!(
                "unknown active selection purpose `{other}`"
            )))
        }
    };
    let runtime_role = parse_runtime_role(&row.runtime_role)?;
    if runtime_role != purpose.runtime_role() {
        return Err(ModelRegistryPersistenceError::CorruptRow(format!(
            "active purpose {} carries role {}",
            purpose.as_str(),
            runtime_role.as_str()
        )));
    }
    let artifact_bytes = hex::decode(&row.artifact_sha256).map_err(|_| {
        ModelRegistryPersistenceError::CorruptRow(
            "active selection artifact SHA-256 is not hexadecimal".to_owned(),
        )
    })?;
    let artifact_sha256: [u8; 32] = artifact_bytes.try_into().map_err(|bytes: Vec<u8>| {
        ModelRegistryPersistenceError::CorruptRow(format!(
            "active selection artifact SHA-256 is {} bytes",
            bytes.len()
        ))
    })?;
    let selection_revision = u64::try_from(row.selection_revision).map_err(|_| {
        ModelRegistryPersistenceError::CorruptRow(
            "active selection revision is not positive".to_owned(),
        )
    })?;
    if selection_revision == 0
        || row.selection_created_event_id.trim().is_empty()
        || row.selection_updated_event_id.trim().is_empty()
        || row.latest_mutation_fingerprint.len() != 64
        || row
            .last_request_fingerprint
            .as_ref()
            .is_some_and(|fingerprint| fingerprint.len() != 64)
    {
        return Err(ModelRegistryPersistenceError::CorruptRow(
            "active selection revision, fingerprint, or receipt identity is invalid".to_owned(),
        ));
    }
    let lifecycle_state = parse_lifecycle(&row.lifecycle_state)?;
    if lifecycle_state != ModelRegistryLifecycleState::Active {
        return Err(ModelRegistryPersistenceError::SelectionInactive {
            artifact_sha256: row.artifact_sha256,
            state: lifecycle_state.as_str().to_owned(),
        });
    }
    Ok(PersistedActiveModelSelection {
        purpose,
        runtime_role,
        artifact_sha256,
        lifecycle_state,
        selection_revision,
        latest_mutation_fingerprint: row.latest_mutation_fingerprint,
        last_request_fingerprint: row.last_request_fingerprint,
        selection_created_event_id: row.selection_created_event_id,
        selection_updated_event_id: row.selection_updated_event_id,
        selection_created_at_utc: row.selection_created_at_utc,
        selection_updated_at_utc: row.selection_updated_at_utc,
    })
}

fn parse_lifecycle(
    value: &str,
) -> Result<ModelRegistryLifecycleState, ModelRegistryPersistenceError> {
    match value {
        "active" => Ok(ModelRegistryLifecycleState::Active),
        "stale" => Ok(ModelRegistryLifecycleState::Stale),
        "revoked" => Ok(ModelRegistryLifecycleState::Revoked),
        other => Err(ModelRegistryPersistenceError::CorruptRow(format!(
            "unknown model registry lifecycle `{other}`"
        ))),
    }
}

fn parse_uuid(value: &str, field: &str) -> Result<uuid::Uuid, ModelRegistryPersistenceError> {
    uuid::Uuid::parse_str(value).map_err(|_| {
        ModelRegistryPersistenceError::CorruptRow(format!("model registry {field} is not a UUID"))
    })
}

fn validate_operator_mutation(
    actor: &KernelActor,
    reason: &str,
    expected_revision: u64,
) -> Result<(), ModelRegistryPersistenceError> {
    if !matches!(actor, KernelActor::Operator(_))
        || actor.actor_id().trim().is_empty()
        || reason.trim().is_empty()
        || actor.actor_id().len() > MODEL_REGISTRY_INPUT_TEXT_BYTE_CAP
        || reason.len() > MODEL_REGISTRY_INPUT_TEXT_BYTE_CAP
        || expected_revision == 0
    {
        return Err(ModelRegistryPersistenceError::InvalidRebind(
            "active selection requires an operator actor, reason, and nonzero revision".to_owned(),
        ));
    }
    Ok(())
}

fn one<T>(rows: Vec<T>, context: &str) -> Result<T, ModelRegistryPersistenceError> {
    if rows.len() != 1 {
        return Err(ModelRegistryPersistenceError::AuthorityUnavailable(
            format!("{context} returned {} rows, expected one", rows.len()),
        ));
    }
    Ok(rows.into_iter().next().expect("length checked"))
}

#[cfg(feature = "test-utils")]
fn require_single_test_mutation(
    rows: Vec<surrealdb::types::Value>,
    mutation: &str,
) -> Result<(), ModelRegistryPersistenceError> {
    if rows.len() == 1 {
        Ok(())
    } else {
        Err(ModelRegistryPersistenceError::AuthorityUnavailable(
            format!("{mutation} test seam affected {} rows", rows.len()),
        ))
    }
}

fn storage_error(error: SurrealStorageError) -> ModelRegistryPersistenceError {
    ModelRegistryPersistenceError::Storage(error.to_string())
}


#[derive(SurrealValue)]
struct EngineProfileReadBindings {
    record: RecordId,
}

#[derive(SurrealValue)]
struct EngineProfileRegistryRow {
    data: Value,
    payload: Value,
    payload_hash: String,
}

#[derive(SurrealValue)]
struct EngineProfileResultRow {
    data: Value,
}

#[derive(SurrealValue)]
struct EngineProfileReplayRow {
    payload: Value,
    payload_hash: String,
}

#[derive(SurrealValue)]
struct EngineProfileReplayBindings {
    scope: ExactScopeBindings,
    request_key: String,
}

#[derive(SurrealValue)]
struct EngineProfileRegistryContent {
    owner_account_id: String,
    actor_principal_id: String,
    authenticated_session_id: String,
    access_space_id: String,
    workspace_id: RecordId,
    data: Value,
    receipt_id: RecordId,
}

#[derive(SurrealValue)]
struct EngineProfileMutationBindings {
    record: RecordId,
    event_record: RecordId,
    scope: ExactScopeBindings,
    request_key: String,
    request_fingerprint: String,
    before: Value,
    after: Value,
    content: EngineProfileRegistryContent,
    event: KernelReceiptWrite,
}

const ENGINE_PROFILE_REPLAY_QUERY: &str = r#"
SELECT payload, payload_hash FROM kernel_event_ledger
WHERE idempotency_key = $request_key
  AND source_component = 'engine_profiles'
  AND aggregate_type = 'engine_profile_registry'
  AND owner_account_id = $scope.owner_account_id
  AND actor_principal_id = $scope.actor_principal_id
  AND authenticated_session_id = $scope.authenticated_session_id
  AND access_space_id = $scope.access_space_id
  AND workspace_id = record::id($scope.workspace_id)
LIMIT 2;
"#;

const ENGINE_PROFILE_MUTATE_QUERY: &str = r#"
BEGIN TRANSACTION;
LET $replay = SELECT payload FROM kernel_event_ledger
WHERE idempotency_key = $request_key
  AND source_component = 'engine_profiles'
  AND aggregate_type = 'engine_profile_registry'
  AND owner_account_id = $scope.owner_account_id
  AND actor_principal_id = $scope.actor_principal_id
  AND authenticated_session_id = $scope.authenticated_session_id
  AND access_space_id = $scope.access_space_id
  AND workspace_id = record::id($scope.workspace_id)
LIMIT 2;
IF array::len($replay) > 1 { THROW 'ENGINE_PROFILE_INTEGRITY'; };
IF array::len($replay) = 1 {
    IF $replay[0].payload.request_fingerprint != $request_fingerprint {
        THROW 'ENGINE_PROFILE_CONFLICT';
    };
} ELSE {
    LET $current = SELECT data FROM $record;
    IF ($before = NULL AND array::len($current) != 0)
        OR ($before != NULL AND (array::len($current) != 1 OR $current[0].data != $before)) {
        THROW 'ENGINE_PROFILE_CONFLICT';
    };
    CREATE $event_record CONTENT $event;
    IF $before = NULL {
        CREATE $record CONTENT $content;
    } ELSE {
        UPDATE $record CONTENT $content;
    };
    LET $committed = SELECT data, receipt_id FROM $record;
    IF array::len($committed) != 1 OR $committed[0].data != $after
        OR $committed[0].receipt_id != $event_record {
        THROW 'ENGINE_PROFILE_INTEGRITY';
    };
};
LET $result = IF array::len($replay) = 1 {
    LET $current = SELECT data FROM $record;
    IF array::len($current) != 1
        OR $current[0].data.registry_generation < $replay[0].payload.after.registry_generation {
        THROW 'ENGINE_PROFILE_INTEGRITY';
    };
    $current[0].data
} ELSE { $after };
RETURN [{ data: $result }];
COMMIT TRANSACTION;
"#;

fn engine_profile_owner_json(scope: &ExactResourceScopeAttribution) -> Value {
    json!({
        "owner_account_id": scope.owner_account_id.to_string(),
        "actor_principal_id": scope.actor_principal_id.to_string(),
        "access_space_id": scope.access_space_id.to_string(),
        "workspace_id": scope.workspace_id.as_str(),
    })
}

fn engine_profile_record(scope: &ExactResourceScopeAttribution) -> RecordId {
    RecordId::new("engine_profile_registry", fingerprint(&engine_profile_owner_json(scope)))
}

fn decode_engine_profile_payload(
    payload: &Value,
    payload_hash: &str,
    scope: &ExactResourceScopeAttribution,
) -> Result<crate::model_runtime::EngineProfileRegistryV1, crate::model_runtime::EngineProfileError> {
    use crate::model_runtime::{
        EngineProfileError as Error, EngineProfileMutationRequestV1, EngineProfileRegistryV1,
    };
    if payload.get("schema_id").and_then(Value::as_str) != Some("hsk.engine_profile_mutation@1")
        || fingerprint(payload) != payload_hash
        || engine_profile_owner_json(scope).as_object().ok_or(Error::Integrity)?.iter()
            .any(|(key, value)| payload.get(key) != Some(value))
    {
        return Err(Error::Integrity);
    }
    let request: EngineProfileMutationRequestV1 = serde_json::from_value(
        payload.get("request").cloned().ok_or(Error::Integrity)?
    ).map_err(|_| Error::Integrity)?;
    let before: Option<EngineProfileRegistryV1> = serde_json::from_value(
        payload.get("before").cloned().ok_or(Error::Integrity)?
    ).map_err(|_| Error::Integrity)?;
    let after: EngineProfileRegistryV1 = serde_json::from_value(
        payload.get("after").cloned().ok_or(Error::Integrity)?
    ).map_err(|_| Error::Integrity)?;
    let historical_session = payload.get("authenticated_session_id")
        .and_then(Value::as_str).ok_or(Error::Integrity)?;
    let historical_session_id = uuid::Uuid::parse_str(historical_session)
        .map_err(|_| Error::Integrity)?;
    if historical_session_id.is_nil() { return Err(Error::Integrity); }
    let mut receipt_scope = scope_json(scope);
    receipt_scope["authenticated_session_id"] = json!(historical_session);
    let request_fingerprint = fingerprint(&json!({"scope": receipt_scope, "request": request}));
    if payload.get("request_fingerprint").and_then(Value::as_str) != Some(request_fingerprint.as_str())
        || before.unwrap_or_default().apply(&request).map_err(|_| Error::Integrity)? != after
    {
        return Err(Error::Integrity);
    }
    Ok(after)
}

impl SurrealModelRegistryStore {
    pub async fn list_engine_profiles(
        &self,
        scope: &ExactResourceScopeAttribution,
    ) -> Result<crate::model_runtime::EngineProfileRegistryV1, crate::model_runtime::EngineProfileError> {
        use crate::model_runtime::{EngineProfileError as Error, EngineProfileRegistryV1};
        let bindings = EngineProfileReadBindings { record: engine_profile_record(scope) };
        let rows = self.storage.with_data_operation(|database| Box::pin(async move {
            database.query_values::<EngineProfileRegistryRow, _>(
                "SELECT data, receipt_id.payload AS payload, receipt_id.payload_hash AS payload_hash FROM $record;",
                bindings,
            ).await
        })).await.map_err(|_| Error::StorageUnavailable)?;
        match rows.as_slice() {
            [] => Ok(EngineProfileRegistryV1::default()),
            [row] => {
                let state = decode_engine_profile_payload(&row.payload, &row.payload_hash, scope)?;
                if serde_json::to_value(&state).map_err(|_| Error::Integrity)? != row.data {
                    return Err(Error::Integrity);
                }
                Ok(state)
            }
            _ => Err(Error::Integrity),
        }
    }

    pub async fn mutate_engine_profile(
        &self,
        scope: &ExactResourceScopeAttribution,
        request: crate::model_runtime::EngineProfileMutationRequestV1,
    ) -> Result<crate::model_runtime::EngineProfileRegistryV1, crate::model_runtime::EngineProfileError> {
        use crate::model_runtime::{EngineProfileError as Error, EngineProfileRegistryV1};
        request.validate()?;
        let request_fingerprint = fingerprint(&json!({"scope": scope_json(scope), "request": request}));
        let request_key = format!("engine-profile:{}", fingerprint(
            &json!({"scope": scope_json(scope), "request_id": request.request_id})
        ));
        let replay_bindings = EngineProfileReplayBindings {
            scope: exact_scope_bindings(scope),
            request_key: request_key.clone(),
        };
        let replay = self.storage.with_data_operation(|database| Box::pin(async move {
            database.query_values::<EngineProfileReplayRow, _>(
                ENGINE_PROFILE_REPLAY_QUERY, replay_bindings,
            ).await
        })).await.map_err(|_| Error::StorageUnavailable)?;
        if let [row] = replay.as_slice() {
            if row.payload.get("request_fingerprint").and_then(Value::as_str) != Some(request_fingerprint.as_str()) {
                return Err(Error::Conflict);
            }
            let historical = decode_engine_profile_payload(&row.payload, &row.payload_hash, scope)?;
            let current = self.list_engine_profiles(scope).await?;
            if current.registry_generation < historical.registry_generation {
                return Err(Error::Integrity);
            }
            return Ok(current);
        }
        if !replay.is_empty() { return Err(Error::Integrity); }
        let current = self.list_engine_profiles(scope).await?;
        let before = if current.registry_generation == 0 { Value::Null }
            else { serde_json::to_value(&current).map_err(|_| Error::Integrity)? };
        let after = current.apply(&request)?;
        let after_value = serde_json::to_value(&after).map_err(|_| Error::Integrity)?;
        let mut payload = scope_json(scope);
        let object = payload.as_object_mut().ok_or(Error::Integrity)?;
        object.insert("schema_id".into(), json!("hsk.engine_profile_mutation@1"));
        object.insert("request".into(), serde_json::to_value(&request).map_err(|_| Error::Integrity)?);
        object.insert("request_fingerprint".into(), json!(request_fingerprint));
        object.insert("before".into(), before.clone());
        object.insert("after".into(), after_value.clone());
        let event = NewKernelEvent::builder(
            request_key.clone(), scope.authenticated_session_id.to_string(),
            KernelEventType::EngineProfileMutationRecorded,
            KernelActor::System("engine_profiles".into()),
        )
        .aggregate("engine_profile_registry", fingerprint(&engine_profile_owner_json(scope)))
        .source_component("engine_profiles")
        .idempotency_key(request_key.clone())
        .payload(payload)
        .build().map_err(|_| Error::Integrity)?;
        let event = scoped_receipt_write(event, scope).map_err(|_| Error::ScopeDenied)?;
        let content = EngineProfileRegistryContent {
            owner_account_id: scope.owner_account_id.to_string(),
            actor_principal_id: scope.actor_principal_id.to_string(),
            authenticated_session_id: scope.authenticated_session_id.to_string(),
            access_space_id: scope.access_space_id.to_string(),
            workspace_id: workspace_record(scope),
            data: after_value.clone(),
            receipt_id: RecordId::new("kernel_event_ledger", event.event_id.clone()),
        };
        let bindings = EngineProfileMutationBindings {
            record: engine_profile_record(scope),
            event_record: RecordId::new("kernel_event_ledger", event.event_id.clone()),
            scope: exact_scope_bindings(scope),
            request_key,
            request_fingerprint,
            before,
            after: after_value,
            content,
            event,
        };
        let rows = self.storage.with_data_operation(|database| Box::pin(async move {
            database.query_values_at::<EngineProfileResultRow, _>(
                ENGINE_PROFILE_MUTATE_QUERY, bindings, 5,
            ).await
        })).await.map_err(|error| {
            if error.to_string().contains("ENGINE_PROFILE_CONFLICT") { Error::Conflict }
            else { Error::StorageUnavailable }
        })?;
        let [result] = rows.as_slice() else { return Err(Error::Integrity); };
        let result: EngineProfileRegistryV1 = serde_json::from_value(result.data.clone())
            .map_err(|_| Error::Integrity)?;
        result.validate()?;
        Ok(result)
    }
}
