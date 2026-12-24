use super::*;
use futures::StreamExt;
use handshake_core::llm::InvocationDrainOutcome;
use handshake_core::model_runtime::{
    activity::{RuntimeActivityKind, RuntimeActivityTracker},
    ModelArtifactComponentIntegrity, ModelArtifactIntegrityReceipt, ModelRuntimeRole,
    RuntimeArtifactIntegrityReceipt, RuntimeExecutionProfile,
};
use handshake_core::storage::artifacts::{
    bundle_index_content_hash, bundle_index_json, BundleIndexEntry,
};
use sha2::{Digest, Sha256};
use std::collections::HashMap;

struct ObservedRuntime {
    recording: RecordingRuntime,
    contexts: Mutex<HashMap<ModelId, u32>>,
    activity: RuntimeActivityTracker,
}

impl ObservedRuntime {
    fn new(models: &[(ModelId, u32)]) -> Arc<Self> {
        Arc::new(Self {
            recording: RecordingRuntime::new("component-bound-runtime", &["bound response"]),
            contexts: Mutex::new(models.iter().copied().collect()),
            activity: RuntimeActivityTracker::new(),
        })
    }

    fn weights(id: ModelId) -> Vec<u8> {
        format!("component fixture weights {id}").into_bytes()
    }
}

#[async_trait]
impl ModelRuntime for ObservedRuntime {
    async fn load(
        &mut self,
        spec: handshake_core::model_runtime::LoadSpec,
    ) -> Result<ModelId, ModelRuntimeError> {
        self.recording.load(spec).await
    }
    async fn unload(&mut self, id: ModelId) -> Result<(), ModelRuntimeError> {
        self.recording.unload(id).await
    }
    fn generate(&self, req: GenerateRequest) -> TokenStream {
        let guard = self
            .activity
            .try_register(
                req.id,
                RuntimeActivityKind::Generate,
                Some(req.cancel.clone()),
            )
            .expect("component runtime admits owned generation");
        Box::pin(self.recording.generate(req).map(move |item| {
            let _ = &guard;
            item
        }))
    }
    async fn score(&self, id: ModelId, sequence: Vec<u32>) -> Result<Score, ModelRuntimeError> {
        self.recording.score(id, sequence).await
    }
    async fn embed(&self, id: ModelId, text: &str) -> Result<Embedding, ModelRuntimeError> {
        self.recording.embed(id, text).await
    }
    fn capabilities(&self, id: ModelId) -> Result<&ModelCapabilities, ModelRuntimeError> {
        self.recording.capabilities(id)
    }
    fn kv_cache(&self, id: ModelId) -> Result<KvCacheHandle, ModelRuntimeError> {
        self.recording.kv_cache(id)
    }
    fn lora_stack(&self, id: ModelId) -> Result<LoraStackHandle, ModelRuntimeError> {
        self.recording.lora_stack(id)
    }
    fn steering_hooks(&self, id: ModelId) -> Result<SteeringHookHandle, ModelRuntimeError> {
        self.recording.steering_hooks(id)
    }
    fn cancel(&self, token: CancellationToken) {
        self.recording.cancel(token);
    }
    fn execution_profile(&self, id: ModelId) -> Result<RuntimeExecutionProfile, ModelRuntimeError> {
        let context = self
            .contexts
            .lock()
            .unwrap()
            .get(&id)
            .copied()
            .ok_or_else(|| ModelRuntimeError::CapabilityNotSupported {
                capability: "loaded_runtime_execution_profile".into(),
                adapter: "component fixture".into(),
            })?;
        Ok(RuntimeExecutionProfile {
            max_context_tokens: context,
            context_source: "component fixture loaded configuration".into(),
            supports_streaming: true,
            configuration: serde_json::json!({"model": id, "context": context}),
        })
    }
    fn artifact_integrity(
        &self,
        id: ModelId,
    ) -> Result<RuntimeArtifactIntegrityReceipt, ModelRuntimeError> {
        let weights_bytes = Self::weights(id);
        let config_bytes = serde_json::to_vec(&self.execution_profile(id)?.configuration).unwrap();
        let component = |bytes: &[u8]| ModelArtifactComponentIntegrity {
            sha256: hex::encode(Sha256::digest(bytes)),
            length_bytes: bytes.len() as u64,
        };
        let weights = component(&weights_bytes);
        let config = component(&config_bytes);
        let index = bundle_index_json(&[
            BundleIndexEntry {
                path: "model.safetensors".into(),
                content_hash: weights.sha256.clone(),
                size_bytes: weights.length_bytes,
            },
            BundleIndexEntry {
                path: "config.json".into(),
                content_hash: config.sha256.clone(),
                size_bytes: config.length_bytes,
            },
        ])
        .unwrap();
        Ok(RuntimeArtifactIntegrityReceipt::Candle(
            ModelArtifactIntegrityReceipt {
                schema_id: "handshake.model_artifact_integrity.candle.v1".into(),
                bundle_sha256: bundle_index_content_hash(&index),
                weights,
                config,
                tokenizer: None,
            },
        ))
    }
}

fn make_client(
    registry: Arc<ModelRegistry>,
    runtime: Arc<ObservedRuntime>,
    selected: ModelId,
) -> LocalModelRuntimeLlmClient {
    LocalModelRuntimeLlmClient::new(
        LocalRouter::new(
            registry.clone(),
            Arc::new(RecordingRuntime::new("unused llama", &[])),
            runtime,
        ),
        Arc::new(RecordingFallbackClient::new("unused fallback")),
        Arc::new(CapturingRecorder::default()),
        ModelProfile::new(selected.to_string(), 8192),
    )
    .with_catalog(ModelCatalog::from_registry(registry))
}

fn registered(models: &[ModelId]) -> (Arc<ModelRegistry>, Vec<ModelRegistration>) {
    let mut registry = ModelRegistry::default();
    let mut registrations = Vec::new();
    for id in models {
        let mut entry = registration(*id, RuntimeBinding::Candle);
        entry.sha256 = Sha256::digest(ObservedRuntime::weights(*id)).into();
        entry.base_model_tag = BaseModelTag::new(format!("component-{id}"));
        registry.register(entry.clone()).unwrap();
        registry.mark_loaded(*id).unwrap();
        registrations.push(entry);
    }
    (Arc::new(registry), registrations)
}

#[tokio::test]
async fn bound_selection_uses_current_profile_and_retains_swap_custody() {
    let mut store_scope = IsolatedSurrealTestStore::create().await.unwrap();
    let storage = store_scope.storage().clone();
    let login = local_routing_login(&storage).await;
    let scope = login.identity.exact.clone();
    let store = ModelRegistryStore::new(storage);
    let first = ModelId::new_v7();
    let second = ModelId::new_v7();
    let (registry, entries) = registered(&[first, second]);
    signed_in(
        &login,
        ResourceAction::Create,
        store.persist_boot_set_and_read_back(&scope, &entries),
    )
    .await
    .unwrap();
    let selection = signed_in(
        &login,
        ResourceAction::Create,
        store.ensure_active_defaults(
            &scope,
            &[(
                ModelRuntimeSelectionPurpose::ApplicationDefault,
                entries[0].sha256,
            )],
        ),
    )
    .await
    .unwrap()
    .into_iter()
    .find(|row| row.purpose == ModelRuntimeSelectionPurpose::ApplicationDefault)
    .unwrap();
    let runtime = ObservedRuntime::new(&[(first, 4096), (second, 16384)]);
    let client = Arc::new(
        make_client(registry, runtime.clone(), first).with_durable_application_selection(
            ScopedModelRegistryAuthority::new(store.clone(), scope.clone()),
            selection.selection_revision,
        ),
    );
    signed_in(
        &login,
        ResourceAction::Update,
        client.swap_model(ready_model_swap_request(
            first,
            second,
            selection.selection_revision,
        )),
    )
    .await
    .unwrap();
    let binding = client
        .bind_selected_model(tokio::time::Instant::now() + Duration::from_secs(5))
        .await
        .unwrap();
    assert_eq!(binding.profile().model_id, second.to_string());
    assert_eq!(binding.profile().max_context_tokens, 16384);
    assert_eq!(
        client.profile().max_context_tokens,
        8192,
        "construction profile deliberately differs"
    );
    assert_eq!(
        binding.provenance()["selection_revision"],
        selection.selection_revision + 1
    );
    assert_eq!(
        binding.provenance()["runtime_execution_profile"]["configuration"]["model"],
        second.to_string()
    );
    let (completion, control) = client
        .clone()
        .owned_completion_with_binding(
            CompletionRequest::new(
                uuid::Uuid::now_v7(),
                "bound component call".into(),
                second.to_string(),
            ),
            binding.clone(),
            tokio::time::Instant::now() + Duration::from_secs(5),
        )
        .into_parts();
    drop(binding);
    assert_eq!(completion.await.unwrap().text, "bound response");
    assert!(matches!(
        control.drain().await,
        InvocationDrainOutcome::LocalResourcesSettled {
            deadline_exceeded: false,
            ..
        }
    ));
    assert_eq!(runtime.recording.last_request().id, second);
    {
        // The wait begins when the login is checked and the swap itself runs.
        let (swap_runs, running) = tokio::sync::oneshot::channel();
        let swap = signed_in(&login, ResourceAction::Update, async {
            swap_runs.send(()).unwrap();
            client
                .swap_model(ready_model_swap_request(
                    second,
                    first,
                    selection.selection_revision + 1,
                ))
                .await
        });
        tokio::pin!(swap);
        tokio::select! {
            biased;
            result = &mut swap => panic!("swap escaped retained invocation custody: {result:?}"),
            _ = async {
                running.await.unwrap();
                tokio::time::sleep(Duration::from_millis(30)).await;
            } => {}
        }
        assert_eq!(client.selected_model_id(), second.to_string());
        drop(control);
        tokio::time::timeout(Duration::from_secs(5), &mut swap)
            .await
            .unwrap()
            .unwrap();
    }
    assert_eq!(client.selected_model_id(), first.to_string());
    let current = store.list_active_selections(&scope).await.unwrap();
    let current = current
        .iter()
        .find(|row| row.purpose == ModelRuntimeSelectionPurpose::ApplicationDefault)
        .unwrap();
    assert_eq!(current.selection_revision, selection.selection_revision + 2);
    assert_eq!(current.artifact_sha256, entries[0].sha256);
    drop(client);
    drop(store);
    drop(login);
    store_scope.cleanup().await.unwrap();
}

/// The request as the micro task executor builds it: no metadata.
fn micro_task_swap_request(current: &str, target: &str) -> ModelSwapRequestV0_4 {
    let mut request = ready_model_swap_request(ModelId::new_v7(), ModelId::new_v7(), 0);
    request.current_model_id = current.to_owned();
    request.target_model_id = target.to_owned();
    request.requester.subsystem = ModelSwapRequesterSubsystem::MtExecutor;
    request.metadata = None;
    request
}

#[tokio::test]
async fn micro_task_swap_leaves_the_default_the_selection_and_other_requests_alone() {
    let mut store_scope = IsolatedSurrealTestStore::create().await.unwrap();
    let storage = store_scope.storage().clone();
    let login = local_routing_login(&storage).await;
    let scope = login.identity.exact.clone();
    let store = ModelRegistryStore::new(storage);
    let first = ModelId::new_v7();
    let second = ModelId::new_v7();
    let embedding = ModelId::new_v7();
    let not_loaded = ModelId::new_v7();
    let (_, entries) = registered(&[first, second]);
    signed_in(
        &login,
        ResourceAction::Create,
        store.persist_boot_set_and_read_back(&scope, &entries),
    )
    .await
    .unwrap();
    let default = ModelRuntimeSelectionPurpose::ApplicationDefault;
    signed_in(
        &login,
        ResourceAction::Create,
        store.ensure_active_defaults(&scope, &[(default, entries[0].sha256)]),
    )
    .await
    .unwrap();
    let stored = || async {
        let row = store
            .list_active_selections(&scope)
            .await
            .unwrap()
            .into_iter()
            .find(|row| row.purpose == default)
            .unwrap();
        (row.artifact_sha256, row.selection_revision)
    };
    let before = stored().await;

    let mut registry = ModelRegistry::default();
    for id in [first, second, embedding, not_loaded] {
        registry
            .register(registration(id, RuntimeBinding::Candle))
            .unwrap();
        if id != not_loaded {
            registry.mark_loaded(id).unwrap();
        }
    }
    let registry = Arc::new(registry);
    let roles = HashMap::from([
        (first, ModelRuntimeRole::Completion),
        (second, ModelRuntimeRole::Completion),
        (embedding, ModelRuntimeRole::Embedding),
        (not_loaded, ModelRuntimeRole::Completion),
    ]);
    let release = Arc::new(Notify::new());
    let runtime = Arc::new(RecordingRuntime::new_blocking(
        "candle",
        &["answer"],
        release.clone(),
    ));
    let client = Arc::new(
        LocalModelRuntimeLlmClient::new(
            LocalRouter::new(
                registry.clone(),
                Arc::new(RecordingRuntime::new("unused llama", &[])),
                runtime.clone(),
            ),
            Arc::new(RecordingFallbackClient::new("unused fallback")),
            Arc::new(CapturingRecorder::default()),
            ModelProfile::new(first.to_string(), 8192),
        )
        .with_catalog(ModelCatalog::from_registry_with_roles(registry, roles))
        .with_durable_application_selection(
            ScopedModelRegistryAuthority::new(store.clone(), scope.clone()),
            before.1,
        ),
    );

    // Somebody else has a running request on the selected model.
    let other = tokio::spawn({
        let client = Arc::clone(&client);
        let request =
            CompletionRequest::new(uuid::Uuid::now_v7(), "other".into(), first.to_string());
        async move { client.completion(request).await }
    });
    let running = wait_for_runtime_request(&runtime).await;

    let [first, second] = [first, second].map(|id| id.to_string());
    for (current, target) in [(&first, &second), (&second, &first), (&second, &second)] {
        client
            .swap_model(micro_task_swap_request(current, target))
            .await
            .expect("a loaded answer model is accepted, whatever the app has selected");
    }
    for (target, reason) in [
        (embedding.to_string(), "is not eligible"),
        (not_loaded.to_string(), "is not READY"),
        (ModelId::new_v7().to_string(), "is not in the current catalog"),
        ("some-cloud-model".to_owned(), "must be a current local UUIDv7"),
    ] {
        let error = client
            .swap_model(micro_task_swap_request(&first, &target))
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains(reason), "{target}: {error}");
    }
    // The other requesters still need the metadata of a stored selection.
    for subsystem in [
        ModelSwapRequesterSubsystem::Ui,
        ModelSwapRequesterSubsystem::Governance,
        ModelSwapRequesterSubsystem::Orchestrator,
    ] {
        let mut request = micro_task_swap_request(&first, &second);
        request.requester.subsystem = subsystem;
        let error = client.swap_model(request).await.unwrap_err().to_string();
        assert!(error.contains("selection_request_id is required"), "{error}");
    }

    assert_eq!(client.selected_model_id(), first);
    assert_eq!(stored().await, before);
    assert_eq!(runtime.cancel_count(), 0);
    assert!(!running.cancel.is_cancelled());
    release.notify_one();
    assert_eq!(other.await.unwrap().unwrap().text, "answer");

    // The task's own request goes to its model while the app keeps the first one.
    release.notify_one();
    let request = CompletionRequest::new(uuid::Uuid::now_v7(), "task".into(), second.clone());
    assert_eq!(client.completion(request).await.unwrap().text, "answer");
    assert_eq!(runtime.last_request().id.to_string(), second);
    assert_eq!(client.selected_model_id(), first);
    drop(client);
    drop(store);
    drop(login);
    store_scope.cleanup().await.unwrap();
}

#[tokio::test]
async fn bound_selection_rejects_foreign_owner_changed_configuration_and_unknown_capacity() {
    let model = ModelId::new_v7();
    let (registry, _) = registered(&[model]);
    let runtime = ObservedRuntime::new(&[(model, 4096)]);
    let client = Arc::new(make_client(registry.clone(), runtime.clone(), model));
    let foreign = make_client(registry, runtime.clone(), model);
    let binding = client
        .bind_selected_model(tokio::time::Instant::now() + Duration::from_secs(5))
        .await
        .unwrap();
    assert!(foreign.revalidate_model_binding(&binding).is_err());
    runtime.contexts.lock().unwrap().insert(model, 8192);
    assert!(client.revalidate_model_binding(&binding).is_err());
    let (completion, control) = client
        .clone()
        .owned_completion_with_binding(
            CompletionRequest::new(
                uuid::Uuid::now_v7(),
                "must not dispatch".into(),
                model.to_string(),
            ),
            binding.clone(),
            tokio::time::Instant::now() + Duration::from_secs(5),
        )
        .into_parts();
    assert!(completion.await.is_err());
    assert_eq!(
        control.drain().await,
        InvocationDrainOutcome::NeverSubmitted
    );
    assert_eq!(runtime.recording.request_count(), 0);
    drop(control);
    drop(binding);
    runtime.contexts.lock().unwrap().insert(model, 0);
    assert!(client
        .bind_selected_model(tokio::time::Instant::now() + Duration::from_secs(5))
        .await
        .is_err());
    runtime.contexts.lock().unwrap().remove(&model);
    assert!(client
        .bind_selected_model(tokio::time::Instant::now() + Duration::from_secs(5))
        .await
        .is_err());
    assert_eq!(runtime.recording.request_count(), 0);
}
