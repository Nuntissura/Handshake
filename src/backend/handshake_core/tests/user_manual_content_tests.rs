//! WP-KERNEL-009 UserManual content accuracy proof (ACCURACY IS LAW): the
//! seeded manual text is checked against the LIVE product — runtime behavior
//! first, source-of-truth files where runtime introspection is impossible.
//!
//! * MT-196 — purpose/workflow pages: kernel002 topic import is
//!   deterministic; documented startup constants match the product source.
//! * MT-197/MT-198 — documented failure modes are TRIGGERED at runtime and
//!   the observed typed errors must fall inside the documented vocabulary
//!   (identity 400, permission 403 reasons, save 409 conflict, repair-action
//!   vocabulary).
//! * MT-202 — a REAL compiled context bundle cites a UserManual page with
//!   version + source anchor + drift hash.
//! * MT-206 — the state-recovery guide covers the four contract scenarios.
//! * MT-207 — every spec-enrichment seed row targets an anchor that exists
//!   in the CURRENT Master Spec bundle.
//! * MT-208 — missing-page / legacy-redirect / orphan-navigation fixtures
//!   drive their negative verdicts.

#[allow(dead_code)]
mod user_manual_support;

// WP-KERNEL-012 MT-109 / LM-RLS-002: the router proof runs as an authenticated record user
// (persisted account session + live native-MCP channel binding) in an Owner-created workspace.
#[path = "account_session_support/mod.rs"]
mod account_session_support;

use account_session_support::AccountFixture;
use futures::FutureExt;
use handshake_core::api;
use handshake_core::kernel::model_manual::kernel002_no_context_model_manual;
use handshake_core::knowledge_document::embed::{BrokenEmbedRepair, EmbedRefKind, EmbedTarget};
use handshake_core::knowledge_retrieval::budget::PriorityTier;
use handshake_core::knowledge_retrieval::compiler::{BundleTargetKind, ContextBundleCompilerV2};
use handshake_core::knowledge_retrieval::plan::RetrievalTrace;
use handshake_core::knowledge_retrieval::planner::{
    AuthoritativeHandle, CheapestAuthoritativePathPlanner, RetrievalRequest,
};
use handshake_core::storage::knowledge::KnowledgeStore;
use handshake_core::storage::surreal::{
    SurrealStorageConfig, SurrealUserManualKnowledgeStore, DEFAULT_STORE_DIRECTORY,
    HANDSHAKE_DATA_DIR_ENV,
};
use handshake_core::swarm_orchestration::resource_scope::{
    AccessSpaceRef, ActorPrincipalId, AuthenticatedSessionRef, ExactResourceScopeAttribution,
    OwnerAccountId, WorkspaceScopeRef,
};
use handshake_core::user_manual::bundle_bridge::{
    ensure_manual_page_entity, manual_bundle_candidate,
};
use handshake_core::user_manual::fixtures::{delete_page, insert_orphan_page, unreachable_pages};
use handshake_core::user_manual::freshness::{check_freshness, FreshnessVerdictKind};
use handshake_core::user_manual::seed::{ensure_seeded, seed_corpus};
use handshake_core::user_manual::spec_seed::spec_enrichment_seed;
use handshake_core::user_manual::store::UserManualStore;
use serde_json::{json, Value};
use std::future::Future;
use std::panic::AssertUnwindSafe;
use std::path::PathBuf;
use std::pin::Pin;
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

// ---------------------------------------------------------------------------
// MT-196.
// ---------------------------------------------------------------------------

/// MT-196 (+ UMMIG-002 mapping law): every kernel002 manual topic and every
/// instruction line is present, verbatim, on the seeded
/// kernel-write-governance page — the legacy struct maps deterministically
/// into UserManual authority.
#[tokio::test]
async fn mt196_kernel002_manual_topics_are_seeded_as_pages() {
    with_manual_store(|kpg| Box::pin(mt196_kernel002_manual_topics_are_seeded_as_pages_proof(kpg)))
        .await;
}

async fn mt196_kernel002_manual_topics_are_seeded_as_pages_proof(kpg: &ManualTestBackend) {
    ensure_seeded(&kpg.db).await.expect("seed");
    let store = UserManualStore::new(&kpg.db);
    let (_, sections, _) = store
        .get_page_by_slug("kernel-write-governance")
        .await
        .expect("page query")
        .expect("kernel-write-governance seeded");

    let kernel_manual = kernel002_no_context_model_manual();
    for kernel_section in kernel_manual.sections {
        let seeded = sections
            .iter()
            .find(|s| s.title == kernel_section.title)
            .unwrap_or_else(|| panic!("kernel002 topic '{}' not seeded", kernel_section.title));
        for instruction in kernel_section.instructions {
            assert!(
                seeded.body_md.contains(instruction),
                "kernel002 instruction missing from '{}': {instruction}",
                kernel_section.title
            );
        }
    }
}

#[test]
fn startup_manual_explains_account_duration_and_session_end() {
    let corpus = seed_corpus();
    let section = corpus
        .pages
        .iter()
        .find(|page| page.slug == "startup-and-run-commands")
        .expect("startup page")
        .sections
        .iter()
        .find(|section| section.title == "Set up the owner, sign in, mount a workspace")
        .expect("sign-in instructions");
    for instruction in [
        "12 hours from sign-in",
        "Settings > Account",
        "For a set time",
        "1 minute to 365 days (8,760 hours or 525,600 minutes)",
        "Until Handshake closes",
        "Only the person at this computer",
        "future sign-ins on this account",
        "Apply signs you out immediately",
        "On restart, sign in again",
        "PUT /authority/session/lifetime",
        r#"{"mode":"fixed","minutes":720}"#,
        r#"{"mode":"until_close"}"#,
    ] {
        assert!(section.body_md.contains(instruction), "missing {instruction}");
    }
}

/// MT-196: the documented startup constants (bind address and embedded-store
/// data directory) match the product. The default bind address is private to
/// `backend_runtime/configuration.rs` and the `/api` mounts to
/// `backend_runtime/mod.rs`, so the documented values are pinned against those
/// owners; the data-directory contract is checked directly through
/// [`SurrealStorageConfig`].
#[tokio::test]
async fn mt196_documented_startup_constants_match_product_source() {
    with_manual_store(|kpg| {
        Box::pin(mt196_documented_startup_constants_match_product_source_proof(kpg))
    })
    .await;
}

async fn mt196_documented_startup_constants_match_product_source_proof(kpg: &ManualTestBackend) {
    ensure_seeded(&kpg.db).await.expect("seed");
    let store = UserManualStore::new(&kpg.db);
    let (_, sections, _) = store
        .get_page_by_slug("startup-and-run-commands")
        .await
        .expect("page query")
        .expect("startup page seeded");
    let page_text: String = sections
        .iter()
        .map(|s| s.body_md.clone())
        .collect::<Vec<_>>()
        .join("\n");

    let crate_root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let configuration_rs =
        std::fs::read_to_string(crate_root.join("src/backend_runtime/configuration.rs"))
            .expect("read backend_runtime/configuration.rs");
    let runtime_rs = std::fs::read_to_string(crate_root.join("src/backend_runtime/mod.rs"))
        .expect("read backend_runtime/mod.rs");
    let configured = SurrealStorageConfig::for_data_dir("mt196-proof-data")
        .expect("construct embedded SurrealDB config");

    assert!(page_text.contains("127.0.0.1:37501"));
    assert!(
        configuration_rs.contains("std::env::var(\"HANDSHAKE_BACKEND_LISTEN_ADDR\")")
            && configuration_rs.contains("\"127.0.0.1:37501\""),
        "backend_runtime/configuration.rs no longer defaults the backend listener to \
         127.0.0.1:37501 — update startup-and-run-commands"
    );
    assert!(page_text.contains(HANDSHAKE_DATA_DIR_ENV));
    assert!(page_text.contains("embedded SurrealDB"));
    assert!(page_text.contains("platform-local application data directory"));
    assert!(page_text.contains("no database server or daemon"));
    assert!(!page_text.contains("5544"));
    assert!(!page_text.contains("managed_pgdata"));
    assert!(configured.path().ends_with(DEFAULT_STORE_DIRECTORY));
    // The documented mounts exist in the runtime (`/api` nest + merge at root).
    assert!(runtime_rs.contains(".merge(api_routes.clone())"));
    assert!(runtime_rs.contains(".nest(\"/api\", api_routes)"));
}

// ---------------------------------------------------------------------------
// MT-197 / MT-198: documented failure modes triggered at runtime.
// ---------------------------------------------------------------------------

struct RouterFixture<'a> {
    kpg: &'a ManualTestBackend,
    base: String,
    _server: ServerGuard,
    http: reqwest::Client,
    account: AccountFixture,
}

async fn router_fixture(kpg: &ManualTestBackend) -> RouterFixture<'_> {
    ensure_seeded(&kpg.db).await.expect("seed");
    let account = AccountFixture::install(kpg.db.storage()).await;
    let state = app_state_for(&kpg.db).await;
    let (base, server) = start_server(api::routes(state)).await;
    RouterFixture {
        kpg,
        base,
        _server: ServerGuard(server),
        http: account.client(),
        account,
    }
}

fn doc_headers(req: reqwest::RequestBuilder, actor_kind: &str) -> reqwest::RequestBuilder {
    req.header("x-hsk-actor-id", "um-content-test")
        .header("x-hsk-kernel-task-run-id", "UM-CONTENT")
        .header("x-hsk-session-run-id", "UMS-CONTENT-1")
        .header("x-hsk-actor-kind", actor_kind)
}

/// MT-197/MT-198: the documented failure table is LIVE-VERIFIED — each
/// triggered failure must answer with a code the failure-modes page
/// documents for that surface (doc-vs-runtime in the direction that
/// matters: observed behavior ∈ documented vocabulary).
#[tokio::test]
async fn mt198_documented_failure_modes_match_runtime() {
    with_manual_store(|kpg| Box::pin(mt198_documented_failure_modes_match_runtime_proof(kpg)))
        .await;
}

async fn mt198_documented_failure_modes_match_runtime_proof(kpg: &ManualTestBackend) {
    let fx = router_fixture(kpg).await;
    let store = UserManualStore::new(&fx.kpg.db);
    let (_, sections, _) = store
        .get_page_by_slug("failure-modes-and-recovery")
        .await
        .expect("page query")
        .expect("failure page seeded");
    let vocab: Value = sections
        .iter()
        .find_map(|s| s.body_json.clone())
        .expect("failure page carries the machine-readable vocabulary");
    let documented = |family: &str, code: &str| -> bool {
        vocab[family]
            .as_array()
            .map(|codes| codes.iter().any(|c| c == code))
            .unwrap_or(false)
    };

    // 1a) Authority law (code-nav): the account session and its workspace grant
    //     are decided before the request is validated, so a workspace the account
    //     cannot read answers the constant 403 although the identity headers are
    //     missing too.
    let ungranted = fx
        .http
        .get(format!(
            "{}/knowledge/code/symbols?workspace_id=x&name=y",
            fx.base
        ))
        .send()
        .await
        .expect("ungranted nav probe");
    assert_eq!(ungranted.status(), 403);
    let ungranted_body: Value = ungranted.json().await.expect("ungranted nav json");
    assert_eq!(ungranted_body["error"], "HSK-403-PROTECTED-RESOURCE");
    for family in [
        "documents",
        "ingestion",
        "code_nav",
        "retrieval",
        "memory",
        "loom",
        "crdt",
    ] {
        assert!(
            documented(family, "HSK-403-PROTECTED-RESOURCE"),
            "the failure page must document the constant authority denial for {family}"
        );
    }

    // 1b) Identity law (code-nav): a readable workspace with missing identity
    //     headers -> 400 bad_request.
    let workspace_id = fx
        .account
        .create_workspace(&app_state_for(&fx.kpg.db).await)
        .await;
    let nav = fx
        .http
        .get(format!(
            "{}/knowledge/code/symbols?workspace_id={workspace_id}&name=y",
            fx.base
        ))
        .send()
        .await
        .expect("nav probe");
    assert_eq!(nav.status(), 400);
    let nav_body: Value = nav.json().await.expect("nav json");
    assert_eq!(nav_body["error"], "bad_request");
    assert!(
        documented("code_nav", "bad_request"),
        "code-nav answered 'bad_request' which the failure page does not document"
    );

    // 2) Permission law (documents): cloud_model write -> 403 forbidden with
    //    the documented stable reason.
    let create = doc_headers(
        fx.http.post(format!("{}/knowledge/documents", fx.base)),
        "operator",
    )
    .json(&json!({"workspace_id": workspace_id, "title": "doc-vs-runtime"}))
    .send()
    .await
    .expect("create document");
    assert_eq!(create.status(), 200, "operator create must succeed");
    let created: Value = create.json().await.expect("create json");
    let document_id = created["document"]["rich_document_id"]
        .as_str()
        .expect("rich_document_id in create response")
        .to_string();

    let denied = doc_headers(
        fx.http.put(format!(
            "{}/knowledge/documents/{document_id}/save",
            fx.base
        )),
        "cloud_model",
    )
    .json(&json!({"expected_version": 1, "content_json": {"type": "doc", "content": []}}))
    .send()
    .await
    .expect("cloud_model save");
    assert_eq!(
        denied.status(),
        403,
        "cloud_model write must be denied (documented)"
    );
    let denied_body: Value = denied.json().await.expect("denied json");
    let denied_code = denied_body["error"].as_str().unwrap();
    assert!(
        documented("documents", denied_code),
        "documents surface answered '{denied_code}' undocumented"
    );
    assert!(
        denied_body.to_string().contains("cloud_model"),
        "denial must carry the documented stable cloud_model reason: {denied_body}"
    );

    // 3) Concurrency law (documents): stale expected_version -> 409 conflict.
    let conflict = doc_headers(
        fx.http.put(format!(
            "{}/knowledge/documents/{document_id}/save",
            fx.base
        )),
        "operator",
    )
    .json(&json!({"expected_version": 999, "content_json": {"type": "doc", "content": []}}))
    .send()
    .await
    .expect("stale save");
    assert_eq!(
        conflict.status(),
        409,
        "stale expected_version must 409 (documented)"
    );
    let conflict_body: Value = conflict.json().await.expect("conflict json");
    assert!(documented(
        "documents",
        conflict_body["error"].as_str().unwrap()
    ));

    // 4) UserManual surface: unknown slug -> 404 not_found (documented).
    let manual_missing = fx
        .http
        .get(format!("{}/usermanual/pages/zzz-missing", fx.base))
        .send()
        .await
        .expect("manual missing");
    assert_eq!(manual_missing.status(), 404);
    let manual_body: Value = manual_missing.json().await.expect("manual 404 json");
    assert!(documented(
        "usermanual",
        manual_body["error"].as_str().unwrap()
    ));
}

/// MT-198: the documented embed law and repair-action vocabulary match the
/// live types exactly (4 typed constructor errors; relink|reresolve|remove).
#[tokio::test]
async fn mt198_embed_law_and_repair_vocabulary_match_types() {
    with_manual_store(|kpg| Box::pin(mt198_embed_law_and_repair_vocabulary_match_types_proof(kpg)))
        .await;
}

async fn mt198_embed_law_and_repair_vocabulary_match_types_proof(kpg: &ManualTestBackend) {
    ensure_seeded(&kpg.db).await.expect("seed");
    let store = UserManualStore::new(&kpg.db);
    let (_, sections, _) = store
        .get_page_by_slug("rich-documents-surface")
        .await
        .expect("page query")
        .expect("rich documents page seeded");
    let page_text: String = sections
        .iter()
        .map(|s| s.body_md.clone())
        .collect::<Vec<_>>()
        .join("\n");

    // Documented repair actions == the live enum's offers.
    let repair = BrokenEmbedRepair::new(
        "KBL-doc-test",
        EmbedTarget::new(EmbedRefKind::Media, "missing-media-id").expect("typed target"),
        "media id not found",
    );
    assert_eq!(repair.available_actions.len(), 3);
    for action in &repair.available_actions {
        let name = format!("{action:?}").to_lowercase();
        assert!(
            page_text.to_lowercase().contains(&name),
            "repair action '{name}' is offered by the product but not documented"
        );
    }

    // Documented embed-target rejections == the live constructor behavior.
    assert!(EmbedTarget::new(EmbedRefKind::Media, "").is_err());
    assert!(EmbedTarget::new(EmbedRefKind::Media, "C:\\evil\\path.png").is_err());
    assert!(EmbedTarget::new(EmbedRefKind::Url, "ftp://nope").is_err());
    assert!(EmbedTarget::new(EmbedRefKind::Media, "javascript:alert(1)").is_err());
    let safety_text: String = {
        let (_, safety_sections, _) = store
            .get_page_by_slug("permissions-and-safety")
            .await
            .expect("safety page query")
            .expect("safety page seeded");
        safety_sections
            .iter()
            .map(|s| s.body_md.clone())
            .collect::<Vec<_>>()
            .join("\n")
    };
    for documented_reason in ["empty", "absolute path", "non-http url", "scheme not"] {
        assert!(
            safety_text.to_lowercase().contains(documented_reason),
            "embed rejection reason '{documented_reason}' undocumented"
        );
    }
}

// ---------------------------------------------------------------------------
// MT-202: real compiled bundle cites a manual page.
// ---------------------------------------------------------------------------

/// MT-202: compile a REAL context bundle (real planner, real compiler, real
/// rows) whose candidate is a UserManual page; the persisted item citation
/// carries slug + manual version + section anchor + drift hash, and the
/// bundle target kind is user_manual_page. The mirror goes through the scoped
/// store again, as at 98efa4d0. It runs on the owner connection of the fixture:
/// it does not prove the mirror for a signed-in person, whom the table rules of
/// `knowledge_entities` admit to no manual page.
#[tokio::test]
async fn mt202_bundle_cites_manual_page_with_version_and_anchor() {
    with_manual_store(|kpg| {
        Box::pin(mt202_bundle_cites_manual_page_with_version_and_anchor_proof(kpg))
    })
    .await;
}

async fn mt202_bundle_cites_manual_page_with_version_and_anchor_proof(kpg: &ManualTestBackend) {
    ensure_seeded(&kpg.db).await.expect("seed");
    let workspace_id = kpg.create_workspace().await;
    let store = UserManualStore::new(&kpg.db);
    let (page, sections, _) = store
        .get_page_by_slug("state-recovery-guide")
        .await
        .expect("page query")
        .expect("state-recovery-guide seeded");
    let section = &sections[0];

    let knowledge_store = SurrealUserManualKnowledgeStore::new(kpg.db.storage().clone());
    let scope = ExactResourceScopeAttribution {
        owner_account_id: OwnerAccountId::mint(),
        actor_principal_id: ActorPrincipalId::mint(),
        authenticated_session_id: AuthenticatedSessionRef::mint(),
        access_space_id: AccessSpaceRef::mint(),
        workspace_id: WorkspaceScopeRef::new(workspace_id.clone()).expect("valid workspace scope"),
    };
    let first = ensure_manual_page_entity(&knowledge_store, &scope, &page)
        .await
        .expect("manual page entity");
    assert!(first.changed, "the first mirror writes the entity");
    assert_eq!(first.entity.entity_kind.as_str(), "user_manual_page");
    assert_eq!(first.entity.workspace_id, workspace_id);

    // Idempotent: re-mirroring in the same scope keeps the entity and its receipt.
    let again = ensure_manual_page_entity(&knowledge_store, &scope, &page)
        .await
        .expect("re-mirror");
    assert!(!again.changed, "an identical mirror writes nothing");
    assert_eq!(again.entity.entity_id, first.entity.entity_id);
    assert_eq!(again.event_ledger_event_id, first.event_ledger_event_id);
    let entity = first.entity;

    let planner = CheapestAuthoritativePathPlanner::new(&kpg.db);
    let request = RetrievalRequest::discovery(&workspace_id, "how do I recover state")
        .with_handle(AuthoritativeHandle::EntityId(entity.entity_id.clone()));
    let planned = planner.plan(&request).await.expect("plan");
    let mut trace = RetrievalTrace::for_plan(&planned.plan);

    let candidate = manual_bundle_candidate(
        &page,
        section,
        &entity.entity_id,
        PriorityTier::Authoritative,
        40,
        0.95,
    );
    // The candidate names the mirrored entity and carries the full drift hash and the seed receipt.
    assert_eq!(candidate.ref_id, entity.entity_id);
    let snippet = candidate
        .snippet
        .as_ref()
        .expect("manual candidate carries a citation");
    assert_eq!(snippet.content_sha256, page.content_hash);
    assert!(
        page.ledger_event_id.is_some(),
        "a seeded page has a receipt"
    );
    assert_eq!(snippet.extraction_receipt_event_id, page.ledger_event_id);
    let compiled = ContextBundleCompilerV2::new(&kpg.db)
        .compile(
            &workspace_id,
            "ktr-um-202",
            "sr-um-202",
            BundleTargetKind::UserManualPage,
            &page.slug,
            &planned.plan,
            &mut trace,
            &[candidate],
            None,
            None,
        )
        .await
        .expect("compile bundle");

    let (bundle, items) = kpg
        .db
        .get_knowledge_context_bundle(&compiled.bundle_id)
        .await
        .expect("load bundle")
        .expect("bundle persisted");
    assert_eq!(items.len(), 1);
    let citation = items[0]
        .citation
        .as_deref()
        .expect("manual citation persisted");
    assert!(
        citation.contains("usermanual:state-recovery-guide@"),
        "citation must carry slug+version: {citation}"
    );
    assert!(
        citation.contains(&page.manual_version),
        "citation must carry the manual version: {citation}"
    );
    assert!(
        citation.contains(&format!("#{}-{}", section.section_kind, section.position)),
        "citation must carry the section source anchor: {citation}"
    );
    assert!(
        citation.contains(&page.content_hash[..8]),
        "citation must carry the drift hash prefix: {citation}"
    );
    // The bundle itself is targeted at the manual page.
    assert!(bundle
        .allowed_context
        .to_string()
        .contains("user_manual_page"));
}

// ---------------------------------------------------------------------------
// MT-206 / MT-207.
// ---------------------------------------------------------------------------

/// MT-206: the state-recovery guide covers all four contract scenarios.
#[tokio::test]
async fn mt206_state_recovery_guide_covers_contract_scenarios() {
    with_manual_store(|kpg| {
        Box::pin(mt206_state_recovery_guide_covers_contract_scenarios_proof(
            kpg,
        ))
    })
    .await;
}

async fn mt206_state_recovery_guide_covers_contract_scenarios_proof(kpg: &ManualTestBackend) {
    ensure_seeded(&kpg.db).await.expect("seed");
    let store = UserManualStore::new(&kpg.db);
    let (page, sections, _) = store
        .get_page_by_slug("state-recovery-guide")
        .await
        .expect("page query")
        .expect("state-recovery-guide seeded");
    assert_eq!(page.page_kind, "state_recovery");
    assert!(sections.len() >= 4, "four recovery scenarios expected");
    let all_text: String = sections
        .iter()
        .map(|s| format!("{}\n{}", s.title, s.body_md))
        .collect::<Vec<_>>()
        .join("\n")
        .to_lowercase();
    for scenario in [
        "compaction",
        "interrupted microtask",
        "failed build",
        "validation reentry",
    ] {
        assert!(
            all_text.contains(scenario),
            "state-recovery guide missing scenario '{scenario}'"
        );
    }
    for section in &sections {
        assert_eq!(section.section_kind, "recovery");
    }
}

/// MT-224: the state-recovery guide must cover the live parallel-swarm
/// state-recovery APIs by symbol, not just prose. The source-symbol check
/// keeps the page tied to runtime code instead of an invented manual.
#[tokio::test]
async fn mt224_parallel_swarm_manual_patch_covers_live_runtime_symbols() {
    with_manual_store(|kpg| {
        Box::pin(mt224_parallel_swarm_manual_patch_covers_live_runtime_symbols_proof(kpg))
    })
    .await;
}

async fn mt224_parallel_swarm_manual_patch_covers_live_runtime_symbols_proof(
    kpg: &ManualTestBackend,
) {
    ensure_seeded(&kpg.db).await.expect("seed");
    let store = UserManualStore::new(&kpg.db);
    let (_, sections, anchors) = store
        .get_page_by_slug("state-recovery-guide")
        .await
        .expect("page query")
        .expect("state-recovery-guide seeded");
    let section = sections
        .iter()
        .find(|s| s.title == "Parallel swarm operation and recovery")
        .expect("state-recovery-guide must include the MT-224 parallel swarm section");

    let expected_symbols = [
        "AgentLaneIdentity",
        "claim_work_surface",
        "record_role_mailbox_handoff",
        "resolve_backend_navigation_quiet",
        "record_checkpoint",
        "recover_from_checkpoint",
        "enqueue_indexing_lease",
        "try_acquire_indexing_lease",
        "record_quiet_background_work",
        "project_swarm_dashboard",
        "build_handoff_compression_template",
    ];
    let crate_root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let runtime =
        std::fs::read_to_string(crate_root.join("src/swarm_orchestration/state_recovery.rs"))
            .expect("read state_recovery.rs");
    let body_json = section
        .body_json
        .as_ref()
        .expect("parallel swarm section must carry machine-readable runtime symbols");
    for symbol in expected_symbols {
        assert!(
            runtime.contains(symbol),
            "runtime no longer exposes {symbol}; update MT-224 manual coverage"
        );
        assert!(
            section.body_md.contains(symbol),
            "manual section does not name live symbol {symbol}"
        );
        assert!(
            body_json["runtime_symbols"]
                .as_array()
                .expect("runtime_symbols array")
                .iter()
                .any(|value| value.as_str() == Some(symbol)),
            "manual body_json runtime_symbols missing {symbol}"
        );
    }

    let expected_negative_tests = [
        "mt223_interrupted_indexing_start_failure_leaves_no_swarm_or_kir_receipts",
        "mt223_quiet_receipt_failure_rolls_back_index_run_and_lease",
        "mt223_stale_indexing_lease_enqueue_does_not_leapfrog_queued_writer",
        "mt223_restart_after_close_reopen_reconstructs_swarm_state_from_surrealdb",
    ];
    let test_source =
        std::fs::read_to_string(crate_root.join("tests/parallel_swarm_state_recovery_tests.rs"))
            .expect("read parallel swarm tests");
    for test_name in expected_negative_tests {
        assert!(
            test_source.contains(test_name),
            "runtime proof {test_name} missing; update MT-224 manual evidence"
        );
        assert!(
            section.body_md.contains(test_name),
            "manual section does not cite runtime proof {test_name}"
        );
    }

    for target in [
        "backend-navigation-and-identity",
        "quickstart-state-recovery",
    ] {
        assert!(
            anchors
                .iter()
                .any(|a| a.anchor_kind == "page_link" && a.anchor_value == target),
            "state-recovery-guide missing page link to {target}"
        );
    }
}

/// MT-207: every spec-enrichment seed row targets an anchor that EXISTS in
/// the current Master Spec bundle — the prepared wording can be lifted
/// without archaeology. SKIPs only when the spec bundle is not checked out.
#[test]
fn mt207_spec_seed_anchors_exist_in_current_bundle() {
    let crate_root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let modules_dir = crate_root
        .ancestors()
        .nth(3)
        .map(|root| root.join(".GOV/spec/master-spec-v02.193/spec-modules"));
    let Some(modules_dir) = modules_dir.filter(|d| d.is_dir()) else {
        eprintln!("SKIP mt207_spec_seed_anchors: spec bundle not present in this checkout");
        return;
    };
    for row in spec_enrichment_seed() {
        let module_path = modules_dir.join(row.target_module);
        assert!(
            module_path.is_file(),
            "{}: spec module {} does not exist",
            row.seed_id,
            row.target_module
        );
        let content = std::fs::read_to_string(&module_path).expect("read spec module");
        assert!(
            content.contains(row.target_anchor),
            "{}: anchor '{}' not found in {} — seed row points at a vanished anchor",
            row.seed_id,
            row.target_anchor,
            row.target_module
        );
    }
}

/// MT-204/MT-207: the model-facing manual and the prepared spec seed must
/// name the full freshness verdict vocabulary. Non-page corpus rows are now
/// freshness authority too, so stale docs here would teach models to ignore
/// tool, feature, or legacy-alias drift.
#[test]
fn mt204_freshness_docs_name_every_verdict_kind() {
    let verdicts = [
        FreshnessVerdictKind::Current.as_str(),
        FreshnessVerdictKind::StaleContent.as_str(),
        FreshnessVerdictKind::MissingPage.as_str(),
        FreshnessVerdictKind::UncoveredSurface.as_str(),
        FreshnessVerdictKind::DanglingAnchor.as_str(),
        FreshnessVerdictKind::UnseededVersion.as_str(),
        FreshnessVerdictKind::MissingToolEntry.as_str(),
        FreshnessVerdictKind::StaleToolEntry.as_str(),
        FreshnessVerdictKind::MissingFeatureEntry.as_str(),
        FreshnessVerdictKind::StaleFeatureEntry.as_str(),
        FreshnessVerdictKind::MissingLegacyAlias.as_str(),
        FreshnessVerdictKind::StaleLegacyAlias.as_str(),
    ];

    let corpus = seed_corpus();
    let manual = corpus
        .pages
        .iter()
        .find(|page| page.slug == "usermanual-surface")
        .expect("usermanual surface page seeded");
    let manual_text = manual
        .sections
        .iter()
        .map(|section| section.body_md.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    let spec_text = spec_enrichment_seed()
        .iter()
        .find(|row| row.seed_id == "UMSPEC-002")
        .expect("UMSPEC-002 seed row")
        .proposed_wording_md;

    for verdict in verdicts {
        assert!(
            manual_text.contains(verdict),
            "seeded usermanual-surface page must document freshness verdict {verdict}"
        );
        assert!(
            spec_text.contains(verdict),
            "UMSPEC-002 must document freshness verdict {verdict}"
        );
    }

    assert!(
        manual_text.contains("changed pages, tool entries, feature entries, and legacy aliases"),
        "recovery guidance must say resync covers non-page corpus rows"
    );
    assert!(
        !manual_text.contains("only changed pages are written"),
        "recovery guidance must not claim resync writes only pages"
    );
}

// ---------------------------------------------------------------------------
// MT-208 fixtures (the families not already driven by the API tests).
// ---------------------------------------------------------------------------

/// MT-208: missing-page fixture — deleting a seeded page yields the
/// missing_page freshness verdict, and reseeding restores it.
#[tokio::test]
async fn mt208_missing_page_fixture_detected_and_healed() {
    with_manual_store(|kpg| Box::pin(mt208_missing_page_fixture_detected_and_healed_proof(kpg)))
        .await;
}

async fn mt208_missing_page_fixture_detected_and_healed_proof(kpg: &ManualTestBackend) {
    ensure_seeded(&kpg.db).await.expect("seed");
    assert_eq!(
        delete_page(&kpg.db, "quickstart-editor")
            .await
            .expect("delete"),
        1
    );

    let report = check_freshness(&kpg.db).await.expect("freshness");
    assert!(!report.fresh);
    assert!(
        report.verdicts.iter().any(|v| {
            v.kind == FreshnessVerdictKind::MissingPage && v.subject == "quickstart-editor"
        }),
        "missing page must be detected"
    );

    ensure_seeded(&kpg.db).await.expect("healing reseed");
    let store = UserManualStore::new(&kpg.db);
    assert!(
        store
            .get_page_by_slug("quickstart-editor")
            .await
            .expect("re-query")
            .is_some(),
        "reseed restores the deleted page"
    );
}

/// MT-208: legacy redirect fixture — known aliases resolve, unknown aliases
/// do not (no fuzzy/implicit resolution).
#[tokio::test]
async fn mt208_legacy_redirect_fixture() {
    with_manual_store(|kpg| Box::pin(mt208_legacy_redirect_fixture_proof(kpg))).await;
}

async fn mt208_legacy_redirect_fixture_proof(kpg: &ManualTestBackend) {
    ensure_seeded(&kpg.db).await.expect("seed");
    let store = UserManualStore::new(&kpg.db);
    let alias = store
        .get_legacy_alias("model_manual_get")
        .await
        .expect("alias query")
        .expect("model_manual_get maps");
    assert_eq!(alias.canonical_kind, "route");
    assert_eq!(alias.canonical_ref, "/usermanual/legacy/model-manual");
    assert!(store
        .get_legacy_alias("model_manual_get_v2_definitely_unknown")
        .await
        .expect("unknown alias query")
        .is_none());
}

/// MT-208: visual-navigation fixture — an orphan page (nothing links to it)
/// is DETECTED by the reachability audit; the seeded corpus itself has no
/// orphans.
#[tokio::test]
async fn mt208_orphan_page_fixture_detected() {
    with_manual_store(|kpg| Box::pin(mt208_orphan_page_fixture_detected_proof(kpg))).await;
}

async fn mt208_orphan_page_fixture_detected_proof(kpg: &ManualTestBackend) {
    ensure_seeded(&kpg.db).await.expect("seed");
    assert!(
        unreachable_pages(&kpg.db).await.expect("audit").is_empty(),
        "seeded corpus must have no orphans"
    );
    let orphan_slug = insert_orphan_page(&kpg.db).await.expect("insert orphan");
    let orphans = unreachable_pages(&kpg.db).await.expect("audit 2");
    assert!(
        orphans.contains(&orphan_slug),
        "navigation audit must flag the orphan (got {orphans:?})"
    );
}

/// WP-1 98efa4d0 tests/diagnostics_source_evidence_matrix_pg_tests.rs:56: a diagnostics surface that
/// the manual calls wired must exist, in the desktop bridge or in the kernel action catalogue. That
/// such a matrix is stored and read back is tested in atelier_kernel_diagnostics_anchor_tests.rs.
#[test]
fn mt172_wired_diagnostics_surfaces_of_the_manual_really_exist() {
    use handshake_core::kernel::action_catalog::kernel002_action_catalog;
    use handshake_core::model_manual::{model_manual, CommandStatus};

    let manual = model_manual();
    let catalog = kernel002_action_catalog();
    let bridge = std::fs::read_to_string(
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../../app/src-tauri/src/inspector.rs"),
    )
    .expect("read the desktop inspector bridge");
    let group = manual
        .feature_groups
        .iter()
        .find(|group| group.id == "diagnostics_source_evidence_matrix")
        .expect("the manual has the diagnostics matrix group");

    let (mut in_bridge, mut in_catalog) = (0, 0);
    for command_id in group.commands {
        let command = manual
            .command_reference
            .iter()
            .find(|command| command.id == *command_id)
            .unwrap_or_else(|| panic!("{command_id} has no command row"));
        if command.status != CommandStatus::Wired {
            continue;
        }
        let channel = command
            .ipc_channel
            .unwrap_or_else(|| panic!("{command_id} is called wired but names no channel"));
        if channel.starts_with("kernel.inspector.") {
            assert!(
                bridge.contains(&format!("\"{channel}\"")),
                "{command_id}: {channel} is not in the desktop bridge"
            );
            in_bridge += 1;
        } else {
            assert!(
                catalog.action(channel).is_some(),
                "{command_id}: {channel} is not in the kernel action catalogue"
            );
            in_catalog += 1;
        }
    }
    assert!(in_bridge > 0 && in_catalog > 0, "both kinds of surface must be checked");
}

/// A signed-in owner finds the manual through the Loom graph search and its visual-debug view. Red before the repair:
/// both manual tables are closed to a login, so the search returned no page and no section.
#[tokio::test]
async fn mt172_a_signed_in_owner_finds_the_manual_by_graph_search() {
    with_manual_store(|kpg| {
        Box::pin(mt172_a_signed_in_owner_finds_the_manual_by_graph_search_proof(
            kpg,
        ))
    })
    .await;
}

async fn mt172_a_signed_in_owner_finds_the_manual_by_graph_search_proof(kpg: &ManualTestBackend) {
    const SLUG: &str = "kernel-write-governance";
    let fx = router_fixture(kpg).await;
    let workspace_id = fx
        .account
        .create_workspace(&app_state_for(&kpg.db).await)
        .await;
    let loom = format!("{}/workspaces/{workspace_id}/loom", fx.base);
    let get = async |url: String, query: &[(&str, &str)]| -> Value {
        let response = fx
            .http
            .get(&url)
            .query(query)
            .send()
            .await
            .expect("send the request");
        assert_eq!(response.status(), 200, "{url} {query:?}");
        response.json().await.expect("json")
    };
    let search = async |query: &[(&str, &str)]| -> Vec<Value> {
        get(format!("{loom}/graph-search"), query)
            .await
            .as_array()
            .expect("search results")
            .clone()
    };

    for query in [
        vec![("q", SLUG), ("limit", "500")],
        vec![("q", SLUG), ("limit", "500"), ("source_kinds", "user_manual_page")],
    ] {
        let hits = search(&query).await;
        let page: Vec<&Value> = hits.iter().filter(|hit| hit["ref_id"] == SLUG).collect();
        assert_eq!(page.len(), 1, "{query:?} finds the page once: {hits:?}");
        assert_eq!(page[0]["metadata"]["authority_table"], "user_manual_sections", "with the text of a section");
        // The search names nothing that the public manual route does not show for the same page.
        for hit in &hits {
            assert_eq!(hit["source_kind"], "user_manual_page", "{hit}");
            let slug = hit["ref_id"].as_str().expect("slug");
            let shown = get(format!("{}/usermanual/pages/{slug}", fx.base), &[]).await;
            assert_eq!(shown["page"]["status"], "current");
            assert_eq!(hit["title"], shown["page"]["title"]);
            if hit["metadata"]["authority_table"] == "user_manual_sections" {
                let excerpt = hit["excerpt"].as_str().expect("excerpt");
                let sections = shown["sections"].as_array().expect("sections");
                let titles: Vec<&str> = sections.iter().filter_map(|section| section["title"].as_str()).collect();
                assert!(titles.iter().any(|title| excerpt.starts_with(title)), "{hit} is not in {titles:?}");
            }
        }
    }

    let nothing = uuid::Uuid::now_v7().simple().to_string();
    assert!(search(&[("q", nothing.as_str())]).await.is_empty());
    assert!(
        search(&[("q", SLUG), ("source_kinds", "document")])
            .await
            .is_empty(),
        "another source kind excludes the manual"
    );

    let block: Value = fx
        .http
        .post(format!("{loom}/blocks"))
        .json(&json!({"content_type": "note", "title": "start"}))
        .send()
        .await
        .expect("create the start block")
        .json()
        .await
        .expect("block json");
    let start = block["block_id"].as_str().expect("block id");
    let expected = search(&[("q", SLUG), ("limit", "100")]).await;
    let snapshot = get(
        format!("{loom}/visual-debug"),
        &[("start_block_id", start), ("q", SLUG), ("limit", "100")],
    )
    .await;
    assert!(!expected.is_empty());
    assert_eq!(snapshot["search"]["result_count"], expected.len());
    let refs = |rows: &[Value]| -> Vec<(Value, Value)> {
        rows.iter()
            .map(|row| (row["ref_id"].clone(), row["title"].clone()))
            .collect()
    };
    assert_eq!(
        refs(snapshot["search"]["results"].as_array().expect("results")),
        refs(&expected)
    );
}

/// The manual names the two routes that read a model lane run among the routes with the constant refusal, and says what
/// they answer for a run that the caller may not read.
#[test]
fn mt172_the_manual_names_the_refusals_of_the_model_lane_diagnostics_routes() {
    let corpus = seed_corpus();
    let page = corpus
        .pages
        .iter()
        .find(|page| page.slug == "backend-navigation-and-identity")
        .expect("the page about identity");
    let section = page
        .sections
        .iter()
        .find(|section| section.title == "Server-owned product-local resource scope")
        .expect("the section about the scope");
    let exception = &section.body_json.as_ref().expect("the section json")["errors_exception"];
    let routes = exception["routes"].as_array().expect("routes with the constant refusal");
    for route in [
        "GET /swarm/model-lanes/diagnostics/latest",
        "GET /swarm/model-lanes/diagnostics/:run_id",
    ] {
        assert!(routes.iter().any(|named| named == route), "{route}");
    }
    assert_eq!(
        exception["workspace_mounted"],
        serde_json::json!({"status": 403, "error": "HSK-403-PROTECTED-RESOURCE"})
    );
    assert_eq!(
        exception["no_workspace_mounted"],
        serde_json::json!({"status": 503, "code": "workspace_activation_required"})
    );
    for sentence in [
        "the `/diagnostics` routes, `/swarm/model-lanes/diagnostics/latest`, \
         `/swarm/model-lanes/diagnostics/{run_id}` and the operator-chat model list",
        "The two `/swarm/model-lanes/diagnostics` routes always work on the mounted workspace. A run that the \
         caller may not read answers 404 `MODEL_LANE_DIAGNOSTICS_NOT_FOUND`, like a run that does not exist.",
    ] {
        assert!(section.body_md.contains(sentence), "the section does not say: {sentence}");
    }
}

/// The manual names the workspace that a Loom lookup compares, the three forms in which a selecting decision names the
/// model of a stage, and that nothing is compared without them.
#[test]
fn mt172_the_manual_names_the_loom_workspace_and_the_models_of_routing_stages() {
    let corpus = seed_corpus();
    for (slug, sentences) in [
        (
            "model-lane-navigation",
            &[
                "`loom_block_id` finds the run whose stored context handoff names that Loom block and the \
                 workspace of the request together in one `loom_refs` entry",
            ][..],
        ),
        (
            "operator-chat-launch",
            &[
                "when the `diagnostic_payload` of its selecting decision holds `routing_stage_models`: an \
                 object with exactly one entry for each model stage, under its `stage_id`, and no other entry.",
                "The entry of a local stage is `{artifact_sha256}`",
                "The entry of a cloud stage is `{official_cli_provider, model}` or `{byok_provider, model}`.",
                "Without the key nothing is compared",
            ][..],
        ),
    ] {
        let page = corpus
            .pages
            .iter()
            .find(|page| page.slug == slug)
            .unwrap_or_else(|| panic!("no manual page {slug}"));
        for sentence in sentences {
            assert!(
                page.sections.iter().any(|section| section.body_md.contains(sentence)),
                "{slug} does not say: {sentence}"
            );
        }
    }
}

/// MT-172 checks 1 and 2: the PoseKit quickstart starts on the screen, continues with the calls, and
/// is reachable from the table of contents.
#[test]
fn ckc_posekit_quickstart_is_native_first_and_reachable() {
    let corpus = seed_corpus();
    let page = |slug: &str| {
        corpus
            .pages
            .iter()
            .find(|page| page.slug == slug)
            .unwrap_or_else(|| panic!("no manual page {slug}"))
    };
    assert!(
        page("manual-toc")
            .anchors
            .iter()
            .any(|anchor| anchor.anchor_kind == "page_link" && anchor.anchor_value == "quickstart-posekit"),
        "the table of contents does not link the PoseKit quickstart"
    );
    let steps = &page("quickstart-posekit")
        .sections
        .iter()
        .find(|section| section.title == "Steps")
        .expect("steps section")
        .body_md;
    let mut from = 0;
    for step in [
        "WINDOW > ATELIER > CastKit",
        "`atelier-tab-posekit`",
        "`atelier-pose-source-ref`",
        "`atelier-pose-export-openpose`",
        "`atelier-pose-export-status`",
        "`POST /atelier/posekit/openpose-export`",
        "`GET /atelier/posekit/openpose-png/bytes?artifact_ref=<ref>`",
    ] {
        let at = steps[from..]
            .find(step)
            .unwrap_or_else(|| panic!("the steps do not name {step} in this place"));
        from += at + step.len();
    }
}
