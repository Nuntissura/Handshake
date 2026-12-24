//! An Engine Profile and a real model together, on the way of the chat: the profile is stored by a signed-in person and
//! read back, the production factory loads the model with it, and the client that is held to the profile answers.
//! The model files are not in the repository. Without their variables a test skips and prints no result line:
//!   HANDSHAKE_TEST_CANDLE_LLAMA_MODEL, HANDSHAKE_TEST_CANDLE_LLAMA_SHA256 (safetensors weights)
//!   HANDSHAKE_TEST_GGUF_PATH, HANDSHAKE_TEST_GGUF_SHA256 (GGUF file, feature llama-cpp-runtime-engine)

use std::sync::Arc;
use std::time::Duration;

use handshake_dexterity::Engine;
use uuid::Uuid;

use super::factory::ModelSessionFactory;
use super::ids::{ModelInstanceId, SpawnRequest};
use super::model_lane::{DexterityLaunchContract, ModelLaneError};
use super::ProductionModelSessionFactory;
use crate::kernel::KernelActor;
use crate::llm::{CompletionRequest, CompletionResponse, InvocationDrainOutcome};
use crate::model_runtime::built_in_profile::{sampling_params, standard_profile};
use crate::model_runtime::registry::{ModelRegistration, ModelRegistry, OperatorId, RuntimeBinding};
use crate::model_runtime::{
    BaseModelTag, EngineProfileMutationRequestV1, EngineProfileMutationV1, EngineProfileSnapshotV1, ModelCapabilities,
    ModelCatalog, ModelId, ProviderKind,
};
use crate::process_ledger::{LedgerBatcher, LedgerBatcherConfig, NoopOverflowSink};
use crate::storage::surreal::resource_authority::{ResourceAction, ResourceKind};
use crate::storage::surreal::SurrealModelRegistryStore;
use crate::test_harness::crdt_workspace::AuthenticatedModelLaneFixture;
use crate::test_harness::surreal_test_store_support::IsolatedSurrealTestStore;

const CONTEXT_LIMIT: u32 = 2_048;
const MAX_TOKENS: u32 = 32;
const ANSWER_LIMIT: Duration = Duration::from_secs(180);

/// The model file and its digest, or `None` when the path is not set.
fn model_from_env(path: &str, sha256: &str) -> Option<(String, String)> {
    let artifact = std::env::var(path).ok()?;
    let digest = std::env::var(sha256)
        .unwrap_or_else(|_| panic!("{sha256} is required when {path} is set"));
    Some((artifact, digest.to_ascii_lowercase()))
}

/// Stores the profile as the signed-in owner and returns what the store holds afterwards.
async fn stored(fixture: &AuthenticatedModelLaneFixture, snapshot: EngineProfileSnapshotV1) -> EngineProfileSnapshotV1 {
    let registry = SurrealModelRegistryStore::new(fixture.storage.clone());
    let exact = fixture.identity.exact.clone();
    let id = snapshot.profile.id.clone();
    let request = EngineProfileMutationRequestV1 {
        request_id: Uuid::now_v7(),
        reason: "profile of a real model".into(),
        expected_registry_generation: 0,
        expected_active_generation: 0,
        mutation: EngineProfileMutationV1::Create { snapshot },
    };
    let failed = |error: crate::model_runtime::EngineProfileError| ModelLaneError::InvalidInput(error.to_string());
    let profiles = fixture
        .operation(ResourceKind::Workspace, &fixture.identity.workspace_id, ResourceAction::Update, "fs.write")
        .await
        .expect("authorize the Workspace Update")
        .run_with_configured_registry(
            fixture.capabilities.clone(),
            crate::storage::surreal::event_ledger::with_loom_session_receipt(
                KernelActor::Operator(fixture.identity.actor_id.clone()),
                fixture.identity.workspace_id.clone(),
                async {
                    registry.mutate_engine_profile(&exact, request).await.map_err(failed)?;
                    registry.list_engine_profiles(&exact).await.map_err(failed)
                },
            ),
        )
        .await
        .expect("store the profile and read it back");
    profiles
        .profiles
        .iter()
        .find(|definition| definition.profile_id == id)
        .expect("the stored profile")
        .head()
        .expect("its current revision")
        .clone()
}

async fn answer(engine: Engine, (artifact, sha256): (String, String), prompt: String) -> CompletionResponse {
    let runtime_binding = match engine {
        Engine::BuiltInCandle => RuntimeBinding::Candle,
        Engine::BuiltInLlamaCpp => RuntimeBinding::LlamaCpp,
        other => panic!("not an engine inside the backend: {other:?}"),
    };
    let model_id = ModelId::new_v7();
    let mut models = ModelRegistry::default();
    models
        .register(ModelRegistration {
            model_id,
            artifact_path: artifact.into(),
            sha256: hex::decode(&sha256).expect("a hexadecimal digest").try_into().expect("a SHA-256 digest"),
            runtime_binding,
            declared_capabilities: ModelCapabilities::default(),
            base_model_tag: BaseModelTag::new("Engine profile answer"),
            registered_at_utc: chrono::Utc::now(),
            registered_by: OperatorId::new("engine-profile-answer-test"),
            provider: ProviderKind::Local,
        })
        .expect("register the model");
    models.mark_loaded(model_id).expect("list the model as loaded");
    let catalog = ModelCatalog::from_registry(Arc::new(models));
    let entry = catalog.entry(&model_id.to_string()).expect("the catalog entry");
    let model = catalog
        .built_in_model(&entry)
        .expect("a model of an engine inside the backend")
        .expect("readable model files");
    assert_eq!(model.engine, engine);

    let mut profile = standard_profile(&entry, &model, |_| false);
    profile.preset.context_limit = model.context_length.min(CONTEXT_LIMIT);
    profile.preset.max_tokens = MAX_TOKENS;
    let mut isolated = IsolatedSurrealTestStore::create().await.expect("isolated database");
    let fixture = AuthenticatedModelLaneFixture::create(isolated.storage(), "engine-profile-answer", &[])
        .await
        .expect("a signed-in owner");
    let snapshot = stored(&fixture, EngineProfileSnapshotV1::new(profile).expect("a valid profile")).await;

    let request = SpawnRequest::new(
        ModelInstanceId::new(ModelId::new_v7(), 1),
        runtime_binding,
        "engine-profile-owner",
        "engine-profile-parent",
    )
    .with_local_artifact(entry.artifact_path.clone(), snapshot.profile.model.content_sha256.clone());
    let mut request = DexterityLaunchContract::attach_to_spawn_request(request, "WP-KERNEL-012", "MT-172")
        .expect("local launch contract");
    request.dexterity_launch.as_mut().expect("the contract just attached").engine_profile = Some(snapshot.clone());

    let (ledger, _drain) =
        LedgerBatcher::manual_for_tests(LedgerBatcherConfig::default(), Arc::new(NoopOverflowSink))
            .expect("process ledger");
    let factory = ProductionModelSessionFactory::local_only(ledger)
        .with_durable_worktree_vm_store(&fixture.store().with_model_catalog(catalog));
    let live = factory.create(&request).await.expect("load the model with its profile");

    let preset = &snapshot.profile.preset;
    let temperature = sampling_params(&preset.sampling).and_then(|sampling| sampling.temperature)
        .expect("the temperature of the profile");
    let completion = CompletionRequest::new(Uuid::now_v7(), prompt, live.model_id.to_string())
        .with_max_tokens(preset.max_tokens)
        .with_temperature(temperature);
    let deadline = tokio::time::Instant::now() + ANSWER_LIMIT;
    let (future, control) = live.llm_client.clone().owned_completion(completion, deadline).into_parts();
    let outcome = tokio::time::timeout_at(deadline, future).await;
    if outcome.is_err() {
        control.cancel();
    }
    let drain = control.drain().await;
    (live.teardown)().await.expect("unload the model");
    drop(live);
    drop(factory);
    drop(fixture);
    isolated.cleanup().await.expect("remove the database");

    let response = outcome.expect("an answer in time").expect("an answer");
    assert!(
        matches!(drain, InvocationDrainOutcome::LocalResourcesSettled { deadline_exceeded: false, .. }),
        "the engine has ended its work: {drain:?}"
    );
    assert!(!response.text.trim().is_empty(), "the answer has text");
    assert!(response.usage.prompt_tokens > 0 && response.usage.completion_tokens > 0, "{:?}", response.usage);
    response
}

#[cfg(feature = "candle-runtime-engine")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_stored_profile_answers_with_a_real_candle_model() {
    let Some(model) = model_from_env("HANDSHAKE_TEST_CANDLE_LLAMA_MODEL", "HANDSHAKE_TEST_CANDLE_LLAMA_SHA256") else {
        eprintln!("SKIP a_stored_profile_answers_with_a_real_candle_model: HANDSHAKE_TEST_CANDLE_LLAMA_MODEL not set");
        return;
    };
    let prompt = "Once upon a time there was a little girl who had a red ball.";
    let usage = answer(Engine::BuiltInCandle, model, prompt.into()).await.usage;
    println!(
        "ENGINE_PROFILE_ANSWER engine=built_in_candle prompt_tokens={} answer_tokens={}",
        usage.prompt_tokens, usage.completion_tokens
    );
}

/// The prompt is longer than one batch of llama.cpp (512 tokens). A single call with it would end the whole process.
#[cfg(feature = "llama-cpp-runtime-engine")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_stored_profile_answers_a_long_prompt_with_a_real_llama_cpp_model() {
    let Some(model) = model_from_env("HANDSHAKE_TEST_GGUF_PATH", "HANDSHAKE_TEST_GGUF_SHA256") else {
        eprintln!(
            "SKIP a_stored_profile_answers_a_long_prompt_with_a_real_llama_cpp_model: HANDSHAKE_TEST_GGUF_PATH not set"
        );
        return;
    };
    let mut prompt = String::new();
    for day in 1..=60 {
        prompt.push_str(&format!("On day {day} the ship sailed north and the crew wrote down the weather. "));
    }
    prompt.push_str("On the last day the captain said:");
    let usage = answer(Engine::BuiltInLlamaCpp, model, prompt).await.usage;
    assert!(usage.prompt_tokens > 512, "the prompt needs more than one batch: {usage:?}");
    println!(
        "ENGINE_PROFILE_ANSWER engine=built_in_llama_cpp prompt_tokens={} answer_tokens={}",
        usage.prompt_tokens, usage.completion_tokens
    );
}
