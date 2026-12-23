//! WP-KERNEL-009 UserManual route-level proof against the embedded SurrealDB over a
//! loopback listener (quiet; no foreground window):
//! * MT-201 UserManualBackendApi — list / read / search / link routes.
//! * MT-199 UserManualModelQuickstartBundles — per-area bundles.
//! * MT-200 UserManualInAppAccess — access points resolve against live rows.
//! * The same reads from the built-in corpus while no workspace is mounted.
//! * MT-203 LegacyManualShimTests — bridge route + compatibility receipt.
//! * MT-204 UserManualFreshnessCheck — current / tampered verdicts.
//! * MT-205 UserManualVisualDebugProof — HTML projection selectors +
//!   navigation reachability.
//! * Resync permission gate (cloud_model / unauthenticated write-deny).
//! * THE doc-vs-runtime keystone: every registry surface is probed against
//!   the REAL product route definitions (`api::routes` plus the model-access
//!   and operator-chat routers production merges into it) — a documented route
//!   the router does not serve fails the suite.

#[allow(dead_code)]
mod user_manual_support;

// WP-KERNEL-012 MT-109 / LM-RLS-002: the route proofs run as an authenticated record user
// (persisted account session + live native-MCP channel binding).
#[path = "account_session_support/mod.rs"]
mod account_session_support;

use account_session_support::AccountFixture;
use futures::FutureExt;
use handshake_core::api;
use handshake_core::api::model_access::{CloudAccessProvider, ModelAccessState};
use handshake_core::api::operator_chat::OperatorChatState;
use handshake_core::kernel::KernelEventType;
use handshake_core::model_runtime::cloud::{AccessConfigError, CloudModelAccess};
use handshake_core::storage::surreal::SurrealDatabase;
use handshake_core::storage::Database;
use handshake_core::user_manual::fixtures::{
    restore_page_content_hash, tamper_page_content_hash, unreachable_pages,
};
use handshake_core::user_manual::registry::{
    probe_path, wp009_surface_registry, SurfaceDescriptor, SurfaceGroup,
};
use handshake_core::user_manual::seed::{ensure_seeded, seed_corpus, QUICKSTART_AREAS};
use handshake_core::user_manual::store::UserManualStore;
use handshake_core::user_manual::USER_MANUAL_VERSION;
use serde_json::{json, Value};
use std::collections::BTreeSet;
use std::future::Future;
use std::panic::AssertUnwindSafe;
use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use surrealdb::types::{RecordId, SurrealValue};
use user_manual_support::{app_state_for, manual_test_backend, start_server, ManualTestBackend};

/// Run `test` against one isolated embedded store and always close that store,
/// including when an assertion inside `test` fails. The original failure is
/// re-raised unchanged; a close error then only goes to stderr. Without an
/// earlier failure a close error fails the test.
async fn with_manual_store<T>(test: T)
where
    T: for<'a> FnOnce(&'a ManualTestBackend) -> Pin<Box<dyn Future<Output = ()> + 'a>>,
{
    let backend = manual_test_backend()
        .await
        .expect("open embedded UserManual backend");
    let outcome = AssertUnwindSafe(test(&backend)).catch_unwind().await;
    let closed = backend.close_and_remove().await;
    if let Err(failure) = outcome {
        if let Err(error) = closed {
            eprintln!("embedded UserManual backend did not close after a test failure: {error}");
        }
        std::panic::resume_unwind(failure);
    }
    closed.expect("close embedded UserManual backend");
}

/// Stops the loopback API server when its fixture goes out of scope, so a failed
/// assertion cannot leave it serving while the store closes.
struct ServerGuard(tokio::task::JoinHandle<()>);

impl Drop for ServerGuard {
    fn drop(&mut self) {
        self.0.abort();
    }
}

struct ApiFixture<'a> {
    backend: &'a ManualTestBackend,
    base: String,
    _server: ServerGuard,
    http: reqwest::Client,
    _account: AccountFixture,
}

/// Account client for the loopback test servers. It ignores any system proxy, so
/// requests that carry session credentials cannot leave this machine.
fn loopback_client(account: &AccountFixture) -> reqwest::Client {
    reqwest::Client::builder()
        .default_headers(account.headers())
        .no_proxy()
        .build()
        .expect("build loopback account client")
}

async fn fixture(backend: &ManualTestBackend) -> ApiFixture<'_> {
    ensure_seeded(&backend.db).await.expect("seed corpus");
    let account = AccountFixture::install(backend.db.storage()).await;
    let state = app_state_for(&backend.db).await;
    let (base, server) = start_server(api::user_manual::routes(state)).await;
    ApiFixture {
        backend,
        base,
        _server: ServerGuard(server),
        http: loopback_client(&account),
        _account: account,
    }
}

async fn receipt_exists(db: &SurrealDatabase, subject: &str, event_id: &str) -> bool {
    db.list_kernel_events_for_aggregate("user_manual_entry", subject)
        .await
        .expect("receipt lookup")
        .iter()
        .any(|event| {
            event.event_id == event_id
                && event.event_type == KernelEventType::KnowledgeUserManualEntryRecorded
        })
}

async fn tamper_quickstart_page_link(db: &SurrealDatabase) -> String {
    let store = UserManualStore::new(db);
    let (_, _, anchors) = store
        .get_page_by_slug("quickstart-index")
        .await
        .expect("read quickstart anchors")
        .expect("seeded quickstart page");
    let anchor = anchors
        .into_iter()
        .filter(|anchor| anchor.anchor_kind == "page_link")
        .min_by(|left, right| left.anchor_value.cmp(&right.anchor_value))
        .expect("seeded quickstart page_link anchor");
    let anchor_id = anchor.anchor_id.clone();

    #[derive(SurrealValue)]
    struct Bindings {
        anchor: RecordId,
        replacement: String,
    }

    let record_id = anchor_id.clone();
    let changed: Vec<Value> = db
        .storage()
        .with_data_operation(move |database| {
            Box::pin(async move {
                database
                    .query_values(
                        "UPDATE $anchor SET anchor_value = $replacement RETURN AFTER;",
                        Bindings {
                            anchor: RecordId::new("user_manual_anchors", record_id),
                            replacement: "missing-linked-page-for-mt199".to_owned(),
                        },
                    )
                    .await
            })
        })
        .await
        .expect("tamper quickstart page_link");
    assert_eq!(
        changed.len(),
        1,
        "tamper must update one quickstart page_link"
    );
    anchor_id
}

fn assert_internal_diagnostics_and_palmistry_wired(body: &str) {
    assert!(
        body.contains("internal_diagnostics is WIRED through the native producer and Problems projection")
            || body.contains("internal_diagnostics` is WIRED through the native producer and Problems projection"),
        "UserManual must report internal_diagnostics as WIRED through the native producer and Problems projection"
    );
    assert!(
        body.contains("Palmistry is WIRED as a local watcher: the app starts it and it keeps freeze and crash records on this computer, and Handshake imports the signed reports of freezes and crashes while its watcher is connected"),
        "UserManual must report Palmistry as WIRED as a local watcher whose signed reports are imported while it is connected"
    );
    assert!(
        !body.contains("internal_diagnostics is DEFERRED-with-reason")
            && !body.contains("internal_diagnostics` is DEFERRED-with-reason")
            && !body.contains("until the separate watcher worktree is merged")
            && !body.contains("from follow-up worktrees"),
        "UserManual must not regress to stale diagnostics worktree deferrals"
    );
}

#[tokio::test]
async fn model_lane_schema_user_manual_entry_is_current() {
    with_manual_store(|backend| {
        Box::pin(model_lane_schema_user_manual_entry_is_current_proof(
            backend,
        ))
    })
    .await;
}

async fn model_lane_schema_user_manual_entry_is_current_proof(backend: &ManualTestBackend) {
    let fx = fixture(backend).await;
    let response = fx
        .http
        .get(format!("{}/usermanual/pages/model-lane-schema", fx.base))
        .send()
        .await
        .expect("read ModelLane schema manual page");
    assert_eq!(response.status(), 200);
    let page: Value = response.json().await.expect("manual page json");
    let body = page.to_string();
    assert_internal_diagnostics_and_palmistry_wired(&body);
    assert_eq!(
        page["page"]["manual_version"], USER_MANUAL_VERSION,
        "page detail must surface the canonical manual_version on its nested page row"
    );

    let legacy: Value = fx
        .http
        .get(format!("{}/usermanual/legacy/model-manual", fx.base))
        .send()
        .await
        .expect("read legacy ModelManual bridge")
        .json()
        .await
        .expect("legacy bridge json");
    let legacy_navigation = legacy["canonical"]["pages"]
        .as_array()
        .expect("legacy pages")
        .iter()
        .find(|row| row["slug"] == "model-lane-navigation")
        .expect("legacy bridge exposes model-lane-navigation");
    let canonical_navigation_response = fx
        .http
        .get(format!(
            "{}/usermanual/pages/model-lane-navigation",
            fx.base
        ))
        .send()
        .await
        .expect("read canonical ModelLane navigation page");
    assert_eq!(canonical_navigation_response.status(), 200);
    let canonical_navigation: Value = canonical_navigation_response
        .json()
        .await
        .expect("canonical ModelLane navigation json");
    let canonical_navigation_page = &canonical_navigation["page"];
    assert_eq!(canonical_navigation_page["slug"], "model-lane-navigation");
    assert_eq!(
        canonical_navigation_page["manual_version"],
        USER_MANUAL_VERSION
    );
    assert!(
        canonical_navigation_page["content_hash"]
            .as_str()
            .is_some_and(|hash| !hash.trim().is_empty()),
        "canonical same-slug detail must expose a nonempty content_hash"
    );
    assert_eq!(legacy_navigation["slug"], "model-lane-navigation");
    assert!(
        legacy_navigation["manual_version"]
            .as_str()
            .is_some_and(|version| !version.trim().is_empty()),
        "legacy same-slug projection must expose a nonempty manual_version"
    );
    assert!(
        legacy_navigation["content_hash"]
            .as_str()
            .is_some_and(|hash| !hash.trim().is_empty()),
        "legacy same-slug projection must expose a nonempty content_hash"
    );
    assert_eq!(
        legacy_navigation["manual_version"], canonical_navigation_page["manual_version"],
        "legacy ModelManual bridge must carry the same-slug canonical page manual_version"
    );
    assert_eq!(
        legacy_navigation["content_hash"], canonical_navigation_page["content_hash"],
        "legacy ModelManual bridge must carry the same-slug canonical page content_hash"
    );

    for required in [
        "Dexterity",
        "ModelLaneRun",
        "ModelLane",
        "ModelLaneMessage",
        "embedded SurrealDB",
        "EventLedger",
        "ArtifactStore",
        "CRDT",
        "Flight Recorder",
        "internal_diagnostics",
        "Palmistry",
        "locus_binding_ref",
        "event_ledger_seq",
        "payload_sha256",
        "replay_order_key",
        "recovery_state",
        "promotion_receipt_ref",
        "memory_pack_ref",
        "determinism_mode",
        "budget_summary_ref",
        "SpawnRequest::with_dexterity_launch",
        "SwarmCoordinator::spawn_session",
        "internal_diagnostics is WIRED through the native producer and Problems projection",
        "Palmistry is WIRED as a local watcher: the app starts it and it keeps freeze and crash records on this computer, and Handshake imports the signed reports of freezes and crashes while its watcher is connected",
        "dexterity_launch_records_real_swarm_spawn_session_runtime_path",
        "model_lane_schema_rejects_missing_locus_binding_and_idempotency_conflict",
        "model_lane_schema_persists_and_replays_eventledger_rows",
        "model_lane_schema_serializes_competing_terminal_updates",
    ] {
        assert!(
            body.contains(required),
            "model-lane UserManual page must mention {required}"
        );
    }

    let tools: Value = fx
        .http
        .get(format!(
            "{}/usermanual/tools?origin=wp1_model_lane",
            fx.base
        ))
        .send()
        .await
        .expect("list model-lane manual tools")
        .json()
        .await
        .expect("tools json");
    let schema_tool = tools["tools"]
        .as_array()
        .expect("tools array")
        .iter()
        .find(|tool| tool["tool_id"] == "model_lane_launch_tests")
        .expect("manual tool catalog must expose the MT-002 exact proof target");
    assert_eq!(schema_tool["status"], "wired");
    for required in [
        "EventLedger-backed ModelLane rows",
        "runtime spawn_session launch rows",
        "idempotency behavior",
        "replay ordered by event_ledger_seq",
    ] {
        assert!(
            schema_tool["expected_output"]
                .as_str()
                .unwrap()
                .contains(required),
            "schema tool expected_output must mention {required}"
        );
    }
    let schema_fields: std::collections::BTreeSet<_> = schema_tool["schema_fields"]
        .as_array()
        .expect("schema fields")
        .iter()
        .filter_map(|value| value.as_str())
        .collect();
    for required in [
        "ModelLaneRun",
        "ModelLane",
        "ModelLaneMessage",
        "event_ledger_seq",
        "payload_sha256",
        "replay_order_key",
        "ArtifactStore",
        "CRDT",
        "Flight Recorder",
        "internal_diagnostics",
        "Palmistry",
    ] {
        assert!(
            schema_fields.contains(required),
            "schema tool schema_fields must include {required}"
        );
    }
    let common_errors = schema_tool["common_errors"]
        .as_array()
        .expect("common errors")
        .iter()
        .filter_map(|value| value.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(common_errors.contains("missing locus_binding_ref"));
    assert!(common_errors.contains("idempotency conflict"));
    assert!(common_errors.contains("payload_sha256 is not lowercase sha256 hex"));
    let recovery_steps = schema_tool["recovery_steps"]
        .as_array()
        .expect("recovery steps")
        .iter()
        .filter_map(|value| value.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(recovery_steps.contains("Run migrations"));
    assert!(recovery_steps.contains("Replay by event_ledger_seq"));
    assert!(recovery_steps.contains(
        "internal_diagnostics is WIRED through the native producer and Problems projection"
    ));
    assert!(recovery_steps.contains(
        "Palmistry is WIRED as a local watcher: the app starts it and it keeps freeze and crash records on this computer, and Handshake imports the signed reports of freezes and crashes while its watcher is connected"
    ));
}

#[tokio::test]
async fn model_lane_promotion_user_manual_entry_is_current() {
    with_manual_store(|backend| {
        Box::pin(model_lane_promotion_user_manual_entry_is_current_proof(
            backend,
        ))
    })
    .await;
}

async fn model_lane_promotion_user_manual_entry_is_current_proof(backend: &ManualTestBackend) {
    let fx = fixture(backend).await;
    let response = fx
        .http
        .get(format!("{}/usermanual/pages/model-lane-promotion", fx.base))
        .send()
        .await
        .expect("read ModelLane promotion manual page");
    assert_eq!(response.status(), 200);
    let page: Value = response.json().await.expect("manual page json");
    let body = page.to_string();
    assert_internal_diagnostics_and_palmistry_wired(&body);

    for required in [
        "Dexterity",
        "ModelLanePromotionDecision",
        "NewModelLanePromotionDecision",
        "hsk.model_lane_promotion_decision@1",
        "model_lane_promotion_decision",
        "local_first",
        "cloud_review",
        "cloud_plan_local_execute",
        "parallel_debate",
        "validator_lane",
        "operator_lane",
        "expired",
        "skipped",
        "unsupported",
        "advisory -> promotion_requested -> pending_policy -> pending_approval -> approved -> executing -> executed",
        "advisory -> promotion_requested -> pending_policy -> denied",
        "target_role",
        "target_session",
        "correlation_id",
        "requires_ack",
        "ack_for",
        "promotion_decision_id",
        "promotion_gate_ref",
        "promotion_receipt_ref",
        "promoted_artifact_ref",
        "promoted_artifact_sha256",
        "promoted_artifact_version",
        "final_state",
        "expected_event_ledger_version",
        "current_event_ledger_version",
        "base_snapshot_ref",
        "current_base_snapshot_ref",
        "state_vector",
        "current_state_vector",
        "schema_id",
        "deterministic tie-break rule",
        "canonical_hash_basis",
        "canonical_decision_hash",
        "AggregateVersionMismatch",
        "SchemaMismatch",
        "StaleBase",
        "StaleStateVector",
        "InputRefMismatch",
        "DirectAuthorityMutation",
        "MissingPromotionAuthority",
        "MissingPromotedArtifactBinding",
        "ModelLaneAuthority::Promoted",
        "PromotionGate resolution",
        "ModelLaneStore::new_scoped",
        "owner_account_id",
        "actor_principal_id",
        "authenticated_session_id",
        "access_space_id",
        "workspace_id",
        "caller payloads cannot select or widen them",
        "foreign account, Principal, session, AccessSpace, or workspace",
        "before any promoted-message or EventLedger authority mutation",
        "mixed resources from incompatible scopes",
        "PromotionGate never widens a derived artifact",
        "Proposal",
        "Critique",
        "Recovery",
        "ContextBundle",
        "recovery_hint_ref",
        "Flight Recorder/EventLedger",
        "internal_diagnostics",
        "Palmistry",
        "DEFERRED-with-reason",
        "model_lane_promotion_appends_eventledger_and_replays_decision",
        "model_lane_promotion_rejects_stale_base_schema_mismatch_and_direct_mutation",
        "model_lane_promotion_reordered_inputs_keep_same_decision_hash",
        "model_lane_promotion_preserves_exact_scope_and_denies_foreign_or_mixed_sources",
        "model_lane_promotion_user_manual_entry_is_current",
        "app/src-tauri",
        "TypeScript",
    ] {
        assert!(
            body.contains(required),
            "model-lane promotion UserManual page must mention {required}"
        );
    }

    let tools: Value = fx
        .http
        .get(format!(
            "{}/usermanual/tools?origin=wp1_model_lane",
            fx.base
        ))
        .send()
        .await
        .expect("list model-lane manual tools")
        .json()
        .await
        .expect("tools json");
    let tool_ids: std::collections::BTreeSet<_> = tools["tools"]
        .as_array()
        .expect("tools array")
        .iter()
        .filter_map(|tool| tool["tool_id"].as_str())
        .collect();
    assert!(tool_ids.contains("model_lane_launch_tests"));
    assert!(tool_ids.contains("model_lane_launch_tests"));
    assert!(tool_ids.contains("worktree_model_lane_live_surreal_tests"));

    let promotion_tool = tools["tools"]
        .as_array()
        .expect("tools array")
        .iter()
        .find(|tool| tool["tool_id"] == "worktree_model_lane_live_surreal_tests")
        .expect("promotion tool entry");
    assert_eq!(promotion_tool["status"], "wired");
    assert!(promotion_tool["description"]
        .as_str()
        .unwrap()
        .contains("advisory-to-authority promotion decisions"));
    for required in [
        "EventLedger-backed ModelLanePromotionDecision rows",
        "typed approved/denied state_history",
        "final_state",
        "DB-derived CRDT base/state-vector denials",
        "schema and aggregate-version denials",
        "phantom input-ref denial",
        "exact promotion_decision_id and promoted artifact binding",
        "direct authority mutation rejection",
        "duplicate idempotency conflict",
        "typed message routing",
        "canonical decision hash stable across reordered input refs",
    ] {
        assert!(
            promotion_tool["expected_output"]
                .as_str()
                .unwrap()
                .contains(required),
            "promotion tool expected_output must mention {required}"
        );
    }
    let schema_fields: std::collections::BTreeSet<_> = promotion_tool["schema_fields"]
        .as_array()
        .expect("schema fields")
        .iter()
        .filter_map(|value| value.as_str())
        .collect();
    for required in [
        "ModelLaneRoutingPolicy",
        "ModelLaneRoutingMetadata",
        "ModelLanePromotionDecision",
        "NewModelLanePromotionDecision",
        "hsk.model_lane_promotion_decision@1",
        "target_role",
        "target_session",
        "correlation_id",
        "requires_ack",
        "ack_for",
        "canonical_hash_basis",
        "canonical_decision_hash",
        "final_state",
        "expected_event_ledger_version",
        "current_event_ledger_version",
        "base_snapshot_ref",
        "current_base_snapshot_ref",
        "state_vector",
        "current_state_vector",
        "schema_id",
        "promotion_decision_id",
        "promotion_gate_ref",
        "promotion_receipt_ref",
        "promoted_artifact_ref",
        "promoted_artifact_sha256",
        "promoted_artifact_version",
        "event_ledger_seq",
        "Flight Recorder",
        "EventLedger",
        "internal_diagnostics",
        "Palmistry",
    ] {
        assert!(
            schema_fields.contains(required),
            "promotion tool schema_fields must include {required}"
        );
    }
    let common_errors = promotion_tool["common_errors"]
        .as_array()
        .expect("common errors")
        .iter()
        .filter_map(|value| value.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(common_errors.contains("AggregateVersionMismatch"));
    assert!(common_errors.contains("SchemaMismatch"));
    assert!(common_errors.contains("StaleBase"));
    assert!(common_errors.contains("StaleStateVector"));
    assert!(common_errors.contains("InputRefMismatch"));
    assert!(common_errors.contains("DirectAuthorityMutation"));
    assert!(common_errors.contains("MissingPromotedArtifactBinding"));
    assert!(common_errors.contains("PromotionGate resolution"));
    assert!(common_errors.contains("idempotency conflict"));
    let recovery_steps = promotion_tool["recovery_steps"]
        .as_array()
        .expect("recovery steps")
        .iter()
        .filter_map(|value| value.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(recovery_steps.contains("ModelLaneStore::replay_promotion_decisions"));
    assert!(recovery_steps.contains("current_base_snapshot_ref/current_state_vector"));
    assert!(recovery_steps.contains("model_lane_schema_registry"));
    assert!(recovery_steps.contains("kernel_event_ledger aggregate version"));
    assert!(recovery_steps.contains("model-lane-message:// ref exists"));
    assert!(recovery_steps.contains("Never write ModelLaneAuthority::Promoted directly"));
    assert!(recovery_steps.contains(
        "internal_diagnostics is WIRED through the native producer and Problems projection"
    ));
    assert!(recovery_steps.contains(
        "Palmistry is WIRED as a local watcher: the app starts it and it keeps freeze and crash records on this computer, and Handshake imports the signed reports of freezes and crashes while its watcher is connected"
    ));
}

#[tokio::test]
async fn model_lane_context_bundle_user_manual_entry_is_current() {
    with_manual_store(|backend| {
        Box::pin(model_lane_context_bundle_user_manual_entry_is_current_proof(backend))
    })
    .await;
}

async fn model_lane_context_bundle_user_manual_entry_is_current_proof(backend: &ManualTestBackend) {
    let fx = fixture(backend).await;
    let response = fx
        .http
        .get(format!(
            "{}/usermanual/pages/model-lane-context-bundle-handoff",
            fx.base
        ))
        .send()
        .await
        .expect("read ModelLane ContextBundle manual page");
    assert_eq!(response.status(), 200);
    let page: Value = response.json().await.expect("manual page json");
    let body = page.to_string();
    assert_internal_diagnostics_and_palmistry_wired(&body);

    for required in [
        "Dexterity",
        "ModelLaneContextBundleHandoff",
        "NewModelLaneContextBundleArtifactBinding",
        "ModelLaneContextBundleArtifactBindingRecord",
        "NewModelLaneContextBundleHandoff",
        "ModelLaneContextBundleHandoffRecord",
        "ModelLaneDownstreamContextBundle",
        "ModelLaneCrdtHandoffMetadata",
        "ModelLaneLoomHandoffRef",
        "ModelLaneMemoryPackHandoffRef",
        "ModelLaneStore::record_context_bundle_artifact_binding",
        "ModelLaneStore::record_context_bundle_handoff",
        "ModelLaneStore::replay_context_bundle_handoffs",
        "ModelLaneStore::consume_context_bundle_for_downstream",
        "SwarmCoordinator::context_bundle_for_downstream_lane",
        "SwarmCoordinator::invoke_downstream_context_bundle",
        "ModelAdapterRequest",
        "model_lane_context_bundle_id_for_handoff",
        "hsk.model_lane_context_bundle_artifact@1",
        "hsk.model_lane_context_bundle_handoff@1",
        "model_lane_context_bundle_artifacts",
        "model_lane_context_bundle_handoff",
        "ARTIFACT_STORED",
        "CONTEXT_BUNDLE_RECORDED",
        "context_bundle_id",
        "context_bundle_hash",
        "artifact_binding_hash",
        "artifact_manifest_ref",
        "artifact_payload_ref",
        "payload_json",
        "downstream_lane_id",
        "work_packet_id",
        "micro_task_id",
        "task_board_id",
        "owner_account_id",
        "actor_principal_id",
        "authenticated_session_id",
        "access_space_id",
        "ModelLaneStore::new_scoped",
        "server-derived scope is authority",
        "default-denied at SQL and post-decode boundaries",
        "session or AccessSpace switch cannot retarget",
        "Foreign account, Principal, session, AccessSpace, or workspace contexts are default-denied",
        "Mixed-scope source derivation is rejected before a store or consume can be constructed",
        "downstream consumption never unions records across source scopes",
        "to_kernel_context_bundle",
        "CTX-<hash>",
        "selected",
        "rejected",
        "unresolved",
        "superseded",
        "source_message_id",
        "artifact_ref",
        "artifact_sha256",
        "content_hash",
        "hsk.model_lane_crdt_payload@1",
        "update_bytes_ref",
        "update_sha256",
        "state_vector",
        "base_snapshot_ref",
        "materialized_projection_hash",
        "knowledge_crdt_agent_lane_leases",
        "ModelLaneCrdtAuthorityBinding",
        "lease_id",
        "lease_correlation_id",
        "lease_scope_kind",
        "lease_scope_id",
        "lease_claimed_at_utc",
        "lease_expires_at_utc",
        "lease_admitted_at_utc",
        "released_at_utc IS NULL",
        "claimed_at_utc <= lease_admitted_at_utc < expires_at_utc",
        "MODEL_RESPONSE_RECORDED",
        "multiple covering workspace/document matches",
        "later release or natural expiry",
        "historical replay",
        "stored-authority validators",
        "Old rows with a missing binding are rejected",
        "CONTEXT_BUNDLE_RECORDED",
        "recompute its canonical",
        "transaction advisory-lock domain",
        "workspace:<workspace_id>",
        "crdt_document:<crdt_document_id>",
        "second covering claim",
        "mutable projection/EventLedger disagreement",
        "replay_metadata",
        "replay_order_key",
        "dependency_update_ids",
        "schema_version",
        "forged values fail closed before any handoff row is written",
        "Yjs-compatible",
        "yjs_update_v1",
        "promotion-gate://model-lane-message/<source_message_id>",
        "eventledger://<update_event_id>",
        "authority_effect = advisory_only",
        "event_ledger_evidence_ref",
        "flight_recorder_evidence_ref",
        "memory_pack_ref",
        "memory_pack_hash",
        "scope_tag",
        "review_status",
        "cloud_safe",
        "classification",
        "projection_ref",
        "local_only_context",
        "hidden provider memory",
        "not replayable",
        "cloud_safe = false",
        "ArtifactStore/EventLedger authority",
        "review_status must be reviewed",
        "projection_ref",
        "memory_pack_refs exceeds bounded FEMS limit",
        "loom_refs exceeds bounded limit",
        "Flight Recorder/EventLedger",
        "internal_diagnostics",
        "Palmistry",
        "DEFERRED-with-reason",
        "model_lane_context_bundle_persists_selection_state_and_replays",
        "model_lane_context_bundle_missing_artifact_ref_fails_closed",
        "model_lane_context_bundle_crdt_state_vector_and_loom_refs_are_replayable",
        "model_lane_context_bundle_consume_preserves_exact_scope_and_denies_foreign_or_mixed_sources",
        "model_lane_context_bundle_user_manual_entry_is_current",
        "prompt-only",
        "hidden-memory",
    ] {
        assert!(
            body.contains(required),
            "model-lane ContextBundle UserManual page must mention {required}"
        );
    }

    let tools: Value = fx
        .http
        .get(format!(
            "{}/usermanual/tools?origin=wp1_model_lane",
            fx.base
        ))
        .send()
        .await
        .expect("list model-lane manual tools")
        .json()
        .await
        .expect("tools json");
    let tool_ids: std::collections::BTreeSet<_> = tools["tools"]
        .as_array()
        .expect("tools array")
        .iter()
        .filter_map(|tool| tool["tool_id"].as_str())
        .collect();
    assert!(tool_ids.contains("model_lane_launch_tests"));
    assert!(tool_ids.contains("model_lane_launch_tests"));
    assert!(tool_ids.contains("worktree_model_lane_live_surreal_tests"));
    assert!(tool_ids.contains("worktree_model_lane_live_surreal_tests"));

    let handoff_tool = tools["tools"]
        .as_array()
        .expect("tools array")
        .iter()
        .find(|tool| tool["tool_id"] == "worktree_model_lane_live_surreal_tests")
        .expect("ContextBundle tool entry");
    assert_eq!(handoff_tool["status"], "wired");
    assert!(handoff_tool["description"]
        .as_str()
        .unwrap()
        .contains("model-to-model ContextBundle handoff persistence"));
    for required in [
        "EventLedger-backed ModelLaneContextBundleArtifactBindingRecord",
        "ARTIFACT_STORED payload stamping",
        "model_lane_context_bundle_artifacts authority rows",
        "artifact_manifest_ref/artifact_payload_ref/payload_json/artifact_binding_hash",
        "EventLedger-backed ModelLaneContextBundleArtifactBindingRecord and ModelLaneContextBundleHandoff rows",
        "downstream-only ModelLaneDownstreamContextBundle consumption",
        "ModelLaneStore::consume_context_bundle_for_downstream",
        "SwarmCoordinator::context_bundle_for_downstream_lane",
        "SwarmCoordinator::invoke_downstream_context_bundle adapter invocation",
        "to_kernel_context_bundle conversion",
        "ContextBundle V1 CTX-<hash> identity",
        "selected/rejected/unresolved/superseded selection states",
        "hsk.model_lane_context_bundle_artifact@1",
        "hsk.model_lane_context_bundle_handoff@1",
        "fail-closed missing source",
        "artifact_ref/artifact_sha256/content_hash mismatch",
        "ArtifactStore/EventLedger authority",
        "cloud-safe FEMS MemoryPack enforcement",
        "local_only_context cloud rejection",
        "review_status reviewed, operator_reviewed, or validator_reviewed",
        "hidden provider/session memory rejection including projection_ref and normalized hidden-memory URI checks",
        "memory_pack_refs exceeds bounded FEMS limit",
        "CRDT state_vector/base_snapshot_ref/update_bytes_ref validation",
        "Yjs-compatible format yjs_update_v1 only",
        "Loom event_ledger_evidence_ref and flight_recorder_evidence_ref replay",
        "loom_refs exceeds bounded limit",
        "duplicate idempotency returning the original context_bundle_hash",
        "exact five-field resource scope retained on ContextBundle and derived artifact refs",
        "SQL plus post-decode default-deny across owner/Principal/authenticated session/AccessSpace/workspace switches",
    ] {
        assert!(
            handoff_tool["expected_output"]
                .as_str()
                .unwrap()
                .contains(required),
            "ContextBundle tool expected_output must mention {required}"
        );
    }
    let schema_fields: std::collections::BTreeSet<_> = handoff_tool["schema_fields"]
        .as_array()
        .expect("schema fields")
        .iter()
        .filter_map(|value| value.as_str())
        .collect();
    for required in [
        "ModelLaneContextBundleArtifactBindingRecord",
        "NewModelLaneContextBundleArtifactBinding",
        "ModelLaneContextBundleHandoffRecord",
        "NewModelLaneContextBundleHandoff",
        "ModelLaneDownstreamContextBundle",
        "ModelLaneCrdtHandoffMetadata",
        "ModelLaneLoomHandoffRef",
        "ModelLaneMemoryPackHandoffRef",
        "hsk.model_lane_context_bundle_artifact@1",
        "hsk.model_lane_context_bundle_handoff@1",
        "model_lane_context_bundle_artifacts",
        "context_bundle_id",
        "context_bundle_hash",
        "artifact_binding_hash",
        "artifact_manifest_ref",
        "artifact_payload_ref",
        "payload_json",
        "downstream_lane_id",
        "SwarmCoordinator::invoke_downstream_context_bundle",
        "ModelAdapterRequest",
        "source_message_id",
        "artifact_ref",
        "artifact_sha256",
        "content_hash",
        "work_packet_id",
        "micro_task_id",
        "task_board_id",
        "owner_account_id",
        "actor_principal_id",
        "authenticated_session_id",
        "access_space_id",
        "to_kernel_context_bundle",
        "CTX-<hash>",
        "selected",
        "rejected",
        "unresolved",
        "superseded",
        "update_bytes_ref",
        "update_sha256",
        "state_vector",
        "base_snapshot_ref",
        "materialized_projection_hash",
        "replay_metadata",
        "replay_order_key",
        "dependency_update_ids",
        "schema_version",
        "yjs_update_v1",
        "validation_runner_ref",
        "authority_effect",
        "event_ledger_evidence_ref",
        "flight_recorder_evidence_ref",
        "memory_pack_ref",
        "memory_pack_hash",
        "scope_tag",
        "review_status",
        "cloud_safe",
        "classification",
        "projection_ref",
        "Flight Recorder",
        "EventLedger",
        "internal_diagnostics",
        "Palmistry",
    ] {
        assert!(
            schema_fields.contains(required),
            "ContextBundle tool schema_fields must include {required}"
        );
    }
    let common_errors = handoff_tool["common_errors"]
        .as_array()
        .expect("common errors")
        .iter()
        .filter_map(|value| value.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(common_errors.contains("artifact binding must exist"));
    assert!(common_errors.contains("artifact_payload_ref must match artifact_ref"));
    assert!(common_errors.contains("payload_json sha256 must match content_hash"));
    assert!(common_errors.contains("source_message_id is not replayable"));
    assert!(common_errors.contains("handoff.artifact_ref must match source.payload_ref"));
    assert!(common_errors.contains("handoff.artifact_sha256 must match source.payload_sha256"));
    assert!(common_errors.contains("ArtifactStore/EventLedger authority"));
    assert!(common_errors.contains("downstream_lane_id is required"));
    assert!(common_errors.contains("work_packet_id is required"));
    assert!(common_errors.contains("micro_task_id is required"));
    assert!(common_errors.contains("task_board_id is required"));
    assert!(common_errors.contains("cloud_safe"));
    assert!(common_errors.contains("local_only_context"));
    assert!(common_errors.contains("hidden provider/session memory"));
    assert!(common_errors.contains("projection_ref"));
    assert!(common_errors.contains("review_status"));
    assert!(common_errors.contains("memory_pack_refs exceeds bounded FEMS limit"));
    assert!(common_errors.contains("crdt_payload.update_bytes_ref"));
    assert!(common_errors.contains("Yjs-compatible format yjs_update_v1"));
    assert!(common_errors.contains("advisory_only"));
    assert!(common_errors.contains("loom_refs exceeds bounded limit"));
    assert!(common_errors.contains("missing or mismatched exact resource scope is default-denied"));
    let recovery_steps = handoff_tool["recovery_steps"]
        .as_array()
        .expect("recovery steps")
        .iter()
        .filter_map(|value| value.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(recovery_steps.contains("ModelLaneStore::record_context_bundle_artifact_binding"));
    assert!(recovery_steps.contains("model_lane_context_bundle_artifacts.payload_json"));
    assert!(recovery_steps.contains("ModelLaneStore::replay_context_bundle_handoffs"));
    assert!(recovery_steps.contains("ModelLaneStore::consume_context_bundle_for_downstream"));
    assert!(recovery_steps.contains("SwarmCoordinator::context_bundle_for_downstream_lane"));
    assert!(recovery_steps.contains("SwarmCoordinator::invoke_downstream_context_bundle"));
    assert!(recovery_steps.contains("ModelAdapterRequest.context_bundle"));
    assert!(recovery_steps.contains("ModelLaneDownstreamContextBundle"));
    assert!(recovery_steps.contains("to_kernel_context_bundle"));
    assert!(recovery_steps.contains("CTX-<hash>"));
    assert!(recovery_steps.contains("kernel_event_ledger"));
    assert!(recovery_steps.contains("source ModelLaneMessage first"));
    assert!(recovery_steps.contains(
        "original server-derived owner/Principal/authenticated session/AccessSpace/workspace context"
    ));
    assert!(recovery_steps.contains("artifact_ref/artifact_sha256/content_hash"));
    assert!(recovery_steps.contains("cloud_safe = true"));
    assert!(recovery_steps.contains("classification other than local_only_context"));
    assert!(recovery_steps.contains("update_bytes_ref, state_vector, and base_snapshot_ref"));
    assert!(recovery_steps.contains("EventLedger and Flight Recorder evidence refs"));
    assert!(recovery_steps.contains("direct Flight Recorder event emission"));
    assert!(recovery_steps.contains(
        "internal_diagnostics is WIRED through the native producer and Problems projection"
    ));
    assert!(recovery_steps.contains(
        "Palmistry is WIRED as a local watcher: the app starts it and it keeps freeze and crash records on this computer, and Handshake imports the signed reports of freezes and crashes while its watcher is connected"
    ));
}

/// Reads one UserManual page over HTTP and requires every term in the answer.
async fn manual_page_with_terms(fx: &ApiFixture<'_>, slug: &str, required: &[&str]) -> Value {
    let response = fx
        .http
        .get(format!("{}/usermanual/pages/{slug}", fx.base))
        .send()
        .await
        .expect("read UserManual page");
    assert_eq!(response.status(), 200, "UserManual page {slug}");
    let page: Value = response.json().await.expect("manual page json");
    let body = page.to_string();
    for term in required {
        assert!(
            body.contains(term),
            "UserManual page {slug} must mention {term}"
        );
    }
    page
}

/// Requires the terms in each named field of one wired `wp1_model_lane` tool entry.
/// `schema_fields` lists names, so a term must equal one of them; elsewhere it may be part of a text.
async fn assert_manual_tool_terms(
    fx: &ApiFixture<'_>,
    tool_id: &str,
    required: &[(&str, &[&str])],
) {
    let tools: Value = fx
        .http
        .get(format!(
            "{}/usermanual/tools?origin=wp1_model_lane",
            fx.base
        ))
        .send()
        .await
        .expect("list model-lane manual tools")
        .json()
        .await
        .expect("tools json");
    let tool = tools["tools"]
        .as_array()
        .expect("tools array")
        .iter()
        .find(|tool| tool["tool_id"] == tool_id)
        .unwrap_or_else(|| panic!("UserManual must list tool {tool_id}"));
    assert_eq!(tool["status"], "wired", "status of tool {tool_id}");
    for (field, terms) in required {
        let values: Vec<&str> = match &tool[*field] {
            Value::String(text) => vec![text.as_str()],
            Value::Array(items) => items.iter().filter_map(Value::as_str).collect(),
            other => panic!("tool {tool_id} field {field} is no text: {other}"),
        };
        for term in *terms {
            let found = if *field == "schema_fields" {
                values.contains(term)
            } else {
                values.iter().any(|value| value.contains(term))
            };
            assert!(found, "tool {tool_id} field {field} must mention {term}");
        }
    }
}

/// The launch page and the two tool entries behind it.
#[tokio::test]
async fn model_lane_launch_user_manual_entry_is_current() {
    with_manual_store(|backend| {
        Box::pin(model_lane_launch_user_manual_entry_is_current_proof(
            backend,
        ))
    })
    .await;
}

async fn model_lane_launch_user_manual_entry_is_current_proof(backend: &ManualTestBackend) {
    let fx = fixture(backend).await;
    let page = manual_page_with_terms(
        &fx,
        "model-lane-launch-adapters",
        &[
            "DexterityLaunchAdapterRegistry",
            "DexterityNormalizedLaunch",
            "SwarmCoordinator::spawn_session",
            "CloudLane/BYOK",
            "CliBridge",
            "SubagentManager",
            "ValidatorRunner",
            "BYOK cloud",
            "official CLI",
            "HandshakeNative attached-sandbox",
            "LiveCliSpawner::spawn",
            "HandshakeNativeSandboxAdapter::spawn_attached",
            "GuardedCliChild::terminate_and_collect",
            "ProcessOwnershipLedger START/STOP",
            "terminate/reap-before-STOP",
            "timeout, cancellation, or unwind",
            "durable STOP recording fails",
            "cleanup-pending",
            "human/operator",
            "direct endpoint",
            "app/src-tauri",
            "terminal-only",
            "unmanaged external model-server proof",
            "ModelLaneStore-backed coordinator",
            "SpawnRequest::with_dexterity_launch",
            "Tauri IPC (`kernel_swarm_spawn_session`)",
            "scheduled spin-up",
            "DexterityLaunchContract::attach_to_spawn_request",
            "core-generated Dexterity contract",
            "byok_cloud_provider",
            "model launch startup fails closed",
            "cancellation token boundary",
            "reclaim policy",
            "terminal status mapping",
            "startup_failure_code",
            "process_ownership_ref",
            "no_os_process_reason_ref",
            "unsupported tool capability",
            "owner_account_id",
            "actor_principal_id",
            "authenticated_session_id",
            "access_space_id",
            "workspace_id",
            "SwarmCoordinator::revoke_cloud_consent_receipt",
            "Cancelled/CX-MM-007",
            "context switched in any one scope dimension observes absence",
            "original exact owner retains scoped audit and recovery access",
            "SwarmCoordinator::retry_pending_session_cleanups",
            "retries the original terminal intent",
            "without double teardown",
            "Flight Recorder/EventLedger",
            "model_lane_launch_all_lane_kinds_carry_owner_and_exact_scope",
            "model_lane_cloud_launch_is_no_egress_and_fail_closed_without_authority",
            "model_lane_launch_revocation_and_context_switch_fail_closed_on_a_live_launch",
            "model_lane_launch_rejects_direct_endpoint_frontend_tauri_and_terminal_bypass",
            "dexterity_launch_records_real_swarm_spawn_session_runtime_path",
            "explicit_failed_terminate_leaves_start_open_without_stop",
            "failed_termination_with_never_eof_pipe_returns_within_cleanup_deadline",
            "continuous_output_cannot_starve_live_timeout_polling",
            "continuous_output_cannot_starve_live_cancellation_polling",
            "same-lane-id mutable projection collision",
            "docs/model-manual",
            "app/MODEL_MANUAL.md",
            "npm/JavaScript proof",
            "reference-only and never launch authority",
            "cleanup owner's observable progress",
            "coordinator-owned task",
            "restart_generation",
            "generation-scoped",
            "No-OS caller receipts are minted from a live",
            "not offline bearer tokens",
            "terminal-failure://dexterity/<lane_id>",
        ],
    )
    .await;
    assert_internal_diagnostics_and_palmistry_wired(&page.to_string());
    assert_manual_tool_terms(
        &fx,
        "model_lane_launch_tests",
        &[
            (
                "description",
                &[
                    "runtime-owned launch paths",
                ],
            ),
            (
                "expected_output",
                &[
                    "launches for every lane kind with owner and exact five-field scope",
                    "cloud launch refused with no egress when authority is missing",
                    "live-launch revocation and context-switch behavior",
                    "scoped revoke denied without Workspace Update authority",
                    "direct endpoint/frontend/Tauri/terminal bypass rejection",
                ],
            ),
            (
                "schema_fields",
                &[
                    "DexterityLaunchAdapterRegistry",
                    "DexterityNormalizedLaunch",
                    "SwarmCoordinator::spawn_session",
                    "cancellation_ref",
                    "reclaim_policy_ref",
                    "terminal_status_mapping_ref",
                    "process_ownership_ref",
                    "no_os_process_reason_ref",
                    "event_ledger_stream_id",
                    "DexterityNoOsLaunchCaller",
                    "model_lane_terminal",
                ],
            ),
            (
                "common_errors",
                &[
                    "direct endpoint launch bypass",
                    "without SpawnRequest::with_dexterity_launch",
                    "Ready transition before ModelLane persistence commit",
                    "terminal state write failure before runtime teardown",
                    "stale no-OS caller receipt after authority session removal",
                ],
            ),
            (
                "recovery_steps",
                &[
                    "authorize from a live Ready/Generating authority session",
                    "live handle still exists",
                    "terminal writes serialize by lane_id",
                    "internal_diagnostics is WIRED through the native producer and Problems projection",
                    "Palmistry is WIRED as a local watcher: the app starts it and it keeps freeze and crash records on this computer, and Handshake imports the signed reports of freezes and crashes while its watcher is connected",
                ],
            ),
        ],
    )
    .await;
    assert_manual_tool_terms(
        &fx,
        "official_cli_attached_lifecycle_tests",
        &[
            (
                "expected_output",
                &[
                    "LiveCliSpawner::spawn",
                    "HandshakeNativeSandboxAdapter::spawn_attached",
                    "success, failure, timeout, cancellation, and unwind",
                    "GuardedCliChild::terminate_and_collect",
                    "STOP is recorded only after termination and reap succeed",
                    "unreaped termination leaves the durable START open with no fabricated STOP",
                ],
            ),
            (
                "schema_fields",
                &[
                    "LiveCliSpawner::spawn",
                    "GuardedCliChild::terminate_and_collect",
                    "ProcessOwnershipLedger START",
                    "ProcessOwnershipLedger STOP",
                ],
            ),
            (
                "common_errors",
                &[
                    "outside the HandshakeNative attached-sandbox",
                    "termination or reap fails",
                    "STOP is fabricated",
                ],
            ),
            (
                "recovery_steps",
                &[
                    "preserve it as cleanup-pending evidence",
                    "do not synthesize STOP",
                ],
            ),
        ],
    )
    .await;
}

/// The cloud consent page, the policy tool entry and the scope privacy entry.
#[tokio::test]
async fn cloud_model_lane_policy_user_manual_entry_is_current() {
    with_manual_store(|backend| {
        Box::pin(cloud_model_lane_policy_user_manual_entry_is_current_proof(
            backend,
        ))
    })
    .await;
}

async fn cloud_model_lane_policy_user_manual_entry_is_current_proof(backend: &ManualTestBackend) {
    let fx = fixture(backend).await;
    let page = manual_page_with_terms(
        &fx,
        "model-lane-cloud-projection-consent",
        &[
            "ModelLaneCloudProjectionPlanRecord",
            "NewModelLaneCloudProjectionPlan",
            "ModelLaneCloudConsentReceiptRecord",
            "NewModelLaneCloudConsentReceipt",
            "ModelLaneStore::record_cloud_projection_plan",
            "ModelLaneStore::record_cloud_consent_receipt",
            "ModelLaneStore::replay_cloud_consent_authority",
            "ModelLaneStore::preflight_cloud_spawn_request",
            "SwarmCoordinator::revoke_cloud_consent_receipt",
            "SwarmCoordinator::spawn_session",
            "factory.create",
            "hsk.model_lane_cloud_projection_plan@2",
            "hsk.model_lane_cloud_consent_receipt@2",
            "hsk.model_lane_cloud_consent_denial@1",
            "model_lane_cloud_authority",
            "model_lane_cloud_event_ledger",
            "model_lane_cloud_consent_denial",
            "model_lane_terminal",
            "CX-MM-007",
            "consent_status",
            "provider_call_attempted = false",
            "partial_authority_state_created",
            "/operator-chat/cloud/single-run/grant-launch",
            "/operator-chat/cloud/single-run/revoke",
            "checks for `single_lane` cover",
            "Checks for `single_run` cover",
            "target_bindings",
            "reject top-level lane identity fields",
            "projection_plan_hash",
            "model_session_id",
            "provider_kind",
            "requested_model_id",
            "scope_hash",
            "retention",
            "fan-out",
            "Direct Flight Recorder event emission",
            "FR-EVT-CLOUD",
            "DEFERRED-with-reason",
            "cloud_projection_and_consent_receipts_persist_and_replay",
            "cloud_lane_rejects_missing_expired_mismatched_revoked_and_unscoped_consent_before_provider_call",
            "cloud_consent_revocation_and_context_switch_cancel_covered_lanes_with_eventledger_evidence",
            "cloud_http_launch_enforces_cross_account_and_delegated_audience_scope",
            "generic `/operator-chat/launch` cloud handlers require the scoped product router",
            "record_prepared_launch",
            "reject every cloud write without complete exact scope",
            "cannot create a runtime lane or launch EventLedger side effect",
            "denial payload and its idempotency basis carry",
            "prompt-only",
            "synthetic refs",
            "frontend/Tauri launch authority",
            "model_lane_cloud_consent_scope_surreal_tests",
        ],
    )
    .await;
    assert_internal_diagnostics_and_palmistry_wired(&page.to_string());
    assert_manual_tool_terms(
        &fx,
        "cloud_model_lane_policy_surreal_tests",
        &[
            (
                "description",
                &[
                    "ProjectionPlan/ConsentReceipt persistence",
                ],
            ),
            (
                "expected_output",
                &[
                    "EventLedger-backed ModelLaneCloudProjectionPlanRecord and ModelLaneCloudConsentReceiptRecord rows",
                    "model_lane_cloud_authority and model_lane_cloud_event_ledger",
                    "ModelLaneStore::replay_cloud_consent_authority",
                    "missing/expired/mismatched/revoked consent rejected with CX-MM-007 before provider call",
                    "revocation cancels durable covered lanes with failstate_code CX-MM-007",
                ],
            ),
            (
                "schema_fields",
                &[
                    "NewModelLaneCloudProjectionPlan",
                    "ModelLaneCloudProjectionPlanRecord",
                    "NewModelLaneCloudConsentReceipt",
                    "ModelLaneCloudConsentReceiptRecord",
                    "ModelLaneCloudConsentAuthorityReplay",
                    "ModelLaneStore::record_cloud_projection_plan",
                    "ModelLaneStore::record_cloud_consent_receipt",
                    "ModelLaneStore::preflight_cloud_spawn_request",
                    "SwarmCoordinator::revoke_cloud_consent_receipt",
                    "hsk.model_lane_cloud_projection_plan@2",
                    "hsk.model_lane_cloud_consent_receipt@2",
                    "hsk.model_lane_cloud_consent_denial@1",
                    "model_lane_cloud_authority",
                    "model_lane_cloud_event_ledger",
                    "model_lane_cloud_consent_denial",
                    "CX-MM-007",
                    "consent_status",
                    "provider_call_attempted",
                    "projection_plan_hash",
                    "scope_hash",
                    "retention_policy",
                    "export_posture",
                    "fan_out_targets",
                    "redaction_policy_ref",
                    "user_manual_behavior_ref",
                ],
            ),
            (
                "common_errors",
                &[
                    "ProjectionPlan is not durable",
                    "ConsentReceipt is not durable",
                    "validity window is not current",
                    "ConsentReceipt is revoked",
                    "scope, retention, export, and fan-out",
                    "cloud lane launch denied before provider call",
                    "PromotionGate resolution",
                    "hidden provider/session memory",
                    "idempotency conflict",
                ],
            ),
            (
                "recovery_steps",
                &[
                    "model_lane_cloud_event_ledger",
                    "For single_lane verify projection_plan_hash/run_id/lane_id/model_session_id/provider_kind/requested_model_id/scope_hash/retention/export/fan_out_targets",
                    "for single_run verify projection_plan_hash/run_id/scope_hash/target_bindings/retention/export/fan_out_targets",
                    "exactly one target binding equals the lane",
                    "provider_call_attempted = false",
                    "failstate_code CX-MM-007",
                    "ModelLaneAuthority::Advisory",
                    "PromotionGate decision",
                    "direct Flight Recorder event emission is DEFERRED-with-reason",
                    "internal_diagnostics is WIRED through the native producer and Problems projection",
                    "Palmistry is WIRED as a local watcher: the app starts it and it keeps freeze and crash records on this computer, and Handshake imports the signed reports of freezes and crashes while its watcher is connected",
                ],
            ),
        ],
    )
    .await;
    assert_manual_tool_terms(
        &fx,
        "model_lane_cloud_consent_scope_surreal_tests",
        &[
            (
                "cli_flag",
                &["two_accounts_cannot_read_or_reuse_each_others_cloud_consent_authority"],
            ),
            (
                "expected_output",
                &[
                    "the second account's replay of the same run shows no rows",
                    "refused with CX-MM-007",
                ],
            ),
            (
                "schema_fields",
                &[
                    "owner_account_id",
                    "actor_principal_id",
                    "authenticated_session_id",
                    "access_space_id",
                    "workspace_id",
                    "AccountBoundAuthority",
                ],
            ),
            (
                "common_errors",
                &[
                    "RESOURCE_SCOPE_REQUIRED",
                    "RESOURCE_SCOPE_MISMATCH",
                    "CX-MM-007",
                ],
            ),
            (
                "recovery_steps",
                &[
                    "never copy scope fields from a client payload or foreign row",
                    "Missing or mismatched exact-scope boundary requests",
                    "five-dimension-attributed",
                ],
            ),
        ],
    )
    .await;
}

/// The recovery page and its tool entry.
#[tokio::test]
async fn model_lane_recovery_user_manual_entry_is_current() {
    with_manual_store(|backend| {
        Box::pin(model_lane_recovery_user_manual_entry_is_current_proof(
            backend,
        ))
    })
    .await;
}

async fn model_lane_recovery_user_manual_entry_is_current_proof(backend: &ManualTestBackend) {
    let fx = fixture(backend).await;
    let page = manual_page_with_terms(
        &fx,
        "model-lane-recovery",
        &[
            "ModelLaneStore::recover_run_after_restart",
            "hsk.model_lane_recovery_checkpoint@1",
            "hsk.model_lane_recovery_event@1",
            "hsk.model_lane_lease@1",
            "hsk.model_lane_diagnostic_tier@1",
            "hsk.model_lane_mt_runtime_status@1",
            "model_lane_recovery_checkpoints",
            "model_lane_recovery_events",
            "model_lane_leases",
            "model_lane_diagnostic_tier_statuses",
            "model_lane_mt_runtime_statuses",
            "model_lane_context_bundle_artifacts",
            "kernel_event_ledger",
            "last_event_ledger_seq",
            "last_message_id",
            "idempotency_scope",
            "recovery_state",
            "ArtifactStore",
            "CRDT",
            "cloud_consent_denials",
            "expired active lease orphans",
            "orphan_detected",
            "current lease authority",
            "post-checkpoint lease",
            "CX-MM-006",
            "CX-MM-009",
            "Flight Recorder/EventLedger evidence alone must fail",
            "DEFERRED-with-reason",
            "five-dimensional resource scope",
            "RESOURCE_SCOPE_AUTHORITY_UNAVAILABLE",
            "stale successor session",
            "recovery_replays_checkpoint_events_leases_diagnostics_and_mt_status_after_restart",
            "recovery_bounds_returned_replay_but_reconciles_current_leases_and_forward_messages",
            "recovery_rejects_checkpoint_projection_and_receipt_corruption_at_boot_and_direct_read",
            "recovery_rejects_cross_stream_checkpoint_and_event_sequence_gap_without_mutation",
            "recovery_diagnostic_posture_rejects_missing_and_fr_only_but_preserves_reason_states",
            "recovery_rejects_missing_open_payload_and_late_repair_at_the_original_checkpoint",
            "recovery_rejects_stale_crdt_admission_and_in_bound_recovery_event",
            "recovery_checkpoint_rejects_stale_true_head_and_event_idempotency_conflict_without_mutation",
            "recovery_children_and_ledger_receipts_preserve_all_five_scope_fields_and_navigation",
            "recovery_denies_each_scope_mismatch_stale_revoked_and_incomplete_context",
        ],
    )
    .await;
    assert_internal_diagnostics_and_palmistry_wired(&page.to_string());
    assert_manual_tool_terms(
        &fx,
        "worktree_model_lane_live_surreal_tests",
        &[
            (
                "description",
                &[
                    "checkpoint/EventLedger recovery",
                ],
            ),
            (
                "expected_output",
                &[
                    "EventLedger-backed ModelLaneRecoveryCheckpointRecord",
                    "ModelLaneRecoveryEventRecord",
                    "ModelLaneLeaseRecord",
                    "ModelLaneDiagnosticTierStatusRecord",
                    "ModelLaneMtRuntimeStatusRecord",
                    "checkpoint-bounded replay through ModelLaneStore::recover_run_after_restart",
                    "model_lane_context_bundle_artifacts plus kernel_event_ledger",
                    "CRDT base/state-vector validation",
                    "active versus expired lease classification",
                    "current lease authority",
                    "post-checkpoint lease",
                    "orphan_detected",
                    "divergent idempotency rejected",
                    "CX-MM-006 and CX-MM-009 failure paths",
                    "Flight Recorder-only HBR-INT-009 evidence rejected",
                ],
            ),
            (
                "schema_fields",
                &[
                    "NewModelLaneRecoveryCheckpoint",
                    "ModelLaneRecoveryCheckpointRecord",
                    "NewModelLaneRecoveryEvent",
                    "ModelLaneRecoveryEventRecord",
                    "NewModelLaneLease",
                    "ModelLaneLeaseRecord",
                    "NewModelLaneDiagnosticTierStatus",
                    "ModelLaneDiagnosticTierStatusRecord",
                    "NewModelLaneMtRuntimeStatus",
                    "ModelLaneMtRuntimeStatusRecord",
                    "ModelLaneStore::recover_run_after_restart",
                    "hsk.model_lane_recovery_checkpoint@1",
                    "hsk.model_lane_recovery_event@1",
                    "hsk.model_lane_lease@1",
                    "hsk.model_lane_diagnostic_tier@1",
                    "hsk.model_lane_mt_runtime_status@1",
                    "model_lane_recovery_checkpoints",
                    "model_lane_recovery_events",
                    "model_lane_leases",
                    "model_lane_diagnostic_tier_statuses",
                    "model_lane_mt_runtime_statuses",
                    "model_lane_context_bundle_artifacts",
                    "CX-MM-006",
                    "CX-MM-009",
                ],
            ),
            (
                "common_errors",
                &[
                    "missing_payload_authority",
                    "event_ledger_sequence_gap",
                    "stale_crdt_base",
                    "orphaned_subagent",
                    "idempotency conflict",
                    "FlightRecorder-only",
                ],
            ),
            (
                "recovery_steps",
                &[
                    "checkpoint high-watermark",
                    "recovery_events replay_order_seq",
                    "CX-MM-006",
                    "lease_expires_at_utc",
                    "CX-MM-009",
                    "internal_diagnostics is WIRED through the native producer and Problems projection",
                    "Palmistry is WIRED as a local watcher: the app starts it and it keeps freeze and crash records on this computer, and Handshake imports the signed reports of freezes and crashes while its watcher is connected",
                ],
            ),
        ],
    )
    .await;
}

/// The diagnostics page and its tool entry.
#[tokio::test]
async fn model_lane_diagnostics_user_manual_entry_is_current() {
    with_manual_store(|backend| {
        Box::pin(model_lane_diagnostics_user_manual_entry_is_current_proof(
            backend,
        ))
    })
    .await;
}

async fn model_lane_diagnostics_user_manual_entry_is_current_proof(backend: &ManualTestBackend) {
    let fx = fixture(backend).await;
    let page = manual_page_with_terms(
        &fx,
        "model-lane-diagnostics",
        &[
            "Dexterity Lane Diagnostics",
            "native_swarm_lane_diagnostics",
            "ModelLaneStore::diagnostics_projection",
            "ModelLaneStore::latest_diagnostics_projection",
            "GET /swarm/model-lanes/diagnostics/latest",
            "GET /swarm/model-lanes/diagnostics/{run_id}",
            "settings.feature.open.swarm-lane-diagnostics",
            "settings.feature.open.problems",
            "swarm-lane-diagnostics.surface",
            "swarm-lane-diagnostics.filter.run",
            "swarm-lane-diagnostics.filter.lane",
            "swarm-lane-diagnostics.filter.message",
            "swarm-lane-diagnostics.action.refresh",
            "swarm-lane-diagnostics.error",
            "payload and promotion drilldowns",
            "EventLedger event IDs",
            "flight_recorder_correlation_id",
            "EventLedger-backed alias",
            "FlightRecorder correlation",
            "trace/span/link IDs",
            "CRDT",
            "Locus/Loom/FEMS refs",
            "ContextBundle",
            "memory pack refs",
            "ArtifactStore refs",
            "HBR-INT-009",
            "flight_recorder",
            "palmistry",
            "DEFERRED-with-reason",
            "Argus",
            "never from chat history",
            "Tauri/WebView authority",
            "React state",
            "diagnostics_require_complete_hbr_posture_and_project_canonical_receipts",
            "diagnostics_route_requires_persisted_session_capability_and_workspace_grant",
            "swarm_lane_diagnostics_argus_lists_filters_and_drills_down",
            "swarm_lane_diagnostics_argus_rejects_missing_author_id_and_count_mismatch",
        ],
    )
    .await;
    assert_internal_diagnostics_and_palmistry_wired(&page.to_string());
    assert_manual_tool_terms(
        &fx,
        "swarm_lane_diagnostics_runtime_proof",
        &[
            (
                "description",
                &[
                    "native pane",
                    "module-tab and Settings paths",
                ],
            ),
            (
                "expected_output",
                &[
                    "native_swarm_lane_diagnostics projection",
                    "GET /swarm/model-lanes/diagnostics/latest",
                    "GET /swarm/model-lanes/diagnostics/{run_id}",
                    "swarm-lane-diagnostics.surface",
                    "payload and promotion drilldowns",
                    "metadata-safe denial posture",
                    "linked to EventLedger, FlightRecorder, trace/span/link, CRDT, Locus/Loom/FEMS",
                    "HBR-INT-009 tier",
                    "MT runtime status refs",
                ],
            ),
            (
                "schema_fields",
                &[
                    "ModelLaneDiagnosticsProjection",
                    "SwarmLaneDiagnosticsProjection",
                    "SwarmLaneDiagnosticsPaneFactory",
                    "SwarmLaneDiagnosticsClient",
                    "ModelLaneStore::diagnostics_projection",
                    "ModelLaneStore::latest_diagnostics_projection",
                    "native_swarm_lane_diagnostics",
                    "swarm-lane-diagnostics.surface",
                    "swarm-lane-diagnostics.filter.run",
                    "swarm-lane-diagnostics.filter.lane",
                    "swarm-lane-diagnostics.filter.message",
                    "kernel_event_ledger",
                    "model_lane_diagnostic_tier_statuses",
                    "model_lane_mt_runtime_statuses",
                    "FlightRecorder",
                    "internal_diagnostics",
                    "Palmistry",
                    "Locus",
                    "Loom",
                    "FEMS",
                ],
            ),
            (
                "common_errors",
                &[
                    "projection_contract_mismatch",
                    "lane_message_count_mismatch",
                    "missing_stable_author_id",
                    "missing_payload_ref",
                    "missing_eventledger_evidence",
                    "missing_flightrecorder_correlation",
                    "missing_hbr_int_009_tier",
                    "schema_id_mismatch",
                    "missing_hbr_tier_state",
                    "missing_deferred_follow_up_ref",
                ],
            ),
            (
                "recovery_steps",
                &[
                    "swarm-lane-diagnostics.error",
                    "ModelLaneStore::replay_run",
                    "Argus inspection",
                    "EventLedger or FlightRecorder refs",
                    "diagnostics_require_complete_hbr_posture_and_project_canonical_receipts",
                    "explicitly rejects FlightRecorder-only posture",
                    "internal_diagnostics is WIRED through the native producer and Problems projection",
                    "Palmistry is WIRED as a local watcher: the app starts it and it keeps freeze and crash records on this computer, and Handshake imports the signed reports of freezes and crashes while its watcher is connected",
                ],
            ),
        ],
    )
    .await;
}

/// The page of the mixed-lane validation harness and its tool entry, with every proof that they name.
#[tokio::test]
async fn model_lane_validation_harness_user_manual_entry_is_current() {
    with_manual_store(|backend| {
        Box::pin(model_lane_validation_harness_user_manual_entry_is_current_proof(backend))
    })
    .await;
}

async fn model_lane_validation_harness_user_manual_entry_is_current_proof(
    backend: &ManualTestBackend,
) {
    let fx = fixture(backend).await;
    let page = manual_page_with_terms(
        &fx,
        "model-lane-validation-harness",
        &[
            "Dexterity Mixed-Lane Validation Harness",
            "mixed local/cloud/subagent ModelLaneRun",
            "native_swarm_lane_diagnostics",
            "hsk.user_manual_behavior_coverage@1",
            "model_lane_behavior_coverage_matrix",
            "verify_model_lane_behavior_coverage",
            "FlightRecorder-only",
            "Ordinary generated routing text is an advisory Proposal",
            "remain null for all six routing policies",
            "canonical embedded SurrealDB Yjs bytes",
            "post-update state vector",
            "inventing a `crdt-*://` URI",
            "SwarmCoordinator::launch_operator_subagent_model_lane",
            "restart_generation",
            "row7_mixed_cloud_local_run_persists_both_lanes_with_cloud_only_authority",
            "row7_local_only_run_persists_and_replays_without_cloud_authority",
            "row7_parallel_debate_disagreement_is_adjudicated_and_recorded",
            "initial_creation_retry_extra_event_and_restart_share_one_event_authority",
            "stale_cas_event_set_conflict_and_stale_fence_cannot_mutate_cancellation",
            "operator_chat_surreal_cancellation_failure_retry_and_cleanup_recovery",
            "operator_chat_surreal_terminal_commit_failure_retry_releases_session",
            "operator_chat_surreal_terminal_retry_after_login_revocation_is_refused",
            "operator_chat_surreal_route_local_cloud_cli_subagent_end_to_end",
            "mixed_model_lane_run_is_inspectable_through_argus",
            "mixed_model_lane_behaviors_have_manual_coverage",
            "--target-dir ..\\\\Handshake_Artifacts\\\\handshake-cargo-target",
        ],
    )
    .await;
    assert_internal_diagnostics_and_palmistry_wired(&page.to_string());
    assert_manual_tool_terms(
        &fx,
        "worktree_model_lane_live_surreal_tests",
        &[
            ("description", &["mixed local/cloud/subagent ModelLaneRun"]),
            (
                "expected_input",
                &[
                    "ProjectionPlan/ConsentReceipt",
                    "CRDT",
                    "recovery checkpoints",
                    "native AccessKit Argus harness",
                ],
            ),
            (
                "expected_output",
                &[
                    "only the cloud lane carries cloud authority",
                    "adjudicated parallel-debate disagreement",
                    "denies stale, revoked, mixed, and incomplete rows without mutation",
                    "one event authority with stale CAS and stale fence refusal",
                    "bounded cleanup receipts",
                    "Rust coverage matrix/contract entries",
                    "FlightRecorder/internal_diagnostics/Palmistry",
                ],
            ),
            (
                "schema_fields",
                &[
                    "hsk.user_manual_behavior_coverage@1",
                    "ModelLaneStore::replay_run",
                    "ModelLaneStore::recover_run_after_restart",
                    "ModelLaneStore::diagnostics_projection",
                    "model_lane_behavior_coverage_matrix",
                    "verify_model_lane_behavior_coverage",
                    "native_swarm_lane_diagnostics",
                    "restart_generation",
                    "CRDT",
                    "Locus",
                    "Loom",
                    "FEMS",
                ],
            ),
            (
                "common_errors",
                &[
                    "direct_endpoint_bypass",
                    "missing_cloud_consent",
                    "missing_payload_authority",
                    "stale_crdt_base",
                    "replay_order_gap",
                    "argus_count_mismatch",
                    "missing_manual_coverage",
                    "FlightRecorder-only",
                    "model_lane_restart_generation_conflict",
                    "orphaned_session_teardown",
                ],
            ),
            (
                "recovery_steps",
                &[
                    "row7_mixed_cloud_local_run_persists_both_lanes_with_cloud_only_authority",
                    "row7_local_only_run_persists_and_replays_without_cloud_authority",
                    "row7_parallel_debate_disagreement_is_adjudicated_and_recorded",
                    "initial_creation_retry_extra_event_and_restart_share_one_event_authority",
                    "stale_cas_event_set_conflict_and_stale_fence_cannot_mutate_cancellation",
                    "operator_chat_surreal_cancellation_failure_retry_and_cleanup_recovery",
                    "operator_chat_surreal_terminal_commit_failure_retry_releases_session",
                    "operator_chat_surreal_terminal_retry_after_login_revocation_is_refused",
                    "operator_chat_surreal_route_local_cloud_cli_subagent_end_to_end",
                    "mixed_model_lane_run_is_inspectable_through_argus",
                    "mixed_model_lane_behaviors_have_manual_coverage",
                    "ModelLaneStore::replay_run",
                    "ModelLaneStore::recover_run_after_restart",
                    "not with claim.attempt",
                    "generation-scoped model_lane/model_lane_terminal",
                    "Repair missing payloads",
                    "Reject stale CRDT bases",
                    "Repair UserManual gaps",
                    "--target-dir ..\\Handshake_Artifacts\\handshake-cargo-target",
                ],
            ),
        ],
    )
    .await;
}

/// The page of the microVM worktree lane, without the statements that were true before it was wired.
#[tokio::test]
async fn microvm_worktree_model_lane_user_manual_entry_is_current() {
    with_manual_store(|backend| {
        Box::pin(microvm_worktree_model_lane_user_manual_entry_is_current_proof(backend))
    })
    .await;
}

async fn microvm_worktree_model_lane_user_manual_entry_is_current_proof(
    backend: &ManualTestBackend,
) {
    let fx = fixture(backend).await;
    let page = manual_page_with_terms(
        &fx,
        "microvm-sandbox-kvm",
        &[
            "ModelLaneStore",
            "SwarmCoordinator",
            "ProductionModelSessionFactory",
            "WorktreeVmRegistry",
            "CloudHypervisorAdapter",
            "build_production_swarm_coordinator_with_sandbox_registry",
            "production_process_sandbox_registry_async",
            "ProcessReclaimRuntime",
            "routes_with_process_reclaim_runtime",
            "process_runtime.sandbox_registry()",
            "IsolationTier::Tier3Microvm",
            "with_warm_vm_execution()",
            "/worktree/AGENTS.md",
            "owner_account_id",
            "actor_principal_id",
            "authenticated_session_id",
            "access_space_id",
            "workspace_id",
            "worktree_id",
            "cross-account",
            "ProcessOwnershipLedger",
            "worktree_model_lane_live_surreal_tests",
            "mt023_real_worktree_model_lane_runs_inside_microvm",
            "--ignored",
            "fresh adapter",
            "WorktreeVmRegistry::teardown_worktree_vm",
            "Public `/operator-chat/launch`",
        ],
    )
    .await;
    assert_eq!(page["page"]["manual_version"], USER_MANUAL_VERSION);
    let body = page.to_string();
    for stale in [
        "NOT YET WIRED",
        "The proven run was driven directly against the VMM",
        "compiled-in default VMM and kernel paths are machine-local",
        "does not yet register that adapter",
        "full host-process restart is not proven",
    ] {
        assert!(
            !body.contains(stale),
            "microVM worktree-lane page must not retain the stale statement {stale}"
        );
    }
}

#[tokio::test]
async fn model_lane_navigation_user_manual_entries_are_current() {
    with_manual_store(|backend| {
        Box::pin(model_lane_navigation_user_manual_entries_are_current_proof(
            backend,
        ))
    })
    .await;
}

async fn model_lane_navigation_user_manual_entries_are_current_proof(backend: &ManualTestBackend) {
    let fx = fixture(backend).await;
    let response = fx
        .http
        .get(format!(
            "{}/usermanual/pages/model-lane-navigation",
            fx.base
        ))
        .send()
        .await
        .expect("read ModelLane navigation manual page");
    assert_eq!(response.status(), 200);
    let page: Value = response.json().await.expect("manual page json");
    let body = page.to_string();
    assert_internal_diagnostics_and_palmistry_wired(&body);

    let contract = page["sections"]
        .as_array()
        .expect("navigation manual sections")
        .iter()
        .find(|section| section["section_kind"] == "schema")
        .expect("navigation schema section");
    let schema = &contract["body_json"];
    assert_eq!(schema["schema_id"], "hsk.model_lane_navigation@2");
    assert_eq!(
        schema["input_schema_ref"],
        "hsk.model_lane_navigation_request@1"
    );
    assert_eq!(schema["output_schema_ref"], "hsk.model_lane_navigation@2");

    for required in [
        "Dexterity ModelLane Backend Navigation",
        "hsk.model_lane_navigation@1",
        "ModelLaneNavigationProjection",
        "ModelLaneStore::navigation_by_run",
        "ModelLaneStore::navigation_by_lane",
        "ModelLaneStore::navigation_by_message",
        "ModelLaneStore::navigation_by_artifact_or_context",
        "ModelLaneStore::navigation_by_trace",
        "ModelLaneStore::navigation_by_diagnostics",
        "ModelLaneStore::navigation_by_recovery",
        "ModelLaneStore::navigation_by_lookup",
        "GET /swarm/model-lanes/navigation/runs/{run_id}",
        "GET /swarm/model-lanes/navigation/lanes/{lane_id}",
        "GET /swarm/model-lanes/navigation/messages/{message_id}",
        "GET /swarm/model-lanes/navigation/artifacts",
        "GET /swarm/model-lanes/navigation/traces/{trace_id}",
        "GET /swarm/model-lanes/navigation/diagnostics/{run_id}",
        "GET /swarm/model-lanes/navigation/recovery/{run_id}",
        "GET /swarm/model-lanes/navigation/lookup",
        "model_session_id",
        "session_id",
        "wp_id",
        "mt_id",
        "task_board_id",
        "artifact_ref",
        "context_bundle_id",
        "Locus",
        "Loom",
        "FEMS",
        "MemoryPack",
        "EventLedger event IDs/sequences",
        "trace_id",
        "span_id",
        "error-code selectors",
        "embedded SurrealDB",
        "kernel_event_ledger",
        "Flight Recorder",
        "Palmistry",
        "model_lane_navigation_routes_return_run_lane_message_artifact_trace_and_recovery",
        "model_lane_navigation_routes_return_every_settled_observation",
        "model_lane_navigation_user_manual_registry_rows_match_runtime_routes",
        "model_lane_navigation_user_manual_entries_are_current",
    ] {
        assert!(
            body.contains(required),
            "model-lane navigation UserManual page must mention {required}"
        );
    }

    let registry_ids: std::collections::BTreeSet<_> = wp009_surface_registry()
        .iter()
        .filter(|surface| surface.group == SurfaceGroup::ModelLaneNavigation)
        .map(|surface| surface.surface_id)
        .collect();
    for required in [
        "model_lane.navigation.run",
        "model_lane.navigation.lane",
        "model_lane.navigation.message",
        "model_lane.navigation.artifact_context",
        "model_lane.navigation.trace_span",
        "model_lane.navigation.diagnostic_tier",
        "model_lane.navigation.recovery",
        "model_lane.navigation.lookup",
    ] {
        assert!(
            registry_ids.contains(required),
            "navigation registry must include {required}"
        );
    }

    let wp009_tools: Value = fx
        .http
        .get(format!(
            "{}/usermanual/tools?origin=wp009_surface&limit=500",
            fx.base
        ))
        .send()
        .await
        .expect("list wp009 tools")
        .json()
        .await
        .expect("tools json");
    let wp009_tool_ids: std::collections::BTreeSet<_> = wp009_tools["tools"]
        .as_array()
        .expect("tools array")
        .iter()
        .filter_map(|tool| tool["tool_id"].as_str())
        .collect();
    for required in registry_ids {
        assert!(
            wp009_tool_ids.contains(required),
            "wp009 tool entries must include navigation surface {required}"
        );
    }

    let tools: Value = fx
        .http
        .get(format!(
            "{}/usermanual/tools?origin=wp1_model_lane",
            fx.base
        ))
        .send()
        .await
        .expect("list model-lane manual tools")
        .json()
        .await
        .expect("tools json");
    let navigation_tool = tools["tools"]
        .as_array()
        .expect("tools array")
        .iter()
        .find(|tool| tool["tool_id"] == "model_lane_navigation_api_tests")
        .expect("model lane navigation tool entry");
    assert_eq!(navigation_tool["status"], "wired");
    for required in [
        "ModelLaneNavigationProjection",
        "ModelLaneNavigationLookup",
        "ModelLaneStore::navigation_by_lookup",
        "GET /swarm/model-lanes/navigation/lookup",
        "model_lane.navigation.lookup",
        "event_ledger_event_id",
        "event_ledger_seq",
        "trace_id",
        "span_id",
        "error_code",
        "Flight Recorder",
        "EventLedger",
        "internal_diagnostics",
        "Palmistry",
        "Locus",
        "Loom",
        "FEMS",
        "ContextBundle",
        "MemoryPack",
    ] {
        assert!(
            navigation_tool.to_string().contains(required),
            "navigation tool entry must mention {required}"
        );
    }
}

fn loom_router_surfaces_from_source() -> BTreeSet<(String, String)> {
    let source = include_str!("../src/api/loom.rs");
    let mut surfaces = BTreeSet::new();
    let mut remaining = source;

    while let Some(route_start) = remaining.find(".route(") {
        remaining = &remaining[route_start + ".route(".len()..];
        let Some(path_start) = remaining.find('"') else {
            continue;
        };
        let after_path_start = &remaining[path_start + 1..];
        let Some(path_end) = after_path_start.find('"') else {
            continue;
        };
        let path = &after_path_start[..path_end];
        let after_path = &after_path_start[path_end + 1..];
        let Some(argument_start) = after_path.find(',') else {
            continue;
        };
        let handler_and_tail = &after_path[argument_start + 1..];
        let mut route_depth = 1_i32;
        let mut route_end = handler_and_tail.len();
        for (offset, character) in handler_and_tail.char_indices() {
            match character {
                '(' => route_depth += 1,
                ')' => {
                    route_depth -= 1;
                    if route_depth == 0 {
                        route_end = offset;
                        break;
                    }
                }
                _ => {}
            }
        }
        let route_block = handler_and_tail[..route_end].trim_start();

        for (needle, method) in [
            ("get(", "GET"),
            (".get(", "GET"),
            ("post(", "POST"),
            (".post(", "POST"),
            ("put(", "PUT"),
            (".put(", "PUT"),
            ("patch(", "PATCH"),
            (".patch(", "PATCH"),
            ("delete(", "DELETE"),
            (".delete(", "DELETE"),
        ] {
            let mounted = if needle.starts_with('.') {
                route_block.contains(needle)
            } else {
                route_block.starts_with(needle)
            };
            if mounted {
                surfaces.insert((method.to_string(), path.to_string()));
            }
        }

        remaining = after_path;
    }

    surfaces
}

/// MT-195 negative guard: a Loom route mounted in `api::loom` must be present
/// in the UserManual registry. This catches the opposite direction from the
/// doc-vs-runtime probe: runtime route -> manual inventory.
#[test]
fn mtdoc_every_loom_router_route_is_in_surface_registry() {
    let registry: BTreeSet<(String, String)> = wp009_surface_registry()
        .iter()
        .map(|s| (s.method.to_string(), s.route.to_string()))
        .collect();
    let missing: Vec<_> = loom_router_surfaces_from_source()
        .into_iter()
        .filter(|surface| !registry.contains(surface))
        .collect();
    assert!(
        missing.is_empty(),
        "mounted Loom routes missing from wp009_surface_registry: {missing:?}"
    );
}

/// MT-022 negative fixture for the scraper itself. A scraper that finds too much is as dangerous as one
/// that finds too little: it asks for manual entries of methods that the router does not serve.
///
/// The last route of `api::loom::routes` has only POST. All handlers follow it in the file, so a scraper that
/// reads past the end of a route finds their `get(`, `patch(` and `delete(` calls and reports them here.
#[test]
fn mtdoc_loom_router_scraper_does_not_invent_methods_past_the_router_body() {
    let source = include_str!("../src/api/loom.rs");
    let scraped = loom_router_surfaces_from_source();
    const LAST_ROUTE: &str = "/workspaces/:workspace_id/loom/views/definitions/:block_id/results";

    let start = source
        .find("pub fn routes(")
        .expect("api/loom.rs must declare `pub fn routes(`");
    let body = &source[start..];
    let end = body
        .find(".with_state(")
        .expect("api::loom::routes must end with `.with_state(`");
    let (body, handlers) = body.split_at(end);
    assert!(
        body.rfind(".route(").map(|at| &body[at..]).is_some_and(|route| {
            route.contains(&format!("\"{LAST_ROUTE}\"")) && route.contains("post(")
        }),
        "{LAST_ROUTE} must be the last route, or this test proves nothing"
    );
    assert!(
        handlers.contains("get("),
        "the handlers must hold a call that a scraper without an end would report"
    );

    assert!(
        scraped.contains(&("POST".to_string(), LAST_ROUTE.to_string())),
        "the router's final route must still be scraped; got {scraped:?}"
    );
    for phantom in ["GET", "PATCH", "PUT", "DELETE"] {
        assert!(
            !scraped.contains(&(phantom.to_string(), LAST_ROUTE.to_string())),
            "{phantom} {LAST_ROUTE} is not mounted: the scraper read past the end of the last route"
        );
    }

    // The scraper reads the whole file, so every route it finds must stand in the router itself.
    assert!(
        body.len() < source.len() / 4,
        "the router must be a small part of the file, got {} bytes",
        body.len()
    );
    assert!(
        !body.contains("async fn "),
        "the router must end before the handlers"
    );
    for (method, path) in &scraped {
        assert!(
            body.contains(&format!("\"{path}\"")),
            "{method} {path} was scraped from outside the router"
        );
    }
    assert!(
        scraped.len() >= 60,
        "expected the Loom router to mount a substantial route set, scraped {}",
        scraped.len()
    );
}

#[test]
fn mt027_results_manual_matches_required_json_extractor_contract() {
    let surface = wp009_surface_registry()
        .iter()
        .find(|surface| surface.surface_id == "loom.views.definitions.results")
        .expect("MT027 results surface in canonical registry");
    assert!(
        surface.expected_input.contains("required JSON body")
            && surface.expected_input.contains("use {} for defaults")
            && !surface.expected_input.contains("optional JSON"),
        "Axum Json<BlockViewResultsRequest> rejects a missing body; manual inputs were {:?}",
        surface.expected_input
    );
}

/// MT-201: pages list + read; an anonymous read works (bootstrap surface) and
/// RETURNS a real, persisted bootstrap receipt.
#[tokio::test]
async fn mt201_pages_list_and_read_with_bootstrap_receipt() {
    with_manual_store(|backend| {
        Box::pin(mt201_pages_list_and_read_with_bootstrap_receipt_proof(
            backend,
        ))
    })
    .await;
}

async fn mt201_pages_list_and_read_with_bootstrap_receipt_proof(backend: &ManualTestBackend) {
    let fx = fixture(backend).await;
    let list: Value = fx
        .http
        .get(format!("{}/usermanual/pages", fx.base))
        .send()
        .await
        .expect("list pages")
        .json()
        .await
        .expect("list json");
    assert_eq!(list["manual_version"], USER_MANUAL_VERSION);
    assert!(
        list["count"].as_u64().unwrap() >= 24,
        "expected the full seeded corpus, got {}",
        list["count"]
    );

    let response = fx
        .http
        .get(format!("{}/usermanual/pages/manual-toc", fx.base))
        .send()
        .await
        .expect("read page");
    assert_eq!(response.status(), 200);
    let page: Value = response.json().await.expect("page json");
    assert_eq!(page["page"]["slug"], "manual-toc");
    assert!(!page["sections"].as_array().unwrap().is_empty());
    assert_eq!(page["bootstrap_identity_used"], true);
    let receipt = page["bootstrap_receipt_event_id"]
        .as_str()
        .expect("receipt id");
    assert!(
        receipt_exists(&fx.backend.db, "manual-toc", receipt).await,
        "bootstrap receipt {receipt} must be persisted in the EventLedger"
    );

    // Unknown slug: typed 404, not a router fallback.
    let missing = fx
        .http
        .get(format!("{}/usermanual/pages/zzz-no-such-page", fx.base))
        .send()
        .await
        .expect("missing page");
    assert_eq!(missing.status(), 404);
    let body: Value = missing.json().await.expect("404 json");
    assert_eq!(body["error"], "not_found");
}

/// The manual reads that are served without a workspace, with one or more addresses for each route.
fn manual_read_paths() -> Vec<String> {
    let mut paths: Vec<String> = [
        "/usermanual/pages",
        "/usermanual/pages?kind=quickstart&limit=3",
        "/usermanual/pages?audience=model",
        "/usermanual/pages?limit=0",
        "/usermanual/search?q=%20BackLinks%20",
        "/usermanual/search?q=workspace&limit=7",
        "/usermanual/search?q=usermanual.pages",
        "/usermanual/tools",
        "/usermanual/tools?status=wired&limit=5",
        "/usermanual/tools?origin=wp009_surface",
        "/usermanual/tools/usermanual.pages.get",
        "/usermanual/features",
        "/usermanual/access-points",
        "/usermanual/legacy/aliases",
        "/usermanual/migration-plan",
        "/usermanual/spec-enrichment-seed",
    ]
    .map(str::to_owned)
    .into();
    for page in seed_corpus().pages {
        let page = format!("/usermanual/pages/{}", page.slug);
        paths.push(format!("{page}/links"));
        paths.push(format!("{page}/projection"));
        paths.push(format!("{page}/projection?format=markdown"));
        paths.push(page);
    }
    paths.extend(QUICKSTART_AREAS.iter().map(|area| format!("/usermanual/quickstarts/{area}")));
    paths
}

async fn manual_answer(http: &reqwest::Client, url: &str) -> Value {
    let response = http.get(url).send().await.unwrap_or_else(|error| panic!("{url}: {error}"));
    assert_eq!(response.status(), 200, "{url}");
    response.json().await.unwrap_or_else(|error| panic!("{url}: {error}"))
}

/// Takes out what differs by design between a stored and a built-in answer. Anchors with the same
/// kind and value have no defined order in the store.
fn comparable(value: &mut Value) {
    match value {
        Value::Object(fields) => {
            for field in [
                "source",
                "source_note",
                "receipt",
                "receipt_reason",
                "bootstrap_receipt_event_id",
                "bootstrap_identity_used",
                "ledger_event_id",
                "created_at",
                "updated_at",
                "note",
            ] {
                fields.remove(field);
            }
            if let Some(Value::Array(anchors)) = fields.get_mut("anchors") {
                anchors.sort_by_key(|anchor| {
                    ["anchor_kind", "anchor_value", "http_method"]
                        .map(|key| anchor[key].as_str().unwrap_or_default().to_owned())
                });
            }
            if let Some(Value::String(rendered)) = fields.get_mut("rendered") {
                let mut lines: Vec<&str> = rendered
                    .lines()
                    .filter(|line| {
                        !line.starts_with("updated_at: ")
                            && !line.starts_with("This is an on-demand projection")
                    })
                    .collect();
                lines.sort_unstable();
                let lines = lines.join("\n");
                *rendered = lines;
            }
            fields.values_mut().for_each(comparable);
        }
        Value::Array(items) => items.iter_mut().for_each(comparable),
        _ => {}
    }
}

/// Red when the built-in corpus is read in another order, with another filter, limit, search rule or
/// record id than the seeded store. Only the time, the source and the receipt may differ.
#[tokio::test]
async fn the_built_in_manual_answers_like_a_freshly_seeded_store() {
    with_manual_store(|backend| {
        Box::pin(the_built_in_manual_answers_like_a_freshly_seeded_store_proof(backend))
    })
    .await;
}

async fn the_built_in_manual_answers_like_a_freshly_seeded_store_proof(
    backend: &ManualTestBackend,
) {
    let fx = fixture(backend).await;
    let (builtin, server) = start_server(api::user_manual::routes_without_workspace()).await;
    let _server = ServerGuard(server);
    for path in manual_read_paths() {
        let mut stored = manual_answer(&fx.http, &format!("{}{path}", fx.base)).await;
        assert!(stored.get("source").is_none(), "{path} from the store is unchanged");
        let mut answer = manual_answer(&fx.http, &format!("{builtin}{path}")).await;
        assert_eq!(answer["source"], "builtin_corpus", "{path}");
        assert!(answer["source_note"].is_string(), "{path}");
        assert_eq!(
            answer,
            manual_answer(&fx.http, &format!("{builtin}/api{path}")).await,
            "{path} under /api"
        );
        comparable(&mut stored);
        comparable(&mut answer);
        assert_eq!(answer, stored, "{path}");
    }
    for path in [
        "/usermanual/pages/zzz-no-such-page",
        "/usermanual/tools/zzz-no-such-tool",
        "/usermanual/quickstarts/zzz",
        "/usermanual/search?q=%20",
        "/usermanual/pages/manual-toc/projection?format=pdf",
    ] {
        let mut answers = Vec::new();
        for base in [&fx.base, &builtin] {
            let response = fx.http.get(format!("{base}{path}")).send().await.expect("refused read");
            let status = response.status();
            answers.push((status, response.json::<Value>().await.expect("error json")));
        }
        assert!(answers[0].0.is_client_error(), "{path}");
        assert_eq!(answers[0], answers[1], "{path}");
    }
}

fn anonymous_client() -> reqwest::Client {
    reqwest::Client::builder().no_proxy().build().expect("build loopback client")
}

/// Red when a route that needs the store or a receipt, a write, or any other route is served without a
/// workspace, and when the product answers such a request with something else than these routes.
#[tokio::test]
async fn without_a_workspace_everything_but_a_manual_read_is_refused() {
    let runtime = include_str!("../src/backend_runtime/mod.rs");
    assert!(runtime.contains(
        "None => dispatch_router(api::user_manual::routes_without_workspace(), request).await"
    ));

    let (base, server) = start_server(api::user_manual::routes_without_workspace()).await;
    let _server = ServerGuard(server);
    let http = anonymous_client();
    let refused = serde_json::json!({"code": "workspace_activation_required"});
    let mut legacy = refused.clone();
    legacy["quickstart"] = "/usermanual/quickstarts/index".into();
    for prefix in ["", "/api"] {
        for (method, path, expected) in [
            ("GET", "/usermanual/freshness", &refused),
            ("POST", "/usermanual/resync", &refused),
            ("GET", "/usermanual/legacy/model-manual", &legacy),
            ("POST", "/usermanual/pages", &refused),
            ("DELETE", "/usermanual/pages/manual-toc", &refused),
            ("GET", "/usermanual", &refused),
            ("GET", "/knowledge/ingestion/roots", &refused),
            ("GET", "/operator-chat/models", &refused),
            ("GET", "/swarm/model-lanes/diagnostics/latest", &refused),
            ("GET", "/swarm/model-lanes/diagnostics/some-run", &refused),
        ] {
            let method = reqwest::Method::from_bytes(method.as_bytes()).expect("method");
            let response = http
                .request(method.clone(), format!("{base}{prefix}{path}"))
                .header("x-hsk-actor-kind", "operator")
                .send()
                .await
                .expect("refused request");
            assert_eq!(response.status(), 503, "{method} {prefix}{path}");
            let body: Value = response.json().await.expect("refusal json");
            assert_eq!(&body, expected, "{method} {prefix}{path}");
        }
    }
    let quickstart = legacy["quickstart"].as_str().expect("quickstart address");
    manual_answer(&http, &format!("{base}{quickstart}")).await;
}

/// The page answer as the native pane reads it. The declaration of the receipt field is compared with
/// the source of the pane, because that crate cannot be used here.
#[derive(serde::Deserialize)]
struct NativePageContent {
    page: Value,
    #[serde(default)]
    sections: Vec<Value>,
    #[serde(default)]
    anchors: Vec<Value>,
    #[serde(default)]
    bootstrap_receipt_event_id: String,
    #[serde(default)]
    bootstrap_identity_used: bool,
}

/// Red when a page without a receipt carries `bootstrap_receipt_event_id`: the pane cannot read a null
/// there and would show no page at all.
#[tokio::test]
async fn the_native_pane_reads_a_page_without_a_receipt() {
    let pane = include_str!("../../../frontend/handshake_native/src/user_manual_pane.rs")
        .replace("\r\n", "\n");
    assert!(pane.contains(
        "pub struct UserManualPageContent {\n    pub page: Value,\n    #[serde(default)]\n    \
         pub sections: Vec<Value>,\n    #[serde(default)]\n    pub anchors: Vec<Value>,\n    \
         #[serde(default)]\n    pub bootstrap_receipt_event_id: String,\n    #[serde(default)]\n    \
         pub bootstrap_identity_used: bool,\n}"
    ));

    let (base, server) = start_server(api::user_manual::routes_without_workspace()).await;
    let _server = ServerGuard(server);
    let http = anonymous_client();
    let mut answer = manual_answer(&http, &format!("{base}/usermanual/pages/manual-toc")).await;
    for field in ["receipt", "created_at", "updated_at", "ledger_event_id"] {
        let owner = if field == "receipt" { &answer } else { &answer["page"] };
        assert_eq!(owner.get(field), Some(&Value::Null), "{field}");
    }
    assert!(answer["receipt_reason"].as_str().is_some_and(|reason| !reason.is_empty()));

    let read: NativePageContent = serde_json::from_value(answer.clone()).expect("the pane reads it");
    assert_eq!(read.page["slug"], "manual-toc");
    assert!(!read.sections.is_empty() && !read.anchors.is_empty());
    assert!(read.bootstrap_receipt_event_id.is_empty() && !read.bootstrap_identity_used);
    answer["bootstrap_receipt_event_id"] = Value::Null;
    assert!(serde_json::from_value::<NativePageContent>(answer).is_err());

    let list = manual_answer(&http, &format!("{base}/usermanual/pages")).await;
    assert_eq!(list["manual_version"], USER_MANUAL_VERSION);
    assert!(list["pages"].as_array().unwrap().iter().all(|page| page["updated_at"].is_null()));
    let quickstart = manual_answer(&http, &format!("{base}/usermanual/quickstarts/index")).await;
    assert!(quickstart.get("bootstrap_receipt_event_id").is_none());
    assert_eq!(quickstart.get("receipt"), Some(&Value::Null));
    let markdown = manual_answer(
        &http,
        &format!("{base}/usermanual/pages/manual-toc/projection?format=markdown"),
    )
    .await;
    let rendered = markdown["rendered"].as_str().expect("markdown");
    assert!(rendered.contains("\nupdated_at: null\n"));
    assert!(!rendered.contains("rows remain canonical"));
}

#[tokio::test]
async fn mt027_notes_manual_seeds_block_collection_workflow_in_embedded_surrealdb() {
    with_manual_store(|backend| {
        Box::pin(
            mt027_notes_manual_seeds_block_collection_workflow_in_embedded_surrealdb_proof(backend),
        )
    })
    .await;
}

async fn mt027_notes_manual_seeds_block_collection_workflow_in_embedded_surrealdb_proof(
    backend: &ManualTestBackend,
) {
    let fx = fixture(backend).await;
    let response = fx
        .http
        .get(format!("{}/usermanual/pages/notes-loom-surface", fx.base))
        .send()
        .await
        .expect("read notes manual page");
    assert_eq!(response.status(), 200);
    let page: Value = response.json().await.expect("notes manual json");
    let sections = page["sections"]
        .as_array()
        .expect("notes manual sections array");
    let section = sections
        .iter()
        .find(|section| {
            section["title"]
                .as_str()
                .is_some_and(|title| title.contains("Block Collection Views"))
        })
        .expect("dedicated Block Collection Views section");
    assert_eq!(section["section_kind"], "workflows");
    let body = section["body_md"]
        .as_str()
        .expect("Block Collection Views body");
    for needle in [
        "menu.view.open-block-collections",
        "bcv.new-view",
        "bcv.table.sort.*",
        "bcv.kanban.card.*",
        "bcv.calendar.apply-range",
        "No blocks match this view.",
        "bcv.retry",
        "transactional embedded SurrealDB outbox",
        "tests/run_mt027_argus_proof.ps1",
    ] {
        assert!(
            body.contains(needle),
            "canonical notes manual must document MT-027 fact {needle:?}"
        );
    }
}

/// MT-201: search hits pages/sections/tools; an empty query is a typed 400.
#[tokio::test]
async fn mt201_search_finds_pages_and_tools() {
    with_manual_store(|backend| Box::pin(mt201_search_finds_pages_and_tools_proof(backend))).await;
}

async fn mt201_search_finds_pages_and_tools_proof(backend: &ManualTestBackend) {
    let fx = fixture(backend).await;
    let found: Value = fx
        .http
        .get(format!("{}/usermanual/search?q=backlinks", fx.base))
        .send()
        .await
        .expect("search")
        .json()
        .await
        .expect("search json");
    assert!(
        found["count"].as_u64().unwrap() > 0,
        "seeded corpus documents backlinks"
    );
    assert_eq!(found["query"], "backlinks");

    // The page list names its route namespace, and a page answers under its own slug.
    let navigation: Value = fx
        .http
        .get(format!("{}/usermanual/pages", fx.base))
        .send()
        .await
        .expect("list pages")
        .json()
        .await
        .expect("page list json");
    assert_eq!(navigation["route_namespace"], "/usermanual");
    let page: Value = fx
        .http
        .get(format!(
            "{}/usermanual/pages/model-runtime-registry-and-loom-degrade",
            fx.base
        ))
        .send()
        .await
        .expect("read page")
        .json()
        .await
        .expect("page json");
    assert_eq!(
        page["page"]["slug"],
        "model-runtime-registry-and-loom-degrade"
    );

    let empty = fx
        .http
        .get(format!("{}/usermanual/search", fx.base))
        .send()
        .await
        .expect("empty search");
    assert_eq!(empty.status(), 400);
    let body: Value = empty.json().await.expect("400 json");
    assert_eq!(body["error"], "bad_request");
}

/// MT-201: the tool catalog resolves by id with failure modes + recovery
/// steps; this is also the MT-112 closure proof — the /knowledge/code/*
/// routes are manual-registered and readable.
#[tokio::test]
async fn mt201_tools_list_and_read_resolve() {
    with_manual_store(|backend| Box::pin(mt201_tools_list_and_read_resolve_proof(backend))).await;
}

async fn mt201_tools_list_and_read_resolve_proof(backend: &ManualTestBackend) {
    let fx = fixture(backend).await;
    let tools: Value = fx
        .http
        .get(format!("{}/usermanual/tools?origin=wp009_surface", fx.base))
        .send()
        .await
        .expect("list tools")
        .json()
        .await
        .expect("tools json");
    let count = tools["count"].as_u64().unwrap();
    assert_eq!(
        count as usize,
        wp009_surface_registry().len(),
        "one wp009 tool entry per registry surface"
    );

    // MT-112 closure: every /knowledge/code/* nav route is a readable entry.
    for surface in wp009_surface_registry()
        .iter()
        .filter(|s| s.route.starts_with("/knowledge/code/"))
    {
        let tool: Value = fx
            .http
            .get(format!(
                "{}/usermanual/tools/{}",
                fx.base, surface.surface_id
            ))
            .send()
            .await
            .expect("read code-nav tool")
            .json()
            .await
            .expect("tool json");
        assert_eq!(tool["tool"]["http_route"], surface.route);
        assert_eq!(tool["tool"]["http_method"], surface.method);
        assert!(!tool["tool"]["common_errors"].as_array().unwrap().is_empty());
        assert!(!tool["tool"]["recovery_steps"]
            .as_array()
            .unwrap()
            .is_empty());
    }

    let missing = fx
        .http
        .get(format!("{}/usermanual/tools/zzz.no.such.tool", fx.base))
        .send()
        .await
        .expect("missing tool");
    assert_eq!(missing.status(), 404);

    // Legacy entries imported (deterministic 10.15.8 mapping).
    let legacy: Value = fx
        .http
        .get(format!(
            "{}/usermanual/tools?origin=legacy_model_manual&limit=500",
            fx.base
        ))
        .send()
        .await
        .expect("legacy tools")
        .json()
        .await
        .expect("legacy json");
    assert!(
        legacy["count"].as_u64().unwrap() > 50,
        "legacy manifest imported"
    );
}

/// MT-201: page linking — outbound page links and inbound backlinks resolve.
#[tokio::test]
async fn mt201_page_links_resolve() {
    with_manual_store(|backend| Box::pin(mt201_page_links_resolve_proof(backend))).await;
}

async fn mt201_page_links_resolve_proof(backend: &ManualTestBackend) {
    let fx = fixture(backend).await;
    let links: Value = fx
        .http
        .get(format!("{}/usermanual/pages/manual-toc/links", fx.base))
        .send()
        .await
        .expect("toc links")
        .json()
        .await
        .expect("links json");
    let outbound: Vec<&str> = links["outbound"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|v| v.as_str())
        .collect();
    assert!(outbound.contains(&"quickstart-index"));
    assert!(outbound.contains(&"state-recovery-guide"));

    let recovery: Value = fx
        .http
        .get(format!(
            "{}/usermanual/pages/state-recovery-guide/links",
            fx.base
        ))
        .send()
        .await
        .expect("recovery links")
        .json()
        .await
        .expect("recovery json");
    let inbound: Vec<&str> = recovery["inbound"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|v| v.as_str())
        .collect();
    assert!(
        inbound.contains(&"manual-toc"),
        "TOC links every page; inbound must show it (got {inbound:?})"
    );
}

/// MT-199: every contract area returns a bundled quickstart with linked
/// pages inlined; an unknown area is a typed 404.
#[tokio::test]
async fn mt199_quickstart_bundles_resolve_all_areas() {
    with_manual_store(|backend| {
        Box::pin(mt199_quickstart_bundles_resolve_all_areas_proof(backend))
    })
    .await;
}

async fn mt199_quickstart_bundles_resolve_all_areas_proof(backend: &ManualTestBackend) {
    let fx = fixture(backend).await;
    for area in QUICKSTART_AREAS {
        let bundle: Value = fx
            .http
            .get(format!("{}/usermanual/quickstarts/{area}", fx.base))
            .send()
            .await
            .expect("quickstart")
            .json()
            .await
            .expect("quickstart json");
        assert_eq!(bundle["area"], *area);
        assert!(
            !bundle["quickstart"]["sections"]
                .as_array()
                .unwrap()
                .is_empty(),
            "{area} quickstart has sections"
        );
        assert!(
            !bundle["linked_pages"].as_array().unwrap().is_empty(),
            "{area} quickstart inlines its linked pages"
        );
        let receipt = bundle["bootstrap_receipt_event_id"].as_str().unwrap();
        let subject = format!("quickstart-{area}");
        assert!(receipt_exists(&fx.backend.db, &subject, receipt).await);
    }
    let missing = fx
        .http
        .get(format!("{}/usermanual/quickstarts/zzz", fx.base))
        .send()
        .await
        .expect("unknown area");
    assert_eq!(missing.status(), 404);
}

/// MT-199 negative guard: quickstart bundles must fail closed when a seeded
/// `page_link` target is missing. Returning 200 with a silently omitted linked
/// page would hand a no-context model an incomplete bootstrap bundle.
#[tokio::test]
async fn mt199_quickstart_fails_when_linked_page_is_missing() {
    with_manual_store(|backend| {
        Box::pin(mt199_quickstart_fails_when_linked_page_is_missing_proof(
            backend,
        ))
    })
    .await;
}

async fn mt199_quickstart_fails_when_linked_page_is_missing_proof(backend: &ManualTestBackend) {
    let fx = fixture(backend).await;
    let changed_anchor = tamper_quickstart_page_link(&fx.backend.db).await;

    let response = fx
        .http
        .get(format!("{}/usermanual/quickstarts/index", fx.base))
        .send()
        .await
        .expect("quickstart with missing link");
    assert_eq!(
        response.status(),
        404,
        "quickstart with tampered anchor {changed_anchor} must fail closed"
    );
    let body: Value = response.json().await.expect("missing link error json");
    assert_eq!(body["error"], "not_found");
    assert!(
        body["detail"]
            .as_str()
            .unwrap_or_default()
            .contains("missing-linked-page-for-mt199"),
        "missing link error should name the unresolved page_link: {body:?}"
    );
}

/// MT-200: access points cover the five contract host surfaces and every
/// target slug resolves against the LIVE database.
#[tokio::test]
async fn mt200_access_points_resolve() {
    with_manual_store(|backend| Box::pin(mt200_access_points_resolve_proof(backend))).await;
}

async fn mt200_access_points_resolve_proof(backend: &ManualTestBackend) {
    let fx = fixture(backend).await;
    let payload: Value = fx
        .http
        .get(format!("{}/usermanual/access-points", fx.base))
        .send()
        .await
        .expect("access points")
        .json()
        .await
        .expect("access json");
    let rows = payload["access_points"].as_array().unwrap();
    assert!(rows.len() >= 8);
    let mut hosts = std::collections::BTreeSet::new();
    for row in rows {
        assert_eq!(
            row["target_resolves"], true,
            "access point {} targets a missing page {}",
            row["access_point_id"], row["target_page_slug"]
        );
        let element = row["stable_element_id"].as_str().unwrap();
        match row["host_surface"].as_str().unwrap() {
            "native_top_menu" => assert!(matches!(
                element,
                "menu.help.user-manual" | "menu.operator.user-manual"
            )),
            "native_user_manual" => assert_eq!(element, "manual-pane"),
            _ => assert!(element.starts_with("hs-usermanual-")),
        }
        hosts.insert(row["host_surface"].as_str().unwrap().to_string());
    }
    for host in [
        "editor",
        "notes_loom",
        "retrieval_debug",
        "diagnostics",
        "command_palette",
        "native_top_menu",
        "native_user_manual",
    ] {
        assert!(hosts.contains(host), "missing host surface {host}");
    }
}

/// MT-203: the legacy bridge answers with the canonical mapping AND a
/// persisted compatibility receipt (spec 10.15.8 bridge law).
#[tokio::test]
async fn mt203_legacy_bridge_route_maps_and_emits_compat_receipt() {
    with_manual_store(|backend| {
        Box::pin(mt203_legacy_bridge_route_maps_and_emits_compat_receipt_proof(backend))
    })
    .await;
}

async fn mt203_legacy_bridge_route_maps_and_emits_compat_receipt_proof(
    backend: &ManualTestBackend,
) {
    let fx = fixture(backend).await;
    let bridge: Value = fx
        .http
        .get(format!("{}/usermanual/legacy/model-manual", fx.base))
        .send()
        .await
        .expect("legacy bridge")
        .json()
        .await
        .expect("bridge json");
    assert_eq!(bridge["deprecated"], true);
    assert!(!bridge["canonical"]["pages"].as_array().unwrap().is_empty());
    assert_eq!(bridge["canonical"]["route_namespace"], "/usermanual");
    let receipt = bridge["compatibility_receipt_event_id"].as_str().unwrap();
    assert!(
        receipt_exists(&fx.backend.db, "model_manual", receipt).await,
        "compatibility receipt must be persisted (spec 10.15.8)"
    );

    let aliases: Value = fx
        .http
        .get(format!("{}/usermanual/legacy/aliases", fx.base))
        .send()
        .await
        .expect("aliases")
        .json()
        .await
        .expect("aliases json");
    assert!(aliases["count"].as_u64().unwrap() >= 6);

    let plan: Value = fx
        .http
        .get(format!("{}/usermanual/migration-plan", fx.base))
        .send()
        .await
        .expect("plan")
        .json()
        .await
        .expect("plan json");
    assert_eq!(plan["canonical_term"], "UserManual");
    assert!(plan["rows"].as_array().unwrap().len() >= 13);
}

/// MT-204: freshness is `current` after seed; a tampered page flips to
/// stale_content; restoring heals. The check itself is receipted.
#[tokio::test]
async fn mt204_freshness_current_then_stale_fixture() {
    with_manual_store(|backend| {
        Box::pin(mt204_freshness_current_then_stale_fixture_proof(backend))
    })
    .await;
}

async fn mt204_freshness_current_then_stale_fixture_proof(backend: &ManualTestBackend) {
    let fx = fixture(backend).await;
    let fresh: Value = fx
        .http
        .get(format!("{}/usermanual/freshness", fx.base))
        .send()
        .await
        .expect("freshness")
        .json()
        .await
        .expect("freshness json");
    assert_eq!(
        fresh["report"]["fresh"],
        true,
        "seeded manual must be fresh: {:?}",
        fresh["report"]["verdicts"].as_array().map(|v| v
            .iter()
            .filter(|x| x["kind"] != "current")
            .collect::<Vec<_>>())
    );
    let receipt = fresh["receipt_event_id"].as_str().unwrap();
    assert!(receipt_exists(&fx.backend.db, USER_MANUAL_VERSION, receipt).await);

    // Stale fixture (MT-208 family): tamper one stored page hash.
    let previous = tamper_page_content_hash(&fx.backend.db, "core-workflows")
        .await
        .expect("tamper");
    let stale: Value = fx
        .http
        .get(format!("{}/usermanual/freshness", fx.base))
        .send()
        .await
        .expect("stale freshness")
        .json()
        .await
        .expect("stale json");
    assert_eq!(stale["report"]["fresh"], false);
    assert!(
        stale["report"]["verdicts"]
            .as_array()
            .unwrap()
            .iter()
            .any(|v| { v["kind"] == "stale_content" && v["subject"] == "core-workflows" }),
        "tampered page must yield stale_content"
    );

    restore_page_content_hash(&fx.backend.db, "core-workflows", &previous)
        .await
        .expect("restore");
    let healed: Value = fx
        .http
        .get(format!("{}/usermanual/freshness", fx.base))
        .send()
        .await
        .expect("healed freshness")
        .json()
        .await
        .expect("healed json");
    assert_eq!(healed["report"]["fresh"], true);
}

/// MT-205: the HTML projection carries stable selectors, ordered sections,
/// escaped content, and resolvable navigation; every stored page is
/// reachable from the TOC.
#[tokio::test]
async fn mt205_projection_renders_readable_navigable_html() {
    with_manual_store(|backend| {
        Box::pin(mt205_projection_renders_readable_navigable_html_proof(
            backend,
        ))
    })
    .await;
}

async fn mt205_projection_renders_readable_navigable_html_proof(backend: &ManualTestBackend) {
    let fx = fixture(backend).await;
    let projection: Value = fx
        .http
        .get(format!(
            "{}/usermanual/pages/manual-toc/projection?format=html",
            fx.base
        ))
        .send()
        .await
        .expect("projection")
        .json()
        .await
        .expect("projection json");
    let html = projection["rendered"].as_str().unwrap();
    assert!(html.contains("data-hs-manual-page=\"manual-toc\""));
    assert!(html.contains("data-hs-manual-section="));
    assert!(html.contains("data-hs-manual-link=\"quickstart-index\""));
    assert!(html.contains("data-hs-href=\"/usermanual/pages/quickstart-index\""));
    assert!(
        !html.contains("<script>"),
        "projection must never emit live script"
    );

    let markdown: Value = fx
        .http
        .get(format!(
            "{}/usermanual/pages/manual-toc/projection?format=markdown",
            fx.base
        ))
        .send()
        .await
        .expect("md projection")
        .json()
        .await
        .expect("md json");
    assert!(markdown["rendered"]
        .as_str()
        .unwrap()
        .contains("<topic id=\"manual-toc-0\""));

    let bad = fx
        .http
        .get(format!(
            "{}/usermanual/pages/manual-toc/projection?format=pdf",
            fx.base
        ))
        .send()
        .await
        .expect("bad format");
    assert_eq!(bad.status(), 400);

    // Visual navigation law: no stored page is orphaned from the TOC.
    let orphans = unreachable_pages(&fx.backend.db).await.expect("nav audit");
    assert!(orphans.is_empty(), "orphan manual pages: {orphans:?}");
}

/// Metadata-only drift in the same manual version must not hide behind clean
/// page/tool/feature rows. Governed resync rewrites the version authority row.
#[tokio::test]
async fn metadata_only_same_version_drift_is_stale_and_resync_heals_it() {
    with_manual_store(|backend| {
        Box::pin(metadata_only_same_version_drift_is_stale_and_resync_heals_it_proof(backend))
    })
    .await;
}

async fn metadata_only_same_version_drift_is_stale_and_resync_heals_it_proof(
    backend: &ManualTestBackend,
) {
    let fx = fixture(backend).await;
    let store = UserManualStore::new(&fx.backend.db);
    let original_row = store
        .get_version(USER_MANUAL_VERSION)
        .await
        .expect("read original UserManual version metadata")
        .expect("active UserManual version exists");
    let original = (
        original_row.seed_content_hash.clone(),
        original_row.page_count,
        original_row.tool_count,
        original_row.feature_count,
    );

    store
        .record_version(
            USER_MANUAL_VERSION,
            "0000000000000000000000000000000000000000000000000000000000000000",
            original_row.page_count,
            original_row.tool_count,
            original_row.feature_count,
            original_row.ledger_event_id.as_deref(),
            &original_row.note,
        )
        .await
        .expect("tamper only UserManual version hash metadata");

    let stale: Value = fx
        .http
        .get(format!("{}/usermanual/freshness", fx.base))
        .send()
        .await
        .expect("metadata freshness request")
        .json()
        .await
        .expect("metadata freshness json");
    assert_eq!(stale["report"]["fresh"], false);
    assert!(
        stale["report"]["verdicts"]
            .as_array()
            .expect("freshness verdicts")
            .iter()
            .any(|verdict| verdict["subject"] == USER_MANUAL_VERSION),
        "hash-only metadata drift must identify the active UserManual version"
    );

    let resync = fx
        .http
        .post(format!("{}/usermanual/resync", fx.base))
        .header("x-hsk-actor-kind", "local_model")
        .send()
        .await
        .expect("governed metadata resync");
    assert_eq!(resync.status(), 200);

    let healed: Value = fx
        .http
        .get(format!("{}/usermanual/freshness", fx.base))
        .send()
        .await
        .expect("healed metadata freshness request")
        .json()
        .await
        .expect("healed metadata freshness json");
    assert_eq!(healed["report"]["fresh"], true);

    let healed_row = store
        .get_version(USER_MANUAL_VERSION)
        .await
        .expect("read healed UserManual version metadata")
        .expect("healed UserManual version exists");
    store
        .record_version(
            USER_MANUAL_VERSION,
            &healed_row.seed_content_hash,
            healed_row.page_count + 1,
            healed_row.tool_count + 1,
            healed_row.feature_count + 1,
            healed_row.ledger_event_id.as_deref(),
            &healed_row.note,
        )
        .await
        .expect("tamper only UserManual version count metadata");

    let count_stale: Value = fx
        .http
        .get(format!("{}/usermanual/freshness", fx.base))
        .send()
        .await
        .expect("count metadata freshness request")
        .json()
        .await
        .expect("count metadata freshness json");
    assert_eq!(count_stale["report"]["fresh"], false);
    assert!(
        count_stale["report"]["verdicts"]
            .as_array()
            .expect("count freshness verdicts")
            .iter()
            .any(|verdict| verdict["subject"] == USER_MANUAL_VERSION),
        "count-only metadata drift must identify the active UserManual version"
    );
    let expected_counts = format!(
        "pages {}/{}, tools {}/{}, features {}/{}",
        original.1 + 1,
        original.1,
        original.2 + 1,
        original.2,
        original.3 + 1,
        original.3
    );
    assert!(
        count_stale["report"]["verdicts"]
            .as_array()
            .expect("count freshness verdicts")
            .iter()
            .any(|verdict| verdict["detail"]
                .as_str()
                .is_some_and(|detail| detail.contains(&expected_counts))),
        "the verdict must name the stored and the expected counts: {expected_counts}"
    );

    let count_resync = fx
        .http
        .post(format!("{}/usermanual/resync", fx.base))
        .header("x-hsk-actor-kind", "local_model")
        .send()
        .await
        .expect("governed count metadata resync");
    assert_eq!(count_resync.status(), 200);

    let count_healed: Value = fx
        .http
        .get(format!("{}/usermanual/freshness", fx.base))
        .send()
        .await
        .expect("healed count metadata freshness request")
        .json()
        .await
        .expect("healed count metadata freshness json");
    assert_eq!(count_healed["report"]["fresh"], true);

    let repaired_row = store
        .get_version(USER_MANUAL_VERSION)
        .await
        .expect("read repaired UserManual version metadata")
        .expect("repaired UserManual version exists");
    let repaired = (
        repaired_row.seed_content_hash,
        repaired_row.page_count,
        repaired_row.tool_count,
        repaired_row.feature_count,
    );
    assert_eq!(repaired, original);
}

/// Resync permission gate: unauthenticated/cloud_model/validator are DENIED
/// with stable reasons; unknown tokens are 400; local_model succeeds.
#[tokio::test]
async fn mt201_resync_permission_gate_fails_closed() {
    with_manual_store(|backend| Box::pin(mt201_resync_permission_gate_fails_closed_proof(backend)))
        .await;
}

async fn mt201_resync_permission_gate_fails_closed_proof(backend: &ManualTestBackend) {
    let fx = fixture(backend).await;

    let anonymous = fx
        .http
        .post(format!("{}/usermanual/resync", fx.base))
        .send()
        .await
        .expect("anonymous resync");
    assert_eq!(anonymous.status(), 403);
    let body: Value = anonymous.json().await.expect("403 json");
    assert_eq!(body["reason"], "unauthenticated_resync_denied");

    let cloud = fx
        .http
        .post(format!("{}/usermanual/resync", fx.base))
        .header("x-hsk-actor-kind", "cloud_model")
        .send()
        .await
        .expect("cloud resync");
    assert_eq!(cloud.status(), 403);
    let body: Value = cloud.json().await.expect("403 json");
    assert_eq!(body["reason"], "cloud_model_resync_denied");

    let unknown = fx
        .http
        .post(format!("{}/usermanual/resync", fx.base))
        .header("x-hsk-actor-kind", "root")
        .send()
        .await
        .expect("unknown kind");
    assert_eq!(
        unknown.status(),
        400,
        "unknown tokens are rejected, never coerced"
    );

    let allowed = fx
        .http
        .post(format!("{}/usermanual/resync", fx.base))
        .header("x-hsk-actor-kind", "local_model")
        .send()
        .await
        .expect("local_model resync");
    assert_eq!(allowed.status(), 200);
    let report: Value = allowed.json().await.expect("resync json");
    assert_eq!(
        report["resync"]["pages_changed"], 0,
        "already-seeded resync is a no-op"
    );
}

/// Counts credential-provider use and refuses it, so the mounted model-access
/// routes can reach neither the OS keychain nor a cloud account.
#[derive(Default)]
struct RefusingCloudAccess {
    calls: AtomicUsize,
}

impl CloudAccessProvider for RefusingCloudAccess {
    fn access(&self) -> Result<CloudModelAccess, AccessConfigError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Err(AccessConfigError::KeychainUnavailable)
    }
}

/// The two job routes that read the job of their path before anything else, each with a request
/// for a job id that nobody has. Their handlers refuse it before they look at a workspace, start a
/// workflow or store a consent.
fn unknown_job_request(surface: &SurfaceDescriptor) -> Option<(String, Value)> {
    let body = match surface.surface_id {
        "jobs.resume" => json!({}),
        "jobs.cloud_escalation.consent" => {
            json!({"request_id": "manual-probe", "approved": true, "user_id": "manual-probe"})
        }
        _ => return None,
    };
    let path = surface
        .route
        .replace(":id", &uuid::Uuid::now_v7().to_string());
    Some((path, body))
}

/// Sends `body` as the signed-in owner and expects the constant refusal of an unknown resource.
async fn assert_refused_by_the_handler(http: &reqwest::Client, url: &str, body: &Value) {
    let response = http
        .post(url)
        .json(body)
        .send()
        .await
        .unwrap_or_else(|err| panic!("refusal probe {url} failed to send: {err}"));
    let status = response.status();
    let answer = response.text().await.unwrap_or_default();
    assert_eq!(status, reqwest::StatusCode::FORBIDDEN, "{url}: {answer}");
    let answer: Value = serde_json::from_str(&answer)
        .unwrap_or_else(|err| panic!("{url} answered no JSON ({err}): {answer}"));
    assert_eq!(
        answer,
        json!({"error": "HSK-403-PROTECTED-RESOURCE"}),
        "{url}"
    );
}

/// The stored jobs, workflow runs, workflow steps and process starts.
async fn job_and_process_rows(db: &SurrealDatabase) -> Vec<i64> {
    let rows = db
        .storage()
        .with_data_operation(|database| {
            Box::pin(async move {
                database
                    .query_values::<i64, ()>(
                        "RETURN [
                            array::len(SELECT VALUE id FROM ai_jobs),
                            array::len(SELECT VALUE id FROM workflow_runs),
                            array::len(SELECT VALUE id FROM workflow_node_executions),
                            array::len(SELECT VALUE id FROM kernel_process_lifecycle)
                        ];",
                        (),
                    )
                    .await
            })
        })
        .await
        .expect("count the job and process rows");
    assert_eq!(rows.len(), 4);
    rows
}

/// Surfaces whose handler can touch a credential vault, a process, a model or
/// the network. They are proven from their mounted route definition only, except
/// the two of [`unknown_job_request`], whose handlers refuse an unknown job first.
fn is_definition_only(surface: &SurfaceDescriptor) -> bool {
    if unknown_job_request(surface).is_some() {
        return false;
    }
    matches!(
        surface.group,
        SurfaceGroup::ModelAccess
            | SurfaceGroup::OperatorChat
            | SurfaceGroup::ModelLaneCloudConsent
            | SurfaceGroup::ProductScreenshotCapture
    ) || (surface.method != "GET"
        && (surface.group == SurfaceGroup::Jobs || surface.route.starts_with("/model-runtime/")))
}

/// THE doc-vs-runtime keystone: every surface the manual declares is probed
/// against the REAL product route definitions. A documented route the router
/// does not mount (router-level 404: empty body) or a wrong documented method
/// (405) fails the suite — the manual cannot describe surfaces the product
/// does not serve (spec 10.15.8: stale docs are a build defect).
///
/// Production mounts `/model-access/*` and `/operator-chat/*` next to
/// `api::routes`, through `api::routes_with_scoped_operator_chat`. That full
/// composition owns a process-reclaim runtime and a launch service, so this
/// test merges the same two routers with refusing dependencies instead.
/// Definition-only surfaces get a request with a method no route registers:
/// axum answers 405 and lists the registered methods in `Allow` without running
/// a handler.
///
/// Resuming a job and answering its consent question run their handlers with an
/// unknown job id, and creating a job runs its handler with an unknown workspace.
/// All three are refused, and no job, workflow or process row appears.
#[tokio::test]
async fn mtdoc_every_registry_surface_exists_on_the_real_router() {
    with_manual_store(|backend| {
        Box::pin(mtdoc_every_registry_surface_exists_on_the_real_router_proof(backend))
    })
    .await;
}

async fn mtdoc_every_registry_surface_exists_on_the_real_router_proof(backend: &ManualTestBackend) {
    ensure_seeded(&backend.db).await.expect("seed");
    let account = AccountFixture::install(backend.db.storage()).await;
    let state = app_state_for(&backend.db).await;
    let cloud_access = Arc::new(RefusingCloudAccess::default());
    let router = api::routes(state.clone())
        .merge(api::model_access::authenticated_routes(
            ModelAccessState::with_provider(cloud_access.clone()),
            state,
        ))
        .merge(api::operator_chat::scoped_routes(
            OperatorChatState::production(),
        ));
    let (base, server) = start_server(router).await;
    let _server = ServerGuard(server);
    let http = loopback_client(&account);

    // The two merged routers are the ones the shipped backend mounts.
    let api_mod = include_str!("../src/api/mod.rs");
    assert!(api_mod
        .contains(".merge(model_access::authenticated_routes(model_access_state, state.clone()))"));
    assert!(api_mod.contains("operator_chat::scoped_routes(operator_chat_state)"));
    assert!(api_mod.contains("routes.router = routes.router.merge(operator_routes);"));
    assert!(include_str!("../src/backend_runtime/mod.rs")
        .contains("api::routes_with_scoped_operator_chat("));

    let unregistered = reqwest::Method::from_bytes(b"HSKPROBE").expect("extension method");
    let mut definition_only = 0usize;
    let mut refused_by_handler = 0usize;
    let rows_before = job_and_process_rows(&backend.db).await;
    // The session of these requests is valid, so a refusal below is about the job or workspace.
    let jobs = http
        .get(format!("{base}/jobs"))
        .send()
        .await
        .expect("list the jobs of the owner");
    assert_eq!(jobs.status(), reqwest::StatusCode::OK);
    for surface in wp009_surface_registry() {
        if let Some((path, body)) = unknown_job_request(surface) {
            assert_eq!(surface.method, "POST", "{}", surface.route);
            assert_refused_by_the_handler(&http, &format!("{base}{path}"), &body).await;
            refused_by_handler += 1;
            continue;
        }
        let path = probe_path(surface.route);
        let url = format!("{base}{path}");
        if is_definition_only(surface) {
            definition_only += 1;
            let response = http
                .request(unregistered.clone(), &url)
                .send()
                .await
                .unwrap_or_else(|err| panic!("definition probe {url} failed to send: {err}"));
            assert_eq!(
                response.status(),
                reqwest::StatusCode::METHOD_NOT_ALLOWED,
                "manual documents {} {} but the router has no such route",
                surface.method,
                surface.route
            );
            let allow = response
                .headers()
                .get(reqwest::header::ALLOW)
                .and_then(|value| value.to_str().ok())
                .unwrap_or_default();
            assert!(
                allow
                    .split(',')
                    .any(|method| method.trim() == surface.method),
                "manual documents {} {} but the route registers only `{allow}`",
                surface.method,
                surface.route
            );
            continue;
        }
        let request = match surface.method {
            "GET" => http.get(&url),
            "POST" => http.post(&url),
            "PUT" => http.put(&url),
            "DELETE" => http.delete(&url),
            "PATCH" => http.patch(&url),
            other => panic!("unsupported method {other}"),
        };
        let response = request.send().await.unwrap_or_else(|err| {
            panic!(
                "probe {} {} failed to send: {err}",
                surface.method, surface.route
            )
        });
        let status = response.status();
        assert_ne!(
            status,
            reqwest::StatusCode::METHOD_NOT_ALLOWED,
            "manual documents {} {} but the router answers 405 — wrong method documented",
            surface.method,
            surface.route
        );
        if status == reqwest::StatusCode::NOT_FOUND {
            let body = response.text().await.unwrap_or_default();
            assert!(
                !body.trim().is_empty(),
                "manual documents {} {} but the router has NO such route (bare 404)",
                surface.method,
                surface.route
            );
        }
    }
    assert_refused_by_the_handler(
        &http,
        &format!("{base}/jobs"),
        &json!({
            "job_kind": "doc_summarize",
            "protocol_id": "protocol-default",
            "workspace_id": uuid::Uuid::now_v7().to_string(),
        }),
    )
    .await;
    assert!(
        definition_only > 0,
        "the credential, process and model surfaces must be covered"
    );
    assert_eq!(
        refused_by_handler, 2,
        "resuming a job and answering its consent question must reach their handlers"
    );
    assert_eq!(
        job_and_process_rows(&backend.db).await,
        rows_before,
        "a refused job request must start and store nothing"
    );
    assert_eq!(
        cloud_access.calls.load(Ordering::SeqCst),
        0,
        "the router proof must not reach a credential provider"
    );
}
