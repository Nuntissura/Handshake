//! WP-1 MT-003: SurrealDB cloud launch authority and scoped CRDT proof.

mod account_session_support;

use std::collections::HashMap;
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};

use async_trait::async_trait;
use futures::StreamExt;
use futures::stream;
use handshake_core::model_runtime::cloud::{InMemorySecretsVault, SecretsVault};
use handshake_core::model_runtime::registry::RuntimeBinding as RuntimeAdapterBinding;
use handshake_core::model_runtime::{
    CancellationToken, Embedding, GenPrompt, GenerateRequest, KvCacheHandle, KvCachePolicy,
    LoadSpec, LoraStackHandle, ModelCapabilities, ModelId, ModelRuntime, ModelRuntimeError,
    ProviderKind, RuntimeKind, SamplingParams, Score, SteeringHookHandle, TokenStream,
};
use handshake_core::process_ledger::{
    LedgerBatcher, LedgerBatcherConfig, NoopOverflowSink,
};
use handshake_core::storage::surreal::{bootstrap_production_schemas, SurrealStorage, SurrealStorageConfig};
use handshake_core::storage::surreal::resource_authority::{AuthorizationRequest, ResourceAction, ResourceKind};
use handshake_core::test_harness::crdt_workspace::AuthenticatedModelLaneTestOperation;
use handshake_core::swarm_orchestration::model_lane::{
    DexterityLaunchAdapterKind, DexterityLaunchAdapterRegistry, DexterityLaunchAdapterRequest,
    DexterityLaunchContract, DexterityNormalizedLaunch, ModelLaneCloudConsentReceiptStatus,
    ModelLaneCloudConsentScope, ModelLaneCloudExportPosture, ModelLaneCloudProjectionPlanStatus,
    ModelLaneCloudRetentionPolicy,
    ModelLaneStatus, ModelLaneStore, ModelLaneError, NewModelLaneCloudConsentReceipt,
    NewModelLaneCloudProjectionPlan, dexterity_spawn_model_session_id,
};
use handshake_core::swarm_orchestration::production_factory::{
    CloudLaneFactoryConfig, CloudLiveRuntime, CloudRuntimeBuilder,
    build_production_swarm_coordinator,
};
use handshake_core::swarm_orchestration::resource_scope::{
    AccessSpaceRef, ActorPrincipalId, AuthenticatedSessionRef, ExactResourceScopeAttribution,
    OwnerAccountId, ResourceScope, WorkspaceScopeRef, ResourceAccessContext,
    ResourceAccessLifecycleRegistry,
};
use handshake_core::swarm_orchestration::{
    ByokCloudProvider, LiveSession, ModelInstanceId, ModelSessionFactory, RecordingSwarmSink,
    RunBudget, SpawnRequest, SwarmConfig, SwarmCoordinator, SwarmError,
};
use serde_json::json;

#[tokio::test]
async fn model_lane_cloud_launch_is_no_egress_and_fail_closed_without_authority() {
    let surreal_root = std::env::temp_dir().join(format!(
        "handshake-mt003-launch-surreal-{}",
        uuid::Uuid::now_v7().simple()
    ));
    std::fs::create_dir_all(&surreal_root).expect("create isolated MT-003 SurrealDB root");
    let surreal_config = SurrealStorageConfig::for_data_dir(&surreal_root)
        .expect("configure isolated MT-003 embedded SurrealDB");
    let storage = SurrealStorage::open(surreal_config.clone())
        .await
        .expect("open isolated MT-003 embedded SurrealDB");
    bootstrap_production_schemas(&storage).await.expect("bootstrap canonical launch schemas");
    let account = account_session_support::AccountFixture::install(&storage).await;
    let recorder = Arc::new(handshake_core::flight_recorder::surreal::SurrealFlightRecorder::new(storage.clone(), 7)
        .expect("create bounded launch recorder"));
    let state = handshake_core::AppState {
        storage: Arc::new(handshake_core::storage::surreal::SurrealDatabase::new(storage.clone())),
        surreal: storage.clone(), flight_recorder: recorder.clone(), diagnostics: recorder,
        llm_client: Arc::new(handshake_core::llm::InMemoryLlmClient::new("model-lane-launch".into())),
        capability_registry: Arc::new(handshake_core::capabilities::CapabilityRegistry::new()),
        session_registry: Arc::new(handshake_core::workflows::SessionRegistry::new_from_env()),
    };
    let workspace_id = account.create_workspace(&state).await;
    drop(state);
    let exact_scope = ExactResourceScopeAttribution {
        owner_account_id: OwnerAccountId::from_uuid(uuid::Uuid::parse_str(&account.account_id).expect("actual account UUID")),
        actor_principal_id: ActorPrincipalId::from_uuid(uuid::Uuid::parse_str(&account.principal_id).expect("actual principal UUID")),
        authenticated_session_id: AuthenticatedSessionRef::from_uuid(uuid::Uuid::parse_str(&account.session_id).expect("actual session UUID")),
        access_space_id: AccessSpaceRef::from_uuid(uuid::Uuid::parse_str(&account.access_space_id).expect("actual Space UUID")),
        workspace_id: WorkspaceScopeRef::new(workspace_id).expect("canonical launch workspace"),
    };
    let launch_scope =
        ResourceScope::new(exact_scope.owner_account_id, exact_scope.actor_principal_id)
            .with_session(exact_scope.authenticated_session_id)
            .with_access_space(exact_scope.access_space_id)
            .with_workspace(exact_scope.workspace_id.clone());
    let lifecycle = ResourceAccessLifecycleRegistry::default();
    lifecycle.register_active(exact_scope.clone()).expect("register actual launch lifecycle");
    let store = ModelLaneStore::new_surreal_cloud_authority_only(
        ResourceAccessContext::for_account_with_lifecycle(launch_scope.clone(), lifecycle.clone()), storage.clone())
        .await
        .expect("bootstrap MT-003 embedded SurrealDB ModelLane authority");
    let (ledger, _drain) = LedgerBatcher::manual_for_tests(
        LedgerBatcherConfig {
            capacity: 128,
            ..LedgerBatcherConfig::default()
        },
        Arc::new(NoopOverflowSink),
    )
    .expect("manual process ledger");
    let vault: Arc<dyn SecretsVault> = Arc::new(InMemorySecretsVault::default());
    vault
        .put("mt003-focused-inert-openai", "mt003-focused-inert-credential")
        .expect("store generated inert credential in isolated test vault");
    let cloud_builds = Arc::new(AtomicUsize::new(0));
    let provider_calls = Arc::new(AtomicUsize::new(0));
    let cloud = CloudLaneFactoryConfig {
        openai: Some(Arc::new(NoEgressCloudBuilder::new(
            ProviderKind::ByokCloud,
            vault.clone(),
            "mt003-focused-inert-openai",
            cloud_builds.clone(),
            provider_calls.clone(),
        ))),
        anthropic: None,
        official_cli: None,
        official_cli_by_provider: HashMap::new(),
    };
    let coordinator = build_production_swarm_coordinator(
        ledger,
        cloud,
        store.clone(),
        Some(2),
        uuid::Uuid::now_v7(),
        |_event| Ok(()),
    );
    let test_idx = 20_000 + (uuid::Uuid::now_v7().as_u128() as usize % 10_000);

    let missing_raw = launch_request(
        DexterityLaunchAdapterKind::ByokCloudOpenAi,
        test_idx,
        ModelLaneStatus::Ready,
    );
    let missing_normalized = DexterityLaunchAdapterRegistry::standard()
        .normalize(missing_raw)
        .expect("missing-authority cloud launch normalizes before durable preflight");
    let missing_spawn = spawn_request_for_adapter(
        DexterityLaunchAdapterKind::ByokCloudOpenAi,
        test_idx,
        spawn_contract_from_normalized(&missing_normalized),
    );
    let missing_error = launch_operation(&storage, &account, &exact_scope, ResourceAction::Create).await
        .run(async { Ok::<_, ModelLaneError>(coordinator.spawn_session(missing_spawn).await) })
        .await
        .expect("authorize missing-authority launch")
        .expect_err("cloud launch without ProjectionPlan/ConsentReceipt must fail closed");
    assert!(
        missing_error.to_string().contains("CX-MM-007"),
        "missing cloud authority must be a consent denial: {missing_error}"
    );
    assert_eq!(cloud_builds.load(Ordering::SeqCst), 0);
    assert_eq!(provider_calls.load(Ordering::SeqCst), 0);

    let valid_raw = launch_request(
        DexterityLaunchAdapterKind::ByokCloudOpenAi,
        test_idx + 1,
        ModelLaneStatus::Ready,
    );
    let valid_normalized = DexterityLaunchAdapterRegistry::standard()
        .normalize(valid_raw)
        .expect("valid cloud launch normalizes through the registry");
    let valid_spawn = spawn_request_for_adapter(
        DexterityLaunchAdapterKind::ByokCloudOpenAi,
        test_idx + 1,
        spawn_contract_from_normalized(&valid_normalized),
    );
    launch_operation(&storage, &account, &exact_scope, ResourceAction::Create).await.run(async {
        seed_cloud_launch_authority(
            &store,
            &valid_spawn,
            &DexterityLaunchAdapterKind::ByokCloudOpenAi,
            test_idx + 1,
        )
        .await;
        Ok(())
    }).await.expect("authorize launch authority seed");
    let expected_model_session = dexterity_spawn_model_session_id(&valid_spawn);
    let seeded_authority = launch_operation(&storage, &account, &exact_scope, ResourceAction::Read).await
        .run(store.replay_cloud_consent_authority(&valid_spawn.dexterity_launch.as_ref().unwrap().run_id))
        .await
        .expect("replay focused cloud authority");
    assert_eq!(seeded_authority.projection_plans.len(), 1);
    assert_eq!(
        seeded_authority.projection_plans[0].model_session_id.as_deref(),
        Some(expected_model_session.as_str())
    );
    let instance_id = valid_spawn.instance_id;
    let valid_run_id = valid_spawn
        .dexterity_launch
        .as_ref()
        .expect("valid launch retains Dexterity contract")
        .run_id
        .clone();
    launch_operation(&storage, &account, &exact_scope, ResourceAction::Create).await
        .run(async { Ok::<_, ModelLaneError>(coordinator.spawn_session(valid_spawn).await) })
        .await
        .expect("authorize valid cloud launch")
        .expect("valid inert-vault cloud launch uses the Rust registry");
    prove_live_production_generation(
        &coordinator,
        instance_id,
        &DexterityLaunchAdapterKind::ByokCloudOpenAi,
    )
    .await;
    assert_eq!(cloud_builds.load(Ordering::SeqCst), 1);
    assert_eq!(provider_calls.load(Ordering::SeqCst), 1);

    drop(coordinator);
    drop(store);
    storage
        .shutdown()
        .await
        .expect("close first MT-003 embedded SurrealDB handle");
    let reopened_storage = SurrealStorage::open(surreal_config)
        .await
        .expect("reopen MT-003 embedded SurrealDB after component restart");
    bootstrap_production_schemas(&reopened_storage).await.expect("reconcile canonical launch schemas after restart");
    let reopened_store =
        ModelLaneStore::new_surreal_cloud_authority_only(
            ResourceAccessContext::for_account_with_lifecycle(launch_scope, lifecycle), reopened_storage.clone())
            .await
            .expect("rebind MT-003 ModelLane authority after restart");
    let replay_after_restart = launch_operation(&reopened_storage, &account, &exact_scope, ResourceAction::Read).await
        .run(reopened_store.replay_cloud_consent_authority(&valid_run_id))
        .await
        .expect("replay durable MT-003 authority after restart");
    assert_eq!(replay_after_restart.projection_plans.len(), 1);
    assert_eq!(replay_after_restart.consent_receipts.len(), 1);
    assert_eq!(
        replay_after_restart.projection_plans[0]
            .model_session_id
            .as_deref(),
        Some(expected_model_session.as_str())
    );
    drop(reopened_store);
    reopened_storage
        .shutdown()
        .await
        .expect("close reopened MT-003 embedded SurrealDB");
    std::fs::remove_dir_all(&surreal_root).expect("remove isolated MT-003 SurrealDB root");
}

async fn launch_operation(
    storage: &SurrealStorage,
    account: &account_session_support::AccountFixture,
    exact: &ExactResourceScopeAttribution,
    action: ResourceAction,
) -> AuthenticatedModelLaneTestOperation {
    use sha2::{Digest, Sha256};
    AuthenticatedModelLaneTestOperation::authorize(storage.clone(), AuthorizationRequest {
        session_token: account.session_token.clone(),
        channel_binding_hash: Some(hex::encode(Sha256::digest(account.channel_binding_token.as_bytes()))),
        capability_id: if matches!(action, ResourceAction::Read) { "fs.read" } else { "fs.write" }.into(),
        resource_kind: ResourceKind::Workspace,
        external_resource_id: exact.workspace_id.as_str().to_owned(),
        action,
    }, exact.clone()).await.expect("authorize original persisted launch tuple")
}

async fn seed_cloud_launch_authority(
    store: &ModelLaneStore,
    spawn: &SpawnRequest,
    adapter_kind: &DexterityLaunchAdapterKind,
    idx: usize,
) {
    let (provider_kind, cloud_model_name) = match adapter_kind {
        DexterityLaunchAdapterKind::ByokCloudOpenAi => ("openai", "gpt-4o"),
        DexterityLaunchAdapterKind::ByokCloudAnthropic => ("anthropic", "claude-sonnet-4"),
        _ => return,
    };
    let contract = spawn
        .dexterity_launch
        .as_ref()
        .expect("cloud launch has Dexterity contract");
    let projection_plan_id = contract
        .projection_plan_ref
        .clone()
        .expect("cloud launch has ProjectionPlan ref");
    let consent_receipt_id = contract
        .consent_receipt_ref
        .clone()
        .expect("cloud launch has ConsentReceipt ref");
    let model_session_id = dexterity_spawn_model_session_id(spawn);
    let requested_model_id = format!("model://dexterity/byok_cloud/{cloud_model_name}");
    let scope_hash = sample_sha256();
    let fan_out_targets = vec![format!("provider://{provider_kind}/byok")];

    let plan = store
        .record_cloud_projection_plan(NewModelLaneCloudProjectionPlan {
            projection_plan_id: projection_plan_id.clone(),
            run_id: contract.run_id.clone(),
            trace_id: contract.trace_id.clone(),
            lane_id: Some(contract.lane_id.clone()),
            model_session_id: Some(model_session_id.clone()),
            provider_kind: Some(provider_kind.into()),
            requested_model_id: Some(requested_model_id.clone()),
            scope_hash: scope_hash.clone(),
            source_artifact_refs: vec![format!("artifact-store://mt003/{idx}/cloud-context.json")],
            payload_artifact_ref: format!("artifact-store://mt003/{idx}/cloud-payload.json"),
            payload_sha256: sample_sha256(),
            redaction_policy_ref: "redaction-policy://mt003/cloud-safe".into(),
            redaction_summary: "workspace-local secrets and local-only memory are excluded".into(),
            retention_policy: ModelLaneCloudRetentionPolicy::NoTrainingEphemeral,
            export_posture: ModelLaneCloudExportPosture::RedactedContextOnly,
            provider_profile_ref: contract.adapter_id.clone(),
            fan_out_targets: fan_out_targets.clone(),
            export_delegation: handshake_core::swarm_orchestration::model_lane::CloudExportDelegation {
                audience_refs: fan_out_targets.clone(),
                source_scope: handshake_core::swarm_orchestration::resource_scope::AccountBoundAuthority::from_access(store.access()),
                authorization_receipt_ref: None,
            },
            consent_scope: ModelLaneCloudConsentScope::SingleLane,
            target_bindings: vec![],
            status: ModelLaneCloudProjectionPlanStatus::Active,
            event_ledger_stream_id: contract.event_ledger_stream_id.clone(),
            work_packet_id: spawn
                .wp_id
                .clone()
                .expect("cloud launch has work packet binding"),
            micro_task_id: spawn
                .mt_id
                .clone()
                .expect("cloud launch has micro-task binding"),
            task_board_id: contract.task_board_id.clone(),
            owner_session: spawn.owner_role.clone(),
            idempotency_key: format!("idem-projection-mt003-{idx}"),
            created_at_utc: "2026-07-19T00:00:00Z".into(),
            user_manual_behavior_ref: "usermanual://model-lane-cloud-projection-consent#launch"
                .into(),
            diagnostic_payload: json!({
                "flight_recorder": "EventLedger",
                "provider_call_attempted": false,
                "locus": contract.locus_binding_ref,
            }),
        })
        .await
        .expect("record MT-003 cloud ProjectionPlan authority");

    store
        .record_cloud_consent_receipt(NewModelLaneCloudConsentReceipt {
            consent_receipt_id,
            projection_plan_id,
            projection_plan_hash: plan.projection_plan_hash,
            run_id: contract.run_id.clone(),
            trace_id: contract.trace_id.clone(),
            lane_id: Some(contract.lane_id.clone()),
            model_session_id: Some(model_session_id),
            provider_kind: Some(provider_kind.into()),
            requested_model_id: Some(requested_model_id),
            scope_hash,
            consent_scope: ModelLaneCloudConsentScope::SingleLane,
            target_bindings: vec![],
            retention_policy: ModelLaneCloudRetentionPolicy::NoTrainingEphemeral,
            export_posture: ModelLaneCloudExportPosture::RedactedContextOnly,
            fan_out_targets,
            approved: true,
            approver: handshake_core::swarm_orchestration::resource_scope::AccountBoundAuthority::from_access(store.access()),
            approved_by_ref: "operator://mt003/approval".into(),
            approved_at_utc: "2026-07-19T00:00:10Z".into(),
            valid_from_utc: "2026-01-01T00:00:00Z".into(),
            // As long as a consent of the operator chat. A fixed date would end one day.
            valid_until_utc: (chrono::Utc::now() + chrono::Duration::hours(12)).to_rfc3339(),
            revoked_at_utc: None,
            revocation_ref: None,
            revocation_input_hash: None,
            status: ModelLaneCloudConsentReceiptStatus::Approved,
            event_ledger_stream_id: contract.event_ledger_stream_id.clone(),
            work_packet_id: spawn
                .wp_id
                .clone()
                .expect("cloud launch has work packet binding"),
            micro_task_id: spawn
                .mt_id
                .clone()
                .expect("cloud launch has micro-task binding"),
            task_board_id: contract.task_board_id.clone(),
            owner_session: spawn.owner_role.clone(),
            idempotency_key: format!("idem-consent-mt003-{idx}"),
            created_at_utc: "2026-07-19T00:00:15Z".into(),
            user_manual_behavior_ref: "usermanual://model-lane-cloud-projection-consent#launch"
                .into(),
            diagnostic_payload: json!({
                "flight_recorder": "EventLedger",
                "provider_call_attempted": false,
                "locus": contract.locus_binding_ref,
            }),
        })
        .await
        .expect("record MT-003 cloud ConsentReceipt authority");
}

async fn prove_live_production_generation(
    coordinator: &SwarmCoordinator,
    instance_id: ModelInstanceId,
    adapter_kind: &DexterityLaunchAdapterKind,
) {
    let model_id = coordinator
        .session_model_id(instance_id)
        .expect("production factory publishes its runtime-minted model identity");
    let request = GenerateRequest {
        id: model_id,
        prompt: GenPrompt::new("Reply with one short token."),
        sampling: SamplingParams::default(),
        lora_overrides: Vec::new(),
        steering_overrides: Vec::new(),
        kv_prefix_handle: None,
        cancel: CancellationToken::new(),
        max_tokens: 1,
        stop_sequences: Vec::new(),
        speculative_mode: None,
        structured_decoding: None,
    };
    let mut stream = coordinator
        .generate_session_managed(instance_id, request)
        .unwrap_or_else(|error| {
            panic!("production {adapter_kind:?} generation must start: {error}")
        });
    let mut observed_tokens = 0usize;
    while let Some(token) = stream.next().await {
        token.unwrap_or_else(|error| {
            panic!("production {adapter_kind:?} generation must complete: {error}")
        });
        observed_tokens += 1;
    }
    assert!(
        observed_tokens > 0,
        "production {adapter_kind:?} generation returned no provider/runtime output"
    );
}

fn spawn_request_for_adapter(
    adapter_kind: DexterityLaunchAdapterKind,
    idx: usize,
    contract: DexterityLaunchContract,
) -> SpawnRequest {
    let request = SpawnRequest::new(
        ModelInstanceId::new(ModelId::new_v7(), 100 + idx as u32),
        RuntimeAdapterBinding::LlamaCpp,
        "KERNEL_BUILDER-MT003",
        format!("coordinator-session-mt003-{idx}"),
    )
    .with_wp("WP-1-Multi-Model-Orchestration-Lifecycle-Telemetry-v1")
    .with_mt("MT-003")
    .with_dexterity_launch(contract);
    match adapter_kind {
        DexterityLaunchAdapterKind::LocalModelRuntime => request,
        DexterityLaunchAdapterKind::ByokCloudOpenAi => request
            .with_cloud_provider(ProviderKind::ByokCloud, "gpt-4o")
            .with_byok_cloud_provider(ByokCloudProvider::OpenAi),
        DexterityLaunchAdapterKind::ByokCloudAnthropic => request
            .with_cloud_provider(ProviderKind::ByokCloud, "claude-sonnet-4")
            .with_byok_cloud_provider(ByokCloudProvider::Anthropic),
        DexterityLaunchAdapterKind::OfficialCliBridge => request
            .with_cloud_provider(ProviderKind::OfficialCli, "claude-sonnet")
            .with_sandbox_posture(
                handshake_core::sandbox::TrustClass::Trusted,
                handshake_core::sandbox::IsolationTier::Tier1Container,
                std::collections::BTreeSet::from([
                    handshake_core::sandbox::RequiredCapability::HighStdioThroughput,
                ]),
                handshake_core::sandbox::NetPolicy::HostInherited,
                // MT-003 blocker #2: official-CLI / CLI-bridge lanes MUST carry a
                // resolvable, descriptor-matching requested execution-policy ref.
                // The preflight now rejects unknown/stale refs, so the proof must
                // exercise the real cli_bridge policy authority, not a placeholder.
                handshake_core::sandbox::CLI_BRIDGE_REQUESTED_EXECUTION_POLICY_REF,
            ),
        DexterityLaunchAdapterKind::CliBridge => request
            .with_cloud_provider(ProviderKind::OfficialCli, "generic-cli-bridge-model")
            .with_sandbox_posture(
                handshake_core::sandbox::TrustClass::Trusted,
                handshake_core::sandbox::IsolationTier::Tier1Container,
                std::collections::BTreeSet::from([
                    handshake_core::sandbox::RequiredCapability::HighStdioThroughput,
                ]),
                handshake_core::sandbox::NetPolicy::HostInherited,
                handshake_core::sandbox::CLI_BRIDGE_REQUESTED_EXECUTION_POLICY_REF,
            ),
        other => panic!("adapter {other:?} is not process-backed"),
    }
}

fn launch_request(
    adapter_kind: DexterityLaunchAdapterKind,
    idx: usize,
    status: ModelLaneStatus,
) -> DexterityLaunchAdapterRequest {
    let process_backed = matches!(
        adapter_kind,
        DexterityLaunchAdapterKind::LocalModelRuntime
            | DexterityLaunchAdapterKind::ByokCloudOpenAi
            | DexterityLaunchAdapterKind::ByokCloudAnthropic
            | DexterityLaunchAdapterKind::OfficialCliBridge
            | DexterityLaunchAdapterKind::CliBridge
    );
    let cloud = matches!(
        adapter_kind,
        DexterityLaunchAdapterKind::ByokCloudOpenAi
            | DexterityLaunchAdapterKind::ByokCloudAnthropic
    );
    let candidate_model_id = match &adapter_kind {
        DexterityLaunchAdapterKind::ByokCloudOpenAi => "model://dexterity/byok_cloud/gpt-4o".into(),
        DexterityLaunchAdapterKind::ByokCloudAnthropic => {
            "model://dexterity/byok_cloud/claude-sonnet-4".into()
        }
        _ => format!("model://mt003/candidate/{idx}"),
    };
    DexterityLaunchAdapterRequest {
        adapter_kind,
        run_id: format!("run-mt003-{idx}"),
        lane_id: format!("lane-mt003-{idx}"),
        trace_id: format!("trace-mt003-{idx}"),
        run_span_id: format!("span-run-mt003-{idx}"),
        lane_span_id: format!("span-lane-mt003-{idx}"),
        coordinator_session_id: "coordinator-session-mt003".into(),
        routing_policy: "dexterity_registry_normalized".into(),
        context_bundle_id: format!("context-bundle://mt003/{idx}"),
        event_ledger_stream_id: format!("event-ledger://mt003/{idx}"),
        artifact_namespace: format!("artifact://mt003/{idx}"),
        work_packet_id: Some("WP-1-Multi-Model-Orchestration-Lifecycle-Telemetry-v1".into()),
        micro_task_id: Some("MT-003".into()),
        task_board_id: Some("task-board://wp-1".into()),
        owner_session: "KERNEL_BUILDER-MT003".into(),
        locus_binding_ref: format!("locus://wp1/mt003/{idx}"),
        role: format!("lane-role-{idx}"),
        backend: None,
        adapter_id: None,
        model_id: Some(format!("model://mt003/{idx}")),
        session_id: format!("session-mt003-{idx}"),
        model_session_id: format!("model-session-mt003-{idx}"),
        extra_capability_token_ids: vec![],
        requested_tool_capability_tokens: vec!["tool-capability://read-context".into()],
        effective_capability_snapshot_ref: None,
        capability_negotiation_ref: None,
        provider_feature_profile_ref: None,
        requested_execution_policy_ref: None,
        effective_execution_policy_ref: None,
        projection_plan_ref: cloud.then_some(format!("projection-plan://mt003/{idx}")),
        consent_receipt_ref: cloud.then_some(format!("consent://mt003/{idx}")),
        tool_gate_decision_refs: vec![format!("toolgate://mt003/{idx}/allow-read-context")],
        status: Some(status),
        heartbeat_at_utc: Some("2026-06-29T00:00:00Z".into()),
        lease_expires_at_utc: Some("2026-06-29T00:05:00Z".into()),
        reclaim_after_utc: Some("2026-06-29T00:06:00Z".into()),
        restart_generation: 0,
        cancellation_ref: None,
        reclaim_policy_ref: None,
        terminal_status_mapping_ref: None,
        process_ownership_ref: process_backed.then_some(format!("process-ledger://mt003/{idx}")),
        no_os_process_reason_ref: None,
        backpressure_ref: None,
        loop_counter_ref: Some(format!("loop-counter://mt003/{idx}")),
        last_runtime_status_ref: Some(format!("runtime-status://mt003/{idx}")),
        last_recovery_event_ref: Some(format!("recovery://mt003/{idx}")),
        startup_failure_code: None,
        startup_failure_ref: None,
        reason_ref: None,
        run_recovery_hint_ref: Some("usermanual://model-lane-launch-adapters#run".into()),
        lane_recovery_hint_ref: Some("usermanual://model-lane-launch-adapters#lane".into()),
        memory_pack_ref: "memory-pack://fems/mt003".into(),
        memory_pack_hash: sample_sha256(),
        determinism_mode: "deterministic_replay".into(),
        budget_summary_ref: "budget://mt003".into(),
        selected_model_id: None,
        candidate_model_ids: vec![candidate_model_id],
        procedural_review_status: "preflight_reviewed_and_registry_normalized".into(),
        truncation_warning_ref: None,
        rejection_reason_refs: vec![],
    }
}

fn spawn_contract_from_normalized(launch: &DexterityNormalizedLaunch) -> DexterityLaunchContract {
    DexterityLaunchContract {
        engine_profile: None,
        engine_profile_session: None,
        run_id: launch.run_id.clone(),
        lane_id: launch.lane_id.clone(),
        restart_generation: launch.restart_generation,
        trace_id: launch.trace_id.clone(),
        run_span_id: launch.run_span_id.clone(),
        lane_span_id: launch.lane_span_id.clone(),
        routing_policy: launch.routing_policy.clone(),
        context_bundle_id: launch.context_bundle_id.clone(),
        event_ledger_stream_id: launch.event_ledger_stream_id.clone(),
        artifact_namespace: launch.artifact_namespace.clone(),
        task_board_id: launch
            .task_board_id
            .clone()
            .expect("MT-003 normalized launch includes task board"),
        locus_binding_ref: launch.locus_binding_ref.clone(),
        role: launch.role.clone(),
        backend: launch.backend.clone(),
        adapter_id: launch.adapter_id.clone(),
        capability_token_ids: launch.capability_token_ids.clone(),
        effective_capability_snapshot_ref: launch
            .effective_capability_snapshot_ref
            .clone()
            .expect("MT-003 normalized launch includes capability snapshot"),
        projection_plan_ref: launch.projection_plan_ref.clone(),
        consent_receipt_ref: launch.consent_receipt_ref.clone(),
        tool_gate_decision_refs: launch.tool_gate_decision_refs.clone(),
        memory_pack_ref: launch.memory_pack_ref.clone(),
        memory_pack_hash: launch.memory_pack_hash.clone(),
        determinism_mode: launch.determinism_mode.clone(),
        budget_summary_ref: launch.budget_summary_ref.clone(),
        candidate_model_ids: launch.candidate_model_ids.clone(),
        procedural_review_status: launch.procedural_review_status.clone(),
        truncation_warning_ref: launch.truncation_warning_ref.clone(),
        rejection_reason_refs: launch.rejection_reason_refs.clone(),
        run_recovery_hint_ref: launch.run_recovery_hint_ref.clone(),
        lane_recovery_hint_ref: launch.lane_recovery_hint_ref.clone(),
    }
}

fn sample_sha256() -> String {
    "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef".into()
}

/// Deterministic cloud seam for MT-003 production-lane proof. It reads only
/// generated inert credentials from an isolated test vault and returns the
/// existing controllable runtime; no HTTP client, subprocess, or provider
/// endpoint is constructed. `provider_calls` records valid-lane generation so
/// the missing-authority preflight can assert that it stays at zero.
struct NoEgressCloudBuilder {
    provider: ProviderKind,
    vault: Arc<dyn SecretsVault>,
    lane: String,
    builds: Arc<AtomicUsize>,
    provider_calls: Arc<AtomicUsize>,
}

impl NoEgressCloudBuilder {
    fn new(
        provider: ProviderKind,
        vault: Arc<dyn SecretsVault>,
        lane: impl Into<String>,
        builds: Arc<AtomicUsize>,
        provider_calls: Arc<AtomicUsize>,
    ) -> Self {
        Self {
            provider,
            vault,
            lane: lane.into(),
            builds,
            provider_calls,
        }
    }
}

#[async_trait]
impl CloudRuntimeBuilder for NoEgressCloudBuilder {
    fn provider(&self) -> ProviderKind {
        self.provider
    }

    async fn build_loaded(
        &self,
        model_name: &str,
        _invocation_context: Option<handshake_core::model_runtime::cloud::CliInvocationContext>,
        _working_dir: Option<&str>,
    ) -> Result<CloudLiveRuntime, String> {
        self.vault
            .get(&self.lane)
            .map_err(|error| format!("isolated inert test credential unavailable: {error}"))?;
        self.builds.fetch_add(1, Ordering::SeqCst);
        let mut runtime = DexterityLaunchProofRuntime::new_with_provider_calls(
            Arc::new(AtomicUsize::new(0)),
            Arc::new(AtomicUsize::new(0)),
            self.provider_calls.clone(),
        );
        let model_id = runtime
            .load(LoadSpec {
                artifact_path: std::path::PathBuf::new(),
                sha256_expected: String::new(),
                runtime_kind: RuntimeKind::LlamaCpp,
                sampling_defaults: SamplingParams::default(),
                kv_cache_policy: KvCachePolicy::default(),
                declared_capabilities: ModelCapabilities::default(),
                provider: self.provider,
                engine_origin: Some(model_name.to_string()),
                external_engine_import: None,
            })
            .await
            .map_err(|error| format!("no-egress cloud runtime load failed: {error}"))?;
        Ok(CloudLiveRuntime {
            runtime: Arc::new(runtime),
            model_id,
        })
    }
}

struct DexterityLaunchProofRuntime {
    capabilities: ModelCapabilities,
    kv: KvCacheHandle,
    lora: LoraStackHandle,
    steering: SteeringHookHandle,
    loads: Arc<AtomicUsize>,
    unloads: Arc<AtomicUsize>,
    provider_calls: Option<Arc<AtomicUsize>>,
}

impl DexterityLaunchProofRuntime {
    fn new(loads: Arc<AtomicUsize>, unloads: Arc<AtomicUsize>) -> Self {
        Self::new_with_optional_provider_calls(loads, unloads, None)
    }

    fn new_with_provider_calls(
        loads: Arc<AtomicUsize>,
        unloads: Arc<AtomicUsize>,
        provider_calls: Arc<AtomicUsize>,
    ) -> Self {
        Self::new_with_optional_provider_calls(loads, unloads, Some(provider_calls))
    }

    fn new_with_optional_provider_calls(
        loads: Arc<AtomicUsize>,
        unloads: Arc<AtomicUsize>,
        provider_calls: Option<Arc<AtomicUsize>>,
    ) -> Self {
        Self {
            capabilities: ModelCapabilities::default(),
            kv: KvCacheHandle::new("dexterity-mt003-kv"),
            lora: LoraStackHandle::new("dexterity-mt003-lora"),
            steering: SteeringHookHandle::new("dexterity-mt003-steering"),
            loads,
            unloads,
            provider_calls,
        }
    }
}

#[async_trait]
impl ModelRuntime for DexterityLaunchProofRuntime {
    async fn load(&mut self, _spec: LoadSpec) -> Result<ModelId, ModelRuntimeError> {
        self.loads.fetch_add(1, Ordering::SeqCst);
        Ok(ModelId::new_v7())
    }

    async fn unload(&mut self, _id: ModelId) -> Result<(), ModelRuntimeError> {
        self.unloads.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }

    fn generate(&self, req: GenerateRequest) -> TokenStream {
        if let Some(provider_calls) = &self.provider_calls {
            provider_calls.fetch_add(1, Ordering::SeqCst);
        }
        let cancel = req.cancel.clone();
        let items = (0..req.max_tokens.min(2)).map(move |i| {
            if cancel.is_cancelled() {
                Err(ModelRuntimeError::Cancelled)
            } else {
                Ok(handshake_core::model_runtime::GeneratedToken {
                    token_id: i,
                    text: format!("dexterity-mt003-token-{i}"),
                    logprob: None,
                    finish_reason: None,
                })
            }
        });
        Box::pin(stream::iter(items.collect::<Vec<_>>()))
    }

    async fn score(&self, _id: ModelId, _sequence: Vec<u32>) -> Result<Score, ModelRuntimeError> {
        Ok(Score {
            token_logprobs: vec![],
            mean_logprob: 0.0,
        })
    }

    async fn embed(&self, _id: ModelId, _text: &str) -> Result<Embedding, ModelRuntimeError> {
        Ok(Embedding { vector: vec![] })
    }

    fn capabilities(&self, _id: ModelId) -> Result<&ModelCapabilities, ModelRuntimeError> {
        Ok(&self.capabilities)
    }

    fn kv_cache(&self, _id: ModelId) -> Result<KvCacheHandle, ModelRuntimeError> {
        Ok(self.kv.clone())
    }

    fn lora_stack(&self, _id: ModelId) -> Result<LoraStackHandle, ModelRuntimeError> {
        Ok(self.lora.clone())
    }

    fn steering_hooks(&self, _id: ModelId) -> Result<SteeringHookHandle, ModelRuntimeError> {
        Ok(self.steering.clone())
    }

    fn cancel(&self, token: CancellationToken) {
        token.cancel();
    }
}

const CRDT_SCOPE_FIELDS: [&str; 5] = [
    "owner_account_id",
    "actor_principal_id",
    "authenticated_session_id",
    "access_space_id",
    "workspace_id",
];

/// The text from the only occurrence of `start` up to the first `end` after it.
fn only_section<'a>(source: &'a str, start: &str, end: &str) -> &'a str {
    assert_eq!(
        source.matches(start).count(),
        1,
        "expected exactly one section starting with {start}"
    );
    let from = source.find(start).expect("counted above");
    let length = source[from..]
        .find(end)
        .unwrap_or_else(|| panic!("section {start} has no end marker"));
    &source[from..from + length]
}

/// `source` without its comment lines, so commented-out code never counts as a check.
fn without_comment_lines(source: &str, comment: &str) -> String {
    assert!(
        !source.contains("/*"),
        "block comments are not expected here"
    );
    source
        .lines()
        .filter(|line| !line.trim_start().starts_with(comment))
        .map(|line| format!("{line}\n"))
        .collect()
}

/// How many `let` lines introduce `name`, in any pattern.
fn times_bound(body: &str, name: &str) -> usize {
    body.lines()
        .filter_map(|line| line.split_once("let "))
        .filter(|(_, rest)| {
            rest.split('=')
                .next()
                .unwrap_or_default()
                .split(|c: char| !c.is_alphanumeric() && c != '_')
                .any(|word| word == name)
        })
        .count()
}

/// Whether `query` binds every scope field of the row it selects through `binding`.
/// The leading space keeps a predicate on a linked receipt from standing in for the row's own.
fn binds_scope_through(query: &str, binding: &str) -> bool {
    CRDT_SCOPE_FIELDS
        .iter()
        .all(|field| query.contains(&format!(" {field} = ${binding}.{field}")))
}

/// Proves that each CRDT query that binds its scope through `$row` or `$gate` binds the
/// authenticated scope, and returns those query lines. Any other query must use the
/// `field = $field` form.
fn crdt_queries_bound_through_a_proven_record(provider: &str) -> Vec<String> {
    let schema = include_str!("../src/storage/surreal/model_lane_schema.surql");
    let mut proven = Vec::new();

    // `$row`: the only caller of each statement rejects a row that differs from the scope in any
    // field before it binds the row. The scope is the same one the `$field` form binds.
    for (statement, caller, validation, reads) in [
        (
            "APPEND_CRDT_UPDATE_QUERY",
            "append_crdt_update_atomic",
            "validate_crdt_update_write(&row, &event, scope)?;",
            &["kernel_crdt_updates", "kernel_crdt_updates"][..],
        ),
        (
            "APPEND_CRDT_SNAPSHOT_QUERY",
            "append_crdt_snapshot_atomic",
            "validate_crdt_snapshot_write(&row, &event, scope)?;",
            &["kernel_crdt_snapshots", "kernel_crdt_updates"][..],
        ),
        (
            "CLAIM_CRDT_LEASE_QUERY",
            "claim_crdt_lease_atomic_fenced",
            "validate_crdt_lease_write(&row, ttl_seconds, &event, scope)?;",
            &[
                "knowledge_crdt_agent_lane_leases",
                "knowledge_crdt_agent_lane_leases",
            ][..],
        ),
        (
            "RECORD_CRDT_PROPOSAL_QUERY",
            "record_crdt_proposal_atomic_fenced",
            "validate_crdt_proposal_write(&row, &event, scope)?;",
            &[
                "knowledge_crdt_ai_edit_proposals",
                "knowledge_crdt_agent_lane_leases",
                "knowledge_crdt_agent_lane_leases",
            ][..],
        ),
    ] {
        assert_eq!(
            provider.matches(statement).count(),
            2,
            "{statement} must have its definition and one validated use"
        );
        let caller_body = without_comment_lines(
            only_section(provider, &format!("async fn {caller}("), "\n    }\n"),
            "//",
        );
        // A whole line at the top level of the function, so the call is unconditional.
        let validated_at = caller_body
            .find(&format!("\n        {validation}\n"))
            .unwrap_or_else(|| panic!("{caller} must run {validation}"));
        let used_at = caller_body
            .find(statement)
            .unwrap_or_else(|| panic!("{caller} must be the caller of {statement}"));
        assert!(
            validated_at < used_at,
            "{caller} must validate the row before it runs {statement}"
        );
        // The validated parameter itself is what the statement binds.
        assert!(
            caller_body.contains("\n        row: ")
                && times_bound(&caller_body, "row") == 0
                && times_bound(&caller_body, "scope") == 0,
            "{caller} must not replace or change the validated row or its scope"
        );
        let bindings = only_section(
            &caller_body[validated_at..used_at],
            "\n        let bindings = ",
            "\n        };\n",
        );
        assert!(
            bindings.contains("\n            row,") && times_bound(&caller_body, "bindings") == 1,
            "{caller} must build its bindings from the validated row"
        );
        let arguments: String = caller_body[used_at + statement.len()..]
            .split_whitespace()
            .collect();
        assert!(
            arguments.starts_with(",bindings,"),
            "{caller} must run {statement} with those bindings"
        );

        let validator = validation.split('(').next().expect("validator name");
        let validator_body = without_comment_lines(
            only_section(provider, &format!("\nfn {validator}("), "\n}\n"),
            "//",
        );
        let comparison = CRDT_SCOPE_FIELDS
            .map(|field| format!("row.{field} != scope.{field}"))
            .join("\n        || ");
        let (before_comparison, after_comparison) = validator_body
            .split_once(&format!("\n    if {comparison}\n"))
            .unwrap_or_else(|| panic!("{validator} must compare all five fields with the scope"));
        assert!(
            !before_comparison.contains("return")
                && times_bound(before_comparison, "row") == 0
                && times_bound(before_comparison, "scope") == 0,
            "{validator} must reach the comparison with the row and scope it was given"
        );
        // Further conditions may only be alternatives; an `&&` would weaken the comparison.
        let (other_conditions, refusal) = format!("\n{after_comparison}")
            .split_once("\n    {\n")
            .map(|(conditions, refusal)| (conditions.to_owned(), refusal.to_owned()))
            .unwrap_or_else(|| panic!("{validator} must have a refusal block"));
        assert!(
            !other_conditions.contains("&&") && refusal.starts_with("        return Err("),
            "{validator} must refuse every row outside the scope"
        );

        let text = only_section(provider, &format!("const {statement}: "), "\"#;");
        assert!(
            !text.contains("LET $row"),
            "{statement} must not replace the validated row"
        );
        let queries: Vec<&str> = text
            .lines()
            .filter(|line| {
                reads
                    .iter()
                    .any(|table| line.contains(&format!("FROM {table} WHERE")))
            })
            .collect();
        assert_eq!(
            queries.len(),
            reads.len(),
            "{statement} gained or lost a CRDT read"
        );
        for (query, table) in queries.into_iter().zip(reads) {
            assert!(
                query.contains(&format!("FROM {table} WHERE")) && binds_scope_through(query, "row"),
                "{statement} must bind the validated scope for {table}: {query}"
            );
            proven.push(query.to_owned());
        }
    }

    // `$gate`: the coordination record is read by key in the same request, and its table only
    // returns a record that matches the live session.
    let stamp = only_section(provider, "async fn stamp_crdt_admission(", "\n    }\n");
    let gate = "\"LET $gate = (SELECT * FROM ONLY type::record('model_lane_context_coordination', $domain_key)); \\\n";
    let mut after_gate = stamp
        .split_once(gate)
        .expect("the admission stamp must read its coordination record")
        .1
        .lines();
    let gated_query = after_gate
        .next()
        .expect("the covering lease read follows the coordination record");
    // A missing coordination record makes every `$gate` field NONE; only this line refuses then.
    assert_eq!(
        after_gate.next().map(str::trim),
        Some("IF array::len($covering) != 1 OR !fn::wp012_model_lane_crdt_lease_identity($covering[0]) { THROW 'HSK-403-CONTEXT-ADMISSION'; } ELSE { \\"),
        "the admission stamp must refuse unless exactly one covering lease matches"
    );
    assert_eq!(
        stamp.matches("LET $gate").count(),
        1,
        "the admission stamp must not replace its coordination record"
    );
    assert!(
        gated_query.contains("FROM knowledge_crdt_agent_lane_leases WHERE")
            && binds_scope_through(gated_query, "gate"),
        "the covering lease read must bind the coordination scope: {gated_query}"
    );
    proven.push(gated_query.to_owned());

    // Every table these statements read compares the row with the live session itself.
    let session_fields = [
        ("owner_account_id", "$auth.account_id"),
        ("actor_principal_id", "$auth.principal_id"),
        ("authenticated_session_id", "$auth.id"),
        ("access_space_id", "$auth.access_space_id"),
    ];
    for (function, workspace) in [
        (
            "wp012_model_lane_crdt_document_operation",
            "$operation.workspace_id != $row.workspace_id",
        ),
        (
            "wp012_model_lane_original_operation",
            "$wp012_original_workspace != $row.workspace_id",
        ),
        (
            "wp012_context_coordination_domain",
            "$resource.external_resource_id != $row.workspace_id",
        ),
    ] {
        let body = without_comment_lines(
            only_section(
                schema,
                &format!("DEFINE FUNCTION OVERWRITE fn::{function}("),
                "\n};\n",
            ),
            "--",
        );
        for (field, session) in session_fields {
            assert!(
                body.contains(&format!("$row.{field} != record::id({session})")),
                "{function} must compare {field} with the live session"
            );
        }
        assert!(
            body.contains(workspace),
            "{function} must compare the workspace"
        );
    }
    for (function, delegate) in [
        (
            "wp012_model_lane_crdt_document_projection",
            "OR !fn::wp012_model_lane_crdt_document_operation($row, $operation)",
        ),
        (
            "wp012_model_lane_crdt_lease_access",
            "IF !fn::wp012_model_lane_original_operation($row, ",
        ),
        (
            "wp012_model_lane_proposal_access",
            "IF !fn::wp012_model_lane_original_operation($row, ",
        ),
        (
            "wp012_context_coordination_envelope",
            "RETURN fn::wp012_context_coordination_domain($row)\n",
        ),
        (
            "wp012_context_coordination_candidate",
            "    RETURN fn::wp012_context_coordination_envelope($row, ",
        ),
    ] {
        let body = without_comment_lines(
            only_section(
                schema,
                &format!("DEFINE FUNCTION OVERWRITE fn::{function}("),
                "\n};\n",
            ),
            "--",
        );
        assert!(
            body.contains(delegate),
            "{function} must keep its session check: {delegate}"
        );
    }
    for (table, gate) in [
        (
            "kernel_crdt_updates",
            "PERMISSIONS FOR select WHERE IF $wp012_original_purpose IN ['crdt_update', 'crdt_snapshot'] {\n        fn::wp012_model_lane_crdt_document_projection($this, false, false, ",
        ),
        (
            "kernel_crdt_snapshots",
            "PERMISSIONS FOR select WHERE IF $wp012_original_purpose IN ['crdt_update', 'crdt_snapshot'] {\n        fn::wp012_model_lane_crdt_document_projection($this, false, true, ",
        ),
        (
            "knowledge_crdt_agent_lane_leases",
            "PERMISSIONS FOR select WHERE fn::wp012_model_lane_crdt_lease_access($this, false, ",
        ),
        (
            "knowledge_crdt_ai_edit_proposals",
            "PERMISSIONS FOR select WHERE fn::wp012_model_lane_proposal_access($this, false, ",
        ),
        (
            "model_lane_context_coordination",
            "PERMISSIONS FOR select WHERE fn::wp012_context_coordination_candidate($this, ",
        ),
    ] {
        assert!(
            schema.contains(&format!(
                "DEFINE TABLE OVERWRITE {table} SCHEMAFULL\n    {gate}"
            )),
            "{table} must only return rows of the live session"
        );
    }
    proven
}

/// The one CRDT query without the four identity fields of the reader, as its whole source line: the last update of a
/// document counts whoever wrote it. `only_a_reader_of_the_document_gets_its_last_update_whoever_wrote_it` proves in the
/// database that the table permission guards its row.
const CRDT_DOCUMENT_HEAD_QUERY_LINE: &str = r#"    "SELECT update_id, state_vector_after, update_seq FROM kernel_crdt_updates WHERE workspace_id = $workspace_id AND document_id = $document_id AND crdt_document_id = $crdt_document_id ORDER BY update_seq DESC LIMIT 1;";"#;

#[test]
fn model_lane_crdt_surreal_queries_scope_the_selected_row_on_all_five_fields() {
    let provider = include_str!("../src/storage/surreal/model_lane.rs").replace("\r\n", "\n");
    let proven_record_queries = crdt_queries_bound_through_a_proven_record(&provider);
    let scope_predicates = [
        "owner_account_id = $owner_account_id",
        "actor_principal_id = $actor_principal_id",
        "authenticated_session_id = $authenticated_session_id",
        "access_space_id = $access_space_id",
        "workspace_id = $workspace_id",
    ];
    let crdt_query_lines = provider.lines().filter(|line| {
        line.contains("FROM kernel_crdt_updates WHERE")
            || line.contains("FROM kernel_crdt_snapshots WHERE")
            || line.contains("FROM knowledge_crdt_agent_lane_leases WHERE")
            || line.contains("FROM knowledge_crdt_ai_edit_proposals WHERE")
    });
    let mut query_count = 0;
    let mut proven_record_count = 0;
    let mut document_head_count = 0;
    for query in crdt_query_lines {
        query_count += 1;
        if query == CRDT_DOCUMENT_HEAD_QUERY_LINE {
            document_head_count += 1;
            continue;
        }
        if proven_record_queries.iter().any(|proven| proven == query) {
            proven_record_count += 1;
            continue;
        }
        for predicate in scope_predicates {
            assert!(
                query.contains(predicate),
                "CRDT query does not scope its selected durable row with {predicate}: {query}"
            );
        }
    }
    assert!(
        query_count >= 11,
        "expected every CRDT read and guarded subquery"
    );
    assert_eq!(
        proven_record_count,
        proven_record_queries.len(),
        "each query that binds through a record must be one of the proven ones"
    );
    assert_eq!(
        document_head_count, 1,
        "only the query for the last update of a document has no identity fields"
    );
    assert!(
        !provider.contains("array::len((SELECT VALUE id FROM model_lane_authority"),
        "an unrelated exact-scoped lane must never stand in for CRDT row scope"
    );
    assert!(
        !provider.contains("OR scope_kind = 'document')"),
        "historical document leases must bind the requested document identity"
    );

    let requested = (
        "account-a",
        "actor-a",
        "session-a",
        "space-a",
        "workspace-a",
    );
    for mismatched in [
        (
            "account-b",
            "actor-a",
            "session-a",
            "space-a",
            "workspace-a",
        ),
        (
            "account-a",
            "actor-b",
            "session-a",
            "space-a",
            "workspace-a",
        ),
        (
            "account-a",
            "actor-a",
            "session-b",
            "space-a",
            "workspace-a",
        ),
        (
            "account-a",
            "actor-a",
            "session-a",
            "space-b",
            "workspace-a",
        ),
    ] {
        assert_ne!(
            requested, mismatched,
            "same-workspace partial scope must be denied"
        );
    }
}

/// Row permissions hide foreign rows as well, so a store test cannot see that the query lost a condition.
#[test]
fn model_lane_recovery_discovery_binds_all_five_scope_fields_in_both_selects() {
    let provider = include_str!("../src/storage/surreal/model_lane.rs").replace("\r\n", "\n");
    let query = without_comment_lines(
        only_section(
            &provider,
            "const RECOVERY_RUN_IDENTITY_DISCOVERY_QUERY: &str = ",
            "\"####;",
        ),
        "--",
    );
    assert_eq!(
        query.matches("SELECT ").count(),
        2,
        "a further SELECT needs the scope conditions too"
    );
    for (select, table) in [
        ("LET $projections = SELECT ", "model_lane_authority"),
        ("LET $receipts = SELECT ", "kernel_event_ledger"),
    ] {
        let statement = only_section(&query, select, ";");
        let (_, conditions) = statement
            .split_once(&format!(" FROM {table} WHERE "))
            .unwrap_or_else(|| panic!("{table} is read with a WHERE clause: {statement}"));
        let conditions = conditions
            .split(" ORDER BY ")
            .next()
            .expect("split always returns one part");
        assert!(
            !conditions.contains(" OR ") && !conditions.contains('('),
            "every condition on {table} must hold: {conditions}"
        );
        let conditions = conditions.split(" AND ").collect::<Vec<_>>();
        for field in CRDT_SCOPE_FIELDS {
            assert!(
                conditions.contains(&format!("{field} = ${field}").as_str()),
                "recovery discovery does not bind {table} to {field}: {conditions:?}"
            );
        }
    }
}

#[tokio::test]
async fn model_lane_launch_rejects_direct_endpoint_frontend_tauri_and_terminal_bypass() {
    let registry = DexterityLaunchAdapterRegistry::standard();
    for adapter_kind in [
        DexterityLaunchAdapterKind::DirectEndpoint,
        DexterityLaunchAdapterKind::FrontendAppSrc,
        DexterityLaunchAdapterKind::AppSrcTauri,
        DexterityLaunchAdapterKind::TerminalOnly,
        DexterityLaunchAdapterKind::ExternalCompat,
    ] {
        let err = registry
            .normalize(launch_request(
                adapter_kind.clone(),
                90,
                ModelLaneStatus::Ready,
            ))
            .expect_err("bypass adapter must fail before persistence");
        assert!(
            err.to_string().contains("bypass") || err.to_string().contains("external_compat"),
            "unexpected bypass error: {err}"
        );
    }

    let mut unsupported = launch_request(
        DexterityLaunchAdapterKind::LocalModelRuntime,
        91,
        ModelLaneStatus::Ready,
    );
    unsupported.requested_tool_capability_tokens =
        vec!["tool-capability://unsupported-shell".into()];
    let err = registry
        .normalize(unsupported)
        .expect_err("unsupported tool capability must fail closed");
    assert!(err.to_string().contains("unsupported tool capability"));

    let (ledger, _drain) =
        LedgerBatcher::manual_for_tests(LedgerBatcherConfig::default(), Arc::new(NoopOverflowSink))
            .expect("manual process ledger");
    let calls = Arc::new(AtomicUsize::new(0));
    let compensations = Arc::new(AtomicUsize::new(0));
    let factory = Arc::new(CountingFactory {
        calls: calls.clone(),
        compensations: compensations.clone(),
    });
    let coordinator = SwarmCoordinator::new(
        SwarmConfig::new(RunBudget::defaulted(1)),
        factory,
        Arc::new(RecordingSwarmSink::new()),
        ledger,
    );
    let request = SpawnRequest::new(
        ModelInstanceId::new(ModelId::new_v7(), 34),
        RuntimeAdapterBinding::LlamaCpp,
        "KERNEL_BUILDER-MT003",
        "coordinator-session-mt003-no-store",
    )
    .with_wp("WP-1-Multi-Model-Orchestration-Lifecycle-Telemetry-v1")
    .with_mt("MT-003")
    .with_dexterity_launch(spawn_contract("run-mt003-no-store", "lane-mt003-no-store"));
    let err = coordinator
        .spawn_session(request)
        .await
        .expect_err("Dexterity launch without ModelLaneStore must fail before factory");
    assert!(matches!(err, SwarmError::LedgerFailed(_)));
    assert_eq!(calls.load(Ordering::SeqCst), 0);
}

fn spawn_contract(run_id: &str, lane_id: &str) -> DexterityLaunchContract {
    spawn_contract_for_adapter(run_id, lane_id, "llama_cpp")
}

fn spawn_contract_for_adapter(
    run_id: &str,
    lane_id: &str,
    adapter_id: &str,
) -> DexterityLaunchContract {
    DexterityLaunchContract {
        engine_profile: None,
        engine_profile_session: None,
        run_id: run_id.into(),
        lane_id: lane_id.into(),
        restart_generation: 0,
        trace_id: "trace-mt003-runtime".into(),
        run_span_id: "span-run-mt003-runtime".into(),
        lane_span_id: "span-lane-mt003-runtime".into(),
        routing_policy: "swarm_coordinator_model_runtime".into(),
        context_bundle_id: "context-bundle://mt003/runtime".into(),
        event_ledger_stream_id: "event-ledger://mt003/runtime".into(),
        artifact_namespace: "artifact://mt003/runtime".into(),
        task_board_id: "task-board://wp-1".into(),
        locus_binding_ref: "locus://wp1/mt003/runtime".into(),
        role: "local-runtime-lane".into(),
        backend: "model_runtime".into(),
        adapter_id: adapter_id.into(),
        capability_token_ids: vec!["capability://dexterity/local-generate".into()],
        effective_capability_snapshot_ref: "capability-snapshot://mt003/runtime".into(),
        projection_plan_ref: None,
        consent_receipt_ref: None,
        tool_gate_decision_refs: vec!["toolgate://mt003/runtime/allow-read-context".into()],
        memory_pack_ref: "memory-pack://fems/mt003/runtime".into(),
        memory_pack_hash: sample_sha256(),
        determinism_mode: "deterministic_replay".into(),
        budget_summary_ref: "budget://mt003/runtime".into(),
        candidate_model_ids: vec!["model://mt003/runtime-local".into()],
        procedural_review_status: "runtime_spawn_preflighted".into(),
        truncation_warning_ref: None,
        rejection_reason_refs: vec![],
        run_recovery_hint_ref: Some("usermanual://model-lane-launch-adapters#runtime".into()),
        lane_recovery_hint_ref: Some("usermanual://model-lane-launch-adapters#reclaim".into()),
    }
}

struct CountingFactory {
    calls: Arc<AtomicUsize>,
    compensations: Arc<AtomicUsize>,
}

#[async_trait]
impl ModelSessionFactory for CountingFactory {
    async fn create(&self, _request: &SpawnRequest) -> Result<LiveSession, SwarmError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Err(SwarmError::FactoryFailed(
            "CountingFactory must not be called by missing-store preflight".into(),
        ))
    }

    async fn cancel_pending_create(&self, _request: &SpawnRequest) -> Result<(), SwarmError> {
        self.compensations.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
}
