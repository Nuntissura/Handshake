//! ModelRuntime registry projection and deterministic READY-model selector.
//!
//! Embedded SurrealDB owns durable artifact-to-adapter selection. The process-local
//! [`ModelCatalog`](crate::model_runtime::ModelCatalog) owns only current boot
//! readiness. This endpoint joins those authorities by artifact SHA-256; a
//! boot-scoped UUID is never used as restart identity.

use std::{collections::BTreeMap, path::Path, sync::Arc};

use axum::{
    extract::{Path as AxumPath, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::api::account_scope::RequestAccountScope;
use crate::{
    llm::{
        LlmClient, ModelRuntimeControlAction, ModelRuntimeControlReceipt,
        ModelRuntimeControlRequest, ModelRuntimeInspection, ModelRuntimeKvInspection,
        ModelRuntimeLoraInspection, ModelRuntimeSteeringInspection, ModelRuntimeValue,
        MODEL_RUNTIME_CONTROL_SCHEMA_VERSION,
    },
    model_runtime::{
        ModelCatalogEntry, ModelRegistryPersistenceError, ModelRuntimeRole,
        ModelRuntimeSelectionPurpose, PersistedActiveModelSelection, ScopedModelRegistryAuthority,
    },
    process_ledger::{ProcessLedgerError, ReclaimResourceScope},
    storage::surreal::{SurrealModelRegistryStore, SurrealProcessLedgerStore, SurrealStorage},
    swarm_orchestration::resource_scope::{ExactResourceScopeAttribution, ScopeDenied},
    workflows::{
        ModelSwapPriority, ModelSwapRequestV0_4, ModelSwapRequesterSubsystem,
        ModelSwapRequesterV0_4, ModelSwapRole, ModelSwapStrategy,
    },
};

pub const MODEL_RUNTIME_REGISTRY_PROJECTION_SCHEMA_ID: &str =
    "hsk.model_runtime_registry_projection@3";
pub const MODEL_RUNTIME_REGISTRY_ROUTE: &str = "/model-runtime/registry";
pub const MODEL_RUNTIME_SELECTION_ROUTE: &str = "/model-runtime/selection";
pub const MODEL_RUNTIME_CONTROL_ROUTE: &str = "/model-runtime/control";
pub const MODEL_RUNTIME_PROCESS_OWNERSHIP_ROUTE: &str =
    "/model-runtime/process-ownership/:process_uuid";
pub const MODEL_RUNTIME_SELECTION_INVALID_CODE: &str = "MODEL_RUNTIME_SELECTION_INVALID";
pub const MODEL_RUNTIME_SELECTION_REJECTED_CODE: &str = "MODEL_RUNTIME_SELECTION_REJECTED";
pub const MODEL_RUNTIME_CONTROL_INVALID_CODE: &str = "MODEL_RUNTIME_CONTROL_INVALID";
pub const MODEL_RUNTIME_CONTROL_REJECTED_CODE: &str = "MODEL_RUNTIME_CONTROL_REJECTED";
pub const MODEL_RUNTIME_REGISTRY_INTEGRITY_ERROR_CODE: &str =
    "MODEL_RUNTIME_REGISTRY_INTEGRITY_ERROR";
pub const MODEL_RUNTIME_REGISTRY_UNAVAILABLE_CODE: &str = "MODEL_RUNTIME_REGISTRY_UNAVAILABLE";
/// HBR-PRIV-002 default-deny at the registry read boundary. The body carries
/// only the stable `ScopeDenied::reason_code`, never the withheld row.
pub const MODEL_RUNTIME_REGISTRY_SCOPE_DENIED_CODE: &str = "MODEL_RUNTIME_REGISTRY_SCOPE_DENIED";

/// Narrow route state for the model-runtime registry API.
///
/// Composition must pass the same embedded SurrealDB clone used by the exact
/// scoped authority exposed by `llm_client`. The mutation handlers independently
/// compare that authority's five fields with every authenticated request.
#[derive(Clone)]
pub struct ModelRuntimeRegistryApiState {
    surreal_storage: SurrealStorage,
    llm_client: Arc<dyn LlmClient>,
    request_authority: Option<crate::AccountBootstrapState>,
}

impl ModelRuntimeRegistryApiState {
    pub fn new(surreal_storage: SurrealStorage, llm_client: Arc<dyn LlmClient>) -> Self {
        Self {
            surreal_storage,
            llm_client,
            request_authority: None,
        }
    }

    /// Unbound states deny every HTTP request. Production composition supplies the real account
    /// authority and the same storage clone used by its issued sessions.
    pub fn with_account_bootstrap(mut self, authority: crate::AccountBootstrapState) -> Self {
        self.surreal_storage = authority.surreal.clone();
        self.request_authority = Some(authority);
        self
    }

    async fn authorize(
        &self,
        headers: &HeaderMap,
        scope: &RequestAccountScope,
        write: bool,
    ) -> Result<crate::api::authority::AuthorizedResourceContext, ModelRuntimeRegistryApiError> {
        use crate::api::authority::{
            check_local_session, decide_resource_request, login_is_over, login_refused, store_refusal_or_fault,
        };
        use crate::storage::surreal::resource_authority::{
            ResourceAction, ResourceAuthorityError, ResourceKind,
        };
        let deny = || ModelRuntimeRegistryApiError {
            status: StatusCode::FORBIDDEN,
            code: "HSK-403-PROTECTED-RESOURCE",
            detail: String::new(),
        };
        // A store that fails has refused nobody. The app takes a 403 for the end of its login.
        let store_answer = |operation: &'static str, error: &ResourceAuthorityError| {
            if store_refusal_or_fault(operation, error).0.is_server_error() {
                ModelRuntimeRegistryApiError::store_unavailable()
            } else {
                deny()
            }
        };
        let state = self.request_authority.as_ref().ok_or_else(deny)?;
        let session = check_local_session(state, headers).await.map_err(|error| match error {
            Some(error) if !login_refused(&error) => store_answer("model_runtime_registry.login", &error),
            _ => deny(),
        })?;
        let expected = scope.exact();
        if session.context.identity.account_id != expected.owner_account_id.as_uuid().to_string()
            || session.context.identity.principal_id != expected.actor_principal_id.as_uuid().to_string()
            || session.context.session_id != expected.authenticated_session_id.as_uuid().to_string()
            || session.context.identity.access_space_id != expected.access_space_id.as_uuid().to_string()
        {
            return Err(deny());
        }
        let runtime_authority = self.llm_client.scoped_model_registry_authority().ok_or_else(deny)?;
        if runtime_authority.scope() != expected {
            return Err(deny());
        }
        let resource = state.surreal.canonical_resource_locator(
            ResourceKind::Workspace, expected.workspace_id.as_str(),
        ).await.map_err(|error| store_answer("model_runtime_registry.workspace", &error))?.ok_or_else(deny)?;
        if resource.owner_account_id != surrealdb::types::RecordId::new(
            "local_accounts", session.context.identity.account_id.clone(),
        ) || resource.access_space_id != surrealdb::types::RecordId::new(
            "access_spaces", session.context.identity.access_space_id.clone(),
        ) || resource.external_resource_id != expected.workspace_id.as_str() {
            return Err(deny());
        }
        let authority = match decide_resource_request(
            &state.surreal, &state.capability_registry, headers,
            if write { "fs.write" } else { "fs.read" },
            ResourceKind::Workspace, expected.workspace_id.as_str(),
            if write { ResourceAction::Update } else { ResourceAction::Read },
        ).await {
            Ok(authority) => authority,
            Err(None) => return Err(deny()),
            Err(Some(error)) => {
                let answer = store_answer("model_runtime_registry.rights", &error);
                // The login can have ended since its check.
                if answer.status.is_server_error()
                    && login_is_over(&state.surreal, &session.session_token, &session.channel_binding_hash).await
                {
                    return Err(deny());
                }
                return Err(answer);
            }
        };
        if authority.account_id != expected.owner_account_id.as_uuid().to_string()
            || authority.principal_id != expected.actor_principal_id.as_uuid().to_string()
            || authority.session_id != expected.authenticated_session_id.as_uuid().to_string()
            || authority.access_space_id != expected.access_space_id.as_uuid().to_string()
        {
            return Err(deny());
        }
        Ok(authority)
    }

    async fn run_authorized<T>(
        &self,
        authority: &crate::api::authority::AuthorizedResourceContext,
        scope: &RequestAccountScope,
        operation: impl std::future::Future<Output = Result<T, ModelRuntimeRegistryApiError>>,
    ) -> Result<T, ModelRuntimeRegistryApiError> {
        use crate::kernel::KernelActor;
        let actor = match authority.actor_kind.as_str() {
            "operator" => KernelActor::Operator(authority.actor_id.clone()),
            "system" => KernelActor::System(authority.actor_id.clone()),
            "session_broker" => KernelActor::SessionBroker(authority.actor_id.clone()),
            "model_adapter" => KernelActor::ModelAdapter(authority.actor_id.clone()),
            "toolgate" => KernelActor::ToolGate(authority.actor_id.clone()),
            "validation_runner" => KernelActor::ValidationRunner(authority.actor_id.clone()),
            "promotion_gate" => KernelActor::PromotionGate(authority.actor_id.clone()),
            _ => return Err(ModelRuntimeRegistryApiError {
                status: StatusCode::FORBIDDEN,
                code: "HSK-403-PROTECTED-RESOURCE",
                detail: String::new(),
            }),
        };
        self.surreal_storage.with_record_user_scope(
            authority.record_user_scope.clone(),
            crate::storage::surreal::event_ledger::with_loom_session_receipt(
                actor, scope.exact().workspace_id.as_str().to_owned(), operation,
            ),
        ).await
    }    fn model_catalog(&self) -> Option<Arc<crate::model_runtime::ModelCatalog>> {
        self.llm_client.model_catalog()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ModelRuntimeRegistryRowState {
    Live,
    Dormant,
}

/// One operator-readable durable registry row joined to current boot state.
///
/// `last_observed_runtime_model_id` is intentionally absent. A dormant row has
/// no current live identity, even though the durable registry retains the last
/// observation for audit/recovery.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ModelRuntimeActionAvailability {
    pub enabled: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

impl ModelRuntimeActionAvailability {
    fn disabled(reason: impl Into<String>) -> Self {
        Self {
            enabled: false,
            reason: Some(reason.into()),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ModelRuntimeRegistryRow {
    pub artifact_sha256: String,
    pub artifact_locator: String,
    pub display_label: String,
    pub selected_adapter: String,
    pub selection_revision: u64,
    pub selection_audit_event_ref: String,
    pub runtime_role: ModelRuntimeRole,
    pub default_selectable: bool,
    pub runtime_state: ModelRuntimeRegistryRowState,
    pub active_purposes: Vec<ModelRuntimeSelectionPurpose>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_selection_revision: Option<u64>,
    pub selected: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub live_model_id: Option<String>,
    pub canonical_artifact_path: ModelRuntimeValue<String>,
    pub kv_cache: ModelRuntimeValue<ModelRuntimeKvInspection>,
    pub lora_stack: ModelRuntimeValue<Vec<ModelRuntimeLoraInspection>>,
    pub active_steering: ModelRuntimeValue<Vec<ModelRuntimeSteeringInspection>>,
    pub process_ownership_ledger_link: ModelRuntimeValue<String>,
    pub tokens_per_second: ModelRuntimeValue<f64>,
    pub vram_resident_bytes: ModelRuntimeValue<u64>,
    pub last_call_at_utc: ModelRuntimeValue<String>,
    pub last_call_age_seconds: ModelRuntimeValue<u64>,
    pub engine_internals: ModelRuntimeValue<Value>,
    pub quiesce_action: ModelRuntimeActionAvailability,
    pub unload_action: ModelRuntimeActionAvailability,
    pub compatible_adapter_swap_action: ModelRuntimeActionAvailability,
    pub inspect_engine_internals_action: ModelRuntimeActionAvailability,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ModelRuntimeRegistryProjection {
    pub schema_id: String,
    pub generated_at_utc: DateTime<Utc>,
    pub catalog_revision: u64,
    pub rows: Vec<ModelRuntimeRegistryRow>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub selection_receipt_ref: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ModelRuntimeProcessOwnershipRecord {
    pub schema_id: String,
    pub process_uuid: Uuid,
    pub os_pid: Option<i64>,
    pub engine_kind: String,
    pub started_at_utc: DateTime<Utc>,
    pub stopped_at_utc: Option<DateTime<Utc>>,
    pub exit_code: Option<i32>,
    pub stop_reason: Option<String>,
    pub model_artifact_sha256: Option<String>,
    pub owner_role: String,
    pub owner_wp: Option<String>,
    pub sandbox_adapter_id: Option<String>,
}

#[derive(Debug, Serialize)]
struct ModelRuntimeRegistryErrorBody {
    error: &'static str,
    detail: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct SelectReadyModelRequest {
    request_id: Uuid,
    expected_selection_revision: u64,
    target_model_id: String,
    actor: String,
    reason: String,
}

#[derive(Debug)]
struct ModelRuntimeRegistryApiError {
    status: StatusCode,
    code: &'static str,
    detail: String,
}

impl ModelRuntimeRegistryApiError {
    fn integrity(_detail: impl Into<String>) -> Self {
        Self {
            status: StatusCode::INTERNAL_SERVER_ERROR,
            code: MODEL_RUNTIME_REGISTRY_INTEGRITY_ERROR_CODE,
            detail: "the model runtime registry failed a consistency check".to_owned(),
        }
    }

    fn bad_request(code: &'static str, detail: impl Into<String>) -> Self {
        Self {
            status: StatusCode::BAD_REQUEST,
            code,
            detail: detail.into(),
        }
    }

    fn store_unavailable() -> Self {
        Self {
            status: StatusCode::SERVICE_UNAVAILABLE,
            code: MODEL_RUNTIME_REGISTRY_UNAVAILABLE_CODE,
            detail: "the scoped model registry authority is unavailable".to_owned(),
        }
    }

    fn process_ownership_unavailable() -> Self {
        Self {
            status: StatusCode::SERVICE_UNAVAILABLE,
            code: MODEL_RUNTIME_REGISTRY_UNAVAILABLE_CODE,
            detail: "scoped process ownership inspection is unavailable".to_owned(),
        }
    }

    fn process_not_found() -> Self {
        Self {
            status: StatusCode::NOT_FOUND,
            code: MODEL_RUNTIME_REGISTRY_UNAVAILABLE_CODE,
            detail: "the requested process ownership record is unavailable".to_owned(),
        }
    }

    fn conflict(detail: impl Into<String>) -> Self {
        Self {
            status: StatusCode::CONFLICT,
            code: MODEL_RUNTIME_SELECTION_REJECTED_CODE,
            detail: detail.into(),
        }
    }

    fn control_rejected() -> Self {
        Self {
            status: StatusCode::CONFLICT,
            code: MODEL_RUNTIME_CONTROL_REJECTED_CODE,
            detail: "the model runtime control request was rejected".to_owned(),
        }
    }

    fn mutation_authority_unavailable() -> Self {
        Self {
            status: StatusCode::SERVICE_UNAVAILABLE,
            code: MODEL_RUNTIME_REGISTRY_UNAVAILABLE_CODE,
            detail: "request-scoped model runtime mutation authority is unavailable".to_owned(),
        }
    }
}

impl From<ModelRegistryPersistenceError> for ModelRuntimeRegistryApiError {
    fn from(error: ModelRegistryPersistenceError) -> Self {
        // HBR-PRIV-002/004: a scope denial is a 403 carrying only the stable
        // reason code. It must not fall into the generic arm below, which
        // renders the full error string.
        if let ModelRegistryPersistenceError::ScopeDenied(denied) = &error {
            return Self {
                status: StatusCode::FORBIDDEN,
                code: MODEL_RUNTIME_REGISTRY_SCOPE_DENIED_CODE,
                detail: denied.reason_code().to_owned(),
            };
        }
        let status = match &error {
            ModelRegistryPersistenceError::AuthorityUnavailable(_)
            | ModelRegistryPersistenceError::Storage(_) => StatusCode::SERVICE_UNAVAILABLE,
            _ => StatusCode::INTERNAL_SERVER_ERROR,
        };
        Self {
            status,
            code: MODEL_RUNTIME_REGISTRY_UNAVAILABLE_CODE,
            detail: if status == StatusCode::SERVICE_UNAVAILABLE {
                "the scoped model registry authority is unavailable".to_owned()
            } else {
                "the scoped model registry request was rejected".to_owned()
            },
        }
    }
}

impl IntoResponse for ModelRuntimeRegistryApiError {
    fn into_response(self) -> Response {
        if self.code == "HSK-403-PROTECTED-RESOURCE" {
            return crate::api::authority::constant_denial().into_response();
        }
        (
            self.status,
            Json(ModelRuntimeRegistryErrorBody {
                error: self.code,
                detail: self.detail,
            }),
        )
            .into_response()
    }
}

async fn list_registry(
    State(state): State<ModelRuntimeRegistryApiState>,
    headers: HeaderMap,
    scope: RequestAccountScope,
) -> Result<Json<ModelRuntimeRegistryProjection>, ModelRuntimeRegistryApiError> {
    let authority = state.authorize(&headers, &scope, false).await?;
    state.run_authorized(&authority, &scope,
        list_registry_authorized(State(state.clone()), scope.clone())).await
}

async fn get_process_ownership_record(
    State(state): State<ModelRuntimeRegistryApiState>,
    headers: HeaderMap,
    scope: RequestAccountScope,
    path: AxumPath<Uuid>,
) -> Result<Json<ModelRuntimeProcessOwnershipRecord>, ModelRuntimeRegistryApiError> {
    let authority = state.authorize(&headers, &scope, false).await?;
    state.run_authorized(&authority, &scope,
        get_process_ownership_record_authorized(State(state.clone()), scope.clone(), path)).await
}

async fn control_model_runtime(
    State(state): State<ModelRuntimeRegistryApiState>,
    headers: HeaderMap,
    scope: RequestAccountScope,
    request: Json<ModelRuntimeControlRequest>,
) -> Result<Json<ModelRuntimeControlReceipt>, ModelRuntimeRegistryApiError> {
    let authority = state.authorize(&headers, &scope, true).await?;    if matches!(&request.0.action, ModelRuntimeControlAction::SwapCompatibleAdapter { .. })
        && authority.actor_kind != "operator"
    {
        return Err(ModelRuntimeRegistryApiError {
            status: StatusCode::FORBIDDEN,
            code: "HSK-403-PROTECTED-RESOURCE",
            detail: String::new(),
        });
    }
    state.run_authorized(&authority, &scope,
        control_model_runtime_authorized(State(state.clone()), scope.clone(), request)).await
}

async fn select_ready_model(
    State(state): State<ModelRuntimeRegistryApiState>,
    headers: HeaderMap,
    scope: RequestAccountScope,
    Json(mut request): Json<SelectReadyModelRequest>,
) -> Result<Json<ModelRuntimeRegistryProjection>, ModelRuntimeRegistryApiError> {
    let authority = state.authorize(&headers, &scope, true).await?;
    if authority.actor_kind != "operator" {
        return Err(ModelRuntimeRegistryApiError {
            status: StatusCode::FORBIDDEN,
            code: "HSK-403-PROTECTED-RESOURCE",
            detail: String::new(),
        });
    }
    request.actor = authority.actor_id.clone();
    state.run_authorized(&authority, &scope,
        select_ready_model_authorized(State(state.clone()), scope.clone(), Json(request))).await
}
async fn list_registry_authorized(
    State(state): State<ModelRuntimeRegistryApiState>,
    scope: RequestAccountScope,
) -> Result<Json<ModelRuntimeRegistryProjection>, ModelRuntimeRegistryApiError> {
    Ok(Json(build_registry_projection(&state, &scope).await?))
}

async fn get_process_ownership_record_authorized(
    State(state): State<ModelRuntimeRegistryApiState>,
    scope: RequestAccountScope,
    AxumPath(process_uuid): AxumPath<Uuid>,
) -> Result<Json<ModelRuntimeProcessOwnershipRecord>, ModelRuntimeRegistryApiError> {
    let resource_scope = process_ledger_scope(scope.exact());
    let inspection = SurrealProcessLedgerStore::new(state.surreal_storage.clone())
        .inspect_ownership_by_process_uuid(&resource_scope, process_uuid)
        .await
        .map_err(process_ownership_error)?
        .ok_or_else(ModelRuntimeRegistryApiError::process_not_found)?;
    if inspection.process_uuid != process_uuid || inspection.resource_scope != resource_scope {
        return Err(ModelRuntimeRegistryApiError::integrity(
            "ProcessLedger ownership projection disagrees with the exact request",
        ));
    }
    let exit_code = inspection
        .exit_code
        .map(i32::try_from)
        .transpose()
        .map_err(|_| {
            ModelRuntimeRegistryApiError::integrity(
                "ProcessLedger ownership exit code is outside the API range",
            )
        })?;
    Ok(Json(ModelRuntimeProcessOwnershipRecord {
        schema_id: "hsk.model_runtime_process_ownership@1".to_owned(),
        process_uuid: inspection.process_uuid,
        os_pid: inspection.os_pid.map(i64::from),
        engine_kind: inspection.engine_kind.as_str().to_owned(),
        started_at_utc: inspection.started_at,
        stopped_at_utc: inspection.stopped_at,
        exit_code,
        stop_reason: inspection.stop_reason,
        model_artifact_sha256: inspection.model_artifact_sha256,
        owner_role: inspection.owner_role,
        owner_wp: inspection.owner_wp,
        sandbox_adapter_id: inspection.sandbox_adapter_id,
    }))
}

fn process_ownership_error(error: ProcessLedgerError) -> ModelRuntimeRegistryApiError {
    match error {
        ProcessLedgerError::Store(detail)
            if detail.starts_with("ProcessLedger ownership inspection failed closed:") =>
        {
            ModelRuntimeRegistryApiError::integrity(detail)
        }
        ProcessLedgerError::InvalidConfig(detail) => {
            ModelRuntimeRegistryApiError::integrity(detail)
        }
        _ => ModelRuntimeRegistryApiError::process_ownership_unavailable(),
    }
}

fn registry_authority(
    state: &ModelRuntimeRegistryApiState,
    scope: &RequestAccountScope,
) -> ScopedModelRegistryAuthority {
    ScopedModelRegistryAuthority::new(
        SurrealModelRegistryStore::new(state.surreal_storage.clone()),
        scope.exact().clone(),
    )
}

fn llm_registry_authority_for_request(
    state: &ModelRuntimeRegistryApiState,
    scope: &RequestAccountScope,
) -> Result<ScopedModelRegistryAuthority, ModelRuntimeRegistryApiError> {
    let authority = state
        .llm_client
        .scoped_model_registry_authority()
        .ok_or_else(ModelRuntimeRegistryApiError::mutation_authority_unavailable)?;
    authorize_mutation_scope(authority.scope(), scope.exact())?;
    Ok(authority)
}

fn authorize_mutation_scope(
    authority_scope: &ExactResourceScopeAttribution,
    request_scope: &ExactResourceScopeAttribution,
) -> Result<(), ModelRuntimeRegistryApiError> {
    if authority_scope == request_scope {
        return Ok(());
    }
    Err(ModelRuntimeRegistryApiError::from(
        ModelRegistryPersistenceError::ScopeDenied(ScopeDenied::ExactAttributionMismatch),
    ))
}

fn process_ledger_scope(scope: &ExactResourceScopeAttribution) -> ReclaimResourceScope {
    ReclaimResourceScope {
        account_uuid: scope.owner_account_id.as_uuid(),
        actor_uuid: scope.actor_principal_id.as_uuid(),
        session_uuid: scope.authenticated_session_id.as_uuid(),
        workspace_id: scope.workspace_id.as_str().to_owned(),
        access_space_uuid: scope.access_space_id.as_uuid(),
    }
}

async fn build_registry_projection(
    state: &ModelRuntimeRegistryApiState,
    scope: &RequestAccountScope,
) -> Result<ModelRuntimeRegistryProjection, ModelRuntimeRegistryApiError> {
    let generated_at_utc = Utc::now();
    // The authority owns both the injected store clone and the exact
    // authenticated five-field scope. Provider reads bind that scope on every
    // durable row and fail closed on malformed or mixed-attribution results.
    let authority = registry_authority(state, scope);
    let durable_rows = authority
        .store()
        .list_recoverable(authority.scope())
        .await?;
    let active_selections = authority
        .store()
        .list_active_selections(authority.scope())
        .await?;
    let process_ledger = SurrealProcessLedgerStore::new(state.surreal_storage.clone());
    let process_scope = process_ledger_scope(scope.exact());
    // Compute the application/default selection receipt, but defer the
    // absent-selection integrity error until AFTER the structural catalog vs
    // durable-authority checks below. Reporting "selection receipt is absent"
    // first would mask more fundamental registry corruption (duplicate SHA,
    // adapter/capability drift, orphaned catalog rows, uncommitted READY
    // observation), leaving those fail-closed guards unreachable whenever no
    // application/default has been selected yet.
    let selection_receipt_ref = active_selections
        .iter()
        .find(|selection| selection.purpose == ModelRuntimeSelectionPurpose::ApplicationDefault)
        .map(|selection| {
            format!(
                "eventledger://kernel/{}",
                selection.selection_updated_event_id
            )
        });
    let mut active_by_artifact = BTreeMap::<String, Vec<PersistedActiveModelSelection>>::new();
    let mut active_by_purpose = BTreeMap::new();
    for active in active_selections {
        if active.runtime_role != active.purpose.runtime_role() {
            return Err(ModelRuntimeRegistryApiError::integrity(format!(
                "active purpose {} carries runtime role {}",
                active.purpose.as_str(),
                active.runtime_role.as_str()
            )));
        }
        if active_by_purpose
            .insert(active.purpose, active.artifact_sha256)
            .is_some()
        {
            return Err(ModelRuntimeRegistryApiError::integrity(format!(
                "active purpose {} appears more than once",
                active.purpose.as_str()
            )));
        }
        active_by_artifact
            .entry(hex::encode(active.artifact_sha256))
            .or_default()
            .push(active);
    }
    let catalog = state.model_catalog();
    let catalog_revision = catalog
        .as_ref()
        .map(|catalog| catalog.runtime_availability_revision())
        .unwrap_or(0);
    let live_entries = catalog
        .as_ref()
        .map(|catalog| catalog.list())
        .unwrap_or_default();

    let mut ready_adapter_counts = BTreeMap::<String, usize>::new();
    for entry in live_entries.iter().filter(|entry| entry.ready) {
        *ready_adapter_counts
            .entry(entry.runtime_binding.clone())
            .or_default() += 1;
    }

    let mut catalog_by_artifact = BTreeMap::<String, ModelCatalogEntry>::new();
    for entry in live_entries {
        validate_catalog_sha256(&entry.artifact_sha256)?;
        if catalog_by_artifact
            .insert(entry.artifact_sha256.clone(), entry)
            .is_some()
        {
            return Err(ModelRuntimeRegistryApiError::integrity(
                "multiple catalog entries claim the same artifact SHA-256",
            ));
        }
    }

    let mut rows = Vec::with_capacity(durable_rows.len());
    for durable in durable_rows {
        let artifact_sha256 = hex::encode(durable.artifact_sha256);
        let catalog_entry = catalog_by_artifact.remove(&artifact_sha256);
        if let Some(entry) = catalog_entry.as_ref() {
            let expected_adapter = durable.runtime_binding.adapter_id();
            if entry.runtime_binding != expected_adapter {
                return Err(ModelRuntimeRegistryApiError::integrity(format!(
                    "catalog adapter `{}` disagrees with durable adapter `{expected_adapter}` for artifact {artifact_sha256}",
                    entry.runtime_binding
                )));
            }
            if entry.supports_embedding != durable.declared_capabilities.supports_embedding
                || entry.embedding_dimension != durable.declared_capabilities.embedding_dimension
            {
                return Err(ModelRuntimeRegistryApiError::integrity(format!(
                    "catalog embedding capability ({}/{:?}) disagrees with durable embedding capability ({}/{:?}) for artifact {artifact_sha256}",
                    entry.supports_embedding,
                    entry.embedding_dimension,
                    durable.declared_capabilities.supports_embedding,
                    durable.declared_capabilities.embedding_dimension
                )));
            }
            if entry.runtime_role != durable.runtime_role
                || entry.default_selectable != durable.runtime_role.default_selectable()
            {
                return Err(ModelRuntimeRegistryApiError::integrity(format!(
                    "catalog runtime role {:?} / default_selectable {} disagrees with durable runtime role {:?} for artifact {artifact_sha256}",
                    entry.runtime_role, entry.default_selectable, durable.runtime_role
                )));
            }
            if entry.ready {
                let durable_model_id = durable.last_observed_runtime_model_id.to_string();
                if entry.model_id != durable_model_id {
                    return Err(ModelRuntimeRegistryApiError::integrity(format!(
                        "READY catalog model id `{}` was not committed as the durable last-observed model id `{durable_model_id}` for artifact {artifact_sha256}",
                        entry.model_id
                    )));
                }
                let durable_label = durable.base_model_tag.as_str();
                if entry.base_model_tag != durable_label || entry.display_name != durable_label {
                    return Err(ModelRuntimeRegistryApiError::integrity(format!(
                        "READY catalog label `{}` / display `{}` disagrees with durable last-observed label `{durable_label}` for artifact {artifact_sha256}",
                        entry.base_model_tag, entry.display_name
                    )));
                }
            }
        }

        let ready = catalog_entry.as_ref().is_some_and(|entry| entry.ready);
        let runtime_state = if ready {
            ModelRuntimeRegistryRowState::Live
        } else {
            ModelRuntimeRegistryRowState::Dormant
        };
        let active_for_artifact = active_by_artifact
            .remove(&artifact_sha256)
            .unwrap_or_default();
        if active_for_artifact
            .iter()
            .any(|active| active.runtime_role != durable.runtime_role)
        {
            return Err(ModelRuntimeRegistryApiError::integrity(format!(
                "active purpose role disagrees with durable registry role for artifact {artifact_sha256}"
            )));
        }
        let active_purposes = active_for_artifact
            .iter()
            .map(|active| active.purpose)
            .collect::<Vec<_>>();
        let selected = active_purposes.contains(&ModelRuntimeSelectionPurpose::ApplicationDefault);
        let active_selection_revision = active_for_artifact
            .first()
            .map(|active| active.selection_revision);
        let live_model_id = catalog_entry
            .as_ref()
            .filter(|entry| entry.ready)
            .map(|entry| entry.model_id.clone());
        let control_capabilities = live_model_id
            .as_deref()
            .map(|model_id| {
                state
                    .llm_client
                    .model_runtime_control_capabilities(model_id)
            })
            .unwrap_or_default();
        let ready_adapter_siblings = ready_adapter_counts
            .get(durable.runtime_binding.adapter_id())
            .copied()
            .unwrap_or_default()
            .saturating_sub(usize::from(ready));
        let unavailable_reason = if ready {
            "live runtime inspection did not return this field".to_owned()
        } else {
            "artifact is not READY in the current boot".to_owned()
        };
        let inspection = live_model_id
            .as_deref()
            .map(|model_id| state.llm_client.inspect_model_runtime(model_id))
            .unwrap_or_else(|| ModelRuntimeInspection::unavailable(unavailable_reason.clone()));
        let canonical_artifact_path = catalog_entry
            .as_ref()
            .filter(|entry| entry.ready)
            .map(|entry| canonical_artifact_path(&entry.artifact_path))
            .unwrap_or_else(|| ModelRuntimeValue::unavailable(unavailable_reason.clone()));
        let process_ownership_ledger_link = process_ledger
            .inspect_latest_ownership_by_artifact(&process_scope, &artifact_sha256)
            .await
            .map_err(|_| {
                ModelRuntimeRegistryApiError::integrity(
                    "the exact-scope ProcessLedger ownership projection failed verification",
                )
            })?
            .map(|ownership| {
                ModelRuntimeValue::available(format!(
                    "process-ownership-ledger://process/{}",
                    ownership.process_uuid
                ))
            })
            .unwrap_or_else(|| {
                ModelRuntimeValue::unavailable(
                    "no exact-scope ProcessLedger ownership row exists for this artifact",
                )
            });
        let inspect_engine_internals_action = match &inspection.engine_internals {
            ModelRuntimeValue::Available { .. } => ModelRuntimeActionAvailability {
                enabled: true,
                reason: None,
            },
            ModelRuntimeValue::Unavailable { reason } => {
                ModelRuntimeActionAvailability::disabled(reason.clone())
            }
        };
        let last_call_age_seconds = last_call_age(&inspection.last_call_at_utc, &generated_at_utc);
        rows.push(ModelRuntimeRegistryRow {
            artifact_sha256,
            artifact_locator: durable.artifact_locator,
            display_label: durable.base_model_tag.as_str().to_owned(),
            selected_adapter: durable.runtime_binding.adapter_id().to_owned(),
            selection_revision: durable.selection_revision,
            selection_audit_event_ref: format!(
                "eventledger://kernel/{}",
                durable.selection_updated_event_id
            ),
            runtime_role: durable.runtime_role,
            default_selectable: durable.runtime_role.default_selectable(),
            runtime_state,
            active_purposes,
            active_selection_revision,
            selected,
            live_model_id,
            canonical_artifact_path,
            kv_cache: inspection.kv_cache,
            lora_stack: inspection.lora_stack,
            active_steering: inspection.active_steering,
            process_ownership_ledger_link,
            tokens_per_second: inspection.tokens_per_second,
            vram_resident_bytes: inspection.vram_resident_bytes,
            last_call_at_utc: inspection.last_call_at_utc,
            last_call_age_seconds,
            engine_internals: inspection.engine_internals,
            quiesce_action: if ready && control_capabilities.quiesce {
                ModelRuntimeActionAvailability {
                    enabled: true,
                    reason: None,
                }
            } else {
                ModelRuntimeActionAvailability::disabled(if ready {
                    "the current LLM client cannot receipt runtime quiesce".to_owned()
                } else {
                    unavailable_reason.clone()
                })
            },
            unload_action: if !ready {
                ModelRuntimeActionAvailability::disabled(unavailable_reason.clone())
            } else if !control_capabilities.unload {
                ModelRuntimeActionAvailability::disabled(
                    "the current runtime has no matching embedded lifecycle authority",
                )
            } else if selected {
                ModelRuntimeActionAvailability::disabled(
                    "the active application/default model must be rebound before unload",
                )
            } else if ready_adapter_siblings != 0 {
                ModelRuntimeActionAvailability::disabled(format!(
                    "shared {} runtime still owns {ready_adapter_siblings} other READY model(s)",
                    durable.runtime_binding.adapter_id()
                ))
            } else {
                ModelRuntimeActionAvailability {
                    enabled: true,
                    reason: None,
                }
            },
            compatible_adapter_swap_action: if !ready {
                ModelRuntimeActionAvailability::disabled(unavailable_reason.clone())
            } else if !control_capabilities.swap_compatible_adapter {
                ModelRuntimeActionAvailability::disabled(
                    "the current runtime lacks lifecycle, durable ledger, or selection-rebind authority",
                )
            } else if ready_adapter_siblings != 0 {
                ModelRuntimeActionAvailability::disabled(format!(
                    "shared {} runtime still owns {ready_adapter_siblings} other READY model(s)",
                    durable.runtime_binding.adapter_id()
                ))
            } else {
                ModelRuntimeActionAvailability {
                    enabled: true,
                    reason: None,
                }
            },
            inspect_engine_internals_action,
        });
    }

    if let Some((artifact_sha256, _)) = catalog_by_artifact.first_key_value() {
        return Err(ModelRuntimeRegistryApiError::integrity(format!(
            "catalog artifact {artifact_sha256} has no durable model registry row"
        )));
    }
    if let Some((artifact_sha256, active)) = active_by_artifact.first_key_value() {
        return Err(ModelRuntimeRegistryApiError::integrity(format!(
            "active purpose {} references absent registry artifact {artifact_sha256}",
            active
                .first()
                .map(|selection| selection.purpose.as_str())
                .unwrap_or("unknown")
        )));
    }

    // Deferred (see the receipt computation above): only after the structural
    // catalog/durable-authority integrity guards have passed do we require that
    // an application/default selection exists.
    let selection_receipt_ref = selection_receipt_ref.ok_or_else(|| {
        ModelRuntimeRegistryApiError::integrity(
            "the scoped application/default selection receipt is absent",
        )
    })?;

    Ok(ModelRuntimeRegistryProjection {
        schema_id: MODEL_RUNTIME_REGISTRY_PROJECTION_SCHEMA_ID.to_owned(),
        generated_at_utc,
        catalog_revision,
        rows,
        selection_receipt_ref: Some(selection_receipt_ref),
    })
}

async fn control_model_runtime_authorized(
    State(state): State<ModelRuntimeRegistryApiState>,
    scope: RequestAccountScope,
    Json(request): Json<ModelRuntimeControlRequest>,
) -> Result<Json<ModelRuntimeControlReceipt>, ModelRuntimeRegistryApiError> {
    if request.schema_version != MODEL_RUNTIME_CONTROL_SCHEMA_VERSION {
        return Err(ModelRuntimeRegistryApiError::bad_request(
            MODEL_RUNTIME_CONTROL_INVALID_CODE,
            format!(
                "unsupported model runtime control schema {}; expected {}",
                request.schema_version, MODEL_RUNTIME_CONTROL_SCHEMA_VERSION
            ),
        ));
    }
    if request.request_id.is_nil() {
        return Err(ModelRuntimeRegistryApiError::bad_request(
            MODEL_RUNTIME_CONTROL_INVALID_CODE,
            "request_id must be a non-nil stable UUID",
        ));
    }
    bounded_token_with_code(
        MODEL_RUNTIME_CONTROL_INVALID_CODE,
        "model_id",
        &request.model_id,
        128,
    )?;
    if request.timeout_ms == 0 || request.timeout_ms > 30_000 {
        return Err(ModelRuntimeRegistryApiError::bad_request(
            MODEL_RUNTIME_CONTROL_INVALID_CODE,
            "timeout_ms must be in 1..=30000",
        ));
    }
    if let ModelRuntimeControlAction::SwapCompatibleAdapter { target_adapter } = &request.action {
        bounded_token_with_code(
            MODEL_RUNTIME_CONTROL_INVALID_CODE,
            "target_adapter",
            target_adapter,
            64,
        )?;
        if request.expected_selection_revision.is_none() {
            return Err(ModelRuntimeRegistryApiError::bad_request(
                MODEL_RUNTIME_CONTROL_INVALID_CODE,
                "expected_selection_revision is required for adapter swap CAS",
            ));
        }
    }
    let llm_authority = llm_registry_authority_for_request(&state, &scope)?;
    registry_authority(&state, &scope)
        .store()
        .ensure_authority_available(scope.exact())
        .await
        .map_err(ModelRuntimeRegistryApiError::from)?;
    llm_authority
        .store()
        .ensure_authority_available(llm_authority.scope())
        .await
        .map_err(ModelRuntimeRegistryApiError::from)?;
    state
        .llm_client
        .control_model_runtime(request)
        .await
        .map(Json)
        .map_err(|_| ModelRuntimeRegistryApiError::control_rejected())
}

fn last_call_age(value: &ModelRuntimeValue<String>, now: &DateTime<Utc>) -> ModelRuntimeValue<u64> {
    let ModelRuntimeValue::Available { value } = value else {
        return ModelRuntimeValue::unavailable(
            "last-call time is unavailable, so elapsed time cannot be computed",
        );
    };
    let observed = match DateTime::parse_from_rfc3339(value) {
        Ok(value) => value.with_timezone(&Utc),
        Err(_) => return ModelRuntimeValue::unavailable("last-call time is not valid RFC3339"),
    };
    let elapsed = now.signed_duration_since(observed).num_seconds();
    if elapsed < 0 {
        ModelRuntimeValue::unavailable("last-call time is in the future")
    } else {
        ModelRuntimeValue::available(elapsed as u64)
    }
}

async fn select_ready_model_authorized(
    State(state): State<ModelRuntimeRegistryApiState>,
    scope: RequestAccountScope,
    Json(request): Json<SelectReadyModelRequest>,
) -> Result<Json<ModelRuntimeRegistryProjection>, ModelRuntimeRegistryApiError> {
    if request.request_id.is_nil() {
        return Err(ModelRuntimeRegistryApiError::bad_request(
            MODEL_RUNTIME_SELECTION_INVALID_CODE,
            "request_id must be a non-nil stable UUID",
        ));
    }
    let target_model_id = bounded_token("target_model_id", &request.target_model_id, 128)?;
    let actor = bounded_token("actor", &request.actor, 128)?;
    let reason = bounded_token("reason", &request.reason, 512)?;
    let llm_authority = llm_registry_authority_for_request(&state, &scope)?;
    llm_authority
        .store()
        .ensure_authority_available(llm_authority.scope())
        .await
        .map_err(ModelRuntimeRegistryApiError::from)?;
    // Complete every fallible exact-scope authority, projection, lifecycle,
    // role, artifact and revision check before considering a runtime mutation.
    let mut projection = build_registry_projection(&state, &scope).await?;
    let current_row = projection
        .rows
        .iter()
        .find(|row| row.selected)
        .ok_or_else(|| {
            ModelRuntimeRegistryApiError::integrity(
                "the scoped application/default selection is absent",
            )
        })?;
    let current_model_id = current_row.live_model_id.clone().ok_or_else(|| {
        ModelRuntimeRegistryApiError::conflict(
            "the scoped application/default does not resolve to a READY current-boot model",
        )
    })?;
    let current_selection_revision = current_row.active_selection_revision.ok_or_else(|| {
        ModelRuntimeRegistryApiError::integrity(
            "the scoped application/default selection revision is absent",
        )
    })?;
    let possible_committed_retry = request
        .expected_selection_revision
        .checked_add(1)
        .is_some_and(|committed_revision| committed_revision == current_selection_revision)
        && current_model_id == target_model_id;
    if current_selection_revision != request.expected_selection_revision
        && !possible_committed_retry
    {
        return Err(ModelRuntimeRegistryApiError::conflict(
            "the model selection revision changed before this request",
        ));
    }
    if state.llm_client.selected_model_id() != current_model_id {
        return Err(ModelRuntimeRegistryApiError::integrity(format!(
            "current router projection disagrees with the scoped application/default `{current_model_id}`"
        )));
    }
    let target_row = projection
        .rows
        .iter()
        .find(|row| row.live_model_id.as_deref() == Some(target_model_id))
        .ok_or_else(|| {
            ModelRuntimeRegistryApiError::conflict(format!(
                "CX-MM-001: target model {target_model_id} is not a current READY registry row"
            ))
        })?;
    if target_row.runtime_state != ModelRuntimeRegistryRowState::Live
        || !target_row.default_selectable
    {
        return Err(ModelRuntimeRegistryApiError::conflict(format!(
            "CX-MM-001: target model {target_model_id} has runtime role {:?} and is not eligible as the default completion model",
            target_row.runtime_role
        )));
    }
    let target_artifact: [u8; 32] = hex::decode(&target_row.artifact_sha256)
        .ok()
        .and_then(|bytes| bytes.try_into().ok())
        .ok_or_else(|| {
            ModelRuntimeRegistryApiError::integrity(
                "the target registry artifact identity is malformed",
            )
        })?;
    let request_id = request.request_id.to_string();
    let state_ref =
        format!("model-runtime-selection://current/{current_model_id}/target/{target_model_id}");
    let state_hash = format!(
        "{:x}",
        Sha256::digest(
            format!(
                "{current_model_id}\n{target_model_id}\n{request_id}\n{}\n",
                request.expected_selection_revision
            )
            .as_bytes()
        )
    );
    let mut metadata = BTreeMap::<String, Value>::new();
    metadata.insert("actor".to_owned(), json!(actor));
    metadata.insert("surface".to_owned(), json!("native_model_runtime_panel"));
    metadata.insert("selection_request_id".to_owned(), json!(request_id.clone()));
    metadata.insert(
        "expected_selection_revision".to_owned(),
        json!(request.expected_selection_revision),
    );
    let swap = ModelSwapRequestV0_4 {
        schema_version: "hsk.model_swap@0.4".to_owned(),
        request_id: request_id.clone(),
        current_model_id,
        target_model_id: target_model_id.to_owned(),
        role: ModelSwapRole::Orchestrator,
        priority: ModelSwapPriority::Normal,
        reason: reason.to_owned(),
        swap_strategy: ModelSwapStrategy::KeepHotSwap,
        state_persist_refs: vec![state_ref],
        state_hash,
        context_compile_ref: format!("model-runtime-panel://selection/{request_id}"),
        max_vram_mb: 0,
        max_ram_mb: 0,
        timeout_ms: 10_000,
        requester: ModelSwapRequesterV0_4 {
            subsystem: ModelSwapRequesterSubsystem::Ui,
            job_id: None,
            wp_id: Some("WP-1-Multi-Model-Orchestration-Lifecycle-Telemetry-v1".to_owned()),
            mt_id: Some("MT-014".to_owned()),
        },
        metadata: Some(metadata),
    };
    state.llm_client.swap_model(swap).await.map_err(|_| {
        ModelRuntimeRegistryApiError::conflict(
            "the model selection CAS or runtime mutation was rejected",
        )
    })?;

    let committed = llm_authority
        .store()
        .list_active_selections(llm_authority.scope())
        .await
        .map_err(ModelRuntimeRegistryApiError::from)?
        .into_iter()
        .find(|selection| selection.purpose == ModelRuntimeSelectionPurpose::ApplicationDefault)
        .ok_or_else(|| {
            ModelRuntimeRegistryApiError::integrity(
                "the committed application/default selection is absent",
            )
        })?;
    if committed.artifact_sha256 != target_artifact
        || committed.selection_revision != request.expected_selection_revision.saturating_add(1)
    {
        return Err(ModelRuntimeRegistryApiError::integrity(
            "the committed application/default selection does not match the request CAS",
        ));
    }
    let selection_receipt_ref = format!(
        "eventledger://kernel/{}",
        committed.selection_updated_event_id
    );

    for row in &mut projection.rows {
        let becomes_selected = row.live_model_id.as_deref() == Some(target_model_id);
        row.selected = becomes_selected;
        row.active_purposes
            .retain(|purpose| *purpose != ModelRuntimeSelectionPurpose::ApplicationDefault);
        if becomes_selected {
            row.active_purposes
                .push(ModelRuntimeSelectionPurpose::ApplicationDefault);
            row.active_selection_revision = Some(committed.selection_revision);
        } else if row.active_purposes.is_empty() {
            row.active_selection_revision = None;
        }
    }
    projection.generated_at_utc = Utc::now();
    projection.selection_receipt_ref = Some(selection_receipt_ref);
    Ok(Json(projection))
}

fn bounded_token<'a>(
    field: &'static str,
    value: &'a str,
    max_len: usize,
) -> Result<&'a str, ModelRuntimeRegistryApiError> {
    bounded_token_with_code(MODEL_RUNTIME_SELECTION_INVALID_CODE, field, value, max_len)
}

fn bounded_token_with_code<'a>(
    code: &'static str,
    field: &'static str,
    value: &'a str,
    max_len: usize,
) -> Result<&'a str, ModelRuntimeRegistryApiError> {
    let value = value.trim();
    if value.is_empty() || value.len() > max_len || value.chars().any(char::is_control) {
        return Err(ModelRuntimeRegistryApiError::bad_request(
            code,
            format!("{field} must be non-empty, control-free, and at most {max_len} bytes"),
        ));
    }
    Ok(value)
}

fn validate_catalog_sha256(artifact_sha256: &str) -> Result<(), ModelRuntimeRegistryApiError> {
    if artifact_sha256.len() != 64
        || !artifact_sha256
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    {
        return Err(ModelRuntimeRegistryApiError::integrity(format!(
            "catalog artifact SHA-256 is not 64 lowercase hexadecimal characters: `{artifact_sha256}`"
        )));
    }
    Ok(())
}

fn canonical_artifact_path(path: &str) -> ModelRuntimeValue<String> {
    let path = Path::new(path);
    match std::fs::canonicalize(path) {
        Ok(canonical) => ModelRuntimeValue::available(canonical.to_string_lossy().into_owned()),
        Err(_) => {
            ModelRuntimeValue::unavailable("catalog artifact path could not be canonicalized")
        }
    }
}

pub fn routes(state: ModelRuntimeRegistryApiState) -> Router {
    Router::new()
        .route(MODEL_RUNTIME_REGISTRY_ROUTE, get(list_registry))
        .route(
            MODEL_RUNTIME_PROCESS_OWNERSHIP_ROUTE,
            get(get_process_ownership_record),
        )
        .route(MODEL_RUNTIME_SELECTION_ROUTE, post(select_ready_model))
        .route(MODEL_RUNTIME_CONTROL_ROUTE, post(control_model_runtime))
        .with_state(state)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::swarm_orchestration::resource_scope::{
        AccessSpaceRef, ActorPrincipalId, AuthenticatedSessionRef, OwnerAccountId,
        WorkspaceScopeRef,
    };

    fn exact_scope(workspace: &str) -> ExactResourceScopeAttribution {
        ExactResourceScopeAttribution {
            owner_account_id: OwnerAccountId::mint(),
            actor_principal_id: ActorPrincipalId::mint(),
            authenticated_session_id: AuthenticatedSessionRef::mint(),
            access_space_id: AccessSpaceRef::mint(),
            workspace_id: WorkspaceScopeRef::new(workspace).expect("valid test workspace"),
        }
    }

    #[test]
    fn durable_authority_errors_do_not_cross_the_http_boundary() {
        let canary = "private-storage-detail-canary";
        let error = ModelRuntimeRegistryApiError::from(ModelRegistryPersistenceError::Storage(
            canary.to_owned(),
        ));
        assert_eq!(error.status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(error.code, MODEL_RUNTIME_REGISTRY_UNAVAILABLE_CODE);
        assert!(!error.detail.contains(canary));

        let integrity = ModelRuntimeRegistryApiError::integrity(canary);
        assert_eq!(integrity.status, StatusCode::INTERNAL_SERVER_ERROR);
        assert!(!integrity.detail.contains(canary));
    }

    #[test]
    fn unbound_mutation_and_process_inspection_fail_closed() {
        let mutation = ModelRuntimeRegistryApiError::mutation_authority_unavailable();
        assert_eq!(mutation.status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(mutation.code, MODEL_RUNTIME_REGISTRY_UNAVAILABLE_CODE);

        let process = ModelRuntimeRegistryApiError::process_ownership_unavailable();
        assert_eq!(process.status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(process.code, MODEL_RUNTIME_REGISTRY_UNAVAILABLE_CODE);
    }

    #[test]
    fn mutation_scope_requires_all_five_exact_fields() {
        let authority = exact_scope("model-runtime-api-scope");
        let denied = [
            ExactResourceScopeAttribution {
                owner_account_id: OwnerAccountId::mint(),
                ..authority.clone()
            },
            ExactResourceScopeAttribution {
                actor_principal_id: ActorPrincipalId::mint(),
                ..authority.clone()
            },
            ExactResourceScopeAttribution {
                authenticated_session_id: AuthenticatedSessionRef::mint(),
                ..authority.clone()
            },
            ExactResourceScopeAttribution {
                access_space_id: AccessSpaceRef::mint(),
                ..authority.clone()
            },
            ExactResourceScopeAttribution {
                workspace_id: WorkspaceScopeRef::new("model-runtime-api-other")
                    .expect("valid counterfactual workspace"),
                ..authority.clone()
            },
        ];
        assert!(authorize_mutation_scope(&authority, &authority).is_ok());
        for request in denied {
            let error = authorize_mutation_scope(&authority, &request)
                .expect_err("one-field mismatch must fail closed");
            assert_eq!(error.status, StatusCode::FORBIDDEN);
            assert_eq!(error.code, MODEL_RUNTIME_REGISTRY_SCOPE_DENIED_CODE);
            assert_eq!(
                error.detail,
                ScopeDenied::ExactAttributionMismatch.reason_code()
            );
        }
    }

    #[test]
    fn selection_request_requires_stable_request_and_cas_identity() {
        let request_id = Uuid::now_v7();
        let body = json!({
            "request_id": request_id,
            "expected_selection_revision": 7,
            "target_model_id": "model-target",
            "actor": "operator",
            "reason": "explicit operator selection"
        });
        let first: SelectReadyModelRequest =
            serde_json::from_value(body.clone()).expect("complete selection request");
        let retry: SelectReadyModelRequest =
            serde_json::from_value(body).expect("stable retry request");
        assert_eq!(first.request_id, retry.request_id);
        assert_eq!(first.expected_selection_revision, 7);
        assert_eq!(retry.expected_selection_revision, 7);

        let missing_request_id = json!({
            "expected_selection_revision": 7,
            "target_model_id": "model-target",
            "actor": "operator",
            "reason": "missing identity"
        });
        assert!(serde_json::from_value::<SelectReadyModelRequest>(missing_request_id).is_err());
        let missing_cas = json!({
            "request_id": request_id,
            "target_model_id": "model-target",
            "actor": "operator",
            "reason": "missing CAS"
        });
        assert!(serde_json::from_value::<SelectReadyModelRequest>(missing_cas).is_err());
        let ambiguous_retry = json!({
            "request_id": request_id,
            "expected_selection_revision": 7,
            "target_model_id": "model-target",
            "actor": "operator",
            "reason": "ambiguous envelope",
            "replacement_request_id": Uuid::now_v7()
        });
        assert!(serde_json::from_value::<SelectReadyModelRequest>(ambiguous_retry).is_err());
    }
}


pub fn engine_profile_routes(state: crate::AppState) -> Router {
    Router::new()
        .route(
            "/workspaces/:workspace_id/engine-profiles",
            get(engine_profiles_list).post(engine_profiles_mutate),
        )
        .route_layer(axum::middleware::from_fn_with_state(
            state.clone(), crate::api::authority::require_authenticated_session,
        ))
        .with_state(state)
}

type EngineProfileApiError = (StatusCode, Json<Value>);

fn engine_profile_api_error(error: crate::model_runtime::EngineProfileError) -> EngineProfileApiError {
    use crate::model_runtime::EngineProfileError as Error;
    let status = match &error {
        Error::InvalidProfile(_) | Error::FingerprintMismatch => StatusCode::BAD_REQUEST,
        Error::Conflict => StatusCode::CONFLICT,
        Error::ProfileUnavailable => StatusCode::NOT_FOUND,
        Error::ScopeDenied => StatusCode::FORBIDDEN,
        Error::CapacityExceeded => StatusCode::PAYLOAD_TOO_LARGE,
        Error::Integrity => StatusCode::INTERNAL_SERVER_ERROR,
        Error::StorageUnavailable => StatusCode::SERVICE_UNAVAILABLE,
    };
    let mut body = json!({"error": error.to_string()});
    if let Error::InvalidProfile(detail) = &error { body["detail"] = json!(detail); }
    (status, Json(body))
}

async fn engine_profile_authority(
    state: &crate::AppState,
    headers: &axum::http::HeaderMap,
    workspace_id: &str,
    write: bool,
) -> Result<(
    crate::api::authority::AuthorizedResourceContext,
    ExactResourceScopeAttribution,
), EngineProfileApiError> {
    use crate::storage::surreal::resource_authority::{ResourceAction, ResourceKind};
    use crate::swarm_orchestration::resource_scope::{
        AccessSpaceRef, ActorPrincipalId, AuthenticatedSessionRef, OwnerAccountId, WorkspaceScopeRef,
    };
    let authority = crate::api::authority::authorize_request(
        state, headers, if write { "fs.write" } else { "fs.read" },
        ResourceKind::Workspace, workspace_id,
        if write { ResourceAction::Update } else { ResourceAction::Read },
    ).await?;
    let parse = |value: &str| -> Result<Uuid, EngineProfileApiError> {
        let value = Uuid::parse_str(value)
            .map_err(|_| crate::api::authority::constant_denial())?;
        if value.is_nil() { return Err(crate::api::authority::constant_denial()); }
        Ok(value)
    };
    let scope = ExactResourceScopeAttribution {
        owner_account_id: OwnerAccountId::from_uuid(parse(&authority.account_id)?),
        actor_principal_id: ActorPrincipalId::from_uuid(parse(&authority.principal_id)?),
        authenticated_session_id: AuthenticatedSessionRef::from_uuid(parse(&authority.session_id)?),
        access_space_id: AccessSpaceRef::from_uuid(parse(&authority.access_space_id)?),
        workspace_id: WorkspaceScopeRef::new(workspace_id.to_owned())
            .map_err(|_| crate::api::authority::constant_denial())?,
    };
    Ok((authority, scope))
}

async fn engine_profile_run_scoped<T>(
    state: &crate::AppState,
    authority: &crate::api::authority::AuthorizedResourceContext,
    workspace_id: &str,
    operation: impl std::future::Future<Output = T>,
) -> T {
    let actor = match authority.actor_kind.as_str() {
        "system" => crate::kernel::KernelActor::System(authority.actor_id.clone()),
        "session_broker" => crate::kernel::KernelActor::SessionBroker(authority.actor_id.clone()),
        "model_adapter" => crate::kernel::KernelActor::ModelAdapter(authority.actor_id.clone()),
        "toolgate" => crate::kernel::KernelActor::ToolGate(authority.actor_id.clone()),
        "validationrunner" => crate::kernel::KernelActor::ValidationRunner(authority.actor_id.clone()),
        "promotiongate" => crate::kernel::KernelActor::PromotionGate(authority.actor_id.clone()),
        _ => crate::kernel::KernelActor::Operator(authority.actor_id.clone()),
    };
    state.surreal.with_record_user_scope(
        authority.record_user_scope.clone(),
        crate::storage::surreal::event_ledger::with_loom_session_receipt(
            actor, workspace_id.to_owned(), operation,
        ),
    ).await
}

async fn engine_profiles_list(
    State(state): State<crate::AppState>,
    AxumPath(workspace_id): AxumPath<String>,
    headers: axum::http::HeaderMap,
) -> Result<Json<crate::model_runtime::EngineProfileRegistryV1>, EngineProfileApiError> {
    let (authority, scope) = engine_profile_authority(&state, &headers, &workspace_id, false).await?;
    let store = SurrealModelRegistryStore::new(state.surreal.clone());
    engine_profile_run_scoped(
        &state, &authority, &workspace_id, store.list_engine_profiles(&scope),
    ).await.map(Json).map_err(engine_profile_api_error)
}

async fn engine_profiles_mutate(
    State(state): State<crate::AppState>,
    AxumPath(workspace_id): AxumPath<String>,
    headers: axum::http::HeaderMap,
    Json(request): Json<crate::model_runtime::EngineProfileMutationRequestV1>,
) -> Result<Json<crate::model_runtime::EngineProfileRegistryV1>, EngineProfileApiError> {
    let (authority, scope) = engine_profile_authority(&state, &headers, &workspace_id, true).await?;
    request.validate().map_err(engine_profile_api_error)?;
    let store = SurrealModelRegistryStore::new(state.surreal.clone());
    engine_profile_run_scoped(
        &state, &authority, &workspace_id, store.mutate_engine_profile(&scope, request),
    ).await.map(Json).map_err(engine_profile_api_error)
}
