//! WP-1 MT-012: Operator chat/launch work-surface HTTP routes.
//!
//! This is the NEW backend launch seam the MT-012 pre-implementation review (F9)
//! requires: no prior `api/*` route reached the sanctioned coordinator launch
//! authority (only read routes + the forbidden legacy Tauri IPC). The launch route
//! resolves ONLY through [`OperatorChatLaunchService`]: process-backed lanes call
//! `SwarmCoordinator::spawn_session`, and SUBAGENT calls the coordinator no-OS
//! subagent lane helper. Both fail closed when the coordinator has no
//! `ModelLaneStore`.
//!
//! Like `model_access`, this router owns a dedicated state (not `AppState`) so it
//! is route-testable without a full `AppState`. The launch service (which needs a
//! live `SwarmCoordinator`) is injected via [`OperatorChatState::with_launch_service`];
//! when absent the launch route reports `503 launch_not_wired` (production wires
//! the live coordinator singleton — a follow-on to this MT).

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use axum::{
    extract::{Path, Query, State},
    http::{HeaderMap, StatusCode},
    routing::{get, post, put},
    Extension, Json, Router,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use uuid::Uuid;

use crate::api::account_scope::RequestAccountScope;
use crate::api::own_chat_session::{is_chat_session_id, may_name_session, own_chat_session_id};
use crate::flight_recorder::{EventFilter, FlightRecorder, FlightRecorderEvent, RecorderError};
use crate::model_runtime::built_in_profile::{catalog_binding, standard_profile, CONTEXT_LENGTH_UNKNOWN, HAS_ENGINE_PROFILE};
use crate::model_runtime::catalog::ModelCatalog;
use crate::model_runtime::model_folder;
use crate::model_runtime::cloud::{
    enumerate_cli_bridge_with_probe, enumerate_cloud_access, CliBridgeAuthStatus,
    CliBridgeAuthStatusProbe, CliBridgeProvider, InMemoryAccessRegistry, ProviderAccessRegistry,
    ProviderAccessStatus,
};
use crate::storage::ModelSessionState;
use crate::swarm_orchestration::model_lane::{ModelLaneStore, NewModelLaneSelectionAudit};
use crate::swarm_orchestration::operator_chat::{
    OPERATOR_CHAT_FAILED_SINGLE_RUN_REASON, OPERATOR_CHAT_FAILED_SINGLE_RUN_REVOKED_BY,
    OperatorChatCloudRow, OperatorChatError, OperatorChatLaneKind, OperatorChatLaunchRequest,
    OperatorChatLaunchService, OperatorChatModelInventory, OperatorChatModelRow,
    OperatorChatRoutingCancelRequest,
    OperatorChatRoutingLifecycleRequest, OperatorChatSelection, OperatorChatSessionRow,
    OperatorChatSingleRunCloudLaunchRequest, OperatorChatSingleRunCloudRevokeRequest,
    OperatorChatSubagentRow, RoutingApprovalCandidate, ValidatorRouteDecision,
    ValidatorStageReviewRequest,
};
#[cfg(feature = "runtime-full")]
use crate::swarm_orchestration::operator_chat::OperatorRoutingAnswer;
use crate::swarm_orchestration::resource_scope::ExactResourceScopeAttribution;
use crate::workflows::{SessionRegistry, SessionSchedulerConfig};

type ApiError = (StatusCode, Json<Value>);
#[derive(Deserialize)]
#[serde(from = "OperatorChatLaunchBody")]
struct ScopedOperatorChatLaunchRequest {
    request: OperatorChatLaunchRequest,
    local_execution_revisions: Option<(i64, i64)>,
    validator_runner: Option<ValidatorRunnerLaunch>,
    previous_run_id: Option<String>,
    launch_id: Option<Uuid>,
}

/// The fields of [`OperatorChatLaunchRequest`] and of the route. An unknown field is refused, because a misspelt
/// `validator_runner` would start an ordinary session; serde cannot do that together with `flatten`.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct OperatorChatLaunchBody {
    #[serde(default)] engine_profile: Option<crate::model_runtime::EngineProfileSnapshotV1>,
    lane_kind: OperatorChatLaneKind,
    model_id: String,
    #[serde(default)] cloud_provider: Option<String>,
    #[serde(default)] cli_provider: Option<String>,
    working_dir: String,
    #[serde(default)] worktree_id: Option<String>,
    prompt: String,
    owner_session_id: String,
    #[serde(default)] work_packet_id: Option<String>,
    #[serde(default)] micro_task_id: Option<String>,
    #[serde(default)] local_execution_revisions: Option<(i64, i64)>,
    #[serde(default, deserialize_with = "given")] validator_runner: Option<ValidatorRunnerLaunch>,
    /// The chat run of the same login that the prompt continues. The backend reads the earlier messages itself.
    #[serde(default)] previous_run_id: Option<String>,
    /// A new id that the client chose. With it the same login can read and stop the answer while it is written.
    #[serde(default)] launch_id: Option<Uuid>,
}

/// Starts the session as the validator runner of the run `run_id`, not as a chat.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
#[cfg_attr(not(feature = "runtime-full"), allow(dead_code))]
struct ValidatorRunnerLaunch {
    run_id: String,
    #[serde(default)] lifetime_seconds: Option<u64>,
}

impl From<OperatorChatLaunchBody> for ScopedOperatorChatLaunchRequest {
    fn from(body: OperatorChatLaunchBody) -> Self {
        Self {
            request: OperatorChatLaunchRequest {
                engine_profile: body.engine_profile,
                lane_kind: body.lane_kind,
                model_id: body.model_id,
                cloud_provider: body.cloud_provider,
                cli_provider: body.cli_provider,
                working_dir: body.working_dir,
                worktree_id: body.worktree_id,
                prompt: body.prompt,
                owner_session_id: body.owner_session_id,
                work_packet_id: body.work_packet_id,
                micro_task_id: body.micro_task_id,
            },
            local_execution_revisions: body.local_execution_revisions,
            validator_runner: body.validator_runner,
            previous_run_id: body.previous_run_id,
            launch_id: body.launch_id,
        }
    }
}

/// Dedicated router state for the operator chat/launch surface.
#[derive(Clone)]
pub struct OperatorChatState {
    launch_service: Option<Arc<OperatorChatLaunchService>>,
    #[cfg(feature = "runtime-full")]
    account_bootstrap: Option<crate::AccountBootstrapState>,
    catalog: Option<Arc<ModelCatalog>>,
    cloud_registry: Arc<dyn ProviderAccessRegistry>,
    cli_auth_probe: Arc<dyn CliBridgeAuthStatusProbe>,
    cli_bridge_launchable_providers: BTreeSet<String>,
    recorder: Arc<dyn FlightRecorder>,
    session_registry: Arc<SessionRegistry>,
}

#[derive(Clone, Copy, Debug, Default)]
struct UnavailableOperatorChatCliAuthProbe;

impl CliBridgeAuthStatusProbe for UnavailableOperatorChatCliAuthProbe {
    fn auth_status(&self, _provider: CliBridgeProvider) -> CliBridgeAuthStatus {
        CliBridgeAuthStatus::Unavailable
    }
}

impl OperatorChatState {
    /// Construct the production router from its shared, scope-bound dependencies.
    pub fn with_production_dependencies(
        launch_service: Arc<OperatorChatLaunchService>,
        catalog: impl Into<Option<Arc<ModelCatalog>>>,
        cloud_registry: Arc<dyn ProviderAccessRegistry>,
        cli_auth_probe: Arc<dyn CliBridgeAuthStatusProbe>,
        cli_bridge_launchable_providers: impl IntoIterator<Item = String>,
        recorder: Arc<dyn FlightRecorder>,
        session_registry: Arc<SessionRegistry>,
    ) -> Self {
        Self {
            launch_service: Some(launch_service),
            #[cfg(feature = "runtime-full")]
            account_bootstrap: None,
            catalog: catalog.into(),
            cloud_registry,
            cli_auth_probe,
            cli_bridge_launchable_providers: cli_bridge_launchable_providers.into_iter().collect(),
            recorder,
            session_registry,
        }
    }

    /// Production default: enumeration/selection serve without a local catalog and
    /// an in-memory (all-unavailable) cloud registry until the app wires the live
    /// model registry, cloud vault, and coordinator singleton. Launch is not wired
    /// here (`503 launch_not_wired`) because it needs the live `SwarmCoordinator`.
    pub fn production() -> Self {
        Self {
            launch_service: None,
            #[cfg(feature = "runtime-full")]
            account_bootstrap: None,
            catalog: None,
            cloud_registry: Arc::new(InMemoryAccessRegistry::new()),
            cli_auth_probe: Arc::new(UnavailableOperatorChatCliAuthProbe),
            cli_bridge_launchable_providers: BTreeSet::new(),
            recorder: Arc::new(NoopOperatorChatRecorder),
            session_registry: Arc::new(SessionRegistry::new(SessionSchedulerConfig::default())),
        }
    }

    #[cfg(feature = "runtime-full")]
    pub fn with_account_bootstrap(mut self, bootstrap: crate::AccountBootstrapState) -> Self {
        self.account_bootstrap = Some(bootstrap);
        self
    }

    pub fn with_launch_service(mut self, service: Arc<OperatorChatLaunchService>) -> Self {
        self.launch_service = Some(service);
        self
    }

    pub fn with_catalog(mut self, catalog: Arc<ModelCatalog>) -> Self {
        self.catalog = Some(catalog);
        self
    }

    pub fn with_cloud_registry(mut self, registry: Arc<dyn ProviderAccessRegistry>) -> Self {
        self.cloud_registry = registry;
        self
    }

    pub fn with_cli_bridge_auth_probe(mut self, probe: Arc<dyn CliBridgeAuthStatusProbe>) -> Self {
        self.cli_auth_probe = probe;
        self
    }

    pub fn with_cli_bridge_launchable_providers(
        mut self,
        providers: impl IntoIterator<Item = String>,
    ) -> Self {
        self.cli_bridge_launchable_providers = providers.into_iter().collect();
        self
    }

    pub fn with_recorder(mut self, recorder: Arc<dyn FlightRecorder>) -> Self {
        self.recorder = recorder;
        self
    }

    pub fn with_session_registry(mut self, registry: Arc<SessionRegistry>) -> Self {
        self.session_registry = registry;
        self
    }
}

/// Selection-decision audit request (spec 4.3.9.4.4). Distinct from launch.
#[derive(Debug, Deserialize)]
pub struct SelectionDecisionRequest {
    /// Canonical ModelLaneRun whose Locus owns this selection decision. The
    /// server resolves all remaining Locus fields from SurrealDB.
    pub run_id: String,
    pub selected_model_id: String,
    #[serde(default)]
    pub engine_profile: Option<crate::model_runtime::EngineProfileSnapshotV1>,
    #[serde(default)]
    pub lane_kind: Option<String>,
    #[serde(default)]
    pub model_id: Option<String>,
    #[serde(default)]
    pub cloud_provider: Option<String>,
    #[serde(default)]
    pub cli_provider: Option<String>,
    #[serde(default)]
    pub working_dir: Option<String>,
    #[serde(default)]
    pub worktree_id: Option<String>,
    #[serde(default = "default_actor")]
    pub actor: String,
    #[serde(default = "default_reason")]
    pub reason: String,
}

fn default_actor() -> String {
    "operator".to_string()
}

fn default_reason() -> String {
    "operator_chat_launch_selection".to_string()
}

pub fn routes(state: OperatorChatState) -> Router {
    Router::new()
        .route("/operator-chat/models", get(enumerate_models))
        .route("/operator-chat/selection", post(record_selection))
        .route("/operator-chat/launch", post(launch_session))
        .route(
            "/operator-chat/cloud/single-run/grant-launch",
            post(launch_single_run_cloud_consent),
        )
        .route(
            "/operator-chat/cloud/single-run/revoke",
            post(revoke_single_run_cloud_consent),
        )
        .route("/operator-chat/transcript/:run_id", get(fetch_transcript))
        .route(
            "/operator-chat/routing/lifecycle",
            post(execute_routing_lifecycle),
        )
        .route(
            "/operator-chat/routing/recover",
            post(recover_routing_lifecycle),
        )
        .route(
            "/operator-chat/routing/authority",
            post(complete_routing_authority),
        )
        .route(
            "/operator-chat/routing/cancel",
            post(cancel_routing_lifecycle),
        )
        // WP-1 MT-021 AC-3: read/set the LIVE model-session concurrency cap.
        // Mounted here because the coordinator singleton is only reachable
        // through this module's launch service.
        .route(
            "/operator-chat/swarm/max-concurrent",
            get(get_swarm_max_concurrent).put(set_swarm_max_concurrent),
        )
        .route("/operator-chat/swarm/budget", get(get_swarm_budget))
        .with_state(state)
}

/// Product router: every resource-bearing operation first extracts the exact
/// server-owned scope. Optional HTTP scope headers can only assert equality;
/// missing server authority and mismatches fail before handler side effects.
/// A `guard`ed route admits only the mounted session, before it parses the
/// request; the other handlers authorize their caller themselves.
pub fn scoped_routes(state: OperatorChatState) -> Router {
    use crate::storage::surreal::resource_authority::ResourceAction;
    let guard = |capability_id, action, route| {
        crate::api::authority::mounted_caller_only(
            state.account_bootstrap.clone(), capability_id, action, route,
        )
    };
    Router::new()
        .route(
            "/operator-chat/models",
            guard("fs.read", ResourceAction::Read, get(scoped_enumerate_models)),
        )
        .route(
            "/operator-chat/selection",
            guard("fs.write", ResourceAction::Create, post(scoped_record_selection)),
        )
        .route(
            "/operator-chat/launch",
            guard("fs.write", ResourceAction::Create, post(scoped_launch_session)),
        )
        .route(
            "/operator-chat/launch/:launch_id/answer",
            guard("fs.read", ResourceAction::Read, get(scoped_read_answer)),
        )
        .route(
            "/operator-chat/launch/:launch_id/stop",
            guard("fs.write", ResourceAction::Create, post(scoped_stop_launch)),
        )
        .route(
            "/operator-chat/validator-designation",
            guard("fs.write", ResourceAction::Create, post(scoped_designate_validator_runner)),
        )
        .route(
            "/operator-chat/artifact-approval",
            guard("fs.write", ResourceAction::Create, post(scoped_approve_artifact)),
        )
        .route(
            "/operator-chat/cloud/single-run/grant-launch",
            post(scoped_launch_single_run_cloud_consent),
        )
        .route(
            "/operator-chat/cloud/single-run/revoke",
            post(scoped_revoke_single_run_cloud_consent),
        )
        .route(
            "/operator-chat/transcript/:run_id",
            guard("fs.read", ResourceAction::Read, get(scoped_fetch_transcript)),
        )
        .route(
            "/operator-chat/earlier-chats",
            guard("fs.read", ResourceAction::Read, get(scoped_list_earlier_chats)),
        )
        .route(
            "/operator-chat/routing/waiting",
            guard("fs.read", ResourceAction::Read, get(scoped_list_waiting_stages)),
        )
        .route(
            "/operator-chat/routing/lifecycle",
            post(scoped_execute_routing_lifecycle),
        )
        .route(
            "/operator-chat/routing/recover",
            post(scoped_recover_routing_lifecycle),
        )
        .route(
            "/operator-chat/routing/authority",
            // The service proves these three rights of the login again before it stores anything.
            guard("fs.read", ResourceAction::Read,
                guard("fs.write", ResourceAction::Create,
                    guard("fs.write", ResourceAction::Update, post(scoped_complete_routing_authority)))),
        )
        .route(
            "/operator-chat/routing/validator-review",
            // The same three rights: the review ends the stage as the login of the request.
            guard("fs.read", ResourceAction::Read,
                guard("fs.write", ResourceAction::Create,
                    guard("fs.write", ResourceAction::Update, post(scoped_review_validator_stage)))),
        )
        .route(
            "/operator-chat/routing/cancel",
            post(scoped_cancel_routing_lifecycle),
        )
        .route(
            "/operator-chat/model-folder",
            guard("fs.read", ResourceAction::Read, get(scoped_read_model_folder)).merge(
                guard("fs.write", ResourceAction::Update, put(scoped_choose_model_folder)),
            ),
        )
        .route(
            "/operator-chat/model-folder/profile",
            guard("fs.write", ResourceAction::Create, post(scoped_prepare_model_profile)),
        )
        .route(
            "/operator-chat/swarm/max-concurrent",
            guard("fs.read", ResourceAction::Read, get(scoped_get_swarm_max_concurrent)).merge(
                guard("fs.write", ResourceAction::Update, put(scoped_set_swarm_max_concurrent)),
            ),
        )
        .route(
            "/operator-chat/swarm/budget",
            guard("fs.read", ResourceAction::Read, get(scoped_get_swarm_budget)),
        )
        .with_state(state)
}

/// MT-196: the folder of model files that the person chose, and which engine opens each model.
async fn scoped_read_model_folder(
    State(state): State<OperatorChatState>,
    scope: RequestAccountScope,
) -> Result<Json<Value>, ApiError> {
    require_operator_chat_exact_scope(&state, scope.exact())?;
    let catalog = state.catalog.clone();
    on_model_files(move || model_folder::view(catalog.as_deref())).await
}

#[derive(Deserialize)]
struct ModelFolderChoice {
    folder: String,
}

async fn scoped_choose_model_folder(
    State(state): State<OperatorChatState>,
    scope: RequestAccountScope,
    Json(choice): Json<ModelFolderChoice>,
) -> Result<Json<Value>, ApiError> {
    require_operator_chat_exact_scope(&state, scope.exact())?;
    let catalog = state.catalog.clone();
    on_model_files(move || {
        // A folder that is refused leaves the chosen one; the view says why.
        let refused = model_folder::set_folder(&choice.folder).err();
        let mut view = model_folder::view(catalog.as_deref());
        view.problem = refused.or(view.problem);
        view
    }).await
}

#[derive(Deserialize)]
struct ModelProfileChoice {
    model: String,
    engine: String,
}

/// The profile of a model of the folder with an engine. The client stores it with the profile registry.
async fn scoped_prepare_model_profile(
    State(state): State<OperatorChatState>,
    scope: RequestAccountScope,
    Json(choice): Json<ModelProfileChoice>,
) -> Result<Json<Value>, ApiError> {
    require_operator_chat_exact_scope(&state, scope.exact())?;
    let store = operator_chat_store(&state)?;
    let registry = crate::storage::surreal::SurrealModelRegistryStore::new(store.surreal_storage().clone())
        .list_engine_profiles(scope.exact()).await.map_err(|_| (
            StatusCode::SERVICE_UNAVAILABLE, Json(json!({"error": "engine_profile_registry_unavailable"})),
        ))?;
    let catalog = state.catalog.clone().ok_or_else(model_files_failed)?;
    on_model_files(move || {
        let stored: Vec<_> = registry.profiles.iter().filter(|definition| !definition.tombstoned)
            .filter_map(|definition| definition.head().ok().cloned()).collect();
        model_folder::prepare(&catalog, &choice.model, &choice.engine, &stored,
            |id| registry.profiles.iter().any(|definition| definition.profile_id == id))
    }).await
}

fn model_files_failed() -> ApiError {
    (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({"error": "model_files_unavailable"})))
}

/// Reading model files does not belong on the threads of the server.
async fn on_model_files<T: Serialize + Send + 'static>(
    read: impl FnOnce() -> T + Send + 'static,
) -> Result<Json<Value>, ApiError> {
    let answer = tokio::task::spawn_blocking(read).await.map_err(|_| model_files_failed())?;
    Ok(Json(json!(answer)))
}

async fn scoped_get_swarm_max_concurrent(
    state: State<OperatorChatState>,
    scope: RequestAccountScope,
) -> Result<Json<Value>, ApiError> {
    require_operator_chat_exact_scope(&state, scope.exact())?;
    get_swarm_max_concurrent(state).await
}

async fn scoped_get_swarm_budget(
    state: State<OperatorChatState>,
    scope: RequestAccountScope,
) -> Result<Json<Value>, ApiError> {
    require_operator_chat_exact_scope(&state, scope.exact())?;
    get_swarm_budget(state).await
}

async fn scoped_set_swarm_max_concurrent(
    state: State<OperatorChatState>,
    scope: RequestAccountScope,
    Extension(caller): Extension<crate::api::authority::AuthorizedResourceContext>,
    body: Json<SetMaxConcurrentBody>,
) -> Result<Json<Value>, ApiError> {
    require_operator_chat_exact_scope(&state, scope.exact())?;
    // A run limit: every login reads it, only the person at this computer changes it.
    if caller.actor_kind != "operator" {
        return Err((
            StatusCode::FORBIDDEN,
            Json(json!({"error": "Only the person at this computer changes the run limits."})),
        ));
    }
    set_swarm_max_concurrent(state, body).await
}

async fn scoped_enumerate_models(
    state: State<OperatorChatState>,
    scope: RequestAccountScope,
    Extension(caller): Extension<crate::api::authority::AuthorizedResourceContext>,
) -> Result<Json<Value>, ApiError> {
    require_operator_chat_exact_scope(&state, scope.exact())?;
    let store = operator_chat_store(&state)?;
    let profiles = crate::storage::surreal::SurrealModelRegistryStore::new(
        store.surreal_storage().clone(),
    ).list_engine_profiles(scope.exact()).await;
    let mut inventory = enumerate_inventory(&state).await;
    // The chat session of the caller has a field of its own; the chat sessions of others are nobody's choice.
    inventory.sessions.retain(|row| !is_chat_session_id(&row.session_id));
    inventory.own_session_id = Some(own_chat_session_id(scope.exact()));
    keep_sessions_of_the_workspace(
        &mut inventory.sessions, store.surreal_storage(), caller.record_user_scope, scope.exact(),
    ).await?;
    let catalog = state.catalog.clone();
    let mut inventory = tokio::task::spawn_blocking(move || {
        add_engine_profiles(&mut inventory, catalog.as_deref(), profiles);
        inventory
    }).await.map_err(|_| (
        StatusCode::INTERNAL_SERVER_ERROR, Json(json!({"error": "model_inventory_unavailable"})),
    ))?;
    if let Some(service) = state.launch_service.as_ref() {
        inventory.running_sessions = service.running_sessions(scope.exact());
    }
    Ok(Json(json!(inventory)))
}

/// The registry holds the model sessions of the whole program. Keeps those that `caller` may read and that
/// belong to the open workspace.
async fn keep_sessions_of_the_workspace(
    sessions: &mut Vec<OperatorChatSessionRow>,
    surreal: &crate::storage::surreal::SurrealStorage,
    caller: crate::storage::surreal::resource_authority::RecordUserScope,
    scope: &ExactResourceScopeAttribution,
) -> Result<(), ApiError> {
    let listed = sessions.iter().map(|row| row.session_id.clone()).collect();
    let database = crate::storage::surreal::SurrealDatabase::new(surreal.clone());
    let kept = match surreal
        .with_record_user_scope(
            caller.clone(),
            database.model_sessions_of_workspace(scope.workspace_id.as_str(), listed),
        )
        .await
    {
        Ok(kept) => kept,
        Err(error) => return Err(crate::api::authority::read_refusal_or_fault(
            surreal, &caller, "operator_chat.model_sessions", &error,
        ).await),
    };
    sessions.retain(|row| kept.contains(&row.session_id));
    Ok(())
}

/// Puts the engine profiles in front of the loaded models. A model of a built-in engine also stays in the list
/// without a profile: a routing stage can run it so, only a chat cannot. GenieX runs nothing without a profile, so
/// its models are not ready then, also when no profile could be read. That is a note as well.
/// A ready model of a built-in engine without a usable profile offers a standard one, or says why it cannot.
/// Reads the files of the models at the first call.
fn add_engine_profiles(
    inventory: &mut OperatorChatModelInventory,
    catalog: Option<&ModelCatalog>,
    profiles: Result<
        crate::model_runtime::EngineProfileRegistryV1,
        crate::model_runtime::EngineProfileError,
    >,
) {
    let without_profile = |local: &mut Vec<OperatorChatModelRow>| {
        for row in local {
            row.ready &= row.runtime_binding != "genie_x";
        }
    };
    let registry = match profiles {
        Ok(registry) => registry,
        Err(error) => {
            tracing::warn!(target: "handshake_core", %error, "model list without engine profiles");
            inventory.notes.push("engine_profiles_unavailable");
            without_profile(&mut inventory.local);
            return;
        }
    };
    inventory.active_engine_profile = registry.active;
    let mut rows = Vec::new();
    let mut profiled = BTreeSet::new();
    for definition in registry.profiles.iter().filter(|definition| !definition.tombstoned) {
        let Ok(snapshot) = definition.head() else {
            tracing::warn!(target: "handshake_core", "model list leaves out a damaged engine profile");
            if !inventory.notes.contains(&"engine_profile_damaged") {
                inventory.notes.push("engine_profile_damaged");
            }
            continue;
        };
        let runtime_binding = match snapshot.profile.engine {
            handshake_dexterity::Engine::GenieXQairt => "genie_x_qairt",
            handshake_dexterity::Engine::GenieXLlamaCpp => "genie_x_llama_cpp",
            engine => catalog_binding(engine),
        };
        let entry = catalog.and_then(|catalog| catalog.entry_for_engine_profile(&snapshot.profile));
        rows.push(OperatorChatModelRow {
            model_id: snapshot.profile.model.id.clone(),
            display_name: snapshot.profile.preset.name.clone(),
            runtime_binding: runtime_binding.to_string(),
            ready: entry.as_ref().is_some_and(|entry| entry.ready && entry.default_selectable
                && entry.runtime_role == crate::model_runtime::registry::ModelRuntimeRole::Completion),
            engine_profile: Some(snapshot.clone()),
            chat_requires_engine_profile: false,
            standard_engine_profile: None,
            no_engine_profile_reason: None,
        });
        profiled.extend(entry.map(|entry| entry.model_id));
    }
    inventory.local.retain(|row| row.runtime_binding != "genie_x" || !profiled.contains(&row.model_id));
    without_profile(&mut inventory.local);
    for row in inventory.local.iter_mut().filter(|row| row.ready) {
        if profiled.contains(&row.model_id) {
            row.no_engine_profile_reason = Some(HAS_ENGINE_PROFILE);
            continue;
        }
        let Some(entry) = catalog.and_then(|catalog| catalog.entry(&row.model_id)).filter(|entry| {
            entry.default_selectable
                && entry.runtime_role == crate::model_runtime::registry::ModelRuntimeRole::Completion
        }) else { continue; };
        match catalog.and_then(|catalog| catalog.built_in_model(&entry)) {
            Some(Ok(model)) => {
                let profile = standard_profile(&entry, &model,
                    |id| registry.profiles.iter().any(|definition| definition.profile_id == id));
                match crate::model_runtime::EngineProfileSnapshotV1::new(profile) {
                    Ok(snapshot) => row.standard_engine_profile = Some(snapshot),
                    // Only a context of one token leaves no room for an answer.
                    Err(_) => row.no_engine_profile_reason = Some(CONTEXT_LENGTH_UNKNOWN),
                }
            }
            Some(Err(reason)) => row.no_engine_profile_reason = Some(reason),
            None => {}
        }
    }
    rows.append(&mut inventory.local);
    inventory.local = rows;
}

/// A routing request, with the field `decision` when the product shall make the selecting decision.
#[derive(Deserialize)]
#[serde(try_from = "Value")]
struct RoutingLifecycleBody {
    request: OperatorChatRoutingLifecycleRequest,
    decision: Option<ValidatorRouteDecision>,
}

impl TryFrom<Value> for RoutingLifecycleBody {
    type Error = serde_json::Error;

    fn try_from(mut body: Value) -> Result<Self, Self::Error> {
        let decision = match body.as_object_mut() {
            Some(fields) => match fields.remove("decision") {
                Some(decision) => {
                    // The product fills both.
                    fields.entry("selecting_decision_id").or_insert_with(|| "".into());
                    fields.entry("authority").or_insert_with(|| json!({}));
                    Some(serde_json::from_value(decision)?)
                }
                None => None,
            },
            None => None,
        };
        Ok(Self { request: serde_json::from_value(body)?, decision })
    }
}

/// A model that the caller starts must not run under the chat session of somebody else.
fn refuse_foreign_chat_sessions<'a>(
    scope: &ExactResourceScopeAttribution,
    selections: impl IntoIterator<Item = &'a OperatorChatSelection>,
) -> Result<(), ApiError> {
    let own = selections.into_iter().all(|selection| {
        may_name_session(scope, &selection.owner_session) && may_name_session(scope, &selection.parent_session_id)
    });
    own.then_some(()).ok_or_else(|| invalid_owner("owner_session_not_registered"))
}

fn invalid_owner(code: &'static str) -> ApiError {
    (
        StatusCode::BAD_REQUEST,
        Json(json!({"error": "invalid_owner_session", "code": code})),
    )
}

async fn scoped_execute_routing_lifecycle(
    state: State<OperatorChatState>,
    scope: RequestAccountScope,
    headers: HeaderMap,
    Json(body): Json<RoutingLifecycleBody>,
) -> Result<Json<Value>, ApiError> {
    require_operator_chat_exact_scope(&state, scope.exact())?;
    let RoutingLifecycleBody { request, decision } = body;
    refuse_foreign_chat_sessions(scope.exact(), request.stages.iter().filter_map(|stage| stage.selection.as_ref()))?;
    let Some(decision) = decision else {
        return Box::pin(execute_routing_lifecycle(state, headers, Json(request))).await;
    };
    #[cfg(feature = "runtime-full")]
    {
        start_validator_route(state.0, scope.exact().clone(), headers, request, decision).await
    }
    #[cfg(not(feature = "runtime-full"))]
    {
        let _ = (headers, request, decision);
        Err((
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({"error": "role_authority_authentication_unavailable"})),
        ))
    }
}

/// The login of the request, and the service that has the validator routes.
#[cfg(feature = "runtime-full")]
async fn validator_route_login(state: &OperatorChatState, headers: &HeaderMap) -> Result<(
    crate::AccountBootstrapState,
    crate::storage::surreal::resource_authority::RoleAuthorityAuthInput,
    Arc<OperatorChatLaunchService>,
), ApiError> {
    let bootstrap = state.account_bootstrap.clone().ok_or_else(|| (
        StatusCode::SERVICE_UNAVAILABLE,
        Json(json!({"error": "role_authority_authentication_unavailable"})),
    ))?;
    let session = crate::api::authority::authenticated_session_credentials_bootstrap(&bootstrap, headers).await?;
    let authentication = crate::storage::surreal::resource_authority::RoleAuthorityAuthInput::new(
        session.session_token, session.channel_binding_hash,
    );
    Ok((bootstrap, authentication, routing_service(state)?))
}

/// Runs `review` in a task of its own: a caller who goes away must not stop a review that is already paid for.
#[cfg(feature = "runtime-full")]
async fn in_own_task(review: RoutingFuture<'static, Value, ApiError>) -> Result<Json<Value>, ApiError> {
    tokio::spawn(review).await.unwrap_or_else(|error| {
        tracing::error!(target: "handshake_core::operator_chat", %error, "the review of a validator route stopped");
        Err((StatusCode::INTERNAL_SERVER_ERROR, Json(json!({"error": "launch_failed_closed"}))))
    }).map(Json)
}

#[cfg(feature = "runtime-full")]
async fn start_validator_route(
    state: OperatorChatState,
    scope: ExactResourceScopeAttribution,
    headers: HeaderMap,
    request: OperatorChatRoutingLifecycleRequest,
    decision: ValidatorRouteDecision,
) -> Result<Json<Value>, ApiError> {
    use crate::storage::surreal::resource_authority::ResourceAction;
    let (bootstrap, authentication, service) = validator_route_login(&state, &headers).await?;
    in_own_task(Box::pin(async move {
        let start: RoutingFuture<'_, Result<Value, OperatorChatError>, OperatorChatError> = Box::pin(async {
            Ok(service.start_validator_route(&bootstrap, authentication, &scope, request, decision).await)
        });
        with_routing_request_authority(&state, &headers, ResourceAction::Create, start)
            .await?
            .map_err(designation_api_error)
    })).await
}

async fn scoped_review_validator_stage(
    state: State<OperatorChatState>,
    scope: RequestAccountScope,
    headers: HeaderMap,
    Json(request): Json<ValidatorStageReviewRequest>,
) -> Result<Json<Value>, ApiError> {
    require_operator_chat_exact_scope(&state, scope.exact())?;
    #[cfg(feature = "runtime-full")]
    {
        review_validator_stage(state.0, scope.exact().clone(), headers, request).await
    }
    #[cfg(not(feature = "runtime-full"))]
    {
        let _ = (headers, request);
        Err((
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({"error": "role_authority_authentication_unavailable"})),
        ))
    }
}

/// The designated runner reviews the candidate, and the stage ends with its report. The same request again reviews
/// nothing: it ends the stage when that is still open, and gets the same answer when it is done.
#[cfg(feature = "runtime-full")]
async fn review_validator_stage(
    state: OperatorChatState,
    scope: ExactResourceScopeAttribution,
    headers: HeaderMap,
    request: ValidatorStageReviewRequest,
) -> Result<Json<Value>, ApiError> {
    use crate::storage::surreal::resource_authority::ResourceAction;
    let (bootstrap, authentication, service) = validator_route_login(&state, &headers).await?;
    in_own_task(Box::pin(async move {
        let begin: RoutingFuture<'_, Result<_, OperatorChatError>, OperatorChatError> = Box::pin(async {
            Ok(service.begin_stage_review(&bootstrap, authentication.clone(), &scope, &request).await)
        });
        let mut turn = with_routing_request_authority(&state, &headers, ResourceAction::Update, begin)
            .await?
            .map_err(designation_api_error)?;
        if turn.reviews() {
            let review: RoutingFuture<'_, (), OperatorChatError> = Box::pin(
                service.review_stage(&bootstrap, authentication.clone(), &mut turn, request.criteria.clone()),
            );
            with_routing_request_authority(&state, &headers, ResourceAction::Create, review).await?;
        }
        if let Some((review, routing_request)) = turn.signed() {
            let body = RoutingAuthorityBody {
                execution_id: request.execution_id.clone(),
                stage_id: request.stage_id.clone(),
                message_id: None,
                candidate: None,
                routing_request,
            };
            let approval = RoutingApproval {
                state: &state,
                headers: &headers,
                bootstrap: &bootstrap,
                service: &service,
                authentication,
                body: &body,
            };
            let approved: RoutingFuture<'_, RoutingBatch, ApiError> =
                Box::pin(approval.approve(StageAnswer::Validator(&review)));
            let execution = match approved.await {
                Ok(batch) => batch.execution,
                // The stage can have ended with this review although the answer was lost.
                Err(error) => {
                    let ended: RoutingFuture<'_, Option<_>, OperatorChatError> =
                        Box::pin(service.execution_ended_by(&request.execution_id, &request.stage_id, &review));
                    match with_routing_request_authority(&state, &headers, ResourceAction::Update, ended).await {
                        Ok(Some(execution)) => execution,
                        _ if error.0 == StatusCode::BAD_REQUEST => return Err(approval_conflict(
                            "routing_stage_does_not_wait", "the stage does not wait for this review, or its lease has ended")),
                        _ => return Err(error),
                    }
                }
            };
            let answer = turn.ended(&execution);
            let answer = with_validator_runner(&state, &headers, &service, &execution, answer).await;
            turn.keep(answer);
        }
        turn.answer().map_err(launch_api_error)
    })).await
}

/// Adds the state of the validator runner of `execution`, which ends together with the execution. The result of the
/// execution stays the same when the runner cannot be ended, for example without the Create right.
async fn with_validator_runner(
    state: &OperatorChatState,
    headers: &HeaderMap,
    service: &OperatorChatLaunchService,
    execution: &crate::swarm_orchestration::routing_execution::ModelLaneRoutingExecutionState,
    mut answer: Value,
) -> Value {
    #[cfg(feature = "runtime-full")]
    if service.has_validator_route(&execution.execution_id) {
        let settle: RoutingFuture<'_, Option<Value>, OperatorChatError> =
            Box::pin(async { Ok(service.settle_validator_route(execution).await) });
        answer["validator_runner"] = with_routing_request_authority(state, headers,
            crate::storage::surreal::resource_authority::ResourceAction::Create, settle).await
            .ok().flatten().unwrap_or_else(|| json!({ "ended": false }));
    }
    #[cfg(not(feature = "runtime-full"))]
    let _ = (state, headers, service, execution, &mut answer);
    answer
}

async fn scoped_recover_routing_lifecycle(
    state: State<OperatorChatState>,
    scope: RequestAccountScope,
    headers: HeaderMap,
    request: Json<OperatorChatRoutingLifecycleRequest>,
) -> Result<Json<Value>, ApiError> {
    require_operator_chat_exact_scope(&state, scope.exact())?;
    refuse_foreign_chat_sessions(scope.exact(), request.stages.iter().filter_map(|stage| stage.selection.as_ref()))?;
    Box::pin(recover_routing_lifecycle(state, headers, request)).await
}

async fn scoped_complete_routing_authority(
    state: State<OperatorChatState>,
    scope: RequestAccountScope,
    headers: HeaderMap,
    request: Json<RoutingAuthorityBody>,
) -> Result<Json<Value>, ApiError> {
    require_operator_chat_exact_scope(&state, scope.exact())?;
    Box::pin(complete_routing_authority(state, headers, request)).await
}

async fn scoped_cancel_routing_lifecycle(
    state: State<OperatorChatState>,
    scope: RequestAccountScope,
    headers: HeaderMap,
    request: Json<OperatorChatRoutingCancelRequest>,
) -> Result<Json<Value>, ApiError> {
    require_operator_chat_exact_scope(&state, scope.exact())?;
    cancel_routing_lifecycle(state, headers, request).await
}

async fn scoped_record_selection(
    State(state): State<OperatorChatState>,
    scope: RequestAccountScope,
    Json(request): Json<SelectionDecisionRequest>,
) -> Result<Json<Value>, ApiError> {
    require_operator_chat_exact_scope(&state, scope.exact())?;
    let store = operator_chat_store(&state)?;
    validate_selection_engine_profile(&request, &store, scope.exact()).await?;
    store_selection_audit(&store, scope.exact(), request).await.map(Json)
}

/// Stores which model the caller chose for a run that exists.
async fn store_selection_audit(
    store: &ModelLaneStore,
    scope: &ExactResourceScopeAttribution,
    request: SelectionDecisionRequest,
) -> Result<Value, ApiError> {
    let selection_context = selection_context(&request);
    let replay = store.replay_run(&request.run_id).await.map_err(|_| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"error": "selection_audit_failed"})),
        )
    })?;
    let run = replay.run;
    let work_packet_id = run.work_packet_id.clone().ok_or_else(|| {
        (
            StatusCode::CONFLICT,
            Json(json!({"error": "selection_locus_incomplete"})),
        )
    })?;
    let micro_task_id = run.micro_task_id.clone().ok_or_else(|| {
        (
            StatusCode::CONFLICT,
            Json(json!({"error": "selection_locus_incomplete"})),
        )
    })?;
    let task_board_id = run.task_board_id.clone().ok_or_else(|| {
        (
            StatusCode::CONFLICT,
            Json(json!({"error": "selection_locus_incomplete"})),
        )
    })?;
    let audit_id = format!("selection-audit-{}", Uuid::now_v7());
    let audit = store
        .record_selection_audit_atomic(NewModelLaneSelectionAudit {
            audit_id: audit_id.clone(),
            run_id: run.run_id.clone(),
            selected_model_id: request.selected_model_id.clone(),
            actor_ref: format!("principal://{}", scope.actor_principal_id),
            reason: request.reason,
            selection_context,
            event_ledger_stream_id: run.event_ledger_stream_id.clone(),
            work_packet_id,
            micro_task_id,
            task_board_id,
            owner_session: run.owner_session.clone(),
            idempotency_key: format!("operator-chat:{audit_id}"),
            created_at_utc: chrono::Utc::now().to_rfc3339(),
        })
        .await
        .map_err(|_| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({"error": "selection_audit_failed"})),
            )
        })?;
    Ok(json!({
        "status": "recorded",
        "selected_model_id": request.selected_model_id,
        "event_ledger_event_id": audit.event_ledger_event_id,
    }))
}

async fn scoped_launch_session(
    state: State<OperatorChatState>,
    scope: RequestAccountScope,
    Extension(caller): Extension<crate::api::authority::AuthorizedResourceContext>,
    headers: HeaderMap,
    request: Json<ScopedOperatorChatLaunchRequest>,
) -> Result<Json<Value>, ApiError> {
    require_operator_chat_exact_scope(&state, scope.exact())?;
    #[cfg(feature = "runtime-full")]
    {
        let bootstrap = state.account_bootstrap.clone().ok_or_else(|| {
            (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(json!({"error": "role_authority_authentication_unavailable"})),
            )
        })?;
        let session = crate::api::authority::authenticated_session_credentials_bootstrap(
            &bootstrap, &headers,
        ).await?;
        let authentication = crate::storage::surreal::resource_authority::RoleAuthorityAuthInput::new(
            session.session_token, session.channel_binding_hash,
        );
        let Json(mut input) = request;
        let previous_run_id = input.previous_run_id.take();
        let launch_id = input.launch_id.take();
        if let Some(runner) = input.validator_runner.take() {
            if previous_run_id.is_some() || launch_id.is_some() {
                return Err(launch_api_error(OperatorChatError::Invalid("a validator runner is no chat".into())));
            }
            return launch_validator_runner(
                &state, input, runner, scope.exact(), &bootstrap, authentication, caller.record_user_scope,
            ).await;
        }
        let live = match launch_id {
            Some(launch_id) => Some(routing_service(&state)?.begin_answer(launch_id, scope.exact()).ok_or_else(|| (
                StatusCode::CONFLICT, Json(json!({"error": "launch_id_in_use"})),
            ))?),
            None => None,
        };
        // The earlier messages are read with the right to read, which ends here; the launch itself has the right to create.
        let history = match previous_run_id {
            Some(run_id) => {
                let service = routing_service(&state)?;
                let reader = crate::api::authority::authorize_mounted_scope(&bootstrap, &headers, scope.exact(),
                    "fs.read", crate::storage::surreal::resource_authority::ResourceAction::Read).await?;
                let read = Box::pin(service.read_chat_history(&run_id));
                Some(read_as_caller(reader, scope.exact(), read).await.map_err(launch_api_error)?)
            }
            None => None,
        };
        // The chat goes on after a stopped message: the refusal says which run holds it.
        let service = launch_id.and_then(|launch_id| Some((launch_id, routing_service(&state).ok()?)));
        launch_session_for_scope(
            state, Json(input), Some(scope.exact()),
            Some((bootstrap, authentication, caller.record_user_scope)), history, live,
        ).await.map_err(|(status, Json(mut body))| {
            if body["error"] == "chat_stopped" {
                if let Some(run_id) = service.and_then(|(id, service)| service.stopped_run(id, scope.exact())) {
                    body["run_id"] = json!(run_id);
                }
            }
            (status, Json(body))
        })
    }
    #[cfg(not(feature = "runtime-full"))]
    {
        let _ = (caller, headers, request);
        Err((
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({"error": "role_authority_authentication_unavailable"})),
        ))
    }
}

fn chat_not_running() -> ApiError {
    (StatusCode::NOT_FOUND, Json(json!({"error": "chat_not_running"})))
}

/// What the model has written so far, for the login that started the launch.
async fn scoped_read_answer(
    State(state): State<OperatorChatState>,
    scope: RequestAccountScope,
    Path(launch_id): Path<Uuid>,
) -> Result<Json<Value>, ApiError> {
    require_operator_chat_exact_scope(&state, scope.exact())?;
    let written = routing_service(&state)?.written_answer(launch_id, scope.exact()).ok_or_else(chat_not_running)?;
    Ok(Json(json!(written)))
}

/// Stops an answer that the same login started. The request of the launch then ends with 409 `chat_stopped`.
async fn scoped_stop_launch(
    State(state): State<OperatorChatState>,
    scope: RequestAccountScope,
    Path(launch_id): Path<Uuid>,
) -> Result<Json<Value>, ApiError> {
    require_operator_chat_exact_scope(&state, scope.exact())?;
    if !routing_service(&state)?.stop_answer(launch_id, scope.exact()) {
        return Err(chat_not_running());
    }
    Ok(Json(json!({"status": "stopping"})))
}

async fn scoped_designate_validator_runner(
    State(state): State<OperatorChatState>,
    scope: RequestAccountScope,
    headers: HeaderMap,
    Json(request): Json<crate::swarm_orchestration::model_lane::WorkspaceValidatorRunnerDesignationInput>,
) -> Result<Json<Value>, ApiError> {
    require_operator_chat_exact_scope(&state, scope.exact())?;
    #[cfg(feature = "runtime-full")]
    {
        let bootstrap = state.account_bootstrap.as_ref().ok_or_else(|| {
            (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(json!({"error": "role_authority_authentication_unavailable"})),
            )
        })?;
        let session = crate::api::authority::authenticated_session_credentials_bootstrap(
            bootstrap, &headers,
        ).await?;
        let authentication = crate::storage::surreal::resource_authority::RoleAuthorityAuthInput::new(
            session.session_token, session.channel_binding_hash,
        );
        let designation = routing_service(&state)?
            .designate_authenticated_validator(
                bootstrap, authentication, request,
            ).await.map_err(designation_api_error)?;
        serde_json::to_value(designation).map(Json).map_err(|_| (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"error": "validator_designation_projection_unavailable"})),
        ))
    }
    #[cfg(not(feature = "runtime-full"))]
    {
        let _ = (headers, request);
        Err((
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({"error": "role_authority_authentication_unavailable"})),
        ))
    }
}

async fn scoped_approve_artifact(
    State(state): State<OperatorChatState>,
    scope: RequestAccountScope,
    headers: HeaderMap,
    Json(request): Json<crate::swarm_orchestration::operator_chat::ArtifactApprovalRequest>,
) -> Result<Json<Value>, ApiError> {
    require_operator_chat_exact_scope(&state, scope.exact())?;
    #[cfg(feature = "runtime-full")]
    {
        use crate::storage::surreal::resource_authority::{ResourceAction, RoleAuthorityAuthInput};
        let bootstrap = state.account_bootstrap.as_ref().ok_or_else(|| {
            (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(json!({"error": "role_authority_authentication_unavailable"})),
            )
        })?;
        let session = crate::api::authority::authenticated_session_credentials_bootstrap(
            bootstrap, &headers,
        ).await?;
        let authentication =
            RoleAuthorityAuthInput::new(session.session_token, session.channel_binding_hash);
        let service = routing_service(&state)?;
        // Type-erased, because the nested futures are too deep for the compiler to prove `Send`.
        let approval: std::pin::Pin<Box<
            dyn std::future::Future<Output = Result<Result<Value, OperatorChatError>, OperatorChatError>> + Send + '_,
        >> = Box::pin(async {
            Ok(service.approve_message_artifact(bootstrap, authentication, scope.exact(), request).await)
        });
        with_routing_request_authority(&state, &headers, ResourceAction::Create, approval)
            .await?
            .map(Json)
            .map_err(designation_api_error)
    }
    #[cfg(not(feature = "runtime-full"))]
    {
        let _ = (headers, request);
        Err((
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({"error": "role_authority_authentication_unavailable"})),
        ))
    }
}

async fn scoped_launch_single_run_cloud_consent(
    state: State<OperatorChatState>,
    scope: RequestAccountScope,
    headers: HeaderMap,
    request: Json<OperatorChatSingleRunCloudLaunchRequest>,
) -> Result<Json<Value>, ApiError> {
    require_operator_chat_exact_scope(&state, scope.exact())?;
    refuse_foreign_chat_sessions(scope.exact(), &request.selections)?;
    let service = routing_service(&state)?;
    let launched = with_routing_request_authority(
        &state,
        &headers,
        crate::storage::surreal::resource_authority::ResourceAction::Create,
        Box::pin(service.launch_single_run_cloud_consent_scoped(request.0, scope.exact())),
    ).await?;
    Ok(Json(
        serde_json::to_value(launched).unwrap_or_else(|_| json!({})),
    ))
}

async fn scoped_revoke_single_run_cloud_consent(
    state: State<OperatorChatState>,
    scope: RequestAccountScope,
    headers: HeaderMap,
    request: Json<OperatorChatSingleRunCloudRevokeRequest>,
) -> Result<Json<Value>, ApiError> {
    require_operator_chat_exact_scope(&state, scope.exact())?;
    let service = routing_service(&state)?;
    let cancelled = with_routing_request_authority(
        &state,
        &headers,
        crate::storage::surreal::resource_authority::ResourceAction::Update,
        Box::pin(service.revoke_single_run_cloud_consent_scoped(
            &request.consent_receipt_id,
            &request.revoked_by_ref,
            &request.reason,
            scope.exact(),
        )),
    ).await?;
    Ok(Json(json!({
        "consent_receipt_id": request.consent_receipt_id,
        "cancelled_lanes": cancelled,
    })))
}

/// Runs a read under the login and the right that the guard of the route has checked, so that the rules of the tables decide
/// about every row. Without it the statements run on the connection of the program, which these rules do not ask.
async fn read_as_caller<T>(
    caller: crate::api::authority::AuthorizedResourceContext,
    scope: &ExactResourceScopeAttribution,
    read: impl std::future::Future<Output = T>,
) -> T {
    let workspace = crate::storage::surreal::ModelLaneOperationSubject {
        kind: crate::storage::surreal::resource_authority::ResourceKind::Workspace,
        external_id: scope.workspace_id.as_str().to_owned(),
    };
    crate::storage::surreal::with_current_record_user_scope(
        caller.record_user_scope,
        crate::storage::surreal::with_model_lane_subject(workspace, read),
    )
    .await
}

async fn scoped_fetch_transcript(
    state: State<OperatorChatState>,
    scope: RequestAccountScope,
    Extension(caller): Extension<crate::api::authority::AuthorizedResourceContext>,
    run_id: Path<String>,
) -> Result<Json<Value>, ApiError> {
    require_operator_chat_exact_scope(&state, scope.exact())?;
    read_as_caller(caller, scope.exact(), fetch_transcript(state, run_id)).await
}

#[derive(Deserialize)]
struct EarlierChatsPage {
    before: Option<i64>,
    limit: Option<usize>,
}

/// The chats that the same person had in this workspace under other logins, the newest first. The text of each comes from
/// `GET /operator-chat/transcript/:run_id`.
async fn scoped_list_earlier_chats(
    state: State<OperatorChatState>,
    scope: RequestAccountScope,
    Extension(caller): Extension<crate::api::authority::AuthorizedResourceContext>,
    Query(page): Query<EarlierChatsPage>,
) -> Result<Json<crate::swarm_orchestration::model_lane::EarlierChats>, ApiError> {
    require_operator_chat_exact_scope(&state, scope.exact())?;
    let store = operator_chat_store(&state)?;
    if !store.earlier_runs_are_listed() {
        return Err((
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({"error": "earlier_runs_not_listed_yet"})),
        ));
    }
    let limit = page.limit.unwrap_or(20).clamp(1, 50);
    read_as_caller(
        caller,
        scope.exact(),
        store.earlier_chats(page.before, limit),
    )
    .await
    .map(Json)
    .map_err(|error| launch_api_error(error.into()))
}

#[derive(Deserialize)]
struct WaitingStagesQuery {
    execution_id: Option<String>,
    stage_id: Option<String>,
    before: Option<i64>,
    limit: Option<usize>,
}

/// The routing stages of the open workspace that wait for a person or a validator, the newest first. With an execution and
/// a stage only that one, with its whole texts; nothing when it does not wait any more. Changes no state and no lease.
async fn scoped_list_waiting_stages(
    state: State<OperatorChatState>,
    scope: RequestAccountScope,
    Extension(caller): Extension<crate::api::authority::AuthorizedResourceContext>,
    Query(query): Query<WaitingStagesQuery>,
) -> Result<Json<Value>, ApiError> {
    require_operator_chat_exact_scope(&state, scope.exact())?;
    let one = match (query.execution_id.as_deref(), query.stage_id.as_deref()) {
        (None, None) => None,
        (Some(execution_id), Some(stage_id)) if !execution_id.trim().is_empty() && !stage_id.trim().is_empty() => {
            Some((execution_id, stage_id))
        }
        _ => return Err((StatusCode::BAD_REQUEST, Json(json!({"error": "bad_request"})))),
    };
    let (before, limit) = match one {
        Some(_) => (None, 1),
        None => (query.before, query.limit.unwrap_or(20).clamp(1, 20)),
    };
    #[cfg(feature = "runtime-full")]
    {
        let bootstrap = state.account_bootstrap.as_ref().ok_or_else(|| (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({"error": "role_authority_authentication_unavailable"})),
        ))?;
        let service = routing_service(&state)?;
        let read = crate::storage::surreal::with_configured_capability_registry(
            bootstrap.capability_registry.clone(),
            Box::pin(service.waiting_stages(one, before, limit, scope.exact())),
        );
        read_as_caller(caller, scope.exact(), read).await.map(Json).map_err(launch_api_error)
    }
    #[cfg(not(feature = "runtime-full"))]
    {
        let _ = (caller, one, before, limit);
        Err((
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({"error": "role_authority_authentication_unavailable"})),
        ))
    }
}

fn require_operator_chat_exact_scope(
    state: &OperatorChatState,
    request_scope: &ExactResourceScopeAttribution,
) -> Result<(), ApiError> {
    let service = state.launch_service.as_ref().ok_or_else(|| {
        (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({"error": "operator_chat_authority_unavailable"})),
        )
    })?;
    let store = service.coordinator().model_lane_store().ok_or_else(|| {
        (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({"error": "resource_scope_authority_unavailable"})),
        )
    })?;
    store
        .access()
        .authorize_exact_request(request_scope)
        .map_err(|denied| {
            (
                StatusCode::FORBIDDEN,
                Json(json!({
                    "error": "resource_access_denied",
                    "code": denied.reason_code(),
                })),
            )
        })
}

fn operator_chat_store(state: &OperatorChatState) -> Result<ModelLaneStore, ApiError> {
    routing_service(state)?
        .coordinator()
        .model_lane_store()
        .ok_or_else(|| {
            (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(json!({"error": "resource_scope_authority_unavailable"})),
            )
        })
}

/// Body for `PUT /operator-chat/swarm/max-concurrent`.
#[derive(serde::Deserialize)]
struct SetMaxConcurrentBody {
    max_concurrent: usize,
}

/// `GET /operator-chat/swarm/max-concurrent` - the cap currently IN FORCE.
///
/// Reports the live semaphore cap, not the value the coordinator was built with,
/// so an operator surface can never display a limit the runtime is not honouring
/// (the misleading-control defect MT-021 AC-3 exists to remove).
async fn get_swarm_max_concurrent(
    State(state): State<OperatorChatState>,
) -> Result<Json<Value>, ApiError> {
    let service = routing_service(&state)?;
    let coordinator = service.coordinator();
    let in_force = coordinator.max_concurrent();
    let requested = coordinator.requested_max_concurrent();
    Ok(Json(json!({
        "max_concurrent": in_force,
        // A lowering that is still draining is a real state the operator can sit
        // in, so GET has to be able to express it. Without these two fields a
        // reader cannot tell "the cap is 3" from "the cap is 3 on its way to 1".
        "requested": requested,
        "fully_applied": in_force == requested,
        "live_sessions": coordinator.live_session_count(),
    })))
}

/// `GET /operator-chat/swarm/budget` - the limits in force, with the person's stored ones read now, and what is
/// left of them in this run of the app. Reading it grants and changes nothing.
async fn get_swarm_budget(
    State(state): State<OperatorChatState>,
) -> Result<Json<Value>, ApiError> {
    let service = routing_service(&state)?;
    let coordinator = service.coordinator();
    let budget = coordinator.effective_budget().await.map_err(|error| {
        tracing::warn!(target: "handshake_core::operator_chat", %error, "could not read the set limits");
        (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({"error": "swarm_limits_unreadable"})),
        )
    })?;
    let (tokens, cost_micros) = coordinator.reported_usage();
    Ok(Json(json!({
        "budget": budget,
        "remaining": coordinator.remaining(),
        "usage": {"tokens": tokens, "cost_micros": cost_micros},
        "live_sessions": coordinator.live_session_count(),
        "pending_cleanups": coordinator.pending_cleanup_count(),
    })))
}

/// `PUT /operator-chat/swarm/max-concurrent` - change the live cap.
///
/// Returns the cap ACTUALLY in force after the change, which may be higher than
/// requested when lowering: reducing the cap is cooperative, reclaiming only
/// permits that are free right now and retiring the rest as running sessions
/// finish. Model sessions already admitted are never killed to satisfy a
/// settings change - that would destroy operator work and orphan processes
/// (HBR-QUIET-003). Reporting the requested number instead of the enforced one
/// would recreate exactly the lie this route exists to remove.
async fn set_swarm_max_concurrent(
    State(state): State<OperatorChatState>,
    Json(body): Json<SetMaxConcurrentBody>,
) -> Result<Json<Value>, ApiError> {
    let service = routing_service(&state)?;
    let coordinator = service.coordinator();
    let in_force = coordinator.set_max_concurrent(body.max_concurrent);
    // Report the CLAMPED target, not the raw body: a request of 0 is held at 1,
    // and echoing the 0 back would make `fully_applied` false forever.
    let requested = coordinator.requested_max_concurrent();
    Ok(Json(json!({
        "requested": requested,
        "max_concurrent": in_force,
        "fully_applied": in_force == requested,
        "live_sessions": coordinator.live_session_count(),
    })))
}

fn routing_service(state: &OperatorChatState) -> Result<Arc<OperatorChatLaunchService>, ApiError> {
    state.launch_service.clone().ok_or_else(|| (
        StatusCode::SERVICE_UNAVAILABLE,
        Json(json!({"error":"routing_not_wired","detail":"operator-chat routing requires the production coordinator"})),
    ))
}

async fn with_routing_request_authority<T, F>(
    state: &OperatorChatState, headers: &HeaderMap,
    action: crate::storage::surreal::resource_authority::ResourceAction, operation: F,
) -> Result<T, ApiError>
where F: std::future::Future<Output = Result<T, crate::swarm_orchestration::operator_chat::OperatorChatError>> {
    #[cfg(feature = "runtime-full")]
    {
        let bootstrap = state.account_bootstrap.as_ref().ok_or_else(|| (
            StatusCode::SERVICE_UNAVAILABLE, Json(json!({"error": "role_authority_authentication_unavailable"})),
        ))?;
        let store = operator_chat_store(state)?;
        let exact = store.access().exact_read_scope().ok_or_else(|| (
            StatusCode::SERVICE_UNAVAILABLE, Json(json!({"error": "role_authority_authentication_unavailable"})),
        ))?;
        let authorization = crate::api::authority::authorize_mounted_scope(
            bootstrap, headers, exact, "fs.write", action).await?;
        crate::storage::surreal::with_configured_capability_registry(bootstrap.capability_registry.clone(),
            bootstrap.surreal.with_record_user_scope(authorization.record_user_scope,
                crate::storage::surreal::with_model_lane_subject(crate::storage::surreal::ModelLaneOperationSubject {
                    kind: crate::storage::surreal::resource_authority::ResourceKind::Workspace,
                    external_id: exact.workspace_id.as_str().to_owned(),
                }, operation))).await.map_err(launch_api_error)
    }
    #[cfg(not(feature = "runtime-full"))]
    {
        let _ = (state, headers, action, operation);
        Err((StatusCode::SERVICE_UNAVAILABLE, Json(json!({"error": "role_authority_authentication_unavailable"}))))
    }
}

async fn execute_routing_lifecycle(
    State(state): State<OperatorChatState>,
    headers: HeaderMap,
    Json(request): Json<OperatorChatRoutingLifecycleRequest>,
) -> Result<Json<Value>, ApiError> {
    let service = routing_service(&state)?;
    let batch = with_routing_request_authority(&state, &headers,
        crate::storage::surreal::resource_authority::ResourceAction::Create,
        Box::pin(service.execute_routing_lifecycle(request))).await?;
    Ok(Json(
        serde_json::to_value(batch).unwrap_or_else(|_| json!({})),
    ))
}

async fn recover_routing_lifecycle(
    State(state): State<OperatorChatState>,
    headers: HeaderMap,
    Json(request): Json<OperatorChatRoutingLifecycleRequest>,
) -> Result<Json<Value>, ApiError> {
    let service = routing_service(&state)?;
    let batch = with_routing_request_authority(&state, &headers,
        crate::storage::surreal::resource_authority::ResourceAction::Update,
        Box::pin(service.recover_routing_lifecycle(request))).await?;
    let answer = serde_json::to_value(&batch).unwrap_or_else(|_| json!({}));
    Ok(Json(with_validator_runner(&state, &headers, &service, &batch.execution, answer).await))
}

/// The approval of the operator for a waiting stage. It names the candidate that the operator saw, and the server stores
/// the answer itself; or it names an answer that is already stored.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
#[cfg_attr(not(feature = "runtime-full"), allow(dead_code))]
struct RoutingAuthorityBody {
    execution_id: String,
    stage_id: String,
    #[serde(default, deserialize_with = "given")]
    message_id: Option<String>,
    #[serde(default, deserialize_with = "given")]
    candidate: Option<RoutingApprovalCandidate>,
    routing_request: OperatorChatRoutingLifecycleRequest,
}

/// A field that may be left out, but may not be null.
fn given<'de, D, T>(deserializer: D) -> Result<Option<T>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de>,
{
    T::deserialize(deserializer).map(Some)
}

/// An approval that the server does not complete, although the request is well formed.
#[cfg(feature = "runtime-full")]
fn approval_conflict(error: &str, detail: &str) -> ApiError {
    (StatusCode::CONFLICT, Json(json!({ "error": error, "detail": detail })))
}

#[cfg(feature = "runtime-full")]
type RoutingBatch = crate::swarm_orchestration::routing_execution::ModelLaneRoutingDispatchBatch;

/// Type-erased, because the nested futures are too deep for the compiler to prove `Send`.
#[cfg(feature = "runtime-full")]
type RoutingFuture<'a, T, E> = std::pin::Pin<Box<dyn std::future::Future<Output = Result<T, E>> + Send + 'a>>;

/// Whose answer ends a waiting stage: that of the operator to the candidate that he saw, or the signed review.
#[cfg(feature = "runtime-full")]
#[derive(Clone, Copy)]
enum StageAnswer<'a> {
    Operator(&'a RoutingApprovalCandidate),
    Validator(&'a Arc<crate::storage::surreal::resource_authority::InitialValidatorIssuance>),
}

/// One request to end a waiting stage, with the login that sent it.
#[cfg(feature = "runtime-full")]
struct RoutingApproval<'a> {
    state: &'a OperatorChatState,
    headers: &'a HeaderMap,
    bootstrap: &'a crate::AccountBootstrapState,
    service: &'a OperatorChatLaunchService,
    authentication: crate::storage::surreal::resource_authority::RoleAuthorityAuthInput,
    body: &'a RoutingAuthorityBody,
}

#[cfg(feature = "runtime-full")]
impl RoutingApproval<'_> {
    /// Captures the waiting stage again at each call, under the login of the request.
    fn complete_with(&self, message_id: &str, answer: Option<StageAnswer<'_>>)
        -> RoutingFuture<'_, RoutingBatch, OperatorChatError> {
        let request = crate::swarm_orchestration::operator_chat::OperatorChatRoutingAuthorityRequest {
            execution_id: self.body.execution_id.clone(),
            stage_id: self.body.stage_id.clone(),
            message_id: message_id.to_owned(),
            routing_request: self.body.routing_request.clone(),
        };
        if let Some(StageAnswer::Validator(review)) = answer {
            return Box::pin(self.service.complete_validator_routing(self.bootstrap, self.authentication.clone(), request,
                review.clone()));
        }
        Box::pin(self.service.complete_routing_authority(self.bootstrap, self.authentication.clone(), request))
    }

    fn answer<'b>(&'b self, answer: StageAnswer<'b>) -> RoutingFuture<'b, OperatorRoutingAnswer, ApiError> {
        let (execution_id, stage_id) = (self.body.execution_id.as_str(), self.body.stage_id.as_str());
        let stored: RoutingFuture<'b, OperatorRoutingAnswer, OperatorChatError> = match answer {
            StageAnswer::Operator(candidate) => Box::pin(self.service.operator_routing_answer(execution_id, stage_id,
                &self.body.routing_request, candidate)),
            StageAnswer::Validator(review) =>
                Box::pin(self.service.validator_routing_answer(execution_id, stage_id, review)),
        };
        Box::pin(with_routing_request_authority(self.state, self.headers,
            crate::storage::surreal::resource_authority::ResourceAction::Update, stored))
    }

    /// Stores `answer` as the answer to the stage and completes the stage with it. The answer is stored first, so an
    /// approval that fails later finds it again when it is repeated.
    async fn approve(&self, answer: StageAnswer<'_>) -> Result<RoutingBatch, ApiError> {
        use crate::storage::surreal::retry::{classify_surreal_storage_error, RetryClass};
        use crate::swarm_orchestration::model_lane::ModelLaneError;
        let already_used = || approval_conflict("routing_approval_already_used",
            "the stage has already succeeded with this approval");
        let (message_id, mut revision) = match self.answer(answer).await? {
            OperatorRoutingAnswer::Stored(message_id, revision) => (message_id, revision),
            OperatorRoutingAnswer::Missing(message, revision) => {
                let message_id = message.message_id.clone();
                let stored = with_routing_request_authority(self.state, self.headers,
                    crate::storage::surreal::resource_authority::ResourceAction::Create,
                    Box::pin(self.service.record_operator_routing_answer(*message))).await;
                match stored {
                    Ok(_) => (message_id, revision),
                    // An equal request can have stored the answer first.
                    Err(error) => match self.answer(answer).await {
                        Ok(OperatorRoutingAnswer::Stored(message_id, revision)) => (message_id, revision),
                        Ok(OperatorRoutingAnswer::Used) => return Err(already_used()),
                        _ => return Err(error),
                    },
                }
            }
            OperatorRoutingAnswer::Used => return Err(already_used()),
            OperatorRoutingAnswer::CandidateChanged => return Err(approval_conflict("routing_approval_candidate_changed",
                "the stage asks about another candidate or in another attempt; nothing was stored")),
        };
        let mut repeated = false;
        loop {
            let error = match self.complete_with(&message_id, Some(answer)).await {
                Ok(batch) => return Ok(batch),
                Err(error) => error,
            };
            if matches!(error, OperatorChatError::AcknowledgementCommitted { .. }) {
                return Err(launch_api_error(error));
            }
            let conflicted = matches!(&error, OperatorChatError::ModelLane(ModelLaneError::Surreal(error))
                if matches!(classify_surreal_storage_error(error), RetryClass::RetryableTransient));
            let error = launch_api_error(error);
            // A renewal of the lease raises the revision, and then the captured execution is refused. Another write at the
            // same moment is a conflict. The stage still waits for the same candidate, so it is captured once more, with
            // every check.
            match self.answer(answer).await {
                Ok(OperatorRoutingAnswer::Used) => return Err(already_used()),
                Ok(OperatorRoutingAnswer::Stored(_, now)) if conflicted || now != revision => {
                    if repeated {
                        return Err(approval_conflict("routing_execution_changed",
                            "another write came in while the approval was checked; nothing was completed, send the same request again"));
                    }
                    (repeated, revision) = (true, now);
                }
                _ => return Err(error),
            }
        }
    }
}

async fn complete_routing_authority(
    State(state): State<OperatorChatState>,
    headers: HeaderMap,
    Json(request): Json<RoutingAuthorityBody>,
) -> Result<Json<Value>, ApiError> {
    #[cfg(feature = "runtime-full")]
    {
        let bootstrap = state.account_bootstrap.as_ref().ok_or_else(|| {
            (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(json!({"error": "role_authority_authentication_unavailable"})),
            )
        })?;
        let session = crate::api::authority::authenticated_session_credentials_bootstrap(
            bootstrap,
            &headers,
        )
        .await?;
        let authentication = crate::storage::surreal::resource_authority::RoleAuthorityAuthInput::new(
            session.session_token,
            session.channel_binding_hash,
        );
        let service = routing_service(&state)?;
        let approval = RoutingApproval {
            state: &state,
            headers: &headers,
            bootstrap,
            service: &service,
            authentication,
            body: &request,
        };
        let batch = match (&request.message_id, &request.candidate) {
            (Some(message_id), None) => approval.complete_with(message_id, None).await.map_err(launch_api_error)?,
            (None, Some(candidate)) => {
                let approved: RoutingFuture<'_, RoutingBatch, ApiError> =
                    Box::pin(approval.approve(StageAnswer::Operator(candidate)));
                approved.await?
            }
            _ => return Err(launch_api_error(OperatorChatError::Invalid(
                "a routing approval names either its candidate or the message_id of a stored answer".into()))),
        };
        Ok(Json(
            serde_json::to_value(batch).unwrap_or_else(|_| json!({})),
        ))
    }
    #[cfg(not(feature = "runtime-full"))]
    {
        let _ = (state, headers, request);
        Err((
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({"error": "role_authority_authentication_unavailable"})),
        ))
    }
}

async fn cancel_routing_lifecycle(
    State(state): State<OperatorChatState>,
    headers: HeaderMap,
    Json(request): Json<OperatorChatRoutingCancelRequest>,
) -> Result<Json<Value>, ApiError> {
    let service = routing_service(&state)?;
    #[cfg(feature = "runtime-full")]
    if service.has_validator_route(&request.execution_id) {
        use crate::storage::surreal::resource_authority::ResourceAction;
        let execution_id = request.execution_id.as_str();
        let before_start: RoutingFuture<'_, bool, OperatorChatError> =
            Box::pin(async { Ok(service.cancel_validator_route_before_start(execution_id)) });
        if with_routing_request_authority(&state, &headers, ResourceAction::Update, before_start).await? {
            let end: RoutingFuture<'_, Option<Value>, OperatorChatError> =
                Box::pin(async { Ok(service.end_cancelled_validator_route(execution_id).await) });
            let runner = with_routing_request_authority(&state, &headers, ResourceAction::Create, end).await
                .ok().flatten().unwrap_or_else(|| json!({ "ended": false }));
            return Ok(Json(json!({
                "execution_id": execution_id, "status": "cancelled", "started": false, "validator_runner": runner,
            })));
        }
    }
    let execution = with_routing_request_authority(&state, &headers,
        crate::storage::surreal::resource_authority::ResourceAction::Update,
        Box::pin(service.cancel_routing_lifecycle(request))).await?;
    let answer = serde_json::to_value(&execution).unwrap_or_else(|_| json!({}));
    Ok(Json(with_validator_runner(&state, &headers, &service, &execution, answer).await))
}

/// GET the non-secret picker inventory: local models (MT-014) + cloud rows (MT-015).
/// Enumeration needs no launch authority; it reads the catalog + cloud registry.
async fn enumerate_models(State(state): State<OperatorChatState>) -> Json<Value> {
    let inventory = enumerate_inventory(&state).await;
    Json(serde_json::to_value(inventory).unwrap_or_else(|_| json!({})))
}

async fn enumerate_inventory(state: &OperatorChatState) -> OperatorChatModelInventory {
    let local = state
        .catalog
        .as_ref()
        .into_iter()
        .flat_map(|catalog| catalog.list())
        .filter(|entry| entry.default_selectable)
        .map(|entry| OperatorChatModelRow {
            model_id: entry.model_id,
            display_name: entry.display_name,
            runtime_binding: entry.runtime_binding,
            ready: entry.ready,
            engine_profile: None,
            chat_requires_engine_profile: true,
            standard_engine_profile: None,
            no_engine_profile_reason: None,
        })
        .collect();
    let cloud = enumerate_cloud_access(state.cloud_registry.as_ref());
    let cli_auth_probe = state.cli_auth_probe.clone();
    let cli_bridge_launchable_providers = state.cli_bridge_launchable_providers.clone();
    let cli_bridge_statuses: BTreeMap<String, CliBridgeAuthStatus> =
        tokio::task::spawn_blocking(move || {
            enumerate_cli_bridge_with_probe(cli_auth_probe.as_ref())
                .into_iter()
                .map(|row| (row.provider.to_string(), row.auth_status))
                .collect()
        })
        .await
        .unwrap_or_else(|_| {
            CliBridgeProvider::OFFERED
                .into_iter()
                .map(|provider| (provider.id().to_string(), CliBridgeAuthStatus::Unavailable))
                .collect()
        });
    let status_label = |status: ProviderAccessStatus| match status {
        ProviderAccessStatus::Configured => "configured".to_string(),
        ProviderAccessStatus::Unavailable => "unavailable".to_string(),
    };
    let cli_auth_status_label = |status: CliBridgeAuthStatus| match status {
        CliBridgeAuthStatus::LoggedIn => "logged_in".to_string(),
        CliBridgeAuthStatus::LoggedOut => "logged_out".to_string(),
        CliBridgeAuthStatus::Expired => "expired".to_string(),
        CliBridgeAuthStatus::Unavailable => "unavailable".to_string(),
    };
    let sessions = state.session_registry.snapshot().await;
    let mut session_rows = sessions
        .active_sessions
        .values()
        .map(|session| {
            let parent_active = session
                .parent_session_id
                .as_ref()
                .and_then(|parent| sessions.active_sessions.get(parent))
                .is_some_and(|parent| {
                    parent.state == ModelSessionState::Active
                        && session.spawn_depth == parent.spawn_depth.saturating_add(1)
                });
            OperatorChatSessionRow {
                job_id: session.job_id,
                session_id: session.session_id.clone(),
                parent_session_id: session.parent_session_id.clone(),
                label: format!("{} / {}", session.role, session.model_id),
                status: if session.state == ModelSessionState::Active && parent_active {
                    "available"
                } else {
                    "unavailable"
                }
                .to_string(),
            }
        })
        .collect::<Vec<_>>();
    session_rows.sort_by(|left, right| left.session_id.cmp(&right.session_id));
    OperatorChatModelInventory {
        active_engine_profile: None,
        inventory_source: "operator_chat_backend",
        own_session_id: None,
        sessions: session_rows,
        // Only the scoped route knows whose sessions to show.
        running_sessions: Vec::new(),
        local,
        cloud_byok: cloud
            .byok
            .into_iter()
            .map(|row| OperatorChatCloudRow {
                provider: row.provider.to_string(),
                model_id: match row.provider {
                    "anthropic" => "claude-sonnet-4",
                    "openai" => "gpt-4o",
                    _ => "cloud-model",
                }
                .to_string(),
                label: row.label.to_string(),
                status: status_label(row.status),
            })
            .collect(),
        cloud_cli_bridge: cloud
            .cli_bridge
            .into_iter()
            .map(|row| OperatorChatCloudRow {
                provider: row.provider.to_string(),
                model_id: match row.provider {
                    "claude_code" => "claude-sonnet-4",
                    "codex" => "gpt-5-codex",
                    _ => "official-cli-model",
                }
                .to_string(),
                label: row.label.to_string(),
                status: cli_auth_status_label(
                    if cli_bridge_launchable_providers.contains(row.provider) {
                        cli_bridge_statuses
                            .get(row.provider)
                            .copied()
                            .unwrap_or(CliBridgeAuthStatus::Unavailable)
                    } else {
                        CliBridgeAuthStatus::Unavailable
                    },
                ),
            })
            .collect(),
        subagents: vec![OperatorChatSubagentRow {
            role: "subagent_coder".to_string(),
            model_id: "subagent://operator-chat/coder".to_string(),
            label: "Subagent Manager / Coder".to_string(),
            status: "available".to_string(),
        }],
        excluded: cloud.excluded.into_iter().map(|s| s.to_string()).collect(),
        notes: Vec::new(),
    }
}

fn validate_launch_request_against_inventory(
    request: &OperatorChatLaunchRequest,
    inventory: &OperatorChatModelInventory,
) -> Result<(), &'static str> {
    match request.lane_kind {
        OperatorChatLaneKind::Local => {
            if request.cloud_provider.is_some() || request.cli_provider.is_some() {
                return Err("provider_config_mismatch");
            }
            inventory
                .local
                .iter()
                .any(|row| row.model_id == request.model_id && row.ready)
                .then_some(())
                .ok_or("local_model_not_ready")
        }
        OperatorChatLaneKind::Cloud => {
            if request.cli_provider.is_some() {
                return Err("provider_config_mismatch");
            }
            let provider = request
                .cloud_provider
                .as_deref()
                .ok_or("cloud_provider_required")?;
            if !matches!(provider, "anthropic" | "openai") {
                return Err("cloud_provider_unknown");
            }
            inventory
                .cloud_byok
                .iter()
                .any(|row| {
                    row.provider == provider
                        && row.model_id == request.model_id
                        && row.status == "configured"
                })
                .then_some(())
                .ok_or("byok_provider_unavailable")
        }
        OperatorChatLaneKind::Cli => {
            if request.cloud_provider.is_some() {
                return Err("provider_config_mismatch");
            }
            let provider = request
                .cli_provider
                .as_deref()
                .ok_or("cli_provider_required")?;
            if !matches!(provider, "claude_code" | "codex") {
                return Err("cli_provider_unknown");
            }
            inventory
                .cloud_cli_bridge
                .iter()
                .any(|row| {
                    row.provider == provider
                        && row.model_id == request.model_id
                        && row.status == "logged_in"
                })
                .then_some(())
                .ok_or("cli_provider_unavailable")
        }
        OperatorChatLaneKind::Subagent => {
            if request.cloud_provider.is_some() || request.cli_provider.is_some() {
                return Err("provider_config_mismatch");
            }
            inventory
                .subagents
                .iter()
                .any(|row| row.model_id == request.model_id && row.status == "available")
                .then_some(())
                .ok_or("subagent_unavailable")
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedOperatorChatLineage {
    pub owner_spawn_depth: i32,
    pub owner_session_id: String,
    pub parent_session_id: String,
}

pub async fn resolve_operator_chat_lineage(
    registry: &SessionRegistry,
    owner_session_id: &str,
) -> Result<ResolvedOperatorChatLineage, &'static str> {
    let owner_session_id = owner_session_id.trim();
    if owner_session_id.is_empty() {
        return Err("owner_session_id_required");
    }
    let snapshot = registry.snapshot().await;
    let owner = snapshot
        .active_sessions
        .get(owner_session_id)
        .ok_or("owner_session_not_registered")?;
    if owner.state != ModelSessionState::Active {
        return Err("owner_session_not_active");
    }
    let parent_session_id = owner
        .parent_session_id
        .as_deref()
        .filter(|parent| !parent.trim().is_empty())
        .ok_or("owner_session_lineage_missing")?;
    let parent = snapshot
        .active_sessions
        .get(parent_session_id)
        .ok_or("parent_session_not_registered")?;
    if parent.state != ModelSessionState::Active {
        return Err("parent_session_not_active");
    }
    if owner.spawn_depth != parent.spawn_depth.saturating_add(1) {
        return Err("owner_session_lineage_invalid");
    }
    Ok(ResolvedOperatorChatLineage {
        owner_spawn_depth: owner.spawn_depth,
        owner_session_id: owner.session_id.clone(),
        parent_session_id: parent.session_id.clone(),
    })
}

/// POST the selection-decision audit event (wires MT-014 record_selection_decision).
async fn record_selection(
    State(_state): State<OperatorChatState>,
    Json(_req): Json<SelectionDecisionRequest>,
) -> Result<Json<Value>, ApiError> {
    Err((
        StatusCode::FORBIDDEN,
        Json(json!({
            "error": "resource_scope_unavailable",
            "detail": "operator-chat selection audit requires the scoped product router"
        })),
    ))
}

async fn validate_selection_engine_profile(
    request: &SelectionDecisionRequest,
    store: &ModelLaneStore,
    scope: &ExactResourceScopeAttribution,
) -> Result<(), ApiError> {
    let denied = |code: &'static str| (
        StatusCode::CONFLICT, Json(json!({"error": "engine_profile_selection_rejected", "code": code})),
    );
    let Some(snapshot) = request.engine_profile.as_ref() else {
        return if request.lane_kind.as_deref() == Some("local") {
            Err(denied("engine_profile_required"))
        } else { Ok(()) };
    };
    if request.lane_kind.as_deref() != Some("local") {
        return Err(denied("engine_profile_lane_mismatch"));
    }
    snapshot.validate().map_err(|_| denied("engine_profile_fingerprint_mismatch"))?;
    if request.selected_model_id != snapshot.profile.model.id
        || request.model_id.as_deref() != Some(snapshot.profile.model.id.as_str())
    {
        return Err(denied("engine_profile_model_mismatch"));
    }
    let registry = crate::storage::surreal::SurrealModelRegistryStore::new(
        store.surreal_storage().clone(),
    ).list_engine_profiles(scope).await.map_err(|_| (
        StatusCode::SERVICE_UNAVAILABLE,
        Json(json!({"error": "engine_profile_registry_unavailable"})),
    ))?;
    let definition = registry.profiles.iter().find(|definition| definition.profile_id == snapshot.profile.id)
        .ok_or_else(|| denied("engine_profile_unknown"))?;
    if definition.tombstoned { return Err(denied("engine_profile_deleted")); }
    let head = definition.head().map_err(|_| denied("engine_profile_registry_integrity"))?;
    if head != snapshot { return Err(denied("engine_profile_stale")); }
    Ok(())
}

fn selection_context(req: &SelectionDecisionRequest) -> Value {
    let mut context = serde_json::Map::new();
    if let Some(snapshot) = req.engine_profile.as_ref() {
        context.insert("engine_profile".to_string(), json!(snapshot));
    }
    push_selection_context(&mut context, "lane_kind", req.lane_kind.as_deref());
    push_selection_context(&mut context, "model_id", req.model_id.as_deref());
    push_selection_context(
        &mut context,
        "cloud_provider",
        req.cloud_provider.as_deref(),
    );
    push_selection_context(&mut context, "cli_provider", req.cli_provider.as_deref());
    push_selection_context(&mut context, "working_dir", req.working_dir.as_deref());
    push_selection_context(&mut context, "worktree_id", req.worktree_id.as_deref());
    Value::Object(context)
}

fn push_selection_context(
    context: &mut serde_json::Map<String, Value>,
    key: &str,
    value: Option<&str>,
) {
    if let Some(value) = value.filter(|v| !v.trim().is_empty()) {
        context.insert(key.to_string(), Value::String(value.to_string()));
    }
}

/// POST an operator launch. Resolves ONLY through the sanctioned launch service
/// (`spawn_session`). Fails closed (non-2xx) when the coordinator has no
/// ModelLaneStore, or `503` when the launch service is not wired.
async fn launch_session(
    State(state): State<OperatorChatState>,
    Json(input): Json<ScopedOperatorChatLaunchRequest>,
) -> Result<Json<Value>, ApiError> {
    launch_session_for_scope(
        State(state), Json(input), None,
        #[cfg(feature = "runtime-full")]
        None,
        #[cfg(feature = "runtime-full")]
        None,
        #[cfg(feature = "runtime-full")]
        None,
    ).await
}

/// Whether `caller` may read the stored model session. The database checks the parent of a new
/// profile session with the same rights, but only after the model has been loaded; for the other
/// chats nothing else checks it.
#[cfg(feature = "runtime-full")]
async fn model_session_is_readable(
    surreal: &crate::storage::surreal::SurrealStorage,
    caller: crate::storage::surreal::resource_authority::RecordUserScope,
    session_id: &str,
) -> Result<bool, ApiError> {
    use crate::storage::{surreal::SurrealDatabase, Database, StorageError};

    let database = SurrealDatabase::new(surreal.clone());
    match surreal
        .with_record_user_scope(caller, database.get_model_session(session_id))
        .await
    {
        Ok(_) => Ok(true),
        Err(StorageError::NotFound(_)) => Ok(false),
        Err(error) => {
            tracing::warn!(target: "handshake_core::operator_chat", session_id, %error,
                "could not read the parent session of a chat");
            Err((
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({"error": "model_lane_error"})),
            ))
        }
    }
}

/// The session under which `caller` starts a model. Its own chat session is opened when it is not open yet, and the
/// chat session of somebody else is refused as if it did not exist.
#[cfg(feature = "runtime-full")]
async fn scoped_chat_lineage(
    state: &OperatorChatState,
    surreal: &crate::storage::surreal::SurrealStorage,
    caller: crate::storage::surreal::resource_authority::RecordUserScope,
    scope: &ExactResourceScopeAttribution,
    owner_session_id: &str,
) -> Result<ResolvedOperatorChatLineage, ApiError> {
    if !is_chat_session_id(owner_session_id) {
        return resolve_operator_chat_lineage(&state.session_registry, owner_session_id).await.map_err(invalid_owner);
    }
    if !may_name_session(scope, owner_session_id) {
        return Err(invalid_owner("owner_session_not_registered"));
    }
    crate::api::own_chat_session::open_own_chat_session(surreal, &state.session_registry, caller, scope).await
}

/// The branch of the launch route for a validator runner. A chat with a local model needs an engine profile; a runner
/// must not have one, because it joins a run without a profile.
#[cfg(feature = "runtime-full")]
async fn launch_validator_runner(
    state: &OperatorChatState,
    input: ScopedOperatorChatLaunchRequest,
    runner: ValidatorRunnerLaunch,
    scope: &ExactResourceScopeAttribution,
    bootstrap: &crate::AccountBootstrapState,
    authentication: crate::storage::surreal::resource_authority::RoleAuthorityAuthInput,
    caller: crate::storage::surreal::resource_authority::RecordUserScope,
) -> Result<Json<Value>, ApiError> {
    let refused = |code| launch_api_error(
        OperatorChatError::ValidatorRunnerRefused { code, needed: None, available: None },
    );
    let service = routing_service(state)?;
    let request = input.request;
    if request.engine_profile.is_some() || input.local_execution_revisions.is_some() {
        return Err(refused("runner_takes_no_engine_profile"));
    }
    match request.lane_kind {
        OperatorChatLaneKind::Local | OperatorChatLaneKind::Cli => {}
        // The consent of such a session covers the text of its launch, not the texts that it is to review.
        OperatorChatLaneKind::Cloud => return Err(refused("no_consent_covers_the_review_texts")),
        OperatorChatLaneKind::Subagent => return Err(refused("runner_needs_a_model")),
    }
    let inventory = enumerate_inventory(state).await;
    validate_launch_request_against_inventory(&request, &inventory).map_err(|code| (
        StatusCode::CONFLICT,
        Json(json!({"error": "model_selection_unavailable", "code": code})),
    ))?;
    if request.lane_kind == OperatorChatLaneKind::Local
        && inventory.local.iter().any(|row| row.model_id == request.model_id && row.runtime_binding == "genie_x")
    {
        return Err(refused("model_needs_an_engine_profile"));
    }
    let lineage = scoped_chat_lineage(state, &bootstrap.surreal, caller, scope, &request.owner_session_id).await?;
    let selection = request.into_governed_selection(lineage.owner_session_id, lineage.parent_session_id);
    // Type-erased, because the nested futures are too deep for the compiler to prove `Send`.
    let launch: std::pin::Pin<Box<
        dyn std::future::Future<Output = Result<Value, OperatorChatError>> + Send + '_,
    >> = Box::pin(service.launch_validator_runner(
        selection, scope, bootstrap, authentication, &runner.run_id, runner.lifetime_seconds,
    ));
    launch.await.map(Json).map_err(designation_api_error)
}

async fn launch_session_for_scope(
    State(state): State<OperatorChatState>,
    Json(input): Json<ScopedOperatorChatLaunchRequest>,
    request_scope: Option<&ExactResourceScopeAttribution>,
    #[cfg(feature = "runtime-full")]
    authentication: Option<(
        crate::AccountBootstrapState,
        crate::storage::surreal::resource_authority::RoleAuthorityAuthInput,
        crate::storage::surreal::resource_authority::RecordUserScope,
    )>,
    #[cfg(feature = "runtime-full")]
    history: Option<crate::swarm_orchestration::chat_history::ChatHistory>,
    #[cfg(feature = "runtime-full")]
    live: Option<crate::swarm_orchestration::live_chats::LiveAnswer>,
) -> Result<Json<Value>, ApiError> {
    // Only the scoped route starts a validator runner, continues a chat or can stop one, and it has taken the fields out.
    if input.validator_runner.is_some() || input.previous_run_id.is_some() || input.launch_id.is_some() {
        return Err((StatusCode::FORBIDDEN, Json(json!({"error": "resource_scope_unavailable"}))));
    }
    let request = input.request;
    let local_execution_revisions = input.local_execution_revisions;
    let Some(service) = state.launch_service.clone() else {
        return Err((
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({
                "error": "launch_not_wired",
                "detail": "operator-chat launch requires a live SwarmCoordinator; not wired in this deployment",
            })),
        ));
    };
    if request.lane_kind == OperatorChatLaneKind::Local {
        let scope = request_scope.ok_or_else(|| (
            StatusCode::FORBIDDEN, Json(json!({"error": "engine_profile_scope_required"})),
        ))?;
        let snapshot = request.engine_profile.as_ref().ok_or_else(|| (
            StatusCode::CONFLICT, Json(json!({"error": "engine_profile_required"})),
        ))?;
        snapshot.validate().map_err(|_| (
            StatusCode::CONFLICT, Json(json!({"error": "engine_profile_fingerprint_mismatch"})),
        ))?;
        let entry = state.catalog.as_ref().and_then(|catalog| catalog.entry_for_engine_profile(&snapshot.profile));
        if snapshot.profile.model.id != request.model_id || entry.is_none() { return Err((StatusCode::CONFLICT, Json(json!({"error": "engine_profile_artifact_mismatch"}))));
        }
        let store = operator_chat_store(&state)?;
        let registry = crate::storage::surreal::SurrealModelRegistryStore::new(
            store.surreal_storage().clone(),
        ).list_engine_profiles(scope).await.map_err(|_| (
            StatusCode::SERVICE_UNAVAILABLE, Json(json!({"error": "engine_profile_registry_unavailable"})),
        ))?;
        let definition = registry.profiles.iter().find(|definition| definition.profile_id == snapshot.profile.id)
            .ok_or_else(|| (StatusCode::CONFLICT, Json(json!({"error": "engine_profile_unknown"}))))?;
        if definition.tombstoned || definition.head().map_err(|_| (
            StatusCode::CONFLICT, Json(json!({"error": "engine_profile_registry_integrity"})),
        ))? != snapshot { return Err((StatusCode::CONFLICT, Json(json!({"error": "engine_profile_deleted_or_stale"})))); }
    } else if request.engine_profile.is_some() {
        return Err((StatusCode::CONFLICT, Json(json!({"error": "engine_profile_lane_mismatch"}))));
    }
    let mut launch_inventory = enumerate_inventory(&state).await;
    if let Some(snapshot) = request.engine_profile.as_ref() {
        if let Some(entry) = state.catalog.as_ref().and_then(|catalog| catalog.entry_for_engine_profile(&snapshot.profile)) {
            if entry.ready && entry.default_selectable
                && entry.runtime_role == crate::model_runtime::registry::ModelRuntimeRole::Completion {
                launch_inventory.local.push(OperatorChatModelRow {
                    model_id: snapshot.profile.model.id.clone(), display_name: entry.display_name,
                    runtime_binding: entry.runtime_binding, ready: true, engine_profile: Some(snapshot.clone()),
                    chat_requires_engine_profile: false, standard_engine_profile: None, no_engine_profile_reason: None,
                });
            }
        }
    }
    validate_launch_request_against_inventory(&request, &launch_inventory)
        .map_err(|code| {
            (
                StatusCode::CONFLICT,
                Json(json!({
                    "error": "model_selection_unavailable",
                    "code": code,
                })),
            )
        })?;
    #[cfg(feature = "runtime-full")]
    let own_lineage = match (request_scope, &authentication) {
        (Some(scope), Some((bootstrap, _, caller))) => Some(scoped_chat_lineage(
            &state, &bootstrap.surreal, caller.clone(), scope, &request.owner_session_id,
        ).await?),
        _ => None,
    };
    #[cfg(not(feature = "runtime-full"))]
    let own_lineage = None;
    let lineage = match own_lineage {
        Some(lineage) => lineage,
        None => resolve_operator_chat_lineage(&state.session_registry, &request.owner_session_id)
            .await
            .map_err(invalid_owner)?,
    };
    #[cfg(feature = "runtime-full")]
    if let Some((bootstrap, _, caller)) = &authentication {
        if !model_session_is_readable(&bootstrap.surreal, caller.clone(), &lineage.parent_session_id)
            .await?
        {
            return Err(invalid_owner("parent_session_not_registered"));
        }
    }
    let declaration = if request.engine_profile.is_some() {
        Some(crate::storage::EngineProfileSessionDeclarationV1::from_owner_depth(lineage.owner_spawn_depth)
            .map_err(|_| (StatusCode::CONFLICT, Json(json!({"error": "engine_profile_session_policy_invalid"}))))?)
    } else { None };
    let mut selection =
        request.into_governed_selection(lineage.owner_session_id, lineage.parent_session_id);
    selection.engine_profile_session = declaration;
    #[cfg(feature = "runtime-full")]
    let launched = match (request_scope, authentication) {
        (Some(scope), Some((bootstrap, authentication, _))) => service
            .launch_authenticated_scoped(&selection, scope, &bootstrap, authentication, local_execution_revisions, history, live)
            .await,
        (Some(scope), None) => service.launch_scoped(&selection, scope).await,
        (None, None) => service.launch(&selection).await,
        (None, Some(_)) => return Err((
            StatusCode::FORBIDDEN,
            Json(json!({"error": "resource_scope_unavailable"})),
        )),
    };
    #[cfg(not(feature = "runtime-full"))]
    let launched = match request_scope {
        Some(scope) => service.launch_scoped(&selection, scope).await,
        None => service.launch(&selection).await,
    };
    let launched = launched.map_err(launch_api_error)?;
    let mut answer = serde_json::to_value(&launched).unwrap_or_else(|_| json!({}));
    // The launch with an engine profile stores the choice of the model itself. For the other models it can only be
    // stored now, because the run did not exist before. A failure does not undo the answer that the person waits for.
    if let (Some(scope), None) = (request_scope, selection.engine_profile.as_ref()) {
        let store = operator_chat_store(&state)?;
        let stored = store_selection_audit(&store, scope, SelectionDecisionRequest {
            run_id: launched.run_id,
            selected_model_id: selection.model_id.clone(),
            engine_profile: None,
            lane_kind: serde_json::to_value(selection.lane_kind).ok()
                .and_then(|kind| kind.as_str().map(str::to_owned)),
            model_id: Some(selection.model_id),
            cloud_provider: selection.cloud_provider,
            cli_provider: selection.cli_provider,
            working_dir: Some(selection.working_dir),
            worktree_id: selection.worktree_id,
            actor: default_actor(),
            reason: default_reason(),
        }).await;
        if let Err((_, Json(error))) = &stored {
            tracing::warn!(target: "handshake_core::operator_chat", %error, "the chosen model of a chat was not stored");
        }
        answer["selection_recorded"] = json!(stored.is_ok());
    }
    Ok(Json(answer))
}

async fn launch_single_run_cloud_consent(
    State(_state): State<OperatorChatState>,
    Json(_request): Json<OperatorChatSingleRunCloudLaunchRequest>,
) -> Result<Json<Value>, ApiError> {
    Err((
        StatusCode::FORBIDDEN,
        Json(json!({
            "error": "resource_scope_unavailable",
            "detail": "operator-chat cloud launch requires the scoped product router"
        })),
    ))
}

async fn revoke_single_run_cloud_consent(
    State(_state): State<OperatorChatState>,
    Json(_request): Json<OperatorChatSingleRunCloudRevokeRequest>,
) -> Result<Json<Value>, ApiError> {
    Err((
        StatusCode::FORBIDDEN,
        Json(json!({
            "error": "resource_scope_unavailable",
            "detail": "operator-chat cloud revocation requires the scoped product router"
        })),
    ))
}

/// GET the captured transcript (ModelLaneMessage rows) for a launched run so the
/// pane can render the conversation/thought/tool-call turns (F8). Reuses the
/// launch service's `ModelLaneStore` (EventLedger authority); reports `503` when
/// the launch service (and therefore the store) is not wired. A chat of the same person
/// from another login is found too; every run that the caller may not read gives the same `404`.
async fn fetch_transcript(
    State(state): State<OperatorChatState>,
    Path(run_id): Path<String>,
) -> Result<Json<Value>, ApiError> {
    let Some(service) = state.launch_service.clone() else {
        return Err((
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({
                "error": "transcript_not_wired",
                "detail": "operator-chat transcript requires a live ModelLaneStore; not wired in this deployment",
            })),
        ));
    };
    let rows = service
        .fetch_transcript(&run_id)
        .await
        .map_err(|error| match error {
            OperatorChatError::ModelLane(
                crate::swarm_orchestration::model_lane::ModelLaneError::NotFound(_),
            ) => (StatusCode::NOT_FOUND, Json(json!({"error": "not_found"}))),
            error => launch_api_error(error),
        })?;
    Ok(Json(json!({
        "run_id": run_id,
        "rows": serde_json::to_value(rows).unwrap_or_else(|_| json!([])),
    })))
}

/// A caller who may not designate gets the constant denial of the guarded routes. The service checks the
/// rights before it writes, and only that check reports `ValidatorAssociationReadback`. An unknown commit
/// is not a refusal, although `login_refused` counts it as one.
fn designation_api_error(err: OperatorChatError) -> ApiError {
    use crate::storage::surreal::{resource_authority::ResourceAuthorityError, SurrealStorageError};
    match &err {
        OperatorChatError::ValidatorAssociationReadback(ResourceAuthorityError::Storage(
            SurrealStorageError::TransactionSettlementPending { .. },
        )) => launch_api_error(err),
        OperatorChatError::ValidatorAssociationReadback(error)
            if crate::api::authority::login_refused(error) =>
        {
            crate::api::authority::constant_denial()
        }
        _ => launch_api_error(err),
    }
}

fn launch_api_error(err: OperatorChatError) -> ApiError {
    match err {
        OperatorChatError::AcknowledgementCommitted { event_id, operation_id, .. } => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"error": "routing_acknowledgement_committed_continuation_failed",
                "committed_execution_event_id": event_id, "operation_id": operation_id})),
        ),
        OperatorChatError::Invalid(_) => (
            StatusCode::BAD_REQUEST,
            Json(json!({"error": "bad_request"})),
        ),
        OperatorChatError::EngineProfilePromptTooLong(tokens) => (
            StatusCode::BAD_REQUEST,
            Json(json!({"error": "engine_profile_prompt_too_long", "tokens_too_many": tokens})),
        ),
        OperatorChatError::PreviousChatUnavailable => (
            StatusCode::CONFLICT,
            Json(json!({"error": "previous_chat_unavailable"})),
        ),
        OperatorChatError::StoppedByPerson => (
            StatusCode::CONFLICT,
            Json(json!({"error": "chat_stopped"})),
        ),
        OperatorChatError::ValidatorDesignationIdsUsed => (
            StatusCode::CONFLICT,
            Json(json!({"error": "validator_designation_ids_used"})),
        ),
        OperatorChatError::ValidatorRunnerRefused { code, needed, available } => (
            StatusCode::CONFLICT,
            Json(json!({
                "error": "validator_runner_refused", "code": code, "needed": needed, "available": available,
            })),
        ),
        OperatorChatError::RoutingDecisionRefused { code, needed, available } => (
            StatusCode::CONFLICT,
            Json(json!({
                "error": "routing_decision_refused", "code": code, "needed": needed, "available": available,
            })),
        ),
        OperatorChatError::ArtifactApprovalIdUsed => (
            StatusCode::CONFLICT,
            Json(json!({"error": "artifact_approval_id_used"})),
        ),
        OperatorChatError::SingleRunConsentInRouting => (
            StatusCode::BAD_REQUEST,
            Json(json!({
                "error": "routing_single_run_consent_unsupported",
                "detail": "a routing stage needs a single_lane consent for its own lane",
            })),
        ),
        OperatorChatError::SingleRunRevocationAuthorityRequired => (
            StatusCode::FORBIDDEN,
            Json(json!({"error": "single_run_revocation_authority_required"})),
        ),
        // The error of the launch keeps its own status and code; the field `cleanup` says what is left to do.
        OperatorChatError::SingleRunCleanupIncomplete {
            launch,
            consent_receipt_id,
            consent_revoked,
            revoked_by_another,
            uncancelled_instance_ids,
            ..
        } => {
            let (status, Json(mut body)) = launch_api_error(*launch);
            let retry_revocation = (!revoked_by_another).then(|| {
                json!({
                    "consent_receipt_id": consent_receipt_id,
                    "revoked_by_ref": OPERATOR_CHAT_FAILED_SINGLE_RUN_REVOKED_BY,
                    "reason": OPERATOR_CHAT_FAILED_SINGLE_RUN_REASON,
                })
            });
            body["cleanup"] = json!({
                "code": "single_run_cleanup_incomplete",
                "consent_revoked": consent_revoked,
                "uncancelled_instance_ids": uncancelled_instance_ids,
                "retry_revocation": retry_revocation,
            });
            (status, Json(body))
        }
        // What failed is only logged. The ids are the sessions of this execution whose cleanup failed, also of an
        // earlier attempt.
        OperatorChatError::Swarm(
            crate::swarm_orchestration::error::SwarmError::RoutingCancelCleanupIncomplete {
                cancelled,
                instance_ids,
                ..
            },
        ) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({
                "error": "routing_cancel_cleanup_incomplete",
                "cancelled": cancelled,
                "cleanup_pending_instance_ids":
                    instance_ids.iter().map(ToString::to_string).collect::<Vec<_>>(),
            })),
        ),
        // The folder itself stays out of the answer; the caller has sent it.
        OperatorChatError::Swarm(
            crate::swarm_orchestration::error::SwarmError::CheckoutLeaseConflict { .. },
        ) => (
            StatusCode::CONFLICT,
            Json(json!({"error": "folder_in_use"})),
        ),
        // A limit refused the launch; the code says which one.
        OperatorChatError::Swarm(refused) if refused.limit_code().is_some() => (
            StatusCode::CONFLICT,
            Json(json!({"error": refused.limit_code()})),
        ),
        // Fail-closed launches (absent ModelLaneStore / bypass) surface here as a
        // SwarmError::LedgerFailed — a hard 500, never a partial success.
        error @ (OperatorChatError::Swarm(_)
        | OperatorChatError::MissingCanonicalLaunchPlan(_)
        | OperatorChatError::ValidatorAssociationReadback(_)
        | OperatorChatError::ValidatorAssociationReservation(_)
        | OperatorChatError::ValidatorAssociationRetained(_)) => {
            // Only the kind: the text of the error can hold words of a provider.
            let kind = match &error {
                OperatorChatError::Swarm(error) => error.class().as_str(),
                OperatorChatError::MissingCanonicalLaunchPlan(_) => "missing_canonical_launch_plan",
                OperatorChatError::ValidatorAssociationReadback(_) => "validator_association_readback",
                OperatorChatError::ValidatorAssociationReservation(_) => "validator_association_reservation",
                _ => "validator_association_retained",
            };
            tracing::error!(target: "handshake_core::operator_chat", kind, "a launch failed closed");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({"error": "launch_failed_closed"})),
            )
        }
        OperatorChatError::ModelLane(_) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"error": "model_lane_error"})),
        ),
        OperatorChatError::Recorder(_) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"error": "recorder_error"})),
        ),
    }
}

/// Minimal no-op recorder for the `production()` default so enumeration/selection
/// routes compile without the app's real Flight Recorder wired. Tests inject a
/// capturing recorder to PROVE the selection-decision event.
#[derive(Debug, Default)]
struct NoopOperatorChatRecorder;

#[async_trait::async_trait]
impl FlightRecorder for NoopOperatorChatRecorder {
    async fn record_event(&self, _event: FlightRecorderEvent) -> Result<(), RecorderError> {
        Ok(())
    }

    async fn enforce_retention(&self) -> Result<u64, RecorderError> {
        Ok(0)
    }

    async fn list_events(
        &self,
        _filter: EventFilter,
    ) -> Result<Vec<FlightRecorderEvent>, RecorderError> {
        Ok(Vec::new())
    }
}

#[cfg(test)]
mod client_safety_tests {
    use super::*;

    #[test]
    fn only_a_proven_refusal_of_a_designation_is_the_constant_denial() {
        use crate::storage::surreal::{resource_authority::ResourceAuthorityError, SurrealStorageError};
        let refused = (StatusCode::FORBIDDEN, json!({"error": "HSK-403-PROTECTED-RESOURCE"}));
        let failed = (StatusCode::INTERNAL_SERVER_ERROR, json!({"error": "launch_failed_closed"}));
        let readback = OperatorChatError::ValidatorAssociationReadback;
        for (error, expected) in [
            (readback(ResourceAuthorityError::Denied { decision_id: "decision".into() }), &refused),
            (readback(ResourceAuthorityError::InvalidInput("delegation parent scope mismatch")), &refused),
            (readback(SurrealStorageError::Closed.into()), &failed),
            (readback(SurrealStorageError::StatementTimeout { waited_ms: 1 }.into()), &failed),
            (
                readback(SurrealStorageError::TransactionSettlementPending { operation_id: Uuid::nil() }.into()),
                &failed,
            ),
            (
                OperatorChatError::Invalid("another run".into()),
                &(StatusCode::BAD_REQUEST, json!({"error": "bad_request"})),
            ),
        ] {
            let name = error.to_string();
            let (status, Json(body)) = designation_api_error(error);
            assert_eq!(&(status, body), expected, "{name}");
        }
    }

    fn request(lane_kind: OperatorChatLaneKind, model_id: &str) -> OperatorChatLaunchRequest {
        OperatorChatLaunchRequest {
            engine_profile: None,
            lane_kind,
            model_id: model_id.to_owned(),
            cloud_provider: None,
            cli_provider: None,
            working_dir: "worktree".to_owned(),
            worktree_id: None,
            prompt: "prompt".to_owned(),
            owner_session_id: "owner".to_owned(),
            work_packet_id: None,
            micro_task_id: None,
        }
    }

    fn inventory() -> OperatorChatModelInventory {
        OperatorChatModelInventory {
            active_engine_profile: None,
            inventory_source: "operator_chat_backend",
            own_session_id: None,
            sessions: Vec::new(),
            running_sessions: Vec::new(),
            local: vec![OperatorChatModelRow {
                model_id: "local-ready".to_owned(),
                display_name: "Local ready".to_owned(),
                runtime_binding: "embedded".to_owned(),
                ready: true,
                engine_profile: None,
                chat_requires_engine_profile: true,
                standard_engine_profile: None,
                no_engine_profile_reason: None,
            }],
            cloud_byok: vec![OperatorChatCloudRow {
                provider: "anthropic".to_owned(),
                model_id: "claude-sonnet-4".to_owned(),
                label: "Anthropic API key".to_owned(),
                status: "configured".to_owned(),
            }],
            cloud_cli_bridge: vec![OperatorChatCloudRow {
                provider: "codex".to_owned(),
                model_id: "gpt-5-codex".to_owned(),
                label: "GPT/Codex subscription".to_owned(),
                status: "logged_in".to_owned(),
            }],
            subagents: vec![OperatorChatSubagentRow {
                role: "subagent_coder".to_owned(),
                model_id: "subagent://operator-chat/coder".to_owned(),
                label: "Subagent Manager / Coder".to_owned(),
                status: "available".to_owned(),
            }],
            excluded: vec!["gemini".to_owned()],
            notes: Vec::new(),
        }
    }

    #[test]
    fn model_list_keeps_models_without_a_profile_and_notes_what_it_leaves_out() {
        use crate::model_runtime::registry::{OperatorId, RuntimeBinding};
        use crate::model_runtime::{
            BaseModelTag, EngineProfileDefinitionV1, EngineProfileError, EngineProfileRegistryV1,
            EngineProfileSnapshotV1, ModelCapabilities, ModelId, ModelRegistration, ModelRegistry,
            ProviderKind,
        };
        let mut models = ModelRegistry::default();
        let mut add = |byte: u8, runtime_binding: RuntimeBinding| {
            let model_id = ModelId::new_v7();
            models.register(ModelRegistration {
                model_id,
                artifact_path: format!("model-{byte}.gguf").into(),
                sha256: [byte; 32],
                runtime_binding,
                declared_capabilities: ModelCapabilities::default(),
                base_model_tag: BaseModelTag::new(format!("model-{byte}")),
                registered_at_utc: chrono::Utc::now(),
                registered_by: OperatorId::new("operator"),
                provider: ProviderKind::Local,
            }).expect("register");
            models.mark_loaded(model_id).expect("load");
            model_id.to_string()
        };
        let candle = add(0x11, RuntimeBinding::Candle);
        let with_profile = add(0x22, RuntimeBinding::GenieX);
        let without_profile = add(0x33, RuntimeBinding::GenieX);
        let catalog = ModelCatalog::from_registry(Arc::new(models));
        let loaded = || {
            let mut inventory = inventory();
            inventory.local = catalog.list().into_iter().map(|entry| OperatorChatModelRow {
                model_id: entry.model_id,
                display_name: entry.display_name,
                runtime_binding: entry.runtime_binding,
                ready: entry.ready,
                engine_profile: None,
                chat_requires_engine_profile: true,
                standard_engine_profile: None,
                no_engine_profile_reason: None,
            }).collect();
            inventory
        };
        let state = |inventory: &OperatorChatModelInventory| -> BTreeMap<String, (bool, bool)> {
            inventory.local.iter()
                .map(|row| (row.model_id.clone(), (row.ready, row.chat_requires_engine_profile)))
                .collect()
        };
        let snapshot = EngineProfileSnapshotV1::new(handshake_dexterity::EngineProfile {
            id: "listed".into(), revision: 1,
            model: handshake_dexterity::Model {
                id: "profile-model".into(), format: handshake_dexterity::ModelFormat::GgufQ4_0,
                content_sha256: "22".repeat(32), compiled_context: None,
            },
            engine: handshake_dexterity::Engine::GenieXLlamaCpp, device: handshake_dexterity::Device::Cpu,
            preset: handshake_dexterity::Preset {
                name: "listed".into(), context_limit: 2048, max_tokens: 128,
                sampling: handshake_dexterity::Sampling::LlamaCpp { temperature: 0.7, top_k: 40, top_p: 0.95, min_p: 0.05 },
            },
        }).expect("engine profile");
        let definition = |id: &str, revisions: Vec<EngineProfileSnapshotV1>| EngineProfileDefinitionV1 {
            profile_id: id.to_owned(), revisions, head_generation: 1, tombstoned: false,
        };
        let registry = EngineProfileRegistryV1 {
            profiles: vec![definition("damaged", Vec::new()), definition("listed", vec![snapshot])],
            ..Default::default()
        };

        let mut listed = loaded();
        add_engine_profiles(&mut listed, Some(&catalog), Ok(registry));
        assert_eq!(state(&listed), BTreeMap::from([
            ("profile-model".to_owned(), (true, false)),
            (candle.clone(), (true, true)),
            (without_profile.clone(), (false, true)),
        ]));
        assert_eq!(listed.notes, ["engine_profile_damaged"]);

        let mut unread = loaded();
        add_engine_profiles(&mut unread, Some(&catalog), Err(EngineProfileError::StorageUnavailable));
        assert_eq!(state(&unread), BTreeMap::from([
            (candle, (true, true)), (with_profile, (false, true)), (without_profile, (false, true)),
        ]));
        assert_eq!(unread.notes, ["engine_profiles_unavailable"]);
        assert_eq!(unread.cloud_byok.len(), 1, "the cloud models stay listed");
        assert_eq!(unread.cloud_cli_bridge.len(), 1, "the command-line models stay listed");
    }

    #[test]
    fn canonical_ready_rows_are_launchable() {
        let inventory = inventory();
        let local = request(OperatorChatLaneKind::Local, "local-ready");
        assert_eq!(
            validate_launch_request_against_inventory(&local, &inventory),
            Ok(())
        );

        let mut cloud = request(OperatorChatLaneKind::Cloud, "claude-sonnet-4");
        cloud.cloud_provider = Some("anthropic".to_owned());
        assert_eq!(
            validate_launch_request_against_inventory(&cloud, &inventory),
            Ok(())
        );

        let mut cli = request(OperatorChatLaneKind::Cli, "gpt-5-codex");
        cli.cli_provider = Some("codex".to_owned());
        assert_eq!(
            validate_launch_request_against_inventory(&cli, &inventory),
            Ok(())
        );
    }

    #[test]
    fn provider_mismatch_and_unknown_provider_fail_closed() {
        let inventory = inventory();
        let mut mismatch = request(OperatorChatLaneKind::Local, "local-ready");
        mismatch.cloud_provider = Some("anthropic".to_owned());
        assert_eq!(
            validate_launch_request_against_inventory(&mismatch, &inventory),
            Err("provider_config_mismatch")
        );

        let mut unknown = request(OperatorChatLaneKind::Cloud, "claude-sonnet-4");
        unknown.cloud_provider = Some("gemini".to_owned());
        assert_eq!(
            validate_launch_request_against_inventory(&unknown, &inventory),
            Err("cloud_provider_unknown")
        );
    }

    #[test]
    fn unavailable_or_missing_inventory_rows_fail_closed() {
        let mut inventory = inventory();
        inventory.local[0].ready = false;
        inventory.cloud_byok[0].status = "unavailable".to_owned();
        inventory.subagents[0].status = "unavailable".to_owned();

        assert_eq!(
            validate_launch_request_against_inventory(
                &request(OperatorChatLaneKind::Local, "local-ready"),
                &inventory,
            ),
            Err("local_model_not_ready")
        );
        let mut cloud = request(OperatorChatLaneKind::Cloud, "claude-sonnet-4");
        cloud.cloud_provider = Some("anthropic".to_owned());
        assert_eq!(
            validate_launch_request_against_inventory(&cloud, &inventory),
            Err("byok_provider_unavailable")
        );
        assert_eq!(
            validate_launch_request_against_inventory(
                &request(
                    OperatorChatLaneKind::Subagent,
                    "subagent://operator-chat/coder",
                ),
                &inventory,
            ),
            Err("subagent_unavailable")
        );
    }

    #[test]
    fn launch_api_errors_do_not_echo_dynamic_provider_or_model_text() {
        let canary = "canary-secret-error";
        let (status, Json(body)) = launch_api_error(OperatorChatError::Invalid(canary.to_owned()));

        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body, json!({"error": "bad_request"}));
        assert!(!body.to_string().contains(canary));

        let busy = crate::swarm_orchestration::error::SwarmError::CheckoutLeaseConflict {
            key_kind: "canonical_path".to_owned(),
            key: canary.to_owned(),
        };
        let (status, Json(body)) = launch_api_error(OperatorChatError::Swarm(busy));
        assert_eq!((status, body), (StatusCode::CONFLICT, json!({"error": "folder_in_use"})));
    }

    #[test]
    fn an_incomplete_cancel_names_its_sessions_and_the_stored_end_but_not_what_failed() {
        use crate::swarm_orchestration::{error::SwarmError, ids::ModelInstanceId};
        let instance_id = ModelInstanceId::new(crate::model_runtime::ModelId::new_v7(), 3);
        for cancelled in [true, false] {
            let error = SwarmError::RoutingCancelCleanupIncomplete {
                cancelled,
                instance_ids: vec![instance_id],
                detail: "canary-store-text".to_owned(),
            };
            let (status, Json(body)) = launch_api_error(OperatorChatError::Swarm(error));

            assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
            // The whole body, so it holds no other text.
            assert_eq!(body, json!({ "error": "routing_cancel_cleanup_incomplete", "cancelled": cancelled,
                "cleanup_pending_instance_ids": [instance_id.to_string()] }));
        }
    }
}

#[cfg(feature = "runtime-full")]
pub use paired_preparation::{
    prepare_operator_chat_operation, OperatorChatPreparationState, PreparedOperatorChatOperation,
    prepare_operator_chat_first, prepare_operator_chat_second,
    PreparedOperatorChatFirst, PreparedOperatorChatSecond,
};

#[cfg(feature = "runtime-full")]
mod paired_preparation {
    use std::any::Any;
    use std::future::Future;
    use std::panic::AssertUnwindSafe;
    use std::pin::Pin;
    use std::sync::Arc;

    use axum::http::HeaderMap;
    use futures::FutureExt;
    use tokio::time::{timeout_at, Instant};

    use crate::api::jobs::CreateJobRequest;
    use crate::jobs::{JobAdmission, JobAdmissionError};
    use crate::swarm_orchestration::operator_chat::{
        OperatorChatAdmissionSlot, OwnedOperatorChatOperation,
        AwaitingParent, OperatorChatSubmissionError,
    };
    use crate::AppState;

    type OriginalFuture = Pin<Box<dyn Future<Output = Result<JobAdmission, JobAdmissionError>> + Send + 'static>>;

    enum PreparationSlot {
        Pending(OriginalFuture),
        Prepared(JobAdmission),
        ReturnedError(JobAdmissionError),
        PanickedUnknown {
            original_future: OriginalFuture,
            payload: Box<dyn Any + Send>,
        },
    }

    pub enum OperatorChatPreparationState<'a> {
        Pending,
        Prepared,
        ReturnedError(&'a JobAdmissionError),
        PanickedUnknown,
    }

    impl PreparationSlot {
        fn view(&self) -> OperatorChatPreparationState<'_> {
            match self {
                Self::Pending(_) => OperatorChatPreparationState::Pending,
                Self::Prepared(_) => OperatorChatPreparationState::Prepared,
                Self::ReturnedError(error) => OperatorChatPreparationState::ReturnedError(error),
                Self::PanickedUnknown { original_future, payload } => {
                    // Retain both original owners without exposing or polling the poisoned future.
                    let _ = (original_future, payload);
                    OperatorChatPreparationState::PanickedUnknown
                }
            }
        }
    }

    /// Owns preparation only. Registry retention is not an owner/parent-entry lease or ActiveHold.
    #[must_use = "retain the original preparation owner on pending, error or panic"]
    pub struct PreparedOperatorChatOperation {
        state: Arc<AppState>,
        original_deadline: Instant,
        // The options are taken only during synchronous ownership transfer, never across await.
        first: Option<PreparationSlot>,
        second: Option<PreparationSlot>,
    }

    /// Capture exactly the two requests consumed by the paired-initial service, without a POST.
    pub fn prepare_operator_chat_operation(
        state: Arc<AppState>,
        headers: HeaderMap,
        first: CreateJobRequest,
        second: CreateJobRequest,
        original_deadline: Instant,
    ) -> PreparedOperatorChatOperation {
        let first = Box::pin(crate::api::jobs::prepare_job_admission(state.clone(), headers.clone(), first));
        let second = Box::pin(crate::api::jobs::prepare_job_admission(state.clone(), headers, second));
        PreparedOperatorChatOperation {
            state, original_deadline,
            first: Some(PreparationSlot::Pending(first)),
            second: Some(PreparationSlot::Pending(second)),
        }
    }

    impl PreparedOperatorChatOperation {
        /// A cancelled or expired borrowed wait leaves the same future in this owner.
        pub async fn prepare(&mut self) {
            poll_original(&mut self.first, self.original_deadline).await;
            if matches!(self.first.as_ref(), Some(PreparationSlot::Prepared(_))) {
                poll_original(&mut self.second, self.original_deadline).await;
            }
        }

        pub fn preparation(&self, slot: OperatorChatAdmissionSlot) -> OperatorChatPreparationState<'_> {
            match slot {
                OperatorChatAdmissionSlot::First => self.first.as_ref(),
                OperatorChatAdmissionSlot::Second => self.second.as_ref(),
            }.expect("original preparation slot is retained outside synchronous transfer").view()
        }

        pub fn into_operation(mut self) -> Result<OwnedOperatorChatOperation, Self> {
            if !matches!(self.first.as_ref(), Some(PreparationSlot::Prepared(_)))
                || !matches!(self.second.as_ref(), Some(PreparationSlot::Prepared(_))) {
                return Err(self);
            }
            let (Some(PreparationSlot::Prepared(first)), Some(PreparationSlot::Prepared(second))) =
                (self.first.take(), self.second.take()) else {
                    unreachable!("both private slots were checked before synchronous transfer")
                };
            Ok(OwnedOperatorChatOperation::prepare_with_workflow_engine_owner(first, second, self.state, self.original_deadline))
        }
    }


    #[must_use = "retain the original preparation until transfer or actual settlement"]
    pub struct PreparedOperatorChatFirst {
        state: Arc<AppState>,
        original_deadline: Instant,
        first: Option<PreparationSlot>,
    }

    pub fn prepare_operator_chat_first(
        state: Arc<AppState>,
        headers: HeaderMap,
        first: CreateJobRequest,
        original_deadline: Instant,
    ) -> PreparedOperatorChatFirst {
        let original = Box::pin(crate::api::jobs::prepare_job_admission(state.clone(), headers, first));
        PreparedOperatorChatFirst {
            state, original_deadline, first: Some(PreparationSlot::Pending(original)),
        }
    }

    impl PreparedOperatorChatFirst {
        pub async fn prepare(&mut self) {
            poll_original(&mut self.first, self.original_deadline).await;
        }

        pub fn preparation(&self) -> OperatorChatPreparationState<'_> {
            self.first.as_ref().expect("original preparation remains owned before transfer").view()
        }

        pub fn into_operation(mut self) -> Result<OwnedOperatorChatOperation<AwaitingParent>, Self> {
            if !matches!(self.first.as_ref(), Some(PreparationSlot::Prepared(_))) {
                return Err(self);
            }
            let Some(PreparationSlot::Prepared(first)) = self.first.take() else {
                unreachable!("private prepared state checked before synchronous transfer")
            };
            Ok(OwnedOperatorChatOperation::prepare_first_with_workflow_engine_owner(
                first, self.state, self.original_deadline,
            ))
        }
    }

    #[must_use = "retain the parent operation and original second preparation on every unresolved state"]
    pub struct PreparedOperatorChatSecond {
        operation: OwnedOperatorChatOperation<AwaitingParent>,
        second: Option<PreparationSlot>,
        bound: bool,
        extension_error: Option<OperatorChatSubmissionError>,
        extension_panic: Option<Box<dyn Any + Send>>,
    }

    pub fn prepare_operator_chat_second(
        operation: OwnedOperatorChatOperation<AwaitingParent>,
        headers: HeaderMap,
        second: CreateJobRequest,
    ) -> PreparedOperatorChatSecond {
        let state = operation.first_owner().state().clone();
        let original = Box::pin(crate::api::jobs::prepare_job_admission(state, headers, second));
        PreparedOperatorChatSecond {
            operation, second: Some(PreparationSlot::Pending(original)),
            bound: false, extension_error: None, extension_panic: None,
        }
    }

    impl PreparedOperatorChatSecond {
        pub fn operation_mut(&mut self) -> &mut OwnedOperatorChatOperation<AwaitingParent> {
            &mut self.operation
        }

        pub fn preparation(&self) -> OperatorChatPreparationState<'_> {
            self.second.as_ref().expect("original second preparation retained before transfer").view()
        }

        pub fn extension_error(&self) -> Option<&OperatorChatSubmissionError> {
            self.extension_error.as_ref()
        }

        pub fn extension_panicked(&self) -> bool { self.extension_panic.is_some() }

        pub async fn prepare(&mut self) {
            if self.bound || self.extension_error.is_some() || self.extension_panic.is_some() {
                return;
            }
            let deadline = self.operation.first_owner().original_deadline();
            poll_original(&mut self.second, deadline).await;
            let Some(PreparationSlot::Prepared(second)) = self.second.as_ref() else { return };
            match AssertUnwindSafe(self.operation.bind_second(second)).catch_unwind().await {
                Ok(Ok(())) => self.bound = true,
                Ok(Err(error)) => self.extension_error = Some(error),
                Err(payload) => self.extension_panic = Some(payload),
            }
        }
    }

    impl PreparedOperatorChatSecond {
        /// Report only an observed, never-submitted child; keep every owner retained.
        pub async fn settle_child_preparation(&mut self) -> bool {
            if self.extension_panic.is_some() {
                return false;
            }
            let deadline = self.operation.first_owner().original_deadline();
            poll_original(&mut self.second, deadline).await;
            let Some(PreparationSlot::Prepared(admission)) = self.second.as_mut() else {
                return false;
            };
            if let Err(payload) = std::panic::catch_unwind(AssertUnwindSafe(|| {
                admission.cancellation().cancel();
            })) {
                self.extension_panic = Some(payload);
                return false;
            }
            match AssertUnwindSafe(admission.settle(deadline)).catch_unwind().await {
                Ok(crate::storage::JobSubmissionSettlement::NotSubmitted) => true,
                Ok(_) => false,
                Err(payload) => {
                    self.extension_panic = Some(payload);
                    false
                }
            }
        }

        pub fn into_operation(mut self) -> Result<OwnedOperatorChatOperation, Self> {
            if !self.bound || self.extension_error.is_some() || self.extension_panic.is_some()
                || !matches!(self.second.as_ref(), Some(PreparationSlot::Prepared(_)))
            {
                return Err(self);
            }
            let Some(PreparationSlot::Prepared(second)) = self.second.take() else {
                unreachable!("private prepared state checked before synchronous transfer")
            };
            match self.operation.extend_second(second) {
                Ok(operation) => Ok(operation),
                Err(rejected) => {
                    let (operation, second, reason, payload) = rejected.into_parts();
                    Err(Self {
                        operation, second: Some(PreparationSlot::Prepared(second)),
                        bound: self.bound, extension_error: Some(reason), extension_panic: payload,
                    })
                }
            }
        }
    }

    async fn poll_original(slot: &mut Option<PreparationSlot>, original_deadline: Instant) {
        let outcome = match slot.as_mut() {
            Some(PreparationSlot::Pending(original_future)) => {
                timeout_at(original_deadline, AssertUnwindSafe(original_future.as_mut()).catch_unwind()).await
            }
            _ => return,
        };
        match outcome {
            Err(_) => {} // The borrowed timeout wrapper drops; the original future remains owned.
            Ok(Ok(Ok(admission))) => *slot = Some(PreparationSlot::Prepared(admission)),
            Ok(Ok(Err(error))) => *slot = Some(PreparationSlot::ReturnedError(error)),
            Ok(Err(payload)) => {
                let Some(PreparationSlot::Pending(original_future)) = slot.take() else {
                    unreachable!("only the original pending future is polled")
                };
                // This preserves custody, not resources already unwound inside the supplier.
                *slot = Some(PreparationSlot::PanickedUnknown { original_future, payload });
            }
        }
    }
}

#[cfg(test)]
mod local_execution_revision_wire_contract {
    use super::*;

    #[test]
    fn existing_gui_launch_json_does_not_require_client_revision_hints() {
        let input: ScopedOperatorChatLaunchRequest = serde_json::from_value(json!({
            "lane_kind":"local","model_id":"fixture-model","working_dir":"fixture-worktree",
            "prompt":"fixture prompt","owner_session_id":"fixture-owner"
        })).unwrap();
        assert!(input.local_execution_revisions.is_none());
        assert_eq!(input.request.model_id,"fixture-model");
        let hinted: ScopedOperatorChatLaunchRequest = serde_json::from_value(json!({
            "lane_kind":"local","model_id":"fixture-model","working_dir":"fixture-worktree",
            "prompt":"fixture prompt","owner_session_id":"fixture-owner","local_execution_revisions":[7,9]
        })).unwrap();
        assert_eq!(hinted.local_execution_revisions,Some((7,9)));
    }
}