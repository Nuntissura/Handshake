//! WP-KERNEL-009 MT-264 UnifiedWorkSurface-264-LoomSearchV2 (DEC-008).
//!
//! Embedded-Surreal, graph-blended search over the Loom corpus. This
//! service layer wires the model-runtime embedding surface ([`LlmClient::embedding`],
//! reused from the MT-260 AI-Loom path) into the derived `loom_block_search_index`
//! projection and the hybrid search query:
//!
//!   * [`reindex_block`] computes the block's flattened search text and, when an
//!     embedding model is configured, a REAL embedding via the configured model,
//!     then upserts the projection row through the receipted storage path.
//!   * [`search`] embeds the QUERY through the same surface (when available) and
//!     runs exact-scoped keyword, trigram, and Surreal vector similarity, blended with the Loom
//!     graph and faceted by content_type.
//!
//! No-model path (HARD requirement): when the configured client declines the
//! embedding call with a typed [`LlmError`] (e.g. [`LlmError::EmbeddingUnsupported`]
//! from `DisabledLlmClient`), the semantic modality is OMITTED — the search
//! degrades to keyword + trigram and the response's `semantic_available` flag is
//! `false`. NO vector is fabricated and NO semantic result is invented.
//!
//! Dim-mismatch degrade (WP-1 MT-014): when the configured model returns an
//! embedding whose dimensionality does NOT match [`LOOM_SEARCH_EMBEDDING_DIM`]
//! (e.g. a normal chat model configured as the local default), the mismatch is
//! a DISTINCT typed outcome ([`EmbedOutcome::DimMismatch`]) — NOT folded into
//! `NoModel`. Both `reindex_block` and `search` DEGRADE (keyword/trigram) rather
//! than hard-erroring: they emit a surfaced Flight Recorder event and set the
//! response's `semantic_unavailable_reason` to a typed
//! [`SemanticUnavailableReason::DimMismatch`]. This fixes the prior behavior
//! where a mismatch propagated a hard `StorageError::Validation` that 400'd the
//! search query path and errored reindex.

use serde_json::json;
use uuid::Uuid;

use crate::flight_recorder::{
    FlightRecorder, FlightRecorderActor, FlightRecorderEvent, FlightRecorderEventType,
};
use crate::llm::{EmbeddingRequest, LlmClient, LlmError};
use crate::storage::{
    surreal::{SurrealEmbeddingRegistration, SurrealLoomSearchStore},
    LoomBlock, LoomSearchV2Request, LoomSearchV2Response, SemanticUnavailableReason, StorageError,
    StorageResult,
};
use crate::swarm_orchestration::resource_scope::ExactResourceScopeAttribution;

/// The canonical embedding dimensionality for LoomSearchV2 (matches the
/// 768-dimensional Surreal vector index). A model that returns a different
/// dimensionality degrades the semantic modality (typed, surfaced) rather than
/// being silently truncated/padded or hard-erroring.
pub const LOOM_SEARCH_EMBEDDING_DIM: usize = 768;

/// Stable Flight Recorder event key for a surfaced semantic-degrade (the
/// configured embedding model is misconfigured for this index).
pub const LOOM_SEMANTIC_DEGRADED_FR_EVENT: &str = "FR-EVT-LOOM-SEMANTIC-DEGRADED";

/// Flattens a block into the text the search index covers.
pub fn block_search_text(block: &LoomBlock) -> String {
    let mut parts: Vec<&str> = Vec::new();
    if let Some(title) = block.title.as_deref() {
        parts.push(title);
    }
    if let Some(filename) = block.original_filename.as_deref() {
        parts.push(filename);
    }
    if let Some(full_text) = block.derived.full_text_index.as_deref() {
        parts.push(full_text);
    }
    parts.join("\n")
}

/// Typed result of attempting to embed text through the configured model.
enum EmbedOutcome {
    /// A real embedding of the canonical dimensionality.
    Embedded {
        vector: Vec<f32>,
        embedding_space_id: String,
    },
    /// No embedding model configured (typed decline) — caller must degrade to
    /// keyword/trigram, never fabricate.
    NoModel,
    /// A model IS configured but returned an embedding of the WRONG
    /// dimensionality (misconfiguration). Distinct from `NoModel` so the
    /// degrade is surfaced (event + typed reason), never a silent drop.
    DimMismatch { expected: usize, actual: usize },
}

/// Embeds `text` via the configured model. Maps a typed model decline to
/// [`EmbedOutcome::NoModel`]; a wrong-dimensionality response to a DISTINCT
/// [`EmbedOutcome::DimMismatch`] (degrade, not error).
async fn embed_text(
    llm: &dyn LlmClient,
    selection: &SurrealEmbeddingRegistration,
    text: &str,
) -> EmbedOutcome {
    let Some(entry) = llm.model_catalog().and_then(|catalog| {
        catalog.list().into_iter().find(|entry| {
            entry.ready
                && entry.runtime_role == crate::model_runtime::ModelRuntimeRole::Embedding
                && entry.supports_embedding
                && entry.embedding_dimension == Some(LOOM_SEARCH_EMBEDDING_DIM)
                && entry.artifact_sha256 == selection.artifact_sha256
        })
    }) else {
        return EmbedOutcome::NoModel;
    };
    let req = EmbeddingRequest::new(Uuid::now_v7(), text.to_string(), entry.model_id);
    match llm.embedding(req).await {
        Ok(resp) => {
            if resp.vector.len() != LOOM_SEARCH_EMBEDDING_DIM {
                EmbedOutcome::DimMismatch {
                    expected: LOOM_SEARCH_EMBEDDING_DIM,
                    actual: resp.vector.len(),
                }
            } else {
                EmbedOutcome::Embedded {
                    vector: resp.vector,
                    embedding_space_id: selection.embedding_space_id.clone(),
                }
            }
        }
        Err(LlmError::EmbeddingDimensionMismatch { expected, actual }) => {
            EmbedOutcome::DimMismatch { expected, actual }
        }
        // Any other typed LLM error => no embedding model available. Degrade,
        // do not fabricate. (Covers EmbeddingUnsupported + provider/transport.)
        Err(LlmError::EmbeddingUnsupported) | Err(_) => EmbedOutcome::NoModel,
    }
}

/// Emits a surfaced Flight Recorder event recording a semantic-degrade due to a
/// dimensionality mismatch (WP-1 MT-014). Non-fatal: a recorder failure is
/// logged, never propagated, so the degraded-but-usable search/reindex still
/// succeeds.
async fn emit_dim_mismatch_event(
    recorder: &dyn FlightRecorder,
    surface: &str,
    workspace_id: &str,
    expected: usize,
    actual: usize,
) {
    let event = FlightRecorderEvent::new(
        FlightRecorderEventType::System,
        FlightRecorderActor::System,
        Uuid::now_v7(),
        json!({
            "fr_event": LOOM_SEMANTIC_DEGRADED_FR_EVENT,
            "type": "loom_search_v2_semantic_degraded",
            "reason": "embedding_dim_mismatch",
            "surface": surface,
            "workspace_id": workspace_id,
            "expected_dim": expected,
            "actual_dim": actual,
        }),
    )
    .with_wsids(vec![workspace_id.to_string()]);
    if let Err(err) = recorder.record_event(event).await {
        tracing::warn!(
            target: "handshake_core::loom_search",
            error = %err,
            workspace_id = %workspace_id,
            surface = %surface,
            "failed to record loom semantic-degrade event"
        );
    }
}

/// Refreshes the full search-index projection (keyword/trigram text + REAL
/// embedding when a model is configured) for one block, through the receipted
/// storage path. Returns whether a semantic embedding was written.
///
/// A dimensionality mismatch DEGRADES (writes keyword/trigram only, emits a
/// surfaced Flight Recorder event) and returns `Ok(false)` — it does NOT
/// propagate a hard error.
pub async fn reindex_block(
    store: &SurrealLoomSearchStore,
    llm: &dyn LlmClient,
    recorder: &dyn FlightRecorder,
    scope: &ExactResourceScopeAttribution,
    block: &LoomBlock,
) -> StorageResult<bool> {
    let text = block_search_text(block);
    let selection = store.resolve_embedding_model(scope).await?;
    let mut selected_model = None;
    let embedding: Option<Vec<f32>> = match selection.as_ref() {
        None => None,
        Some(selection) => match embed_text(llm, selection, &text).await {
            EmbedOutcome::Embedded {
                vector,
                embedding_space_id,
            } => {
                debug_assert_eq!(embedding_space_id, selection.embedding_space_id);
                selected_model = Some(selection);
                Some(vector)
            }
            EmbedOutcome::NoModel => None,
            EmbedOutcome::DimMismatch { expected, actual } => {
                emit_dim_mismatch_event(recorder, "reindex", &block.workspace_id, expected, actual)
                    .await;
                None
            }
        },
    };
    store
        .reindex_block(scope, block, selected_model, embedding.clone())
        .await?;
    Ok(embedding.is_some())
}

/// Runs a hybrid LoomSearchV2 query. Embeds the query through the configured
/// model for the semantic modality; on a typed model decline OR a
/// dimensionality mismatch, omits the embedding (keyword/trigram only,
/// `semantic_available=false`) and records a TYPED
/// [`SemanticUnavailableReason`]. A dimensionality mismatch additionally emits
/// a surfaced Flight Recorder event. NO hard error / 400 on either degrade path.
pub async fn search(
    store: &SurrealLoomSearchStore,
    llm: &dyn LlmClient,
    recorder: &dyn FlightRecorder,
    scope: &ExactResourceScopeAttribution,
    mut request: LoomSearchV2Request,
) -> StorageResult<LoomSearchV2Response> {
    let selection = store.resolve_embedding_model(scope).await?;
    let mut degrade_reason: Option<SemanticUnavailableReason> = None;
    if request.query_embedding.is_none() && !request.query.trim().is_empty() {
        match selection.as_ref() {
            None => degrade_reason = Some(SemanticUnavailableReason::NoModel),
            Some(selection) => match embed_text(llm, selection, &request.query).await {
                EmbedOutcome::Embedded {
                    vector,
                    embedding_space_id,
                } => {
                    request.query_embedding = Some(vector);
                    request.query_embedding_model = Some(embedding_space_id);
                }
                EmbedOutcome::NoModel => {
                    degrade_reason = Some(SemanticUnavailableReason::NoModel);
                }
                EmbedOutcome::DimMismatch { expected, actual } => {
                    degrade_reason =
                        Some(SemanticUnavailableReason::DimMismatch { expected, actual });
                    emit_dim_mismatch_event(
                        recorder,
                        "search",
                        scope.workspace_id.as_str(),
                        expected,
                        actual,
                    )
                    .await;
                }
            },
        }
    } else if let Some(requested_space) = request.query_embedding_model.as_deref() {
        if selection
            .as_ref()
            .map(|model| model.embedding_space_id.as_str())
            != Some(requested_space)
        {
            return Err(StorageError::Validation(
                "MT-016 query embedding does not match the exact active embedding space",
            ));
        }
    }
    let mut response = store.search(scope, &request).await?.response;
    // Surface the typed degrade reason so a dropped semantic modality is never
    // silent. A degrade always means semantic was NOT contributed.
    if let Some(reason) = degrade_reason {
        response.semantic_available = false;
        response.semantic_unavailable_reason = Some(reason);
    }
    Ok(response)
}

#[cfg(all(test, feature = "test-utils", feature = "surreal-test-support"))]
mod tests {
    use std::{
        path::PathBuf,
        sync::{Arc, Mutex},
    };

    use chrono::Utc;
    use surrealdb::types::{RecordId, SurrealValue};

    use super::*;
    use crate::flight_recorder::{EventFilter, RecorderError};
    use crate::llm::{CompletionRequest, CompletionResponse, EmbeddingResponse, ModelProfile};
    use crate::model_runtime::{
        BaseModelTag, ModelCapabilities, ModelCatalog, ModelId, ModelRegistration, ModelRegistry,
        ModelRuntimeRole, OperatorId, ProviderKind, RoleBoundModelRegistration, RuntimeBinding,
    };
    use crate::storage::surreal::resource_authority::{ResourceAction, ResourceKind};
    use crate::storage::{surreal::SurrealDatabase, Database};
    use crate::test_harness::crdt_workspace::{
        AuthenticatedModelLaneFixture, AuthenticatedModelLaneTestOperation,
    };

    const ACTUAL_DIM: usize = 896;

    /// Registered with the right dimension, but every answer has another one.
    struct WrongDimensionClient {
        profile: ModelProfile,
        catalog: Arc<ModelCatalog>,
        embedded_with: Mutex<Vec<String>>,
    }

    #[async_trait::async_trait]
    impl LlmClient for WrongDimensionClient {
        async fn completion(&self, _: CompletionRequest) -> Result<CompletionResponse, LlmError> {
            panic!("search and reindex must not ask for a completion")
        }

        async fn embedding(&self, req: EmbeddingRequest) -> Result<EmbeddingResponse, LlmError> {
            self.embedded_with.lock().unwrap().push(req.model_id.clone());
            Ok(EmbeddingResponse {
                vector: vec![0.5; ACTUAL_DIM],
                model_id: req.model_id,
                latency_ms: 0,
            })
        }

        fn profile(&self) -> &ModelProfile {
            &self.profile
        }

        fn model_catalog(&self) -> Option<Arc<ModelCatalog>> {
            Some(self.catalog.clone())
        }
    }

    #[derive(Default)]
    struct CapturingRecorder(Mutex<Vec<FlightRecorderEvent>>);

    #[async_trait::async_trait]
    impl FlightRecorder for CapturingRecorder {
        async fn record_event(&self, event: FlightRecorderEvent) -> Result<(), RecorderError> {
            self.0.lock().unwrap().push(event);
            Ok(())
        }

        async fn enforce_retention(&self) -> Result<u64, RecorderError> {
            Ok(0)
        }

        async fn list_events(
            &self,
            _filter: EventFilter,
        ) -> Result<Vec<FlightRecorderEvent>, RecorderError> {
            Ok(self.0.lock().unwrap().clone())
        }
    }

    #[derive(Debug, SurrealValue)]
    struct IndexRecord {
        record: RecordId,
    }

    async fn index_has_no_vector(store: &SurrealLoomSearchStore, block_id: &str) -> Vec<bool> {
        let record = RecordId::new("loom_block_search_index", block_id.to_owned());
        store
            .storage()
            .with_data_operation(|database| {
                Box::pin(async move {
                    database
                        .query_values::<bool, _>(
                            "SELECT VALUE (embedding = NONE AND embedding_model = NONE) FROM $record;",
                            IndexRecord { record },
                        )
                        .await
                })
            })
            .await
            .expect("read the index projection")
    }

    async fn workspace_right(
        login: &AuthenticatedModelLaneFixture,
        action: ResourceAction,
        capability: &str,
    ) -> AuthenticatedModelLaneTestOperation {
        login
            .operation(ResourceKind::Workspace, &login.identity.workspace_id, action, capability)
            .await
            .expect("the login holds this right")
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn mt014_dim_mismatch_degrades_not_errors_on_reindex_and_search() {
        let backend = crate::storage::tests::embedded_test_backend()
            .await
            .expect("isolated embedded database");
        let login = Box::pin(AuthenticatedModelLaneFixture::create(&backend.storage, "loom-dimension", &[]))
            .await
            .expect("a signed-in person with a workspace");
        let scope = login.identity.exact.clone();
        let store = SurrealLoomSearchStore::new(backend.storage.clone());
        let write = workspace_right(&login, ResourceAction::Create, "fs.write").await;
        let read = workspace_right(&login, ResourceAction::Read, "fs.read").await;

        let model_id = ModelId::new_v7();
        let registration = ModelRegistration {
            model_id,
            artifact_path: PathBuf::from("fixtures/mt014/wrong-dimension.safetensors"),
            sha256: [0x14; 32],
            runtime_binding: RuntimeBinding::Candle,
            declared_capabilities: ModelCapabilities {
                supports_embedding: true,
                embedding_dimension: Some(LOOM_SEARCH_EMBEDDING_DIM),
                ..ModelCapabilities::default()
            },
            base_model_tag: BaseModelTag::new("mt014-wrong-dimension"),
            registered_at_utc: Utc::now(),
            registered_by: OperatorId::new("mt014-test"),
            provider: ProviderKind::Local,
        };
        let mut registry = ModelRegistry::default();
        registry.register(registration.clone()).expect("register the model");
        registry.mark_loaded(model_id).expect("mark the model loaded");
        let selection = write
            .run_with_session_receipt(store.register_embedding_model(
                &scope,
                &RoleBoundModelRegistration {
                    registration,
                    runtime_role: ModelRuntimeRole::Embedding,
                },
            ))
            .await
            .expect("the registration runs signed in")
            .expect("select the embedding model");
        let client = WrongDimensionClient {
            profile: ModelProfile::new(model_id.to_string(), 4_096),
            catalog: ModelCatalog::from_registry_with_roles(
                Arc::new(registry),
                [(model_id, ModelRuntimeRole::Embedding)].into_iter().collect(),
            ),
            embedded_with: Mutex::new(Vec::new()),
        };
        let recorder = CapturingRecorder::default();

        let block_id = write.create_loom_note("degraded needle").await.expect("store the block");
        let database = SurrealDatabase::new(backend.storage.clone());
        let block = read
            .run_with_session_receipt(database.get_loom_block(scope.workspace_id.as_str(), &block_id))
            .await
            .expect("the read runs signed in")
            .expect("read the block");
        write
            .run_with_session_receipt(store.reindex_block(
                &scope,
                &block,
                Some(&selection),
                Some(vec![0.25; LOOM_SEARCH_EMBEDDING_DIM]),
            ))
            .await
            .expect("the re-index runs signed in")
            .expect("index the block with a valid vector first");
        assert_eq!(index_has_no_vector(&store, &block.block_id).await, [false]);

        let embedded = write
            .run_with_session_receipt(reindex_block(&store, &client, &recorder, &scope, &block))
            .await
            .expect("the re-index runs signed in")
            .expect("a wrong dimension must not fail the reindex");
        assert!(!embedded, "no vector was written");
        assert_eq!(
            index_has_no_vector(&store, &block.block_id).await,
            [true],
            "neither the wrong vector nor the old one stays in the index"
        );

        let request = LoomSearchV2Request {
            query: "needle".to_owned(),
            limit: 20,
            ..LoomSearchV2Request::default()
        };
        let response = read
            .run_with_session_receipt(search(&store, &client, &recorder, &scope, request))
            .await
            .expect("the search runs signed in")
            .expect("a wrong dimension must not fail the search");
        assert!(!response.semantic_available);
        assert_eq!(
            response.semantic_unavailable_reason,
            Some(SemanticUnavailableReason::DimMismatch {
                expected: LOOM_SEARCH_EMBEDDING_DIM,
                actual: ACTUAL_DIM,
            })
        );
        let hits = response.hits.iter().map(|hit| hit.block.block_id.as_str()).collect::<Vec<_>>();
        assert_eq!(hits, [block.block_id.as_str()], "the keyword search still finds the block");

        assert_eq!(
            *client.embedded_with.lock().unwrap(),
            [model_id.to_string(), model_id.to_string()],
            "both calls asked the selected model"
        );
        let events = recorder.0.lock().unwrap().clone();
        assert_eq!(events.len(), 2, "each degrade is reported once");
        for (event, surface) in events.iter().zip(["reindex", "search"]) {
            assert_eq!(event.payload["fr_event"], LOOM_SEMANTIC_DEGRADED_FR_EVENT);
            assert_eq!(event.payload["reason"], "embedding_dim_mismatch");
            assert_eq!(event.payload["surface"], surface);
            assert_eq!(event.payload["workspace_id"], scope.workspace_id.as_str());
            assert_eq!(event.payload["expected_dim"], LOOM_SEARCH_EMBEDDING_DIM);
            assert_eq!(event.payload["actual_dim"], ACTUAL_DIM);
        }
        drop((store, database, read, write, login));
        backend.close_and_remove().await.expect("close and remove the database");
    }
}
