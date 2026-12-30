//! The compiled-in UserManual seed corpus and the idempotent seeder.
//!
//! * MT-196 UserManualPurposeAndWorkflowPages — purpose, core workflows,
//!   startup/run commands, expected inputs/outputs, navigation paths.
//! * MT-197 UserManualToolPrimitiveCatalog — tools, primitives, APIs, backend
//!   navigation commands, visual-debug surfaces, safe usage (tool entries are
//!   generated from [`registry::wp009_surface_registry`] + the legacy static
//!   manifest so the catalog can never drift from the declared inventory).
//! * MT-198 UserManualFailureRecoveryPages — common failures, diagnostics,
//!   recovery steps, repair queues, stale state, and embedded-store behavior.
//! * MT-199 UserManualModelQuickstartBundles — per-area quickstart pages.
//! * MT-206 UserManualStateRecoveryGuide — session compaction, interrupted
//!   MTs, failed builds, validation reentry.
//!
//! ACCURACY IS LAW: every command, route, header, error code, permission
//! decision, and port documented here is exercised by the doc-vs-runtime
//! consistency tests (`tests/user_manual_content_tests.rs`,
//! `tests/user_manual_api_tests.rs`). A seed claim the product does not
//! honor is a test failure, not a doc nit.
//!
//! Seeding is idempotent: pages/tools short-circuit on content hash, receipts
//! (`KNOWLEDGE_USER_MANUAL_ENTRY_RECORDED`) are appended only for changed
//! rows, and the corpus version lands in `user_manual_versions`.

use chrono::Utc;
use serde_json::json;

use super::migration_plan::naming_migration_plan;
use super::registry::{user_manual_access_points, wp009_surface_registry, SurfaceGroup};
use super::store::{
    sha256_hex, LegacyAliasRow, NewManualAnchor, NewManualSection, NewUserManualPage,
    UserManualFeatureEntry, UserManualPage, UserManualStore, UserManualToolEntry, LIST_CAP,
};
use super::USER_MANUAL_VERSION;
use crate::kernel::crdt::actor_site::{
    KnowledgeActorKind, KNOWLEDGE_ACTOR_IDENT_MAX_LEN, KNOWLEDGE_SITE_ID_DERIVATION_V1,
};
use crate::kernel::crdt::rich_document_snapshot::RICH_DOCUMENT_SCHEMA_ID;
use crate::kernel::crdt::state_vector::KNOWLEDGE_STATE_VECTOR_PREFIX_V1;
use crate::kernel::crdt::yjs_bridge::{YJS_UPDATE_ENCODING_V1, YJS_UPDATE_ENVELOPE_SCHEMA_ID};
use crate::kernel::model_manual::kernel002_no_context_model_manual;
use crate::model_manual::{model_manual, CommandStatus};
use crate::storage::surreal::{
    SurrealDatabase, SurrealStorage, DEFAULT_DRAIN_GRACE, DEFAULT_ENGINE_QUERY_TIMEOUT,
    DEFAULT_ENGINE_TRANSACTION_TIMEOUT, DEFAULT_SHUTDOWN_WAIT, DEFAULT_STATEMENT_TIMEOUT,
};
use crate::storage::StorageResult;

/// Everything the seeder writes.
pub struct SeedCorpus {
    pub pages: Vec<NewUserManualPage>,
    pub tools: Vec<UserManualToolEntry>,
    pub features: Vec<UserManualFeatureEntry>,
    pub aliases: Vec<LegacyAliasRow>,
}

/// What one `ensure_seeded` run changed.
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct SeedReport {
    pub manual_version: String,
    pub seed_content_hash: String,
    pub pages_total: usize,
    pub pages_changed: usize,
    /// Built-in pages that this corpus does not declare, whatever manual version stored them.
    pub pages_removed: usize,
    pub tools_total: usize,
    pub tools_changed: usize,
    pub features_total: usize,
    pub features_changed: usize,
    pub aliases_total: usize,
    pub aliases_changed: usize,
    pub version_receipt_event_id: Option<String>,
}

fn section(kind: &'static str, title: &str, body_md: &str) -> NewManualSection {
    NewManualSection {
        section_kind: kind,
        title: title.to_string(),
        body_md: body_md.to_string(),
        body_json: None,
    }
}

fn section_with_json(
    kind: &'static str,
    title: &str,
    body_md: &str,
    body_json: serde_json::Value,
) -> NewManualSection {
    NewManualSection {
        section_kind: kind,
        title: title.to_string(),
        body_md: body_md.to_string(),
        body_json: Some(body_json),
    }
}

fn route_anchor(method: &'static str, value: &str) -> NewManualAnchor {
    NewManualAnchor {
        anchor_kind: "http_route",
        anchor_value: value.to_string(),
        http_method: method,
    }
}

fn page_link(slug: &str) -> NewManualAnchor {
    NewManualAnchor {
        anchor_kind: "page_link",
        anchor_value: slug.to_string(),
        http_method: "",
    }
}

fn spec_anchor(value: &str) -> NewManualAnchor {
    NewManualAnchor {
        anchor_kind: "spec_anchor",
        anchor_value: value.to_string(),
        http_method: "",
    }
}

/// Route anchors for every registry surface in a group — the MT-195 coverage
/// gate joins these against the registry, so group pages stay complete by
/// construction.
fn group_route_anchors(group: SurfaceGroup) -> Vec<NewManualAnchor> {
    wp009_surface_registry()
        .iter()
        .filter(|s| s.group == group)
        .map(|s| route_anchor(s.method, s.route))
        .collect()
}

fn group_routes_md(group: SurfaceGroup) -> String {
    let mut out = String::new();
    for s in wp009_surface_registry().iter().filter(|s| s.group == group) {
        out.push_str(&format!("- `{} {}` — {}\n", s.method, s.route, s.summary));
    }
    out
}

// ---------------------------------------------------------------------------
// The corpus.
// ---------------------------------------------------------------------------

pub fn seed_corpus() -> SeedCorpus {
    SeedCorpus {
        pages: seed_pages(),
        tools: seed_tool_entries(),
        features: seed_feature_entries(),
        aliases: seed_aliases(),
    }
}

/// Stable hash over the full corpus (version metadata + MT-204 freshness).
pub fn corpus_hash(corpus: &SeedCorpus) -> String {
    let page_hashes: Vec<String> = corpus.pages.iter().map(|p| p.content_hash()).collect();
    let tool_hashes: Vec<&str> = corpus
        .tools
        .iter()
        .map(|t| t.content_hash.as_str())
        .collect();
    let feature_hashes: Vec<&str> = corpus
        .features
        .iter()
        .map(|f| f.content_hash.as_str())
        .collect();
    sha256_hex(
        &serde_json::to_string(&json!({
            "manual_version": USER_MANUAL_VERSION,
            "pages": page_hashes,
            "tools": tool_hashes,
            "features": feature_hashes,
            "aliases": corpus.aliases,
        }))
        .expect("corpus serializes"),
    )
}

fn seed_pages() -> Vec<NewUserManualPage> {
    let mut pages = vec![
        page_manual_toc(),
        page_product_purpose(),
        page_core_workflows(),
        page_startup_and_run_commands(),
        page_backend_navigation_and_identity(),
        page_permissions_and_safety(),
        page_atelier_storage_authority(),
        page_knowledge_index_surface(),
        page_notes_loom_surface(),
        page_rich_documents_surface(),
        page_retrieval_surface(),
        page_memory_surface(),
        page_crdt_surface(),
        page_usermanual_surface(),
        page_failure_modes_and_recovery(),
        page_repair_queues_and_staleness(),
        page_embedded_store_recovery(),
        page_surreal_swarm_concurrency_and_load(),
        page_state_recovery_guide(),
        page_kernel_write_governance(),
        page_cloud_model_access(),
        page_wp1_orchestration_console(),
        page_external_compat_engine_import(),
        page_swarm_budget_and_spawn_rejection(),
        page_model_lane_schema(),
        page_model_runtime_registry_and_loom_degrade(),
        page_embedded_model_lifecycle_ledger(),
        page_dedicated_embedding_model_routing(),
        page_operator_chat_launch(),
        page_model_lane_launch_adapters(),
        page_model_lane_promotion(),
        page_model_lane_context_bundle_handoff(),
        page_model_lane_cloud_projection_consent(),
        page_model_lane_recovery(),
        page_model_lane_diagnostics(),
        page_model_lane_navigation(),
        page_model_lane_validation_harness(),
        page_missing_storage_behavior(),
        page_microvm_sandbox(),
        page_legacy_bridge(),
        page_mcp_servers(),
        page_gpu_owner_and_vulkan_shell(),
    ];
    pages.extend(quickstart_pages());
    pages
}

fn page_manual_toc() -> NewUserManualPage {
    let all_slugs = [
        "handshake-product-purpose",
        "core-workflows",
        "startup-and-run-commands",
        "backend-navigation-and-identity",
        "permissions-and-safety",
        "knowledge-index-surface",
        "notes-loom-surface",
        "rich-documents-surface",
        "retrieval-and-context-bundles-surface",
        "memory-and-claims-surface",
        "crdt-collaboration-surface",
        "model-lane-schema",
        "model-runtime-registry-and-loom-degrade",
        "model-lane-launch-adapters",
        "model-lane-promotion",
        "model-lane-context-bundle-handoff",
        "model-lane-cloud-projection-consent",
        "cloud-model-access",
        "model-lane-recovery",
        "model-lane-diagnostics",
        "model-lane-navigation",
        "wp1-orchestration-console",
        "external-compat-engine-import",
        "swarm-budget-and-spawn-rejection",
        "model-lane-validation-harness",
        "embedded-model-lifecycle-ledger",
        "dedicated-embedding-model-routing",
        "operator-chat-launch",
        "usermanual-surface",
        "failure-modes-and-recovery",
        "repair-queues-and-staleness",
        "missing-storage-behavior",
        "state-recovery-guide",
        "kernel-write-governance",
        "microvm-sandbox-kvm",
        "legacy-model-manual-bridge",
        "quickstart-index",
        "quickstart-editor",
        "quickstart-loom",
        "quickstart-retrieval",
        "quickstart-validation",
        "quickstart-state-recovery",
        "quickstart-posekit",
        "atelier-storage-authority",
        "embedded-store-recovery",
        "surreal-swarm-concurrency-and-load",
        "mcp-servers-surface",
        "gpu-owner-and-vulkan-shell",
    ];
    let mut anchors: Vec<NewManualAnchor> = all_slugs.iter().map(|s| page_link(s)).collect();
    anchors.push(route_anchor("GET", "/usermanual/pages"));
    NewUserManualPage {
        slug: "manual-toc".into(),
        title: "UserManual — Table of Contents".into(),
        page_kind: "navigation",
        audience: "model_and_operator",
        spec_anchors: vec!["10.15.8".into()],
        sections: vec![
            section(
                "navigation",
                "How to use this manual",
                "This is the Handshake UserManual: the built-in, no-context operating manual for \
                 models and operators. Every page is an embedded SurrealDB authority row served over \
                 `GET /usermanual/pages/:slug`; while no workspace is mounted the same pages come from \
                 the manual built into the program ([[usermanual-surface]]). Start here with no prior \
                 context:\n\n\
                 1. `GET /usermanual/pages` — list all pages.\n\
                 2. `GET /usermanual/pages/handshake-product-purpose` — what Handshake is.\n\
                 3. `GET /usermanual/pages/startup-and-run-commands` — how to start and probe the product.\n\
                 4. `GET /usermanual/quickstarts/:area` — task-sized bundles \
                 (`index`, `editor`, `loom`, `retrieval`, `validation`, `state-recovery`, `posekit`).\n\
                 5. `GET /usermanual/search?q=<term>` — search pages, sections, and the tool catalog.\n\n\
                 Every page listed below is reachable from this TOC (the visual-navigation \
                 fixture asserts this; an orphan page is a defect).",
            ),
            section_with_json(
                "navigation",
                "All pages",
                &all_slugs
                    .iter()
                    .map(|s| format!("- [[{s}]]\n"))
                    .collect::<String>(),
                json!({ "pages": all_slugs.as_slice() }),
            ),
        ],
        anchors,
    }
}

fn page_product_purpose() -> NewUserManualPage {
    NewUserManualPage {
        slug: "handshake-product-purpose".into(),
        title: "Handshake — Product Purpose".into(),
        page_kind: "purpose",
        audience: "model_and_operator",
        spec_anchors: vec!["2.3.13.11".into(), "7.1.1.9".into(), "10.15.8".into()],
        sections: vec![
            section(
                "purpose",
                "What Handshake is",
                "Handshake is a local-first creative + execution workbench where operators and \
                 models co-author work over ONE authority substrate: embedded SurrealDB plus the \
                 EventLedger. WP-KERNEL-009 adds the Project Knowledge Index (typed knowledge \
                 about a project's sources, code symbols, claims, and media), a Tiptap/ProseMirror \
                 rich document editor with embedded Monaco code nodes, the Notes surface \
                 (operator name for the Loom engine: backlinks, graphs, tags, folders, wiki \
                 projections — an Obsidian-class replacement), retrieval with explainable \
                 context bundles, and this UserManual.\n\n\
                 The unified work surface law (spec 7.1.1.9): Notes + Loom engine + project wiki \
                 + rich editor are ONE surface over one substrate — operators work the GUI, \
                 models work the backend HTTP APIs documented here, and both observe the same \
                 canonical state.",
            ),
            section(
                "purpose",
                "Authority model",
                "Embedded SurrealDB + EventLedger is canonical for durable state, receipts, indexing \
                 evidence, and validation. Generated markdown, wiki pages, HTML exports, context \
                 bundles, debug reports, and UI projections are PROJECTIONS — useful, never \
                 authority. There is no alternate local database, no Docker dependency, and no database daemon: \
                 Handshake opens its own embedded SurrealDB store (see \
                 [[embedded-store-recovery]]).",
            ),
            section(
                "navigation",
                "Where to go next",
                "- Operate the product: [[startup-and-run-commands]]\n\
                 - Call backend APIs: [[backend-navigation-and-identity]]\n\
                 - Task-sized intros: [[quickstart-index]], [[quickstart-editor]], \
                 [[quickstart-loom]], [[quickstart-retrieval]]\n\
                 - When something breaks: [[failure-modes-and-recovery]]",
            ),
        ],
        anchors: vec![
            page_link("startup-and-run-commands"),
            page_link("backend-navigation-and-identity"),
            page_link("embedded-store-recovery"),
            page_link("failure-modes-and-recovery"),
            spec_anchor("2.3.13.11"),
            spec_anchor("7.1.1.9"),
            spec_anchor("10.15.8"),
        ],
    }
}

fn page_core_workflows() -> NewUserManualPage {
    NewUserManualPage {
        slug: "core-workflows".into(),
        title: "Core Workflows".into(),
        page_kind: "workflow",
        audience: "model_and_operator",
        spec_anchors: vec!["2.3.13.11".into(), "10.20".into()],
        sections: vec![
            section(
                "workflows",
                "Steer a native window with Argus",
                "Use the local MCP binding. Send session_token and agent_label at the top level and keep the token private. \
                 Use a distinct client_session_id for each parallel client. Call argus.list_windows and choose a window \
                 with closing false. Wait for snapshot_available before targeting it. In params send its window_id, \
                 revision as expected_revision and optionally epoch as window_epoch. If stale, list again and inspect \
                 the new state before retrying.\n\n\
                 Read window_id, window_epoch, revision, internal_diagnostics and snapshot from argus.inspect. \
                 The snapshot includes root, widget_count, captured_at_utc, action_receipts and the logical viewport. \
                 Without a viewport, avoid inferring screen coordinates. When present, window_geometry gives physical_width, \
                 physical_height and scale. Use a unique author_id as target for argus.click, argus.show_context_menu \
                 or argus.set_value (also send value as a string). Check receipt status, before_revision and after_revision. \
                 Inspect again to verify the effect, especially after a timeout or competing Operator input. Avoid replaying an action blindly.\n\n\
                 argus.screenshot returns png_base64, width, height, captured_at_utc, viewport_id, title, pid, window_id \
                 and window_epoch. Check sha256 against the decoded PNG bytes. admitted_revision identifies the tree \
                 accepted for capture. publication_revision and revision report the tree at final validation. \
                 captured_revision is null because the image has no exact tree binding. For Vulkan, find the local \
                 record in ui.captures().records() by window_id and captured_at_utc. Compare its content_sha256 \
                 with sha256 in the reply. Each record gives the renderer, presented frame number (revision) and \
                 full region in physical pixels. If busy, wait for the pending capture to settle. \
                 If access was revoked, restore the authorized session and list windows again before retrying.\n\n\
                 The UI thread publishes a heartbeat counter and monotonic nanoseconds to the diagnostics ring. \
                 Without a ring writer the heartbeat stays silent. \
                 The Vulkan shell uses timer wakes independent of redraw and targets gaps of at most 250 ms. \
                 The egui host publishes at the start of each update and requests idle repaints every 250 ms. \
                 A stale counter means UI progress is unconfirmed. Palmistry checks for five seconds of staleness \
                 and an unresponsive window before declaring a freeze. A fresh beat can accompany a stalled present. \
                 Check the ring for presentation stalls and verify the visible effect in a new image or snapshot.",
            ),
            section(
                "workflows",
                "Index a project",
                "Every ingestion route requires an authenticated account session bound to the live \
                 native channel and names its workspace (`workspace_id` query or body); anything \
                 else is the constant `HSK-403-PROTECTED-RESOURCE` denial.\n\
                 1. Register/inspect roots: `GET /knowledge/ingestion/roots?workspace_id=`.\n\
                 2. Start a run: `POST /knowledge/ingestion/runs` with \
                 `{workspace_id, root_id, fs_anchor}` (identity headers required; `fs_anchor` is an \
                 absolute existing directory the root must resolve inside) — \
                 emits `KNOWLEDGE_INDEX_RUN_STARTED/COMPLETED/FAILED` receipts.\n\
                 3. Inspect extraction receipts per source: \
                 `GET /knowledge/ingestion/sources/:source_id/receipts?workspace_id=`.\n\
                 4. Failed/partial extractions queue in `GET /knowledge/ingestion/repairs?workspace_id=`; \
                 retry one with `POST /knowledge/ingestion/repairs/:repair_id/retry` \
                 (`{workspace_id, fs_anchor}`).",
            ),
            section(
                "workflows",
                "Navigate indexed code (no external LSP)",
                "1. `GET /knowledge/code/symbols?workspace_id=&name=` — find a symbol.\n\
                 2. `GET /knowledge/code/symbols/:entity_id` — definition span + staleness \
                 verdict (`fresh` / `marked_stale` / fail-closed `unknown`; stale is FLAGGED, \
                 never served silently).\n\
                 3. `/references`, `/tests`, `/spans` sub-routes — callers/callees, validating \
                 tests, and the source-span citations behind every answer.\n\
                 4. `GET /knowledge/code/files/:path/lens` — the Monaco code-lens payload.",
            ),
            section(
                "workflows",
                "Author a rich document",
                "1. `POST /knowledge/documents` {workspace_id, title, content_json} — creates the \
                 authority row (doc_version 1).\n\
                 2. `PUT /knowledge/documents/:document_id/save` {expected_version, content_json} — \
                 optimistic concurrency; a stale expected_version returns 409 `conflict` (reload \
                 then merge, never blind-overwrite). Send `automatic: true` only for a save that nobody \
                 asked for: such saves of one login within five minutes are one revision.\n\
                 3. `GET /knowledge/documents/:document_id/history?limit=&offset=` — paginated \
                 revisions; numbers can be missing.\n\
                 4. `GET /knowledge/documents/:document_id/projection?format=markdown|html|plain_text|wiki_loom|context_bundle` \
                 — projections of the authority row.\n\
                 5. Import external content: `POST /knowledge/documents/import` \
                 (markdown | plain_text | html; HTML is sanitized fail-closed and unconvertible \
                 fragments land as typed `ImportedRaw` blocks, never silently dropped).",
            ),
            section(
                "workflows",
                "Work the Notes (Loom) surface",
                "Create blocks (`POST /workspaces/:workspace_id/loom/blocks`), link them \
                 (`POST .../loom/edges`), then navigate: backlinks with context, unlinked \
                 mentions, breadcrumbs, tag hubs, folders with color labels, pinned grids, \
                 local/global graph views, bounded traversal, and full-text search. Compile a \
                 project wiki projection (`POST .../loom/wiki`) and regenerate it when stale. \
                 See [[notes-loom-surface]] for the full route list.",
            ),
            section(
                "workflows",
                "Retrieve cited context",
                "Compiled context bundles are bounded, cited, explainable, and replayable. Load a \
                 bundle (`GET /knowledge/retrieval/bundles/:bundle_id`), check its staleness \
                 verdict (`.../staleness` — per-item `ok` / missing-evidence / `source_stale`), \
                 repair a stale bundle (`POST .../repair`), and export the AI-ready evidence \
                 manifest (`.../export`).",
            ),
            section(
                "workflows",
                "Micro task jobs: which model runs next",
                "A micro task job whose `execution_policy` names no `escalation_chain` gets one from the loaded \
                 models. It starts with the selected model in two steps with different LoRA choices. Then it \
                 goes on to every loaded and selectable local model that is larger, smallest first, each in two \
                 steps and the largest in one. Each step has up to `max_iterations_per_mt` attempts (default 5). \
                 Size means the length of the model file, not the number of parameters. A model whose file \
                 cannot be read is left out; if this is the selected model, no larger model is used.\n\n\
                 After the last step the job waits for a person (`paused_hard_gate`); with the automation level \
                 LOCKED it fails instead. The chain is built anew at every resume. If a larger model was loaded \
                 while the job waited, the resume goes on with a larger model; if nothing follows, the job stops \
                 again.\n\n\
                 When the model client is a cloud one, there is no local step: the job waits for a person at \
                 once. The resume leads to the cloud step only if the job has `cloud_escalation_allowed: true` \
                 and neither the automation level nor the governance mode is LOCKED. That step then asks the \
                 person for consent before the call, so a person decides twice. Without this permission the job \
                 stops again.\n\n\
                 A job goes to another model at most 10 times (`max_swaps_per_job`, can be set); after that it \
                 fails with `model_swap_failed`.",
            ),
            section_with_json(
                "workflows",
                "Micro task jobs: after a crash or restart",
                "Every attempt of a micro task has a record in the store (a workflow node execution of the type \
                 `micro_task_step_attempt`). It is written before the model is asked and then gets the answer and \
                 the result of the checks. Only this record says what an attempt did. The files under the job's \
                 folder (`progress_artifact.json`, `run_ledger.json`, `step_outputs/`) are copies: a missing, \
                 damaged or foreign `output.json` neither completes a step nor starts it again.\n\n\
                 When the job is resumed:\n\n\
                 - **Never started** (no record): the model is asked.\n\
                 - **Confirmed** (answer and check result recorded): the files are written again from the record. \
                 The model is not asked a second time.\n\
                 - **Unconfirmed** (the model was asked and no result is recorded, or the answer is recorded and \
                 the checks did not finish): nothing runs by itself. The job waits for a person with the reason \
                 `unconfirmed_side_effect`. The model or the checks may already have done something, so nothing \
                 promises that a repeat happens only once.\n\
                 - **Another account or access** (`recovery_context_mismatch`): the job waits and nothing of what \
                 the attempt did is shown.\n\n\
                 The job's output holds the field `recovery` with `status`, `reason`, `attempt_id`, `mt_id`, \
                 `iteration`, `escalation_level`, `provider_result_recorded` and `allowed_actions`. To run an \
                 unconfirmed attempt again, send `POST /jobs/:id/resume` with \
                 `{\"retry_unconfirmed_attempt\": \"<attempt_id>\"}`. A recorded answer is kept, so then only the \
                 checks run again; without one the model is asked again. A resume without this body stops at the \
                 same place. The app has no button for this yet.\n\n\
                 A job that was running when the backend ended becomes `stalled` first. A job of this kind that \
                 already runs cannot be started a second time.\n\n\
                 A run that fails after the model answered (a file could not be written, the store was away) \
                 does not end the job. It waits with the reason `recorded_answer_kept`; resume it, and the \
                 recorded answer is used without asking the model again. If the answer itself could not be \
                 written, the job waits with `unconfirmed_side_effect`. Diagnostics record these events \
                 with the codes `HSK-MT-RUN-INTERRUPTED`, `HSK-MT-STEP-UNCONFIRMED`, \
                 `HSK-MT-STEP-OWNER-MISMATCH`, `HSK-MT-STEP-REPLAYED` and `HSK-MT-RETRY-REFUSED`, with ids, \
                 counts and times only.",
                json!({
                    "recovery_schema": "hsk.workflow_step_recovery@1",
                    "statuses": ["unconfirmed_side_effect", "recovery_context_mismatch"],
                    "retry": {"route": "POST /jobs/:id/resume", "body": {"retry_unconfirmed_attempt": "<attempt_id>"}, "refused": [400, "HSK-400-JOB-RESUME-BODY", 409, "HSK-409-WORKFLOW-ATTEMPT-NOT-UNCONFIRMED"]},
                    "authority": "workflow_node_executions; EventLedger aggregate_type workflow_step_attempt"
                }),
            ),
            section(
                "workflows",
                "Operate this manual",
                "List pages, read a page, follow its `page_link` anchors, search, and pull \
                 quickstart bundles — see [[usermanual-surface]]. The manual's freshness against \
                 the live surface registry is itself a product surface: \
                 `GET /usermanual/freshness`.",
            ),
        ],
        anchors: vec![
            page_link("notes-loom-surface"),
            page_link("usermanual-surface"),
            page_link("knowledge-index-surface"),
            page_link("rich-documents-surface"),
            page_link("retrieval-and-context-bundles-surface"),
            route_anchor("POST", "/knowledge/ingestion/runs"),
            route_anchor("GET", "/knowledge/code/symbols"),
            route_anchor("POST", "/knowledge/documents"),
            route_anchor("GET", "/usermanual/freshness"),
        ],
    }
}

fn page_startup_and_run_commands() -> NewUserManualPage {
    NewUserManualPage {
        slug: "startup-and-run-commands".into(),
        title: "Startup And Run Commands".into(),
        page_kind: "workflow",
        audience: "model_and_operator",
        spec_anchors: vec!["10.15.8".into()],
        sections: vec![
            section_with_json(
                "startup",
                "Start the backend",
                "An installed Handshake needs none of this: the app starts its backend itself, see `Start the \
                 app`. To start the backend by hand, as when both programs are run from the source, use the \
                 repo root:\n\n\
                 ```\n\
                 $env:HANDSHAKE_HOST_SCOPE_ID='<fixed-name-of-this-computer>'\n\
                 cargo run --manifest-path src/backend/handshake_core/Cargo.toml --bin handshake_core --features app-runtime\n\
                 ```\n\n\
                 The first line is PowerShell; in a POSIX shell write `export \
                 HANDSHAKE_HOST_SCOPE_ID='<fixed-name-of-this-computer>'`. A backend started by hand \
                 requires `HANDSHAKE_HOST_SCOPE_ID` and has no automatic value for it. It names this computer: \
                 choose one name of at most 256 bytes. Give the same value to the backend and to the app, also after every \
                 restart. Another \
                 computer needs another value, so never copy it.\n\n\
                 Without the value the backend starts, answers `/health` and takes the sign-in, but it ends with \
                 exit code 1 when a workspace is opened. The app opens the first workspace by itself, so this \
                 can come right after the login. The app then also starts no crash watcher. \
                 [[embedded-model-lifecycle-ledger]] says what a changed value does.\n\n\
                 The server binds `127.0.0.1:37501` and mounts every API both at `/` and under \
                 `/api` (e.g. `/usermanual/pages` and `/api/usermanual/pages` are the same \
                 surface). On startup Handshake opens its embedded SurrealDB store from \
                 `HANDSHAKE_DATA_DIR` when configured, otherwise from the platform-local application \
                 data directory. It starts no database server or daemon. Quiet by design: no \
                 foreground window is popped.",
                json!({
                    "run_command": "cargo run --manifest-path src/backend/handshake_core/Cargo.toml --bin handshake_core --features app-runtime",
                    "required_environment": ["HANDSHAKE_HOST_SCOPE_ID"],
                    "listen_addr": "127.0.0.1:37501",
                    "api_mounts": ["/", "/api"],
                    "database_engine": "embedded_surrealdb_rocksdb",
                    "data_dir_override": "HANDSHAKE_DATA_DIR"
                }),
            ),
            section(
                "startup",
                "Start the app",
                "Start `handshake-native.exe`. When `handshake_core.exe` lies in the same folder, as in an \
                 installed Handshake, the app starts that backend itself, without a window, and a line at the \
                 bottom of the window says `Starting the backend...` until it answers. Quit Handshake and the \
                 backend the app started ends too, after it has stored its data; a start right after that can \
                 say `Handshake is still closing...` for a moment. A backend that already runs is used and is \
                 left running. When the backend stops unexpectedly the line says so and offers `Start again`; \
                 the app does not start it again by itself. After `Start again` you stay logged in and the app \
                 opens the same workspace again. A second start while Handshake is open only says `Handshake \
                 is already open`; an automated run (`HANDSHAKE_NATIVE_TEST=1`) gets no dialog, one line on \
                 stderr and exit code 3. The backend's logs are in the folder `logs` inside the data folder.\n\n\
                 Without any setting the data folder is `%LOCALAPPDATA%\\handshake`. The app makes this \
                 computer's name (`HANDSHAKE_HOST_SCOPE_ID`) once and keeps it there in \
                 `host-scope-<computer>.txt`, and it gives the backend it starts the folders `workspace` and \
                 `artifacts` in the data folder as `HANDSHAKE_WORKSPACE_ROOT` and \
                 `HANDSHAKE_ARTIFACTS_ROOT`. A value that is already set wins.\n\n\
                 When the backend program is not beside the app, start the backend first and leave it \
                 running. Then, from the source, open a second window in the repo root:\n\n\
                 ```\n\
                 $env:HANDSHAKE_HOST_SCOPE_ID='<fixed-name-of-this-computer>'\n\
                 cargo run --manifest-path src/frontend/handshake_native/Cargo.toml -p handshake-native\n\
                 ```\n\n\
                 `HANDSHAKE_HOST_SCOPE_ID` has the same value as for the backend. The app connects to \
                 `127.0.0.1:37501`. When the backend answers, sign in at the top of the window, as the section \
                 `Set up the owner, sign in, mount a workspace` says. How to begin a chat: [[operator-chat-launch]].",
            ),
            section(
                "run_commands",
                "Probe health",
                "```\ncurl http://127.0.0.1:37501/health\n```\n\n\
                 `GET /health` answers when the server is up. If it does not answer, see \
                 [[embedded-store-recovery]] and [[state-recovery-guide]].",
            ),
            section(
                "startup",
                "Set up the owner, sign in, mount a workspace",
                "Until a workspace is mounted, the backend serves only `GET /health`, the routes under \
                 `/authority`, `GET /workspaces`, `POST /workspaces` and the reads of this manual; every \
                 other route answers 503 with code `workspace_activation_required`.\n\n\
                 In the native app a person enters account name and password at the top of the window. When the \
                 backend answers, the app asks once by itself whether an account exists; \"Check setup\" asks \
                 again. One line (`account.sign-in-line`) says what applies. While no account exists, the button \
                 (`account.submit`) is \"Create the first account\", otherwise \"Log in\". Creating the account \
                 does not sign in, so log in after it. The first login after the start of the app begins at the \
                 click. A later one asks first, because it discards unsaved edits.\n\n\
                 By default, you stay signed in for 12 hours from sign-in. In Settings > Account, under \
                 \"Stay signed in\", choose \"For a set time\" and enter whole hours and minutes (0–59 in \
                 Minutes). The total must be 1 minute to 365 days (8,760 hours or 525,600 minutes). \
                 To stay signed in without a timer, choose \"Until Handshake closes\". Select \"Apply\" \
                 and check \"Current setting\". If the change is unconfirmed, check your connection and retry. \
                 Only the person at this computer may change this setting. A model must leave it to them.\n\n\
                 The choice applies to this sign-in and future sign-ins on this account. Time runs from the \
                 original sign-in. If the new duration has already passed, Apply signs you out immediately. \
                 Closing Handshake ends the session. On restart, sign in again. You can still log out at \
                 any time. Revocation and earlier administrator limits still apply.\n\n\
                 While no workspace is open, the middle of the window says in one line what to do next \
                 (`workspace-choice.line`): log in, create the first workspace there, or choose a workspace \
                 above. When the list of the workspaces was read and none is open, the app opens the first one \
                 by itself, also a first workspace that was just created. When the list of the workspaces could \
                 not be loaded, \"Try again\" asks for it again.\n\n\
                 The same over HTTP. Each call below needs the header `x-hsk-channel-binding-token` of \
                 the running native app. Without it, and for a refused sign-in or session, the answer is \
                 403 `HSK-403-PROTECTED-RESOURCE` without a reason:\n\n\
                 1. `GET /authority/setup` — `setup_required` tells whether the owner must be created.\n\
                 2. `POST /authority/setup` {account_name, password} — creates the owner once; a repeat \
                 after a completed setup is refused. The name has 1 to 128 bytes, the password 12 to \
                 1024 bytes of UTF-8. This does not sign in.\n\
                 3. `POST /authority/login` {account_name, password} — returns `token`, `account_id`, \
                 `principal_id` and `access_space_id`. The token is valid for 60 seconds and works once.\n\
                 4. `POST /authority/session` {account_id, principal_id, access_space_id, \
                 authentication_token} with that token — returns `session_token`, `lifetime`, `issued_at` and `expires_at`. Send \
                 the session token as `x-hsk-session-token` with every later call, together with the \
                 header above. The person's Apply action uses `PUT /authority/session/lifetime` with both \
                 headers and a duration in whole minutes such as `{\"mode\":\"fixed\",\"minutes\":720}` or \
                 `{\"mode\":\"until_close\"}`. The reply keeps the original `issued_at` and reports `ended` \
                 without returning a new token. A 400 response means the duration is invalid.\n\
                 5. `GET /workspaces` lists the workspaces, `POST /workspaces` {name} creates one.\n\
                 6. `POST /authority/session` {workspace_id, operation_id} — mounts the workspace; \
                 `operation_id` is a new UUID. After 503 `activation_unavailable` it is open whether the \
                 workspace was mounted; `GET /authority/workspaces/{workspace_id}/activation/{operation_id}` \
                 in the same session tells the stored outcome: `applied`, or `unresolved` as long as none is \
                 stored, also for an operation_id that was never used.\n\
                 7. `GET /authority/session` shows the signed-in account, `POST /authority/logout` ends \
                 the session.",
            ),
            section(
                "safety",
                "Passwords belong to the person",
                "A model leaves steps 2 to 4 to the person at the native app. It never asks for a \
                 password, never invents, guesses, types, repeats or stores one, and never puts one in a \
                 message, prompt, log, file, address or command line. When an owner must be set up or \
                 somebody must sign in, it says so and waits. The session token and the channel token \
                 are secrets as well: never log, store or show them.",
            ),
            section(
                "navigation",
                "See what waits for you: the line at the top and the tab Jobs",
                "When something waits for you or has stopped, one line stands at the top of the window. It \
                 appears only with an open workspace, and the app looks again every 30 seconds. It says how many \
                 things wait for you (`waiting-items.count`); \"At least\" before the number means that not \
                 every request was looked at or could be read. It also says how many things have stopped \
                 (`waiting-items.stopped`), for example \"2 things have stopped.\", until you have opened the \
                 tab `Jobs`, and \"Not everything that waits could be read.\" when that is so. \"Show all in the \
                 tab Jobs\" (`waiting-items.show-jobs`) opens the tab.\n\n\
                 The tab `Jobs` has one row for each thing, or says \"Nothing waits for you.\":\n\
                 - \"Start again\" (`jobs-pane.<pane id>.job.<job id>.start-again`) stands only at an \
                 interrupted terminal command, model session or media download, and the row says what it runs. \
                 What it had already done may be done a second time. If no answer to \"Start again\" came, the \
                 row says that it is not known yet whether it started. Wait until the job was read again, about \
                 30 seconds later, before you start anything a second time. Until then the row has neither \
                 \"Start again\" nor \"Close\".\n\
                 - \"Not now\" (`jobs-pane.<pane id>.job.<job id>.not-now`) sets the job aside: it no longer \
                 counts and stands under \"Stopped\", where it can still be started again. This is forgotten \
                 when Handshake closes or you sign in again.\n\
                 - \"Close\" (`jobs-pane.<pane id>.job.<job id>.close`) removes the row that tells the result of \
                 a start or a stop.\n\
                 - \"Stop for good\" (`jobs-pane.<pane id>.job.<job id>.stop`) ends a job that stands; it cannot \
                 be continued afterwards. The row asks once: \"Yes\" (`jobs-pane.<pane id>.job.<job \
                 id>.stop-yes`) or \"No\" (`...stop-no`).\n\
                 - Under \"Running\" stand the jobs of your account that run or wait in the queue, from every \
                 workspace and wherever they were started, each with \"Stop\" (same id). For a tool call of an \
                 MCP server, Stop also asks the server to stop. The row says that stopping was asked for until \
                 the job reads as cancelled. A provider may still bill a request that was already sent.\n\
                 - Work that waits in Operator Chat has \"Look at the work\" (`jobs-pane.<pane \
                 id>.work.<execution id>.<stage id>.open`), which opens it there, see [[operator-chat-launch]].\n\
                 - Under \"Stopped\" stand the jobs that you set aside, and jobs and work that cannot be \
                 continued from this window, each with the reason.\n\
                 - Ids and codes are under \"Details\" of each row. There a media download that signs in also \
                 says \"It uses a stored sign-in for the site.\"",
            ),
            section(
                "run_commands",
                "Run scoped tests (the validation path)",
                "Always run SCOPED test targets, one cargo invocation at a time — never the full \
                 suite in shared worktrees:\n\n\
                 ```\n\
                 cargo test -p handshake_core --features test-utils --test user_manual_api_tests\n\
                 cargo test -p handshake_core --features test-utils --test knowledge_code_nav_api_tests\n\
                 cargo test -p handshake_core --lib user_manual\n\
                 ```\n\n\
                 The migrated MT-136 storage proofs and Surreal-backed fixture tests allocate an \
                 isolated store under `HANDSHAKE_ARTIFACTS_ROOT` and exercise the real embedded \
                 SurrealDB/RocksDB engine. They fail hard when the store cannot open; these scoped \
                 proofs have no alternate local database, in-memory, server, or mock fallback. Other integration-test \
                 targets may still be pending migration and must be inspected before use.",
            ),
            section(
                "workflows",
                "Invite a second person",
                "The routes of steps 1 and 3 to 5 exist in builds with the OS keychain, which is the \
                 default. Every refusal of them, a malformed body included, is the constant 403 \
                 `HSK-403-PROTECTED-RESOURCE`. Only step 1 can also answer 503 `store_unavailable`, \
                 when the store fails while the login is checked. The routes carry passwords and an \
                 invitation secret, so a person does this, never a model.\n\n\
                 The first workspace is the first one that the Owner created. It must still exist. \
                 Its id is `id` in the answer of `POST /workspaces`. After step 1 it cannot be \
                 deleted, and it is the first entry of `GET /workspaces` in a session of the Owner.\n\n\
                 1. The Owner confirms the administration once, in the same login session that \
                 created the first workspace: `POST \
                 /authority/member-enrollment-administrator/confirmation` {operation_id, \
                 first_workspace_operation_id, parent_workspace_external_id, lifetime, password}. A \
                 later session is refused. `operation_id` is a new UUID. \
                 `first_workspace_operation_id` and `parent_workspace_external_id` are both the id of \
                 the first workspace. `lifetime` is {\"mode\":\"no_expiry\"} or \
                 {\"mode\":\"expires_at\",\"expires_at\":\"<RFC 3339>\"}. This stores a separate \
                 administrator principal of the same account, the administration resource, three \
                 grants and an EventLedger event. The answer is a login token for that administrator, \
                 valid for 60 seconds.\n\
                 2. The administrator exchanges the token for a session (step 4 above). Later logins \
                 name it with `target` `member_enrollment_administrator` in `POST /authority/login`. \
                 In that session `GET /authority/session` answers `administration_resource_id`, as \
                 often as needed. The field is missing for every other login, and when the \
                 administration or its grants have ended. A failed read of the store is 503 \
                 `store_unavailable`.\n\
                 3. In that session `POST /authority/member-enrollments` {request_id, account_name, \
                 workspace_id, administrator_resource, current_password} issues an invitation. \
                 `request_id` is a new UUID and becomes the operation_id of the invitation. \
                 `workspace_id` is the id of the first workspace, `administrator_resource` the value \
                 of `administration_resource_id`. 200 answers operation_id, invitation_secret and its \
                 expiry; 202 answers the metadata without a secret, because it is open whether the \
                 keychain stored it. `GET /authority/member-enrollments/{operation_id}` reads the \
                 metadata. No route lists the invitations, so keep the operation_id; steps 4 and 5 \
                 need it.\n\
                 4. The invited person sends `POST \
                 /authority/member-enrollments/{operation_id}/redeem` {invitation_secret, password} \
                 with a password of its own; this needs no session. The invitation is valid for at \
                 most 60 seconds from its issue, and never longer than the session and the grants of \
                 the administrator.\n\
                 5. `POST /authority/member-enrollments/{operation_id}/revoke` {request_id, \
                 workspace_id, administrator_resource, current_password} withdraws an invitation that \
                 is active and has not expired. Here `request_id` is another new UUID, for the \
                 withdrawal itself.\n\n\
                 An account_name whose invitation was active once cannot be invited again, also after \
                 the invitation expired or was withdrawn. An invited member cannot create a \
                 workspace; only an Owner can.\n\n\
                 A 403 does not prove that nothing was stored: the answer is the same when the end of \
                 a write is unknown. Before a new attempt read the metadata, after step 3 with the \
                 request_id that was sent as operation_id.",
            ),
            section_with_json(
                "run_commands",
                "Write a headless shell-gate receipt",
                "For the MT-213 shell feasibility gate, build `shell-gate` in the assigned \
                 Cargo target using the locked manifest \
                 `src/frontend/handshake_shell_gate/Cargo.toml`. Run \
                 `shell-gate --receipt <path>` with the built executable. Use a new JSON file \
                 in an existing owned artifact directory. The receipt records native and build \
                 architecture, the locked package revisions, and AC213-1 through AC213-11 as \
                 NOT_RUN. Exit 0 means the receipt was written, 2 means invalid arguments, \
                 and 1 means creation or writing failed. Check the destination and use a fresh \
                 path on retry. Read the receipt after exit 0.",
                json!({
                    "run_command": "shell-gate --receipt <path>",
                    "build_manifest": "src/frontend/handshake_shell_gate/Cargo.toml",
                    "headless": true,
                    "receipt_status": "NOT_RUN",
                    "exit_codes": {"0": "written", "1": "write_failed", "2": "invalid_arguments"}
                }),
            ),
            section(
                "inputs_outputs",
                "What every API speaks",
                "JSON in, JSON out (except asset content/thumbnail bytes). Errors are typed \
                 envelopes `{\"error\": \"<code>\", ...}` — never bare 500 strings. Knowledge \
                 surfaces additionally require identity headers; see \
                 [[backend-navigation-and-identity]].",
            ),
        ],
        anchors: vec![
            page_link("embedded-store-recovery"),
            page_link("state-recovery-guide"),
            page_link("backend-navigation-and-identity"),
            route_anchor("GET", "/authority/workspaces/:workspace_id/activation/:operation_id"),
            route_anchor("POST", "/authority/member-enrollment-administrator/confirmation"),
            route_anchor("POST", "/authority/member-enrollments"),
            route_anchor("GET", "/authority/member-enrollments/:operation_id"),
            route_anchor("POST", "/authority/member-enrollments/:operation_id/redeem"),
            route_anchor("POST", "/authority/member-enrollments/:operation_id/revoke"),
            NewManualAnchor {
                anchor_kind: "cli_command",
                anchor_value: "cargo run --manifest-path src/backend/handshake_core/Cargo.toml --bin handshake_core --features app-runtime"
                    .into(),
                http_method: "",
            },
            NewManualAnchor {
                anchor_kind: "cli_command",
                anchor_value: "cargo test -p handshake_core --features test-utils --test user_manual_api_tests"
                    .into(),
                http_method: "",
            },
            NewManualAnchor {
                anchor_kind: "cli_command",
                anchor_value: "shell-gate --receipt <path>".into(),
                http_method: "",
            },
        ],
    }
}

fn page_backend_navigation_and_identity() -> NewUserManualPage {
    NewUserManualPage {
        slug: "backend-navigation-and-identity".into(),
        title: "Backend Navigation And Identity Headers".into(),
        page_kind: "navigation",
        audience: "model",
        spec_anchors: vec!["2.3.13.11".into(), "10.20".into()],
        sections: vec![
            section_with_json(
                "navigation",
                "The identity header contract",
                "Backend navigation is attributable (spec 2.3.13.11): knowledge surfaces REQUIRE \
                 these headers. A request without an authenticated account session is refused first \
                 with the constant 403 `HSK-403-PROTECTED-RESOURCE`, whatever its identity headers are \
                 (only a query or body that cannot be parsed may be answered earlier, see \
                 [[failure-modes-and-recovery]]); an \
                 authenticated request without the headers answers 400 `bad_request`. The session \
                 travels in `x-hsk-session-token` together with the live native channel's \
                 `x-hsk-channel-binding-token`; both are secrets, never log or store them:\n\n\
                 - `x-hsk-actor-id` — who acts\n\
                 - `x-hsk-kernel-task-run-id` — the kernel task run\n\
                 - `x-hsk-session-run-id` — the session run\n\n\
                 Optional:\n\n\
                 - `x-hsk-actor-kind` — see [[permissions-and-safety]] (defaults are \
                 surface-specific and FAIL CLOSED)\n\
                 - `x-hsk-correlation-id` — correlation chain\n\n\
                 Reads leave `KNOWLEDGE_RETRIEVAL_TRACE_RECORDED` receipts; writes leave their \
                 own typed receipts. The UserManual read surface accepts \
                 anonymous calls (it is the bootstrap surface — it must be readable \
                 before identity is known); Notes/Loom needs no identity headers but does need the \
                 account session. While a workspace is mounted, a Manual page read by a signed-in \
                 account writes a receipt under that account and RETURNS its id. Without a session, \
                 or before a workspace is mounted, none is written and the answer says so, see [[usermanual-surface]]. How a session starts: \
                 [[startup-and-run-commands]].",
                json!({
                    "session_headers": ["x-hsk-session-token", "x-hsk-channel-binding-token"],
                    "required_headers": ["x-hsk-actor-id", "x-hsk-kernel-task-run-id", "x-hsk-session-run-id"],
                    "optional_headers": ["x-hsk-actor-kind", "x-hsk-correlation-id"],
                    "header_required_groups": ["knowledge_ingestion", "code_navigation", "rich_documents", "retrieval", "memory_claims", "crdt_collaboration"],
                    "anonymous_read_groups": ["user_manual"],
                    "session_without_identity_headers_groups": ["notes_loom"],
                    "missing_session": {"status": 403, "error": "HSK-403-PROTECTED-RESOURCE"},
                    "missing_identity_headers": {"status": 400, "error": "bad_request"}
                }),
            ),
            section_with_json(
                "safety",
                "Server-owned product-local resource scope",
                "Model-lane, console, diagnostics, runtime-registry and operator-chat routes read \
                 one server-owned product-local scope. The server installs it when a workspace is \
                 activated; the client never supplies it. It has five fields: \
                 `owner_account_id`, `actor_principal_id`, `authenticated_session_id`, \
                 `access_space_id` and `workspace_id`.\n\n\
                 - Normal native requests send no scope headers.\n\
                 - `x-handshake-owner-account` and `x-handshake-workspace` are optional equality \
                 assertions only: they can refuse a request, never select or widen a scope.\n\
                 - A well-formed assertion that differs from the server's scope answers 403 \
                 `RESOURCE_SCOPE_MISMATCH`; a badly formed one 403 `RESOURCE_SCOPE_MALFORMED`; a \
                 blank owner account 403 `RESOURCE_SCOPE_REQUIRED`.\n\
                 - No installed scope answers 503 `RESOURCE_SCOPE_AUTHORITY_UNAVAILABLE`: activate \
                 a workspace, then retry. Adding headers cannot repair it.\n\
                 - After a 403 on an optional assertion, remove the header or correct it to the \
                 server's value. Do not retry with another account id.\n\
                 - Exception: while a workspace is mounted, the console stream, the `/diagnostics` routes, \
                 `/swarm/model-lanes/diagnostics/latest`, `/swarm/model-lanes/diagnostics/{run_id}` and the operator-chat \
                 model list, selection, launch, transcript and concurrency routes answer every refused \
                 scope or caller with the constant 403 `HSK-403-PROTECTED-RESOURCE`. While none is \
                 mounted they answer 503 with code `workspace_activation_required`: before the first \
                 activation, while a change to another workspace or session is being prepared, and after \
                 such a change failed. The `/diagnostics` routes work on the workspace that the request names in \
                 `wsid`, if the caller holds a grant for it; without `wsid` they take the mounted one. \
                 The two `/swarm/model-lanes/diagnostics` routes always work on the mounted workspace. A run that the \
                 caller may not read answers 404 `MODEL_LANE_DIAGNOSTICS_NOT_FOUND`, like a run that does not exist. \
                 If the rights end while the run is being read, the answer is 403 \
                 `MODEL_LANE_DIAGNOSTICS_SCOPE_DENIED` instead of the constant one.\n\n\
                 Restart recovery of ModelLane runs does not read across owners. The `ModelLaneStore` method \
                 `recover_restartable_runs_at_boot` needs a signed-in caller with \
                 `model_lane.recovery.execute` on the workspace and recovers only runs whose five \
                 scope fields equal the caller's. It fails with the first run that is damaged. \
                 `recover_runs_at_boot` has the same conditions and answers for every run on its own: \
                 recovered, nothing to restart, without a checkpoint, never attached, or failed with its \
                 reason. Handshake does not call either of them when it starts. \
                 `SystemScopeAuthority::boot_recovery`, with the reason \
                 `SYSTEM_SCOPE_BOOT_RESTART_RECOVERY`, names a recovery across owners, but no \
                 product code uses it, and a `ModelLaneStore` that holds it is refused because it \
                 has no exact scope.\n\n\
                 Rows without a complete owner. A stored row that lacks one of the five scope fields \
                 is hidden: a read answers as if it did not exist. If the work is still needed, \
                 record it again through the normal signed-in route. Never relax the reader and never \
                 fill in an owner by hand. A store of an older Handshake version whose schema this \
                 version does not know is not opened at all: the start stops with \
                 `HANDSHAKE_SURREAL_SCHEMA_UNSUPPORTED_LINEAGE`. Keep that store as it is; do not edit \
                 or delete it to get past the start.\n\n\
                 HBR-INT-009 posture of the scope check:\n\
                 - Tier 1, Flight Recorder and EventLedger: WIRED for the owner. Rows written through \
                 the scoped store carry the five scope fields, and their EventLedger evidence is read \
                 with the same scope. NOT_APPLICABLE for a refused assertion header: nothing is \
                 written, and the evidence is the stable code in the answer. The rights check on a \
                 protected resource is different: once the request carries a session token of valid form \
                 and the token of the live native channel, it leaves a row in \
                 `authorization_audit_events`, with a hash instead of the name of the resource.\n\
                 - Tier 2, internal_diagnostics: DEFERRED-with-reason. The backend emits no typed \
                 diagnostic event for a refused scope, so repeated attempts by a client other than the \
                 native app are not visible there. Follow-up: `WP-KERNEL-006`.\n\
                 - Tier 3, Palmistry: NOT_APPLICABLE-with-reason. A refusal is a normal answer of a \
                 running process, not a freeze or a crash.\n\n\
                 This scope is a local product boundary. It does not implement `WP-KERNEL-006` or \
                 `WP-KERNEL-007`.",
                json!({
                    "scope_fields": ["owner_account_id", "actor_principal_id", "authenticated_session_id", "access_space_id", "workspace_id"],
                    "optional_assertion_headers": ["x-handshake-owner-account", "x-handshake-workspace"],
                    "errors": {
                        "RESOURCE_SCOPE_REQUIRED": 403,
                        "RESOURCE_SCOPE_MALFORMED": 403,
                        "RESOURCE_SCOPE_MISMATCH": 403,
                        "RESOURCE_SCOPE_AUTHORITY_UNAVAILABLE": 503
                    },
                    "errors_exception": {
                        "workspace_mounted": {"status": 403, "error": "HSK-403-PROTECTED-RESOURCE"},
                        "no_workspace_mounted": {"status": 503, "code": "workspace_activation_required"},
                        "routes": [
                            "GET /wp1/diagnostics/console/stream",
                            "GET /diagnostics",
                            "POST /diagnostics",
                            "GET /diagnostics/problems",
                            "GET /diagnostics/:id",
                            "GET /swarm/model-lanes/diagnostics/latest",
                            "GET /swarm/model-lanes/diagnostics/:run_id",
                            "GET /operator-chat/models",
                            "POST /operator-chat/selection",
                            "POST /operator-chat/launch",
                            "GET /operator-chat/transcript/:run_id",
                            "GET /operator-chat/swarm/max-concurrent",
                            "PUT /operator-chat/swarm/max-concurrent",
                            "GET /operator-chat/swarm/budget"
                        ]
                    },
                    "authority_source": "src/api/account_scope.rs"
                }),
            ),
            section(
                "navigation",
                "Route namespaces",
                "- `/knowledge/ingestion/*` — source roots, runs, receipts, repairs\n\
                 - `/knowledge/code/*` — symbol/code navigation (no external LSP)\n\
                 - `/knowledge/documents/*` — rich document authority\n\
                 - `/knowledge/retrieval/*` — context bundles + staleness + repair\n\
                 - `/knowledge/memory/*` — claims, facts, conflicts, neighborhood\n\
                 - `/knowledge/crdt/*` — draft sync (push/pull/conflict state) for an owned RichDocument\n\
                 The `/knowledge/ingestion|retrieval|memory|crdt/*` routes require an authenticated \
                 account session on the live native channel and a `workspace_id`; they read and write \
                 as that account and attribute receipts to its session principal.\n\
                 - `/workspaces/:workspace_id/loom/*` + `/workspaces/:workspace_id/assets/*` — Notes/Loom\n\
                 - `/usermanual/*` — this manual\n\n\
                 Everything is also mounted under `/api/...`. The complete machine-readable \
                 inventory: `GET /usermanual/tools` (every row carries method, route, expected \
                 input/output, errors, recovery).",
            ),
            section(
                "hooks",
                "Visual-debug hooks",
                "Diagnostics surfaces expose structured state for no-context models: \
                 `GET /knowledge/memory/visual-debug` (memory state projection) and the manual's \
                 HTML projection (`GET /usermanual/pages/:slug/projection?format=html`) with \
                 stable `data-hs-manual-*` selectors for DOM-level assertions.",
            ),
        ],
        anchors: {
            let mut a = vec![
                page_link("permissions-and-safety"),
                page_link("startup-and-run-commands"),
                page_link("usermanual-surface"),
                route_anchor("GET", "/usermanual/tools"),
                route_anchor("GET", "/knowledge/memory/visual-debug"),
            ];
            a.push(spec_anchor("2.3.13.11"));
            a
        },
    }
}

/// MT-155: title of the product-screenshot-capture route section (pinned by
/// `mt155_manual_screenshot_capture_route_pins_code`).
const MT155_SCREENSHOT_SECTION_TITLE: &str =
    "Product screenshot capture route: session, capability, timeout";

fn page_permissions_and_safety() -> NewUserManualPage {
    NewUserManualPage {
        slug: "permissions-and-safety".into(),
        title: "Permissions And Safety Constraints".into(),
        page_kind: "surface_guide",
        audience: "model_and_operator",
        spec_anchors: vec!["2.3.13.11".into(), "10.15.8".into()],
        sections: vec![
            section_with_json(
                "safety",
                "Document actor kinds (rich documents)",
                "`x-hsk-actor-kind` on `/knowledge/documents/*` uses this vocabulary and is \
                 decided SERVER-SIDE per action (read / write / index):\n\n\
                 | actor kind | read | write | index |\n\
                 |---|---|---|---|\n\
                 | `operator` | yes | yes | yes |\n\
                 | `system` | yes | yes | yes |\n\
                 | `local_model` | yes | yes | yes |\n\
                 | `cloud_model` | yes | **DENIED** | yes |\n\
                 | `validator` | yes | DENIED | DENIED |\n\
                 | `unauthenticated` (absent header) | yes | DENIED | DENIED |\n\n\
                 Fail-closed rules: an ABSENT actor kind is the least-privileged \
                 `unauthenticated` actor (read-only); an UNKNOWN token is a 400 — privilege is \
                 asserted explicitly and validated, never inferred. Denials are 403 `forbidden` \
                 with a stable reason code (e.g. `cloud_model_write_denied`, \
                 `unauthenticated_write_denied`).",
                json!({
                    "actor_kinds": ["operator", "local_model", "cloud_model", "validator", "system", "unauthenticated"],
                    "decisions": {
                        "operator": {"read": true, "write": true, "index": true},
                        "system": {"read": true, "write": true, "index": true},
                        "local_model": {"read": true, "write": true, "index": true},
                        "cloud_model": {"read": true, "write": false, "index": true},
                        "validator": {"read": true, "write": false, "index": false},
                        "unauthenticated": {"read": true, "write": false, "index": false}
                    }
                }),
            ),
            section(
                "safety",
                "Safety constraints",
                "- Never treat projections (markdown exports, wiki pages, UI state, this page's \
                 rendered HTML) as authority; authority is the embedded SurrealDB row + EventLedger \
                 receipt.\n\
                 - Never invent write paths: if no documented route performs the mutation, stop \
                 and record the gap; do not poke tables directly.\n\
                 - Embeds in rich documents obey the embed-target law: artifact/media/source ids \
                 or http(s) URLs only — absolute filesystem paths and script-bearing URIs are \
                 rejected at construction (`empty`, `absolute path`, `non-http url`, `scheme not \
                 allowed for id` errors).\n\
                 - HTML import is sanitized fail-closed; unconvertible content becomes typed \
                 `ImportedRaw` blocks.\n\
                 - The UserManual resync surface (`POST /usermanual/resync`) needs a signed-in account \
                 and is write-gated: `cloud_model` and `unauthenticated` are DENIED (403) — manual content comes \
                 from the compiled-in seed, so manual text can never be injected at runtime by \
                 an unprivileged caller.\n\
                 - List reads are bounded (caps around 500 rows); pagination is explicit \
                 (`limit`/`offset`) — never assume a list is the whole canonical set.\n\
                 - Windows native jail (`WindowsNativeJailAdapter`, MT-172): the jail token is \
                 write-restricted, so a ReadWrite bind directory receives, beside the AppContainer \
                 package grant, a write grant for the current logon SID with the bind's own access \
                 mask. All jails that use one directory share this entry. Each records its use in its \
                 AppContainer ACL journal before the entry is applied, and the entry is revoked only when the \
                 last of them ends: at teardown or, after a crash, by journal recovery at the next start. An \
                 entry of the logon SID that was set on the directory itself and that no journal records was \
                 there before Handshake and stays untouched. When a journal cannot be read and no other one \
                 names a user, the logon SID entry is kept; the package grant of the jail that ends is \
                 still revoked. A journal that cannot be read, or whose content is not valid, also stops every new \
                 jail, for any directory and for read-only binds too; only the journal of a jail that still \
                 runs is passed over. The error names the journal. Repair it if you can. If you remove it, \
                 jails start again, but the record of its grants is lost and Handshake no longer revokes \
                 them: check the rights of the directories by hand. Read-only binds \
                 and files never receive the logon SID entry, and Everyone/Authenticated Users are never granted.",
            ),
            section_with_json(
                "safety",
                MT155_SCREENSHOT_SECTION_TITLE,
                "`POST /kernel/product_screenshot_capture/execute` starts local processes (`node \
                 --version`, then the Playwright capture adapter), so it is authorized before \
                 anything runs (MT-155):\n\n\
                 - No account session, or a session token without the live native channel \
                 binding: HTTP 401 `{\"error\":\"HSK-401-SESSION-REQUIRED\"}`. This status is \
                 local to this route; every other protected route keeps the constant 403.\n\
                 - An authenticated session whose delegated capabilities do not contain exactly \
                 `kernel.product_screenshot_capture.execute`: HTTP 403 \
                 `{\"error\":\"HSK-403-PROTECTED-RESOURCE\"}`. The capability is granted to no \
                 account by default (not in the Owner setup list); `*` and prefix patterns are \
                 not accepted.\n\
                 - Denied requests spawn nothing and parse no body.\n\
                 - The executable (`node`, resolved by the server) and the adapter script \
                 (`app/scripts/handshake-screenshot-capture.mjs`) are chosen by the server. A \
                 body `node_binary` or `adapter_script_path` other than those defaults is \
                 rejected with 400 `kernel_product_screenshot_capture_caller_path_rejected`.\n\
                 - Each child process runs off the async executor with a 120 s wall-clock bound \
                 and no console window. On expiry it is killed and reaped and the route answers \
                 504 `kernel_product_screenshot_capture_timeout`; a dropped request kills the \
                 child too.\n\
                 - An authorized run keeps the response shape; `receipt.initiated_by` and \
                 `proof.initiated_by` (and the durable receipt file) name the session principal \
                 (`actor_id`, `session_id`).\n\
                 - A `request.request_id` is single-use. After the checks above and before any \
                 child process or artifact write, the route atomically reserves it \
                 (`<artifact root>/reservations/<request_id>.reserved`, created only if absent). \
                 A request_id that is already reserved or already has a screenshot, metadata, \
                 receipt or adapter output is rejected with 409 \
                 `kernel_product_screenshot_capture_request_id_conflict` (`RequestIdConflict`) for \
                 every caller, the original principal included; nothing is spawned and no file is \
                 overwritten. Screenshot, metadata and receipt files are only ever created new. \
                 The reservation is kept after a failed or timed-out capture.\n\
                 - Artifacts go under `<HANDSHAKE_ARTIFACTS_ROOT>/handshake-product/screenshots` \
                 when that variable is absolute.\n\n\
                 Recovery: 401 -> sign in (account session + channel binding); 403 -> have the \
                 Operator provision a principal with the capability; 504 -> check the adapter \
                 and the page under capture, then retry with a new request_id; 409 -> send a new, \
                 unused request_id (never reuse one, even after a failure); 400 with \
                 `AdapterDependencyMissing` -> \
                 install Node 20+ / run `pnpm install` in `app/`.",
                json!({
                    "route": "POST /kernel/product_screenshot_capture/execute",
                    "handler": "api/kernel.rs execute_product_screenshot_capture_api",
                    "capability": "kernel.product_screenshot_capture.execute",
                    "default_grant": "none",
                    "wildcard_accepted": false,
                    "anonymous": {"status": 401, "body": {"error": "HSK-401-SESSION-REQUIRED"}},
                    "missing_capability": {"status": 403, "body": {"error": "HSK-403-PROTECTED-RESOURCE"}},
                    "caller_path_rejection": {"status": 400, "code": "kernel_product_screenshot_capture_caller_path_rejected"},
                    "timeout": {"seconds": 120, "status": 504, "code": "kernel_product_screenshot_capture_timeout", "error_variant": "AdapterTimedOut"},
                    "request_id_conflict": {"status": 409, "code": "kernel_product_screenshot_capture_request_id_conflict", "error_variant": "RequestIdConflict", "reservation": "<artifact root>/reservations/<request_id>.reserved", "single_use": true, "owner_exception": false, "released_on_failure": false},
                    "server_defaults": {"node_binary": "node", "adapter_script_path": "app/scripts/handshake-screenshot-capture.mjs"},
                    "attribution_fields": ["receipt.initiated_by.actor_id", "receipt.initiated_by.session_id", "proof.initiated_by.actor_id", "proof.initiated_by.session_id"],
                    "proof_tests": "tests/mt155_product_screenshot_capture_route_auth_tests.rs"
                }),
            ),
            section_with_json(
                "safety",
                "Loom account-session authority (MT-153)",
                "Every Loom route (`/workspaces/:workspace_id/loom/*`: blocks, pins, folders, wiki, \
                 tags and edges, assets and media tiers, collections, views, graph, search, \
                 quick switcher, AI suggestions, Canvas boards/cards/placements/visual edges, block \
                 views, daily journal, markdown and asset import) runs as the signed-in account's \
                 record user:\n\n\
                 - Reads need the workspace (or exact block / rich document) grant with `fs.read`; \
                 creates and edits need `fs.write` (Create / Update); deletes need Delete + \
                 `fs.write`. A viewer (Read-only grant) can read but not write.\n\
                 - Every LoomBlock content type (note, file, annotated_file, tag_hub, journal) plus \
                 canvas and view definitions can be created by a member through these routes.\n\
                 - Anonymous callers and other accounts get the constant 403 \
                 `{\"error\":\"HSK-403-PROTECTED-RESOURCE\"}` (lists come back empty for another \
                 account); nothing is written.\n\
                 - A write the database refuses (including moving a standalone block to another \
                 workspace, binding it to a rich document or changing its content type) is \
                 reported as that constant 403, never as success.\n\
                 - Receipts of Loom writes name the signed-in principal; Stage cards on a Canvas, \
                 asset import previews and media-tier retries also run as that account, including \
                 the background preview job.\n\n\
                 Recovery: 403 -> sign in, or ask the workspace owner for the needed grant.",
                json!({
                    "route_prefix": "/workspaces/:workspace_id/loom/",
                    "grants": {"read": ["Read", "fs.read"], "create": ["Create", "fs.write"], "update": ["Update", "fs.write"], "delete": ["Delete", "fs.write"]},
                    "content_types": ["note", "file", "annotated_file", "tag_hub", "journal", "canvas", "view_def"],
                    "denial": {"status": 403, "body": {"error": "HSK-403-PROTECTED-RESOURCE"}},
                    "proof_tests": "api::loom::tests::mt153_loom_route_family_authority_matrix"
                }),
            ),
            section_with_json(
                "safety",
                "Account session on workspace surfaces (MT-154)",
                "Calendar, Stage, legacy Canvases, Preferences, Locus, Atelier, knowledge \
                 CRDT/ingestion/memory/retrieval, the kernel trace projection and runtime-chat \
                 ingestion run as the signed-in account (the account's record user), never as the \
                 database root. The kernel DCC projection, spawn-tree projection, DCC action trigger \
                 and parallel-swarm dashboard need the same session:\n\n\
                 - No account session + live native channel binding: the constant 403 \
                 `{\"error\":\"HSK-403-PROTECTED-RESOURCE\"}` before any table, file or \
                 process is touched.\n\
                 - Workspace surfaces need the workspace grant: reads Read + `fs.read`, creates \
                 Create + `fs.write`, edits Update + `fs.write`, deletes Delete + `fs.write` \
                 (Flight Recorder reads `fr.read`). A viewer (Read-only grant) can read but every \
                 write is refused.\n\
                 - The event list of the Flight Recorder (`GET /flight_recorder`, also `GET /events`) \
                 answers 500 `HSK-500-DB` when it cannot read which events are yours. It does not answer \
                 with a shorter list instead. Nothing is changed; try again. Three gaps give no \
                 notice: the list holds at most the newest 200 matching events; without the \
                 right `memory.read` the memory events of your earlier logins are left out, and \
                 those of the present login too once it no longer holds the right that wrote \
                 them; with `?surface=` a diagnostic event whose record cannot be read is left \
                 out.\n\
                 - Another account's rows are never returned: lists come back empty and single \
                 rows answer the constant 403 (existence is not disclosed).\n\
                 - A write the database silently refuses is reported as the constant 403, never as \
                 a success.\n\
                 - Receipts these routes write name the signed-in principal as actor; the owner \
                 reads them through `GET /kernel/events/aggregates/:aggregate_type/:aggregate_id`, another account \
                 reads none. This route does not show the rows of model lanes \
                 (`MODEL_LANE_AUTHORITY_RECORDED`). Read such a run through \
                 `GET /swarm/model-lanes/diagnostics/{run_id}`, which needs the right to read diagnostics \
                 and names the EventLedger event ids.\n\
                 - Account-global surfaces (Atelier, Locus work packets/micro tasks, global and \
                 surface preferences) are private to the owning account.\n\
                 - `GET /kernel/dcc_projection` (`fr.read`) lists in \
                 `session_spawn_runtime_records` only sessions whose durable row the account may \
                 read; `POST /kernel/session_spawn_tree_dcc_projection` (`fr.read`) projects only the \
                 records sent to it.\n\
                 - `POST /kernel/dcc_actions/trigger` needs `fs.write`; a read-only session is \
                 refused before the action gate runs. The same-turn approval gate is unchanged.\n\
                 - `GET /kernel/parallel_swarm/dashboard_projection` needs the Read grant with \
                 `fr.read` on `workspace_id`. It counts only Workspace claims created with `fs.write` \
                 (Create) and linked to this account, principal and access space by a \
                 `SESSION_CLAIMED` receipt, also those of an earlier login. Legacy and other scopes stay hidden. The warning \
                 `sections_not_readable_by_account` names mailbox handoffs, recovery \
                 checkpoints, recovery receipts and indexing leases. This version does not write them yet. \
                 `lane_records` lists the recovery checkpoints, recovery events and handoffs that the model \
                 lanes of the present login recorded in this workspace, the newest first; no other person \
                 sees them. `GET /swarm/model-lanes/navigation/earlier-runs` lists the runs of an earlier \
                 login that were cut off.\n\
                 - `POST/GET /workspaces/:workspace_id/documents` is retired; use \
                 `/knowledge/documents`.\n\
                 - Workspace delete (owner, Delete + `fs.write`) also removes the workspace's \
                 calendar sources/events/activity spans, Stage captures, Canvases (nodes, edges), \
                 Loom folders, wiki projections/overlays, collections, AI suggestions, \
                 quick-switcher recents, media tiers, assets and debugger breakpoints, the search traces \
                 of the same account and access space, and job artifacts on which nobody holds or held a \
                 grant. The files of such artifacts and the ledger receipts stay. A workspace that carries \
                 the confirmed member administrator cannot be deleted: the constant 403.\n\
                 - Workspace settings (`/workspaces/:workspace_id/settings`, MT-172) live in \
                 `workspace_settings_authority` rows. The signed-in record user reads only rows stamped \
                 with its own account, principal and access space on a workspace it may read \
                 (`fs.read`), and sees the newest one, also from an earlier login. It writes only the \
                 row of its present session, on a workspace it may update (`fs.write`); the first save \
                 of a new login continues from the generation it read. The stamped identity and \
                 workspace fields are READONLY and the record user never deletes a settings row.\n\
                 - The canonical `external_resource_id` of a protected resource is readable only to \
                 the live signed-in caller that holds an active, unexpired, unrevoked `fs.read` grant \
                 on that resource under its own account, principal and access space (MT-172); a \
                 revoked grant or another account's grant reads nothing.\n\
                 - A logout, the withdrawal of a session or a grant, a change of the access space and a \
                 workspace delete wait while an operation of a role, the designation of a validator or the \
                 publication of an artifact holds the authority lock, for at most one `statement_timeout` \
                 (default 300 s), and then fail. An operation that ended without effect, or whose caller has \
                 gone, releases the lock when its transaction has ended. When that end is unknown, a \
                 publication holds the lock until the store can tell it, a role operation and the designation \
                 of a validator until Handshake is restarted. The designation is carried to its end also when \
                 its caller has gone.\n\
                 - Workspace delete whose commit outcome was lost (MT-172): the retry first rereads \
                 the workspace as the signed-in account; while that reread cannot prove the earlier \
                 delete did not commit, the retry is refused and the pending authority-mutation fence \
                 stays in place, so no second delete runs.\n\n\
                 Recovery: 403 -> sign in, or ask the workspace owner for the needed grant.",
                json!({
                    "denial": {"status": 403, "body": {"error": "HSK-403-PROTECTED-RESOURCE"}},
                    "grants": {"read": ["Read", "fs.read"], "create": ["Create", "fs.write"], "update": ["Update", "fs.write"], "delete": ["Delete", "fs.write"], "flight_recorder_read": ["Read", "fr.read"]},
                    "retired_routes": ["POST /workspaces/:workspace_id/documents", "GET /workspaces/:workspace_id/documents"],
                    "kernel_routes": {
                        "GET /kernel/trace_projection": "fr.read",
                        "GET /kernel/dcc_projection": "fr.read",
                        "POST /kernel/session_spawn_tree_dcc_projection": "fr.read",
                        "POST /kernel/dcc_actions/trigger": "fs.write",
                        "GET /kernel/parallel_swarm/dashboard_projection": "fr.read on the workspace (Read grant)"
                    },
                    "dashboard_unreadable_warning": "sections_not_readable_by_account",
                    "receipt_read_route": "GET /kernel/events/aggregates/:aggregate_type/:aggregate_id",
                    "proof_tests": "tests/mt154_non_loom_route_authority_tests.rs"
                }),
            ),
            section_with_json(
                "safety",
                "Debug bundle export and download (MT-156)",
                "`/api/bundles/debug/*` (export, exportable, status, validate, download) requires \
                 the account session:\n\n\
                 - An export must resolve to exactly one workspace the caller reads with \
                 `fr.read`: `scope.wsid`, or the workspace of the named job. A time-window or \
                 problem scope without `wsid`, or a job of another account, is refused with the \
                 constant 403 and no job is created.\n\
                 - The export job records the requesting account and runs as that account's \
                 record user.\n\
                 - Status, validate and download answer only the account that requested the \
                 bundle and still reads its workspace; anything else (including an unknown id) is \
                 the constant 403. A bundle id must be a canonical UUID (400 otherwise), so no \
                 path is built from caller text.\n\
                 - The exportable inventory needs `?wsid=` for a workspace the caller reads.\n\
                 - Bundles are written under `<HANDSHAKE_WORKSPACE_ROOT>/data/bundles` when that \
                 variable is set.",
                json!({
                    "routes": ["POST /api/bundles/debug/export", "GET /api/bundles/debug/exportable", "GET /api/bundles/debug/:bundle_id", "POST /api/bundles/debug/:bundle_id/validate", "GET /api/bundles/debug/:bundle_id/download"],
                    "authority": ["Workspace", "Read", "fr.read"],
                    "denial": {"status": 403, "body": {"error": "HSK-403-PROTECTED-RESOURCE"}},
                    "invalid_bundle_id": {"status": 400},
                    "proof_tests": "tests/mt156_debug_bundle_authority_tests.rs"
                }),
            ),
            section_with_json(
                "safety",
                "Locus jobs run as the requesting account (MT-158)",
                "`POST /jobs` with `job_kind` `locus_operation` (create, update, gate, close, \
                 delete work packets; register, start and complete microtasks; dependencies) \
                 requires the account session:\n\n\
                 - The request names its workspace (`workspace_id`, or `job_inputs.workspace_id` \
                 / `job_inputs.wsid`) and the caller must hold that workspace's `fs.write` grant. \
                 Anonymous requests, requests without a workspace and requests on another \
                 account's workspace get the constant 403 and create no job.\n\
                 - The job, its child Locus jobs and every Locus row they write run as that \
                 account's record user. Work packets, microtasks, microtask iterations and \
                 dependencies belong to the creating account and are invisible to every other \
                 account (the Locus resolve routes answer 404, exactly like a missing id). No \
                 dependency can link two accounts' work packets.\n\
                 - The dependency graph is versioned per account.\n\
                 - `POST /jobs/:id/resume` of a Locus job re-checks the job's workspace grant; a \
                 read-only (`fs.read`) principal is refused.\n\
                 - Every other job kind follows the same session and workspace rule (MT-159, \
                 \"Every job route runs as the requesting account\").",
                json!({
                    "routes": ["POST /jobs (job_kind locus_operation)", "POST /jobs/:id/resume (Locus job)"],
                    "authority": ["Workspace", "Create/Update", "fs.write"],
                    "denial": {"status": 403, "body": {"error": "HSK-403-PROTECTED-RESOURCE"}},
                    "account_owned_tables": ["work_packets", "micro_tasks", "mt_iterations", "dependencies", "storage_graph_anchors (work_packet_dependencies)"],
                    "proof_tests": "tests/mt154_non_loom_route_authority_tests.rs (mt158_*)"
                }),
            ),
            section_with_json(
                "safety",
                "Every job route runs as the requesting account (MT-159)",
                "All `/jobs` routes require the account session:\n\n\
                 - `POST /jobs` (every job kind) names its workspace (`workspace_id`, or \
                 `job_inputs.workspace_id` / `job_inputs.wsid`) and needs that workspace's \
                 `fs.write` grant; the job and its run are written as the account's record user. \
                 A `doc_id` must belong to the named workspace.\n\
                 - `GET /jobs` lists only jobs of workspaces the caller can read; `GET /jobs/:id`, \
                 `POST /jobs/:id/resume` and `POST /jobs/:id/cloud_escalation/consent` answer a job \
                 the caller cannot see exactly like an unknown id (constant 403). Resume and consent \
                 re-check the job's workspace write grant. The login is checked first: if the store \
                 fails in that step, the answer is still the 403. If it fails later, while the job or its rights \
                 are read, all three answer 500 `HSK-500-DB`; that says nothing about the job or your rights, so \
                 try again.\n\
                 - A job goes on when the request that started or resumed it ends before the answer, for example \
                 at a time limit of the caller. Look the job up with `GET /jobs` before you send the request \
                 again. Such a run ends when the workspace is changed or the backend ends. It also needs its \
                 login: after a sign-out the backend can no longer store how the job ended. In these cases the \
                 job stays `running` in the list. When a workspace is opened later, a run that has given no sign \
                 of life for more than 30 seconds becomes `stalled`, and `POST /jobs/:id/resume` can start it \
                 again.\n\
                 - `POST /jobs/:id/cancel` stops a running job or ends a waiting one, a micro task job that keeps \
                 failing included. A running job answers `202` with `stop_requested`: the run is dropped where it \
                 waits, a model call included, and the job then reads `cancelled`. A provider may still bill a call \
                 that was already sent. A second stop while the first is in progress \
                 answers `already_stopping`. A job that was not running answers `ended`. A cancelled job cannot be resumed. \
                 For an MCP tool call the server is asked to stop the call; whether it did is not known.\n\
                 - The consent receipt's `user_id` is the authenticated session's principal; a \
                 `user_id` in the request body is ignored.\n\
                 - Locus ids are per account: two accounts may use the same work packet, microtask \
                 or dependency id; each sees only its own row, and a create never reveals that \
                 another account uses an id.\n\
                 - The schema bootstrap has a 900 s watchdog: a bootstrap that never returns (for \
                 example an operating-system file flush that stalls) fails with \"schema bootstrap \
                 stalled\" instead of hanging.",
                json!({
                    "routes": ["POST /jobs", "GET /jobs", "GET /jobs/:id", "POST /jobs/:id/resume", "POST /jobs/:id/cancel", "POST /jobs/:id/cloud_escalation/consent"],
                    "authority": {"create": ["Workspace", "Create", "fs.write"], "read": ["account session", "fs.read"], "resume_consent": ["Workspace", "Update", "fs.write"], "cancel": ["Workspace", "Update", "fs.write"]},
                    "denial": {"status": 403, "body": {"error": "HSK-403-PROTECTED-RESOURCE"}},
                    "owner_scoped_ids": ["work_packets.wp_id", "micro_tasks.mt_id", "mt_iterations.iteration_id", "dependencies.dependency_id"],
                    "consent_receipt_user_id": "authenticated session principal_id (request body user_id ignored)",
                    "bootstrap_watchdog_s": 900,
                    "proof_tests": "tests/mt154_non_loom_route_authority_tests.rs (mt159_*)"
                }),
            ),
            section_with_json(
                "safety",
                "Debugger breakpoints per document (MT-157)",
                "Debugger breakpoints are stored per rich document in the local embedded store \
                 (`knowledge_debug_breakpoints`) and survive a backend restart. \
                 `GET /debug/documents/:rich_document_id/breakpoints` and \
                 `PUT /debug/documents/:rich_document_id/breakpoints` require the account session:\n\n\
                 - GET needs the document's Read + `fs.read` grant and returns the set ordered by \
                 `source_url`, then `line`, with `condition` and `verified` preserved. Only \
                 accounts that can read the document see its breakpoints.\n\
                 - PUT needs the document's Update + `fs.write` grant. Its body \
                 `{\"workspace_id\", \"breakpoints\": [{\"source_url\", \"line\", \"condition\", \
                 \"verified\"}]}` replaces the whole set; `workspace_id` must be the document's \
                 workspace (400 otherwise). A repeated (`source_url`, `line`) pair is refused \
                 with 409 and nothing changes.\n\
                 - Each PUT appends one EventLedger receipt whose actor is the session principal; \
                 read it with `GET /kernel/events/aggregates/debug_breakpoints/:aggregate_id`, where \
                 the aggregate id is the rich document id (other accounts read an empty list).\n\
                 - A missing session, another account, a read-only principal's PUT, or a write the \
                 database refused answers the constant 403 and leaves the stored set unchanged.\n\
                 - Deleting the document or its workspace removes its breakpoints.",
                json!({
                    "routes": ["GET /debug/documents/:rich_document_id/breakpoints", "PUT /debug/documents/:rich_document_id/breakpoints"],
                    "grants": {"get": ["RichDocument", "Read", "fs.read"], "put": ["RichDocument", "Update", "fs.write"]},
                    "table": "knowledge_debug_breakpoints",
                    "order": ["source_url", "line"],
                    "denial": {"status": 403, "body": {"error": "HSK-403-PROTECTED-RESOURCE"}},
                    "workspace_mismatch": {"status": 400},
                    "duplicate_source_line": {"status": 409},
                    "receipt_read_route": "GET /kernel/events/aggregates/debug_breakpoints/:aggregate_id",
                    "survives_restart": true,
                    "proof_tests": "tests/mt157_debug_breakpoints_authority_tests.rs"
                }),
            ),
        ],
        anchors: {
            let mut anchors = vec![
                page_link("rich-documents-surface"),
                route_anchor("POST", "/usermanual/resync"),
                spec_anchor("10.15.8"),
            ];
            for group in [
                SurfaceGroup::Jobs,
                SurfaceGroup::DocumentBreakpoints,
                SurfaceGroup::ProductScreenshotCapture,
            ] {
                anchors.extend(group_route_anchors(group));
            }
            anchors
        },
    }
}

/// WP-KERNEL-012 MT-138: the no-context storage and restart contract for the
/// Atelier domain after its embedded-store port.
fn page_atelier_storage_authority() -> NewUserManualPage {
    NewUserManualPage {
        slug: "atelier-storage-authority".into(),
        title: "Atelier — Embedded Storage Authority".into(),
        page_kind: "surface_guide",
        audience: "model_and_operator",
        spec_anchors: vec!["2.3.13.0".into(), "6.0.0".into()],
        sections: vec![
            section(
                "purpose",
                "Atelier storage authority after the port",
                "Atelier reads and writes Handshake's single embedded SurrealDB authority through \
                 `AtelierStore`. There is no legacy server database, alternate local database, in-memory, mock, compatibility, or \
                 fallback database path. Domain mutations and their EventLedger evidence use the \
                 same embedded authority boundary.",
            ),
            section_with_json(
                "workflows",
                "Startup and restart behavior",
                "Before the backend serves routes, the global Surreal bootstrap verifies the \
                 compiled schema lineage and fingerprint. `AtelierStore::bootstrap_schema` then \
                 reuses a complete Atelier projection, applies the canonical bounded projection \
                 only when the Atelier surface is wholly absent, and refuses partial or full-count \
                 catalog divergence. Inspection and canonical DDL run under one shared bootstrap \
                 mutex, and DDL applies in one transaction. Exact-complete reuse verifies canonical \
                 fields, indexes, and events, not only table names. Its `AtelierStore::ensure_schema` \
                 readiness check also verifies every canonical `atelier_*` table and fails startup \
                 closed if any table is missing. After readiness succeeds, \
                 `bootstrap_builtin_command_corpus` projects the built-in CKC command corpus into \
                 the same store and removes obsolete builtin descriptors and blocked records. An \
                 unchanged restart performs no corpus mutation, timestamp refresh, or event append. \
                 Restarting reopens the same data directory, repeats both gates, and preserves \
                 existing Atelier rows.",
                json!({
                    "authority": "embedded_surrealdb",
                    "schema_bootstrap": "AtelierStore::bootstrap_schema",
                    "schema_atomicity": "shared_mutex_and_single_transaction",
                    "catalog_reuse_gate": ["tables", "fields", "indexes", "events"],
                    "readiness_gate": "AtelierStore::ensure_schema",
                    "startup_projection": "AtelierStore::bootstrap_builtin_command_corpus",
                    "obsolete_builtin_policy": "remove_descriptor_and_blocked_records",
                    "unchanged_restart_writes": 0,
                    "fallbacks": [],
                    "failure_mode": "fail_closed_before_routes"
                }),
            ),
            section_with_json(
                "schema",
                "Where the SurrealDB schema comes from",
                "`storage/surreal/schema.surql` is the declarative authority for the global schema, \
                 which includes every Atelier table. Some modules (for example model lanes, the \
                 process ledger and Palmistry) keep their own schema files in the same directory. \
                 Startup proves the exact bytes of the global schema against a pinned SHA-256, parses \
                 the same source into a sorted semantic catalog, and verifies exact identities and \
                 counts for 323 tables, 4,085 authored fields, 895 indexes, 50 events, two views, and \
                 two sequences. The \
                 live catalog is then read from the pinned SurrealDB 3.2 engine and compared with an \
                 exact structured fingerprint. A fresh embedded RocksDB bootstrap, adversarial \
                 catalog mutations, shutdown, reopen, and unchanged-fingerprint checks prove that \
                 source, applied state, and restarted state agree. Unknown, missing, or redefined \
                 objects fail closed; startup never substitutes another database or prunes ordinary \
                 application records. An existing store is changed only when its state matches an \
                 exact hash-allowlisted predecessor lineage. For the retired-registry lineage, startup transactionally rewrites the 61 historically registered rows \
                 from the retired `migration_file` field to `schema_source`, adds the current-only \
                 0343 support-table registry row and the MT-142 `knowledge_rich_document_title_anchors` \
                 table with its registry row for a final exact 63-row registry, removes the \
                 retired field, preserves \
                 application records, and reports `upgraded_supported_predecessor`. Stores at the \
                 MT-142 pin gain the MT-151 `loom_blocks.journal_key` UNIQUE index (materialised \
                 on existing journal rows first) and the `storage_graph_anchors` table in place \
                 through the same exact-state-guarded transaction, and each later pinned lineage is \
                 upgraded in place the same way. The upgrade from revisions 167 to 171 derives a stored \
                 input of model lane records again. If the stored text of such a record is not valid \
                 JSON, that upgrade stops and is rolled back whole. Every other predecessor or divergent \
                 lineage is \
                 rejected with `HANDSHAKE_SURREAL_SCHEMA_UNSUPPORTED_LINEAGE`. Registry value \
                 `storage/surreal/schema.surql` is relative to the crate source root \
                 `src/backend/handshake_core/src`, resolving repo-wide to \
                 `src/backend/handshake_core/src/storage/surreal/schema.surql`. The global schema \
                 is pinned by `GENERATED_SURREALQL_SHA256` (exact source bytes) and \
                 `DECLARATIVE_SCHEMA_CATALOG_SHA256` (parsed catalog). The live engine catalog is \
                 checked against `ROUTING_SUCCESSOR_BASE_INFO` when only the global schema is \
                 applied, and against `ROUTING_SUCCESSOR_PRODUCTION_INFO` (fingerprint, field count \
                 and index count) once the module schemas are applied too. \
                 `EXPECTED_SCHEMA_INFO_SHA256` is not a live check: it is the retained revision 166 \
                 global-schema fingerprint, used to recognize such a store as a supported \
                 predecessor. All of these constants are declared in `storage/surreal/schema.rs`. The engine \
                 is surrealdb 3.2.0, the restart proof is `close/reopen`, and the drift \
                 policy is `fail_closed`.",
                json!({
                    "schema_source": "storage/surreal/schema.surql",
                    "schema_source_base": "src/backend/handshake_core/src",
                    "schema_source_repo_path": "src/backend/handshake_core/src/storage/surreal/schema.surql",
                    "supported_predecessor_transition": {
                        "allowlist": "exact_state_schema_info_and_61_row_predecessor_registry_sha256",
                        "registry_rewrite": "61_historical_migration_file_rows_to_63_current_schema_source_rows",
                        "pre_mt142_lineage": "revision_157_stores_gain_knowledge_rich_document_title_anchors_in_place",
                        "pre_mt151_lineage": "mt142_pin_stores_gain_loom_blocks_journal_key_and_storage_graph_anchors_in_place",
                        "ordinary_application_records": "preserved",
                        "reported_outcome": "upgraded_supported_predecessor",
                        "all_other_lineages": "rejected"
                    },
                    "proof_layers": [
                        "GENERATED_SURREALQL_SHA256",
                        "DECLARATIVE_SCHEMA_CATALOG_SHA256",
                        "ROUTING_SUCCESSOR_BASE_INFO",
                        "ROUTING_SUCCESSOR_PRODUCTION_INFO"
                    ],
                    "revision_166_predecessor_pin": "EXPECTED_SCHEMA_INFO_SHA256",
                    "catalog_counts": {
                        "tables": 323,
                        "authored_fields": 4085,
                        "indexes": 895,
                        "events": 50,
                        "views": 2,
                        "sequences": 2
                    },
                    "engine_binding": "surrealdb 3.2.0",
                    "restart_proof": "embedded_rocksdb_close_reopen",
                    "drift_policy": "fail_closed"
                }),
            ),
            section(
                "navigation",
                "Inspecting the live surface",
                "- `GET /atelier/overview` returns bounded counts for the curated Atelier tables.\n\
                 - `GET /atelier/command-corpus` reads the durable builtin-command projection.\n\
                 - Storage-originated Atelier route failures are never permission to read from an \
                 alternate database. Request validation, not-found, and conflict responses remain \
                 ordinary `400`, `404`, and `409` domain outcomes.",
            ),
            section(
                "inputs_outputs",
                "Intake classification, contact sheets and facial review",
                "Each route needs the signed-in account session: fs.read to read, fs.write to \
                 change. It reaches only that account's batches, items and artifacts.\n\n\
                 - `POST /atelier/intake/items/:item_id/classification`\n\
                 - `POST /atelier/intake/batches/:batch_id/facial/analyze`\n\
                 - `POST /atelier/intake/batches/:batch_id/facial/review/session`\n\
                 - `GET /atelier/facial/features`\n\
                 - `GET /atelier/facial/artifacts/read`\n\
                 - `POST /atelier/facial/review/claims`\n\
                 - `POST /atelier/facial/review/decisions`\n\
                 - `POST /atelier/facial/review/status`\n\
                 - `POST /atelier/facial/review/montage`\n\
                 - `POST /atelier/facial/review/export`\n\
                 - `POST /atelier/intake/batches/:batch_id/classifications`\n\
                 - `POST /atelier/contact-sheets/export`\n\n\
                 Order: classify the items or analyze the batch, create a review session, claim a \
                 shard, record decisions, then status, montage and export. The tool entry of each \
                 route names its fields. Health and audit posture (HBR-INT-009): every change writes \
                 an EventLedger event or a receipt artifact, and nothing runs in the background.\n\n\
                 Folder import: in the desktop, Ingest, the person presses Choose folder and picks a \
                 folder in the Windows window (a model's click does not open it). The desktop sends \
                 each picture's bytes to `POST /atelier/intake/folder-import`; no path is sent or \
                 stored. PNG, JPEG and WebP up to 64 MiB, up to 1000 per folder, no subfolders; a \
                 link that leads out of the folder and a broken picture are named and the rest goes \
                 on. Stop leaves a batch; choosing the same folder again continues it. A kept \
                 (accepted) item is the account's media asset. A picture that was not opened (WebP has \
                 no decoder in analysis) is recommended for review, never culled.",
            ),
            section(
                "recovery",
                "Recovery",
                "1. Preserve the configured `HANDSHAKE_DATA_DIR`; do not delete it as a repair.\n\
                 2. First inspect any global Surreal schema lineage, manifest, or fingerprint error; \
                 it occurs before the Atelier gate.\n\
                 3. If global bootstrap succeeds, inspect the Atelier error for a partial schema, \
                 full-count catalog mismatch, or the first missing `atelier_*` table. Divergent \
                 lineage is refused, not overwritten.\n\
                 4. Repair the canonical SurrealDB schema/open path, then restart the backend.\n\
                 5. Verify `GET /atelier/overview` and `GET /atelier/command-corpus`; never configure \
                 an alternate database or bypass the readiness gate.",
            ),
        ],
        anchors: vec![
            route_anchor("GET", "/atelier/overview"),
            route_anchor("GET", "/atelier/command-corpus"),
            route_anchor("POST", "/atelier/intake/folder-import"),
            route_anchor("POST", "/atelier/intake/items/:item_id/classification"),
            route_anchor("POST", "/atelier/intake/batches/:batch_id/facial/analyze"),
            route_anchor("POST", "/atelier/intake/batches/:batch_id/facial/review/session"),
            route_anchor("GET", "/atelier/facial/features"),
            route_anchor("GET", "/atelier/facial/artifacts/read"),
            route_anchor("POST", "/atelier/facial/review/claims"),
            route_anchor("POST", "/atelier/facial/review/decisions"),
            route_anchor("POST", "/atelier/facial/review/status"),
            route_anchor("POST", "/atelier/facial/review/montage"),
            route_anchor("POST", "/atelier/facial/review/export"),
            route_anchor("POST", "/atelier/intake/batches/:batch_id/classifications"),
            route_anchor("POST", "/atelier/contact-sheets/export"),
            page_link("startup-and-run-commands"),
            page_link("embedded-store-recovery"),
            spec_anchor("2.3.13.0"),
            spec_anchor("6.0.0"),
        ],
    }
}

/// WP-KERNEL-012 MT-072: the editor Settings & Preferences surface, authored as the canonical typed
/// PreferenceRecord authority (Master Spec §10.17). Lists every editor `preference_id`, its value type,
/// default, and the exact recovery/inspection routes so a no-context model/operator can set, reset, and
/// audit editor preferences without reading source.
fn page_editor_preferences() -> NewUserManualPage {
    NewUserManualPage {
        slug: "editor-preferences-surface".into(),
        title: "Editor Settings & Preferences (PreferenceRecord)".into(),
        page_kind: "surface_guide",
        audience: "model_and_operator",
        spec_anchors: vec!["10.17".into()],
        sections: vec![
            section(
                "purpose",
                "What this surface is",
                "Editor settings (font size, tab size, word wrap, syntax palette, keybinding overrides, \
                 and the code-editor view toggles) persist as the canonical typed **PreferenceRecord** \
                 authority in embedded SurrealDB — NOT as an opaque workspace-settings JSON blob. Every editor \
                 preference has a stable `preference_id`, a declared `value_type`, a registry `default`, a \
                 `scope` (workspace), a `source` (`default`/`operator`/`migration`), a monotonically \
                 increasing `revision`, typed validation, reset-to-default semantics, a full change \
                 history, and recoverable EventLedger receipts. Authority is the embedded SurrealDB row + the \
                 `PREFERENCE_RECORD_CHANGED` EventLedger receipt — never a projection or the settings UI.",
            ),
            section_with_json(
                "workflows",
                "Routes and preference ids",
                "All routes are workspace-scoped under `/workspaces/{workspace_id}/preferences`:\n\n\
                 - `GET /workspaces/{workspace_id}/preferences` — the redacted projection (effective \
                 value, default, scope, source, revision for every editor preference).\n\
                 - `GET /workspaces/{workspace_id}/preferences/{preference_id}` — the resolved record; an \
                 unset defined preference resolves to its registry default (never null), `revision=0`.\n\
                 - `PUT /workspaces/{workspace_id}/preferences/{preference_id}` body `{\"value\": ...}` — \
                 set a typed value. Out-of-range / wrong-type / unknown-enum values are rejected with a \
                 structured HTTP 400 (`preference_validation_failed`), never coerced.\n\
                 - `POST /workspaces/{workspace_id}/preferences/{preference_id}/reset` — reset to the \
                 registry default (a mutation with `source=operator` and its own receipt; NOT a delete).\n\
                 - `GET /workspaces/{workspace_id}/preferences/{preference_id}/history` — the change \
                 receipts, newest first, each pointing at its EventLedger event id.\n\n\
                 Defined editor `preference_id`s (namespace `view-defaults`): `view-defaults.editor.font-size` \
                 (float 6..48, default 13.0), `view-defaults.editor.tab-size` (int 1..16, default 4), \
                 `view-defaults.editor.insert-spaces` (bool, default true), `view-defaults.editor.word-wrap` \
                 (enum off|on|bounded, default off), `view-defaults.editor.word-wrap-column` (int 20..400, \
                 default 80), `view-defaults.editor.render-whitespace` (enum none|boundary|all, default \
                 none), `view-defaults.editor.minimap-enabled`, `view-defaults.editor.sticky-scroll`, \
                 `view-defaults.editor.line-numbers` (bool, default true), `view-defaults.editor.line-height` \
                 (float 1.0..2.0, default 1.0), `view-defaults.editor.bracket-matching`, \
                 `view-defaults.editor.indent-guides` (bool, default true), \
                 `view-defaults.editor.reading-mode-default` (bool, default false), \
                 `view-defaults.editor.syntax-palette-mode` (enum muted|standard|custom, default standard), \
                 `view-defaults.editor.syntax-custom-colors` (json-object of scope->sRGBA), \
                 `view-defaults.editor.keybinding-overrides` (json-object of action->chord).",
                json!({
                    "namespace": "view-defaults",
                    "preference_ids": [
                        "view-defaults.editor.font-size",
                        "view-defaults.editor.tab-size",
                        "view-defaults.editor.insert-spaces",
                        "view-defaults.editor.word-wrap",
                        "view-defaults.editor.word-wrap-column",
                        "view-defaults.editor.render-whitespace",
                        "view-defaults.editor.minimap-enabled",
                        "view-defaults.editor.sticky-scroll",
                        "view-defaults.editor.line-numbers",
                        "view-defaults.editor.line-height",
                        "view-defaults.editor.bracket-matching",
                        "view-defaults.editor.indent-guides",
                        "view-defaults.editor.reading-mode-default",
                        "view-defaults.editor.syntax-palette-mode",
                        "view-defaults.editor.syntax-custom-colors",
                        "view-defaults.editor.keybinding-overrides"
                    ],
                    "event_ledger_type": "PREFERENCE_RECORD_CHANGED"
                }),
            ),
            section(
                "recovery",
                "Failure and recovery steps",
                "- A preference that seems 'stuck' on the wrong value: `GET \
                 .../preferences/{preference_id}` shows the effective value + `revision` + `source`. If \
                 `source=default` and `revision=0`, no explicit value is stored (the registry default is \
                 in force).\n\
                 - Undo a bad change: `POST .../preferences/{preference_id}/reset` restores the default \
                 and appends a receipt; the prior value is preserved in the change history (`GET \
                 .../history`), so a reset never loses provenance and can be re-applied by reading the old \
                 `new_value` from the history and PUTting it back.\n\
                 - Audit who changed what: `GET .../preferences/{preference_id}/history` returns every \
                 receipt (before/after revision, old/new value, actor, `event_ledger_event_id`). The durable \
                 receipt lives in the kernel event ledger, NOT the Flight-Recorder `/events` business-event \
                 projection (that projection does not carry preference records and rejects `KE-` ids); \
                 correlate the `event_ledger_event_id` (a `KE-...` id) via `GET \
                 /kernel/events/aggregates/preference_record/{scope}:{scope_ref}:{preference_id}` for the \
                 durable EventLedger receipt.\n\
                 - A rejected write (HTTP 400 `preference_validation_failed`) never persisted anything — \
                 re-read the record to confirm it is unchanged, then PUT an in-range value.\n\
                 - Recover a transient save failure: an `Unavailable` backend during a preference write \
                 surfaces a visible error and retains the edit; the settings dialog exposes a \
                 \"Retry saving preference\" affordance that re-dispatches the exact retained edit (a \
                 validation 400 is non-retryable and is not re-sent).\n\
                 - Diagnostic posture (HBR-INT-009): Tier 1 Flight Recorder = WIRED (the \
                 `PREFERENCE_RECORD_CHANGED` receipt is durable EventLedger evidence in the kernel event \
                 ledger, appended in the same embedded SurrealDB transaction as the record write, and recoverable \
                 via the kernel aggregate endpoint above rather than the FR `/events` projection). Tier 2 \
                 internal_diagnostics and Tier 3 Palmistry = DEFERRED for this surface (neither has a \
                 preference-specific event; preference reads/writes surface through the standard backend \
                 request diagnostics).",
            ),
        ],
        anchors: vec![
            page_link("rich-documents-surface"),
            page_link("failure-modes-and-recovery"),
            spec_anchor("10.17"),
        ],
    }
}

fn page_mcp_servers() -> NewUserManualPage {
    NewUserManualPage {
        slug: "mcp-servers-surface".into(),
        title: "MCP Servers — tool calls on configured servers".into(),
        page_kind: "surface_guide",
        audience: "model_and_operator",
        spec_anchors: vec!["11.3.2.3".into()],
        sections: vec![
            section(
                "purpose",
                "What this surface is",
                "A job calls one tool on a Model Context Protocol server that a person has \
                 configured. Handshake starts the server inside the Windows sandbox when the first \
                 job needs it, records the process in the process ownership ledger, sends the call \
                 through the Tool Gate and ends the whole process tree when the server is stopped or \
                 the backend shuts down. No server is configured by default and nothing starts by \
                 itself. A job or a model names only a server id, a listed tool and the tool \
                 arguments, never a program, program arguments or environment.",
            ),
            section_with_json(
                "workflows",
                "Configure a server",
                "The server list is `mcp_servers.json` in Handshake's data folder \
                 (`HANDSHAKE_DATA_DIR`, else `data` under the repository root). \
                 `HANDSHAKE_MCP_SERVERS_CONFIG_PATH` names another file, which then has to exist. \
                 There is no Settings page for it yet. The file is read again for every job; a \
                 changed server is restarted by its next job.\n\n\
                 Server fields: `id` (a-z, 0-9, `-`, `_`), `program` (full path of an `.exe`), \
                 `args`, `env`, `working_dir`, `read_paths`, `write_paths`, `network` (`none` \
                 default, or `outbound`), `request_timeout_ms` (60000), `startup_timeout_ms` \
                 (30000), `memory_limit_mb` (1024), `tools`. Besides Windows itself the sandbox lets the server read only \
                 its program and the listed paths, so list the folders that hold its libraries or \
                 scripts in `read_paths`.\n\n\
                 Tool fields: `name`, `input_schema`, `side_effect` (`READ`, `WRITE`, `EXECUTE`), \
                 `idempotency` (default `NON_IDEMPOTENT`), `capability`, \
                 `approved_without_prompt` (default false), `path_argument`. A server runs only the \
                 tools listed here. Every call needs consent and there is no consent prompt yet, so a tool is \
                 refused unless it has `approved_without_prompt`.\n\n\
                 `args` and `env` may hold secrets. They do not appear in logs, the Flight Recorder \
                 or the routes; keep the file readable for your Windows account only.",
                json!({
                    "schema_version": 1,
                    "servers": [{
                        "id": "files",
                        "program": "C:\\Tools\\files-server\\server.exe",
                        "read_paths": ["C:\\Tools\\files-server", "C:\\Work\\notes"],
                        "tools": [{
                            "name": "read_note",
                            "input_schema": {"type": "object"},
                            "side_effect": "READ",
                            "capability": "fs.read",
                            "approved_without_prompt": true,
                            "path_argument": "path"
                        }]
                    }]
                }),
            ),
            section_with_json(
                "workflows",
                "Call a tool and watch it",
                "Create a job with `POST /jobs`: `job_kind` `workflow_run`, `protocol_id` \
                 `mcp_tool_call_v1`, `workspace_id`, and `job_inputs` with exactly `server_id`, \
                 `tool` and `arguments`. The job has the capabilities of the `Analyst` profile, so a \
                 tool whose `capability` is not in that profile is refused. The job output holds \
                 `server_id`, `tool`, `mcp_request_id` and the redacted `result`.\n\n\
                 Only the account that the backend is mounted for may use these routes:\n\
                 - `GET /mcp/status` — configured servers with their tools, process state, \
                 connection health and the latest requests.\n\
                 - `POST /mcp/requests/{request_id}/cancel` — ask a running call to stop (202); \
                 `POST /jobs/:id/cancel` does the same by job.\n\
                 - `POST /mcp/servers/{server_id}/stop` — fail what waits and end the process \
                 tree.",
                json!({
                    "job": {
                        "job_kind": "workflow_run",
                        "protocol_id": "mcp_tool_call_v1",
                        "workspace_id": "<workspace id>",
                        "job_inputs": {
                            "server_id": "files",
                            "tool": "read_note",
                            "arguments": {"path": "C:\\Work\\notes\\a.md"}
                        }
                    }
                }),
            ),
            section(
                "recovery",
                "States and recovery",
                "Request states: `running`, `completed`, `failed`, `timed_out`, \
                 `cancel_requested`, `outcome_unknown`. After `timed_out`, `cancel_requested` or \
                 `outcome_unknown` the server may still have done the work: check the effect before \
                 you run a tool that writes again. A sent call is never sent a second time by \
                 itself. Stopping the server is the way to end work it did not give up.\n\n\
                 Process states: `not_started`, `starting`, `running`, `exited`, `stopped`, \
                 `start_unsettled`, `cleanup_failed`, `stop_unrecorded`. A server is replaced only \
                 after the end of its predecessor was observed. If `start_unsettled` or \
                 `cleanup_failed` stays, restart the backend: the process ledger keeps the row open \
                 and restart reclaim settles it. `stop_unrecorded` means the process ended and \
                 reconciliation closes the row.\n\n\
                 A connection `circuit_open` means reconnecting gave up; the next job after the \
                 cool-down tries again. Standard error of a server is counted and discarded. Lasting \
                 records: Flight Recorder kinds `mcp.server` and `mcp.lifecycle`, and Diagnostics \
                 with codes that start with `HSK-MCP-`. `GET /mcp/status` covers this backend run \
                 only.",
            ),
        ],
        anchors: vec![
            page_link("permissions-and-safety"),
            page_link("failure-modes-and-recovery"),
            spec_anchor("11.3.2.3"),
        ],
    }
}

fn page_gpu_owner_and_vulkan_shell() -> NewUserManualPage {
    NewUserManualPage {
        slug: "gpu-owner-and-vulkan-shell".into(),
        title: "GPU Owner And Vulkan Shell".into(),
        page_kind: "surface_guide",
        audience: "model_and_operator",
        spec_anchors: vec!["15".into(), "10.15.8".into()],
        sections: vec![
            section(
                "purpose",
                "What the GPU owner is",
                "Handshake has one GPU owner per process: `GpuOwner`, in the crate \
                 `handshake-vulkan-renderer` (`src/frontend/handshake_native/vulkan-renderer`). It alone \
                 creates the Vulkan instance, device and queue, places the device memory of the images \
                 and buffers it makes, and keeps the ledger through which every module's GPU work is \
                 admitted, charged and settled. A second owner in the same process is refused with \
                 `owner_already_open`.\n\n\
                 The host keeps the owner: quota policy, attaching and revoking clients, recovery, \
                 totals and shutdown. A module gets a `GpuClient` from the host. Its module and client \
                 numbers are fixed when it is issued. It reaches only its own claims and cannot raise \
                 the quota, act for another client or close the owner. No module opens a device, queue \
                 or memory pool of its own, and no module sets its own byte limit. A `DeviceLease` hands \
                 a client the device for its own objects only: work reaches the queue through the owner. \
                 A module that uses the client port (crate `hsk-studio-render-gpu-port`) converts its \
                 client with `into_port` after the host authorized it. It admits and settles through \
                 the port and uses the grant of its admission for the lease, owner resources and \
                 submission.\n\n\
                 The life of a claim: admit (reserve bytes against the quota), lease the device or let \
                 the owner make images, buffers and surfaces, submit, observe, settle once. The owner \
                 observes the end of submitted work on its own queue; a client never reports it.\n\n\
                 The Vulkan shell is a client of this owner. The shell program (crate `handshake_shell`) \
                 opens the owner once, with presentation. Its presenter attaches one client for each \
                 window under module number 214 (attribution only) and admits one display claim per \
                 window, which reserves 256 MiB unless the host says otherwise. Every window has its own \
                 claim, surface and swapchain; all windows share the one device and the one ledger.",
            ),
            section(
                "run_commands",
                "Run it and read its lines",
                "Windows x64 only so far. Nothing on this page needs the backend, an account or a \
                 workspace.\n\n\
                 1. The product binary: \
                 `cargo run --manifest-path src/frontend/handshake_shell/Cargo.toml -p handshake_shell --bin handshake_shell`. \
                 Current behaviour: it refuses before it opens anything. It prints one line on standard \
                 error, `HSK_SHELL_REFUSED code=startup.no_device_authority capability=device.gpu.shell missing=\"...\"`, \
                 and exits with code 7. No device, window, ring or thread was made. NOT YET WIRED: the \
                 product's device authority. Two things are missing and the line names both: the \
                 capability `device.gpu.shell` in the capability registry, and the kernel issuer's \
                 reviewed binding. Nothing a caller supplies can stand in for them, so this refusal is \
                 the correct outcome today and not a fault to repair.\n\
                 2. The shell program under test authority, for a person to look at by hand: \
                 `cargo run --manifest-path src/frontend/handshake_shell/Cargo.toml -p handshake_shell --example shell_program -- --show-on-my-desktop --seconds 30`. \
                 Add `--diag-ring <path>` to name the file of the version 2 diagnostics ring. Without \
                 `--show-on-my-desktop` it prints its usage, opens nothing and exits with code 2. It \
                 opens one quiet window and closes after the seconds given (30 when none are given) or \
                 by its close button. Models and tests never run it.\n\
                 3. A check that needs no device and opens nothing: \
                 `cargo test --manifest-path src/frontend/handshake_shell/Cargo.toml -p handshake_shell --test startup_gate`. \
                 The tests of the owner itself (`src/frontend/handshake_native/vulkan-renderer/tests`) \
                 need a real Vulkan device and fail without one; `HANDSHAKE_REQUIRE_VULKAN_GPU=0` turns \
                 that into a skip with one `HSK_GPU_SKIP` line per test.\n\n\
                 Lines to expect, in this order:\n\
                 - `HSK_SHELL_RECEIPT binary=test name=<name> product=false device_authority=none capability_required=device.gpu.shell`: \
                 the first line a test or example binary prints. The run is not the product and \
                 authorizes nothing.\n\
                 - `HSK_SHELL_PALMISTRY state=<state> reason=<reason> session=<id> watched_from=first_heartbeat untold_on=<endings>`: \
                 whether a watcher was started. States: `launched`, `handshake_unconfirmed`, `degraded`. Reasons of a degraded \
                 start: `no_host_scope`, `no_lease`, `no_ring`, `exe_not_found`, `spawn_failed`. A \
                 degraded start still runs the program, without a confirmed watcher.\n\
                 - `HSK_SHELL_UNAVAILABLE kind=device_unavailable code=4 when=<at_start or after_loss> reason=<key> drawn=false drawn_waits_for=ui_layer fallback_renderer=none`: \
                 only when no device is available. A sentence in plain words follows on standard error.\n\
                 - `HSK_SHELL_END kind=<kind> code=<n> detail=<code or none>`, and when the loop ran the \
                 counters `windows_created`, `windows_destroyed`, `quiet_broken`, `frames_presented`, \
                 `frames_failed`, `beats`, `access_updates`, `attach_refused`, `settled`, `ring_marked`, \
                 `watcher`, `windows_opened`, `key_reuse`, `device_losses`, `device_rebinds`, \
                 `windows_rebound`, `windows_unrecovered`, `windows_left`, `finish_refused`. The exit \
                 code of the process is `code`.\n\n\
                 Exit codes: 0 `clean`, 2 `usage`, 3 `unsupported`, 4 `device_unavailable`, 5 `no_window`, \
                 6 `loop_failed`, 7 `no_device_authority`, 8 `shutdown_unsettled`, \
                 9 `watcher_not_acknowledged`, 10 `heartbeat_refused`.",
            ),
            section(
                "inputs_outputs",
                "States you can read, and where",
                "The owner reports every change as one numbered event (`OwnerEvent`, numbers 1 to 37). \
                 An event holds a closed code, up to three counters and the opaque numbers of whom it \
                 concerns: module, client, claim, operation and device generation. It holds no text, \
                 path or adapter name. An event proves no committed operation and grants nothing.\n\n\
                 Events: 1 `Phase` (1 opening, 2 open, 3 device lost, 4 rebinding, 5 unavailable, \
                 6 shutting down, 7 closed), 2 `VulkanDeviceLost`, 3 `Unavailable`, 4 `Admitted`, \
                 5 `AdmissionDenied`, 6 `AuthorizeRefused`, 7 `ChargeRefused`, 8 `Settled`, \
                 9 `SettleRefused`, 10 `RetainedReleased`, 11 `ClaimRebound`, 12 `ClaimRebindRefused`, \
                 13 `ClientRevoked`, 14 `ShutdownOutstanding`, 15 `SubmitRefused`, \
                 16 `SubmissionRefused`, 17 `DeviceFault`, 18 `GenerationRetired`, \
                 19 `DeviceRebindRefused`, 20 `DeviceRetainedAtClose`, 21 `ClientAttached`, \
                 22 `AttachRefused`, 23 `ClientDropped`, 24 `ClaimAbandoned`, 25 `ClaimReclaimed`, \
                 26 `ClaimLeaked`, 27 `LostDeviceSetAside`, 28 `RetainedDeviceDestroyed`, \
                 29 `DeviceLeaked`, 30 `DeviceCreatingAtClose`, 31 `ResourceMade`, 32 `ResourceEnded`, \
                 33 `ResourceRefused`, 34 `SwapchainChanged`, 35 `SwapchainEnded`, 36 `PresentRefused`, \
                 37 `AccessRefused`.\n\n\
                 Where the shell program puts them:\n\
                 - internal_diagnostics: each event 1 to 37 becomes one row in the typed recorder of \
                 the program, which keeps the last 512 events of the process (row 0 counts the ones \
                 that were discarded). The recorder is inside the process; no window or route of the \
                 shell program shows it yet.\n\
                 - The version 2 diagnostics ring, when the run has one: in a GPU row the high 32 bits of \
                 `counter_a` are `0x47505500`, bits 16 to 31 are the event number and bits 0 to 15 the \
                 module number (0 when the event concerns no module). `counter_b` is the one value of \
                 the row. Event 2 has ring code 13 (`VulkanDeviceLost`) and the lost generation as its \
                 value; every other row has ring code 65535. A refusal, loss or leak is written as \
                 degraded with severity warn, normal progress as end with severity info. Events 4, 8, \
                 10, 11, 21, 23, 25, 31, 32, 34 and 35 stay in the recorder only, so that the ring keeps \
                 its history for the rarer rows.\n\
                 - The value of a row is the first counter of its event, with these exceptions: events \
                 8 and 14 give the third (bytes still retained, bytes still charged) and events 17, 20, \
                 24 and 27 the second (fault number, holders, charged bytes, holders). The value of a \
                 refusal is its reason number, listed under Typed outcomes.\n\
                 - Row 0 counts observations that were discarded: the queue of 128 was full, or a \
                 module number did not fit. A nonzero row 0 is a gap. Do not read the ring as complete \
                 around it.\n\
                 - Rows 240, 241 and 242 come after successful presentations, at most once a second and \
                 only when the number changed: bytes charged against the quota (240), staging bytes of \
                 clients and owner together (241), and the sum of the driver's usage estimates of all \
                 heaps (242; no row when an estimate is missing, stale or incomplete). The three \
                 overlap. Read them separately and never add them.\n\
                 - Palmistry: a confirmed watcher reads the same ring from the first heartbeat on and \
                 keeps its last 64 events in its record of the end of the process.\n\n\
                 What the host reads from the owner itself, in the same process:\n\
                 - `LedgerUsage`, the ledger now: `policy` (the quota in force), `charged_bytes`, \
                 `reserved_bytes`, `retained_bytes`, `committed_bytes`, `staging_bytes`, `open_claims`, \
                 `retained_claims`, `revoked_claims`, `in_flight`, `leases`, `attached_clients`, \
                 `abandoned_claims`, `leaked_claims`, `owned_resources`, `owned_bytes`, \
                 `owned_staging_bytes`, the device binding (generation, lost or not) and \
                 `admission_open`.\n\
                 - `LedgerCounters`, what happened so far: `admitted`, `denied`, `authorize_refused`, \
                 `charge_refused`, `settled`, `settled_retaining`, `retained_released`, \
                 `settle_refused`, `double_release`, `rebound`, `rebind_refused`, `attached`, `revoked`, \
                 `abandoned`, `reclaimed`, `leaked`, `device_losses`, `generations`, `submitted`, \
                 `completed`, `completed_lost`, `completed_no_effect`, `submission_refused`, \
                 `retired_in_flight`, `resources_made`, `resources_ended`.\n\
                 - `MemorySnapshot`, the device's own view: the generation, the budget source and one \
                 `HeapSample` per heap (`size_bytes`, `device_local`, `placement`, `budget`, `usage`). \
                 The budget source is `DriverEstimate` (estimates of the driver through \
                 `VK_EXT_memory_budget`, which change with the load of the system) or `Unavailable` (the \
                 device does not offer them: budget and usage are unknown). The placement of a heap is \
                 `dedicated`, `shared` or `unknown`. An integrated or virtual device does not say which, \
                 so its device-local heaps count as neither.\n\
                 - Every byte number says how it is known (`ByteQuantity`): `Measured`, `Estimated` or \
                 `Unknown`. The memory objects of the owner (`OwnerMemoryUse`) are measured. Budget and \
                 usage of the driver are estimates. The bytes of swapchain images are an estimate and \
                 are never charged to a claim. The charges of the ledger, the measured memory of the \
                 owner and the estimates of the driver are three different observations and are never \
                 merged.\n\
                 - Staging (upload and readback buffers) is counted apart from committed device memory: \
                 `staging_bytes` is what clients reported, `owned_staging_bytes` the measured part the \
                 owner placed.\n\n\
                 The quota source: the ledger admits against a `QuotaPolicy` that the host supplies. It \
                 is `Unavailable`, which denies every admission, or `Configured` with `limit_bytes`, \
                 `max_claims`, `max_in_flight_per_claim` and a revision. The owner invents no number. A \
                 test or example binary runs under the test policy of the shell program: 4 claims, \
                 1 GiB, 16 unfinished submissions per claim, revision 1. That is a test value, not a \
                 product value.",
            ),
            section(
                "failure_modes",
                "Typed outcomes",
                "Every refusal is a closed code with a stable key and number. None carries driver text \
                 and none is answered by another renderer. A refused call changes nothing and charges \
                 nothing.\n\n\
                 - No device at the start (event 3, the value is the reason): 1 `vulkan_loader_missing`, \
                 2 `vulkan_instance_refused`, 3 `api_below_baseline`, 4 `no_physical_device`, \
                 5 `software_device_refused`, 6 `layered_driver_refused`, 7 `no_suitable_device`, \
                 8 `required_device_missing`, 9 `device_creation_refused`, 10 `physical_device_lost`, \
                 11 `out_of_memory`, 12 `owner_already_open`, 13 `vk_error`, 14 `feature_missing`, \
                 15 `presentation_unsupported`. The shell program ends with `device_unavailable`, exit \
                 code 4, and `when=at_start`.\n\
                 - Admission denied (event 5): 1 `host_quota_unavailable` (no quota policy is \
                 configured: the owner fails closed and never assumes an unlimited default), \
                 2 `budget_exceeded` (the reservation does not fit what the quota has left), \
                 3 `device_lost`, 4 `device_unavailable`, 5 `admission_closed` (the owner is shutting \
                 down), 6 `claim_limit` (the ledger holds as many claims as the policy allows), \
                 7 `client_detached` (the host revoked this client). Through the client port also 8 (the \
                 caller canceled), 9 (module or client is not that of the handle) and 10 (another \
                 device). A denial never says what other clients hold. In the shell program a refused \
                 root window ends the run with `no_window`, exit code 5; a refused detached window \
                 closes alone.\n\
                 - Charge refused (event 7): 2 `reservation_exceeded` (more than the claim reserved at \
                 admission), 3 `not_charged` (a discharge larger than what is charged).\n\
                 - Staging or another owner resource refused (event 33): 2 the resource does not fit the \
                 reservation, 6 `over_driver_budget` (a new memory object would take a heap past the \
                 budget of the driver; it is never placed in another memory type instead), \
                 7 `out_of_device_memory`, 8 `out_of_host_memory`. An upload buffer that does not fit \
                 shows as event 7 reason 2, then event 33 reason 2: nothing was placed and nothing was \
                 submitted.\n\
                 - Work in flight: `in_flight_limit` (the claim already has as many unfinished \
                 submissions as its policy allows), `settle_in_flight` (event 9 reason 4: work under the \
                 claim may still run), `release_in_flight` (objects of a lease may still be in use).\n\
                 - Settlement refused (event 9): 1 `double_release`, 2 `late_release`, 3 `stale_claim`, \
                 4 `settle_in_flight`, 5 `retained_exceeds_reservation`, 6 `not_settled`, \
                 7 `already_settled`, 8 `settle_lease_outstanding`, 9 `retained_below_charged`, \
                 10 `outcome_contradicted`, 11 `settle_resources_outstanding`.\n\
                 - Memory that stays charged: a settlement that reports retained memory keeps those \
                 bytes charged until its own release. A claim that was dropped without a settlement \
                 (event 24) releases nothing. The owner closes it only after it observed the end of its \
                 work and no lease or reported memory is left (event 25); until then it stays charged, \
                 and is reported once as leaked (event 26) when that cannot be known.\n\
                 - Device loss: event 2 once per generation, ring code 13. A lost device completes \
                 nothing any more. Claims keep their charge.\n\
                 - Rebind refused. For the device (event 19): 1 `device_not_lost`, 2 `owner_closed`, \
                 3 `device_held`, 4 `device_not_quiescent`, 5 no successor device (the reason is one of \
                 the keys of event 3), 6 `rebind_in_progress`. For a claim (event 12): 1 `claim_not_lost`, \
                 2 `device_lost`, 3 `device_unavailable`, 4 `device_changed`, 5 `claim_not_open`, \
                 6 `claim_unknown`, 7 `rebind_in_flight`, 8 `rebind_lease_outstanding`, \
                 9 `rebind_memory_held`, 10 `rebind_resources_held`, 11 canceled through the client port.\n\
                 - No device after a loss: the shell program ends with `device_unavailable`, exit code \
                 4, `when=after_loss`, and the reason `device.repeated_loss` (three losses in a row with \
                 no presented frame in between) or the key of the refusal that did not pass.\n\
                 - Unsettled shutdown: `shutdown_unsettled`, exit code 8. The owner closed and still \
                 held claims, charged bytes, work in flight, leases or a device, or a window claim was \
                 let go unsettled, or a window was not destroyed. Event 14 gives the bytes still \
                 charged; event 20 the holders of a device that was kept (0: it did not confirm in time \
                 that its work has ended). The ring gets no shutdown marker and the watcher is not \
                 asked: `settled=false ring_marked=false watcher=not_asked`.",
            ),
            section(
                "recovery",
                "Recovery, per outcome",
                "- `startup.no_device_authority` (exit code 7): nothing on this machine repairs it. Use \
                 a test or example binary to exercise the owner. The product starts once the capability \
                 is registered and the issuer exists.\n\
                 - `device_unavailable` at the start (exit code 4): read `reason`, then fix the driver \
                 or the hardware and start again. \
                 `software_device_refused`, `layered_driver_refused` and `no_suitable_device` mean that \
                 the machine offers only a CPU renderer, a driver layered over Direct3D 12 or a device \
                 without a graphics queue: a hardware Vulkan driver is required and nothing else is \
                 tried. `owner_already_open`: the process has its owner already; use that one.\n\
                 - `host_quota_unavailable`: the host supplies its real policy (`set_policy`). A client \
                 cannot repair it and should not retry in a loop.\n\
                 - `budget_exceeded`, `claim_limit`: settle or release other claims, close a window, or \
                 ask for less. In a test binary the fifth window is refused because the test policy \
                 holds 4 claims.\n\
                 - `client_detached`: the host attaches the client anew (`attach_client`). The old handle \
                 is never admitted again.\n\
                 - `reservation_exceeded`, `over_driver_budget`: ask for a smaller resource, admit a \
                 larger claim or release resources first. Nothing was placed, so nothing needs cleaning \
                 up.\n\
                 - `in_flight_limit`, `settle_in_flight`, `release_in_flight`: observe the submissions, \
                 or wait for them with a bound, then try again. The owner decides when work has ended.\n\
                 - `settle_lease_outstanding`, `settle_resources_outstanding`: destroy the objects made \
                 from the lease, drop the lease, drop the owner resources, then settle again.\n\
                 - `retained_below_charged`, `outcome_contradicted`: discharge what was freed, and \
                 settle with the outcome that happened. `double_release` needs nothing: nothing was \
                 released twice.\n\
                 - Retained memory: free it, drop the lease, then call `release_retained`. A dropped \
                 claim that still holds a lease stays charged until that lease is returned.\n\
                 - Device loss in the shell program: the presenter recovers by itself. It releases the \
                 surface of every window, the owner replaces the device on the same adapter (the \
                 generation number goes up by one), every claim moves to it and every window draws \
                 again. Check `device_losses`, `device_rebinds`, `windows_rebound` and \
                 `windows_unrecovered` in the last line. Another host does the same by hand: \
                 `rebind_device`, every client drops its leases, then `rebind_claim` for each claim.\n\
                 - Rebind refused: `device_held` (too many lost devices are still held by clients; \
                 return one, then rebind again), `device_not_quiescent` (rebind again later), \
                 `rebind_memory_held`, `rebind_lease_outstanding`, `rebind_resources_held` (free and \
                 discharge the memory, drop the leases and resources, then rebind).\n\
                 - No device after a loss (exit code 4, `when=after_loss`): start the program again. \
                 When it repeats, the driver or the hardware is at fault; no other renderer is tried.\n\
                 - `shutdown_unsettled` (exit code 8): read events 14 and 20 and `windows_left` and \
                 `finish_refused` in the last line, and find the client that did not settle or did not \
                 return its lease. The watcher records this end as unexpected; that record is correct.",
            ),
            section(
                "safety",
                "Safety constraints",
                "- Vulkan only. The owner takes a discrete, integrated or virtual GPU with a graphics \
                 queue. It refuses CPU devices and drivers layered over Direct3D 12. No CPU, Direct3D \
                 or OpenGL path counts as Vulkan and none is tried: the unavailable line says \
                 `fallback_renderer=none`.\n\
                 - Nothing is refunded without a settlement. A device loss, a new generation, a policy \
                 change, a revoked client or a dropped claim refund nothing.\n\
                 - Cancellation never frees before settlement. Canceled work is settled like any other \
                 work (outcome `canceled`), and a settlement is refused with `settle_in_flight` while \
                 work may still run.\n\
                 - Each reservation is released exactly once. A second settlement is refused with \
                 `double_release`. A dropped claim is reclaimed once, by the owner, after it observed \
                 the end of its work.\n\
                 - A settled outcome never contradicts what the owner observed \
                 (`outcome_contradicted`).\n\
                 - No device is destroyed under a client. A device that clients hold is kept and \
                 destroyed with its last holder. At most 2 lost devices are set aside.\n\
                 - Every wait of the owner is bounded, by 5 seconds at most.\n\
                 - Diagnostics hold no content: no text, path or adapter name reaches the ring.\n\
                 - The windows of test and example binaries are quiet: they do not take the foreground \
                 or the keyboard. `quiet_broken` in the last line counts activations from outside and \
                 has to be 0.\n\
                 - Test authority authorizes nothing: `product=false device_authority=none`.",
            ),
            section(
                "hooks",
                "HBR-INT-009 diagnostic posture",
                "- Tier 1 Flight Recorder / EventLedger: DEFERRED-with-reason. Nothing of the GPU owner \
                 or the shell program is written to the Flight Recorder or the EventLedger: neither \
                 crate has a backend session or a ledger writer, and an owner event is a mechanical \
                 observation that proves no committed operation. Do not look for GPU rows there. \
                 Neither the product's device authority nor the quota of the installation exists yet, \
                 so there are no receipts of them either.\n\
                 - Tier 2 internal_diagnostics: WIRED in the shell program. Events 1 to 37 and rows 0, \
                 240, 241 and 242 reach its typed recorder, and the rows named above reach the version \
                 2 ring when the run has one. Limits: the recorder is read inside the process only, and \
                 the product binary records nothing because it refuses before it opens the device.\n\
                 - Tier 3 Palmistry: WIRED for a run with a ring and a confirmed watcher: the watcher \
                 reads the GPU rows from the same ring (a device loss as code 13) and keeps its last 64 \
                 events. It watches from the first heartbeat on, so the opening of the device before \
                 the loop starts is not watched. DEFERRED-with-reason: that a watcher survives a real \
                 freeze or crash of the Handshake application with these records, and the acknowledged \
                 clean shutdown of the product binary. Both need the product to start and belong to the \
                 joint runtime acceptance (MT-202).",
            ),
            section(
                "purpose",
                "Limits: what this page does not cover",
                "- Test authority only. Every run that opens a device today is a test or example binary \
                 and its receipt line says so.\n\
                 - The test quota (4 claims, 1 GiB) is the test policy of the shell program and not a \
                 product value. The quota of the installation, kept across processes and restarts, is \
                 not built: the ledger of the owner accounts for one process.\n\
                 - Issued product authority is not built: the product binary exits with code 7.\n\
                 - No application pane. The shell program shows a cleared frame in a quiet window \
                 unless its host installed a drawing provider for that window, which only test \
                 binaries do today; it holds no widget, pane or layout of its own. The application \
                 people work in today is the egui host (crate `handshake-native`), which does not \
                 draw through this owner.\n\
                 - Survival of a crash or freeze is not shown here; see the posture above.\n\n\
                 For steering a native window and for the heartbeat see [[core-workflows]]. For the \
                 Palmistry watcher of the egui host see [[model-lane-diagnostics]].",
            ),
        ],
        anchors: vec![
            page_link("core-workflows"),
            page_link("model-lane-diagnostics"),
            page_link("failure-modes-and-recovery"),
            spec_anchor("15"),
            spec_anchor("10.15.8"),
        ],
    }
}

fn surface_page(
    slug: &str,
    title: &str,
    group: SurfaceGroup,
    intro_md: &str,
    extra_sections: Vec<NewManualSection>,
    mut extra_anchors: Vec<NewManualAnchor>,
    spec_anchors: Vec<String>,
) -> NewUserManualPage {
    let mut sections = vec![
        section("purpose", "What this surface is", intro_md),
        section_with_json(
            "navigation",
            "Routes",
            &group_routes_md(group),
            json!({
                "routes": wp009_surface_registry()
                    .iter()
                    .filter(|s| s.group == group)
                    .map(|s| json!({
                        "surface_id": s.surface_id,
                        "method": s.method,
                        "route": s.route,
                        "summary": s.summary,
                    }))
                    .collect::<Vec<_>>()
            }),
        ),
    ];
    sections.extend(extra_sections);
    let mut anchors = group_route_anchors(group);
    anchors.append(&mut extra_anchors);
    NewUserManualPage {
        slug: slug.into(),
        title: title.into(),
        page_kind: "surface_guide",
        audience: "model_and_operator",
        spec_anchors,
        sections,
        anchors,
    }
}

fn page_knowledge_index_surface() -> NewUserManualPage {
    surface_page(
        "knowledge-index-surface",
        "Project Knowledge Index — Ingestion And Code Navigation",
        SurfaceGroup::KnowledgeIngestion,
        "The Project Knowledge Index turns configured project roots into typed embedded SurrealDB \
         knowledge: sources with content hashes, extraction receipts, entities, edges, evidence \
         spans, and code symbols. Ingestion routes manage roots/runs/repairs; the code-navigation \
         routes (listed below with the ingestion routes) answer symbol questions WITHOUT an \
         external LSP server.",
        vec![
            section_with_json(
                "navigation",
                "Import a selection from Chrome",
                "Sign in to Desktop and open the project. Choose **Browser import** and verify \
                 the project, account and Space. **Allow import and pair** sets up the private \
                 Browser selections root. Copy the code into the Handshake Portal Chrome companion \
                 within five minutes. Keep it private. Select one non-editable block of text \
                 (up to 2,000 characters, 16 KiB for the whole file), omit images and frames, \
                 choose Desktop, and review the selection, note, source and destination before sending. \
                 Desktop stores the unmodified JSON, text evidence, content hash and receipt. \
                 **Check this import** and match its receipt ID with Chrome before opening the selection. \
                 After a restart **Check latest receipt** may show another import. Match IDs first. \
                 If the connection drops, pair again and check the save in Chrome before retrying. \
                 Revoke the code to prevent another transfer. A saved selection survives revocation. \
                 If pairing fails, check your signed-in project and read and import permissions. \
                 Models must never approve transfers, read pairing credentials or execute imported content.",
                json!({"feature_id":"FEAT-BROWSER-COMPANION-IMPORT","schema":"handshake.capture.v1",
                    "navigation":["companion.open","companion.pair","companion.copy","companion.check","companion.resource"]}),
            ),
            section_with_json(
                "navigation",
                "Code navigation routes",
                &group_routes_md(SurfaceGroup::CodeNavigation),
                json!({
                    "routes": wp009_surface_registry()
                        .iter()
                        .filter(|s| s.group == SurfaceGroup::CodeNavigation)
                        .map(|s| json!({
                            "surface_id": s.surface_id,
                            "method": s.method,
                            "route": s.route,
                            "summary": s.summary,
                        }))
                        .collect::<Vec<_>>()
                }),
            ),
            section(
                "inputs_outputs",
                "Inputs and outputs",
                "All routes require the identity headers (400 `bad_request` otherwise) and \
                 return JSON. Code-nav reads append a `KNOWLEDGE_RETRIEVAL_TRACE_RECORDED` \
                 receipt and return its event id, so who-navigated-to-what is auditable. Symbol \
                 answers carry a staleness verdict: `fresh`, `marked_stale` (the indexed file \
                 changed or parse partially failed), or a fail-closed non-fresh state when the \
                 staleness lookup itself fails — stale data is FLAGGED, never silent. Parse \
                 status vocabulary: `parsed` | `partial` | `failed`.",
            ),
            section(
                "failure_modes",
                "Failure modes",
                "- 400 `bad_request` — missing identity headers or malformed params.\n\
                 - 404 `not_found` — unknown root/source/symbol/repair id.\n\
                 - 409 `conflict` / `policy_denied` — ingestion policy (allowlist/secret) \
                 refused the operation.\n\
                 - `io_error` — source unreadable at extraction time (queues a repair, never a \
                 silent skip).\n\
                 - 500 `internal_error` / `storage_error` — embedded SurrealDB unavailable: fail-closed, \
                 no data is served (see [[embedded-store-recovery]]).",
            ),
            section(
                "recovery",
                "Recovery",
                "Work the repair queue: `GET /knowledge/ingestion/repairs` then \
                 `POST /knowledge/ingestion/repairs/:repair_id/retry`. Re-run indexing with \
                 `POST /knowledge/ingestion/runs` (idempotent on stable relationship ids — \
                 re-indexing the same content does not duplicate edges). A run replaces the stored text \
                 pieces of a source by the new ones, all or none; a run that yields none keeps the old \
                 ones. The pieces of code files are only added and never deleted. Stale symbols heal on \
                 the next successful index run of the owning file.",
            ),
        ],
        {
            // The page documents BOTH groups: ingestion routes come from the
            // surface_page group; the code-navigation anchors are added here
            // so the MT-195 gate sees full coverage (this is also the MT-112
            // closure: /knowledge/code/* is manual-registered).
            let mut extra = group_route_anchors(SurfaceGroup::CodeNavigation);
            extra.push(page_link("embedded-store-recovery"));
            extra.push(page_link("repair-queues-and-staleness"));
            extra
        },
        vec!["2.3.13.11".into(), "10.20".into()],
    )
}

fn page_notes_loom_surface() -> NewUserManualPage {
    surface_page(
        "notes-loom-surface",
        "Notes (Loom) — Blocks, Links, Graphs, Folders, Tags, Wiki",
        SurfaceGroup::NotesLoom,
        "Notes is the operator-facing name of the Loom engine (DEC-001: 'Loom' stays the \
         engine/spec term). It is the Obsidian-class knowledge surface: LoomBlocks are the \
         atoms; typed LoomEdges link them; backlinks (with context), unlinked mentions, \
         breadcrumbs, tag hubs, folders with color labels, pinned grids, saved views, \
         local/global graphs, bounded traversal, markdown-vault import, media assets, and \
         compiled project-wiki projections sit on top. Every block resolves to a \
         ProjectKnowledgeIndex entity with an EventLedger receipt (the `/knowledge` bridge \
         route) — Loom is not a parallel store.",
        vec![
            section(
                "inputs_outputs",
                "Inputs and outputs",
                "Workspace-scoped JSON routes (`/workspaces/:workspace_id/...`). Create a \
                 workspace first (`POST /workspaces` {name}). Reads do not require identity \
                 headers on this surface. Errors are typed: `HSK-400-LOOM-VALIDATION` (bad \
                 payload), `workspace_not_found` / block-level `not_found` codes (404), \
                 `HSK-403-SILENT-EDIT` (a write the storage guard refuses), `HSK-500-LOOM` \
                 (internal). Graph traversal depth is capped at 8 (default 3). \
                 Graph-search block hits include `hsk.loom_retrieval_bias@1` metadata \
                 so models can see pin, tag, favorite, and backlink ranking influence.",
            ),
            section(
                "workflows",
                "Block Collection Views — table, Kanban, and calendar",
                "Open the mounted Block Collections pane with `menu.view.open-block-collections` \
                 / command `view.block-collections`, or open a Loom search result whose \
                 `block.content_type` is `view_def`. Create with `bcv.new-view`, set \
                 `bcv.new-view.title`, choose `bcv.new-view.kind.table`, \
                 `bcv.new-view.kind.kanban`, or `bcv.new-view.kind.calendar`, then activate \
                 `bcv.new-view.confirm` (cancel: `bcv.new-view.cancel`). The client sends one \
                 stable block id to `POST /workspaces/:workspace_id/loom/views/definitions` \
                 and retains that id across Retry, so response loss cannot create a second view. \
                 embedded SurrealDB inserts the final `view_def` block, search projection, knowledge \
                 bridge, EventLedger mutation receipt, and exact Flight Recorder outbox event in \
                 one transaction; same-id/same-definition retries converge, while a changed \
                 payload for that id returns 409.\n\
                 Table controls `bcv.table.sort.*` persist the typed sort with \
                 `PATCH .../loom/views/definitions/:block_id`, then the host re-queries \
                 `POST .../loom/views/definitions/:block_id/results`; rows are \
                 `bcv.table.row.*` and are never client-side re-sorted. Kanban lanes/cards are \
                 `bcv.kanban.lane.*` / `bcv.kanban.card.*`; a move writes real tag add/remove \
                 mutations, then performs the same authoritative results re-query instead of \
                 locally moving a card. A one-tag move (one tag added, one removed) is one \
                 embedded SurrealDB transaction with an EventLedger receipt per tag edge and one \
                 count recompute per affected block; a tag-only change does not rewrite the \
                 card's search projection, because tag search reads the live tag edges. \
                 Calendar inputs `bcv.calendar.date-from` and \
                 `bcv.calendar.date-to` accept `YYYY-MM-DD`; `bcv.calendar.apply-range` persists \
                 the definition and re-queries. Switch persisted kinds with \
                 `bcv.kind.table`, `bcv.kind.kanban`, and `bcv.kind.calendar`.\n\
                 Empty states are explicit: `No blocks match this view.`, `No Kanban lanes.`, \
                 and `No blocks in this date range.` A load or mutation failure stays visible as \
                 `View error: ...` at `bcv.status`; `bcv.retry` replays a retained create intent \
                 with the same id or reloads the same saved view with one bounded definition fetch \
                 and one bounded results query. Workspace/generation guards reject stale \
                 deliveries.\n\
                 Diagnostic posture: Tier 1 Flight Recorder is WIRED for create/update through \
                 the transactional embedded SurrealDB outbox and restart reconciler; query events are \
                 observational. Tier 2 internal_diagnostics is WIRED at the shared host/watchdog \
                 but has no collection-specific counter. Tier 3 Palmistry is WIRED at the shared \
                 out-of-process freeze/crash boundary; it has no collection-specific child. \
                 Canonical verification uses a fresh run id with \
                 `tests/run_mt027_argus_proof.ps1 -RunId <mt027-run-id>` and stores source-bound \
                 evidence only under the allocated external Handshake_Artifacts MT-027 root.",
            ),
            section(
                "workflows",
                "Load and diagnose a large tag hub",
                "Open the Tags panel and select a tag, or call `GET \
                 /workspaces/:workspace_id/loom/tags/:tag_block_id`. The target must be a \
                 `tag_hub` block. One response returns the complete tag block, direct \
                 `sub_tags`, direct `tagged_blocks`, and `backlink_count` across every incoming \
                 edge type. Duplicate semantic tag edges remain legal: member rows are \
                 de-duplicated while `backlink_count` counts physical incoming edges. The \
                 MT-136's `mt136_database_surface_proof_a` exercises the real embedded-Surreal \
                 tag-hub read path, including de-duplication and non-tag rejection. There is not yet \
                 a migrated 5,001-block/5,000-edge load proof or a Surreal-native replacement for \
                 the former legacy server database `EXPLAIN (ANALYZE, BUFFERS)` evidence, so the historical \
                 2,000 ms large-hub budget is pending revalidation and must not be claimed from the \
                 functional proof. Use the structured stage timings below for current diagnosis.\n\
                 Recovery: a non-tag target fails closed as `HSK-400-LOOM-VALIDATION`; an \
                 unavailable backend, request timeout, or partial response remains a typed \
                 request failure and must be retried after `/health` reports both service and \
                 database healthy. MT-045 proof failures retain the owned backend listen \
                 report, stdout/stderr, process exit state, health snapshot, and reqwest error \
                 chain under the external `Handshake_Artifacts/wp-kernel-012/mt-045` root.\n\
                 Diagnostic posture (HBR-INT-009): the backend emits structured \
                 `loom_tag_hub_stage_timing` tracing events for tag-block lookup, incoming-edge \
                 query, workspace lookup, LoomBlock mapping, sub-tag/tag assembly, backlink count, JSON \
                 serialization, and response construction; events contain only mechanical durations, \
                 row counts, edge type, and response bytes. Tier 1 Flight Recorder remains WIRED \
                 for Loom mutations but these read-stage timings use structured backend logs. \
                 Tier 2 internal_diagnostics and Tier 3 Palmistry remain WIRED at the shared \
                 host/process boundary; neither changes tag-hub response authority.",
            ),
            section(
                "failure_modes",
                "Failure modes",
                "- 404 `workspace_not_found` — the :workspace_id does not exist.\n\
                 - 400 `HSK-400-LOOM-VALIDATION` — malformed block/edge/folder payloads.\n\
                 - 403 `HSK-403-SILENT-EDIT` — silent-edit guard refused an unattributed write.\n\
                 - Stale wiki projections — wiki pages are projections; check \
                 `GET .../loom/wiki/:projection_id/stale` and regenerate.\n\
                 - Unresolvable embeds/assets render typed error states, never blank nodes \
                 (spec 7.1.1.9).",
            ),
            section(
                "recovery",
                "Recovery",
                "Regenerate stale wiki projections (`POST .../wiki/:projection_id/regenerate`). \
                 Recompute derived metrics per block or workspace-wide \
                 (`POST .../loom/metrics/recompute`). Re-run unlinked-mention scans after bulk \
                 imports. Deleted blocks cascade their bridge rows; knowledge entities are \
                 retired, not hard-deleted, so detection history survives.",
            ),
            section(
                "safety",
                "Durable folder/edge/block mutation receipts and diagnostic posture",
                "Folder-tree mutations (`POST/PATCH/DELETE .../loom/folders...` and folder \
                 membership `PUT/DELETE .../loom/folders/:folder_id/blocks/:block_id`), EVERY \
                 edge mutation (`POST/DELETE .../loom/edges` for tag, mention and every other \
                 `edge_type`; MT-150), and block bookmark/metadata mutations (favorite, pinned, \
                 title, journal_date via `PATCH .../loom/blocks/:block_id`; pin order and unpin \
                 via the pin routes) each append a durable EventLedger receipt in the SAME \
                 embedded SurrealDB transaction as the domain write, the derived \
                 mention/tag/backlink count recomputes on both edge endpoints, and the block \
                 search-index refresh. Event families: `KNOWLEDGE_LOOM_FOLDER_MUTATED` \
                 (aggregate_type=`loom_folder`, aggregate_id=folder_id, payload.operation \
                 create|update|delete|add_member|remove_member), `KNOWLEDGE_LOOM_TAG_MUTATED` \
                 (aggregate_type=`loom_edge`, aggregate_id=edge_id, payload.operation \
                 create|delete, payload.edge_type tag|mention|...), and \
                 `KNOWLEDGE_LOOM_BLOCK_MUTATED` (aggregate_type=`loom_block`, \
                 aggregate_id=block_id, payload.operation update|pin_order_set|pin_order_clear| \
                 pin_removed, payload.fields_changed). The receipt id is stored on \
                 `loom_folders.event_ledger_event_id`, `loom_folder_members.event_ledger_event_id`, \
                 `loom_edges.event_ledger_event_id` (also returned as `LoomEdge.event_ledger_event_id`; \
                 NONE only on backlink edges projected by the rich-document bridge) and \
                 `loom_blocks.event_ledger_event_id`, each a foreign key to `kernel_event_ledger`, \
                 so a committed mutation can never lack durable evidence and a failed receipt \
                 append rolls the whole mutation back — no partial folder/edge/block row, count \
                 or search-index change survives a restart. A delete receipt stays readable in \
                 the ledger under its aggregate_id after the row is gone. Receipt idempotency \
                 keys are deterministic (`KEI-loom:<aggregate>:<workspace>:<id>:<operation>: \
                 <edit_event_id>:<actor_kind>:<actor_id>`): an exact retry of one request reuses \
                 the original receipt and re-reads the committed state; the same request identity \
                 with different content fails closed with `HSK-LOOM-RECEIPT-DIVERGENT` \
                 (typed `loom_mutation_receipt_divergent` conflict) and rolls back; a second \
                 request reusing a committed edge id fails with `loom_edge_exists`; a block \
                 update that changes nothing is a no-op and emits no receipt. Recovery: replay \
                 the aggregate's receipts on `GET .../events` (filter by aggregate_type / \
                 aggregate_id) — the payload carries the post-mutation field values.\n\
                 - Diagnostic posture (HBR-INT-009): Tier 1 Flight Recorder = WIRED (folder \
                 mutations emit `loom_folder_mutated`; tag-edge mutations emit \
                 `loom_edge_created`/`loom_edge_deleted`; these best-effort recorder mirrors are \
                 secondary to the durable atomic EventLedger receipt above). Tier 2 \
                 internal_diagnostics = WIRED for the hosting surface, DEFERRED for panel-specific \
                 counters: the native diag_ring event ring, frame-timing sampler, panic hook, and \
                 operation watchdog observe the editor surface that hosts the folder-tree and \
                 tags/tag-hub panels, but a dedicated folder/tag mutation-latency or fetch-failure \
                 counter is not yet emitted to diag_ring (that finer-grained panel telemetry is \
                 DEFERRED with follow-up, not silently skipped). Tier 3 Palmistry = WIRED (the \
                 external out-of-process watcher survives GUI freezes/crashes while these panels \
                 are open).",
            ),
        ],
        vec![page_link("quickstart-loom")],
        vec!["2.2.1.14".into(), "7.1.1.9".into(), "10.12".into()],
    )
}

fn page_rich_documents_surface() -> NewUserManualPage {
    surface_page(
        "rich-documents-surface",
        "Rich Documents — Authority, History, Projections, Embeds",
        SurfaceGroup::RichDocuments,
        "RichDocuments are versioned Tiptap/ProseMirror JSON authority rows in embedded SurrealDB with \
         EventLedger receipts on every save (`KNOWLEDGE_RICH_DOCUMENT_SAVED`). The editor (and \
         embedded Monaco code nodes) renders the typed block tree; saves are optimistic \
         (expected_version) so concurrent writers get a 409 instead of clobbering each other. \
         HTML is the primary export projection (spec 7.1.1.10); markdown export is deliberately \
         lossy.",
        vec![
            section(
                "inputs_outputs",
                "Inputs and outputs",
                "All routes REQUIRE identity headers (400 otherwise). Writes additionally pass \
                 the actor-kind permission boundary — see [[permissions-and-safety]] \
                 (`cloud_model` and `unauthenticated` cannot write). Key bodies:\n\n\
                 - create: `{workspace_id, title, content_json?}`\n\
                 - save: `{expected_version, content_json}` -> 409 `conflict` on stale version\n\
                 - save receipts include `reference_targets` extracted from the exact promoted block tree\n\
                 - EventLedger correlation: `GET /kernel/events/aggregates/knowledge_rich_document/:aggregate_id` \
                 (the aggregate id is the rich document id)\n\
                 - import: `{workspace_id, title, format: markdown|plain_text|html, content}`\n\
                 - history: `?limit=&offset=` (paginated, newest first)\n\
                 - projection: `?format=markdown|html|plain_text|wiki_loom|context_bundle`",
            ),
            section(
                "failure_modes",
                "Failure modes",
                "- 403 `HSK-403-PROTECTED-RESOURCE` — no account session, or no grant on the \
                 document or workspace; answered before the identity headers are checked.\n\
                 - 400 `bad_request` — missing identity headers, unknown actor-kind token, \
                 malformed content_json, or an embed violating the embed-target law (empty / \
                 absolute path / non-http url / scheme-bearing id).\n\
                 - 403 `forbidden` — permission denial with stable reason \
                 (`cloud_model_write_denied`, `validator_write_denied`, \
                 `unauthenticated_write_denied`).\n\
                 - 404 `not_found` — unknown document/revision/embed.\n\
                 - 409 `conflict` — expected_version does not match the stored doc_version.\n\
                 - `receipt_build_failed` / 500 `internal_error` — receipt or storage failure: \
                 the write does not happen without its receipt (fail-closed).\n\n\
                 `DELETE /knowledge/documents/:document_id` needs Delete + `fs.write` on the document, and \
                 `memory.propose` on its index entry when it is indexed. With the document go its folder \
                 entries, its origin (for example a Stage card), its Canvas placements and its edges, all \
                 or nothing. It answers the constant 403 and changes nothing when the account may not write \
                 the block at the other end of an edge, a board that shows the document or a document that \
                 links to it, when it may not write the document itself although that has edges or links, and when an old edge leads to a saved view. The answer does not name the \
                 cause. A document that is linked to an Atelier intake item cannot be deleted.",
            ),
            section(
                "recovery",
                "Recovery",
                "409 conflict: reload (`GET /knowledge/documents/:document_id`), merge, re-save with the \
                 fresh version. Broken embeds: list the typed queue \
                 (`GET .../embeds/broken`) and apply a repair action \
                 (`relink` | `reresolve` | `remove`) via `POST /knowledge/documents/embeds/:embed_id/repair`. \
                 Backlink drift after bulk edits: `POST .../backlinks` rebuilds the rows. \
                 Historical content is never lost — every revision is loadable via \
                 `GET .../history/:doc_version`. To audit a save, take its \
                 `save_receipt_event_id`, read the document aggregate through \
                 `GET /kernel/events/aggregates/knowledge_rich_document/:aggregate_id`, and match the exact \
                 `event_id`; an empty list means that aggregate has no ledger events.\n\n\
                 WP-KERNEL-012 MT-120 — save receipt OWNERSHIP. Every document route requires the \
                 account session. A missing, invalid or stale session answers the constant 403 \
                 `HSK-403-PROTECTED-RESOURCE` before the identity headers are checked and NEVER falls back to \
                 the header identity, because a silent downgrade would restore a forgeable path. The \
                 server stamps the session's principal into the receipt payload as \
                 `minted_by_principal`. A client may not put a `handshake-native:` value in \
                 `x-hsk-actor-id` unless it equals that principal — otherwise the same constant 403, \
                 on every document route.\n\n\
                 Attribution stays separate from ownership: the client-declared `x-hsk-actor-id` is \
                 kept in the payload as `declared_actor_id`, so two agents saving in one process remain \
                 distinguishable. The receipt's ledger actor and session come from the account session; \
                 `kernel_task_run_id` and `correlation_id` come from the request headers.\n\n\
                 Why a save's `document_saved` event may be rejected with 400 `HSK-400-INVALID-EVENT`: the \
                 receipt was minted by a DIFFERENT principal than the one now claiming it, or the event \
                 does not repeat the receipt's own workspace, content hash, `kernel_task_run_id`, \
                 `session_run_id` and `correlation_id`. Recovery is to re-save \
                 under the current session rather than to re-issue the event.",
            ),
            section(
                "safety",
                "Native media-embed NodeViews — states and diagnostic posture (HBR-INT-009)",
                "The native editor renders the four CKC media embeds (image, slideshow, album, \
                 video) as interactive egui NodeViews dispatched from the `hsLink` atom by \
                 `refKind`. Every state is observable and typed, never blank and never a panic: \
                 `Resolving` shows a spinner (`author_id=embed-loading-{asset_id}`); a decoded \
                 image renders at its intrinsic aspect ratio (`author_id=embed-image-{asset_id}`, \
                 clickable to a full-size modal `embed-image-modal-{asset_id}`); slideshow/album \
                 expose prev/next/cell controls; and ANY failure — empty ref, absolute path, `..` \
                 traversal, disallowed scheme, missing asset, or an undecodable body — degrades to \
                 a VISIBLE typed error chip (`author_id=embed-error-{asset_id}`). Reference \
                 validation is fail-closed and runs BEFORE any HTTP call. Image bytes are decoded \
                 off the UI thread (tokio `spawn_blocking`) and only the RGBA bytes cross back to \
                 the egui thread for texture upload, so a large or corrupt asset can never freeze \
                 the frame loop.\n\
                 - Tier 1 Flight Recorder = WIRED at the backend embed-authority boundary: the \
                 rich-document save receipt (`KNOWLEDGE_RICH_DOCUMENT_SAVED`) records the exact \
                 `reference_targets` (embed ids), and the broken-embed queue \
                 (`GET .../embeds/broken`) plus the repair route persist embed-repair authority. \
                 The native render issues only read GETs (asset metadata/content/thumbnail); a \
                 client render is not a durable state change and emits no separate business event.\n\
                 - Tier 2 internal_diagnostics = WIRED for the hosting surface, DEFERRED for \
                 embed-specific counters: the native diag_ring event ring, frame-timing sampler, \
                 panic hook, and operation watchdog observe the editor surface that hosts the \
                 embed widgets (off-thread decode keeps the UI-thread frame budget). A dedicated \
                 embed decode-latency / decode-failure counter is not yet emitted to diag_ring — \
                 that finer-grained embed telemetry is DEFERRED with follow-up (no silent skip).\n\
                 - Tier 3 Palmistry = WIRED: the external out-of-process watcher survives GUI \
                 freezes/crashes while embed-bearing documents are open. Because decode is \
                 off-thread and every failure degrades to a typed error chip, a corrupt or missing \
                 asset cannot crash or hang the shell.",
            ),
        ],
        vec![
            route_anchor(
                "GET",
                "/kernel/events/aggregates/:aggregate_type/:aggregate_id",
            ),
            page_link("permissions-and-safety"),
            page_link("quickstart-editor"),
        ],
        vec!["2.3.13.11".into(), "7.1.1.8".into(), "7.1.1.10".into()],
    )
}

fn page_retrieval_surface() -> NewUserManualPage {
    surface_page(
        "retrieval-and-context-bundles-surface",
        "Retrieval — Context Bundles, Staleness, Repair",
        SurfaceGroup::Retrieval,
        "Retrieval compiles BOUNDED, CITED context bundles through an executed plan -> rank -> \
         budget -> snippet pipeline. Every build persists the kernel ContextBundle (id \
         `CTX-<hash>`), per-item decisions (`included` / `excluded_budget` / \
         `excluded_relevance` / `excluded_redacted`), and a replayable RetrievalTrace bound to \
         the bundle. Bundles can cite sources, spans, claims, passages, entities — including \
         UserManual pages (cited as `usermanual:<slug>@<version>` through the page's knowledge \
         entity).",
        vec![
            section(
                "inputs_outputs",
                "Inputs and outputs",
                "Identity headers required. `GET /knowledge/retrieval/bundles/:bundle_id` returns \
                 the bundle + items with citations and token accounting; `/export` returns the \
                 `ai_ready_evidence_export@1` manifest; `/staleness` returns per-item verdicts \
                 (`ok`, missing-evidence reasons like a span/source/claim that no longer exists, \
                 `source_stale` when the cited source changed since indexing) and a bundle-level \
                 `stale` flag; `POST .../repair` recompiles against current sources and returns \
                 the new bundle id.",
            ),
            section(
                "failure_modes",
                "Failure modes",
                "- 400 `bad_request` — missing identity headers.\n\
                 - 404 `not_found` — unknown bundle id.\n\
                 - Stale bundles — never consume a bundle without checking `/staleness` when \
                 freshness matters; the projection format served to a model (md/HTML/JSON) is \
                 recorded in the RetrievalTrace.\n\
                 - `receipt_build_failed` / 500 `internal_error` — fail-closed storage paths.",
            ),
            section(
                "recovery",
                "Recovery",
                "`POST /knowledge/retrieval/bundles/:bundle_id/repair` recompiles a stale bundle \
                 (old bundle stays for audit; the response names the replacement). If cited \
                 sources vanished, re-run ingestion first ([[knowledge-index-surface]]).",
            ),
        ],
        vec![
            page_link("knowledge-index-surface"),
            page_link("quickstart-retrieval"),
        ],
        vec!["2.3.13.11".into()],
    )
}

fn page_memory_surface() -> NewUserManualPage {
    surface_page(
        "memory-and-claims-surface",
        "Memory — Claims, Facts, Conflicts, Neighborhood",
        SurfaceGroup::MemoryClaims,
        "The native memory system stores typed claims with a lifecycle \
         (`probationary` -> `stable` / `rejected` / `superseded` / `conflicted`), evidence \
         spans, facts, and bridge edges. Contradictions are DETECTED and surfaced as conflict \
         rows — never silently overwritten.",
        vec![
            section(
                "failure_modes",
                "Failure modes",
                "- 400 `bad_request` — missing identity headers.\n\
                 - 404 `not_found` — unknown claim/fact/entity id.\n\
                 - Conflicted claims — a claim in `conflicted` state needs resolution before it \
                 ranks normally in retrieval.",
            ),
            section(
                "recovery",
                "Recovery",
                "List open conflicts (`GET /knowledge/memory/conflicts`), inspect both claims and \
                 their evidence spans, and resolve through the conflict-resolution flow (the \
                 resolution leaves a receipt). The visual-debug projection \
                 (`GET /knowledge/memory/visual-debug`) exposes the same state with stable \
                 selectors for no-context inspection.",
            ),
        ],
        vec![],
        vec!["2.3.13.11".into()],
    )
}

/// The request of the CRDT page: the first update of a new draft, one paragraph with the text "Hi". A test runs the
/// check of the push route on it.
fn crdt_push_example() -> serde_json::Value {
    json!({
        "envelope": {
            "schema_id": YJS_UPDATE_ENVELOPE_SCHEMA_ID,
            "encoding": YJS_UPDATE_ENCODING_V1,
            "workspace_id": "0199a1b2-c3d4-7e5f-8a6b-7c8d9e0f1a2b",
            "document_id": "KRD-0199a1b2c3d47e5f8a6b7c8d9e0f1a2c",
            "crdt_document_id": "KCRDT-0199a1b2c3d47e5f8a6b7c8d9e0f1a2c",
            "update_id": "example-update-1",
            "actor_id": "local_model:example-writer",
            "site_id": "site-afc6507f5c71a220",
            "session_id": "example-session",
            "trace_id": "example-trace",
            "document_schema_id": RICH_DOCUMENT_SCHEMA_ID,
            "update_b64": "AQP/oJn+CgAHAQdkZWZhdWx0AwlwYXJhZ3JhcGgHAP+gmf4KAAYEAP+gmf4KAQJIaQA=",
            "update_sha256": "dabd9085284c02a4b33a1c5dbb7b983e70d0506251d1b880dd41866337898c3c",
            "state_vector_before": KNOWLEDGE_STATE_VECTOR_PREFIX_V1,
            "state_vector_after": format!("{KNOWLEDGE_STATE_VECTOR_PREFIX_V1}site-afc6507f5c71a220=1"),
        }
    })
}

/// The fixed values come from the constants of the code, so the text cannot differ from them.
fn crdt_push_section() -> NewManualSection {
    let example = crdt_push_example();
    let body = format!(
        "Steps, here with Yjs in JavaScript:\n\
         1. Pull with `since_update_seq=0`. Apply the bytes of every entry of `result.updates` in the given \
         order with `Y.applyUpdate(doc, bytes)`. Keep `result.head_state_vector`.\n\
         2. Derive `site_id` and the client id (see below).\n\
         3. Set `doc.clientID` to the client id before the first edit and again after every applied \
         update. Yjs takes a new random id when a client applies its own earlier updates. Edits under \
         another id are refused and cannot be renamed.\n\
         4. Call `before = Y.encodeStateVector(doc)`, edit, then `update = Y.encodeStateAsUpdate(doc, before)`. \
         The Handshake editor keeps its text in `doc.getXmlFragment(\"default\")`.\n\
         5. Push. After `stored`, the returned `head_state_vector` is the `state_vector_before` of the next push. \
         After `stale_base`, pull and apply the newer updates and send the same update again with a new `update_id` \
         and new state vectors. If no answer arrives, send the unchanged request again.\n\n\
         Fields of `envelope`, all required:\n\
         - `schema_id`: always `{envelope_schema}`.\n\
         - `encoding`: always `{encoding}`, the format of `Y.encodeStateAsUpdate`, not of the V2 functions.\n\
         - `document_schema_id`: `{document_schema}`. The pull asks for it as well.\n\
         - `workspace_id`, `document_id`: the workspace and the RichDocument (`KRD-...`).\n\
         - `crdt_document_id`: the `crdt_document_id` of the document. If it has none, `KCRDT-` and the part of \
         `document_id` after `KRD-`. A document save accepts no other.\n\
         - `update_id`: an id of your choice, new for each update.\n\
         - `actor_id`: `kind:name`. The kind is one of {kinds}. The name has up to {name_len} characters out of \
         letters, digits, `.`, `_` and `-`.\n\
         - `site_id`: `site-` and the first 16 hex digits (lower case) of the SHA-256 of \
         `{derivation}|<workspace_id>|<crdt_document_id>|<actor_id>`. The client id is the number that the first 8 of these \
         digits give, read as hexadecimal.\n\
         - `session_id`, `trace_id`: your ids for this session and this call, not empty.\n\
         - `update_b64`: the update in standard Base64 with padding.\n\
         - `update_sha256`: the SHA-256 of the update bytes (not of the Base64 text), in lower-case hex.\n\
         - `state_vector_before`: the current `head_state_vector`. This is a text of Handshake, not the \
         result of `Y.encodeStateVector`. A new draft has `{prefix}`, others for example \
         `{prefix}site-a=3;site-b=1`, with the sites in alphabetical order.\n\
         - `state_vector_after`: the same text with your own site exactly one higher, or added with `=1` if it is new, \
         however many edits the update holds.\n\n\
         A complete request for a new draft. Its paragraph `Hi` was written with the client id {client_id}, \
         from the digits `{client_digits}`:\n\n\
         ```json\n{request}\n```",
        envelope_schema = YJS_UPDATE_ENVELOPE_SCHEMA_ID,
        encoding = YJS_UPDATE_ENCODING_V1,
        document_schema = RICH_DOCUMENT_SCHEMA_ID,
        kinds = KnowledgeActorKind::ALL.map(|kind| format!("`{}`", kind.as_str())).join(", "),
        name_len = KNOWLEDGE_ACTOR_IDENT_MAX_LEN,
        derivation = KNOWLEDGE_SITE_ID_DERIVATION_V1,
        prefix = KNOWLEDGE_STATE_VECTOR_PREFIX_V1,
        client_id = 0xafc6507f_u32,
        client_digits = "afc6507f",
        request = serde_json::to_string_pretty(&example).unwrap_or_default(),
    );
    section_with_json("workflows", "Push an update", &body, example)
}

fn page_crdt_surface() -> NewUserManualPage {
    surface_page(
        "crdt-collaboration-surface",
        "CRDT Draft Collaboration — Push, Pull, Conflict State",
        SurfaceGroup::CrdtCollaboration,
        "Human/AI co-editing rides on Yjs-compatible CRDT updates as DRAFT evidence: push \
         updates, pull the updates after a sequence number (`since_update_seq`), and inspect \
         conflict/lease state. CRDT merge is \
         not authority — drafts become authority only through the validated document save / \
         promotion path with EventLedger receipts.",
        vec![
            crdt_push_section(),
            section(
                "failure_modes",
                "Failure modes",
                "- 400 `knowledge_crdt_navigation_ids_required` — the envelope has an empty actor, \
                 session or trace id.\n\
                 - 409 — the push is denied and the update is not stored. `result.denial.reason.code` \
                 names the cause: `envelope_invalid` (for example a wrong hash, site id, encoding or \
                 state vector), `stale_base` (the update is not based on the current head: another \
                 update came first, or an earlier push was not stored; the denial carries the head) or \
                 `update_id_content_mismatch` (the update_id is already stored with other content).\n\
                 - 500 `knowledge_crdt_push_failed` — storage or EventLedger failure.\n\
                 - The update and its `KNOWLEDGE_CRDT_UPDATE_RECORDED` receipt are written in one \
                 transaction, so a refused push leaves neither. After a 500 or a lost answer the pull \
                 shows whether the update is stored.\n\
                 - An older build could leave such a receipt without its update. After a new login a push \
                 with that `update_id` is always refused; send the update with a new `update_id`.\n\
                 - Expired leases — lease writes are denied \
                 (`KNOWLEDGE_CRDT_LEASE_WRITE_DENIED` receipts) until re-claimed.",
            ),
            section(
                "recovery",
                "Recovery",
                "After a failed or denied push, pull the current head \
                 (`GET /knowledge/crdt/updates/pull`). If the update is not among the pulled ones, \
                 rebase it on that head and send it with a new `update_id`. An unchanged envelope may be \
                 repeated as it is: a stored one answers `already_stored` and writes nothing, any other is \
                 checked against the current head. Inspect `GET /knowledge/crdt/conflict_state` for lease holders and \
                 pending conflicts. Recovery receipts (`KNOWLEDGE_CRDT_RECOVERY_RECEIPT_RECORDED`) \
                 mark replays after interruption.",
            ),
        ],
        vec![],
        vec!["2.3.13.11".into()],
    )
}

fn page_usermanual_surface() -> NewUserManualPage {
    surface_page(
        "usermanual-surface",
        "UserManual — This Surface",
        SurfaceGroup::UserManual,
        "The UserManual is itself a product surface: pages/sections/anchors/tool entries are \
         embedded SurrealDB rows (migration 0310), seeded from a compiled-in corpus, receipted through \
         `KNOWLEDGE_USER_MANUAL_ENTRY_RECORDED` events, and served read-only over \
         `/usermanual/*`. Anonymous reads are allowed (this is the bootstrap surface); the only \
         write surface is the gated `POST /usermanual/resync`.",
        vec![
            section(
                "inputs_outputs",
                "Inputs and outputs",
                "Reads return JSON rows; `GET /usermanual/pages/:slug` returns \
                 `{page, sections, anchors}`, plus `bootstrap_receipt_event_id` for a signed-in \
                 account or `receipt` null with a `receipt_reason` without one. The projection route \
                 renders HTML with stable `data-hs-manual-*` selectors (visual-debug law) or \
                 markdown with `<topic>` tags. `GET /usermanual/freshness` compares DB rows vs \
                 the compiled-in corpus vs the surface registry and returns typed verdicts: \
                 `current` | `stale_content` | `uncovered_surface` | `dangling_anchor` | \
                 `missing_page` | `unseeded_version` | `missing_tool_entry` | \
                 `stale_tool_entry` | `missing_feature_entry` | `stale_feature_entry` | \
                 `missing_legacy_alias` | `stale_legacy_alias`.",
            ),
            section(
                "startup",
                "Before a workspace is mounted",
                "The reads then come from the manual built into the program, at the same addresses and \
                 also under `/api`. Each answer carries `source` with the value `builtin_corpus` and a \
                 `source_note`. A page and a quickstart carry no `bootstrap_receipt_event_id` but \
                 `receipt` null with a `receipt_reason`, and the times of a page are null.\n\n\
                 `GET /usermanual/freshness`, `POST /usermanual/resync` and \
                 `GET /usermanual/legacy/model-manual` need the store or a receipt. They answer 503 with \
                 code `workspace_activation_required`; the legacy answer names the quickstart to read \
                 instead. How to mount a workspace: [[startup-and-run-commands]].",
            ),
            section(
                "failure_modes",
                "Failure modes",
                "- 503 `workspace_activation_required` — no workspace is mounted, and the route needs one.\n\
                 - 404 `not_found` — unknown slug/tool/area/alias.\n\
                 - 400 `bad_request` — empty search query, bad format/area token.\n\
                 - 403 `forbidden` — resync attempted by `cloud_model`/`unauthenticated`.\n\
                 - 403 `HSK-403-PROTECTED-RESOURCE` — resync without a signed-in account.\n\
                 - `stale_content` freshness verdicts — the binary's seed changed but the DB \
                 was not resynced (or a page row was tampered), or the DB holds a page that the \
                 seed does not declare: run the gated resync. A page whose `source_kind` is \
                 `runtime_edit` stays stored and reported.\n\
                 - `missing_tool_entry` / `stale_tool_entry`, `missing_feature_entry` / \
                 `stale_feature_entry`, and `missing_legacy_alias` / `stale_legacy_alias` — \
                 non-page corpus rows drifted from the compiled seed: run the gated resync. \
                 Known limit: a stored tool, feature or alias row that the seed does not declare \
                 is reported, but resync does not remove it.",
            ),
            section(
                "recovery",
                "Recovery",
                "`POST /usermanual/resync` (signed-in account; actor kind operator/system/local_model) \
                 re-seeds idempotently — \
                 changed pages, tool entries, feature entries, and legacy aliases are written and \
                 receipted. Built-in pages that the seed does not declare are removed, each with \
                 a receipt. The freshness route names exactly which page, anchor, surface, tool, \
                 feature, or alias is stale, uncovered, dangling, missing, or unseeded.",
            ),
        ],
        vec![
            page_link("manual-toc"),
            page_link("startup-and-run-commands"),
        ],
        vec!["10.15.8".into(), "12.7".into()],
    )
}

fn page_failure_modes_and_recovery() -> NewUserManualPage {
    NewUserManualPage {
        slug: "failure-modes-and-recovery".into(),
        title: "Common Failure Modes And Recovery".into(),
        page_kind: "failure_recovery",
        audience: "model_and_operator",
        spec_anchors: vec!["10.15.8".into()],
        sections: vec![
            section_with_json(
                "failure_modes",
                "Typed error envelope vocabulary",
                "Handler errors are JSON. Every surface below answers `{\"error\": \"<code>\", ...}`, except \
                 that CRDT failures carry the code in `code`.\n\n\
                 `HSK-403-PROTECTED-RESOURCE` (403) is the constant denial of every protected \
                 surface: no authenticated account session, no grant, or a resource the caller may \
                 not see. It is decided before the identity headers and the request fields are validated, so an \
                 unauthorized request with missing headers or bad field values gets this 403 and not a 400.\n\n\
                 One step can come first. Documents and code-nav reads authorize in route \
                 middleware. A signed-in request that names no workspace where one is needed, or whose query \
                 or body cannot be read there, is answered with 400 `bad_request` and the reason in \
                 `detail`; an unknown document or symbol is answered with the same 403. Without a valid \
                 session the answer is the 403, or a 500 or 503 when the store cannot answer at all. The login is \
                 checked first: if the store fails in that step, the answer is 503 `store_unavailable` \
                 on routes that use the shared answer, and still the 403 (401 in the recorder) on \
                 routes with a denial of their own. If it fails later, while the rights or the resource are \
                 read, the answer is 500 `internal_error` or 503 `store_unavailable`; some routes still \
                 answer the 403 there. A 500 or 503 does not say that the session ended: ask \
                 `GET /authority/session` again later. In a document batch such a fault is \
                 reported for its document alone, with `error` = `internal` and `detail` = \
                 `internal_error`, unless no document of the batch can be used. Ingestion, \
                 retrieval, memory, CRDT, the code-nav index run and most Notes/Loom routes parse the query \
                 or JSON body before their handler runs: a request whose query or body cannot be \
                 parsed may get a plain-text 400, 415 or 422 there (memory routes take only a query, \
                 so only the 400), before the 403 and without the JSON envelope. Such an answer says \
                 nothing about access.\n\n\
                 | surface | codes |\n\
                 |---|---|\n\
                 | documents | `HSK-403-PROTECTED-RESOURCE`, `bad_request`, `forbidden`, `not_found`, `conflict` (409), `receipt_build_failed`, `internal_error` |\n\
                 | ingestion | `HSK-403-PROTECTED-RESOURCE`, `bad_request`, `conflict`, `policy_denied`, `io_error`, `not_found`, `internal_error` |\n\
                 | code-nav | `HSK-403-PROTECTED-RESOURCE`, `bad_request`, `path_already_indexed`, `index_running`, `not_running`, `policy_denied`, `io_error`, `not_found`, `serialize_failed`, `receipt_build_failed`, `quiet_receipt_failed`, `internal_error` |\n\
                 | retrieval / memory | `HSK-403-PROTECTED-RESOURCE`, `bad_request`, `not_found`, `receipt_build_failed`, `internal_error` |\n\
                 | Notes/Loom | `HSK-403-PROTECTED-RESOURCE`, `HSK-400-LOOM-VALIDATION`, `workspace_not_found`/`not_found`, `HSK-403-SILENT-EDIT`, \
                 `HSK-500-LOOM`; request-specific 400: `HSK-400-LOOM-AI-ACTOR`, `HSK-400-LOOM-AI-NO-BLOCKS`, \
                 `HSK-400-LOOM-EDGE-TYPE`, `HSK-400-LOOM-INVALID-BASE64`, `HSK-400-LOOM-INVALID-SOURCE-ANCHOR`, \
                 `HSK-400-LOOM-JOURNAL-DATE`, `HSK-400-LOOM-QUERY-REQUIRED`, `HSK-400-LOOM-SOURCE-KIND`, \
                 `HSK-400-LOOM-START-BLOCK-REQUIRED`, `HSK-400-LOOM-TAG-TARGET-MUST-BE-TAG_HUB`, \
                 `HSK-400-LOOM-TARGET-TITLE-REQUIRED`, `HSK-400-LOOM-VIEW-TYPE`, `HSK-400-WIKI-PAGE-CAP`; AI \
                 suggestions: `HSK-403-LOOM-AI-PROMOTION-DENIED` (403), `HSK-409-LOOM-AI-NO-MODEL`, \
                 `HSK-409-LOOM-AI-NOT-PENDING` (409); a storage conflict answers 409 with the storage code in \
                 `error` |\n\
                 | crdt | `HSK-403-PROTECTED-RESOURCE`; in `code`: `knowledge_crdt_navigation_ids_required` (400), `knowledge_crdt_push_failed`, `knowledge_crdt_pull_failed`, `knowledge_crdt_head_failed`, `knowledge_crdt_receipts_failed` (500); a denied push answers 409 with the typed result |\n\
                 | usermanual | `bad_request`, `not_found`, `forbidden`, `internal_error` |",
                json!({
                    "documents": ["HSK-403-PROTECTED-RESOURCE", "bad_request", "forbidden", "not_found", "conflict", "receipt_build_failed", "internal_error"],
                    "ingestion": ["HSK-403-PROTECTED-RESOURCE", "bad_request", "conflict", "policy_denied", "io_error", "not_found", "internal_error"],
                    "code_nav": ["HSK-403-PROTECTED-RESOURCE", "bad_request", "policy_denied", "io_error", "not_found", "serialize_failed", "receipt_build_failed", "quiet_receipt_failed", "internal_error"],
                    "retrieval": ["HSK-403-PROTECTED-RESOURCE", "bad_request", "not_found", "receipt_build_failed", "internal_error"],
                    "memory": ["HSK-403-PROTECTED-RESOURCE", "bad_request", "not_found", "receipt_build_failed", "internal_error"],
                    "loom": ["HSK-403-PROTECTED-RESOURCE", "HSK-400-LOOM-VALIDATION", "workspace_not_found", "not_found", "HSK-403-SILENT-EDIT", "HSK-500-LOOM", "HSK-400-LOOM-AI-ACTOR", "HSK-400-LOOM-AI-NO-BLOCKS", "HSK-400-LOOM-EDGE-TYPE", "HSK-400-LOOM-INVALID-BASE64", "HSK-400-LOOM-INVALID-SOURCE-ANCHOR", "HSK-400-LOOM-JOURNAL-DATE", "HSK-400-LOOM-QUERY-REQUIRED", "HSK-400-LOOM-SOURCE-KIND", "HSK-400-LOOM-START-BLOCK-REQUIRED", "HSK-400-LOOM-TAG-TARGET-MUST-BE-TAG_HUB", "HSK-400-LOOM-TARGET-TITLE-REQUIRED", "HSK-400-LOOM-VIEW-TYPE", "HSK-400-WIKI-PAGE-CAP", "HSK-403-LOOM-AI-PROMOTION-DENIED", "HSK-409-LOOM-AI-NO-MODEL", "HSK-409-LOOM-AI-NOT-PENDING"],
                    "crdt": ["HSK-403-PROTECTED-RESOURCE", "knowledge_crdt_navigation_ids_required", "knowledge_crdt_push_failed", "knowledge_crdt_pull_failed", "knowledge_crdt_head_failed", "knowledge_crdt_receipts_failed"],
                    "usermanual": ["bad_request", "not_found", "forbidden", "internal_error"]
                }),
            ),
            section(
                "failure_modes",
                "The four failure families",
                "1. **Identity/permission** — constant 403 without an account session or grant \
                 (sign in, activate the workspace, then retry); 400 missing headers; 400 unknown actor-kind token; \
                 403 stable-reason denials (`cloud_model_write_denied` etc.). Fix the caller, \
                 not the server: assert the correct actor kind explicitly.\n\
                 2. **Concurrency** — 409 `conflict` on stale `expected_version` (documents). \
                 A CRDT push that is not based on the current head also answers 409, but with the denial \
                 reason `stale_base` and not `conflict`. Reload/pull, merge, retry; a rebased CRDT push needs a new \
                 `update_id`.\n\
                 3. **Content law** — embed-target violations (4 typed reasons: empty, absolute \
                 path, non-http URL, scheme-bearing id), unsanitizable HTML imports (typed error, \
                 never partial silent import), `ImportedRaw` blocks for unconvertible fragments.\n\
                 4. **Staleness** — flagged, never silent: symbol staleness verdicts \
                 (`marked_stale`), bundle item verdicts (`source_stale`, missing evidence), wiki \
                 projection `/stale` checks, manual `stale_content` verdicts.",
            ),
            section(
                "recovery",
                "Recovery map",
                "- Broken embeds -> `GET /knowledge/documents/:document_id/embeds/broken` + \
                 `POST /knowledge/documents/embeds/:embed_id/repair` (`relink`/`reresolve`/`remove`)\n\
                 - Failed extractions -> [[repair-queues-and-staleness]]\n\
                 - Stale bundles -> `POST /knowledge/retrieval/bundles/:bundle_id/repair`\n\
                 - Stale wiki -> `POST /workspaces/:workspace_id/loom/wiki/:projection_id/regenerate`\n\
                 - Stale manual -> `POST /usermanual/resync`\n\
                 - Lost session state -> [[state-recovery-guide]]\n\
                 - Embedded store unavailable -> [[embedded-store-recovery]]",
            ),
            section(
                "recovery",
                "Who may change a microtask job's state",
                "The microtask job queue lets only the present claim of a job change its state. No product path calls this queue yet: the microtask execution workflow keeps its own progress files and is not covered by these rules.\n\n\
                 A claim is the claiming session plus the claim number of the job, which rises with every claim. Reading a job and its claim is free for its owner; only changes of state are fenced. A refused change writes nothing and says why: the claim is not the present one, the state does not allow the change, or the claimant holds no live mailbox lease. Repeating the change that was already made answers \"already applied\".\n\n\
                 - Takeover: read the present claim, put the job back to queued with it, and claim it again. The earlier worker is refused from then on.\n\
                 - Stop a task that a worker holds: cancel it with the present claim. This needs no lease, so it works when the worker no longer answers.\n\
                 - Drop a queued task: cancel it with the claim number that was read. If a worker claimed it first, the refusal carries that claim; stop the task with it.\n\
                 - A job belongs to the account, principal, AccessSpace and workspace that queued it. Another owner neither sees nor changes it.\n\
                 - An expired lease completes and fails nothing: the job keeps its state until someone takes it over or stops it. While a worker runs the model, it keeps extending its lease.\n\
                 - Every change also needs the login that owns the job to be live and still allowed to write in the workspace at the moment the change is stored. After a sign-out or a withdrawn grant the change is refused as \"access ended\".\n\
                 - A job may go back to queued while it is claimed, running or awaiting verification. Each new claim counts on from the outcomes already stored, so the next attempt can record its own.\n\
                 - Where the executor has a Flight Recorder, it records a started, completed, failed, cancelled or hard-gated job, and a write that was refused to a claim as `micro_task_blocked` with a reason that starts with \"write refused:\". Such a refusal does not block the task.",
            ),
        ],
        anchors: vec![
            page_link("repair-queues-and-staleness"),
            page_link("state-recovery-guide"),
            page_link("embedded-store-recovery"),
            route_anchor("POST", "/knowledge/documents/embeds/:embed_id/repair"),
        ],
    }
}

fn page_repair_queues_and_staleness() -> NewUserManualPage {
    NewUserManualPage {
        slug: "repair-queues-and-staleness".into(),
        title: "Repair Queues And Stale State".into(),
        page_kind: "failure_recovery",
        audience: "model_and_operator",
        spec_anchors: vec!["2.3.13.11".into()],
        sections: vec![
            section(
                "failure_modes",
                "Where stale/broken state queues",
                "Handshake never silently drops failed work; it queues typed repair rows:\n\n\
                 - **Ingestion repairs** — `GET /knowledge/ingestion/repairs`: failed/partial \
                 extractions with error class (`io_error`, parse failures, policy denials).\n\
                 - **Broken embeds** — `GET /knowledge/documents/:document_id/embeds/broken`: typed \
                 broken state with offered repair actions.\n\
                 - **Bundle staleness** — `GET /knowledge/retrieval/bundles/:bundle_id/staleness`: \
                 per-item missing-evidence / `source_stale` verdicts.\n\
                 - **Wiki staleness** — `GET /workspaces/:workspace_id/loom/wiki/:projection_id/stale`.\n\
                 - **Manual freshness** — `GET /usermanual/freshness`.\n\
                 - **Memory conflicts** — `GET /knowledge/memory/conflicts`.",
            ),
            section(
                "recovery",
                "Working a queue",
                "Always: (1) list the queue, (2) inspect the typed reason, (3) apply the \
                 surface's repair action (`retry`, `repair`, `regenerate`, `resync`, resolve), \
                 (4) verify the row left the queue. Repairs leave receipts — cite the receipt \
                 id in handoffs so another model can verify without re-running.",
            ),
        ],
        anchors: vec![
            route_anchor("GET", "/knowledge/ingestion/repairs"),
            route_anchor("GET", "/usermanual/freshness"),
            page_link("failure-modes-and-recovery"),
        ],
    }
}

fn page_embedded_store_recovery() -> NewUserManualPage {
    NewUserManualPage {
        slug: "embedded-store-recovery".into(),
        title: "Missing Embedded Storage Behavior".into(),
        page_kind: "failure_recovery",
        audience: "model_and_operator",
        spec_anchors: vec!["2.3.13.11".into()],
        sections: vec![
            section(
                "failure_modes",
                "What happens without the database",
                "Embedded SurrealDB is the only authority store — there is NO alternate local database, in-memory, or mock \
                 fallback anywhere in the product. Behavior when it is unavailable:\n\n\
                 - **Product runtime**: knowledge routes FAIL CLOSED with 500 \
                 `internal_error`/`storage_error` envelopes; no fail-open path serves data when \
                 the store errors.\n\
                 - **Startup**: the server opens the configured `HANDSHAKE_DATA_DIR`, or its \
                 platform-local default, before serving. A locked, corrupt, or incompatible store \
                 fails closed.\n\
                 - **Scoped migrated tests**: MT-136 storage proofs and Surreal-backed fixtures \
                 allocate isolated stores under `HANDSHAKE_ARTIFACTS_ROOT`; when embedded SurrealDB \
                 is unavailable they fail hard. A green run for those targets therefore requires \
                 the real embedded engine, not alternate local database, mocks, or skipped proof. Inspect other \
                 integration-test targets before assuming they have completed the migration.",
            ),
            section(
                "recovery",
                "Recovery",
                "1. Probe: `curl http://127.0.0.1:37501/health` and inspect the backend storage error.\n\
                 2. Confirm `HANDSHAKE_DATA_DIR` resolves to the intended store, then restart the backend.\n\
                 3. If the data directory is locked or corrupt, preserve it: EventLedger and all \
                 manual/knowledge rows live in embedded SurrealDB, so never delete the store to \
                 'fix' startup without a backup.\n\
                 4. Re-run the smallest scoped test that exercises your surface to confirm \
                 recovery.",
            ),
            section(
                "workflows",
                "Process, session checkpoint, and Flight Recorder durability",
                "The process ledger writes `kernel_process_lifecycle` START/STOP state with one \
                 atomic SurrealDB merge per process. A replayed START cannot erase a concurrent \
                 STOP or reclaim result. The session checkpoint writer flushes queued \
                 `kernel_session_checkpoint` rows during bounded shutdown and reports sink or \
                 join failures. Every duplicate checkpoint id is ignored without replacing the \
                 original row or increasing the written-row count, including a duplicate carrying \
                 different content; later independent checkpoints in the same retained batch still \
                 persist. Flight Recorder envelopes \
                 receive a stable event id and idempotency key before their first write, use \
                 bounded retry, and surface durable-sink or shutdown failure instead of silently \
                 dropping accepted events. Startup reopens the same embedded store, runs \
                 restart-resume before serving, and the consumer timeline query reads the \
                 recovered `kernel_event_ledger` rows. \
                 Restart-resume holds a session while a process row of that session is still open: it \
                 schedules no retry, records no failure and writes no checkpoint. Startup continues, and \
                 a later start in the same signed-in session resumes it once the row has its STOP. The runner \
                 searches sessions by the exact five-field ResourceScope, so a start in another signed-in \
                 session neither lists nor resumes it. \
                 There is no legacy server database compatibility or \
                 fallback path in any of these flows.",
            ),
            section(
                "workflows",
                "Flight Recorder storage, retention and access",
                "The Flight Recorder keeps its events, diagnostics, tool breadcrumbs, tool payloads \
                 and terminal output in the embedded SurrealDB store of Handshake. Rows are written in \
                 batches in the background from a bounded queue. Rows that the store cannot write \
                 stay queued and are tried again. A row that is not queued or that the store refuses \
                 is counted and logged, and the recorder records a system event about the loss. \
                 `GET /health` gives the counts of the running backend as `flight_recorder_loss` \
                 (`dropped`, `failed`, `conflicts`); the system event has no workspace, so the event \
                 list of a workspace does not show it. \
                 A normal close writes the queue and waits at most five seconds.\n\n\
                 Retention is 7 days and has no setting. The backend removes older rows when it starts \
                 and then every `JANITOR_INTERVAL_SECS` (default 3600).\n\n\
                 Reading over the API needs a signed-in account with `fr.read` on the workspace, and \
                 the list holds the events of that account. A debug bundle is a copy; \
                 the store stays the authority.\n\n\
                 Recorder files of earlier versions (`data/flight_recorder.db`, \
                 `swarm_flight_recorder.duckdb`, `flight_recorder/distillation_jobs.duckdb`) are left \
                 on disk. They are not read, changed or moved. Mailbox threads, messages and the \
                 spec session log that are in `data/flight_recorder.db` are not carried over: the \
                 mailbox starts empty. An earlier mailbox export that names threads the store does \
                 not have is copied to `index.kept-*.json` and `export_manifest.kept-*.json` before \
                 the next export.",
            ),
        ],
        anchors: vec![
            page_link("startup-and-run-commands"),
            page_link("state-recovery-guide"),
        ],
    }
}

/// Slug of the MT-142 swarm page; shared with the in-crate consistency tests.
const SURREAL_SWARM_PAGE_SLUG: &str = "surreal-swarm-concurrency-and-load";

/// One measured point of the MT-152 I-152-3 memory-envelope curve, copied
/// from `diagnostics.memory` of the named `swarm-load-extended-measurement-*`
/// report (64 workers, 5000 seeded records, seed 142142142142).
struct MemoryEnvelopePoint {
    operations: u64,
    growth_bytes: u64,
    store_bytes: u64,
    rss_before_bytes: u64,
    rss_after_bytes: u64,
    run_id: &'static str,
}

/// MT-152 I-152-2 / I-152-4: the ten process-global storage mutexes that no
/// longer exist in `src/` (pinned absent by `mt152_manual_lock_migration_pins_code`).
const MT152_RETIRED_STORAGE_MUTEXES: &[&str] = &[
    "LOOM_MUTATION_LOCK",
    "CANVAS_MUTATION_LOCK",
    "OVERLAY_MUTATION_LOCK",
    "MARKDOWN_IMPORT_LOCK",
    "WIKI_COMPILE_LOCK",
    "BLOCK_VIEW_MUTATION_LOCK",
    "BRIDGE_MUTATION_LOCK",
    "DEPENDENCY_MUTATION_LOCK",
    "FEMS_MUTATION_LOCK",
    "STAGE_INSERT_LOCK",
];

/// Database-side guards that replaced lock-only invariants: MT-151 added the
/// first three, MT-152 the last two (pinned present in `schema.surql` / the
/// store sources).
const MT152_DATABASE_GUARDS: &[(&str, &str)] = &[
    ("MT-151", "uq_loom_blocks_journal_key"),
    ("MT-151", "storage_graph_anchors"),
    ("MT-151", "HSK-LOOM-FOLDER-TREE-STALE"),
    ("MT-152", "fems_workspace_write_anchors"),
    ("MT-152", "uq_loom_folders_sibling_key"),
];

/// MT-152 I-152-3 measured curve, ascending by operation count. Every entry
/// is evidence: the run id names the report the numbers were copied from.
const MEMORY_ENVELOPE_CURVE: &[MemoryEnvelopePoint] = &[
    MemoryEnvelopePoint {
        operations: 5119,
        growth_bytes: 308_215_808,
        store_bytes: 7_012_910,
        rss_before_bytes: 14_376_960,
        rss_after_bytes: 322_592_768,
        run_id: "mt142-extended-measurement-01a090ec19e570c1bcaccfdbcf346698",
    },
    MemoryEnvelopePoint {
        operations: 20479,
        growth_bytes: 357_900_288,
        store_bytes: 11_275_508,
        rss_before_bytes: 14_389_248,
        rss_after_bytes: 372_289_536,
        run_id: "mt142-extended-measurement-01a09154332471d189373e47de307f2f",
    },
    MemoryEnvelopePoint {
        operations: 51108,
        growth_bytes: 434_028_544,
        store_bytes: 18_244_172,
        rss_before_bytes: 14_344_192,
        rss_after_bytes: 448_372_736,
        run_id: "mt142-extended-measurement-01a091745e0477e2bbd46b61ce0f0a11",
    },
];

/// WP-KERNEL-012 MT-142 (AC-142-11, PT-142-10): embedded single-owner SurrealDB
/// topology, safe parallel swarm use, retry / retry-exhaustion / shutdown
/// behaviour, both load-profile runbooks, how to read
/// `hsk.surreal_swarm_load_report@1`, and the embedded-vs-remote proof
/// boundary. Every file:line cites the product tree or the pinned surrealdb
/// 3.2.0 sources recorded in the MT-142 research basis; the in-crate tests
/// `mt142_manual_covers_surreal_swarm_concurrency_and_load` and
/// `mt142_manual_runbook_targets_and_env_vars_exist` pin the page to the code.
fn page_surreal_swarm_concurrency_and_load() -> NewUserManualPage {
    const LOAD_TARGET: &str = "surreal_swarm_load_tests";
    const CI_TEST: &str = "ci_profile_16_workers_2000_operations_is_correct_and_bounded";
    const EXTENDED_TEST: &str = "extended_profile_64_workers_50000_operations";
    const SEMANTICS_TARGET: &str = "surreal_swarm_semantics_tests";
    const LIFECYCLE_TARGET: &str = "surreal_swarm_lifecycle_tests";
    let cargo_test = |target: &str, filter: &str| {
        let filter = if filter.is_empty() {
            String::new()
        } else {
            format!(" {filter}")
        };
        format!(
            "cargo test --manifest-path src/backend/handshake_core/Cargo.toml --test {target} \
             --features surreal-test-support,test-utils{filter} -- --nocapture"
        )
    };
    let ci_command = cargo_test(LOAD_TARGET, CI_TEST);
    let extended_command = cargo_test(LOAD_TARGET, EXTENDED_TEST);
    let semantics_command = cargo_test(SEMANTICS_TARGET, "");
    let lifecycle_command = cargo_test(LIFECYCLE_TARGET, "");
    let load_profiles_md = format!(
        "Both profiles are integration targets under `src/backend/handshake_core/tests/` and need the real \
         embedded engine: cargo features `surreal-test-support,test-utils`; `HANDSHAKE_ARTIFACTS_ROOT` set to \
         an ABSOLUTE `_Artifacts` root (the fixture refuses relative paths and never falls back, \
         `storage/tests.rs:42-60`); `HANDSHAKE_WORKSPACE_ROOT` set to a run-scoped directory so artifact-writing \
         code never resolves the repo root from the manifest dir (`storage/mod.rs:687-696`); `CARGO_TARGET_DIR` \
         at the operator-designated shared target. Never run two cargo commands against that target at once. \
         Env assignments below are POSIX shell; in PowerShell write `$env:NAME='value';` before `cargo`.\n\n\
         CI deterministic profile (16 workers, 2000 operations, fixed seed; per-operation 5000 ms, per-worker \
         60000 ms, whole test 180000 ms; a timeout is a test failure, never an ignored test):\n\n\
         ```\n\
         HANDSHAKE_ARTIFACTS_ROOT=<absolute-artifacts-root> HANDSHAKE_WORKSPACE_ROOT=<run-dir> HANDSHAKE_SWARM_LOAD_REPORT_DIR=<report-dir> \\\n\
         {ci_command}\n\
         ```\n\n\
         It prints `SWARM_LOAD_REPORT=<path>`; the file is `swarm-load-<profile>-<run_id>.json` with profile \
         `ci`, i.e. `swarm-load-ci-<run_id>.json` (`tests/surreal_swarm_load_tests.rs:79`, `:1143`), under \
         `HANDSHAKE_SWARM_LOAD_REPORT_DIR` (fallback `<HANDSHAKE_ARTIFACTS_ROOT>/handshake-test/swarm-load/`, \
         `tests/swarm_support/mod.rs:666-681`).\n\n\
         Extended local profile (at least 64 workers, at least 50000 operations, at least 5000 dataset records, \
         seeded and repeatable, whole test 1800000 ms; runs only when `HANDSHAKE_SWARM_EXTENDED=1`, otherwise \
         the test prints `SWARM_EXTENDED=NOT_RUN_UNCONFIGURED` and passes without proving anything):\n\n\
         ```\n\
         HANDSHAKE_SWARM_EXTENDED=1 HANDSHAKE_SWARM_SEED=<u64> HANDSHAKE_ARTIFACTS_ROOT=<absolute-artifacts-root> HANDSHAKE_WORKSPACE_ROOT=<run-dir> HANDSHAKE_SWARM_LOAD_REPORT_DIR=<report-dir> \\\n\
         {extended_command}\n\
         ```\n\n\
         It writes `swarm-load-extended-<run_id>.json` to the same directory. When the gate is unset the test \
         still records the state machine-readably: it prints `SWARM_EXTENDED=NOT_RUN_UNCONFIGURED`, writes \
         `swarm-load-extended-not-run-<run_id>.json` (status `not_run_unconfigured`, the gate variable and the \
         contract minimums) and prints `SWARM_EXTENDED_NOT_RUN_REPORT=<path>`, so a validator can tell \
         \"never attempted\" from \"attempted without configuration\". Setting the gate also reserves the \
         process: the CI test then prints `SWARM_CI=NOT_RUN_EXTENDED_CONFIGURED` and returns, because both \
         profiles share process-global counters and one disk. Workload shape is configurable for either \
         profile through `HANDSHAKE_SWARM_WORKERS`, `HANDSHAKE_SWARM_OPERATIONS`, `HANDSHAKE_SWARM_DATASET`, \
         `HANDSHAKE_SWARM_READ_WRITE_MIX` (the READ fraction, 0.05-0.95), `HANDSHAKE_SWARM_KEY_SKEW` (hot-set \
         fraction, 0-1] and `HANDSHAKE_SWARM_CONTENTION` (0-1); each value is validated, applied and recorded \
         in the report. `HANDSHAKE_SWARM_SEED` (u64) \
         overrides the fixed workload seed for either profile; the seed used is printed and stored in \
         `workload_seed`. Companion proofs in the same tree:\n\
         - `{semantics_command}` - same-record expected-version race, idempotency convergence, \
         disjoint-record overlap, independent clients without a shared registry, opposite-order deadlock \
         freedom, registry reclamation.\n\
         - `{lifecycle_command}` - shutdown under load, reopen, acknowledged-write reconciliation.\n\n\
         Run-scoped stores live under `HANDSHAKE_ARTIFACTS_ROOT` and are removed by the fixture; keep only \
         the JSON reports. Pass the test filter shown: both profiles live in one test binary and share \
         process-global retry/event counters, and the gate variable decides which one may run in a process.\n\n\
         Run the swarm targets with `RUST_TEST_THREADS=1`. Each test opens its own real embedded store, so \
         libtest's default parallelism puts nine concurrent RocksDB stores on one spindle; that saturates the \
         disk and trips `statement_timeout` on plain `CREATE`s, which is a harness artefact, not a product \
         defect. Serial TEST execution is required; the concurrency each proof exercises INTERNALLY (12-16 \
         racing workers against one store) is untouched by it.\n\n\
         Why per-test store open is seconds and not minutes: the swarm fixture applies the schema ONCE per \
         test binary, closes that store cleanly, and hands every test its own directory COPY of the closed \
         store - a real, isolated, on-disk RocksDB store carrying the real schema, opened through the ordinary \
         production path, where `bootstrap_schema` takes its resume path \
         (`tests/swarm_support/mod.rs:604-820`). No sharing, no weakened isolation, no mock: \
         `cloned_template_store_matches_a_freshly_bootstrapped_store` proves a clone is catalog-identical to a \
         freshly bootstrapped store, and the semantics proofs assert clones are mutually isolated. The one-time \
         apply prints `SWARM_TEMPLATE_BOOTSTRAP_MS` and each open prints `SWARM_STORE_OPEN_MS` - about 6 s per \
         test in the measured runs, against ~360 s if every test paid a cold apply."
    );
    // MT-152 I-152-2 / I-152-4 lock migration. Names are rendered from the
    // pinned constants so the page cannot list a mutex that still exists or a
    // guard that does not. The retired names are plain text, not code spans:
    // a backticked name claims a surface or symbol that exists.
    let retired_mutexes = MT152_RETIRED_STORAGE_MUTEXES
        .iter()
        .copied()
        .collect::<Vec<_>>()
        .join(", ");
    let lock_migration_md = format!(
        "Gone (MT-152 I-152-2 and I-152-4): every process-global storage mutex. The ten statics {retired} no \
         longer exist anywhere in `src/` (the only remaining mentions are history comments in `schema.surql`); \
         MT-142 had already removed RICH_DOCUMENT_MUTATION_LOCK and KNOWLEDGE_UPSERT_LOCK. Nothing in the \
         process serializes writes to unrelated records any more.\n\n\
         What shapes contention now: the per-`SurrealDatabase` `KeyedLockRegistry` \
         (`handshake_storage_support/src/keyed_lock.rs`, re-exported by `storage/surreal/keyed_lock.rs`; \
         one registry per wrapper, `SurrealDatabase::new` uses \
         `KeyedLockRegistry::keyed()`, `database.rs`) on the NARROWEST stable key: `LockKey::Record` for a \
         single-record mutation, `LockKey::NaturalKey` for a uniqueness or upsert race decided before the record id \
         exists, and `LockKey::Workspace` only for an invariant that genuinely spans a workspace - in the migrated \
         stores that is the Loom metrics recompute sweep alone (`database.rs`). Every migrated store \
         goes through `SurrealDatabase::guarded_mutation` (`database.rs`) or its lease-bound twin \
         `guarded_storage_mutation`: keys are sorted and deduplicated before acquisition so opposite-order \
         callers cannot deadlock (`handshake_storage_support/src/keyed_lock.rs`), one \
         wall-clock budget covers the lock wait, \
         every retry attempt and the sleeps between them (`RetryPolicy::CONTRACT`; the deadline is the store's \
         `statement_timeout`), the lock wait observes the store's shutdown cancellation, and the closure runs \
         its pre-reads INSIDE the retried attempt so a re-run observes what the winning writer committed. A \
         caller whose replay safety is not proven passes `Replay::NotIdempotent`: it gets the keyed lock and the \
         bounded wait, never a second attempt.\n\n\
         Two facts an operator needs:\n\
         1. Correctness never depends on the registry. It only shapes contention; the database guards own the \
         invariants, which is what the `KeyedLockRegistry::disabled()` proofs demonstrate. Where MT-151 found an \
         invariant that a mutex alone used to hold, it gained a database-side guard: the computed \
         `loom_blocks.journal_key` with `uq_loom_blocks_journal_key` UNIQUE (`schema.surql`), and the \
         `storage_graph_anchors` version CAS for the Loom folder tree (`THROW 'HSK-LOOM-FOLDER-TREE-STALE'`, \
         `loom_store.rs`) and for work-packet dependencies (`THROW 'HSK-LOCUS-DEPENDENCY-GRAPH-STALE'`, \
         `locus_store.rs`). MT-152 added two more: `fems_workspace_write_anchors` (one UPSERTed write anchor per \
         workspace, so the D-146-1 workspace-delete ordering that FEMS_MUTATION_LOCK alone used to hold is \
         decided at commit, `schema.surql`) and `loom_folders.sibling_key` with \
         `uq_loom_folders_sibling_key` UNIQUE (sibling-name uniqueness including ROOT folders, \
         `schema.surql`). STAGE_INSERT_LOCK was covered already by \
         `uq_stage_capture_artifacts_idempotency`.\n\
         2. The registry shapes in-process callers only. HTTP handlers build a fresh \
         `SurrealDatabase::new(state.surreal.clone())` per request (`api/knowledge_documents.rs`, \
         `api/knowledge_code_nav.rs`, `api/code_nav_index.rs`, `api/knowledge_ingestion.rs`), \
         each with its own registry, so two HTTP requests on the same record are shaped by the engine's \
         commit-time conflict detection and the bounded retry, not by a shared process-local lock. Moving the \
         API layer to one wrapper per app state is a recorded follow-on, not a correctness requirement.\n\n\
         Also new in MT-152 (I-152-1): title anchors are reclaimed. The atomic delete and the rename (for the \
         OLD title) UPSERT the `knowledge_rich_document_title_anchors` row into their write set, count the live \
         holders after their own tombstone or retitle, and DELETE the anchor when that count is zero \
         (`knowledge.rs` `title_anchor_reclaim_statement`); a reclaim racing a create collides at commit and the \
         loser's bounded retry re-decides, so an anchor exists for a title iff a live document holds it, with the \
         transient window bounded by one conflicting transaction.",
        retired = retired_mutexes,
    );
    // MT-152 I-152-3 memory envelope. The points come from MEMORY_ENVELOPE_CURVE
    // (copied from the measurement reports the run ids name) and the
    // classification is DERIVED from them here, never typed by hand.
    let mib = |bytes: u64| bytes as f64 / (1024.0 * 1024.0);
    let curve_lines: Vec<String> = MEMORY_ENVELOPE_CURVE
        .iter()
        .map(|point| {
            format!(
                "- {} operations: RSS {} B before open, {} B after the workload, growth {} B ({:.0} MiB) on a                  {:.1} MB store; run `{}`.",
                point.operations,
                point.rss_before_bytes,
                point.rss_after_bytes,
                point.growth_bytes,
                mib(point.growth_bytes),
                point.store_bytes as f64 / 1_000_000.0,
                point.run_id
            )
        })
        .collect();
    let first = MEMORY_ENVELOPE_CURVE
        .first()
        .expect("at least one measured point");
    let last = MEMORY_ENVELOPE_CURVE
        .last()
        .expect("at least one measured point");
    // Two-point linear fit through the first and last measured points: the
    // intercept is the fixed part, the slope the ingest-proportional tail.
    let (slope_bytes_per_op, intercept_bytes) = if last.operations > first.operations {
        let slope = (last.growth_bytes as f64 - first.growth_bytes as f64)
            / (last.operations - first.operations) as f64;
        (
            slope,
            first.growth_bytes as f64 - slope * first.operations as f64,
        )
    } else {
        (0.0, first.growth_bytes as f64)
    };
    let tail_mib_per_10k_ops = slope_bytes_per_op * 10_000.0 / (1024.0 * 1024.0);
    let tail_over_range_mib = mib(last.growth_bytes) - mib(first.growth_bytes);
    let intercept_mib = intercept_bytes / (1024.0 * 1024.0);
    let mostly_fixed = tail_over_range_mib < intercept_mib;
    let classification_md = if MEMORY_ENVELOPE_CURVE.len() < 2 {
        "Classification: PENDING until at least two operation counts are measured; the single point above          is the fixed cost of opening and warming the engine plus one workload's ingest."
            .to_string()
    } else if mostly_fixed {
        format!(
            "Classification: MOSTLY FIXED. A linear fit through the first and last points gives a fixed part              of about {:.0} MiB (engine open, block cache warm-up, memtables, RocksDB background threads, the              test binary's own oracle) plus an ingest-proportional tail of about {:.0} MiB per 10k operations              ({:.0} bytes per operation); over the whole measured range, {} to {} operations, the tail added              {:.0} MiB, less than the fixed part. The earlier MT-142 acceptance runs (413.9 MB and 433.99 MB              at ~51k operations, 18.6-18.7 MB store, a different seed) sit on the same curve. The tail is not              store size either: the store grew by {:.1} MB while RSS grew by {:.0} MiB, so it is engine              working set (memtables, WAL, block and row cache fills), which the engine's write-buffer manager              bounds well above this range. Nothing in the measured range indicates a leak.",
            intercept_mib,
            tail_mib_per_10k_ops,
            slope_bytes_per_op,
            first.operations,
            last.operations,
            tail_over_range_mib,
            (last.store_bytes as f64 - first.store_bytes as f64) / 1_000_000.0,
            tail_over_range_mib
        )
    } else {
        format!(
            "Classification: INGEST-PROPORTIONAL. Growth rises by about {:.1} MiB per 10k operations between              {} and {} operations and the tail over that range ({:.0} MiB) exceeds the fixed part ({:.0} MiB);              treat it as a finding and re-measure at a larger count before relying on the envelope.",
            tail_mib_per_10k_ops,
            first.operations,
            last.operations,
            tail_over_range_mib,
            intercept_mib
        )
    };
    let memory_curve_json: Vec<serde_json::Value> = MEMORY_ENVELOPE_CURVE
        .iter()
        .map(|point| {
            json!({
                "operations": point.operations,
                "growth_bytes": point.growth_bytes,
                "store_bytes": point.store_bytes,
                "rss_before_bytes": point.rss_before_bytes,
                "rss_after_bytes": point.rss_after_bytes,
                "run_id": point.run_id,
            })
        })
        .collect();
    let memory_classification_key = if MEMORY_ENVELOPE_CURVE.len() < 2 {
        "pending_single_point"
    } else if mostly_fixed {
        "mostly_fixed"
    } else {
        "ingest_proportional"
    };
    let memory_tail_mib_per_10k_ops = (tail_mib_per_10k_ops * 10.0).round() / 10.0;
    let memory_envelope_md = format!(
        "What the process RSS does when the embedded store is opened and driven hard, measured (MT-152          I-152-3) so the finding is a number and not a worry. Each `swarm-load-*.json` report carries          `diagnostics.memory` with `rss_bytes_before` (before the store opens), `rss_bytes_after` (after          the workload, before shutdown), `growth_bytes` (the difference), `store_bytes` (on-disk store size)          and `rss_over_store_ratio`; weigh `growth_bytes`, the ratio is only a weak signal on a small store.

         Measured curve, 64 workers, 5000 seeded records, seed 142142142142, one operation count per run,          same tree and machine (128 GiB RAM, HDD-backed store):
         {curve}
         {classification}

         Why it is this size: on a machine with at least 64 GiB the engine sizes RocksDB for the machine, not \
         for Handshake: `write_buffer_size` 128 MiB (`surrealdb-core-3.2.0/src/kvs/rocksdb/cnf.rs:31-40`), \
         `max_write_buffer_number` 32 (`cnf.rs:44-55`), block cache `max(total_memory / 2 - 1 GiB, 16 MiB)` \
         (`cnf.rs:24-27`), applied through a WriteBufferManager whose limit is \
         `max_write_buffer_number * write_buffer_size + block_cache_size` with allow_stall (\
         `memory_manager.rs:27-45`). Those are CEILINGS the engine may grow into under sustained ingest, not \
         allocations made at open; the measured envelope is what the workload actually touched.\n\n\
         Is there a knob? Not one an embedded caller can reach, with evidence. Names written without code \
         formatting below belong to the engine crates (surrealdb-core 3.2.0 and RocksDB); Handshake has no \
         symbol, setting or environment variable of that name:\n\
         - The keys exist: rocksdb_write_buffer_size, rocksdb_max_write_buffer_number, \
         rocksdb_block_cache_size, rocksdb_jobs_count, rocksdb_keep_log_file_num are parsed from a \
         `ConfigMap` in RocksDbConfig::parse (`cnf.rs:656-717`) and loaded at the `rocksdb` arm of the \
         composer (`src/kvs/ds.rs:657-664`, `config.load()`).\n\
         - The only source of that map is Datastore::builder().with_config(..) (`src/kvs/ds/builder.rs:90`); \
         the builder starts from ConfigMap::empty() (`builder.rs:82`).\n\
         - The SDK local engine, which `SurrealStorage::open` uses through `Surreal::new::<RocksDb>((path, \
         engine_config))`, never calls `with_config`: its builder chain is query timeout, transaction \
         timeout, auth, temporary directory, notifications, capabilities, then build_with_path \
         (`surrealdb-3.2.0/src/engine/local/native.rs:131-149`), and `opt::Config` has no memory field \
         (`src/opt/config.rs:14-33`).\n\
         - No environment variable reaches it either: ConfigMap::from_env (`SURREAL_` prefix, \
         `src/cnf/mod.rs:59-78`) is defined in the core crate but never called by it; the server binary, not \
         the embedded library, builds its map from the environment. The engine still reads a few globals \
         directly (SURREAL_MEMORY_THRESHOLD, `cnf/mod.rs:525-530`, a query-task kill threshold; \
         SURREAL_KVS_THREADPOOL_SIZE, `:689`), none of which sizes RocksDB buffers.\n\
         - Path query parameters (`rocksdb://path?key=value`) are re-keyed as `datastore_<key>` \
         (`src/kvs/ds.rs:585-591`), so only datastore_versioned and datastore_retention \
         (`cnf.rs:658-659`) are reachable that way, never `rocksdb_*`; and `SurrealStorage` rejects a `?` in \
         the store path before creating anything (`open_rejects_query_delimiter_before_creating_directory`).\n\
         - `Capabilities` carries no storage or memory setting (`surrealdb-core-3.2.0/src/dbs/capabilities.rs:682`).\n\
         Consequently `SurrealStorageConfig` exposes no memory knob: wiring one would require bypassing \
         the `surrealdb` SDK and constructing `surrealdb_core::kvs::Datastore` directly, which is an \
         architecture change outside this microtask. The trade-off such a knob would carry is recorded for \
         when the SDK exposes `with_config`: smaller and fewer write buffers (for example 32 MiB x 4 = 128 MiB) \
         bound memtable memory at the price of more frequent flushes and L0 compactions on the HDD.\n\n\
         What an operator should expect: a Handshake process settles roughly 300-450 MB above its \
         pre-open RSS once the store has been exercised, independent of how many operations it has served \
         within the measured range; a process that keeps climbing well past that under a steady workload is \
         a finding to report with the run's `diagnostics.memory` block. To re-measure, run the extended \
         profile with `HANDSHAKE_SWARM_MEASUREMENT_ONLY=1`: it lifts only the operations clamp \
         (`HANDSHAKE_SWARM_OPERATIONS` may go below 50000; workers and dataset stay at or above the contract \
         minimum), prints `SWARM_EXTENDED_MEASUREMENT_ONLY`, writes \
         `swarm-load-extended-measurement-<run_id>.json` with `run_kind` `measurement` in \
         `diagnostics.effective_configuration`, and never produces an acceptance artifact.",
        curve = curve_lines.join("
"),
        classification = classification_md,
    );
    // Timeout defaults are rendered from the storage constants so this page can
    // never state a value the code does not have (MT-142 review R2-1-1, D-142-4).
    let millis =
        |duration: std::time::Duration| u64::try_from(duration.as_millis()).unwrap_or(u64::MAX);
    let shutdown_wait_s = DEFAULT_SHUTDOWN_WAIT.as_secs();
    let drain_grace_s = DEFAULT_DRAIN_GRACE.as_secs();
    let statement_timeout_s = DEFAULT_STATEMENT_TIMEOUT.as_secs();
    let engine_query_s = DEFAULT_ENGINE_QUERY_TIMEOUT.as_secs();
    let engine_transaction_s = DEFAULT_ENGINE_TRANSACTION_TIMEOUT.as_secs();
    let shutdown_md = format!(
        "`SurrealStorage::shutdown` (`surreal.rs`) is idempotent across repeated and concurrent \
         callers and is rejected with `ReentrantShutdown` from inside an operation. The whole \
         close is bounded end to end by `shutdown_wait` (`perform_shutdown`):\n\
         1. Admission stops: the lifecycle flips to CLOSING and every new `with_lease` call \
         returns `SurrealStorageError::Closed` (`embedded database is closed`), never a hang.\n\
         2. Drain: the close waits up to `SurrealStorageConfig::drain_grace` (`DEFAULT_DRAIN_GRACE` \
         {drain_grace_s} s; `with_drain_grace`, zero cancels immediately) for every \
         in-flight lease to finish.\n\
         3. Cancel: if the grace expires, the store-wide `CancellationToken` fires (`cancel_operations`). Cooperative work observes it through a child token from \
         `SurrealStorage::cancellation_token()`: a retry loop parked in a backoff sleep \
         (`RetryContext::with_cancel`, `knowledge.rs`) and a keyed-lock wait (raced against the token in \
         a `biased` `tokio::select!`, `knowledge.rs`) both return the typed closed-store error. Work \
         already inside the engine is not interruptible; the close then waits for those leases only until \
         the `shutdown_wait` budget is spent and otherwise returns the typed \
         `ShutdownStillInProgress {{ waited_ms }}` (`DrainTimedOut`), leaving admission stopped \
         and the coordinator open for a later retry. Every data operation is itself bounded by \
         `statement_timeout`, so such a lease cannot outlive that bound.\n\
         4. Close: `close_client` runs a `RETURN true;` barrier under the client write lease, takes and \
         drops the sole engine handle, then on Windows proves RocksDB `LOCK` release by an \
         exclusive-open probe with 5 ms to 250 ms doubling backoff, bounded by the remaining budget and \
         otherwise returning `EngineReleaseUnproven {{ waited_ms }}`; \
         non-Windows builds yield without that stronger proof. Each caller waits at most \
         `shutdown_wait` (`DEFAULT_SHUTDOWN_WAIT` {shutdown_wait_s} s; `with_shutdown_wait_timeout`, \
         zero rejected) and otherwise gets `ShutdownStillInProgress` while the close continues. A retryable barrier failure reinstalls a fresh cancellation token and reopens the \
         wrapper for another attempt; a terminal failure after the handle was dropped leaves it CLOSED and \
         reports the same failure on every later call: `EngineReleaseUnproven`, or `Shutdown(error)` when \
         the probe itself failed.\n\
         5. Statement bounds: engine timeouts are OFF by default (`engine_query_timeout: None`, \
         `engine_transaction_timeout: None`), so no engine-side deadline caps a statement \
         unless a caller opts in with `SurrealStorageConfig::with_engine_timeouts(Some(query), \
         Some(transaction))` (`:361-385`; `None` disables one, zero is rejected). The recommended opt-in \
         values are `DEFAULT_ENGINE_QUERY_TIMEOUT` {engine_query_s} s and \
         `DEFAULT_ENGINE_TRANSACTION_TIMEOUT` {engine_transaction_s} s; they are not applied by \
         default because an engine deadline is per engine open and would also cancel the fresh \
         ~4,500-statement schema bootstrap transaction, which exceeds 60 s on a loaded HDD and then fails \
         startup closed (observed: run `mt142-LIB-20260910T111428Z`). When opted in they reach the embedded \
         datastore at open through the SDK `Config::query_timeout`/`transaction_timeout` (`:969-973`; \
         surrealdb-3.2.0 `engine/local/native.rs:131-133`, `opt/config.rs:16-17,53-61`; surrealdb-core-3.2.0 \
         `dbs/executor.rs:1034-1049`, `kvs/ds.rs:3951-3953`). The bound that IS applied by default is the \
         caller-side `statement_timeout` (`DEFAULT_STATEMENT_TIMEOUT` {statement_timeout_s} s; \
         `with_statement_timeout`, zero rejected), enforced by \
         `SurrealStorage::with_data_operation` on EVERY data operation of EVERY store; \
         `with_admin_operation` (schema bootstrap, test inspector/mutator) and `with_transaction` stay \
         unbounded by design. D-142-4 keeps {statement_timeout_s} s with a written reason \
         (`surreal.rs`): under a 4-way parallel HDD test batch a single save statement exceeded 30 s \
         and the fresh bootstrap exceeded 60 s, so a tighter default turns disk load into terminal, \
         outcome-unknown `StatementTimeout`s. Production consequence to plan for: a hung statement blocks its \
         request for up to {statement_timeout_s} s, beyond typical 30-60 s HTTP client timeouts whose \
         retries multiply engine work; deployments and fixtures that want a tighter bound lower it per store \
         with `with_statement_timeout`.\n\n\
         Reading a `ShutdownReport {{ drained, cancelled, elapsed }}` (`:842-852`; returned by \
         `SurrealStorage::shutdown_with_report()`, or read later with \
         `last_shutdown_report()`): `drained: bool` = every in-flight lease finished within \
         the grace; `cancelled: bool` = the grace expired and the cancellation token fired before the \
         remaining engine-bound leases were awaited; `elapsed: Duration` = wall time from the close \
         attempt to engine release (the load report copies it to `shutdown_elapsed_ms`). \
         `cancelled == true` is not an integrity failure: every acknowledged commit had already completed \
         its grouped fsync and is present after reopen; every cancelled or unacknowledged transaction is \
         absent as a whole (no partial document/version/projection/ledger state). A `ShutdownStillInProgress` \
         or `EngineReleaseUnproven` result means the budget was spent before the engine released the store: \
         report it as a bound finding, do not retry blindly, and do not reopen the path until \
         `SurrealStorage::open` succeeds on it. After shutdown, reopen with `SurrealStorage::open` on the \
         same data dir; the lifecycle proof (`surreal_swarm_lifecycle_tests`) reconciles acknowledged writes \
         against the reopened store."
    );
    NewUserManualPage {
        slug: SURREAL_SWARM_PAGE_SLUG.into(),
        title: "SurrealDB — Embedded Single-Owner Topology, Parallel Swarm Use, Retry, Shutdown, and Load Proof"
            .into(),
        page_kind: "surface_guide",
        audience: "model_and_operator",
        spec_anchors: vec!["2.3.13.0".into(), "2.3.13.11".into()],
        sections: vec![
            section_with_json(
                "purpose",
                "Embedded single-owner topology",
                "One `SurrealStorage` owns one embedded SurrealDB engine over one RocksDB store path: \
                 `SurrealStorage::open` calls `Surreal::new::<RocksDb>((path, engine_config))` exactly once and \
                 keeps that sole `Surreal<Db>` handle inside the wrapper (`storage/surreal.rs`). \
                 The store path is `HANDSHAKE_DATA_DIR` (or the platform-local data dir) joined with \
                 `handshake-surreal` (`surreal.rs`).\n\n\
                 Parallelism unit: clone the wrapper, never the engine. `SurrealStorage` and `SurrealDatabase` \
                 are cheap `Clone` values over one shared `Arc` (`surreal.rs`, \
                 `storage/surreal/database.rs`); every clone in every tokio task runs its operation under \
                 a shared lifecycle lease (`with_data_operation`/`with_lease`, `surreal.rs`) against the same engine, and the store counts held leases so engine-window \
                 concurrency is measurable (`leases_in_flight()`, `lease_high_water()`). The \
                 wrapper hands out no cloned SDK handle (`surreal.rs`). At the SDK level a cloned `Surreal<Db>` is a separate session over the \
                 same `Datastore` (surrealdb 3.2.0 `src/lib.rs:336-347`, `engine/local/native.rs:240`), which is \
                 why in-process sharing of cloned handles is the supported topology.\n\n\
                 A second process on the same store path is NOT supported, and a second embedded engine on \
                 the same path inside this process is NOT supported either: RocksDB takes an exclusive \
                 `<store>/LOCK` file at open and the second open fails with `IO error: Failed to create lock \
                 file` instead of becoming a second writer (RocksDB 11.0.0 `db/db_impl/db_impl_open.cc:439-442`, \
                 `port/win/env_win.cc:952-982`; RocksDB FAQ: multiple processes may not write to one RocksDB). \
                 Two wrappers over one engine are in-process sharing; never describe them, or any same-path \
                 second engine, as distributed concurrency or as a distributed proof.\n\n\
                 Engine guarantees this page relies on (surrealdb 3.2.0 pinned; research basis \
                 `MT-142/kb01/research/research_basis.json`):\n\
                 - Names written without code formatting (OptimisticTransactionDB, SyncMode::Every, \
                 KvsError::TransactionConflict) are engine-internal, not Handshake symbols.\n\
                 - Snapshot isolation per transaction with write-write conflict detection at commit: RocksDB \
                 OptimisticTransactionDB (`surrealdb-core-3.2.0/src/kvs/rocksdb/mod.rs:462-470`), snapshot \
                 pinned at transaction start (`mod.rs:757-766`), writes only buffered until commit \
                 (`mod.rs:2133-2138`; `optimistic_transaction.cc:365-368`).\n\
                 - Only WRITTEN keys are validated at commit; a plain read is not (no `SELECT ... FOR UPDATE` \
                 before SurrealDB 3.3.0). Every guard that decides on a record it read therefore also writes \
                 that record.\n\
                 - The engine never retries a user transaction (`dbs/executor.rs` has no retry loop; \
                 `kvs/ds.rs:1632-1681` wraps bootstrap only). Retry is Handshake's job: see the retry section.\n\
                 - A commit conflict renders as `Transaction conflict: ... This transaction can be retried` \
                 (`kvs/err.rs:47-49`; retryable predicate `:85-87`; RocksDB Busy/TryAgain mapping `:124-135`) \
                 and the losing transaction wrote nothing.\n\
                 - Every commit waits for a grouped WAL fsync (SyncMode::Every, `kvs/rocksdb/cnf.rs:598`; \
                 `commit_coordinator.rs:15-47`): an acknowledged `Ok` is durable; an unacknowledged in-flight \
                 commit is not.",
                json!({
                    "engine": "surrealdb 3.2.0 embedded kv-rocksdb (RocksDB OptimisticTransactionDB)",
                    "owner": "SurrealStorage::open -> Surreal::new::<RocksDb>((path, engine_config)); one engine per store path",
                    "parallelism_unit": "clone SurrealStorage / SurrealDatabase (Arc-shared); operations run under with_data_operation leases",
                    "second_process_same_path": "unsupported: RocksDB LOCK file; the second open fails",
                    "second_engine_same_path_same_process": "unsupported: same LOCK file",
                    "distributed_proof": "never claimed from same-path engines or in-process clones",
                    "isolation": "snapshot per transaction; write-write conflict detection at commit on written keys only",
                    "engine_internal_retry": false,
                    "durability": "acknowledged commit = grouped WAL fsync completed"
                }),
            ),
            section_with_json(
                "workflows",
                "Safe parallel swarm use",
                "Issue these concurrently from any number of tasks or model sessions. Each write is one \
                 `BEGIN TRANSACTION ... COMMIT TRANSACTION` query string with bound parameters and `THROW` \
                 guards, so a document save writes the document, its Loom projection, its search projection, \
                 its version row, its draft delete and (optionally) its idempotency claim atomically \
                 (`storage/surreal/knowledge.rs`):\n\
                 - Point reads and range/search queries: never wait on any lock; they read the transaction \
                 snapshot.\n\
                 - Creates on distinct records, deletes, and multi-record projection/ledger transactions on \
                 disjoint records: commit concurrently. RocksDB detects conflicts only between transactions \
                 that wrote an overlapping key, so disjoint records and different workspaces show at least two \
                 simultaneous in-flight writes (AC-142-2). MT-142 removed the process-global \
                 RICH_DOCUMENT_MUTATION_LOCK and KNOWLEDGE_UPSERT_LOCK; nothing serializes unrelated \
                 writes.\n\
                 - Same-record optimistic versioned update (expected-version race): the guarded \
                 `UPDATE ... WHERE doc_version = $expected_version` runs inside the transaction and otherwise \
                 executes `THROW 'HSK-KRD-SAVE-STALE'` (`knowledge.rs`). Exactly one caller wins; every \
                 other caller gets the typed stale outcome `StorageError::Conflict(\"knowledge rich document \
                 version conflict: expected_version is stale\")` (`knowledge.rs`), \
                 surfaced over HTTP as `409 {\"error\":\"conflict\",\"detail\":...}` \
                 (`api/knowledge_documents.rs`). There is no last-writer-wins. If two writers both pass \
                 the guard before either commits, the engine aborts one at commit with a retryable conflict; \
                 the CAS save is re-run only because the expected_version makes the re-run safe: the live read, \
                 the stale pre-check and the compare-and-set all repeat, so the re-run succeeds once or reports \
                 stale (`knowledge.rs`). A stale outcome is terminal and is never retried.\n\
                 - Identical idempotency-key replays: the claim statement creates the \
                 `knowledge_idempotency_keys` record in the same transaction or executes \
                 `THROW 'HSK-KIDEM-RACE'` (`knowledge.rs`); the losing transaction aborts having written \
                 nothing and the caller re-reads the winner's committed result (`knowledge.rs`). A replay with the same request hash returns the stored result reference; a \
                 different payload under the same key is a typed conflict (`knowledge.rs`). One key \
                 converges to exactly one durable effect.\n\
                 - `create_knowledge_rich_document_if_title_absent`: the transaction UPSERTs one \
                 `knowledge_rich_document_title_anchors` row per (workspace, normalized title) with a fresh \
                 claim nonce (`knowledge.rs`), so two concurrent creators write the same key and RocksDB \
                 admits exactly one commit; the loser's retry re-reads and returns the winner as the existing \
                 document. The anchor is a serialization device, not a uniqueness rule: duplicate titles created \
                 through the plain path stay legal.\n\
                 - Natural-key upserts (`upsert_knowledge_*`): IF-exists-UPDATE-ELSE-CREATE inside one \
                 transaction under `guarded_mutation` (`knowledge.rs`); a unique-index violation on the \
                 statement's OWN natural-key index is classified `RetryableSnapshotChange` and the re-run takes \
                 the UPDATE branch, while a violation on any other index is terminal \
                 (`classify_knowledge_error`, `knowledge.rs`).\n\n\
                 Keyed locks are optional contention shaping, never correctness. `KeyedLockRegistry` \
                 (`handshake_storage_support/src/keyed_lock.rs`, re-exported by \
                 `storage/surreal/keyed_lock.rs`) serializes only callers that hold the same `LockKey` \
                 (`Record { table, id }`, `NaturalKey { workspace_id, kind, key }`, `Workspace { workspace_id }`, \
                 `handshake_storage_support/src/keyed_lock.rs`); `LockMode::Disabled` hands out no-op \
                 guards. One \
                 registry lives per `SurrealDatabase` value (`storage/surreal/database.rs`): \
                 `SurrealDatabase::new` creates a fresh `KeyedLockRegistry::keyed()`, \
                 `SurrealDatabase::with_lock_registry(storage, registry)` attaches an explicit one (pass \
                 `KeyedLockRegistry::disabled()` for the no-lock proof), `SurrealDatabase::lock_registry()` \
                 exposes it for measurement, and `Clone` shares it (clones are one logical wrapper). Knowledge \
                 writers take their keys through `guarded_mutation` (`knowledge.rs`), which races \
                 `acquire_many_with_deadline` (deadline = the statement timeout) against the store's shutdown \
                 cancellation token in a `biased` `tokio::select!`: a lock wait that outlives the \
                 deadline returns \
                 `StorageError::ConflictDetails { code: \"HSK-STORAGE-LOCK-WAIT-TIMEOUT\" }` \
                 (`LOCK_WAIT_TIMEOUT_CONFLICT_CODE`, `knowledge.rs`), and a wait interrupted \
                 by shutdown returns the closed-store error instead of holding out for that deadline. \
                 Multi-key acquisition sorts and \
                 dedups keys so opposite-order callers cannot deadlock; \
                 `acquire_with_deadline` returns a typed `LockWaitTimeout` instead of hanging; the registry reclaims every entry when its last guard drops, so its idle bound is \
                 0 entries; read paths never take a key; the guard's \
                 `lock_wait()` feeds the report's `lock_wait_ms_p50_p95_p99`. The \
                 independent-client proof runs two wrappers over one engine that share no registry (one in \
                 `LockMode::Disabled`) and every same-record, uniqueness, idempotency and ledger invariant \
                 holds identically, proving that the transactions own correctness (AC-142-8).\n\n\
                 One bounded exception to \"atomic or absent\", decided in writing as \
                 `MT-142-D-006-DERIVED-BACKLINK-STALENESS` (short id D-142-6; recorded in the MT-142 work \
                 packet under `lifecycle.decisions_20260910`): `create_rich_document_transaction` and \
                 `replace_knowledge_document_backlinks` resolve backlink TARGET LIVENESS with a read their \
                 committing transaction never writes, and the pinned engine validates only written keys, so if \
                 the target document is deleted between resolution and commit the derived rows can go stale - \
                 `knowledge_document_backlinks` rows, the `loom_edges` projected from them, and the \
                 `loom_blocks` backlink counts. These rows are DERIVED: they are never the source of truth for \
                 document content, permissions or ledger receipts, and the next save of the SOURCE document \
                 rebuilds them (`replace_knowledge_document_backlinks` is an idempotent content-derived \
                 rebuild). Read a dangling backlink or edge count as this known window, not as a lost write; \
                 to repair one, save the source document. The carve-out covers derived rows only - a durable \
                 receipt or tombstone derived from an unconflictable read is authority, not derived data, and \
                 is not covered.\n\n\
                 Scope of the shaping today: every HTTP route builds its own wrapper per request \
                 (`db_for` -> `SurrealDatabase::new(state.surreal.clone())`, `api/knowledge_documents.rs`; \
                 53 `db_for` call sites across the knowledge-document, memory, retrieval, code-nav and \
                 UserManual routes, plus direct `SurrealDatabase::new` constructions in the loom, memory, \
                 ingestion and code-index routes), so each request holds a fresh registry and keyed-lock \
                 shaping is inert for HTTP traffic: same-record HTTP writers are serialized only by the \
                 engine's commit-time conflict detection and the typed stale/idempotency outcomes above. \
                 Shaping applies only to callers that hold one `SurrealDatabase` across their writes (the swarm \
                 tests and in-process swarms), and a load report's `lock_wait_ms_p50_p95_p99` samples only the \
                 registry the harness held. Correctness never depends on it (AC-142-8); an app-state-owned \
                 single wrapper is a routed follow-on, not part of MT-142.\n\n\
                 Rules for a model driving parallel work:\n\
                 1. Take `expected_version` from your own last successful response; on `409` stale, re-read the \
                 document and rebase.\n\
                 2. Send an idempotency key when a request may be retried by the caller; identical replays are \
                 safe, divergent payloads under one key are rejected.\n\
                 3. Never start a second backend, test, or engine on the same `HANDSHAKE_DATA_DIR`; share the \
                 running backend's HTTP API instead.\n\
                 4. Treat `HSK-STORAGE-RETRY-EXHAUSTED` and `HSK-STORAGE-NO-RETRY-WINDOW` (next section) as \
                 a write that was not applied, not as data loss: back off for the first, lower the load \
                 or raise the statement budget for the second.",
                json!({
                    "concurrent_safe": {
                        "point_read": "no lock; snapshot read",
                        "range_or_search_query": "no lock; snapshot read",
                        "create_disjoint": "commits concurrently",
                        "delete_disjoint": "commits concurrently",
                        "multi_record_transaction_disjoint": "one BEGIN..COMMIT; commits concurrently",
                        "same_record_expected_version": "one winner; losers HSK-KRD-SAVE-STALE -> StorageError::Conflict -> 409; never retried",
                        "same_idempotency_key": "one effect; losers HSK-KIDEM-RACE -> re-read winner; divergent payload -> conflict",
                        "natural_key_upsert": "UNIQUE index + IF-exists guard; index race replayed as RetryableSnapshotChange"
                    },
                    "removed_global_locks": ["RICH_DOCUMENT_MUTATION_LOCK", "KNOWLEDGE_UPSERT_LOCK"],
                    "derived_backlink_staleness": {
                        "decision": "MT-142-D-006-DERIVED-BACKLINK-STALENESS",
                        "short_id": "D-142-6",
                        "authority": "MT-142 work packet, lifecycle.decisions_20260910",
                        "rows_that_can_go_stale": ["knowledge_document_backlinks", "loom_edges", "loom_blocks backlink counts"],
                        "rebuilt_by": "replace_knowledge_document_backlinks on the next save of the source document",
                        "not_a_lost_write": true,
                        "not_covered": "durable receipts or tombstones derived from an unconflictable read"
                    },
                    "http_api_wrapper_topology": {
                        "today": "SurrealDatabase::new per request (db_for); fresh registry per request; keyed-lock shaping inert over HTTP",
                        "shaping_applies_to": "callers holding one SurrealDatabase across writes (swarm tests, in-process swarms)",
                        "correctness_impact": "none; transactions own correctness (AC-142-8)",
                        "follow_on": "app-state-owned single wrapper"
                    },
                    "keyed_lock": {
                        "registry": "KeyedLockRegistry per SurrealDatabase",
                        "modes": ["Keyed", "Disabled"],
                        "keys": ["Record", "NaturalKey", "Workspace"],
                        "multi_key_order": "sorted and deduplicated",
                        "idle_entry_bound": 0,
                        "read_paths_take_keys": false,
                        "lock_wait_deadline": "SurrealStorageConfig::statement_timeout",
                        "lock_wait_timeout_code": "HSK-STORAGE-LOCK-WAIT-TIMEOUT",
                        "correctness_dependency": "none; transactions and guards own correctness"
                    }
                }),
            ),
            section_with_json(
                "failure_modes",
                "Contention, retry, and retry exhaustion",
                "Retry lives in `handshake_storage_support/src/retry.rs` (`retry`, `RetryPolicy`) with the \
                 SurrealDB classifier and error mapping in `storage/surreal/retry.rs`, and wraps only replay-safe \
                 operations.\n\n\
                 Policy `RetryPolicy::CONTRACT`: 5 ms base delay, 250 ms cap, 8 attempts (the first attempt \
                 included), 2000 ms maximum elapsed, full jitter `sleep = random(0, min(cap, base * 2^n))`. The 7 \
                 sleep upper bounds are 5, 10, 20, 40, 80, 160, 250 ms (worst case 565 ms of sleep).\n\n\
                 Two independent bounds stop the loop, besides the attempt count:\n\
                 - The wall clock. If the caller gives a deadline, that deadline is the wall-clock bound. Only a \
                 caller without a deadline is bounded by start + 2000 ms. The two are not combined: a caller \
                 deadline later than 2000 ms is honoured in full.\n\
                 - The accumulated backoff. The sleeps together may not exceed `maximum_elapsed`. With a caller \
                 deadline this is all `maximum_elapsed` does: it bounds the SLEEP SCHEDULE, not the \
                 operation.\n\n\
                 No sleep starts that would end after the wall-clock bound, and no new attempt starts once that \
                 bound has passed. Cancellation is observed before every attempt and during every sleep. An \
                 attempt already in flight is never raced against the deadline or the cancellation token, because \
                 dropping it after the engine acknowledged a commit would report a durable write as a \
                 failure.\n\n\
                 Retried (only under `Replay::Idempotent { key }`):\n\
                 - `RetryClass::RetryableTransient`: an engine commit conflict (KvsError::TransactionConflict) in \
                 any SDK-visible shape: typed `QueryError::TransactionConflict`, or a `NotExecuted`/`Internal` \
                 error whose message carries both `Transaction conflict:` and `This transaction can be retried`, \
                 or an unwrapped raw `Resource busy` / `Operation failed. Try again.` status \
                 (`classify_surreal_error`).\n\
                 - `RetryClass::RetryableSnapshotChange`: a unique-index or IF-EXISTS race on an idempotent \
                 upsert; the integrating store decides it, `is_unique_index_violation` alone never does.\n\n\
                 Never retried: any operation declared `Replay::NotIdempotent` (its first error is returned \
                 as-is); every `RetryClass::Terminal` error: thrown guard codes such as `HSK-KRD-SAVE-STALE` and \
                 `HSK-KIDEM-RACE`, `AlreadyExists`, `TimedOut`, `Cancelled`, `NotExecuted` without the conflict \
                 markers, `Internal` without them (IO, corruption, `LOCK`, router closed), `Validation`, \
                 `NotAllowed`, `NotFound`. An expected-version mismatch is never a retry. A data operation that \
                 outlives the caller-side statement timeout (`SurrealStorageConfig::statement_timeout`; the \
                 default is `DEFAULT_STATEMENT_TIMEOUT`, stated with its value in the shutdown section) returns \
                 the terminal `SurrealStorageError::StatementTimeout { waited_ms }` and is never retried: the \
                 operation future is dropped and the lease released, but the engine may still apply the \
                 statement, so the outcome is unknown (`with_data_operation`).\n\n\
                 Knowledge writes run under `RetryPolicy::CONTRACT` with `TokioClock`, one process-wide \
                 `SystemJitter`, the store's shutdown cancellation token \
                 (`RetryContext::unbounded().with_cancel(cancel)`) and the caller deadline that \
                 `guarded_mutation` sets on that context.\n\n\
                 Exhaustion and its codes: when an attempt failed retryably and a bound is hit, `retry` returns \
                 `RetryError::Exhausted { attempts, elapsed, last, bound }` and emits exactly one `warn` \
                 diagnostic `surreal retry exhausted` carrying `attempts`, `elapsed_ms`, `bound`, `replay_key` \
                 and `last_error`. The bound says what happened:\n\
                 - `max_attempts`: all 8 attempts ran and conflicted.\n\
                 - `max_elapsed`: at least one replay ran, then the wall clock or the backoff budget ended.\n\
                 - `no_retry_window`: the budget ended before any replay could run, so `attempts=1`. The budget \
                 was too small for the latency of that one attempt; it does not mean that replays failed to \
                 converge.\n\n\
                 Store callers see `StorageError::ConflictDetails { code, detail: \"attempts=.. elapsed_ms=.. \
                 bound=.. last=..\" }` (`retry_error_to_storage`). The code is `HSK-STORAGE-NO-RETRY-WINDOW` \
                 (`NO_RETRY_WINDOW_CONFLICT_CODE`) for `no_retry_window` and `HSK-STORAGE-RETRY-EXHAUSTED` \
                 (`RETRY_EXHAUSTED_CONFLICT_CODE`) for the other two. The documents and ingestion routes answer \
                 `409` with the code as `detail`; Notes/Loom answers `409` with the code in `error`. Nothing was \
                 written by the exhausted attempts. Cancellation before an attempt or during a sleep returns \
                 `RetryError::Cancelled { attempts, elapsed }` and reaches callers as the closed-store error \
                 (`SurrealStorageError::Closed`, `embedded database is closed`). In the load report these appear \
                 as `conflict_count`, `retry_count`, `retry_exhaustion_count` and \
                 `failed_by_operation_and_class[..][retry_exhausted]`; both codes share that class, and \
                 `diagnostics.no_retry_window` counts the second one separately.\n\n\
                 What bounds one logical mutation (the number to size timeouts against): ONE `statement_timeout` \
                 budget covers the whole thing - the keyed-lock wait, all 8 attempts and the sleeps between them. \
                 `guarded_mutation` takes `deadline = now + statement_timeout` once, hands it to the lock acquire \
                 and to the `RetryContext`, and wraps the entire retry future in \
                 `SurrealStorage::with_operation_deadline`; every data operation underneath clamps its own \
                 statement bound to the REMAINING budget (`OPERATION_DEADLINE` task-local, \
                 `effective_statement_timeout`), so the last attempt cannot overshoot and the attempts cannot \
                 multiply the bound. Worst case for one contended mutation is therefore one `statement_timeout` \
                 (default 300 s; 30 s if the caller set `with_statement_timeout(Duration::from_secs(30))`), NOT 8 \
                 x that.\n\n\
                 What a slow disk does to retries: because the caller deadline replaces the 2000 ms wall clock, a \
                 guarded mutation whose first attempt takes several seconds still gets its replays while the 300 \
                 s budget lasts. `HSK-STORAGE-NO-RETRY-WINDOW` appears there only when the lock wait and the \
                 first attempt together used up nearly the whole `statement_timeout`; an attempt that runs past \
                 it is a `StatementTimeout` instead. Mutations at `SurrealStorage` level without a keyed lock \
                 (`retry_transaction_conflicts`: block and document deletes, process-ledger and \
                 state-recovery writes, among others) set no caller deadline, so one slow attempt can spend the \
                 whole 2000 ms and leave no replay. The owner's workspace delete also takes no keyed lock, but it \
                 sets one `statement_timeout` as the deadline for all its attempts together, so a slow first \
                 attempt that conflicts is replayed. All of these return the last engine conflict unchanged, \
                 without either code; look for `bound` in the `surreal retry exhausted` warning. The workspace \
                 delete route answers `403` for every failure, also for such a conflict and for a \
                 `StatementTimeout`, so check whether the workspace still exists before you repeat the delete. A \
                 conflict outcome is bounded and wrote nothing; only a `StatementTimeout` leaves the outcome \
                 unknown.",
                json!({
                    "retry_policy": {
                        "base_delay_ms": 5,
                        "maximum_delay_ms": 250,
                        "maximum_attempts": 8,
                        "maximum_elapsed_ms": 2000,
                        "jitter": "full",
                        "sleep_upper_bounds_ms": [5, 10, 20, 40, 80, 160, 250],
                        "worst_case_sleep_sum_ms": 565
                    },
                    "retried": ["RetryableTransient (engine commit conflict)", "RetryableSnapshotChange (idempotent upsert index race)"],
                    "retried_only_when": "Replay::Idempotent { key }",
                    "never_retried": ["Replay::NotIdempotent", "Terminal: thrown guard codes, AlreadyExists, TimedOut, Cancelled, NotExecuted/Internal without conflict markers, Validation, NotAllowed, NotFound", "expected-version mismatch (HSK-KRD-SAVE-STALE)", "SurrealStorageError::StatementTimeout (outcome unknown)"],
                    "one_logical_mutation_bound": {
                        "budget": "one statement_timeout shared by the keyed-lock wait, all attempts and their sleeps",
                        "mechanism": ["guarded_mutation deadline", "RetryContext::deadline", "SurrealStorage::with_operation_deadline", "OPERATION_DEADLINE task-local clamps each attempt to the remaining budget"],
                        "worst_case": "one statement_timeout (not maximum_attempts x statement_timeout)",
                        "maximum_elapsed_bounds": "the accumulated backoff sleep when the caller sets a deadline; the wall clock only when it does not"
                    },
                    "saturation_trade_off": {
                        "effective_deadline": "the caller deadline when one is set, else start + maximum_elapsed (2000 ms); never the earlier of the two",
                        "with_caller_deadline": "guarded_mutation and the owner's workspace delete: a slow first attempt still gets replays while statement_timeout lasts; the workspace delete returns the last engine conflict without a retry code and its route answers 403",
                        "without_caller_deadline": "retry_transaction_conflicts (block and document deletes, among others): one slow attempt can spend the whole 2000 ms and leave no replay; the last engine conflict is returned without a retry code",
                        "no_replay_signal": "HSK-STORAGE-NO-RETRY-WINDOW; attempts=1 bound=no_retry_window",
                        "outcome": "bounded and typed; a conflict to the caller, never a silent write or a transparent recovery"
                    },
                    "exhaustion": {
                        "error": "RetryError::Exhausted { attempts, elapsed, last, bound }",
                        "bounds": ["max_attempts", "max_elapsed", "no_retry_window"],
                        "diagnostic": "warn `surreal retry exhausted` once per exhaustion",
                        "storage_error": "StorageError::ConflictDetails { code, detail: attempts=.. elapsed_ms=.. bound=.. last=.. }",
                        "code_by_bound": {
                            "max_attempts": "HSK-STORAGE-RETRY-EXHAUSTED",
                            "max_elapsed": "HSK-STORAGE-RETRY-EXHAUSTED",
                            "no_retry_window": "HSK-STORAGE-NO-RETRY-WINDOW"
                        },
                        "http_status": 409
                    },
                    "cancellation": {
                        "error": "RetryError::Cancelled { attempts, elapsed }",
                        "storage_error": "SurrealStorageError::Closed"
                    }
                }),
            ),
            section_with_json(
                "workflows",
                "Shutdown under load and the ShutdownReport",
                &shutdown_md,
                json!({
                    "phases": ["admission_stop", "drain_within_drain_grace", "cancel_cooperative_work", "barrier_drop_handle_prove_lock_release", "close"],
                    "shutdown_wait_default_ms": millis(DEFAULT_SHUTDOWN_WAIT),
                    "drain_grace_default_ms": millis(DEFAULT_DRAIN_GRACE),
                    "statement_timeout_default_ms": millis(DEFAULT_STATEMENT_TIMEOUT),
                    "statement_timeout_scope": "every data operation of every store (SurrealStorage::with_data_operation); with_admin_operation (schema bootstrap, test inspector/mutator) and with_transaction stay unbounded by design",
                    "engine_timeouts_default": "off (None); opt-in via SurrealStorageConfig::with_engine_timeouts",
                    "engine_query_timeout_opt_in_ms": millis(DEFAULT_ENGINE_QUERY_TIMEOUT),
                    "engine_transaction_timeout_opt_in_ms": millis(DEFAULT_ENGINE_TRANSACTION_TIMEOUT),
                    "cancellation_token_observed_by": ["retry loops (RetryContext::with_cancel)", "keyed-lock waits (raced in a biased tokio::select!)"],
                    "cancellation_token_not_observed_by": ["engine-bound statements (not interruptible; bounded by statement_timeout and the shutdown_wait budget)"],
                    "bounded_end_to_end_by": "shutdown_wait",
                    "typed_bound_outcomes": ["ShutdownStillInProgress", "EngineReleaseUnproven"],
                    "decision": "D-142-4",
                    "report": {
                        "type": "ShutdownReport",
                        "fields": ["drained", "cancelled", "elapsed"],
                        "field_types": {"drained": "bool", "cancelled": "bool", "elapsed": "Duration"},
                        "accessors": ["SurrealStorage::shutdown_with_report", "SurrealStorage::last_shutdown_report"]
                    },
                    "post_shutdown_operation_error": "SurrealStorageError::Closed",
                    "runtime_symbols": [
                        "SurrealStorage::shutdown",
                        "SurrealStorage::shutdown_with_report",
                        "SurrealStorage::last_shutdown_report",
                        "SurrealStorage::cancellation_token",
                        "SurrealStorageError::Closed",
                        "SurrealStorageError::ReentrantShutdown",
                        "SurrealStorageError::ShutdownStillInProgress",
                        "SurrealStorageError::StatementTimeout",
                        "SurrealStorageError::EngineReleaseUnproven",
                        "SurrealStorage::lease_high_water",
                        "SurrealStorageConfig::with_shutdown_wait_timeout",
                        "SurrealStorageConfig::with_drain_grace",
                        "SurrealStorageConfig::with_statement_timeout",
                        "SurrealStorageConfig::with_engine_timeouts",
                        "DEFAULT_SHUTDOWN_WAIT",
                        "DEFAULT_DRAIN_GRACE",
                        "DEFAULT_STATEMENT_TIMEOUT",
                        "DEFAULT_ENGINE_QUERY_TIMEOUT",
                        "DEFAULT_ENGINE_TRANSACTION_TIMEOUT",
                        "ShutdownReport",
                        "SurrealDatabase::with_lock_registry",
                        "SurrealDatabase::lock_registry",
                        "RETRY_EXHAUSTED_CONFLICT_CODE",
                        "LOCK_WAIT_TIMEOUT_CONFLICT_CODE"
                    ]
                }),
            ),
            section_with_json(
                "workflows",
                "Running the deterministic CI profile and the extended local profile",
                &load_profiles_md,
                json!({
                    "features": "surreal-test-support,test-utils",
                    "commands": [
                        {"profile": "ci_deterministic", "target": LOAD_TARGET, "test_filter": CI_TEST, "command": ci_command,
                         "workers": 16, "operations": 2000, "timeouts_ms": {"per_operation": 5000, "per_worker": 60000, "whole_test": 180000},
                         "report_file": "swarm-load-ci-<run_id>.json"},
                        {"profile": "extended_local", "target": LOAD_TARGET, "test_filter": EXTENDED_TEST, "command": extended_command,
                         "workers_min": 64, "operations_min": 50000, "dataset_records_min": 5000, "timeouts_ms": {"whole_test": 1800000},
                         "gate": "HANDSHAKE_SWARM_EXTENDED=1", "not_run_marker": "SWARM_EXTENDED=NOT_RUN_UNCONFIGURED",
                         "report_file": "swarm-load-extended-<run_id>.json", "memory_file": "swarm-load-extended-<run_id>-memory.json"},
                        {"profile": "semantics", "target": SEMANTICS_TARGET, "test_filter": null, "command": semantics_command},
                        {"profile": "lifecycle", "target": LIFECYCLE_TARGET, "test_filter": null, "command": lifecycle_command}
                    ],
                    "env_vars": [
                        {"name": "HANDSHAKE_ARTIFACTS_ROOT", "value": "absolute _Artifacts root", "read_by_swarm_tests": true, "consumer": "src/storage/tests.rs"},
                        {"name": "HANDSHAKE_WORKSPACE_ROOT", "value": "run-scoped directory", "read_by_swarm_tests": false, "consumer": "src/storage/artifacts.rs"},
                        {"name": "HANDSHAKE_SWARM_LOAD_REPORT_DIR", "value": "report directory", "read_by_swarm_tests": true},
                        {"name": "HANDSHAKE_SWARM_SEED", "value": "u64 workload seed", "read_by_swarm_tests": true},
                        {"name": "HANDSHAKE_SWARM_EXTENDED", "value": "1 enables the extended profile and reserves the process", "read_by_swarm_tests": true},
                        {"name": "HANDSHAKE_SWARM_WORKERS", "value": "parallel worker count", "read_by_swarm_tests": true},
                        {"name": "HANDSHAKE_SWARM_OPERATIONS", "value": "total operations", "read_by_swarm_tests": true},
                        {"name": "HANDSHAKE_SWARM_DATASET", "value": "seeded dataset records", "read_by_swarm_tests": true},
                        {"name": "HANDSHAKE_SWARM_READ_WRITE_MIX", "value": "read fraction within [0.05, 0.95]", "read_by_swarm_tests": true},
                        {"name": "HANDSHAKE_SWARM_KEY_SKEW", "value": "hot-set fraction within (0, 1]", "read_by_swarm_tests": true},
                        {"name": "HANDSHAKE_SWARM_CONTENTION", "value": "hot-set write share within [0, 1]", "read_by_swarm_tests": true},
                        {"name": "HANDSHAKE_SWARM_MEASUREMENT_ONLY", "value": "1 turns the extended run into a memory-envelope measurement (operations clamp lifted, run_kind measurement, never an acceptance artifact)", "read_by_swarm_tests": true},
                        {"name": "RUST_TEST_THREADS", "value": "1 - required: serial TEST execution, not serial workers", "read_by_swarm_tests": false}
                    ],
                    "printed_markers": [
                        "SWARM_LOAD_REPORT=", "SWARM_EXTENDED=NOT_RUN_UNCONFIGURED",
                        "SWARM_EXTENDED_NOT_RUN_REPORT=", "SWARM_CI=NOT_RUN_EXTENDED_CONFIGURED",
                        "SWARM_EXTENDED_MEASUREMENT_ONLY",
                        "swarm-load-", "swarm-load-extended-not-run-", "swarm-load-extended-measurement-",
                        "SWARM_STORE_OPEN_MS", "SWARM_TEMPLATE_BOOTSTRAP_MS"
                    ],
                    "test_execution": {
                        "required": "RUST_TEST_THREADS=1",
                        "why": "each test opens its own embedded store; default libtest parallelism puts nine RocksDB stores on one spindle and trips statement_timeout on plain CREATEs",
                        "internal_concurrency_unaffected": "12-16 racing workers per proof",
                        "store_fixture": "schema applied once per test binary, closed, then copied per test; opened through the production path (bootstrap_schema resume)",
                        "clone_proof": "cloned_template_store_matches_a_freshly_bootstrapped_store"
                    },
                    "report_dir_fallback": "<HANDSHAKE_ARTIFACTS_ROOT>/handshake-test/swarm-load/"
                }),
            ),
            section_with_json(
                "schema",
                "Reading hsk.surreal_swarm_load_report@1",
                "The report is the JSON serialization of `SwarmLoadReport` \
                 (`storage/surreal/swarm_load_report.rs:181-216`). A report is evidence only together with the \
                 result line of the test that produced it (`test ... ok`): the harness derives \
                 `integrity_verdict` from timeouts, retry exhaustion and reopen reconciliation, so read the test \
                 outcome first, then the JSON. Run `SwarmLoadReport::validate` (`:218-262`) or apply the same \
                 rules by hand; a report that fails them is not evidence. Then read the fields in this order:\n\
                 - `schema_id` must equal `hsk.surreal_swarm_load_report@1` (`:28`).\n\
                 - `integrity_verdict`: `pass` (valid only with non-empty `reopen_integrity_counts_and_hashes`, \
                 `:290-297`); `lost_write`, `duplicate_effect`, `partial_commit`, `dirty_read` (correctness \
                 failures); `retry_exhausted`, `timeout`, `cancelled` (bound failures); `not_run` (`:85-95`). \
                 Anything but `pass` is a failed proof.\n\
                 - `reopen_integrity_counts_and_hashes`: per table `{ row_count, content_hash }` measured after \
                 real shutdown and reopen (`:165-169`, `:211-212`).\n\
                 - `retry_exhaustion_count`, `timeout_count`, `cancellation_count`: non-zero values classify the \
                 run as retry-exhausted, timed out or cancelled even when the integrity counts reconcile; in the \
                 CI profile a timeout fails the test (contract `load_profiles.ci_deterministic.hard_bound`). \
                 Report them with their class counts; never fold them into a pass.\n\
                 - `failed_by_operation_and_class`: failures per operation class split into `terminal` \
                 (unclassified: a genuine correctness or infrastructure failure), `retry_exhausted`, \
                 `timeout`, `cancelled`, `lock_wait_timeout` and `expected_stale_or_conflict` - the expected \
                 loser of a typed compare-and-set race, idempotency divergence or title race, which is \
                 contention, not a correctness failure (`:57-69`). Read `terminal` as the correctness signal \
                 and `expected_stale_or_conflict` as contention.\n\
                 - `operation_mix`: every required class (`point_read`, `range_or_search_query`, `create`, \
                 `idempotent_upsert`, `optimistic_versioned_update`, `delete`, \
                 `multi_record_projection_or_ledger_transaction`, `:30-40`) with its `share` and `status` \
                 `run`/`not_run`; a class marked `run` must have `attempted_by_operation > 0` (`:264-287`). A \
                 class silently missing or at zero is a defective run, not a pass.\n\
                 - `attempted_by_operation`, `succeeded_by_operation`: counts per class; succeeded can never \
                 exceed attempted.\n\
                 - `conflict_count`, `conflict_rate`, `retry_count`, `retry_rate`: every rate is \
                 `{ numerator, denominator, rate }` with `denominator > 0` and `rate = numerator / denominator` \
                 (`:130-150`, `:331-343`); never read `rate` without its numerator and denominator.\n\
                 - `lock_wait_ms_p50_p95_p99` and `latency_ms_p50_p95_p99_by_operation`: either \
                 `{ \"status\": \"measured\", p50_ms, p95_ms, p99_ms, sample_count }` with `sample_count > 0`, or \
                 `{ \"status\": \"not_run\" }` (`:113-128`, `:317-329`). `not_run` means no samples; it is NOT a \
                 zero-latency pass, and `measured` with `sample_count` 0 is invalid. Percentiles are \
                 nearest-rank (`:383-403`).\n\
                 - `maximum_concurrent_operations`: the ENGINE-WINDOW high-water mark - \
                 `SurrealStorage::lease_high_water()`, incremented inside `with_lease` around the engine call \
                 (`surreal.rs`), which a store serialized by a hidden global mutex cannot push above \
                 1. The weaker measure taken where the harness calls the store is retained only as a labelled \
                 diagnostic: `diagnostics.concurrency_measures` carries `engine_window_lease_high_water` \
                 alongside `call_boundary_high_water`, which equals the worker count even under total \
                 serialization and is therefore never proof of parallelism. If a report's \
                 `maximum_concurrent_operations` equals `worker_count` exactly, check which measure filled it \
                 before reading it as overlap.\n\
                 - `effective_parallelism`: the anti-serialization metric (`swarm_load_report.rs:71-94`), with \
                 `sum_operation_latency_ms` (summed per-operation latency), `wall_clock_ms` (the run's wall \
                 clock) and `ratio` = the first over the second. A `ratio` near 1 means the workers were \
                 globally serialized regardless of `maximum_concurrent_operations`; a ratio approaching \
                 `worker_count` means the engine genuinely overlapped them. `validate` rejects a zero \
                 `wall_clock_ms` or a `ratio` that is not sum over wall.\n\
                 - `budgets`: the recorded (non-gating) numeric budgets (`swarm_load_report.rs:96-125`) - \
                 `per_operation_timeout_ms`, `per_worker_timeout_ms` and `whole_test_timeout_ms` (the bounds \
                 the run enforced), plus the optional `latency_p99_budget_ms_by_operation` (per class a \
                 `p99_max_ms`) and `conflict_rate_budget` (a `max_rate`); each of those carries a `label` of \
                 `assumption` or `measured` naming its provenance.\n\
                 - `budget_verdict`: `pass`, `regression` or `not_configured` - derived by \
                 `SwarmLoadReport::evaluate_budgets` from those budgets (any measured class p99 above its \
                 `p99_max_ms`, or `conflict_rate.rate` above `max_rate`, is a `regression`; no budget recorded \
                 is `not_configured`) and cross-checked by `validate` \
                 (`swarm_load_report.rs:127-135`, `:291-315`). A `regression` is a load-budget finding to \
                 report, readable from the JSON without console prose; it is independent of \
                 `integrity_verdict` and never gates a CI pass.\n\
                 - `throughput_operations_per_second`, `shutdown_elapsed_ms`: record; compare only against runs \
                 with the same `machine_context` and `engine_mode`.\n\
                 - `engine_mode`: `embedded_rocks_db` (the only shipped mode) or `remote` (`:67-74`).\n\
                 - `remote_proof_status`: `not_run_unconfigured`, `pass`, `fail` (`:97-103`). \
                 `not_run_unconfigured` is never a PASS and never counts as remote evidence; `pass` is valid \
                 only with `engine_mode` `remote` (`:298-302`).\n\
                 - `run_id`, `source_commit`, `surrealdb_version`, `sdk_version`, `workload_seed`, \
                 `worker_count`, `operation_count`, `dataset_cardinality` `{ records, workspaces }`, \
                 `contention_ratio` (0..=1): identify and reproduce the run.\n\
                 - `machine_context` `{ cpu_model, logical_cpus, total_memory_bytes, store_drive_kind \
                 (hdd|ssd|unknown), os }`: absolute latency is meaningful only on the same machine class.\n\
                 - No string may contain `C:\\Users`, `C:/Users`, `/home/`, `/Users/`, `password` or `token=`; \
                 validation rejects the report otherwise (`:42-43`, `:305-381`).\n\n\
                 Decision procedure for a no-context model: (1) validate; (2) `integrity_verdict == pass`; \
                 (3) read `retry_exhaustion_count`, `timeout_count`, `cancellation_count` and the \
                 `failed_by_operation_and_class` classes; (4) every required class attempted > 0 and no \
                 `not_run` percentile for a class that ran; (5) `effective_parallelism` well above 1, with \
                 `maximum_concurrent_operations` read as the engine-window mark and \
                 `call_boundary_high_water` never taken as overlap; (6) `budget_verdict` for a load-budget \
                 regression, recorded but never a correctness failure; (7) `remote_proof_status` is \
                 `not_run_unconfigured` for every embedded run - report it as such, never as pass.",
                json!({
                    "schema_id": "hsk.surreal_swarm_load_report@1",
                    "validator": "SwarmLoadReport::validate",
                    "fields": [
                        "schema_id", "run_id", "source_commit", "surrealdb_version", "sdk_version", "engine_mode",
                        "workload_seed", "worker_count", "operation_count", "dataset_cardinality", "operation_mix",
                        "contention_ratio", "attempted_by_operation", "succeeded_by_operation",
                        "failed_by_operation_and_class", "conflict_count", "conflict_rate", "retry_count", "retry_rate",
                        "retry_exhaustion_count", "lock_wait_ms_p50_p95_p99", "latency_ms_p50_p95_p99_by_operation",
                        "throughput_operations_per_second", "maximum_concurrent_operations", "timeout_count",
                        "cancellation_count", "shutdown_elapsed_ms", "reopen_integrity_counts_and_hashes",
                        "integrity_verdict", "remote_proof_status", "machine_context",
                        "effective_parallelism", "budgets", "budget_verdict"
                    ],
                    "maximum_concurrent_operations_semantics": {
                        "reported_measure": "engine window (SurrealStorage::lease_high_water, incremented inside with_lease)",
                        "diagnostics_block": "diagnostics.concurrency_measures",
                        "diagnostics_keys": ["engine_window_lease_high_water", "call_boundary_high_water"],
                        "call_boundary_high_water": "equals worker_count even under total serialization; never proof of parallelism",
                        "anti_serialization_proof": "effective_parallelism.ratio"
                    },
                    "budget_verdict": ["pass", "regression", "not_configured"],
                    "budget_label": ["assumption", "measured"],
                    "integrity_verdict": ["pass", "lost_write", "duplicate_effect", "partial_commit", "dirty_read", "retry_exhausted", "timeout", "cancelled", "not_run"],
                    "remote_proof_status": ["not_run_unconfigured", "pass", "fail"],
                    "failure_classes": ["terminal", "retry_exhausted", "timeout", "cancelled", "lock_wait_timeout", "expected_stale_or_conflict"],
                    "engine_mode": ["embedded_rocks_db", "remote"],
                    "percentile_status": ["measured", "not_run"],
                    "rules": [
                        "not_run percentile is not a zero-latency pass",
                        "rates carry numerator and denominator",
                        "not_run_unconfigured is never a PASS",
                        "no user-profile paths or credential-looking strings",
                        "maximum_concurrent_operations reports the engine-window lease high-water mark; call_boundary_high_water is a diagnostic only",
                        "budgets and budget_verdict are recorded, never gating",
                        "a report is evidence only with the producing test's result line"
                    ]
                }),
            ),
            section_with_json(
                "workflows",
                "MT-152 lock migration: what shapes contention now",
                &lock_migration_md,
                json!({
                    "retired_process_global_mutexes": MT152_RETIRED_STORAGE_MUTEXES,
                    "remaining_static_storage_mutexes": 0,
                    "contention_shaper": "per-SurrealDatabase KeyedLockRegistry (handshake_storage_support/src/keyed_lock.rs, re-exported by storage/surreal/keyed_lock.rs) via SurrealDatabase::guarded_mutation / guarded_storage_mutation (storage/surreal/database.rs)",
                    "key_choice": {
                        "record": "LockKey::Record - single-record mutations",
                        "natural_key": "LockKey::NaturalKey - uniqueness / upsert races before the record id exists",
                        "workspace": "LockKey::Workspace - only the Loom metrics recompute sweep (database.rs recompute path)"
                    },
                    "acquisition": "keys sorted and deduplicated, acquired under one deadline shared with the bounded retry (handshake_storage_support/src/keyed_lock.rs acquire_many :329, ordered_unique :364-367)",
                    "retry": "RetryPolicy::CONTRACT; pre-reads inside the closure; Replay::NotIdempotent gets the lock and the wait but never a second attempt",
                    "correctness_owner": "database guards, never the registry (KeyedLockRegistry::disabled() proofs)",
                    "database_guards": MT152_DATABASE_GUARDS.iter().map(|(mt, guard)| json!({"added_by": mt, "guard": guard})).collect::<Vec<_>>(),
                    "http_scope": "api handlers construct SurrealDatabase::new(state.surreal.clone()) per request, so the registry shapes in-process callers only",
                    "title_anchor_reclamation": "atomic delete and rename (old title) reclaim knowledge_rich_document_title_anchors inside their own transaction (knowledge.rs title_anchor_reclaim_statement)"
                }),
            ),
            section_with_json(
                "safety",
                "Memory envelope of the embedded engine",
                &memory_envelope_md,
                json!({
                    "measured_by": "MT-152 I-152-3; extended runner with HANDSHAKE_SWARM_MEASUREMENT_ONLY=1, workers 64, dataset 5000, seed 142142142142, one operation count per run",
                    "measurement_env_var": "HANDSHAKE_SWARM_MEASUREMENT_ONLY",
                    "measurement_marker": "SWARM_EXTENDED_MEASUREMENT_ONLY",
                    "measurement_report_file": "swarm-load-extended-measurement-<run_id>.json",
                    "measured_curve": memory_curve_json,
                    "classification": memory_classification_key,
                    "fixed_part_mib": intercept_mib.round(),
                    "ingest_tail_mib_per_10k_operations": memory_tail_mib_per_10k_ops,
                    "knob_exists_for_embedded_caller": false,
                    "engine_defaults_on_this_machine_class": {
                        "write_buffer_size_bytes": 134_217_728,
                        "max_write_buffer_number": 32,
                        "block_cache_size_rule": "max(total_memory / 2 - 1 GiB, 16 MiB)",
                        "write_buffer_manager_limit": "max_write_buffer_number * write_buffer_size + block_cache_size (allow_stall = true)",
                        "source": "surrealdb-core-3.2.0 src/kvs/rocksdb/cnf.rs:24-27,31-40,44-55,633-635; src/kvs/rocksdb/memory_manager.rs:27-45"
                    },
                    "config_keys_that_would_bound_it": ["rocksdb_write_buffer_size", "rocksdb_max_write_buffer_number", "rocksdb_block_cache_size", "rocksdb_jobs_count", "rocksdb_keep_log_file_num"],
                    "why_unreachable": [
                        "keys are read only from the ConfigMap passed to Datastore::builder().with_config (surrealdb-core-3.2.0 src/kvs/rocksdb/cnf.rs:656-717, src/kvs/ds.rs:663; src/kvs/ds/builder.rs:82 starts from ConfigMap::empty, :90 with_config)",
                        "the SDK local engine never calls with_config and opt::Config carries no memory field (surrealdb-3.2.0 src/engine/local/native.rs:131-149; src/opt/config.rs:14-33)",
                        "the embedded engine never calls ConfigMap::from_env; SURREAL_ROCKSDB_* env vars are read only by the server binary (surrealdb-core-3.2.0 src/cnf/mod.rs:59-78 defines from_env; no caller in the crate)",
                        "path query parameters are re-keyed as datastore_<key> (src/kvs/ds.rs:585-591), so only datastore_versioned/datastore_retention (src/kvs/rocksdb/cnf.rs:658-659) are reachable that way, and SurrealStorage rejects a '?' in the store path anyway (surreal.rs open_rejects_query_delimiter_before_creating_directory)"
                    ],
                    "operator_expectation": "a Handshake process embedding the store settles roughly 300-450 MB above its pre-open RSS on a 128 GiB machine; the ceiling the engine enforces is the write-buffer-manager limit, not this figure"
                }),
            ),
            section_with_json(
                "purpose",
                "Current embedded proof versus future configured remote proof",
                "Current proof (every MT-142 run): `engine_mode` `embedded_rocks_db`, one in-process engine, \
                 workers are cloned wrappers, independent clients are two wrappers over that one engine \
                 without a shared keyed-lock registry. It proves transaction-owned correctness, bounded retry \
                 and bounded shutdown for the embedded single-owner topology and nothing about network \
                 clients, multiple processes or multiple nodes; `remote_proof_status` is \
                 `not_run_unconfigured`.\n\n\
                 Future remote proof (not run, not configured, no default): a configured remote WS/HTTP \
                 endpoint would receive the typed `QueryError::TransactionConflict` (wire code -32009) for \
                 commit conflicts, client-side transactions are unavailable over HTTP, and the \
                 `BEGIN ... COMMIT` query-string pattern and the typed-first classifier work unchanged \
                 (research basis `validation_plan.future_remote_behavior_distinguished`, labelled ASSUMPTION \
                 until a configured endpoint run exists). Only such a run may set `remote_proof_status` to \
                 `pass` or `fail`, and only with `engine_mode` `remote`. Do not derive any remote claim from an \
                 embedded report, and do not simulate a remote topology by opening the same store path twice.",
                json!({
                    "current": {"engine_mode": "embedded_rocks_db", "remote_proof_status": "not_run_unconfigured", "independent_clients": "two wrappers over one engine, no shared registry"},
                    "future_remote": {"engine_mode": "remote", "status_values": ["pass", "fail"], "requires": "configured endpoint run", "label": "ASSUMPTION until run"},
                    "forbidden": ["deriving remote claims from embedded reports", "opening the same store path twice as a remote simulation"]
                }),
            ),
            section_with_json(
                "failure_modes",
                "Cold start cost: a first start is slow, not hung",
                "A FRESH embedded store applies the whole schema before serving: about 4,467 DDL statements at \
                 roughly 80 ms each, measured `ddl_apply_ms=358385` (~361 s), because SyncMode::Every fsyncs \
                 every DDL and the measured store sits on a 7200-rpm disk. Everything around it is cheap: \
                 manifest hashing, registry seeding and the `INFO` catalog reads together cost under a second, \
                 and every later start takes the resume path instead of reapplying. So a first start that \
                 appears to hang for several minutes on a spinning disk is this apply, not a deadlock and not \
                 a lock conflict - the process is making progress and holds the store's `LOCK` throughout.\n\n\
                 This is PRE-EXISTING bootstrap behaviour, not something MT-142 introduced or changed; it is \
                 documented here because it is the number an operator needs before killing a first start. Do \
                 not kill and retry in a loop: each attempt restarts the apply. Wait it out, or start on an SSD \
                 where the same apply costs a fraction of that. It is also why engine-level timeouts cannot be \
                 defaults (see the shutdown section): a 60 s engine transaction deadline would cancel this \
                 bootstrap and fail startup closed. The swarm proofs avoid paying it per test with the \
                 template-store clone described in the load-profile section.",
                json!({
                    "scope": "fresh store only; later starts take the resume path",
                    "ddl_statements": 4467,
                    "per_statement_ms_approx": 80,
                    "ddl_apply_ms_measured": 358385,
                    "why": "SyncMode::Every fsyncs every DDL; measured on a 7200-rpm disk",
                    "other_startup_phases_ms": "under 1000 total (manifest hashing, registry seeding, INFO catalog reads)",
                    "introduced_by_mt142": false,
                    "operator_action": "wait; do not kill and retry in a loop",
                    "related": "engine timeouts stay off by default because they would cancel this bootstrap"
                }),
            ),
            section(
                "recovery",
                "Recovery",
                "1. `409` with `HSK-STORAGE-RETRY-EXHAUSTED`: the write was not applied; read the \
                 record, back off, and retry from the caller with the same idempotency key or a fresh \
                 `expected_version`.\n\
                 2. `409` with `detail` `HSK-STORAGE-LOCK-WAIT-TIMEOUT`: a keyed-lock wait outlived the \
                 statement timeout; nothing was written; retry from the caller once the holder finishes.\n\
                 3. `StatementTimeout`: the operation outlived `statement_timeout`; the engine may still have \
                 applied it, so the outcome is unknown - read the record before deciding to resend.\n\
                 4. `409` `expected_version is stale`: re-read, rebase, resend; never loop without re-reading.\n\
                 5. `embedded database is closed`: the backend is shutting down or closed; wait for the \
                 restart, then re-issue.\n\
                 6. `ShutdownStillInProgress`: the close continues in the background; do not start another \
                 backend on the same `HANDSHAKE_DATA_DIR` until `SurrealStorage::open` succeeds on it.\n\
                 7. `IO error: Failed to create lock file`: another engine holds `<store>/LOCK`; stop that \
                 process instead of deleting the store or the `LOCK` file.\n\
                 8. A first start that seems to hang for minutes: see the cold-start section - a fresh schema \
                 apply is ~361 s on a 7200-rpm disk. Do not kill and retry in a loop.\n\
                 9. `409` with `HSK-STORAGE-NO-RETRY-WINDOW` (`attempts=1`, `bound=no_retry_window`): the first \
                 attempt hit a retryable conflict when the caller's budget had no room left for a replay. Nothing \
                 was written. This is a load signal, not a contention signal: reduce load, move the store off a \
                 spinning disk or raise `statement_timeout`, then resend.\n\
                 10. `integrity_verdict` other than `pass`: preserve the run's store and report, record \
                 `run_id`, `workload_seed`, `source_commit`, and reproduce with the same `HANDSHAKE_SWARM_SEED` \
                 before changing code.",
            ),
        ],
        anchors: vec![
            page_link("embedded-store-recovery"),
            page_link("atelier-storage-authority"),
            page_link("startup-and-run-commands"),
            page_link("state-recovery-guide"),
        ],
    }
}

fn page_state_recovery_guide() -> NewUserManualPage {
    NewUserManualPage {
        slug: "state-recovery-guide".into(),
        title: "State Recovery — Compaction, Interruptions, Failed Builds, Validation Reentry"
            .into(),
        page_kind: "state_recovery",
        audience: "model",
        spec_anchors: vec!["10.15.8".into(), "2.3.13.11".into()],
        sections: vec![
            section(
                "recovery",
                "After session compaction (no chat memory)",
                "Chat history is NOT state. Recover from product authority:\n\n\
                 1. `GET /usermanual/pages/manual-toc` — re-learn the surface map (this manual \
                 is the bootstrap surface; anonymous reads allowed).\n\
                 2. Re-read your task contract (WP/MT JSON under `.GOV/task_packets/...`) — it \
                 is the binding scope, not your recollection.\n\
                 3. Replay your receipts: every write you made left an EventLedger receipt \
                 (`kernel_event_ledger`); correlation/session ids reconstruct what happened.\n\
                 4. Check repair queues ([[repair-queues-and-staleness]]) for work your \
                 interruption orphaned.",
            ),
            section(
                "recovery",
                "After an interrupted microtask",
                "1. `git -C <worktree> log --oneline -5` and `git status --short` — what landed \
                 vs what is uncommitted.\n\
                 2. Re-run the MT's scoped test target (named in the MT contract) — GREEN means \
                 the closure unit may already hold; RED names the next edit.\n\
                 3. Lifecycle evidence in the MT JSON records the last proven state — trust the \
                 recorded evidence over memory.\n\
                 4. Never re-do a write blindly: check for its receipt first (idempotency keys \
                 make safe re-runs explicit).",
            ),
            section_with_json(
                "recovery",
                "Parallel swarm operation and recovery",
                "Parallel local/cloud agents recover from the embedded SurrealDB/EventLedger swarm \
                 surface, not from chat history or UI state. Use the live runtime symbols as the \
                 recovery map. No route or product action calls the functions for claims, handoffs, checkpoints, recovery \
                 and indexing leases yet, so in this version those records stay empty:\n\n\
                 - `AgentLaneIdentity` names the lane, actor, provider attribution, and \
                 capability set.\n\
                 - `claim_work_surface` acquires or holds worktree/workspace/rich-document \
                 claims; expired claims are reclaimed before a new owner resumes.\n\
                 - `record_role_mailbox_handoff` records validator/operator handoff state \
                 (`progress`, `pass`, `fail`) with mailbox thread/message ids.\n\
                 - `resolve_backend_navigation_quiet` resolves backend navigation commands \
                 without foreground windows and records quiet background work.\n\
                 - `record_checkpoint` writes restartable recovery checkpoints; \
                 `recover_from_checkpoint` verifies the payload hash before emitting a recovery \
                 receipt.\n\
                 - `enqueue_indexing_lease` / `try_acquire_indexing_lease` serialize parallel \
                 index writers per scope; queued writers promote before newcomers after stale \
                 lease reclaim.\n\
                 - `record_quiet_background_work` records no-window/no-focus quiet work receipts.\n\
                 - `project_swarm_dashboard` projects claims, handoffs, checkpoints, recovery \
                 receipts, indexing leases, and quiet work into a bounded dashboard view.\n\
                 - `build_handoff_compression_template` creates a bounded resume template from \
                 existing checkpoint authority; it is a projection, not a second authority.\n\n\
                 Negative recovery proofs to cite before marking swarm work ready: \
                 `mt223_interrupted_indexing_start_failure_leaves_no_swarm_or_kir_receipts`, \
                 `mt223_quiet_receipt_failure_rolls_back_index_run_and_lease`, \
                 `mt223_stale_indexing_lease_enqueue_does_not_leapfrog_queued_writer`, and \
                 `mt223_restart_after_close_reopen_reconstructs_swarm_state_from_surrealdb`. These \
                 prove false receipts are not emitted, queue order survives stale reclaim, and \
                 a fresh embedded SurrealDB store can reconstruct state from durable authority alone.",
                json!({
                    "runtime_symbols": [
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
                        "build_handoff_compression_template"
                    ],
                    "negative_case_tests": [
                        "mt223_interrupted_indexing_start_failure_leaves_no_swarm_or_kir_receipts",
                        "mt223_quiet_receipt_failure_rolls_back_index_run_and_lease",
                        "mt223_stale_indexing_lease_enqueue_does_not_leapfrog_queued_writer",
                        "mt223_restart_after_close_reopen_reconstructs_swarm_state_from_surrealdb"
                    ],
                    "authority": [
                        "embedded SurrealDB",
                        "kernel_event_ledger",
                        "knowledge_agent_worktree_claims",
                        "knowledge_agent_role_mailbox_handoffs",
                        "knowledge_agent_state_recovery_checkpoints",
                        "knowledge_agent_recovery_receipts",
                        "knowledge_parallel_indexing_lease_queue",
                        "knowledge_agent_quiet_background_work"
                    ]
                }),
            ),
            section(
                "recovery",
                "After a failed build",
                "1. Re-run the SCOPED build: `cargo test -p handshake_core --features test-utils \
                 --test <target>` (one cargo invocation at a time; lock waits under a shared \
                 target dir are normal — never kill a peer's build).\n\
                 2. Read the FIRST compile error; later errors usually cascade.\n\
                 3. If the failure names a missing table, compare the exact declarative catalog in \
                 `storage/surreal/schema.surql` with the live structured catalog fingerprint.\n\
                 4. An embedded SurrealDB availability failure is not a pass — repair the configured store path.",
            ),
            section(
                "recovery",
                "Validation reentry",
                "1. `GET /usermanual/freshness` — the manual-vs-product drift verdicts.\n\
                 2. Re-run the surface's fixture tests (negative paths must stay red-on-defect).\n\
                 3. Cite receipts + test names + counts in the validation evidence; validator \
                 verdicts advance only on runtime proof, not status text (DEC-007).",
            ),
        ],
        anchors: vec![
            page_link("repair-queues-and-staleness"),
            page_link("manual-toc"),
            page_link("backend-navigation-and-identity"),
            page_link("quickstart-state-recovery"),
            route_anchor("GET", "/usermanual/freshness"),
        ],
    }
}

fn page_kernel_write_governance() -> NewUserManualPage {
    // Deterministic import of the kernel002 no-context manual topics
    // (UMMIG-002): the legacy typed struct remains the seed source until the
    // acceptance-run consumers migrate.
    let kernel_manual = kernel002_no_context_model_manual();
    let mut sections = vec![section(
        "purpose",
        "Why this page exists",
        "Models that WRITE through kernel-governed paths (write boxes, promotions, CRDT \
         workspaces, action catalog) follow the Kernel002 write-governance manual. This page is \
         the canonical UserManual home of those topics (imported deterministically from the \
         legacy `kernel002-no-context-model-manual-v1`; see [[legacy-model-manual-bridge]]).",
    )];
    for kernel_section in kernel_manual.sections {
        sections.push(section_with_json(
            "workflows",
            kernel_section.title,
            &kernel_section
                .instructions
                .iter()
                .map(|line| format!("- {line}\n"))
                .collect::<String>(),
            json!({ "instructions": kernel_section.instructions }),
        ));
    }
    NewUserManualPage {
        slug: "kernel-write-governance".into(),
        title: "Kernel Write Governance (Kernel002 Topics)".into(),
        page_kind: "workflow",
        audience: "model",
        spec_anchors: vec!["10.15.8".into()],
        sections,
        anchors: vec![page_link("legacy-model-manual-bridge")],
    }
}

fn page_cloud_model_access() -> NewUserManualPage {
    NewUserManualPage {
        slug: "cloud-model-access".into(),
        title: "Cloud Model Access — Subscription Plans And BYOK Keys".into(),
        page_kind: "surface_guide",
        audience: "model_and_operator",
        spec_anchors: vec!["2.3.13.11".into(), "10.15.8".into()],
        sections: vec![
            section(
                "purpose",
                "What this surface is",
                "The operator configures cloud model access from Settings > Cloud Models (MT-015). Two \
                 paths exist:\n\n\
                 - SUBSCRIPTION PLAN (primary): log in with a provider's OWN official CLI (Claude Code, \
                 GPT/Codex) via the official CLI bridge. Handshake stores NO credential for this path — \
                 the session lives in the provider's CLI. On Windows, status runs only against the same \
                 pinned, launchable executable graph through the attached Job-contained sandbox. Only \
                 recognized provider grammar from a successful status command can produce `logged_in` \
                 or `logged_out`; unsupported expiry detection, \
                 API-key/agent auth modes, a missing/non-launchable CLI, timeout, or unrecognized output \
                 reports `unavailable` rather than guessing. Non-Windows probing is fail-closed \
                 `unavailable` until an equivalent process-tree-contained adapter exists. The row provides \
                 an operator-initiated 'Log in…' button. The first click opens an in-app \
                 confirmation stating that the login runs INSIDE Handshake; only `Start login` calls the \
                 backend-owned launch endpoint. The backend uses the same pinned executable graph and \
                 fixed `claude auth login` or `codex login` argv, and runs it under a Handshake-hosted \
                 pseudo-terminal — NOT in a new OS console. No window is created and no foreground or \
                 Z-order change occurs (HBR-QUIET-001), while the provider's interactive device/OAuth \
                 prompt is still readable and answerable in the in-app login panel that opens under the \
                 provider row. The GUI performs no shell or PATH resolution, receives no executable path, \
                 argv, or child pid, and provider response data is never interpolated into a command.\n\
                 Handshake preserves the provider-owned CLI profile/configuration: `claude auth status --json` \
                 and `codex login status` inspect the same profiles used by those official login commands, \
                 including the configured `CODEX_HOME`. The folder variables `CODEX_HOME`, `CLAUDE_CONFIG_DIR` \
                 and `GEMINI_CLI_HOME` are passed on when they are set. API-key/token environment variables are not inherited \
                 across this boundary, so Operator credentials are never required or substituted for the \
                 subscription session.\n\
                 - BYOK (available, not required): paste an Anthropic or OpenAI API key. The key is \
                 stored ONLY in the OS keychain (Windows Credential Manager / macOS Keychain / Linux \
                 Secret Service). It is NEVER written to logs, the Flight Recorder, the EventLedger, the \
                 workspace-settings blob, or any plaintext store. A Remove control rotates/clears it.\n\n\
                 Gemini is NOT offered (its CLI is being discontinued).",
            ),
            section(
                "inputs_outputs",
                "Backend routes (models)",
                "A model configures the same access over HTTP:\n\n\
                 - `GET /model-access/providers` — non-secret enumeration: each provider's \
                 `configured` / `unavailable` status (a missing key is `unavailable`, never an error), \
                 each CLI bridge's typed `logged_in` / `logged_out` / `expired` / `unavailable` auth \
                 status, the CLI-bridge login commands, and the explicit `excluded: [\"gemini\"]` list. This is \
                 what the operator model-picker lists. When the check of the providers itself breaks, the \
                 list still comes, with nothing available; when the store fails during the rights check, \
                 after the login step, the answer is 500 `internal_error`. `expired` remains a typed presentation state for a \
                 future exact provider signal; production never infers it from free text. The picker \
                 enables a CLI row only when the exact same provider has both a registered launch builder \
                 and `logged_in`; every other state remains visible but disabled.\n\
                 - `PUT /model-access/byok/{provider}/key` with body `{\"api_key\": \"…\"}` — store a \
                 BYOK key in the OS keychain. The response carries only non-secret status; the key is \
                 never echoed. `{provider}` is `anthropic` or `openai`; any other id (including \
                 `gemini`) returns 404 `provider_not_offered`.\n\
                 - `DELETE /model-access/byok/{provider}/key` — remove / rotate a key (idempotent).\n\n\
                 - `POST /model-access/cli-bridge/{provider}/login` — after operator confirmation, \
                 ask the backend to START the same provider's already-pinned login graph as an IN-APP \
                 pseudo-terminal session. No OS console window is opened and nothing is raised to the \
                 foreground. The response is a login-session snapshot: `session_id` (backend-generated), \
                 `provider`, typed `status`, the provider's own `transcript`, `transcript_truncated`, \
                 `exit_code`, `elapsed_ms`, and `remaining_ms`. No executable path, argv, environment, or \
                 child pid crosses the boundary.\n\
                 - `GET /model-access/cli-bridge-login/{session}` — poll one login session. `status` is \
                 one of `pending` (started, provider has printed nothing yet), `awaiting_input` (provider \
                 has printed output and the process is still running), `succeeded` (exit 0), `failed` \
                 (non-zero exit), `timed_out` (the bounded window elapsed and Handshake terminated the \
                 process), or `cancelled` (operator stopped it). `transcript` is the provider's own \
                 terminal output with ANSI control sequences stripped; it is memory-only and is never \
                 logged, traced, recorded to the Flight Recorder / EventLedger, or persisted.\n\
                 - `POST /model-access/cli-bridge-login/{session}/input` with body `{\"input\": \"…\"}` — \
                 deliver ONE operator answer (a device code, a `y`/`n`, an account choice) to the login \
                 process's stdin. A carriage return is appended by the backend. 409 \
                 `cli_login_session_finished` when the session already reached a terminal status.\n\
                 - `POST /model-access/cli-bridge-login/{session}/cancel` — terminate the login process \
                 and evict the session.\n\
                 - 404 `cli_login_session_not_found` for any unknown or already-evicted session id.\n\n\
                 There is no route to read a stored key back out over HTTP.",
            ),
            official_cli_configuration_section(),
            section(
                "safety",
                "Cloud consent / export posture is explicitly NOT WIRED",
                "The Cloud Models section exposes this missing capability truthfully instead of \
                 inventing an allow/deny state. The first line (`settings.cloud.consent.line`) says that a job \
                 which needs your permission for a cloud model stops and stands in the tab `Jobs`, and that a \
                 cloud model is chosen in Operator Chat. The nodes named here are in the closed fold \"Details\" \
                 (`settings.cloud.consent.details`); open it first. `settings.cloud.consent.status` is the \
                 stable summary node. Each configured provider lane exposes \
                 `settings.cloud.consent.{provider}.posture`; its visible token is `NOT WIRED`, because \
                 production `CloudLaneObservability.consent` is currently `None` and no consent \
                 mutation route exists. These are read-only status nodes, not controls. Do not infer \
                 consent from configured credentials or CLI login status. Recovery: use only a \
                 workflow whose real consent authority is available; otherwise the cloud export \
                 remains unavailable. Diagnostic posture: Tier-1 Flight Recorder/EventLedger records \
                 actual cloud-access and denial events when an authority exists, while Tier-2 \
                 internal_diagnostics and Tier-3 Palmistry remain observers and cannot manufacture \
                 consent.",
            ),
            section(
                "navigation",
                "Reaching the surface: modal or detached window (Argus targeting)",
                "Settings is opened from `HELP` then `Open Settings…` (`menu.help.settings`), from the \
                 command palette action `settings.open`, or by setting `settings_open = true`. The \
                 surface then renders in ONE of two mutually exclusive hosts — never both at once, so a \
                 driver never has to disambiguate a double UI:\n\n\
                 1. DOCKED (default): a modal in the MAIN window. Argus `window_id` is `main`; the \
                 surface root is the AccessKit node `settings.dialog` (`Role::Dialog`, modal). All \
                 controls listed above (`settings.cloud.*`, `settings.theme`, `settings.search`, \
                 `settings.list`, `settings.section.*`, `settings.close`) live in this window.\n\
                 2. DETACHED: its own OS window, entered by clicking `settings.popout` in the modal \
                 header. Argus `window_id` is `popout-settings`; the OS title is `Handshake – Settings` \
                 (en dash); the window root is the AccessKit node `popout-window-settings` \
                 (`Role::Window`). The detached window is enumerated by `argus.list_windows` from the \
                 moment it is created (before its first published snapshot, `revision` 0), so a driver \
                 polls one canonical surface instead of guessing viewport timing. `argus.inspect`, \
                 `argus.click`, `argus.set_value`, and `screenshot` all take that `window_id`; the \
                 shell records the detached window's OS window handle under it, so a capture grabs THAT \
                 exact window instead of matching by title.\n\n\
                 The SAME sections and the SAME control author_ids render in both hosts (one render \
                 path), so an inspect/set/click script written against the modal works unchanged \
                 against the detached window once the `window_id` is switched. The one deliberate \
                 difference is the root node, and it is the signal for WHICH host is live: while \
                 detached, `settings.dialog` is ABSENT and `popout-window-settings` is present; while \
                 docked, the reverse. The detached header adds `settings.redock` (return to the modal, \
                 settings stays open); its `settings.close` control and the window's OS close button \
                 close settings outright, after which a re-open comes back as the modal.\n\n\
                 COMPLETING AN OFFICIAL-CLI LOGIN IN-APP (MT-015, HBR-QUIET-001). The interactive \
                 login never opens an OS console. The backend runs the provider's own fixed login \
                 argv inside a Handshake-hosted pseudo-terminal, and the whole exchange happens \
                 in the login panel that opens under the provider row in Settings > Cloud Models. \
                 Every control carries a stable per-provider author_id, so Argus (or any \
                 out-of-process driver) can read the provider's prompt and answer it without a \
                 window, a screen scrape, or a focus change:\n\n\
                 1. Click `settings.cloud.cli.{provider}.login` ('Log in…'). An in-app \
                 confirmation appears; `settings.cloud.cli.{provider}.login.confirm` \
                 ('Start login') calls the backend, `settings.cloud.cli.{provider}.login.cancel` \
                 backs out. Nothing is launched until the confirm control is clicked.\n\
                 2. Read the provider's own output from \
                 `settings.cloud.cli.{provider}.login.transcript`, and the typed session state \
                 from `settings.cloud.cli.{provider}.login.state`.\n\
                 3. Type the device code or answer into \
                 `settings.cloud.cli.{provider}.login.input` and click \
                 `settings.cloud.cli.{provider}.login.send`. One answer is delivered to the login \
                 process's stdin per send; the backend appends the carriage return.\n\
                 4. `settings.cloud.cli.{provider}.login.stop` terminates the login process and \
                 evicts the session; `settings.cloud.cli.{provider}.login.close` closes the panel \
                 without abandoning a running child (the backend session owns it through the \
                 process ledger and its bounded window).\n\n\
                 `{provider}` is the same provider id used by the routes above (`claude`, \
                 `codex`). Recovery when a driver cannot find these nodes: the panel only renders \
                 while a login session exists for that provider — start one with the confirm \
                 control first, and target the `main` window unless Settings is detached, in \
                 which case target `popout-settings`.\n\n\
                 Quiet-mode posture (HBR-QUIET-001): the detached window is created with \
                 `with_active(false)`, so popping Settings out never raises the window to the \
                 foreground or steals keyboard focus from the operator or from another agent's window. \
                 Recovery: if `popout-settings` is not listed, the surface is docked (or closed) — \
                 target `main` and, if needed, click `settings.popout` to detach it again; a stale \
                 `popout-settings` handle can never be captured, because re-dock/close unregister the \
                 window and forget its recorded OS handle in the same step.",
            ),
            section(
                "safety",
                "Consent boundary + failure modes",
                "- Saving a BYOK key creates NO ConsentReceipt and NO ConsentGate approval. Configuring \
                 access is not consenting to a cloud send: a cloud lane launch still needs its own \
                 consent (see [[model-lane-cloud-projection-consent]]).\n\
                 - The key round-trips OUT of the keychain only for the cloud backend to use it as the \
                 provider's Authorization bearer token; it appears nowhere else.\n\
                 - 400 `empty_api_key` — a blank key is rejected and not stored.\n\
                 - 404 `provider_not_offered` — an unknown or excluded provider id (e.g. `gemini`).\n\
                 - 503 `keychain_unavailable` — the OS keychain feature is disabled; Handshake REFUSES \
                 to persist a cloud key rather than fall back to any plaintext store.\n\n\
                 IN-APP CLI LOGIN — failure modes and recovery:\n\
                 - 503 `cli_login_unavailable` — the provider CLI is not registered/pinned, or the host \
                 is not Windows (the attached login lifecycle is Windows-only today). Recovery: register \
                 the provider CLI so the launch builder pins it, then retry.\n\
                 - 500 `cli_login_launch_failed` — the pinned executable graph changed after \
                 registration, the process-ledger START could not be made durable, or the PTY could not \
                 be opened. The child is killed and reaped before the error returns, so no orphan \
                 survives. Recovery: re-register the CLI and retry.\n\
                 - `status: timed_out` — the login was left unanswered past its bounded window \
                 (`CLI_LOGIN_SESSION_MAX_LIFETIME`). Handshake terminated the process and recorded the \
                 matching process-ledger STOP. Recovery: click `Log in…` again.\n\
                 - `status: failed` — the provider's own login exited non-zero. Read the transcript in \
                 the panel for the provider's message; Handshake does not interpret it.\n\
                 - The login panel closing (or Settings closing) does NOT leak the child: the backend \
                 session owns the process through the process ledger and its bounded window, and a new \
                 `Log in…` for the same provider cancels its predecessor, so repeated clicks cannot \
                 accumulate login children (HBR-QUIET-003).\n\
                 - Handshake never captures, parses, or stores the credential the provider's login \
                 establishes; the operator's typed answer goes to the child's stdin and nowhere else.",
            ),
            section(
                "run_commands",
                "Behavior matrix + proof targets",
                 "MT-015 cloud model access coverage is tracked by \
                 `cloud_model_access_behavior_coverage_matrix()` and verified by \
                 `cloud_model_access_manual_coverage_tests::cloud_model_access_behaviors_have_manual_coverage_without_legacy_database`, \
                 which reads the canonical compiled UserManual corpus and creates no durable test state. The \
                 behavior matrix rows are \
                 `wp1.cloud_access.providers_enumeration`, `wp1.cloud_access.byok_store`, \
                 `wp1.cloud_access.byok_delete`, `wp1.cloud_access.secret_leak_guard`, \
                 `wp1.cloud_access.settings_argus`, and `wp1.cloud_access.cli_bridge_login`. \
                 These rows are `NOT_APPLICABLE-with-reason` for internal_diagnostics and Palmistry \
                 because Settings/keychain configuration is not a ModelLane runtime tier; the \
                 authority is the model-access HTTP route, the OS keychain leak proof, and the native \
                 Argus AccessKit tree.\n\n\
                 HBR-INT-009 diagnostic posture for the in-app CLI-bridge login (recorded, never \
                 silently skipped):\n\
                 - Tier 1 Flight Recorder / EventLedger: WIRED through the process ledger. Starting the \
                 login reserves a lifecycle and writes a durable START row (role \
                 MODEL_ACCESS_CLI_LOGIN, wp_id WP-1, mt_id MT-015, reclaim_key \
                 model-access-cli-login-{pid}); the watcher writes the matching STOP row on exit, \
                 cancel, or bounded-window expiry. The non-authoritative live console tee carries only \
                 the provider id and the backend-generated session id — never the transcript, never key \
                 material.\n\
                 - Tier 2 internal_diagnostics: DEFERRED-with-reason. The tier itself IS present in this \
                 worktree (`handshake_native::internal_diagnostics`); what is deferred is this login \
                 session's use of it — the CLI-bridge login path emits no diagnostic event into the \
                 native producer, so login-session health does not reach the Problems projection. \
                 Follow-up: register the login session's status transitions as diagnostic events.\n\
                 - Tier 3 Palmistry: DEFERRED-with-reason. The external out-of-process watcher IS \
                 present in this worktree (`sandbox::palmistry_watcher`, `api::palmistry`); what is \
                 deferred is registering the login CHILD under a tracker, so an abandoned login is not \
                 yet observable when Handshake itself freezes. Until then the bounded session window \
                 plus the process-ledger START/STOP pair are the only reclaim authority.\n\n\
                 Exact backend route proof targets: `model_access_route_tests::put_store_returns_200_and_never_echoes_the_key`; \
                 `model_access_route_tests::delete_byok_key_is_idempotent_and_updates_status`; \
                 `model_access_route_tests::get_providers_reflects_configured_and_excludes_gemini`; \
                 `model_access_route_tests::cli_bridge_typed_status_wire_mapping_excludes_account_fields_and_gemini`; \
                 `model_access_route_tests::cli_login_route_returns_only_backend_owned_launch_handle`; \
                 `model_access_route_tests::cli_login_session_is_pollable_typeable_and_cancellable`; \
                 `model_access_route_tests::unknown_cli_login_session_is_404_on_poll_input_and_cancel`; \
                 `model_access_route_tests::put_empty_key_is_400`; \
                 `model_access_route_tests::put_gemini_is_404_excluded`; \
                 `model_access_route_tests::keychain_unavailable_is_503`. These cover \
                 `GET /model-access/providers`, `PUT /model-access/byok/{provider}/key`, \
                 and `DELETE /model-access/byok/{provider}/key` without touching the host keychain. \
                 The route auth-status test proves typed wire reduction only. Production parser/process \
                 proof is separate: `access_config::tests::official_auth_status_parsing_uses_exact_subscription_grammar_and_never_returns_output`, \
                 `official_cli_bridge::tests::auxiliary_auth_status_runner_is_job_contained_bounded_and_zeroizes_canary_output` \
                 (Windows), and `operator_chat_route_tests::logged_in_cli_requires_matching_registered_launch_builder`.\n\n\
                 Exact backend leak proof target: \
                 `cloud_byok_access_config_leak_tests::byok_canary_key_never_leaks_and_round_trips_only_through_os_keychain`. \
                 It uses a real `OsKeychainSecretsVault`, proves the key round-trips only for provider \
                 use, and checks logs / Flight Recorder-adjacent tracing / audit rows / Debug output / \
                 HTTP bodies for the canary.\n\n\
                 Exact native Argus proof targets: \
                 `test_cloud_models_settings_argus::cloud_models_controls_are_addressable_and_gemini_is_never_offered`; \
                 `test_cloud_models_settings_argus::typing_and_saving_a_byok_key_clears_the_ui_buffer`; \
                 `test_cloud_models_settings_argus::cloud_models_key_entry_renders_when_backend_unreachable`; \
                 `test_cloud_models_settings_argus::typed_byok_key_is_wiped_from_egui_memory_after_close`; \
                 `test_cloud_models_settings_argus::cli_bridge_auth_status_renders_all_three_states_for_claude_and_codex`; \
                 `test_cloud_models_settings_argus::cli_bridge_login_records_the_official_command_without_stealing_focus`; \
                 `test_cloud_models_settings_argus::in_app_login_panel_renders_the_provider_prompt_and_routes_the_typed_answer`; \
                 `test_cloud_models_settings_argus::login_confirmation_never_promises_a_new_terminal_or_focus_change`. \
                 These prove stable AccessKit IDs and rendering for the three typed UI states; they do not \
                 claim live provider expiry detection. They also prove no Gemini row, static BYOK fallback when the backend \
                 is unreachable, UI key-buffer wiping, an addressable in-app login confirmation, \
                 fixed provider-owned CLI login command vectors without a login child in the \
                 headless test shell, and that the in-app login panel renders the provider's own prompt \
                 and routes the operator's typed answer back to the running login session.\n\n\
                 Exact quiet-mode negative proof targets (Windows): \
                 `cli_bridge_login_quiet_tests::in_app_cli_login_creates_no_new_visible_window_and_no_foreground_change` \
                 drives the REAL LiveCliSpawner login launch with the live Win32 \
                 WINEVENT_SYSTEM_FOREGROUND hook (`FocusAuditHandle`) installed, and fails if the \
                 launch produces any Handshake-owned foreground event or any newly created visible \
                 top-level window. `cli_bridge_login_quiet_tests::no_backend_spawn_site_creates_a_console_window` \
                 is a source audit over the whole backend tree that fails the build if a \
                 console-creating process creation flag reappears at any spawn site.\n\n\
                 Exact detached-Settings-window proof targets (native, same-shell AccessKit): \
                 `test_cloud_models_detached_settings_argus::detached_settings_window_renders_all_cloud_access_controls_with_stable_author_ids`; \
                 `test_cloud_models_detached_settings_argus::detached_settings_renders_cli_auth_status_state_for_all_three_states`; \
                 `test_cloud_models_detached_settings_argus::detached_settings_renders_byok_configured_and_unavailable_states`; \
                 `test_cloud_models_detached_settings_argus::byok_key_never_appears_as_author_id_or_label_in_the_detached_tree`; \
                 `test_cloud_models_detached_settings_argus::detached_settings_cli_login_is_operable_via_accesskit_without_stealing_focus`; \
                 `test_cloud_models_detached_settings_argus::screenshot_capture_target_resolves_the_detached_settings_window_by_stable_id` \
                 (exact command: `cargo test --target-dir ..\\Handshake_Artifacts\\handshake-cargo-target \
                 --manifest-path src/frontend/handshake_native/Cargo.toml --test \
                 test_cloud_models_detached_settings_argus \
                 detached_settings_window_renders_all_cloud_access_controls_with_stable_author_ids -- --exact`). \
                 They detach Settings in-process and prove that the detached tree has the \
                 `popout-window-settings` root (`Role::Window`, title `Handshake – Settings`) while the modal's \
                 `settings.dialog` root does not render, that `popout-settings` is registered as an Argus window \
                 beside `main`, that every `settings.cloud.*` control stays addressable there, that the three CLI \
                 login states and the configured and unconfigured BYOK states render, that a typed key never \
                 appears in an ID or label, that the login click opens the confirmation before anything is \
                 launched, and that a stale window handle falls back to title matching for screenshots. They do \
                 not click `settings.popout`, and they do not cover re-dock, closing the detached window or a \
                 repeated `OpenSettings`.\n\n\
                 Honest headless scope: kittest embeds immediate viewports (`embed_viewports() == true`), so no \
                 second top-level OS window exists in those tests.\n\n\
                 The live proof of detach and re-dock is \
                 `test_argus_production_socket_live_surfaces::mt021_production_settings_consent_concurrency_and_console_main_detached`: \
                 through the production Argus socket it clicks `settings.popout`, waits for `popout-settings`, \
                 reads and captures the detached window, clicks `settings.redock` and waits until that window is \
                 gone. It is ignored by default because it opens native windows and needs the backend, Palmistry, \
                 `HANDSHAKE_ARGUS_LIVE_BACKEND_READY=1` and a shared `HANDSHAKE_DIAGNOSTICS_DIR`. It cannot pass yet, \
                 because it demands durable Argus receipts and those are not written yet. No test covers \
                 a native title-bar close.",
            ),
        ],
        anchors: vec![
            page_link("model-lane-cloud-projection-consent"),
            page_link("permissions-and-safety"),
            route_anchor("GET", "/model-access/providers"),
            route_anchor("PUT", "/model-access/byok/:provider/key"),
            route_anchor("DELETE", "/model-access/byok/:provider/key"),
            route_anchor("POST", "/model-access/cli-bridge/:provider/login"),
            route_anchor("GET", "/model-access/cli-bridge-login/:session"),
            route_anchor("POST", "/model-access/cli-bridge-login/:session/input"),
            route_anchor("POST", "/model-access/cli-bridge-login/:session/cancel"),
            spec_anchor("2.3.13.11"),
            spec_anchor("10.15.8"),
        ],
    }
}

fn page_wp1_orchestration_console() -> NewUserManualPage {
    surface_page(
        "wp1-orchestration-console",
        "WP-1 Live Orchestration Debug Console",
        SurfaceGroup::Wp1OrchestrationConsole,
        "A live, NON-AUTHORITATIVE debug console for WP-1 orchestration diagnostics, streamed over \
         Server-Sent Events so swarm-lane/message activity (MT-008), operator-chat launch activity \
         (MT-012), and cloud-access/CLI-bridge login (MT-015) are observable and provable HEADLESSLY \
         from a live text stream — no pop-out window screenshot required.\n\n\
         Connect with `GET /wp1/diagnostics/console/stream` (`Accept: text/event-stream`). On connect \
         the endpoint replays the bounded recent history, then follows the live tail. Each event is a \
         `hsk.wp1_console_entry@1` record with fields: `seq` (contiguous, subscriber-local \
         visible sequence; never a global producer count), \
         `ts_unix_ms`, `severity` (`debug|info|warn|error`), `category` (`model_lane_launch`, \
         `model_lane_status`, `model_invocation`, `resource`, `breaker`, `lease` (no event from the core \
         backend at present), `spawn_rejected`, \
         `promotion`, `cloud_access`, `process`, `pane`, `system`), `subject`, `detail`, and optional \
         `trace_id`.",
        vec![
            section(
                "navigation",
                "Headless usage",
                "Read the stream headlessly as below. The native console pane shows the same stream: \
                 OPERATOR > Open Console (`menu.models.wp1-orchestration-console`) opens it; no module tab or \
                 Settings control does.\n\n\
                 No-context probe (curl):\n\n\
                 `curl -N -H \"x-hsk-session-token: <session token>\" -H \"x-hsk-channel-binding-token: \
                 <channel token>\" http://127.0.0.1:37501/wp1/diagnostics/console/stream`\n\n\
                 Only the signed-in session that the workspace is mounted for may open the stream; the \
                 native shell sends its own. The tokens travel in headers and never in the URL. While a \
                 workspace is mounted, every other caller gets the constant 403 \
                 `HSK-403-PROTECTED-RESOURCE`; while none is, every caller gets 503 with code \
                 `workspace_activation_required`. The stream ends within \
                 about 1 second after logout, a revocation or an unmount, and about 6, at most about 11 \
                 seconds after the session expires; nothing published after that is delivered.\n\n\
                 `-N` disables buffering so events print as they arrive. Launch a local model with an \
                 engine profile (`POST /operator-chat/launch`) and watch `model_lane_launch` / `model_lane_status` \
                 / `model_invocation` entries stream in. The native shell tails the SAME endpoint into \
                 the live console pane (reusing the debug-console widget with a category filter and \
                 auto-follow). Global lag counts are deliberately suppressed because they could \
                 reveal activity outside the subscriber's exact scope. If a subscriber falls \
                 behind, reconnect for bounded scoped replay and use Flight Recorder/EventLedger \
                 for durable completeness.",
            ),
            section(
                "safety",
                "Authority posture",
                "This console is a DISPLAY/STREAM buffer only. It is an ADDITIONAL, best-effort tee of \
                 WP-1 orchestration events — it is NEVER the durable authority. The authoritative record \
                 of every event remains embedded SurrealDB/EventLedger plus the Flight Recorder; dropping, \
                 lagging, or closing this stream never affects durable state. The tee is composed AFTER \
                 the durable Flight Recorder sink (see the swarm coordinator fanout), so the durable \
                 emission and its terminal-persistence guarantees are undisturbed.",
            ),
        ],
        vec![
            page_link("model-lane-diagnostics"),
            page_link("model-lane-navigation"),
            page_link("operator-chat-launch"),
        ],
        vec!["2.3.13.11".into(), "10.15.8".into()],
    )
}

fn page_external_compat_engine_import() -> NewUserManualPage {
    NewUserManualPage {
        slug: "external-compat-engine-import".into(),
        title: "External-Compat Engine Import — Offline Registration, Never A Swarm Lane".into(),
        page_kind: "surface_guide",
        audience: "model_and_operator",
        spec_anchors: vec!["2.3.13.11".into(), "10.15.8".into()],
        sections: vec![
            section(
                "purpose",
                "What this surface is",
                "`ProviderKind::ExternalCompat` (wire label `external_compat`) is the RETAINED, \
                 NON-AUTHORITATIVE OpenAI-compatible compat lane. It lets an Operator point \
                 Handshake at an ALREADY-RUNNING local OpenAI-compatible HTTP endpoint that \
                 Handshake does NOT own, start, supervise, or reclaim.\n\n\
                 It is an OFFLINE REGISTRATION, not a Handshake-managed model runtime. The \
                 authoritative local lane is the embedded ModelRuntime (Candle CPU baseline by \
                 default, llama.cpp opt-in). `HANDSHAKE_LLM_PROVIDER` defaults to \
                 `local_runtime`; there is no daemon auto-detect and no daemon fallback anywhere \
                 on the boot path. When no local model is configured, boot fails CLOSED to \
                 `DisabledLlmClient::completion` — it NEVER silently selects this compat lane.\n\n\
                 Every external-compat registration must carry a signed \
                 `ExternalEngineImportRecord` with four fields: `endpoint_url`, \
                 `openai_compatible`, `operator_signed_at_utc`, `operator_signature`. \
                 `ExternalEngineImportRecord::new` rejects an empty signature and a \
                 non-loopback endpoint at construction time.",
            ),
            section(
                "inputs_outputs",
                "Inputs and outputs",
                "Environment inputs read by `ProviderRegistry::from_env`:\n\n\
                 - `HANDSHAKE_LLM_PROVIDER=openai_compat` — selects this lane (default is \
                 `local_runtime`).\n\
                 - `OPENAI_COMPAT_BASE_URL` — required.\n\
                 - `OPENAI_COMPAT_MODEL` — required.\n\
                 - `OPENAI_COMPAT_TIER` in {`local`, `cloud`} — default `cloud`.\n\
                 - `OPENAI_COMPAT_API_KEY_ENV` — optional name of the env var holding the key; \
                 falls back to `OPENAI_API_KEY`.\n\n\
                 Runtime inputs on the registration path: a `LoadSpec` whose `provider` is \
                 `ProviderKind::ExternalCompat`, whose `engine_origin` is the endpoint URL, and \
                 whose `external_engine_import` carries the signed record. Validation runs \
                 through `LocalModelAdapterInvariant::validate`, which delegates to \
                 `EngineOriginValidator::validate_load_spec`.\n\n\
                 Enforced invariants (all typed, all fail-closed):\n\n\
                 1. The endpoint scheme must be `http` or `https`.\n\
                 2. The endpoint host must be `localhost` or a loopback IP — remote engines are \
                 refused.\n\
                 3. `LoadSpec.engine_origin` must parse to EXACTLY the record's `endpoint_url`.\n\
                 4. `openai_compatible` must be `true`.\n\
                 5. The operator signature timestamp must not be in the future and must be no \
                 older than the validator's signature max age (30 days by default).\n\n\
                 Output: a `LocalModelAdapterInvariant` whose `provider` is \
                 `ProviderKind::ExternalCompat` and whose `owned_process_engine_kind` is `None` \
                 — the deliberate encoding of \"Handshake owns no process for this lane\". A \
                 `ProviderKind::Local` spec that carries an import record is REJECTED for the \
                 mirror-image reason.",
            ),
            section(
                "safety",
                "Why this lane is NOT swarm-spawnable",
                "Dexterity (the model-lane launch and normalisation layer) and the production \
                 session factory refuse `external_compat` at THREE independent gates. This is \
                 intentional: a swarm lane must be attributable to a Handshake-owned process in \
                 the ProcessOwnershipLedger, and an operator-owned external engine is not.\n\n\
                 1. Launch-adapter selection — \
                 `DexterityLaunchAdapterRegistry::adapter_kind_for_spawn_request` returns \
                 `ModelLaneError::InvalidInput` with the exact text \
                 \"Dexterity rejects external_compat launch bypass; use a registered Rust \
                 adapter\".\n\
                 2. Model-lane schema mapping — the spawn-provider mapping returns \
                 `ModelLaneError::InvalidInput` with the exact text \"Dexterity model-lane \
                 schema does not support external_compat provider\".\n\
                 3. Session creation — the production model-session factory returns \
                 `SwarmError::ProviderNotConfigured` with `provider = \"external_compat\"` and \
                 `detail = \"external-compat imports are offline registrations, not \
                 swarm-spawnable runtimes\"`.\n\n\
                 There is no fourth path and no override flag. A model or operator that wants \
                 parallel swarm lanes must register a Handshake-owned local runtime \
                 (`ProviderKind::Local`) or a cloud/CLI lane instead.",
            ),
            section(
                "failure_modes",
                "Failure modes",
                "All registration refusals are `ModelRuntimeError::AdapterMismatch` carrying an \
                 `expected` / `got` pair, never a panic and never a silent downgrade:\n\n\
                 - `expected: \"signed ExternalEngineImportRecord\"` — the operator signature was \
                 empty.\n\
                 - `expected: \"signed ExternalEngineImportRecord for \
                 ProviderKind::ExternalCompat\"` — the spec selected the compat provider but \
                 carried no import record.\n\
                 - `expected: \"no ExternalEngineImportRecord for ProviderKind::Local\"` — an \
                 import record was attached to a Handshake-owned local spec.\n\
                 - `expected: \"ExternalEngineImportRecord endpoint bound to \
                 LoadSpec.engine_origin\"` — the record endpoint and the spec engine origin \
                 disagree.\n\
                 - `expected: \"local OpenAI-compatible external engine endpoint\"` — the host is \
                 neither `localhost` nor a loopback IP.\n\
                 - `expected: \"local HTTP(S) external engine endpoint\"` — the scheme is not \
                 `http`/`https`.\n\
                 - `expected: \"OpenAI-compatible external engine endpoint\"` — \
                 `openai_compatible` was `false`.\n\
                 - `expected: \"non-future operator signature timestamp\"` / \
                 `expected: \"operator signature no older than N days\"` — the signature is \
                 post-dated or stale.\n\n\
                 Swarm-side refusals are covered in the safety section above. Boot-side: a \
                 missing `OPENAI_COMPAT_BASE_URL` or `OPENAI_COMPAT_MODEL` fails provider \
                 resolution rather than falling back to a daemon.",
            ),
            section(
                "recovery",
                "Recovery",
                "- Stale signature: re-sign the import with a current `operator_signed_at_utc` \
                 and re-register. Do NOT back-date.\n\
                 - Endpoint moved: update BOTH `LoadSpec.engine_origin` and the record's \
                 `endpoint_url` — they are compared for equality, so changing one is always a \
                 rejection.\n\
                 - Remote endpoint required: not supported on this lane. Use a BYOK cloud lane \
                 (see [[cloud-model-access]]) or an official-CLI lane instead.\n\
                 - \"I wanted parallel lanes\": switch the registration to a Handshake-owned \
                 local runtime and re-run the spawn; see [[model-lane-launch-adapters]].\n\
                 - Return to the authoritative default: unset `HANDSHAKE_LLM_PROVIDER` (or set \
                 it to `local_runtime`) and configure `HANDSHAKE_LOCAL_MODEL_PATH` plus \
                 `HANDSHAKE_LOCAL_MODEL_SHA256`; see [[startup-and-run-commands]].",
            ),
            section(
                "hooks",
                "HBR-INT-009 diagnostic posture",
                "- Tier-1 Flight Recorder / EventLedger: WIRED. Completions served through this \
                 lane emit a `FlightRecorderEventType::LlmInference` record carrying \
                 `trace_id`, `model_id`, token usage, prompt/response hashes, and latency. \
                 Registration refusals surface as typed \
                 `ModelRuntimeError::AdapterMismatch` returns to the caller.\n\
                 - Tier-2 internal_diagnostics: DEFERRED-with-reason. No internal_diagnostics \
                 producer is bound to the external-compat adapter path today. Because the lane \
                 is not swarm-spawnable it never opens a ModelLaneRun, so it cannot be carried \
                 by the per-run HBR-INT-009 envelope that the model-lane behaviors use. \
                 Follow-up ref: \
                 `internal-diagnostics://wp1/external-compat-engine-import/adapter-lane`.\n\
                 - Tier-3 Palmistry: NOT_APPLICABLE-with-reason for the ENGINE. Palmistry is an \
                 out-of-process watcher of Handshake-owned processes, and the external engine is \
                 operator-owned and deliberately absent from the ProcessOwnershipLedger \
                 (`owned_process_engine_kind` is `None`), so there is no Handshake process for \
                 the watcher to attribute this lane to. The Handshake app process that hosts the \
                 adapter remains covered by the ordinary app-level watcher; that coverage is \
                 about the app, not about this lane.",
            ),
        ],
        anchors: vec![
            page_link("model-lane-launch-adapters"),
            page_link("model-runtime-registry-and-loom-degrade"),
            page_link("startup-and-run-commands"),
            page_link("cloud-model-access"),
            page_link("swarm-budget-and-spawn-rejection"),
            spec_anchor("2.3.13.11"),
            spec_anchor("10.15.8"),
        ],
    }
}

fn page_swarm_budget_and_spawn_rejection() -> NewUserManualPage {
    NewUserManualPage {
        slug: "swarm-budget-and-spawn-rejection".into(),
        title: "Swarm Budget, Concurrency Caps, Circuit Breaker, And Spawn Rejection".into(),
        page_kind: "failure_recovery",
        audience: "model_and_operator",
        spec_anchors: vec!["2.3.13.11".into(), "10.15.8".into()],
        sections: vec![
            section(
                "purpose",
                "What this surface is",
                "`SwarmCoordinator::spawn_session` is THE single spawn entrypoint for parallel \
                 model lanes. It is bounded on purpose: a runaway spawn loop must be refused \
                 with a typed error and a durable event, never by draining the host.\n\n\
                 Bounds live in `RunBudget`, which is plain data so it can be snapshotted, \
                 serialised into the ledger, and asserted in tests:\n\n\
                 - `max_concurrent` — semaphore permits for RUNNING sessions.\n\
                 - `max_concurrent_cold_starts` — SIMULTANEOUS model/VM boots, bounded \
                 separately because boot/networking is the scale wall, not the running count. A \
                 boot slot is released the instant boot completes, so a running session never \
                 holds one. Defaults to `max_concurrent`.\n\
                 - `max_lifetime_spawns` — monotonic hard ceiling for the whole run \
                 (HBR-SWARM-002 loop-cap semantics). Terminal: it cannot be replenished.\n\
                 - `max_total_tokens`, `max_total_cost_micros` — optional accounting ceilings.\n\
                 - `max_committed_memory_bytes` — optional no-overcommit cap on total live \
                 committed memory; reserved BEFORE create/boot and released after terminal \
                 teardown. A local launch without an estimate is charged the size of its model \
                 files, which is the least it commits.\n\
                 - `max_concurrent_work_units` — optional cap on distinct work units (work packet \
                 and microtask) with a live launch at once.\n\n\
                 `RunBudget::defaulted(n)` caps concurrency at `min(cpus, n)` and draws the \
                 lifetime ceiling from the HBR-SWARM-002 loop cap.\n\n\
                 The person's limits are stored in the workspace settings (route \
                 `/workspaces/:workspace_id/settings`, keys under `settings`) and are read before \
                 every launch, so they survive a restart. A key that is absent or `null` sets no \
                 limit. Keys: `swarm_model_sessions_max_concurrent`, \
                 `swarm_max_concurrent_work_units`, `swarm_max_concurrent_cold_starts`, \
                 `swarm_max_lifetime_spawns` (can only lower the loop cap), \
                 `swarm_max_total_tokens`, `swarm_max_total_cost_micros`, \
                 `swarm_max_committed_memory_bytes`. Settings that cannot be read, or a key that \
                 is not a whole number, refuse the launch. The coordinator's `effective_budget` \
                 returns the budget in force.\n\n\
                 In the app these limits are set under Settings > Swarm; the two on starting at \
                 the same time and on microtasks are under Advanced there. An empty field sets no \
                 limit, and a save keeps the settings that the app does not edit. All these limits, \
                 the session cap's list included, are changed by the person only: a model reads them, \
                 its change is answered with a refusal, and the routes that write them \
                 (`PUT /workspaces/:workspace_id/settings` and \
                 `PUT /operator-chat/swarm/max-concurrent`) answer 403 to a login that is not the \
                 person's. The list Model actions per screen frame there, the most actions of models \
                 the app takes at once, is changed by the person only in the same way. Token, cost and \
                 session counts are kept by the running app only: after a restart they start again \
                 at 0, while the limits stay. The stored limits are read again before every \
                 generation, and a generation starts only when its longest allowed answer still \
                 fits under the token limit, so answers running side by side cannot pass it \
                 together. No provider reports what a call costs: while a cost limit is set, a paid \
                 cloud model is neither started nor asked again. A launch that a limit refuses answers 409 with a code \
                 that names the limit, such as token_limit_reached or memory_limit_reached, and \
                 Operator Chat says it in words.",
            ),
            section(
                "workflows",
                "Admission order (the order the gates actually run)",
                "1. Duplicate pre-check — a live registry entry for the same instance returns \
                 `SwarmError::DuplicateInstance`.\n\
                 2. Breaker ADMISSION gate — before any expensive work. If this instance's most \
                 recent failure signature is currently suppressed, the spawn is refused \
                 immediately so an Open breaker never pays the full load.\n\
                 3. Global budget ceilings — the stored limits are read, then tokens and cost.\n\
                 4. Committed-memory reservation.\n\
                 5. Lifetime spawn ceiling — reserved atomically and rolled back if anything \
                 downstream fails, so a rejected spawn does not permanently consume budget.\n\
                 6. Concurrency permit — `try_acquire`, so an over-cap spawn returns a typed \
                 error immediately instead of blocking forever.\n\
                 7. Work-unit cap, then cold-start admission, then factory create.\n\n\
                 Every refusal from steps 2-7 emits a spawn-rejection event BEFORE returning \
                 its typed error, so a refusal is never silent.\n\n\
                 Live headroom without reaching into coordinator internals: \
                 `SwarmCoordinator::remaining` returns a `BudgetRemaining` snapshot with \
                 `concurrency_permits_available`, `lifetime_spawns_remaining`, \
                 `tokens_remaining`, `cost_micros_remaining`, \
                 `committed_memory_bytes_remaining`, and `exhausted`. No provider reports cost: \
                 `cost_usage_unknown` = true means `cost_micros_remaining` is the whole limit, \
                 not a measurement.\n\n\
                 `GET /operator-chat/swarm/budget` answers `budget` (the limits in force, with the \
                 stored ones read at that moment), `remaining`, `usage` (`tokens` and `cost_micros` \
                 reported since the program started; null = nothing was reported, so it is not \
                 known), `live_sessions` and `pending_cleanups` (clean-ups of sessions or launches \
                 that have not finished). It needs the signed-in session that the workspace is \
                 mounted for, and changes nothing. A null limit is not set.\n\n\
                 After the answer to a launch the app records one internal-diagnostics event \
                 (`backend_route`) with `outcome` (`completed`, `stopped`, `refused`, `failed` or \
                 `unknown` when no answer came) and `limits` (the numbers above, no text). A \
                 refusal by a limit also has the code `resource_limit_refused`.",
            ),
            section(
                "failure_modes",
                "What a rejected spawn looks like",
                "Every rejection emits `SwarmEvent::SpawnRejected { instance_id, reason }`, \
                 whose Flight Recorder id is `SwarmFrEventId::SpawnRejected` = \
                 `FR-EVT-SWARM-SPAWN-REJECTED`. The `reason` strings are a closed set:\n\n\
                 - `breaker_open` — paired with `SwarmError::BreakerOpen { signature, \
                 cooldown_remaining_ms, detail }`.\n\
                 - `budget:tokens` — paired with `SwarmError::BudgetExhausted`.\n\
                 - `budget:cost` — paired with `SwarmError::BudgetExhausted`.\n\
                 - `budget:committed_memory` — the reservation would exceed \
                 `max_committed_memory_bytes`.\n\
                 - `budget:committed_memory_unestimated` — a memory ceiling is configured, the \
                 request carried no estimate and its model files cannot be read; fail-closed \
                 rather than admit an unbounded reservation.\n\
                 - `budget:cost_unmeasured` — a cost limit is set and the launch is a paid cloud \
                 lane (BYOK), whose cost nobody reports.\n\
                 - `budget:work_units` — the work-unit cap is taken by other work units.\n\
                 - `budget:cold_start` — the person set a cold-start limit and every boot slot \
                 is busy. Without a set limit a launch waits for a slot instead.\n\
                 - `generation:budget:tokens`, `generation:budget:cost`, \
                 `generation:budget:cost_unmeasured` — a limit refused a further answer of a \
                 session that is already running. No session was spawned or ended by this.\n\
                 - `lifetime_ceiling` — paired with \
                 `SwarmError::LifetimeSpawnCeilingReached { spawned, ceiling }`.\n\
                 - `concurrency_cap` — paired with \
                 `SwarmError::ConcurrencyCapReached { in_flight, cap }`.\n\n\
                 The circuit breaker is keyed on failure IDENTITY, not on a task or instance id: \
                 `FailureFingerprint::compute` hashes the `SwarmErrorClass` plus the first 96 \
                 bytes of the error detail, so one systemic failure (bad artifact hash, CUDA \
                 OOM) accumulates the SAME signature across many sessions. States are \
                 `BreakerState::Closed` -> `BreakerState::Open` -> `BreakerState::HalfOpen`. \
                 When Open, admission returns `AdmitDecision::Suppress` with the remaining \
                 cooldown. Tripping emits `SwarmEvent::BreakerTripped { signature, \
                 consecutive_failures }` = `FR-EVT-SWARM-BREAKER-TRIPPED`. Suppression uses \
                 `SwarmErrorClass::BreakerOpen`.",
            ),
            section(
                "navigation",
                "What the operator sees, and where",
                "Durable authority: the Flight Recorder / EventLedger record built from the \
                 swarm event by `FlightRecorderSwarmSink::new`. That is the record to trust.\n\n\
                 Live, NON-AUTHORITATIVE view: `ConsoleSwarmSink::shared` tees the same events \
                 into the WP-1 orchestration console, readable headlessly with no pop-out \
                 window:\n\n\
                 `curl -N -H \"x-hsk-session-token: <session token>\" -H \"x-hsk-channel-binding-token: \
                 <channel token>\" http://127.0.0.1:37501/wp1/diagnostics/console/stream`\n\n\
                 A rejected spawn arrives as a `warn` entry in category \
                 `ConsoleCategory::SpawnRejected` (wire label `spawn_rejected`), `subject` = the \
                 instance id, `detail` = `spawn rejected: <reason>` with provider-originated \
                 free text secret-redacted first. A tripped breaker arrives as a `warn` entry in \
                 category `ConsoleCategory::Breaker` (wire label `breaker`), `subject` = the \
                 fingerprint, `detail` = `circuit breaker tripped after N consecutive \
                 failures`.\n\n\
                 The console tee can never fail the coordinator — its `emit` always returns \
                 `Ok`, and it is composed AFTER the durable sink. Global lag counts are suppressed \
                 to avoid leaking cross-scope activity; a subscriber that falls behind reconnects \
                 for bounded scoped replay and uses Flight Recorder/EventLedger for durable \
                 completeness. See [[wp1-orchestration-console]].",
            ),
            section(
                "recovery",
                "Recovery, per rejection reason",
                "- `concurrency_cap`: BACK OFF AND RETRY. Do not force. The cap is transient; \
                 permits free as sessions reach a terminal state. Check \
                 `concurrency_permits_available` from `SwarmCoordinator::remaining` before \
                 retrying, or raise `max_concurrent` for the next run.\n\
                 - `lifetime_ceiling`: TERMINAL for this run. Retrying cannot help — the total \
                 spawn budget is spent. Start a new run, or raise `max_lifetime_spawns` \
                 deliberately. A spawn loop that hits this is the loop cap doing its job; fix \
                 the loop, do not raise the ceiling blindly.\n\
                 - `budget:tokens` / `budget:cost`: the accounting ceiling is exhausted. Raise \
                 the ceiling for the next run or reduce work per lane.\n\
                 - `budget:committed_memory`: wait for live sessions to tear down (reservations \
                 release on terminal teardown) or lower per-session memory estimates.\n\
                 - `budget:committed_memory_unestimated`: supply `committed_memory_bytes` on the \
                 spawn request, or clear `max_committed_memory_bytes` if you do not want the \
                 no-overcommit cap.\n\
                 - `budget:cost_unmeasured`: use a local or CLI model, or clear the cost limit.\n\
                 - `budget:work_units` / `budget:cold_start`: retry after a running launch ends, \
                 or raise the limit.\n\
                 - `breaker_open`: DO NOT hammer. Read `cooldown_remaining_ms` from the error, \
                 fix the underlying systemic failure (that is what the shared signature is \
                 telling you), then retry after the cooldown. The breaker heals through \
                 `BreakerState::HalfOpen` on a successful probe.\n\n\
                 Attribution note: a rejected spawn never created a session, so it leaves NO \
                 orphan process-ledger START. The factory owns the START and stops its own START \
                 on failure; the coordinator owns the STOP on every terminal path.",
            ),
            section(
                "hooks",
                "HBR-INT-009 diagnostic posture",
                "- Tier-1 Flight Recorder / EventLedger: WIRED. Every rejection and every \
                 breaker trip is built into a Flight Recorder event by \
                 `FlightRecorderSwarmSink::new` from the same `SwarmEvent` the coordinator \
                 emits, so the durable evidence path is `FR-EVT-SWARM-SPAWN-REJECTED` and \
                 `FR-EVT-SWARM-BREAKER-TRIPPED`.\n\
                 - Tier-2 internal_diagnostics: DEFERRED-with-reason. A rejected spawn is \
                 refused BEFORE any ModelLaneRun exists, so it cannot be carried by the \
                 per-run HBR-INT-009 envelope that the `wp1.model_lane.*` behaviors declare as \
                 RUN_LEVEL_WIRED. Today the operator-visible signal is the Flight Recorder \
                 record plus the NON-AUTHORITATIVE console tee. Follow-up ref: \
                 `internal-diagnostics://wp1/swarm-budget/spawn-rejection`.\n\
                 - Tier-3 Palmistry: DEFERRED-with-reason, for the same reason: there is no \
                 spawned Handshake-owned process for the out-of-process watcher to attribute a \
                 rejected spawn to. Follow-up ref: \
                 `palmistry://wp1/swarm-budget/spawn-rejection`.",
            ),
        ],
        anchors: vec![
            page_link("wp1-orchestration-console"),
            page_link("model-lane-diagnostics"),
            page_link("model-lane-recovery"),
            page_link("external-compat-engine-import"),
            route_anchor("GET", "/wp1/diagnostics/console/stream"),
            spec_anchor("2.3.13.11"),
            spec_anchor("10.15.8"),
        ],
    }
}

fn page_model_lane_schema() -> NewUserManualPage {
    NewUserManualPage {
        slug: "model-lane-schema".into(),
        title: "Dexterity Model-Lane Schema".into(),
        page_kind: "surface_guide",
        audience: "model_and_operator",
        spec_anchors: vec!["4.3.9.2.5".into()],
        sections: vec![
            section(
                "purpose",
                "What Dexterity records",
                "Dexterity is the internal kernel for model switching and model launching. It \
                 records every launchable or switchable participant as ModelLaneRun, ModelLane, \
                 and ModelLaneMessage rows in embedded SurrealDB. Cloud, local, CLI, human, subagent, \
                 and validator lanes do not speak through hidden peer chat authority: models \
                 propose typed messages and artifacts, while Handshake performs deterministic \
                 storage, EventLedger append, validation, promotion, and replay.",
            ),
            section_with_json(
                "schema",
                "Runtime schema",
                "The stable machine schema IDs are `hsk.model_lane_run@1`, \
                 `hsk.model_lane@1`, and `hsk.model_lane_message@1`; Dexterity is the \
                 display/kernel name, not a schema rename. Required fields include \
                 `locus_binding_ref`, `event_ledger_seq`, `payload_sha256`, \
                 `replay_order_key`, `recovery_state`, and `promotion_receipt_ref`. \
                 ModelLaneRun also carries FEMS posture fields: `memory_pack_ref`, \
                 `memory_pack_hash`, `determinism_mode`, `budget_summary_ref`, \
                 `selected_model_id`, `candidate_model_ids`, `procedural_review_status`, \
                 `truncation_warning_ref`, and `rejection_reason_refs`. \
                 Payloads live by ArtifactStore reference, shared edits carry CRDT refs and \
                 state vectors, and every persisted row has EventLedger evidence.",
                json!({
                    "kernel_name": "Dexterity",
                    "schemas": [
                        "ModelLaneRun",
                        "ModelLane",
                        "ModelLaneMessage"
                    ],
                    "schema_ids": [
                        "hsk.model_lane_run@1",
                        "hsk.model_lane@1",
                        "hsk.model_lane_message@1"
                    ],
                    "required_fields": [
                        "locus_binding_ref",
                        "event_ledger_seq",
                        "payload_sha256",
                        "replay_order_key",
                        "recovery_state",
                        "promotion_receipt_ref",
                        "memory_pack_ref",
                        "memory_pack_hash",
                        "determinism_mode",
                        "budget_summary_ref",
                        "selected_model_id",
                        "candidate_model_ids",
                        "procedural_review_status",
                        "truncation_warning_ref",
                        "rejection_reason_refs"
                    ],
                    "runtime_entrypoint": "SwarmCoordinator::spawn_session + SpawnRequest::with_dexterity_launch",
                    "fail_closed": "Dexterity launch contract requires ModelLaneStore; failed recording cancels/unloads the LiveSession before spawn success"
                }),
            ),
            section(
                "workflows",
                "Operator and model workflow",
                "Create or resume a Dexterity run through `SwarmCoordinator::spawn_session` with \
                 `SpawnRequest::with_dexterity_launch`, record each lane with its launch authority \
                 and runtime binding, then write lane messages as typed proposals, critiques, \
                 status updates, tool results, promotion requests, or recovery messages. \
                 `record_message` is idempotent by `idempotency_key`: same key and same \
                 `payload_sha256` returns the existing message; same key with a different \
                 payload fails closed. Same-key write races resolve through one atomic embedded \
                 SurrealDB idempotency record before EventLedger append. Replay uses \
                 `event_ledger_seq`, not timestamps.",
            ),
            section(
                "recovery",
                "Recovery and diagnostics",
                "Recovery starts from embedded SurrealDB plus EventLedger: reload ModelLaneRun, lanes, \
                 and messages ordered by `event_ledger_seq`; inspect `recovery_state`, \
                 failstate refs, lease/reclaim fields, and Locus ownership before relaunch. \
                 HBR-INT-009 posture: Flight Recorder/EventLedger is WIRED through \
                 `dexterity_model_lane` EventLedger rows; internal_diagnostics is WIRED through the native producer and Problems projection. Palmistry is WIRED as a local watcher: the app starts it and it keeps freeze and crash records on this computer, and \
                 Handshake imports the signed reports of freezes and crashes while its watcher is connected. It does not read these records and is not \
                 Dexterity authority.",
            ),
            section(
                "run_commands",
                "Proof commands",
                "Exact ModelLane schema proof commands (run with a per-owner \
                 `CARGO_TARGET_DIR` under `../Handshake_Artifacts/handshake-cargo-target/`): \
                 `cargo test --locked --manifest-path src/backend/handshake_core/Cargo.toml --features test-utils,surreal-test-support --test model_lane_schema_surreal_tests model_lane_schema_persists_and_replays_eventledger_rows -- --exact`; \
                 `cargo test --locked --manifest-path src/backend/handshake_core/Cargo.toml --features test-utils,surreal-test-support --test model_lane_schema_surreal_tests dexterity_launch_records_real_swarm_spawn_session_runtime_path -- --exact`; \
                 `cargo test --locked --manifest-path src/backend/handshake_core/Cargo.toml --features test-utils,surreal-test-support --test model_lane_schema_surreal_tests model_lane_schema_serializes_competing_terminal_updates -- --exact`; \
                 `cargo test --locked --manifest-path src/backend/handshake_core/Cargo.toml --features test-utils,surreal-test-support --test model_lane_schema_surreal_tests model_lane_schema_rejects_missing_locus_binding_and_idempotency_conflict -- --exact`; \
                 `cargo test --locked --manifest-path src/backend/handshake_core/Cargo.toml --features test-utils,surreal-test-support --test model_lane_schema_surreal_tests model_lane_schema_denies_incomplete_attribution_rows_without_grandfathering -- --exact`. \
                 Each test allocates one exact WP-scoped embedded SurrealDB namespace/database \
                 (`HANDSHAKE_SURREAL_TEST_STORE_ROOT`) and exercises real embedded SurrealDB, \
                 EventLedger receipts, schema registry rows, SwarmCoordinator runtime launch \
                 wiring, ContextBundle, ToolGate, ArtifactStore, Locus validation, capability \
                 validation, idempotency, five-field ResourceScope isolation, and replay. \
                 There is no PostgreSQL, SQLite, mock, in-memory, or structs-only fallback for \
                 Dexterity proof.",
            ),
        ],
        anchors: vec![
            spec_anchor("4.3.9.2.5"),
            NewManualAnchor {
                anchor_kind: "test",
                anchor_value: "model_lane_launch_tests".into(),
                http_method: "",
            },
        ],
    }
}

fn page_model_runtime_registry_and_loom_degrade() -> NewUserManualPage {
    NewUserManualPage {
        slug: "model-runtime-registry-and-loom-degrade".into(),
        title: "Model Runtime Registry and Loom Semantic Degrade".into(),
        page_kind: "workflow",
        audience: "model_and_operator",
        spec_anchors: vec!["4.2.3".into(), "4.3.9".into(), "10.13".into()],
        sections: vec![
            section(
                "workflows",
                "Engine Profiles: durable definitions and active choice",
                "Open Settings > Engine Profiles (settings.tab.engine-profiles) while signed in to the intended workspace. Refresh (settings.engine-profiles.refresh) reads GET /workspaces/:workspace_id/engine-profiles; under Advanced (settings.engine-profiles.advanced) Create profile (settings.engine-profiles.create) opens the editor. Enter a registered model ID, artifact SHA-256, engine, device and complete preset/options. The editor validates the canonical EngineProfile and fingerprint; model ID alone is not a profile. For a model that is loaded inside the backend (engines built_in_candle and built_in_llama_cpp) the quickest way is the button at the model in Runtime Chat or Operator Chat, `Make an engine profile for a model inside the backend`; the profile then stands here and can be edited. Save profile uses settings.engine-profiles.draft.save. Inspect/Edit/Delete/Make active use settings.engine-profiles.<fingerprint>.inspect, .edit, .delete, .activate. Confirm or cancel deletion with settings.engine-profiles.delete.confirm / settings.engine-profiles.delete.cancel. Close editor is settings.engine-profiles.draft.close.\n\nPOST /workspaces/:workspace_id/engine-profiles accepts EngineProfileMutationRequestV1: request_id, reason, expected_registry_generation, expected_active_generation and mutation. The mutation operation tag is create/new_revision/tombstone/activate. Create carries snapshot; new_revision carries expected_head, expected_head_generation and snapshot; tombstone/activate carry expected_head and expected_head_generation. Snapshot contains the entire canonical profile and fingerprint. Both methods return EngineProfileRegistryV1: registry_generation, profiles with immutable revisions/head_generation/tombstoned, active_generation and optional active identity. Create starts at revision 1; edit keeps the ID and appends exactly N+1. Delete tombstones the head while retaining history. Editing/deleting the active head clears active atomically; explicitly make the desired current revision active again. Started work retains its original snapshot. Engine Profiles are distinct from WorkProfileV1 role routes and the application/default model switch.\n\nDefinitions and active choice are durable scoped SurrealDB state with ENGINE_PROFILE_MUTATION_RECORDED receipts. Authentication/workspace authorization derives the actor and exact scope on every operation; the body cannot grant another account, principal, access space or workspace. Historical receipts retain original authenticated-session attribution; persistence does not grant a new login access without current authorization. Same-model profiles remain distinct by ID/revision/fingerprint, engine, device and preset/options. Active labels a candidate in Operator Chat; it does not silently accept or execute it.",
            ),
            section(
                "workflows",
                "Engine Profiles: a model from the model folder",
                "The quickest way to a local model for chat, without typing numbers or digests:\n\n\
                 1. Open Settings > Engine Profiles. Under `New profile from a model file` put the folder that holds \
                 your models into `Model folder` (settings.engine-profiles.folder.path) and click `Use this folder` \
                 (settings.engine-profiles.folder.use). When LM Studio is installed its folder is offered \
                 (settings.engine-profiles.folder.suggestion). The choice stays. `Look again` \
                 (settings.engine-profiles.folder.reload) reads the folder anew.\n\
                 2. Choose a preset: Candle (settings.engine-profiles.preset.candle), llama.cpp \
                 (settings.engine-profiles.preset.llama-cpp) or GenieX (settings.engine-profiles.preset.genie-x).\n\
                 3. Click a model (settings.engine-profiles.model.<path below the folder>). Under each model stands \
                 which preset opens it, and why the chosen one does not.\n\
                 4. Click `Save profile of this model` (settings.engine-profiles.model.save). The first time the \
                 backend reads the whole model and shows how far it is; the app stays usable. Then choose the \
                 profile in the model list of a chat. The model is loaded when the first message is sent.\n\n\
                 Which preset opens what:\n\
                 - llama.cpp: one GGUF file of the architectures that its version knows, among them llama, gemma2, \
                 gemma4, qwen3 and qwen35.\n\
                 - Candle: a GGUF file of qwen3 or of llama with the tokenizer of Llama 3, and a safetensors model \
                 of the llama architecture with config.json, tokenizer.json and one weights file. Not gemma, not \
                 qwen35, not a llama model with a SentencePiece tokenizer, not a llama GGUF with an unusual head width, and \
                 not a llama GGUF with scaled positions (Llama 3.1 and later), which would answer differently under \
                 Candle. Where Candle \
                 does not open a file and llama.cpp does, the list offers `Use llama.cpp` \
                 (settings.engine-profiles.model.<name>.llama-cpp). Candle holds 4096 tokens of a llama GGUF, \
                 prompt and answer together, and its profile is made for that.\n\
                 - GenieX: only the models of its own configuration (`Models of the GenieX provider`). Without it \
                 the page says why.\n\
                 - A model split over several files is listed once and no preset opens it. Projector files (mmproj) \
                 are left out.\n\n\
                 While a model is being loaded, its file cannot be changed, moved or deleted. A model on a \
                 network drive, or one that another program is writing to, is first copied into `model-stage` of \
                 the app data folder, which needs as much free room there; the copy is deleted when the model is \
                 loaded.\n\n\
                 A model that needs more memory than is free has a line that says so, and loading it is refused with \
                 `Not enough free memory for this model`. The engines in the backend run on the CPU only, so a large \
                 model is slow. A llama.cpp chat is written by the chat template of the model file, \
                 without its thinking part where the template can leave it out. When the template cannot be run it is \
                 written in llama.cpp's own format for it, else as plain text; `Advanced` of the profile says which. \
                 Candle sends plain text.\n\n\
                 The settings of such a profile are those of the standard profile; `Advanced` \
                 (settings.engine-profiles.advanced) holds the editor. The folder and the files of the profiled models \
                 are stored in chat-model-folder.json in the data folder of Handshake, not in the database. A changed \
                 or moved model file drops out of the chat: make a new profile.",
            ),
            section(
                "recovery",
                "Engine Profiles: conflicts, stale scope and recovery",
                "On 409 engine_profile_conflict, Refresh and compare the current registry/head/active generations before making a deliberate new edit. Never overwrite another revision or reuse a request ID for different content. Edits/deletes invalidate pending choices; started runs retain their captured snapshot. Workspace/account switches and late replies must not activate an unrelated request. Reopen Settings to refresh canonical state rather than copying a different workspace cache.\n\nInvalid profile/fingerprint returns 400, unavailable profile 404, capacity exhaustion 413, integrity failure 500 and storage unavailable 503. Protected-resource authorization may return the constant denial envelope. Preserve the prior choice on failure; restore current authorized access and inspect the canonical registry/receipt chain. Do not alter stored generations/tombstones/EventLedger references to bypass checks. Resolve the actual conflict or dependency before retry. Before execution, validate current profile identity/revision, artifact digest, capabilities, engine/device/policy and availability; an unavailable device never authorizes silent engine/device fallback.",
            ),
            section(
                "purpose",
                "Configured availability and actual profile execution",
                "Configured availability is separate from a profile and from a child execution result. The bootstrap contract preserves the complete original role-bound registration set, embedding/default identities and shared availability projection. Validate duplicate IDs/artifacts and roles, persist/read back the whole original-plus-additional boot set, and genuinely load configured runtimes before publishing additions. Publication does not retire legacy models or replace generic defaults. Separate catalog revision/list reads are not a coherent pair; revalidate at admission.\n\nA GenieX configured registration can be profileless at boot; session launch still requires the full immutable snapshot. Adapter availability or PID-less on-demand registration metadata does not prove child execution, selected CPU/NPU use or cleanup. Actual child PID/ownership, selected-profile result/device attribution and confirmed cleanup require operation-specific execution evidence. Source/manual coverage, component/storage checks, compilation, production runtime and independent WP acceptance remain separate. This manual change executes no proof target and supplies no runtime PASS.",
            ),
            section(
                "workflows",
                "Inspect the durable model runtime registry",
                "In the Rust-native app choose `STUDIO` or `LAB` and then `Model Runtime`, or use the \
                 Settings feature button `settings.feature.open.model-runtime`. The pane reads the production \
                 `GET /model-runtime/registry` projection off the frame thread. Refresh re-reads \
                 embedded SurrealDB/EventLedger authority. A row is `LIVE / READY` only when its current \
                 runtime UUID and label equal the atomically committed last observation; unloaded \
                 rows remain `DORMANT` and expose no current UUID. Inspect model id, canonical artifact \
                 path plus SHA-256, adapter/runtime state, KV bytes/cap/hit rate/quantization, ordered \
                 LoRA ids/strengths, typed steering availability, ProcessOwnershipLedger link, tokens/s, \
                 VRAM, last call plus computed elapsed time, and the expandable typed engine-internals \
                 projection before launching or diagnosing a model lane. `Open in Flight Recorder` \
                 performs in-app navigation and carries the canonical ProcessOwnershipLedger reference; \
                 it does not hand a custom URI to the OS. `Inspect engine internals` is a read-only \
                 native drilldown and is enabled only when the typed engine-internals projection is \
                 available. `Quiesce model` posts schema-versioned `POST /model-runtime/control` for a \
                 current READY runtime and accepts success only from the matching typed receipt. \
                 Quiesce stops new admission to that model without claiming unload, process STOP, \
                 registry mutation, or selection rebound. Unload is enabled only when the row is \
                 READY, is not `application/default`, has matching embedded lifecycle authority, and \
                 has no other READY model sharing its adapter; the request carries the projected \
                 catalog revision and success requires quiesce, unload, catalog update, and durable \
                 ProcessOwnershipLedger STOP in the typed receipt. Compatible-adapter swap is enabled \
                 only with lifecycle, runtime-ledger, embedded-runtime, durable selection-rebind \
                 authority, and no READY sibling sharing the source adapter. It sends the opposite \
                 compatible adapter plus projected catalog and selection revisions; the native button \
                 names that target explicitly as `Swap to CandleRuntime` or `Swap to LlamaCppRuntime` \
                 and stays disabled if no compatible target exists. Success means the \
                 target adapter loaded and durably STARTed, the source quiesced/unloaded and durably \
                 STOPped, embedded SurrealDB adapter selection rebound, the catalog replacement published, \
                 application selection rebound when applicable, and `result_model_id` names the new \
                 boot UUID. Any capability, compatibility, CAS, lifecycle, or receipt mismatch stays \
                 fail-closed and Refresh re-observes authority. \
                 embedded SurrealDB owns `application/default` and \
                 `embeddings/default`; a start in the same login restores both by stable artifact SHA-256 before exposing \
                 routing. The first start in a new login takes the application default that the same person last \
                 switched to in this access space and workspace, if that model is registered now, otherwise the \
                 configured model. The `ACTIVE DEFAULT MODEL` row owns new application default-routed calls. \
                 Only a READY completion-role row with `default_selectable = true` exposes `Switch to …`; \
                 an embedding-role row may own `embeddings/default` but is not eligible for the \
                 application/default switch, and Operator Chat omits it from its default-model picker. That action \
                 posts `POST /model-runtime/selection`, serializes against concurrent swaps, \
                 prevalidates projection integrity, and rejects stale, non-READY, or embedding-role \
                 targets before mutation. It appends the active-selection EventLedger event and \
                 embedded SurrealDB compare-and-set in one transaction, then publishes the committed selection \
                 to the current router projection and cancels prior-default requests. Success returns \
                 `selection_receipt_ref`. Invalid input, stale target, embedding-role target, integrity \
                 failure, timeout, audit failure, or embedded SurrealDB revision conflict leaves the prior \
                 durable model selected and shows typed recovery guidance. Database or authority \
                 failure returns `503 MODEL_RUNTIME_REGISTRY_UNAVAILABLE`; restore authority, then \
                 Refresh to re-observe the durable projection.",
            ),
            section(
                "inputs_outputs",
                "Registry and catalog contract",
                "Inputs are the persisted artifact identity, runtime binding, declared \
                 capabilities, explicit persisted `completion` or `embedding` runtime role, and causation-linked selection history. Outputs are stable \
                 registry rows and `ModelCatalog` entries containing the per-boot model UUID, \
                 display/base-model label, artifact SHA-256, runtime binding, embedding \
                 capability/dimension, runtime role, `default_selectable`, READY state, and embedded SurrealDB active-purpose markers/revisions. The selector \
                 changes only `application/default`; `embeddings/default` is restored independently. Durable artifact-to-adapter rebinding remains \
                 a separate governed operation and is not performed by this panel. Unknown model lookup returns the explicit \
                 `unknown model` sentinel; an empty registry returns an empty list.",
            ),
            section(
                "recovery",
                "Loom dimension mismatch and recovery",
                "If the selected embedding output dimension is not 768, Loom reindex and search \
                 degrade to keyword/trigram instead of returning a hard error. The response carries \
                 `semantic_unavailable_reason = DimMismatch{expected, actual}` and the runtime emits \
                 `FR-EVT-LOOM-SEMANTIC-DEGRADED`. Recover by configuring the dedicated embedding \
                 model documented in [[dedicated-embedding-model-routing]] with the required \
                 dimension, then retry. Missing migrations, embedded SurrealDB failure, malformed rows, \
                 duplicate artifact hashes, adapter/role conflicts, or an invalid EventLedger selection \
                 chain fail closed; restore the current migration/database authority and the \
                 persisted SHA/binding rather than editing durable rows or revisions. HBR-INT-009 \
                 posture is explicit here: embedded SurrealDB/EventLedger plus Tier-1 Flight Recorder are \
                 WIRED; native `internal_diagnostics` is WIRED through its producer and Problems \
                 projection; Palmistry is WIRED as a local watcher: the app starts it and it keeps freeze and crash \
                 records on this computer, and Handshake imports the signed reports of freezes and crashes while \
                 its watcher is connected.",
            ),
        ],
        anchors: vec![
            route_anchor("GET", "/workspaces/:workspace_id/engine-profiles"),
            route_anchor("POST", "/workspaces/:workspace_id/engine-profiles"),
            page_link("operator-chat-launch"),
            route_anchor("GET", "/model-runtime/registry"),
            route_anchor("GET", "/model-runtime/process-ownership/:process_uuid"),
            route_anchor("POST", "/model-runtime/selection"),
            route_anchor("POST", "/model-runtime/control"),
            route_anchor("GET", "/usermanual/features"),
            page_link("dedicated-embedding-model-routing"),
            page_link("model-lane-schema"),
        ],
    }
}

fn page_embedded_model_lifecycle_ledger() -> NewUserManualPage {
    NewUserManualPage {
        slug: "embedded-model-lifecycle-ledger".into(),
        title: "Embedded Model Lifecycle Ledger & Fail-Closed Observability".into(),
        page_kind: "surface_guide",
        audience: "model_and_operator",
        spec_anchors: vec!["3.6.2".into(), "4.6.1".into(), "4.2.3.2".into()],
        sections: vec![
            section(
                "purpose",
                "What this surface is",
                "When a local model is configured, the default LlmClient loads the selected proven \
                 Candle or opt-in llama.cpp model in-process through the embedded ModelRuntime. \
                 The llama.cpp path holds the configured GGUF file against writers while it is read \
                 (a file on a network drive, or one that another program writes to, is copied into a \
                 private stage first), validates a GGUF-specific exact-byte integrity receipt, and gives \
                 only the path of those bytes to the native loader. A binding whose runtime feature or \
                 exact-byte proof is unavailable still fails closed without READY exposure. This library load \
                 spawns no OS process, so master-spec §3.6.2 clause (1) \
                 (child of a SandboxAdapter, no bare std::process::Command) is satisfied \
                 vacuously; the ENFORCED obligation is clause (2): a ProcessOwnershipLedger START \
                 row on load and a matching STOP row at the explicit logical-shutdown boundary \
                 accepted by the MT-013 contract review, written to the same \
                 `kernel_process_lifecycle` table the swarm factory uses. Because there is no OS \
                 process, the START row is honestly pid-less (`os_pid = NULL`); on the valid path \
                 `process_uuid` equals the model's minted UUIDv7. If a runtime returns a non-v7 or \
                 duplicate model id, boot emits a distinct UUIDv7 quarantine START first and records \
                 the reported id plus `identity_contract_violation` in metadata, preventing row \
                 aliasing while keeping every successful load observable. A synthetic pid is forbidden.",
            ),
            section(
                "workflows",
                "Load, shutdown, and the STOP seam",
                "Before any artifact access, boot validates the persistent selection authority. It then \
                 reserves one START and one future STOP \
                 queue permit for every configured primary/embedding runtime as an all-or-none set. \
                 Each selected runtime must return exact-byte artifact integrity proof before its \
                 reserved START transition or any READY exposure. \
                 Candle opens each behavior-bearing source once: weights are loaded from a read-only mapping \
                 of bytes that are held against change (on Windows the configured file itself, or a private \
                 copy when it cannot be held), while captured config and optional tokenizer bytes are parsed \
                 directly. The runtime computes a \
                 path-independent canonical receipt containing bundle, weights, config, and tokenizer \
                 SHA-256 values plus exact lengths. For llama.cpp, digest, GGUF magic, single-file/split rejection, and \
                 tokenizer metadata are validated on bytes that are held against change until the native \
                 load has read them. Windows holds the configured file itself with a deny-write/delete \
                 handle and copies it into a private `model.gguf` only when it cannot be held. \
                 Linux/Android use a sealed anonymous memfd and bind every later open to its \
                 `/proc/self/fd` descriptor path. Other Unix targets fail closed until a fresh-offset \
                 sealed descriptor path is proven. Native model construction and tokenizer loading use \
                 only the path of the held bytes and mmap is forced off. Its format-specific receipt contains the \
                 canonical `model.gguf` bundle digest plus raw GGUF digest and exact length without \
                 fabricating Candle config or tokenizer components. Boot validates either receipt \
                 against the configured primary artifact digest. After each real load, \
                 `EmbeddedModelProcess::record_reserved_load_with_durable_ack` \
                 consumes its START permit; boot waits for the canonical embedded SurrealDB transaction to commit \
                 with `synchronous_commit=on` before registration or READY exposure. The ownership handle \
                 writes `model_artifact_sha256` from the verified receipt and embeds the complete \
                 `artifact_integrity_receipt` in bounded START metadata, so the durable row names the \
                 exact bytes the selected runtime consumed rather than merely repeating configuration. \
                 The ownership handle is then held by the LlmClient. The runtime is held behind \
                 `Arc<dyn ModelRuntime>`. Normal app shutdown uses the proven ordered seam below. \
                 A ModelRuntime control unload or compatible-adapter swap may instead take unique \
                 runtime ownership, call `unload(&mut self)`, update catalog/selection authority as \
                 required, and emit the matching reserved STOP only after the unload is proven; a \
                 swap durably STARTs its replacement before quiescing and unloading the source. \
                 In the normal app-shutdown seam, \
                 `LlmClient::shutdown_gracefully` first closes runtime admission, cancels active \
                 work, and waits for worker-owned generate/score/embed guards; only after every \
                 actual thread or blocking task exits does `EmbeddedModelProcess::shutdown` emit \
                 STOP. The synchronous `shutdown` seam requests cancellation but never claims \
                 STOP. Dropping an unquiesced client also emits no STOP and leaves START open \
                 until a later start of Handshake closes it (see the recovery section). The \
                 pre-reserved STOP cannot be lost to later queue \
                 saturation, and concurrent shutdown callers serialize on the same permit. The \
                 binary wires `axum::serve(...).with_graceful_ \
                 shutdown(...)` on Ctrl-C/SIGTERM, gives accepted connections at most 30 seconds \
                 to drain, then runs an ordered teardown: cancel/join background AppState owners \
                 -> close runtime admission and quiesce actual workers -> emit STOP only on \
                 proven idle -> drop the final runtime-owning AppState -> bounded ledger \
                 drain-and-join -> close the embedded store -> finish remaining shutdown checks \
                 -> release the OS-owned runtime lease immediately before backend return. \
                 The writer stops receiving \
                 when a retained failed batch reaches capacity, applies channel backpressure, and \
                 retries instead of discarding an already-accepted reserved STOP. Without the \
                 graceful-shutdown handler the process would be OS-killed and the STOP would never \
                 fire. If accepted connections exceed their drain deadline, reserved STOP permits \
                 are relinquished before runtime quiescence is attempted; even an idle runtime \
                 cannot emit STOP while Axum connection tasks still retain AppState. The writer \
                 drains the open START evidence and the process exits nonzero with the AppState and \
                 OS lease intentionally retained until process death. If any runtime worker \
                 misses the quiescence deadline on the normally drained path, no STOP is emitted: \
                 reserved STOP permits are \
                 relinquished, the writer drains the open START evidence, and the process exits \
                 nonzero without explicitly releasing the OS lease. OS process death then releases \
                 the lease; the embedded START stays open until a later start closes it. The durable graceful STOP \
                 reason is `llm-client-shutdown`; no more specific shutdown-trigger attribution is \
                 persisted. Candle and llama.cpp token streams use a bounded 64-slot channel: \
                 nonterminal data may occupy at most 63 slots, preserving one slot for a terminal \
                 token or error. A saturated producer applies cancellation-aware backpressure; \
                 cancellation inserts `FinishReason::Cancelled` into the reserved slot before the \
                 worker exits, while a dropped consumer closes the worker path instead of letting \
                 an unbounded queue retain generated tokens.",
            ),
            section(
                "recovery",
                "Hard-crash orphan reconcile",
                "A kill -9 / power-loss still leaves the START row open (`stopped_at IS NULL`). \
                 Each backend with an open workspace holds an \
                 exclusive OS-owned loopback UDP lease and stamps the exact versioned descriptor \
                 into every START it owns: instance UUID, host-scope id, lease schema, protocol, \
                 loopback address, and port. Embedded SurrealDB connection loss or restart does \
                 not release that lease; only real OS process death does. \
                 CURRENT BEHAVIOUR (embedded-SurrealDB ProcessLedger provider): there is ONE \
                 restart-orphan reconcile, `reconcile_restart_orphans_at_boot`, run inline by the \
                 process runtime under the 30s startup timeout, and the periodic restart tick \
                 every 30s re-runs the same shared pass. Its surfacing step, \
                 `restart_session_process_sets`, reads every open row that carries both \
                 `parent_session_id` and `sandbox_adapter_id`, requires the complete five-field \
                 ResourceScope on each of them, groups them by exact scope and session, and \
                 surfaces a session only when every one of its open sandbox-owned rows belongs to \
                 a runtime instance on THIS host scope that is not this instance and whose \
                 loopback lease was observed free on two samples at least one scan interval (30s) \
                 apart. A session that spans two scopes, contains an incomplete-scope row, or whose \
                 descriptor conflicts with another open row for the same instance UUID is vetoed \
                 and stays open. For each surfaced session the pass first runs the crash-left \
                 kill-operation recovery sweep, which examines at most 64 crash-left \
                 `reclaim_kill_in_progress` rows per session per pass \
                 (`RECLAIM_IN_PROGRESS_RECOVERY_LIMIT`), then atomically claims exactly the \
                 surfaced process-UUID set with an explicit `owner_runtime_instance_id` <> self \
                 predicate, kills through the composed sandbox adapter under the 30s kill budget \
                 while renewing the UUIDv7-plus-generation fenced claim (30s lease, renewed every \
                 10s), and writes STOP with `stop_reason` `reclaim` and sentinel `exit_code` -1 \
                 only after a reserved lossless STOP permit and embedded SurrealDB acknowledgement \
                 (5s ack budget). There is no instance-group cap and no cursor; the bounds that \
                 actually apply to one boot pass are the 30s startup timeout (fail-closed on \
                 expiry), the 64-row recovery limit per session, and the per-process kill and \
                 STOP-ack budgets. \
                 IN-PROCESS ROWS ARE A DIFFERENT CLASS: they have no sandbox adapter, and \
                 their START marks something that ran inside the Handshake runtime itself. That is a local, \
                 cloud, GenieX or CLI session, which names a `parent_session_id`, or an embedded model that \
                 no session owns, marked with the `os_pid_absent_reason` \
                 `in_process_library_load_no_os_process`. \
                 The row of a configured GenieX model, marked with the `lifecycle_kind` \
                 `in_process_genie_x_configured_adapter`, belongs to this class too. It stands for the \
                 configured model only: each GenieX worker has a row of its own with an `os_pid`, and the \
                 STOP of the model row does not prove that a worker ended. \
                 Only the row of a CLI session has an `os_pid`: the one of the Handshake process, not of the \
                 CLI child, which has a row of its own. \
                 No session-keyed claim takes these rows. Their STOP needs the same two observations of the dead \
                 owning runtime on this host: the boot pass makes only the first one, and a later periodic \
                 pass, at least 30s after it, writes the STOP with `stop_reason` `in_process_runtime_ended` \
                 and no exit code; nothing is killed. `stopped_at` is the time of that pass, not of the real \
                 end. While the app that loaded a model still runs, nothing closes a row that its own STOP \
                 did not reach, also not a change of workspace: its lease is kept until the process ends. \
                 Open rows are readable through the exact-scope ownership inspection API; never rewrite \
                 terminal columns by hand. A session held for such a row resumes at the next start \
                 in the same signed-in session, not in the running one. A row without such a mark, complete \
                 owner or complete five-field ResourceScope stays open. \
                 An open row whose `stop_reason` is outside the reclaim claim vocabulary matches \
                 no claim statement, so it is never killed and stays open for operator inspection; \
                 reconciliation never overwrites such terminal metadata while claiming a \
                 successful automatic STOP. \
                 If such a row names a session, restart-resume holds that session with the reason \
                 `cannot_be_closed_automatically` and asks the operator once per session. \
                 Session-scoped process reclaim reserves a lossless STOP queue permit before kill, \
                 renews a UUIDv7-plus-generation fenced claim during slow termination, and reports \
                 STOP only after embedded SurrealDB store acknowledgement. A post-kill write failure remains \
                 `kill_succeeded_pending_stop`; a retry first asks the adapter again. Only `succeeded` \
                 confirms the end and lets the retry persist STOP. After `in_progress` or `failed` the \
                 retry kills again under the same `kill_operation_uuid`, and without a successful kill \
                 it writes no STOP. After `not_started` or `unknown` it writes no STOP either, and the \
                 row waits for a later pass, and so it does after an answer that proves neither that the \
                 process runs nor that it ended. Only when the question itself fails and the kill was \
                 recorded with a proven end (`reclaim_last_kill_operation.end_proven` is true), that record \
                 stands and STOP is persisted without killing again. A kill recorded by an older build has \
                 no such mark: its row stays pending, with the reason in the report, until the adapter \
                 answers, and for good if it never does. Stale \
                 claimant tokens cannot renew, release, or finalize a newer claim. A claim does not hold \
                 back the owner's own STOP: when the exact runtime owner of an open row reports the end, \
                 the row ends with that `exit_code` and `stop_reason` and the claim is cleared, also \
                 during a live lease. A reclaimer that comes back afterwards changes nothing. Before its \
                 kill, or after a failed kill, its pass ends with an error about its claim. After \
                 a successful kill it reports the process as killed with a pending STOP once; its own \
                 STOP is refused with `PROCESS_LEDGER_STOP_IDENTITY_CONFLICT`, which the ledger writer \
                 also reports when it closes. The next pass does not find the row. Before kill, the \
                 claimant durably enters `reclaim_kill_in_progress` and renews its lease while the kill \
                 runs; no other backend takes the row during that lease. When the lease has run out, \
                 for example after a crash, a later pass takes the row and kills again under the same \
                 operation. The stable \
                 `kill_operation_uuid` is the sandbox adapter idempotency key across retries. If the \
                 backend crashes during that phase, run the bounded session recovery sweep: adapter \
                 `succeeded` evidence advances to pending STOP without another kill; `failed` or \
                 `not_started` evidence releases the claim and retries the same operation UUID; \
                 `in_progress`, `unknown`, status-query errors, and transition errors remain truthfully \
                 open as typed per-operation outcomes while later independent operations continue. \
                 Malformed recovery rows likewise remain open with their raw process/operation \
                 identity and a typed repair error; they never panic or poison later rows in the \
                 bounded sweep. \
                 Re-run the sweep after adapter recovery; never fabricate STOP from unknown evidence. \
                  `HANDSHAKE_HOST_SCOPE_ID` is required. A backend started by hand has no automatic value for \
                 it; an app that starts its own backend makes one and keeps it in the data folder, see \
                 [[startup-and-run-commands]]. It names this computer \
                 in the process rows and in the lease. It must be stable: the backend and the app use the same \
                 value, also after every restart. It has at most 256 bytes, must be globally unique per OS or \
                 network namespace and must never be copied to another host. Without it, or with a longer one, \
                 the backend starts, answers `/health` and takes the sign-in, but when a workspace is opened it \
                 logs `handshake_core runtime failed` with the name of the variable and ends with exit code 1; a \
                 recovery-only run ends at its start. The app then starts no crash watcher. When the app and the \
                 backend have different values, the watcher runs but cannot be connected. Process rows with \
                 another value, also with an earlier value of this computer, are deliberately not reconciled, \
                 because their originating host is not proven. They stay open: inspect them, but do not rewrite \
                 them by hand. \
                  Duplicating the value across physical hosts can let one host mistake \
                 another host's live row for a local orphan because their UDP loopback namespaces \
                 are independent. If duplication is suspected, stop the affected backends, assign \
                 a different stable value to each namespace, inspect the old open ledger rows, and \
                 restart; do not rely on automatic reconciliation of rows stamped with the \
                 duplicated scope. The backend takes its lease whenever a workspace is opened, also when no \
                 local model is configured. Without the lease it ends as described above. A successful typed reconciliation report may leave protected or \
                 bounded deferred rows open and warns that a later sweep is required; an actual reconciliation \
                 error ends the backend in the same way. \
                 Generic spawned-process (Official-CLI bridge) orphans are the session-keyed, \
                 sandbox-owned row class the reconcile above targets; the \
                 in-process rows are a SEPARATE class. Spawned-process orphans are reconciled by \
                 three distinct passes. \
                 (1) BOOT: `ProcessReclaimRuntime::production_with_lease` runs \
                 `reconcile_restart_orphans_at_boot` inline under a 30s startup timeout. \
                 `restart_sessions` is the embedded SurrealDB-authoritative surfacing step: it only surfaces \
                 a session whose every open sandbox-owned row belongs to a runtime instance on THIS \
                 host scope that is provably dead. Liveness is inferred from the prior owner's \
                 exclusive loopback UDP lease, and that inference now requires TWO observations of a \
                 free port at least one scan interval (30s) apart; one sample is never enough, so a \
                 crash orphan is typically reaped by the periodic pass shortly AFTER boot rather than \
                 during it. Reaping does not resume the session: restart-resume runs only at startup and \
                 before this reconcile, so the next start in the same signed-in session resumes it. \
                 Conflicting owner descriptors veto reclaim outright. \
                 (2) PERIODIC: the post-boot staleness task now runs the SAME restart pass on every \
                 30s tick, not only the stale-lane pass, so an orphan the boot pass skipped or timed \
                 out on is re-surfaced without waiting for the next restart. The stale-lane pass \
                 fails closed with `STALE_RECLAIM_OWNER_SCOPE_REQUIRED` before recovery, claim, or \
                 kill when a custom stale source cannot provide its runtime-owner scope; restore the \
                 production embedded SurrealDB stale source with its embedded-runtime descriptor rather than \
                 falling back to a session-wide reclaim. Selection, atomic claim, and crash-left \
                 in-progress recovery preserve the same exact `owner_runtime_instance_id` plus \
                 `owner_host_scope_id`, `sandbox_adapter_id IS NOT NULL`, and sorted authorized \
                 process-UUID set. `STALE_RECLAIM_PROCESS_SET_REQUIRED` means a custom source did \
                 not provide that snapshot and must be repaired before reclaim can resume. The \
                 atomic claim rejects the whole snapshot when the current open sandbox-owned set \
                 drifted after selection; re-scan rather than widening the old authorization. A foreign-owner \
                 or non-sandbox row that merely shares the session remains unclaimed, alive, open, \
                 and receives no STOP. \
                 (3) RUNNING-APP: a CLI child whose STOP could not be proven (`record_stop` left the \
                 row open, or terminate-and-reap failed) is reaped immediately by \
                 `Reclaim::run_owned_process`, an owner-scoped claim keyed on `process_uuid` with an \
                 explicit `owner_runtime_instance_id` predicate. This exists because official-CLI \
                 auth-status/preflight children historically carried no `parent_session_id` and were \
                 invisible to every session-keyed claim AND to `restart_sessions`. The hook runs only \
                 after the reserved STOP permit is released, on a dedicated thread with a bounded \
                 8s budget, and never from the guard's Drop path. \
                 Kill failure at boot is FAIL-OPEN by design and is stated here so the log is not \
                 misread: a `KillOutcome::Failed` row has NO STOP written, so it remains truthfully open \
                 and idempotently retryable. After a failed kill its claim is released and its fence \
                 cleared; a row whose recorded kill could not be confirmed keeps its claim. Boot \
                 therefore completes and reports it as `processes_kill_failed` (never as \
                 `processes_reclaimed`); the periodic pass retries it. \
                 The session stays held at every start in that signed-in session until the row has its STOP. \
                 The startup log line \
                 \"startup restart-resume outcome recorded against embedded SurrealDB\" and the JSON file \
                 named by `HANDSHAKE_STARTUP_RECOVERY_REPORT_FILE` show the number of held sessions as \
                 `sessions_held` and one text per session as `sessions_held_reasons`: the reason, \
                 `waiting_for_reclaim` or `cannot_be_closed_automatically`, the number of open process rows, \
                 and that this run does not resume the session. Both leave held sessions out of \
                 `sessions_recovery_failed`; the stored \
                 `kernel_restart_resume_report` row lists them in that field with the same text. \
                 A session is held for a second reason when records that a replay needs have no complete owner: at \
                 least one of account, principal, sign-in, access space and workspace is missing. These records are \
                 a checkpoint that is not older than the usable one, any checkpoint when there is no usable one, and \
                 an event after the usable checkpoint. Held then means that recovery neither resumes nor fails the \
                 session and leaves its rows as they are, because a replay without these records could end in an \
                 old state. No later start ends this hold by itself. A record with a complete owner other than the \
                 one of its session is left out of the replay without a warning. Unfinished sessions of another \
                 sign-in of the same account, principal, access space and workspace are named and not finished. \
                 Unfinished sessions stored without a complete owner are only counted, and not even that when they \
                 name another account, principal, access space or workspace. The hold, the named and the counted \
                 sessions stand only in the server log, as warnings of the target \
                 `handshake_core::restart_resume` that begin with `startup recovery holds session` or \
                 `startup recovery left`. They are not in `sessions_held`, `sessions_held_reasons`, the JSON file or \
                 the stored report; a session held for this second reason only counts there as examined. \
                 Fail-closed would permanently \
                 brick boot on non-Windows hosts, where the native reclaim adapter is unavailable and \
                 always returns Failed, and it cannot distinguish a correct refusal-to-kill (the \
                 pid-reuse identity fence) from a genuine reap failure. Store errors, surfacing \
                 errors, and a boot-reconcile TIMEOUT remain fail-closed and abort startup. \
                 RECOVERY-ONLY EXCLUSION: `HANDSHAKE_STARTUP_RECOVERY_ONLY=1` returns before the \
                 normal process-runtime composition; it composes the same process runtime from the \
                 one injected embedded store, runs one bounded restart-orphan reconcile pass, \
                 surfaces its report, drains reclaim and writer, and only then stops the embedded \
                 store. That process makes only the FIRST dead-owner observation. The observation is kept \
                 in memory and ends with the process, so a second recovery-only run does not complete the \
                 corroboration. Start the backend normally and leave it running until its periodic pass \
                 makes the second observation, at least 30s after the first. \
                 The embedded-runtime loopback lease is NEVER released while this process is alive: \
                 draining the process runtime releases it only after embedded SurrealDB proves this instance \
                 owns zero open lifecycle rows, and the guard's Drop path always retains it (the OS \
                 frees the socket at real process exit). Releasing it early is what advertises this \
                 instance as dead to every other Handshake instance's restart sweep, and the identity \
                 fence does not protect against that: it proves process generation, not liveness or \
                 ownership. Expect a retained-lease log line naming the open-row count on shutdown; \
                 that is correct behaviour, not a leak to fix. \
                 HBR-INT-009 posture: Flight Recorder / EventLedger is WIRED (ProcessOwnershipLedger \
                  rows + per-call Flight Recorder events); internal_diagnostics is WIRED through the native diagnostics path. Palmistry is WIRED as a local watcher: the app starts it and it keeps freeze and crash records on this computer, and \
                 Handshake imports the signed reports of freezes and crashes while its watcher is connected. Neither is the authority for these \
                 records).",
            ),
            section(
                "safety",
                "Fail-closed and embedding Flight Recorder events",
                "Master-spec §4.2.3.2(3): every LlmClient call emits a Flight Recorder event — \
                 the error/disabled paths too. On the default lane a fail-closed \
                 `DisabledLlmClient::completion` emits a zeroed-usage `llm_inference` FR event \
                 (error_kind `llm_disabled`) at CALL TIME, never at construction. The embedding \
                 lane is likewise Flight-Recorder-correlatable: \
                 `LocalModelRuntimeLlmClient::embedding` emits `data_embedding_computed` on \
                 success and an error FR event on failure, and the previously-silent \
                 `DisabledLlmClient::embedding` fallback now emits a call-time FR event \
                 (error_kind `embedding_disabled`) before returning EmbeddingUnsupported. \
                 Embeddings carry no TokenUsage, so the embedding FR event is a product extension \
                 of the §4.2.3.2(3)/§11.5 correlatable-call discipline, not a literal MUST.",
            ),
            section(
                "run_commands",
                "Proof commands",
                "Before running Cargo, set `CARGO_TARGET_DIR` to an absolute per-owner child of the \
                 external artifacts root, never to the shared `handshake-cargo-target` root. \
                 PowerShell: `$env:CARGO_TARGET_DIR = Join-Path $env:HANDSHAKE_ARTIFACTS_DIR \
                 'handshake-cargo-target/<owner-slug>'`. POSIX: \
                 `export CARGO_TARGET_DIR=\"$HANDSHAKE_ARTIFACTS_DIR/handshake-cargo-target/<owner-slug>\"`. \
                 For the embedded-ledger and local-routing suites, set \
                 `HANDSHAKE_SURREAL_TEST_STORE_ROOT` to an external test root; each proof allocates \
                 its store through `IsolatedSurrealTestStore`, whose bounded shutdown and cleanup \
                 diagnostics prove that the exact namespace/database and store were released. The \
                 process-ledger-writer suite drives the batcher in memory and opens no store. \
                 Exact Rust proof targets: \
                 `cargo test -j 4 --manifest-path src/backend/handshake_core/Cargo.toml --features test-utils,surreal-test-support --test embedded_model_surreal_ledger_tests` \
                   (a valid embedded load emits a pid-less START keyed on the minted UUIDv7, while \
                    invalid/duplicate returned identities receive distinct quarantine START rows; the graceful- \
                   shutdown sequence flushes the STOP through the background writer; after a failed \
                   unload the pid-less embedded START stays open; both the primary \
                   chat model and optional dedicated embedding model get START/STOP rows; supplied \
                   ledger START failure fails closed instead of leaving an active unledgered client); \
                  `cargo test -j 4 --manifest-path src/backend/handshake_core/Cargo.toml --features test-utils --test llm_client_local_routing_tests` \
                   (fail-closed and embedding Flight Recorder events on every call path, including \
                   DisabledLlmClient::embedding, with `data_embedding_computed` using the validated \
                   Flight Recorder payload shape); \
                  `cargo test -j 4 --manifest-path src/backend/handshake_core/Cargo.toml --features test-utils --test process_ledger_writer_tests` \
                   (reserved STOP capacity survives retained-batch store failure/recovery and \
                   invalid batch sizing fails closed); \
                  `cargo test -j 4 --manifest-path src/backend/handshake_core/Cargo.toml --features \"test-utils,candle-runtime-engine\" --lib model_runtime::candle::generate::activity_tests::bounded_stream_reserves_terminal_slot_and_cancellation_releases_full_worker -- --exact` \
                  and `cargo test -j 4 --manifest-path src/backend/handshake_core/Cargo.toml --features \"test-utils,llama-cpp-runtime-engine\" --lib llama_stream_reserves_terminal_slot_under_saturated_cancellation` \
                   prove saturated cancellation preserves the explicit terminal outcome. These are supporting deterministic proofs; MT-013 \
                  READY_FOR_VALIDATION additionally requires external embedded SurrealDB mode with \
                  `HANDSHAKE_SURREAL_TEST_STORE_ROOT` set to the dedicated test database and the template-mode variables unset, \
                  then the live real-load proof command \
                  `cargo test -j 4 --manifest-path src/backend/handshake_core/Cargo.toml --features \"test-utils,candle-runtime-engine\" --test candle_e2e_smoke mt013_real_candle_default_load_emits_process_ledger_start_stop -- --ignored --exact --nocapture` \
                  with `HANDSHAKE_TEST_CANDLE_MODEL_DIR` pointing at real Candle weights and output \
                  containing `[MT-013_REAL_CANDLE_LEDGER_DUMP]` with matching START/STOP rows. The \
                  deterministic suite exercises real embedded SurrealDB/EventLedger for the START, STOP \
                  and exact-scope claim legs; the live Candle command fails loudly when the real model directory is absent; \
                  there is no embedded SurrealDB or mock fallback.",
            ),
        ],
        anchors: vec![
            page_link("manual-toc"),
            spec_anchor("3.6.2"),
            spec_anchor("4.6.1"),
            spec_anchor("4.2.3.2"),
            NewManualAnchor {
                anchor_kind: "test",
                anchor_value: "embedded_model_ledger_tests".into(),
                http_method: "",
            },
            NewManualAnchor {
                anchor_kind: "test",
                anchor_value: "llm_client_local_routing_tests".into(),
                http_method: "",
            },
            NewManualAnchor {
                anchor_kind: "test",
                anchor_value: "process_ledger_writer_tests".into(),
                http_method: "",
            },
            NewManualAnchor {
                anchor_kind: "test",
                anchor_value: "candle_e2e_smoke::mt013_real_candle_default_load_emits_process_ledger_start_stop".into(),
                http_method: "",
            },
        ],
    }
}

fn page_dedicated_embedding_model_routing() -> NewUserManualPage {
    NewUserManualPage {
        slug: "dedicated-embedding-model-routing".into(),
        title: "Dedicated Embedding Model Routing".into(),
        page_kind: "surface_guide",
        audience: "model_and_operator",
        spec_anchors: vec!["4.2.3.2".into(), "4.6.3".into()],
        sections: vec![
            section(
                "purpose",
                "What this surface is",
                "LoomSearchV2 semantic indexing/search uses a dedicated local embedding model when one is configured. The default chat/completion model remains the LlmClient profile identity, but embedding calls are routed through `ModelCatalog::embedding_model_for_dim(768)` and require a READY local registration with `supports_embedding=true` and `embedding_dimension=768`. A chat-only model is never used as an embedding fallback.",
            ),
            section(
                "startup",
                "Configure the second local model",
                "The primary chat model uses `HANDSHAKE_LOCAL_MODEL_PATH`, `HANDSHAKE_LOCAL_MODEL_SHA256`, `HANDSHAKE_LOCAL_MODEL_BINDING`, and `HANDSHAKE_LOCAL_MODEL_NAME`. The optional embedding model uses the parallel `HANDSHAKE_LOCAL_EMBEDDING_MODEL_PATH`, `HANDSHAKE_LOCAL_EMBEDDING_MODEL_SHA256`, `HANDSHAKE_LOCAL_EMBEDDING_MODEL_BINDING`, `HANDSHAKE_LOCAL_EMBEDDING_MODEL_NAME`, and `HANDSHAKE_LOCAL_EMBEDDING_MODEL_DIMENSION` variables. The embedding dimension defaults to 768, matching `LOOM_SEARCH_EMBEDDING_DIM` and the `loom_block_search_index.embedding vector(768)` contract.",
            ),
            section(
                "workflows",
                "Reindex and search",
                "On reindex, LoomSearchV2 resolves the READY 768-dimensional embedding registration and calls `LlmClient::embedding` with that registration's per-boot UUIDv7. The durable search row stores a stable embedding-space key in `loom_block_search_index.embedding_model` (`embedspace:<artifact_sha256>:dim:<dimension>`), not the per-boot routing UUID. On search, the query vector carries the same `query_embedding_model` embedding-space key; embedded SurrealDB computes vector similarity only against rows whose stored `embedding_model` matches, preventing cross-model vector-space contamination while preserving same-model scoring across restart.",
            ),
            section(
                "failure_modes",
                "Fallback and recovery",
                "If no READY 768-dimensional embedding-capable registration exists, LoomSearchV2 degrades to keyword/trigram search with `semantic_available=false` and `SemanticUnavailableReason::NoModel`; it does not call the chat model as an embedding fallback. If a selected embedding runtime returns a vector whose length is not 768, LoomSearchV2 emits `FR-EVT-LOOM-SEMANTIC-DEGRADED`, returns keyword/trigram results, and surfaces `SemanticUnavailableReason::DimMismatch`. Repair by configuring a model whose declared and actual embedding dimension are both 768, then reindex affected blocks. HBR-INT-009 posture: Tier-1 Flight Recorder/EventLedger is WIRED through the `data_embedding_computed` and `FR-EVT-LOOM-SEMANTIC-DEGRADED` events plus the `loom_block_search_index.embedding_model` provenance path. Tier-2 internal_diagnostics is WIRED through the native producer and Problems projection. Tier-3 Palmistry is WIRED as a local watcher: the app starts it and it keeps freeze and crash records on this computer, and \
                 Handshake imports the signed reports of freezes and crashes while its watcher is connected. Palmistry does not read the selected-model receipts, and neither tier is their authority (correlation `palmistry://wp1/dedicated-embedding-model/selected-model-receipts`).",
            ),
            section(
                "run_commands",
                "Proof commands",
                "Exact Rust proof targets: `cargo test --target-dir ..\\Handshake_Artifacts\\handshake-cargo-target --manifest-path src/backend/handshake_core/Cargo.toml --features test-utils --test model_registry_tests mt016_model_capabilities_declare_embedding_dimension_and_validate_consistency -- --exact`; `cargo test --target-dir ..\\Handshake_Artifacts\\handshake-cargo-target --manifest-path src/backend/handshake_core/Cargo.toml --features test-utils --test model_catalog_tests mt016_catalog_selects_ready_embedding_capable_model_distinct_from_chat -- --exact`; `cargo test --target-dir ..\\Handshake_Artifacts\\handshake-cargo-target --manifest-path src/backend/handshake_core/Cargo.toml --features test-utils --test llm_default_boot_resolution_tests mt016_default_boot_registers_distinct_embedding_model_when_configured -- --exact`; `cargo test --target-dir ..\\Handshake_Artifacts\\handshake-cargo-target --manifest-path src/backend/handshake_core/Cargo.toml --features test-utils,surreal-test-support --test mt016_surreal_loom_search_tests mt016_surreal_registration_index_search_are_idempotent_and_restart_stable -- --exact`; `cargo test --target-dir ..\\Handshake_Artifacts\\handshake-cargo-target --manifest-path src/backend/handshake_core/Cargo.toml --features test-utils,surreal-test-support --test mt016_surreal_loom_search_tests mt016_no_dedicated_embedding_selection_never_calls_chat_fallback -- --exact`; `cargo test --target-dir ..\\Handshake_Artifacts\\handshake-cargo-target --manifest-path src/backend/handshake_core/Cargo.toml --features test-utils --test user_manual_behavior_coverage_tests dedicated_embedding_model_behaviors_have_manual_coverage -- --exact`.",
            ),
        ],
        anchors: vec![
            page_link("manual-toc"),
            page_link("notes-loom-surface"),
            page_link("embedded-model-lifecycle-ledger"),
            spec_anchor("4.2.3.2"),
            spec_anchor("4.6.3"),
            NewManualAnchor {
                anchor_kind: "test",
                anchor_value: "dedicated_embedding_model_tests".into(),
                http_method: "",
            },
        ],
    }
}

/// The file behind `HANDSHAKE_OFFICIAL_CLI_CONFIG_PATH`, as `api/model_access.rs` reads it.
fn official_cli_configuration_section() -> NewManualSection {
    section_with_json(
        "inputs_outputs",
        "Configure an official CLI",
        "`HANDSHAKE_OFFICIAL_CLI_CONFIG_PATH` names a JSON file and is the only way to offer an \
         official CLI. PATH is not searched. Without the variable no official CLI can be \
         launched or logged in to from Handshake; the log then only has the warning \
         `official_cli_configuration_unavailable`. The file holds one record, or a list \
         `[record, record]` with one record for `codex` and one for `claude_code` to offer both side by \
         side; two records for one provider are refused, and a mistake in one record refuses the whole \
         file. The body of this section shows one record, for Codex on Windows.\n\n\
         The variable must hold an absolute path. The file is at most 1 MiB, every field is \
         required, and an unknown field is refused. `version` is 1 and `configured` is true. \
         `provider` is `codex` or `claude_code`. `executable_path` is an existing file, absolute \
         or relative to the folder of the JSON file; a shell or script interpreter is refused, \
         and for Codex on Windows it must be the installed codex.cmd. `args_template` holds the \
         arguments: `{model}` stands alone directly after `--model`, and `{prompt}` must occur. \
         For Codex the arguments start with `exec`, contain `--json` and end with `{prompt}`, \
         and `output_format` is `json_stream`; for Claude Code it may also be `json` or \
         `raw_text`. `env_vars` may be empty. `working_dir` is an existing folder or null. \
         `timeout_seconds` is above 0. `model_allowlist` names at least one model that may be \
         used. An answer may have up to 8 MiB (8388608 bytes). A larger one is an error, `official CLI \
         answer is larger than 8388608 bytes; the cut answer is not a result`, also when parts of it were \
         already shown: ask for a shorter answer. Put no key or token in the file: the login belongs to the CLI.\n\n\
         The backend reads the file each time a workspace is activated. With a mistake in it the \
         workspace does not become active, and the log says `scoped model access initialization \
         failed` with the reason. Correct the file, or remove the variable and \
         start Handshake again. After that, log in under Settings > Cloud Models.",
        json!({
            "version": 1,
            "configured": true,
            "provider": "codex",
            "executable_path": "<folder of the npm programs>/codex.cmd",
            "args_template": ["exec", "--json", "--skip-git-repo-check", "--model", "{model}", "{prompt}"],
            "output_format": "json_stream",
            "env_vars": {},
            "working_dir": null,
            "timeout_seconds": 600,
            "model_allowlist": ["<model name>"]
        }),
    )
}

/// The file behind `HANDSHAKE_GENIEX_CONFIG_PATH`, as `backend_runtime/genie_x.rs` reads it.
fn genie_x_configuration_section() -> NewManualSection {
    let policy = json!({
        "policy_id": "my-policy",
        "revision": 1,
        "owner_account_id": "<account id>",
        "access_space_id": "<access space id>",
        "workspace_id": "<workspace id>",
        "work_profile_id": "<selected Work Profile>",
        "work_profile_version": 1,
        "role_id": "<selected role>",
        "capability_profile_ref": "<as in the role route>",
        "model_ref": "<engine profile id>",
        "engine_id": "genie_x_llama_cpp",
        "artifact_id": "my-local-model",
        "artifact_sha256": "<content_sha256 of the model>",
        "trust_class": "reviewed",
        "isolation_tier": "tier1_container",
        "required_capabilities": ["win32_native_fidelity", "high_stdio_throughput"],
        "requested_net_policy": "deny_all",
        "effective_attached_network_mode": "deny_all",
        "resource_limits": {"memory_bytes": 8589934592u64, "cpu_cores": 4, "timeout_ms": 600000},
        "startup_timeout_ms": 60000
    });
    section_with_json(
        "inputs_outputs",
        "Register a GenieX model for local chat",
        "`HANDSHAKE_GENIEX_CONFIG_PATH` names a JSON file and is the only way to register a \
         GenieX model. The backend reads the file each time a workspace is activated. The body of \
         this section shows the format; every field is required except `local_execution_policies`, \
         and an unknown field is refused.\n\n\
         Paths may be absolute or relative to the folder of the file. The folder in `data` holds \
         the GenieX model store with its folder `models`. `selector` is the name of the model in \
         that store, a colon and the quantization. `model_id` is a name of your choice, unique in \
         the file. `files` lists every file of the model that its geniex.json names, and \
         geniex.json itself, with exact size and SHA-256 in lower case. `environment` may be empty; \
         a TMP, TEMP or TMPDIR in it must be an existing absolute folder outside the program, \
         working and data folders. The file holds 1 to 32 models and is at most 1 MiB. \
         `max_workers` is 1 to 32, `chunk_bytes` at most 65536, `admission_bytes` at most \
         `max_in_flight_bytes`, and no limit may be 0.\n\n\
         Two kinds of language model are accepted. Engine genie_x_llama_cpp takes a GGUF model in \
         Q4_0 on the devices cpu and npu; its `content_sha256` is the SHA-256 of the main model \
         file. Engine genie_x_qairt takes a compiled QAIRT bundle with genie_config.json, only on \
         the device npu; its `content_sha256` is the SHA-256 of the canonical JSON \
         {files, schema}, where schema is handshake.geniex.qairt-bundle@1 and files is the list of \
         this file with forward slashes. Every other kind is refused.\n\n\
         A mistake in the file does not leave out one model: the workspace does not become \
         active, and the log says `configured GenieX startup failed`. Correct the file, or remove \
         the variable, and start again.\n\n\
         Then make a profile in Settings > Engine Profiles with the same model ID, SHA-256, \
         engine and device. Local chat needs such a profile. A launch also needs exactly one \
         entry in `local_execution_policies` for the account, access space and workspace, the selected Work \
         Profile with its version and role, and the engine profile; the role route has \
         `provider_ref` = `local_runtime` and the ID of the engine profile as `model_ref`. Without \
         that entry the launch is refused. Its memory and time limits may not exceed `admission_bytes`, \
         `spawn_timeout_ms` and `operation_timeout_ms`. Models on the engines inside the backend, `llama_cpp` and \
         `candle`, need no such entry; `Make an engine profile for a model inside the backend` says how they \
         get a profile and who may start them.",
        json!({
            "schema": "handshake.geniex.host-configuration@1",
            "executable": "bin/geniex.exe",
            "executable_sha256": "<64 lower-case hex digits>",
            "cwd": "bin",
            "data": "store",
            "environment": {},
            "models": [{
                "model_id": "my-local-model",
                "selector": "<name in the store>:Q4_0",
                "engine": "genie_x_llama_cpp",
                "devices": ["cpu"],
                "content_sha256": "<64 lower-case hex digits>",
                "files": {
                    "geniex.json": {"bytes": 1234, "sha256": "<64 lower-case hex digits>"},
                    "<model file>.gguf": {"bytes": 1234567, "sha256": "<64 lower-case hex digits>"}
                }
            }],
            "local_execution_policies": [policy],
            "max_workers": 1,
            "max_in_flight_bytes": 8589934592u64,
            "admission_bytes": 8589934592u64,
            "spawn_timeout_ms": 60000,
            "operation_timeout_ms": 600000,
            "chunk_bytes": 65536,
            "stdout_bytes": 16777216,
            "stderr_bytes": 1048576
        }),
    )
}

fn page_operator_chat_launch() -> NewUserManualPage {
    NewUserManualPage {
        slug: "operator-chat-launch".into(),
        title: "Operator Chat / Launch Work-Surface".into(),
        page_kind: "surface_guide",
        audience: "model_and_operator",
        spec_anchors: vec!["4.3.9.2.5".into(), "4.3.9.4.4".into()],
        sections: vec![
            section(
                "workflows",
                "Local Engine Profile choice and ordinary audited launch",
                "First create/inspect the intended workspace profile in Settings > Engine Profiles. The pane reads the backend inventory by itself when a workspace opens; Refresh models (operator-chat.action.refresh-models) reads it again. A local row uses operator-chat.profile.<fingerprint> and displays profile ID/revision, engine, device and preset. Same-model distinct profiles remain separate. A local row requires both the backend ready flag and a validated full snapshot. Active is only a candidate label; it does not override readiness or accept automatically. Clicking a local row is pending choice, not an audited launch.\n\n\"Your chat in this workspace\" is already chosen as the owner session; another listed one can be chosen. Check the folder/worktree (operator-chat.picker.folder), and prompt (operator-chat.input.prompt), then Launch (operator-chat.action.launch). The ordinary POST /operator-chat/launch request carries top-level engine_profile with the entire canonical snapshot/fingerprint and these complete original inputs. Coordinator-owned genuine run/lane/Locus preparation and selection audit precede the factory; consume the same original request/run binding once. Audit or validation failure must not create a runtime. Retain full ID/revision, artifact digest, engine, preset/options, device and fingerprint in audit/run/lane/session lineage. Recovery uses that pinned snapshot, never a later active lookup. GenieX QAIRT and GenieX llama_cpp use the profile executor, with no model-ID-only Candle or official-CLI substitute.\n\nOnly a matching successful response echoing the captured engine_profile promotes the local candidate. Request ownership and current account/workspace context reject late acknowledgements. Inspect operator-chat.launch.status, operator-chat.error and durable transcript; a click is not launch success. The \
                 answer to a launch comes when its turn has ended, and the native app waits up to 330 seconds \
                 for it; meanwhile it shows what the model has written (operator-chat.written). When the connection of the request closes earlier, the launch goes on without its \
                 caller; `Pick a model + folder, launch, and watch the transcript` says for how long and how to \
                 read the text. Changing workspace does not cancel backend execution. Returned but unaccepted references can remain visible as Unaccepted launch response after switching back to their original workspace only while the original account and factory lifetime remain active. Inactive-account handling clears entries, and account binding replaces the factory; this in-memory retention promises no recovery across logout/relogin or app restart. operator-chat.launch-recovery.dismiss.<ui_key> dismisses returned references only: ui_key is a stable client recovery identity, not a run ID or cancellation receipt. Within that same active account/factory lifetime, return to the original workspace to inspect retained references; never infer cleanup from a closed pane or blindly launch again.\n\nThese are source-declared workflow/correlation contracts. Coverage does not prove selected engine/device success, process cleanup or independent acceptance; obtain actual operation evidence separately.",
            ),
            section(
                "workflows",
                "Make an engine profile for a model inside the backend",
                "A model that the backend itself has loaded (HANDSHAKE_LOCAL_MODEL_PATH, engine `candle` or \
                 `llama_cpp`) answers in a chat only with an engine profile.\n\n\
                 The model stays loaded between two messages. A chat uses the model that the backend loaded at its \
                 start when the engine, the files and the CPU are those of the profile. Otherwise it loads one \
                 other model, which is released after 10 minutes without a chat \
                 (`HANDSHAKE_CHAT_MODEL_IDLE_SECS`, `0` releases it after each answer), when 90 percent of the \
                 memory is in use, when a chat needs another model and when the backend closes. The Flight \
                 Recorder shows each load and unload as `system` with `hsk.local_model_residency@1`.\n\n\
                 1. In Runtime Chat click \"Choose a model\" (`runtime-chat-choose-model`); in Operator Chat click \
                 \"Refresh models\".\n\
                 2. A loaded model without a profile has a button \"Local: <name> needs a profile. Make one with \
                 the standard settings\" (`operator-chat.needs-profile.<first 12 digits of the digest>`, in Runtime \
                 Chat with `runtime-chat.` in front). Click it. The app stores the profile in this workspace and \
                 chooses it. Nothing is made without the click.\n\
                 3. To change it, open Settings > Engine Profiles and use Edit. For another profile of the same \
                 model copy its digest, format and context length; the engines there are \"Built-in Candle\" and \
                 \"Built-in llama.cpp\". A model that is not loaded gets its profile from the model folder of that \
                 page.\n\n\
                 The standard settings: a context limit of 8192 tokens, or the context length of the model when that \
                 is less; an answer of at most half of it, and at most 4096 tokens; temperature 0.7, top K 40, top P \
                 0.95, min P 0.05 (llama.cpp only), seed 0. Top K 0 is no limit.\n\n\
                 Limits:\n\
                 - These engines run on the CPU only (`device` = `cpu`). The backend never moves a run with a profile \
                 to a graphics card.\n\
                 - Only the Owner of the workspace, signed in as a person, may start them. An agent, a Member, a \
                 delegated session or a service is refused, because the check of the Work Profile does not cover \
                 these engines yet (DEX-EP-013).\n\
                 - Mamba2 and RWKV models do not state a context length, so they can have no profile yet. The chat \
                 says so in one line.\n\
                 - The prompt and the longest answer together must fit into the context limit. When they do not, the \
                 launch answers 400 `engine_profile_prompt_too_long` with `tokens_too_many`, and the model has not \
                 run.\n\
                 - The files of the model must be those that the profile names. For safetensors the digest covers \
                 the weights, config.json and tokenizer.json together. After a change of a file make a new profile.\n\n\
                 Over the API: a row of `local` in `GET /operator-chat/models` carries `standard_engine_profile`, a \
                 whole snapshot. Send it as `snapshot` of the operation `create` to `POST \
                 /workspaces/:workspace_id/engine-profiles`, read the models again, and launch with the new row. \
                 `no_engine_profile_reason` says instead why there is none: `context_length_unknown`, \
                 `model_files_unreadable`, or `has_engine_profile` when the model has a row with its profile.",
            ),
            section(
                "purpose",
                "What this surface is",
                "Open RUN > Open Operator Chat to reach the native operator chat/launch pane \
                 (PaneType::OperatorChatLaunch). The stable menu action is `menu.models.operator-chat`. \
                 The picker lists the model lanes LOCAL / BYOK cloud / official CLI / SUBAGENT. Choose a \
                 model, the session's folder/worktree and a prompt, then launch. `POST /operator-chat/launch` \
                 starts a local model with an engine profile, one cloud model, a command-line tool or a helper \
                 agent. A chat with one of the last three, or with a model inside the backend (`candle`, \
                 `llama_cpp`), starts only for the Owner of the workspace, signed in as a person. A Member, an agent, a delegated session or a service is refused, and nothing is \
                 started or stored. A local model without an engine profile is refused, and so is a field that \
                 the route does not know (422). Every person has one own chat session in every workspace, so a \
                 first chat needs no other session. `own_session_id` of `GET /operator-chat/models` names it, and \
                 the first launch with that id as `owner_session_id` opens it. It belongs to one account, sign-in \
                 identity and workspace: every other caller that names it gets 400 `invalid_owner_session`. The persisted Settings > Swarm default remains an open requirement. \
                 The selected lane is structured as \
                 `lane_kind` + `model_id`, with \
                 `cloud_provider` or `cli_provider` attached when the selected row needs a provider. \
                 SUBAGENT rows are no-OS Dexterity lanes owned by the SubagentManager; they carry \
                 no process id and use `no_os_process_reason_ref` instead. \
                 The launched conversation, the model's exposed reasoning/thought, and its tool \
                 calls are captured as typed ModelLaneMessage records under a live ModelLaneRun \
                 and mirrored to the Flight Recorder. `GET /operator-chat/models` is the canonical \
                 picker inventory: it returns local, BYOK, official-CLI, subagent, excluded, and \
                 governed session rows without exposing secret key material. A local model without an \
                 engine profile is listed with `chat_requires_engine_profile = true`: a chat with it is \
                 refused, but when it is `ready` a routing stage can run it. A GenieX model runs only with a \
                 profile, so without one it is never `ready`.\n\n\
                 Each Launch starts a new run. With `previous_run_id`, the last run of the chat, the model also \
                 gets the earlier prompts and answers of that chat; both chat panes send it by themselves, and \
                 \"New chat\" (`operator-chat.action.new-chat`) begins without them. The backend reads the \
                 earlier turns itself, with the caller's right to read, only from ended runs of the same login \
                 and the same owner session, and records that read in the Flight Recorder (run ids and a hash). \
                 Any other run answers 409 `previous_chat_unavailable`, and no model starts. For a cloud model \
                 the stored consent names the number, the size and the SHA-256 of the turns that go along. The oldest \
                 turns stay out when they no longer fit: a model inside the backend has the context limit of its \
                 engine profile, a local model that runs as a program gets two bytes for each token of that limit \
                 without the answer, a cloud model gets at most 98,304 bytes of earlier turns, and a command-line \
                 tool, the local program too, what fits in its command line. `HANDSHAKE_CHAT_HISTORY_BYTES_<PROVIDER>` (for example \
                 `_ANTHROPIC`, `_OPENAI`, `_CODEX`) sets another number of bytes. `history` in the answer gives \
                 `sent_turns` and `older_left_out`. A helper agent gets no earlier turns.\n\n\
                 While the model writes, `GET /operator-chat/launch/:launch_id/answer` gives the same login the \
                 text so far: `text`, and `end`, which is null until the last part has come and then `completed`, \
                 `cancelled` or `failed`. The panes read it four times a second (`operator-chat.written`). A model \
                 inside the backend and a cloud model write word by word, a command-line tool gives each finished \
                 message, and GenieX gives the whole answer at its end. This text is only in memory, up to ten \
                 seconds after the end; what counts is the transcript.\n\n\
                 \"Stop\" (`operator-chat.action.stop`, in Runtime Chat `runtime-chat-cancel`) ends the running \
                 answer. For that the launch carries a `launch_id`, a new UUID of the client, and `POST \
                 /operator-chat/launch/:launch_id/stop` of the same login ends it: no further output of the model \
                 is taken, the process is ended, the lane and the model session are cancelled, and the launch \
                 itself answers 409 `chat_stopped`, with the `run_id` of the stopped message once that is stored. \
                 What the model had written stays in the transcript. The stop answers 404 `chat_not_running` when \
                 the launch has ended or has only just been sent; the panes repeat it until the launch has ended. \
                 The chat goes on after a stop: the next message takes along the stopped message and what was \
                 written of its answer, without unfinished thoughts.\n\n\
                 After a new login the \
                 pane is empty and a new chat begins. The \
                 chats of earlier logins can be listed and read over the API (`GET /operator-chat/earlier-chats` \
                 and `GET /operator-chat/transcript/:run_id`); in the pane they are in the closed fold \"Earlier \
                 chats and runs\" (`operator-chat.earlier`). \"Read\" (`operator-chat.earlier.read.<run_id>`) \
                 shows the stored text of a chat. The fold also names runs that were cut off or have no recorded \
                 end, without a text. It is for reading only: an earlier chat cannot be continued. \"Refresh\" \
                 (`operator-chat.earlier.refresh`) asks again, \"Show more\" (`operator-chat.earlier.more`) \
                 shows older ones.\n\n\
                 `notes` of the model list names what the list had \
                 to leave out: `engine_profiles_unavailable` when no engine profile could be read, \
                 `engine_profile_damaged` when a damaged one is missing.\n\n\
                 The model list, the selection, the launch, the transcript and both concurrency routes \
                 answer only the signed-in session that the workspace is mounted for \
                 (`x-hsk-session-token` with `x-hsk-channel-binding-token`). While a workspace is mounted, \
                 every other caller gets the same 403 `HSK-403-PROTECTED-RESOURCE`, whatever run, owner \
                 session or body it names; while none is, every caller gets 503 with code \
                 `workspace_activation_required`.",
            ),
            genie_x_configuration_section(),
            section(
                "workflows",
                "Designate a running session as validator",
                "`POST /operator-chat/validator-designation` binds one running session to one \
                 validation. Only the Owner account may call it, signed in as a person in the session \
                 that the workspace is mounted for, with Create + `fs.write` and Read + `fs.read` on \
                 that workspace.\n\n\
                 First read `GET /operator-chat/models`. Its list `running_sessions` has one row for \
                 each running chat session that this login started, in the order of their start: \
                 `lane_id`, `run`, `runner` {instance_ref, spawn_generation} and \
                 `launch_plan_hash_checked`. It can be read again at any time. Only a session from a \
                 direct launch with `POST /operator-chat/launch` can be designated. Sessions of \
                 routing stages and of the shared cloud batch of a single run cannot, nor can a \
                 subagent lane from that route, which has no running session; they are not in the \
                 list. It also leaves out ended sessions and sessions of any other login, also of the \
                 same person; this login cannot designate them.\n\n\
                 The body has exactly these fields:\n\
                 - `run` and `runner`: copy them from the row, and add `launch_plan_hash` to `run`, a \
                 SHA-256 in 64 lower-case hex characters. `launch_plan_hash_checked` is false for \
                 every session that is listed today: it has no launch plan, so the value is stored \
                 without a check and proves nothing about a plan.\n\
                 - `scope`: from `GET /authority/session` take account_id as `owner_account_id`, \
                 principal_id as `actor_principal_id`, session_id as `authenticated_session_id`, and \
                 `access_space_id`; from `GET /workspaces` take the id of the mounted workspace as \
                 `workspace_id`.\n\
                 - `operation_id`: a new UUID, not only zeros.\n\
                 - `action` {action_id, request_id, idempotency_key}, `subject` {artifact_ref, \
                 manifest_ref, version, sha256}, `expected` {aggregate_id, aggregate_version, \
                 base_ref, base_vector_ref, schema_id} and `retention` {policy_ref, authority_class, \
                 replay_policy_ref, artifact_retention_ttl_days}: the caller makes them. \
                 `aggregate_version` is a whole number. `base_ref`, `base_vector_ref` and \
                 `artifact_retention_ttl_days` can be null. `sha256` has 64 lower-case hex \
                 characters. The route does not check whether the subject exists.\n\
                 - `requested_task_snapshot` {format_version, task_id, claimed_revision, operations}: \
                 `format_version` is 1, `task_id` is not blank, has at most 512 characters and no \
                 control characters other than line breaks and tabs, `claimed_revision` is a whole \
                 number from 0. `operations` holds exactly two entries {tool, resource_kind, \
                 external_resource_id, action, capability_id}, one with `delegate_workspace_create`, \
                 `create` and `fs.write`, one with `delegate_workspace_read`, `read` and `fs.read`; \
                 in both, `resource_kind` is `workspace` and `external_resource_id` the id of the \
                 mounted workspace. Unknown fields are refused.\n\n\
                 The other text fields of `action`, `subject`, `expected` and `retention` must not be \
                 empty, longer than 512 characters or hold control characters other than line breaks \
                 and tabs. `action_id` and `idempotency_key` must not be blank. Use a new \
                 `operation_id`, `action_id` and `idempotency_key` for every designation.\n\n\
                 The exact repeat of a finished designation gets the same answer again and stores \
                 nothing more, but only in the same backend process, while the session runs and \
                 within the time limit of the first request (300 seconds unless configured). If the \
                 session has recorded a message since the first request, the repeat answers 500; the \
                 designation stays valid and nothing more is stored.\n\n\
                 It stores a principal and a login of its own for the runner, two grants for them, \
                 the link to the launch and an EventLedger event. The answer is {request, event, \
                 content_hash}. A validator verdict later names the designation as \
                 `eventledger://validator-designation/<event_id>`. A session is designated once; a \
                 different designation of it is refused.\n\n\
                 Refusals:\n\
                 - 403 `HSK-403-PROTECTED-RESOURCE`: no valid login, a login without the rights, not \
                 the Owner, another login than the one the workspace is mounted for, or a wrong scope \
                 header. The answer does not tell these apart, and this request stores no \
                 designation. The rights are checked before the text fields and the task snapshot. \
                 403 `resource_access_denied`: the access of the mounted workspace has ended.\n\
                 - 400 `bad_request`: the scope, the run or the runner does not match the launch, a \
                 text field is not as described above, `action_id` or `idempotency_key` is blank, \
                 `operation_id` holds only zeros, or `requested_task_snapshot` cannot be read or does \
                 not fit. No login, grant or designation is stored, and the session and the \
                 `operation_id` stay free: send the corrected request with the same `operation_id`. \
                 400, 415 or 422 in plain text: the body cannot be parsed; a `sha256` or \
                 `launch_plan_hash` that is not 64 lower-case hex characters answers 422.\n\
                 - 409 `validator_designation_ids_used`: this login already used the `action_id`, the \
                 `idempotency_key` or the `operation_id` for another designation. Nothing is stored. \
                 If the session has no designation yet, send the request again with new ids.\n\
                 - 500 `launch_failed_closed`: the session is unknown or no longer runs, it is \
                 already designated otherwise, the `operation_id` is known in this backend process \
                 from another login, another kind of operation or an earlier attempt with other \
                 content, another request with the same ids arrived at the same time, the session has \
                 recorded a message since the first request, the store failed after the first check \
                 of the rights, the rights ended meanwhile, or the write failed or its end is \
                 unknown. The answer does not tell these apart; read the EventLedger before a new \
                 attempt. 500 `model_lane_error`: the run or the stored designations could not be \
                 read; nothing is stored. 500 `validator_designation_projection_unavailable`: stored, \
                 but the answer could not be built.\n\
                 - 503 `store_unavailable`: the store failed while the login or the rights were \
                 checked. 503 `workspace_activation_required`, `operator_chat_authority_unavailable` \
                 or `resource_scope_authority_unavailable`: no workspace is mounted, or a service of \
                 the backend is missing.",
            ),
            section(
                "workflows",
                "Review an artifact with a validator",
                "A validator is a second model that reviews the text of a chat message before another model \
                 works on it, and the result afterwards. Only the workspace Owner can do this, signed in as a \
                 person. The pane has no buttons for steps 1 to 4 yet; use the routes in this order. Step 5 can \
                 also be done in the pane, see `Answer waiting work in Operator Chat`. Every \
                 `operation_id` is a new UUID version 7.\n\n\
                 1. Approve the text: `POST /operator-chat/artifact-approval` with `operation_id`, \
                 `source_run_id`, `source_message_id`, `policy` (`validator_lane`) and `stages` with one entry \
                 (`stage_id`, `lane_kind`, `model_id`, `cli_provider`) for each model stage. The product copies \
                 the text of the message into a new run, fixes the launch plan with the lane of the validator \
                 and stores your approval. The answer names `context`, `message_id`, `artifact`, `launch_plan`, \
                 `validator_lane_id`, `operator_authority_ref` and `designation`; keep them for the next steps. \
                 The same request again gives the same answer. Another request with the same `operation_id` is \
                 refused with 409 `artifact_approval_id_used`. The approval alone starts nothing. The source \
                 must be a chat message that is stored with its whole text. A stage with an API key (`lane_kind` \
                 `cloud`) is refused, because it needs a consent for its own lane.\n\n\
                 2. Start the validator runner: `POST /operator-chat/launch` with `validator_runner` {`run_id`, \
                 `lifetime_seconds` (optional)}, where `run_id` is the new run. This starts the session that \
                 reviews, not a chat. It takes no `engine_profile`, and it is a local model or an official CLI; \
                 a cloud model with an API key is refused, because no consent covers the texts under review, and \
                 a genie_x model, because it needs an engine profile. Give the runner an empty folder of its own \
                 as `working_dir`: a runner in the folder of the candidate locks it, and the candidate then \
                 fails. The answer names `runner`, `lane_id` and `ends_at_utc`. With the default settings the \
                 runner lives 1800 seconds: three model calls and 900 seconds for your own steps. \
                 `lifetime_seconds` can ask for another time, but not for less than three calls, and the runner \
                 never outlives your login. It holds one session place, its folder and its memory until it ends. \
                 A refusal is 409 `validator_runner_refused` with a `code`; `needed` and `available` give the \
                 numbers. At least two sessions must be allowed at the same time.\n\n\
                 3. Designate it: `POST /operator-chat/validator-designation` as described above. Take `run`, \
                 `subject`, `expected` and `retention` from the field `designation` of the approval, and \
                 `runner` from the answer of step 2.\n\n\
                 4. Let it review and start: `POST /operator-chat/routing/lifecycle` with `execution_id`, \
                 `context` (from the approval), `stages` (the model stage with its `lane_id` from `launch_plan` \
                 and its selection) and `decision` {`operation_id`, `approval_ref`, `designation_ref`, \
                 `criteria`}. Leave out `selecting_decision_id` and `authority`: the product makes them. \
                 `approval_ref` is `operator_authority_ref` from the approval, `designation_ref` is \
                 `eventledger://validator-designation/` followed by the `event_id` of the designation, and \
                 `criteria` are 1 to 128 sentences that the validator checks. The folder of the model stage must \
                 be free. If the validator recommends to accept, the execution starts and `decision.started` is \
                 true. With any other answer nothing starts, and `decision.report` or `decision.unusable_answer` \
                 says why. `recommend_changes` ends the runner; after an unusable answer send the request again \
                 with a new `operation_id`. The same request again goes on where it stopped and never reviews \
                 twice.\n\n\
                 5. Let it review the result: when the execution has the status `awaiting_authority`, send `POST \
                 /operator-chat/routing/validator-review` with `execution_id`, `stage_id` `validator-verdict`, \
                 the same `designation_ref`, a new `operation_id` and `criteria`. If the runner recommends to \
                 accept, the execution succeeds; if it recommends changes, the execution fails. In both cases \
                 the runner signs its report, and the runner and its lane end. If it cannot review or its answer \
                 cannot be used, `review.signed` is false and the stage still waits: ask again with a new \
                 `operation_id`, or cancel. `review.answer_ref` names the stored full text of the review. If the \
                 answer of the request is lost, send the same request again; it never reviews twice.\n\n\
                 A refusal in step 4 or 5 is 409 `routing_decision_refused` with a `code`; `needed` and \
                 `available` are seconds or sessions.\n\
                 - Before the start: `decision_and_authority_are_made_here`, `designation_unknown`, \
                 `run_of_no_artifact_approval`, `policy_is_not_validator_lane`, `approval_of_another_run`, \
                 `designation_of_another_artifact`, `operation_id_used`, `input_of_another_artifact`, \
                 `another_validator_lane`, `stages_differ_from_the_plan`, `model_differs_from_the_plan`, \
                 `runner_has_ended`, `runner_is_busy`, `runner_ends_too_early`, `no_free_session`, \
                 `folder_in_use`, `execution_exists`, `execution_or_runner_in_use`, `review_without_result` (use \
                 a new `operation_id`), `execution_cancelled`, `validator_lane_of_another_runner`.\n\
                 - At the second review: `no_validator_route` (this program did not start the route, or it was \
                 restarted), `stage_does_not_wait_yet`, `stage_has_ended`, `stage_lease_has_ended`, \
                 `designation_of_another_artifact`, `not_the_validator_stage`, \
                 `validator_lane_of_another_runner`, `runner_wrote_the_candidate`, `candidate_is_missing`, \
                 `runner_is_busy`, `runner_has_ended`, `runner_ends_too_early` (the runner must live for one \
                 more call and 30 seconds), `operation_id_used`, `signed_review_waits` (repeat the request whose \
                 review is signed) and `review_without_result`.\n\
                 409 `routing_stage_does_not_wait` means that the stage ended or its lease ran out before the \
                 signed review reached it. 409 `routing_execution_changed` means: send the same request again.\n\n\
                 `POST /operator-chat/routing/cancel` ends the route and its runner, also during a review. If \
                 Handshake ends while a validation runs, the validation does not pass and the runner is gone: \
                 cancel the execution and begin again at step 1. Nothing that is already stored is lost. The \
                 lane of the old validator stays open and is shown so.",
            ),
            section(
                "workflows",
                "Pick a model + folder, launch, and watch the transcript",
                "1. The picker enumerates LOCAL models via the MT-014 `ModelCatalog::list()`, \
                 BYOK cloud providers via the live cloud access registry, official CLI rows \
                 that are enabled only for the providers configured through \
                 `HANDSHAKE_OFFICIAL_CLI_CONFIG_PATH` and logged in (PATH is not searched, see \
                 [[cloud-model-access]]), and a SUBAGENT row for SubagentManager-owned lanes. \
                 An unconfigured cloud or CLI provider degrades to \
                 `unavailable`, never a mock. \
                 2. For non-profile rows, the launch stores an auditable selection decision with its run; \
                 `selection_recorded` in its answer is false when that failed, although the chat has run. \
                 For a run that exists the decision can also be recorded over the API (`POST /operator-chat/selection` with the run's `run_id` on the scoped product router \
                 -> a durable, Locus-bound selection audit with its EventLedger receipt, returning \
                 `{status: recorded, selected_model_id, event_ledger_event_id}`; a run without its \
                 Locus returns `409 selection_locus_incomplete`; the unscoped legacy router denies \
                 with `403 resource_scope_unavailable`) with typed `selection_context` fields for \
                 `lane_kind`, `model_id`, `cloud_provider`, `cli_provider`, and the selected \
                 working directory when available, \
                 distinct from launch (spec 4.3.9.4.4). \
                 3. The own chat session (`own_session_id`) is chosen from the start, and the backend opens it \
                 at the launch. The operator can select another `owner_session_id` from `sessions` instead. For \
                 such a one the backend `SessionRegistry` requires that exact owner session to be active, derives \
                 `parent_session_id` from its registered lineage, requires the parent to be active, \
                 and verifies `owner.spawn_depth == parent.spawn_depth + 1`; the client cannot \
                 supply or override the parent. Unregistered, inactive, missing, or inconsistent \
                 lineage returns `invalid_owner_session` before launch. \
                 4. Open RUN > Open Operator Chat (`menu.models.operator-chat`). \
                 Settings > Swarm > Open Swarm Board on launch saves the Swarm Board preference. \
                 The native app does not apply it at startup. \
                 5. The operator selects a folder/worktree; that path is plumbed \
                 `SpawnRequest.working_dir -> CliBridgeConfig.working_dir` so the CLI subprocess \
                 truly runs in that directory. \
                 6. Process-backed launch resolves ONLY through `SwarmCoordinator::spawn_session` \
                 (never a frontend/app-src/direct-endpoint/terminal authority). In the launch \
                 service, a SUBAGENT launch resolves through `SwarmCoordinator::launch_operator_subagent_model_lane`, \
                 normalizes via the Dexterity registry, and persists a no-OS ModelLaneRun/ModelLane; \
                 a missing ModelLaneStore fails closed. \
                 The operator's own prompt is persisted as a HUMAN_OPERATOR ModelLane message \
                 (launch_authority=Operator, runtime_binding=HUMAN). The lanes of the operator and of an \
                 operator subagent have no process of their own: they stay `Ready`, and nothing ends them. \
                 After an accepted launch the pane shows the captured turns; Refresh transcript (`operator-chat.action.refresh-transcript`) fetches them again.\n\n\
                 Runtime Chat on the start screen is the short way to the same launch: choose a model \
                 (`runtime-chat-choose-model`), check the folder (`runtime-chat-folder`), write the message \
                 (`runtime-chat-input`) and choose Send (`runtime-chat-send`). It uses the own chat session and shows \
                 the stored text of the run as the answer. It offers no SUBAGENT, because that lane does not answer.\n\n\
                 The launch route answers only when the turn has ended. The pane waits up to 330 seconds for \
                 that answer, shows what the model writes meanwhile, and shows the stored chat when it arrives. Until then the prompt, the folder and the owner session \
                 cannot be changed, and no second launch is offered. When the workspace is changed or a refresh of \
                 the models fails meanwhile, the pane does not show this answer. For a launch that loads slowly 330 \
                 seconds can be too short; the launch then goes on without the pane.\n\n\
                 When the caller of a launch goes away, for example because the window closes, the launch goes on. \
                 `GET /operator-chat/transcript/:run_id` returns what it has stored, also to a later login of \
                 the same person in the same workspace once the chat or its login has ended. After a new login \
                 the pane lists such a chat under \"Earlier chats and runs\"; it has no field for a run id. Not every answer is stored, because the time is \
                 limited:\n\
                 - A chat with a local model profile has 300 seconds for loading and answer together.\n\
                 - Any other launch has 300 seconds for loading and then 300 seconds for \
                 the answer when its caller is gone. A command-line model is also ended by its own limit, \
                 `timeout_seconds` of its configuration, 120 by default. A cloud model with an own key is also ended \
                 when it sends nothing for 30 seconds.\n\
                 A launch that needs longer is ended without a stored answer. What it stored before stays.\n\n\
                 A launch also ends when its login or its right to the workspace has ended, even while the window is \
                 open. The backend looks every 5 seconds; the stop itself takes some seconds more. After that the slot \
                 and the folder are normally free. When the login ends in the moment in which the end of the lane is \
                 being saved, they stay taken until the backend ends. After a sign-out no end of the lane is \
                 stored, so the lane keeps the state it had. The stored end of its process can say `completed` with exit \
                 code 0 when the login ended while the launch was finishing, although the launch answered with an \
                 error. The end of the backend ends every launch.\n\n\
                 A launch of Claude Code, Codex or another program may write to its folder. Until it ends, every other \
                 launch in the same folder is refused with `409 folder_in_use`, and such a program is refused while any \
                 other launch runs there. All folders of one Git repository count as the same folder. Wait for the end \
                 or name another folder. Chats with a cloud model (own key) or with a model inside the backend (engine \
                 profile) start no program, so several of them can answer in one folder at the same time. No \
                 route stops one running chat launch by itself.",
            ),
            section(
                "workflows",
                "Answer waiting work in Operator Chat",
                "When a run waits for an answer, Operator Chat shows its work at the top of the pane, one card \
                 at a time (`operator-chat.waiting`). The card names the model and shows what was asked and what \
                 the model made. When nothing waits, the pane says so. At present only runs with the policy \
                 `validator_lane` can be started, so the cards come from them; a card for your own approval \
                 comes with the policy `operator_lane`. A person answers on the card; for the same work over the \
                 API see `Six routing policies and durable lifecycle routes`.\n\n\
                 - The whole text: a long text comes with its beginning only. \"Show the whole text\" \
                 (`operator-chat.waiting.whole`) loads the rest, and the card then shows it in parts. Work whose \
                 whole text cannot be shown cannot be approved here.\n\
                 - Approve: \"Approve\" (`operator-chat.waiting.approve`) is there only when the whole text is \
                 loaded and the work waits for you. It makes this work the result of this step of the run. For a \
                 text in parts the approval counts for all parts.\n\
                 - Review: work that waits for the separate validator cannot be approved by you. Write what is \
                 to be checked, one point in each line, at most 128 (`operator-chat.waiting.criteria`), and \
                 choose \"Start the review\" (`operator-chat.waiting.review`). Only the Owner of the workspace \
                 can do this. It can take several minutes. Then the pane says whether the validator accepted the \
                 work, with its summary and its findings. If it did not accept the work, the run ends. If it \
                 could not review or gave no usable answer, the work still waits, and you can start a new review \
                 unless the validator has ended.\n\
                 - End the run: \"Refuse and end this run\" (`operator-chat.waiting.refuse`), at other cards \
                 \"End this run\" or \"End this\", asks once more. \"End the run\" \
                 (`operator-chat.waiting.refuse-confirm`) then ends it, \"Go back\" \
                 (`operator-chat.waiting.refuse-back`) does not. Afterwards the work can no longer be read here, \
                 so \"Copy the text\" (`operator-chat.waiting.copy`) stands beside the question.\n\
                 - The next card: the card never changes to other work by itself. After an answer, or when the \
                 work is gone or has changed, the pane says so and names the work (`operator-chat.waiting.told`, \
                 `operator-chat.waiting.note`). \"Show the next work\" or \"Show the changed work\" (both \
                 `operator-chat.waiting.show-next`) brings the next card. \"Next\" \
                 (`operator-chat.waiting.next`) is there while the list holds other work.\n\
                 - An answer without a clear end: \"Send again\" (`operator-chat.waiting.send-again`) sends \
                 exactly the same request, and it never counts twice. After such a review you can only send it \
                 again or end the run; no new review can be started for this work.\n\
                 - Stopped work: \"Stopped, cannot go on here\" (`operator-chat.waiting.stopped`) means that \
                 Handshake was restarted or interrupted. This work can be read, copied and ended, but no longer \
                 approved or reviewed. End it and ask again to get new work. It comes behind the work that can \
                 still be answered.\n\
                 - When requests cannot be read or older ones were not looked at, the pane says so. It is then \
                 not known whether more waits.\n\n\
                 The code of a refused answer stands under \"Details\" (`operator-chat.details`).",
            ),
            section_with_json(
                "workflows",
                "Six routing policies and durable lifecycle routes",
                "A routing execution needs an approved promotion decision (`selecting_decision_id`). For \
                 `validator_lane` the product makes it from the review of a designated validator, see `Review an \
                 artifact with a validator`. For the other five policies no route or app action records one at \
                 present, so a user cannot start them yet; the rest of this section says what the routes do once \
                 such a decision exists.\n\n\
                 Routing is a distinct, durable production lifecycle, not picker metadata. The six \
                 persisted policies compile to different `hsk.model_lane_routing_graph@1` DAGs: \
                 `local_first` runs `local-attempt` then cloud-consented `cloud-escalation` only \
                 after failure; `cloud_review` runs `local-candidate` then cloud-consented \
                 `cloud-review` after success; `cloud_plan_local_execute` runs cloud-consented \
                 `cloud-plan` then `local-execute`; `parallel_debate` runs `debate-local` and \
                 cloud-consented `debate-cloud` in parallel then `debate-join`; `validator_lane` \
                 runs `validation-candidate` then authority-gated `validator-verdict`; and \
                 `operator_lane` runs `operator-candidate` then authority-gated \
                 `operator-decision`. `/routing/authority` accepts only an Operator approval. The \
                 `validator-verdict` stage ends through `/routing/validator-review`. \
                 `POST /operator-chat/routing/lifecycle` executes the graph; \
                 `/routing/recover` reloads and resumes the durable execution, one wave of ready stages for each \
                 call. Posting the same lifecycle request again also resumes it, and runs wave after wave until \
                 the execution waits for authority or has ended, or until no stage can be claimed. `/routing/authority` \
                 supplies the Operator approval for the exact execution, stage and candidate and resumes. It needs \
                 Read, Create and Update on the workspace, and without them it answers 403 \
                 `HSK-403-PROTECTED-RESOURCE`. \
                 The `candidate` is `{artifact_ref, artifact_sha256, attempt}`, and the answer that shows the waiting \
                 stage holds all three: `attempt` is that of the waiting stage, and the other two are the `output_ref` \
                 and the `output_sha256` of the stage whose `output_ref` is in the `input_refs` of the waiting stage. Read \
                 that output before you approve it. The server stores the answer of the Operator first, with the id \
                 `routing-authority-response:<execution_id>:<stage_id>:<attempt>`; a repeated request uses that same \
                 answer. It names the input that the Operator approved with the selecting decision, and the candidate in \
                 its `diagnostic_payload`. In place of `candidate` a request can give the `message_id` of an answer that \
                 is already stored, never both. \
                 A 409 with `routing_approval_candidate_changed` means that the stage asks about another output or in \
                 another attempt: read the execution again. A 409 with `routing_approval_already_used` means that the \
                 stage has already succeeded with this approval, which counts once. You also get it when you repeat an \
                 approval whose reply was lost; `/routing/recover` then returns the stored execution. A 409 with \
                 `routing_execution_changed` means that another write came in twice while the approval was checked: \
                 nothing was completed, so send the same request again. A repeat with `message_id` after a lost reply \
                 answers 500 with `model_lane_error`, so read the execution before you repeat it. \
                 A 400 stores nothing. It means that the stage is not an Operator stage, that it does not wait for \
                 authority, for example because it was cancelled or has ended with another answer, or that its lease has \
                 ended. The lease ends about five minutes after the backend that asked has stopped. `/routing/recover` \
                 then starts a new attempt of the stage, but that attempt cannot ask again once the lane of the \
                 candidate has ended, and the last attempt fails the execution. Start a new execution in that case; and \
                 `/routing/cancel` cancels with a durable reason. A cancel ends the wait for a model after about 2 \
                 seconds, also when its provider does not react; what the provider sends later is not read. It answers 500 with \
                 `routing_cancel_cleanup_incomplete` when the end of the execution is stored but the cleanup of the \
                 sessions in `cleanup_pending_instance_ids` failed; send the same cancel again until it answers 200. \
                 A 200 does not prove that every session has ended. A start that was refused, or that was cancelled \
                 before its session was registered, is closed on its own, and no answer names it when that fails. A \
                 session of an earlier attempt that still runs is left to its own worker, and one that another call is \
                 closing at that moment is left to that call; neither is named. \
                 `cancelled` is false when the execution had already succeeded or failed, which a cancel does not \
                 change. If the login or the right of the launch has been withdrawn, a repeated cancel cannot close \
                 the session; a shutdown of the backend does.\n\n\
                 To find work that waits, read `GET /operator-chat/routing/waiting`. It lists the work of the \
                 present sign-in in the open workspace, the newest first. `waits_for` is `operator` or \
                 `validator`. `request` is what was asked and `work` is what the model made. The list shortens a \
                 text to 20000 characters and then says `shortened`. `GET \
                 /operator-chat/routing/waiting?execution_id=<id>&stage_id=<id>` gives the one entry with its \
                 whole texts, or no entry when it does not wait any more; with only one of the two ids it \
                 answers 400 `bad_request`. While `next` is a number, older requests were not looked at yet: ask \
                 again with `before`. A page can have a `next` and no entry. An entry in the list `unreadable` \
                 means that a request exists but its state cannot be read, so it is not known whether it still \
                 waits. Nothing waits only when `waiting` and `unreadable` are empty and `next` is null. Work of \
                 an earlier login is not in the list. While something waits, each call stores 8 access records, \
                 otherwise 1, and they are not removed: do not ask more often than you need.\n\n\
                 Read the whole `work` before you approve it. When its `text` is null, its `unreadable` says \
                 why: `message_is_missing`, `differs_from_its_hash` or `has_no_text`. Approve only when the \
                 `text` of the work is there and not shortened, `candidate` and `routing_request` are not null \
                 and `lease_has_ended` is false. Then send `execution_id`, `stage_id`, `candidate` and \
                 `routing_request` of the same answer to `/routing/authority`, unchanged. For a validator stage \
                 send the `designation_ref` of `validator` to `/routing/validator-review` while its `state` is \
                 `ready`. `validator` null at such a stage means that no review can be asked any more, for \
                 example after a restart of the backend: end the run with `/routing/cancel`. `revision` also \
                 rises while nothing new was asked; use `candidate` to see whether the work is a new one. When \
                 `lease_has_ended` is true, no approval and no review is accepted any more, and \
                 `/routing/recover` does not bring the request back, because the lane of the model has ended: \
                 end the run with `/routing/cancel` and start a new one.\n\n\
                 Each stage request binds \
                 `stage_id`, optional `lane_id` plus model `selection`, and optional \
                 `authority_lane_id`. The lifecycle request binds `execution_id`, \
                 `selecting_decision_id`, three independent authority refs, canonical run context, \
                 and the stage list. The returned `hsk.model_lane_routing_execution@5` state exposes \
                 status (`running|awaiting_authority|succeeded|failed|cancelled`) and stage state \
                 (`scheduled|claimed|in_flight|awaiting_authority|succeeded|failed|joined|cancelled|compensated`), \
                 attempts, expected run/lane/model/provider, fencing lease, output refs/hashes, \
                 authority refs, and EventLedger identity. Recovery reuses the original canonical \
                 context and launch plan; context, graph, execution-id, or authority mismatch fails \
                 closed rather than dispatching a changed graph. A routing plan fixes the lane, the \
                 provider and the model identity. It fixes the model itself only when the `diagnostic_payload` of \
                 its selecting decision holds `routing_stage_models`: an object with exactly one entry for each \
                 model stage, under its `stage_id`, and no other entry. The entry of a local stage is \
                 `{artifact_sha256}`, the lowercase SHA-256 of the model artifact, because a local model gets a new \
                 id at every start. The entry of a cloud stage is `{official_cli_provider, model}` or \
                 `{byok_provider, model}`. A decision with an incomplete or unreadable object is not stored. A \
                 request that would launch another model for any of its stages is refused before a stage is \
                 claimed. Without the key nothing is compared, and the launch detail of the stage says `the plan \
                 names no model`. What actually ran is found in the process ledger.",
                json!({
                    "graph_schema": "hsk.model_lane_routing_graph@1",
                    "execution_schema": "hsk.model_lane_routing_execution@5",
                    "policies": [
                        "local_first",
                        "cloud_review",
                        "cloud_plan_local_execute",
                        "parallel_debate",
                        "validator_lane",
                        "operator_lane"
                    ],
                    "routes": [
                        "POST /operator-chat/routing/lifecycle",
                        "POST /operator-chat/routing/recover",
                        "GET /operator-chat/routing/waiting",
                        "POST /operator-chat/routing/authority",
                        "POST /operator-chat/routing/validator-review",
                        "POST /operator-chat/routing/cancel"
                    ],
                    "context_fields": [
                        "run_id", "trace_id", "run_span_id", "coordinator_session_id",
                        "locus_ref", "work_packet_id", "micro_task_id", "task_board_id",
                        "owner_session", "initial_input_ref", "initial_input_sha256"
                    ],
                    "authority_fields": [
                        "cloud_consent_receipt_ref", "validator_authority_ref",
                        "operator_authority_ref"
                    ]
                }),
            ),
            section(
                "inputs_outputs",
                "Where the transcript, thought, and tool calls land",
                "The official CLI bridge is forced into stream JSON output so activities are TYPED. Each \
                 COMPLETED activity block from `parse_agent_activity_line` becomes ONE \
                 ModelLaneMessage via `ModelLaneStore::record_message`: a ToolCall -> ToolRequest, \
                 a rendered tool_result -> ToolResult, and the operator prompt / model answer / \
                 exposed thought -> Status messages discriminated by \
                 `diagnostic_payload.activity_kind` (`tool_call|thinking|text|other`). The answer of a cloud \
                 model is plain text: each of its lines becomes one Status message with the `activity_kind` \
                 `text`, also an empty line; only a line that looks like a tool result is stored as `other`. A Flight \
                 Recorder `FR-EVT-AGENT-*` event is emitted alongside each message. `launch()` DRIVES \
                 the launched runtime (`generate_session_managed` of the coordinator) and re-homes its REAL \
                 stdout through `capture_cli_stream`, so the persisted messages originate from the \
                 launched session's output. The pane then fetches those rows via \
                 `GET /operator-chat/transcript/:run_id` and RENDERS them. The start of a helper agent \
                 (SUBAGENT) stores the run, its lanes and the prompt. It has no model turn, so its transcript \
                 holds only the prompt. \
                 Each control carries a \
                 stable AccessKit author_id (`operator-chat.surface`, `operator-chat.picker.model`, \
                 `operator-chat.session.<session_id>` for each real governed session row, \
                 `operator-chat.model.<lane>.<provider>.<model>`, `operator-chat.picker.folder`, \
                 `operator-chat.input.prompt`, `operator-chat.action.refresh-models`, \
                 `operator-chat.action.launch`, `operator-chat.launch.status`, `operator-chat.error`, \
                 `operator-chat.transcript`, `operator-chat.transcript.message.<message_id>`, \
                 `operator-chat.routing.request`, `operator-chat.routing.lifecycle`, \
                 `operator-chat.routing.recover`, `operator-chat.routing.authority`, \
                 `operator-chat.routing.cancel`, `operator-chat.routing.status`, the last six in the closed fold \
                 \"Details\" (`operator-chat.details`), which must be opened first, \
                 `operator-chat.action.launch-missing` for the line that says what a launch still needs, \
                 `operator-chat.no-model` when no model can answer yet, \
                 `operator-chat.picker.folder-missing` when the folder does not exist, \
                 with `operator-chat.transcript.row.<n>` only as an index fallback). Launch status \
                 is rendered outside the transcript so it cannot masquerade as a fetched message.",
            ),
            section(
                "recovery",
                "Fail-closed and HBR-INT-009 posture",
                "If the coordinator has no ModelLaneStore/embedded SurrealDB authority the launch is torn \
                 down and returns a LedgerFailed error (the route surfaces `launch_failed_closed`); \
                 no partial lane authority is created. The SHIPPED route is wired to a live \
                 `SwarmCoordinator` + `ModelLaneStore` from `AppState` (via \
                 `build_operator_chat_launch_service`), so the launch runs; a deployment with no \
                 launch service wired returns `503 launch_not_wired` (and the transcript route \
                 `503 transcript_not_wired`); routing without the production coordinator returns \
                 `503 routing_not_wired`. Invalid launch inputs and routing authority/context \
                 mismatches return `400 bad_request`; governed owner-lineage failures return `400 \
                 invalid_owner_session` with a stable code (`parent_session_not_registered`: the parent session \
                 is not active, or the caller may not read it); an own chat session that could not be opened \
                 returns `500 chat_session_not_opened`, and another try is safe; a folder in which another launch \
                 still runs returns `409 folder_in_use`; coordinator failures return \
                 `500 launch_failed_closed`; ModelLane and recorder failures return \
                 `500 model_lane_error` and `500 recorder_error`. A selection audit can fail \
                 independently with `500 selection_audit_failed` when the run replay or the \
                 durable selection audit write fails; keep the selection unchanged, restore the \
                 run's ModelLane store path, \
                 and retry `POST /operator-chat/selection` before launch so selection evidence is \
                 never silently skipped. In the launch service, the official-CLI lane selects a provider-specific \
                 `CliBridgeConfig` from `cli_provider` and fails closed with `ProviderNotConfigured` \
                 until the matching provider executable/config is available; ordinary Local chat requires a \
                 full Engine Profile before inventory validation and follows the immutable-profile \
                 workflow above. A profileless local row is disabled in the native picker; retained \
                 generic runtimes do not provide a profileless route through this ordinary launch API. SUBAGENT lanes must record `RuntimeBinding::Subagent`, \
                 `LaunchAuthority::SubagentManager`, and no `process_ownership_ref`; routing them \
                 through a process factory is a failure. HBR-INT-009 posture: Tier-1 Flight Recorder / \
                 EventLedger is WIRED (agent-activity events + ModelLaneMessage authority + the \
                 selection-decision event); Tier-2 internal_diagnostics is WIRED through the native \
                 producer and Problems projection, and Tier-3 Palmistry is WIRED as a local \
                 watcher: the app starts it and it keeps freeze and crash records on this computer, and \
                 Handshake imports the signed reports of freezes and crashes while its watcher is connected. Neither tier is the authority for these records.",
            ),
            section_with_json(
                "workflows",
                "Reading and changing the LIVE swarm concurrency cap (MT-021)",
                "PURPOSE. How many model sessions may run at once is a live runtime property, not \
                 a displayed number. `GET /operator-chat/swarm/max-concurrent` reports the cap \
                 ACTUALLY IN FORCE (`SwarmCoordinator::max_concurrent`, the live admission \
                 semaphore) plus `SwarmCoordinator::live_session_count`, so an operator surface \
                 can never show a limit the runtime is not honouring. \
                 `PUT /operator-chat/swarm/max-concurrent` changes that cap through \
                 `SwarmCoordinator::set_max_concurrent` WITHOUT rebuilding the coordinator and \
                 WITHOUT disturbing sessions that are already running. ONLY THE PERSON changes \
                 it: a model reads it, a `PUT` with a login that is not the person's answers 403, \
                 and a model's click on a value in Settings is refused with a plain line.\n\n\
                 INPUTS. `PUT` body: `{\"max_concurrent\": <integer>}`. A value below 1 is clamped \
                 to 1 — there is no 'zero concurrency' setting, because that would be a stop \
                 button disguised as a slider. `GET` takes no body.\n\n\
                 OUTPUTS. Both `GET` and `PUT` return \
                 `{requested, max_concurrent, fully_applied, live_sessions}`, where \
                 `max_concurrent` is the cap in force AFTER the change and `fully_applied` is \
                 whether that cap equals the CLAMPED request (so asking for 0 and getting 1 is a \
                 full application, not a partial one). Read those two fields, not the echo of \
                 `requested`.\n\n\
                 SETTINGS CONTROL. Settings > Swarm exposes one control. \
                 `settings.swarm-model-sessions-max-concurrent` changes this model-session cap through \
                 the GET/PUT routes above and displays the route's `requested`, in-force \
                 `max_concurrent`, `fully_applied`, and `live_sessions` fields in \
                 `settings.swarm-model-sessions-max-concurrent.status`. The desired value is persisted \
                 in the current project's settings as `swarm_model_sessions_max_concurrent`; an absent \
                 value performs a read-only GET and does not overwrite the coordinator.\n\n\
                 RAISING IS IMMEDIATE, LOWERING IS COOPERATIVE — this asymmetry is the whole \
                 point of the route. Raising adds permits to the live semaphore at once, so the \
                 next spawn can use them. Lowering reclaims ONLY the permits that are free right \
                 now (`forget_permits`) and retires the remainder as running sessions finish; the \
                 cap in force therefore lands somewhere between the requested value and the old \
                 one, `fully_applied` is false, and `live_sessions` tells the operator how much \
                 work still has to drain. Model sessions already admitted are NEVER killed to \
                 satisfy a settings change — that would destroy operator work and orphan \
                 processes (HBR-QUIET-003) — and reporting the requested number as if it were \
                 enforced would recreate exactly the misleading control this route exists to \
                 remove. A partially applied reduction is a truthful partial success, not a \
                 failure: repeat the `GET` later and the cap will have converged as sessions \
                 finish.\n\n\
                 AFFECTED PRIMITIVES. The value is the SwarmCoordinator's admission semaphore \
                 (`effective_max_concurrent`), the same gate that produces \
                 `SwarmError::ConcurrencyCapReached` and the `FR-EVT-SWARM-SPAWN-REJECTED` Flight \
                 Recorder event when a spawn is refused, so lowering the cap makes rejections \
                 MORE likely by design (see [[swarm-budget-and-spawn-rejection]] for the \
                 rejection and recovery path, and [[wp1-orchestration-console]] for watching \
                 admission decisions live).\n\n\
                 FAILURE MODES AND RECOVERY. `503 routing_not_wired` — the deployment has no \
                 production coordinator wired behind operator-chat, so there is no live cap to \
                 read or move; wire the launch service and retry (the number shown by any client \
                 that cached an earlier value is stale, not authoritative). A malformed or \
                 missing JSON body is rejected by the extractor before the coordinator is \
                 touched, so no partial change occurs. If `fully_applied` is false and stays \
                 false, sessions are not finishing: inspect them through the transcript and \
                 diagnostics surfaces rather than lowering the cap again.\n\n\
                 EVIDENCE AND HBR-INT-009 POSTURE. Tier-1 Flight Recorder / EventLedger: the \
                 admission decisions this cap governs are WIRED — a refused spawn emits \
                 `FR-EVT-SWARM-SPAWN-REJECTED` and the accepted lanes carry their usual \
                 ModelLaneRun/ModelLaneMessage authority — but the cap CHANGE itself appends no \
                 durable business event, so the only record of a settings move is the response \
                 body and the changed rejection behaviour that follows it. Tier-2 \
                 internal_diagnostics and Tier-3 Palmistry inherit this surface's posture stated \
                 above: both are wired observers of the operator-chat runtime and neither becomes \
                 the authority for the cap.\n\n\
                 VERIFICATION PROOF. Both methods are rows of \
                 `wp009_surface_registry` and are probed against the REAL product router by \
                 `mtdoc_every_registry_surface_exists_on_the_real_router`, so a removed route or \
                 a wrong documented method fails the build; the MT-195 coverage gate and the tool \
                 catalog cover them as well. Dedicated coordinator proofs are \
                 `mt021_lowering_max_concurrent_is_cooperative_and_converges_to_the_request`, \
                 `mt021_raising_max_concurrent_admits_at_once_and_cancels_a_pending_lowering`, and \
                 `mt021_max_concurrent_of_zero_is_clamped_to_one_not_wedged`. The native Settings proof \
                 checks that a model's click on a value changes nothing, sets the value through Windows \
                 accessibility as a person can, and verifies the exact GET/PUT request shape plus \
                 project-settings persistence.",
                json!({
                    "read_route": "GET /operator-chat/swarm/max-concurrent",
                    "write_route": "PUT /operator-chat/swarm/max-concurrent",
                    "request_body": {"max_concurrent": "integer, clamped to a minimum of 1"},
                    "response_fields": ["requested", "max_concurrent", "fully_applied", "live_sessions"],
                    "raise_semantics": "immediate: permits are added to the live semaphore",
                    "lower_semantics": "cooperative: only free permits are reclaimed; the rest retire as running sessions finish; running sessions are never killed",
                    "partial_application_signal": "fully_applied == false with max_concurrent above requested",
                    "session_headers": ["x-hsk-session-token", "x-hsk-channel-binding-token"],
                    "refused_caller": "403 HSK-403-PROTECTED-RESOURCE, before the limit is read or changed",
                    "not_the_person": "403 on PUT: Only the person at this computer changes the run limits.",
                    "no_workspace_mounted": {"status": 503, "code": "workspace_activation_required"},
                    "unavailable": "503 routing_not_wired"
                }),
            ),
            section(
                "run_commands",
                "Proof commands",
                "Exact Rust proof targets use \
                 `CARGO_TARGET_DIR=..\\Handshake_Artifacts\\handshake-cargo-target`. Backend: \
                 `operator_chat_launch_drives_runtime_and_captures_one_message_per_completed_block` \
                 proves launch drives the loopback CLI runtime, persists the HUMAN_OPERATOR prompt, \
                 binds every non-status payload to artifact records, and re-homes REAL stdout into \
                 one ModelLaneMessage per completed activity block; \
                 `operator_chat_surreal_terminal_commit_failure_retry_releases_session` \
                 proves that output captured before a runtime stream failure is replayable and that the \
                 failed session is reclaimed after a failed terminal write; \
                 `operator_chat_surreal_terminal_retry_after_login_revocation_is_refused` proves that a \
                 revoked login cannot finish that retry; \
                 `operator_chat_surreal_cancellation_failure_retry_and_cleanup_recovery` \
                 proves that a cancelled session is reclaimed and that a fresh retry succeeds; \
                 `operator_chat_surreal_route_local_cloud_cli_subagent_end_to_end` proves SUBAGENT \
                 selection persists a no-OS SubagentManager lane and does not call the runtime factory; \
                 `operator_chat_route_tests` proves the launch/models/selection routes; \
                 `build_spawn_request_local_*` proves local catalog/artifact resolution; \
                 `official_cli_provider_selection_honors_requested_provider` proves provider-specific \
                 official CLI dispatch; `mt014_catalog_enumerates_and_labels_configured_model` proves \
                 catalog artifact path exposure. Native: `operator_chat_model_select_fires_audit_and_launch_renders_fetched_transcript` \
                 uses the RUN menu and a recording backend to assert the complete Engine Profile in the \
                 selection audit and launch, fetched transcript rows with message-id author IDs, and launch \
                 status outside the transcript. `swarm_accessible_actions_listed` checks that \
                 `menu.models.operator-chat` is in the action registry. Independent verification of the \
                 repaired route and acceptance on the production backend remain open.",
            ),
        ],
        anchors: vec![
            page_link("model-runtime-registry-and-loom-degrade"),
            page_link("manual-toc"),
            page_link("model-lane-launch-adapters"),
            spec_anchor("4.3.9.2.5"),
            spec_anchor("4.3.9.4.4"),
            NewManualAnchor {
                anchor_kind: "test",
                anchor_value: "operator_chat_capture_tests".into(),
                http_method: "",
            },
            NewManualAnchor {
                anchor_kind: "http_route",
                anchor_value: "/operator-chat/models".into(),
                http_method: "GET",
            },
            NewManualAnchor {
                anchor_kind: "http_route",
                anchor_value: "/operator-chat/launch".into(),
                http_method: "POST",
            },
            NewManualAnchor {
                anchor_kind: "http_route",
                anchor_value: "/operator-chat/transcript/:run_id".into(),
                http_method: "GET",
            },
            NewManualAnchor {
                anchor_kind: "http_route",
                anchor_value: "/operator-chat/selection".into(),
                http_method: "POST",
            },
            route_anchor("POST", "/operator-chat/validator-designation"),
            route_anchor("POST", "/operator-chat/artifact-approval"),
            route_anchor("POST", "/operator-chat/routing/validator-review"),
            route_anchor("GET", "/operator-chat/earlier-chats"),
            route_anchor("GET", "/operator-chat/launch/:launch_id/answer"),
            route_anchor("POST", "/operator-chat/launch/:launch_id/stop"),
            route_anchor("GET", "/operator-chat/routing/waiting"),
            NewManualAnchor {
                anchor_kind: "http_route",
                anchor_value: "/operator-chat/routing/lifecycle".into(),
                http_method: "POST",
            },
            NewManualAnchor {
                anchor_kind: "http_route",
                anchor_value: "/operator-chat/routing/recover".into(),
                http_method: "POST",
            },
            NewManualAnchor {
                anchor_kind: "http_route",
                anchor_value: "/operator-chat/routing/authority".into(),
                http_method: "POST",
            },
            NewManualAnchor {
                anchor_kind: "http_route",
                anchor_value: "/operator-chat/routing/cancel".into(),
                http_method: "POST",
            },
            // WP-1 MT-021: the live swarm-admission cap. Both methods are
            // registry rows, so both need coverage anchors here.
            NewManualAnchor {
                anchor_kind: "http_route",
                anchor_value: "/operator-chat/swarm/max-concurrent".into(),
                http_method: "GET",
            },
            NewManualAnchor {
                anchor_kind: "http_route",
                anchor_value: "/operator-chat/swarm/max-concurrent".into(),
                http_method: "PUT",
            },
            route_anchor("GET", "/operator-chat/model-folder"),
            route_anchor("PUT", "/operator-chat/model-folder"),
            route_anchor("POST", "/operator-chat/model-folder/profile"),
            NewManualAnchor {
                anchor_kind: "http_route",
                anchor_value: "/operator-chat/swarm/budget".into(),
                http_method: "GET",
            },
            page_link("swarm-budget-and-spawn-rejection"),
            page_link("wp1-orchestration-console"),
        ],
    }
}

fn page_model_lane_launch_adapters() -> NewUserManualPage {
    NewUserManualPage {
        slug: "model-lane-launch-adapters".into(),
        title: "Dexterity Launch Adapters".into(),
        page_kind: "surface_guide",
        audience: "model_and_operator",
        spec_anchors: vec!["4.3.9.2.5".into()],
        sections: vec![
            section(
                "purpose",
                "What Dexterity launches",
                "Dexterity is the internal kernel for model switching and launching. MT-003 \
                 normalizes local, BYOK cloud, official CLI, CLI bridge, human/operator, \
                 subagent, and validator lanes through Rust backend authority. The runtime \
                 entrypoints are `DexterityLaunchAdapterRegistry`, `DexterityNormalizedLaunch`, \
                 `SwarmCoordinator::spawn_session`, `ModelRuntime`, `CloudLane/BYOK`, \
                 `CliBridge`, `Operator`, `SubagentManager`, and `ValidatorRunner`. Official CLI \
                 process lifecycle authority is compile-anchored at `LiveCliSpawner::spawn` and \
                 `HandshakeNativeSandboxAdapter::spawn_attached_owned_with_stdio`; every terminal path \
                 converges on `GuardedCliChild::terminate_and_collect`. Models \
                 propose edits and messages; Handshake performs deterministic validation, \
                 embedded SurrealDB storage, EventLedger append, replay, promotion, and recovery.",
            ),
            section_with_json(
                "schema",
                "Lane matrix",
                "Each lane declares a runtime binding, launch authority, provider feature \
                 profile, requested/effective execution policy, owner_session, trace/span, \
                 cancellation token boundary, reclaim policy, terminal status mapping, and \
                 either `process_ownership_ref` ProcessOwnershipLedger ownership or an explicit \
                 no-OS-process equivalent. No-OS caller receipts are minted from a live \
                 Ready/Generating authority session and launch rechecks that the authority lease \
                 is still live; they are not offline bearer tokens.",
                json!({
                    "kernel": "Dexterity",
                    "registry": "DexterityLaunchAdapterRegistry",
                    "normalized_record": "DexterityNormalizedLaunch",
                    "lanes": [
                        {"kind": "local", "authority": "ModelRuntime", "backend": "LlmClient -> ModelRuntime adapter; llama.cpp and Candle are adapter backends only"},
                        {"kind": "BYOK cloud OpenAI/Anthropic", "authority": "CloudLane/BYOK", "requires": ["projection_plan_ref", "consent_receipt_ref"]},
                        {"kind": "official CLI", "authority": "HandshakeNative attached-sandbox -> CliBridge", "process_engine_kind": "official_cli_bridge", "ownership": "ProcessOwnershipLedger START/STOP", "cleanup_order": "terminate/reap-before-STOP"},
                        {"kind": "CLI bridge", "authority": "HandshakeNative attached-sandbox -> CliBridge", "process_engine_kind": "official_cli_bridge", "ownership": "ProcessOwnershipLedger START/STOP", "cleanup_order": "terminate/reap-before-STOP"},
                        {"kind": "human/operator", "authority": "Operator", "no_os_process_reason_ref": "required"},
                        {"kind": "subagent", "authority": "SubagentManager", "no_os_process_reason_ref": "required"},
                        {"kind": "validator", "authority": "ValidatorRunner", "no_os_process_reason_ref": "required"}
                    ],
                    "forbidden_launch_authority": [
                        "direct endpoint",
                        "app/src",
                        "app/src-tauri",
                        "frontend IPC",
                        "terminal-only",
                        "unmanaged external model-server proof"
                    ],
                    "reference_only_non_authority": [
                        "docs/model-manual",
                        "app/MODEL_MANUAL.md",
                        "npm/JavaScript proof"
                    ]
                }),
            ),
            section(
                "navigation",
                "Product entrypoints",
                "Tauri IPC (`kernel_swarm_spawn_session`) and a scheduled spin-up of the old desktop app \
                 (`app/src-tauri`) are request sources only, not launch authority. That app starts no model \
                 session. It has no signed-in account and so no model lane store. A manual start and a resume \
                 end with an error that says that this app cannot start model sessions any more, before anything \
                 is created. A local and cloud pair \
                 and an escalation to the cloud return an answer that holds this text as the error of the \
                 attempt. A schedule can still be added, listed, exported and removed. When a scheduled start is \
                 due, the Flight Recorder gets the fire and a note with the same trace id that the start was \
                 refused; \
                 without a recorder both go only to stderr. The native app does not have all of these kinds of \
                 start yet.\n\n\
                 Without a `ModelLaneStore` model launch startup fails closed. A coordinator with a store \
                 attaches a core-generated Dexterity contract through \
                 `DexterityLaunchContract::attach_to_spawn_request`, which sets \
                 `SpawnRequest::with_dexterity_launch` plus the WP/MT lineage before \
                 `SwarmCoordinator::spawn_session`. A BYOK start must persist `byok_cloud_provider` so that \
                 attribution, projection, consent and Flight Recorder/EventLedger records stay deterministic.",
            ),
            section(
                "failure_modes",
                "Failure and recovery",
                "A Dexterity launch fails closed when `ModelLaneStore` is absent, a \
                 ModelLaneStore-backed coordinator is called without \
                 `SpawnRequest::with_dexterity_launch`, a BYOK provider lacks explicit \
                 provider/projection/consent refs, a direct endpoint or frontend/Tauri/terminal-only \
                 launch bypass is requested, cancellation or reclaim metadata is missing, no \
                 process/no-OS ownership boundary exists, or an unsupported tool capability is \
                 requested. Startup failure records carry \
                 `startup_failure_code`, `startup_failure_ref`, `reason_ref`, `recovery_state`, \
                 owner_session, trace/span, terminal status mapping, and EventLedger evidence. \
                 Terminal ModelLane/EventLedger state is written before runtime teardown so a \
                 failed terminal write leaves the handle in `Cancelling` with a durable \
                 `cleanup_pending` receipt and an already-cancelled generation token. \
                 `SwarmCoordinator::retry_pending_session_cleanups` retries the original terminal \
                 intent after the persistence fault clears, without double teardown or duplicate \
                 ProcessOwnershipLedger STOP. Another end or cancel of the same session, the start or recovery \
                 of a routing execution, a failed or dropped generation, a consent revocation and an orderly \
                 shutdown trigger it; nothing repeats it on a timer. The durable receipt advances through \
                 `teardown_succeeded` to `completed`. A failed receipt or terminal write never \
                 holds back the runtime teardown or the STOP. The retry runs only under the workspace \
                 Create that the ending retained, is checked against the database \
                 each time, and drops that operation once the terminal write commits. An Update, as \
                 routing recovery and cancel use, cannot write the terminal status itself; when the \
                 same login still holds the workspace Create of the session's launch, the ending \
                 obtains and keeps that one, within a bounded wait. An ending without \
                 an operation, or whose Update cannot obtain the Create, stays pending; the first later cancel \
                 under the workspace Create of the launch supplies it, and the original reason stays. The \
                 backend has no background task that ends sessions with an expired lease. \
                 Until such a cancel comes the session stays `Cancelling` and keeps its concurrency \
                 slot. Any other Create of the same login is refused, because the lane stays bound to \
                 the grant of its launch. Revoking a cloud consent is separate: it runs under an \
                 Update and ends the covered cloud sessions itself. A pending cleanup never delays the \
                 withdrawal of a grant or a session. If the login behind the operation was revoked or \
                 expired or its grant was withdrawn, the retry is refused: the session stays \
                 `Cancelling`, keeps its concurrency slot, and the `cleanup_pending` receipt names \
                 the refused step. Signing in again does not release it, and neither does a new \
                 grant: a withdrawn grant cannot be restored, and a new one does not take its place. \
                 Apart from the revocation of its cloud consent, only ending the Handshake process can \
                 then free the slot. The lane keeps its last recorded status until the clean-up at a \
                 later login ends it, see [[model-lane-navigation]]. A chat launch is different: when \
                 its login or its grant has provably ended, the launch closes its own session and frees the slot and \
                 the folder, as the operator-chat-launch page says. If the session \
                 belongs to a routing execution, a recover of that \
                 execution returns an error until then; cancel the execution instead. An orderly shutdown \
                 ends the lanes of its live sessions under the operation of their launch; for this it \
                 needs neither a cancel nor a kept Create. When the login of a launch or its grant has \
                 provably ended, the shutdown stops the process, closes the session, leaves its lane open \
                 and names it in the log: `the shutdown stopped the process of a session and left its lane \
                 open, because nothing can store its end any more`. The clean-up at a later login ends such a \
                 lane when the end of its process is recorded, a cloud lane only if it had not begun to work, \
                 see [[model-lane-navigation]]. Before that only \
                 the revocation of its cloud consent can end it, while the login still lives. Until the lane is \
                 ended, a cleanup receipt, if one was stored, stays `cleanup_pending`. When the end of a lane or of its process \
                 stays undecided, the shutdown fails and the backend ends with exit code 1. A launch \
                 whose lane was never saved has no terminal status \
                 to write: its receipts name no lane and its slot is released, provided the store \
                 can still be asked. After a real logout the scope is inactive, so the lane cannot be \
                 ruled out and the session keeps its slot. While it is undecided whether the lane was \
                 saved, no cleanup receipt is written, but the runtime is still stopped. After a crash \
                 in that state there is no cleanup receipt, and after a crash in the middle of a cleanup \
                 the receipt is unfinished. In both cases the lane keeps its last recorded status until the \
                 clean-up at a later login ends it. A cancel \
                 during the save waits for it for a bounded time, and a save that timed out but was \
                 applied is closed like any other lane, unless it was applied only after the final \
                 lookup; such a lane keeps its last recorded status. \
                 A cloud session can end as failed or cancelled as well, also after its consent has \
                 expired. Only a completion needs a consent that is still valid. \
                 Terminal writes serialize \
                 per lane before any competing completed/failed/cancelled status can append. A \
                 concurrent terminal caller waits on the cleanup owner's observable progress; \
                 if that owner finishes, the waiter observes completion, and if it drops, the \
                 waiter adopts the pending generation. Terminal cleanup runs in a \
                 coordinator-owned task so cancellation of the requesting routing-stage future \
                 cannot abandon teardown. Once a routing stage or execution is stored as Succeeded, \
                 Failed or Cancelled, a session cleanup that fails does not change that outcome: the \
                 failure is logged, a returned stage names `session cleanup pending` in its detail, \
                 and the session stays `Cancelling`. The answer of a routing start, recover or authority call \
                 lists such sessions of the execution in `cleanup_pending_instance_ids`, also one that another call \
                 is closing at that moment, and also when its stage ran in an earlier wave or another call; without \
                 such a session the field is absent. Send a recover to retry the cleanup; if it fails again, the recover \
                 answers with an error and without this list. It does not retry a session that was closed because its \
                 cloud consent was withdrawn; a cancel does. A cancel names those that \
                 it could not close in its error, see `/routing/cancel`. No answer names a start that was \
                 refused, or cancelled before its session was registered, not even when closing it fails. \
                 An error from a routing execute or recover does not prove that nothing was stored: \
                 read the execution under the login session that started it to see its true \
                 state. When your own login or its grant is withdrawn while a stage generates, the \
                 generation stops at the next heartbeat, at most a few seconds after the 10-second interval, or its finished \
                 output is refused. None of that output is stored and no cloud stage takes over. The \
                 stage stays in flight until its lease ends, 30 seconds after the last stored \
                 heartbeat. Routing records belong to the exact login session that started the \
                 execution: only a recover from that same session, once it holds a grant for the \
                 workspace again, then schedules the stage again. That works only for a stage whose lane \
                 was not stored yet. A stored lane belongs to the grant under which it was stored, and a \
                 new grant does not take its place, so after a withdrawn grant that stage cannot be \
                 started again. After a logout or an expired session, a new login can \
                 neither read nor recover that execution. The model session of the stage can hold its \
                 slot until the Handshake process ends. When the store answers a heartbeat late or \
                 unclearly, the heartbeat is repeated while the lease leaves room, so the generation \
                 then ends only shortly before its lease does. \
                 Before a routing execution starts or recovers, \
                 only an unfinished cleanup of the same execution, or of an instance it is about to \
                 reuse, holds it up. A routing stage attaches its lane to the run that its execution \
                 names; when that run is missing, damaged or different, the stage is stored as \
                 Failed. When the delay of a routing step is recognised, execute or recover returns an \
                 error instead: the stage is not stored as Failed or Cancelled by itself, no cloud \
                 stage starts for it, and after its lease ends a recover from the same login session \
                 schedules it again. The same holds for any other error that settles no stage, for example \
                 output that could not be stored: the other stages of the wave run to their end, then the \
                 first error is returned. A validator or operator stage can be requested again only while \
                 the lane of its source stage is still open. A validator stage ends only through the signed \
                 review of its runner. That lane ends when the request is stored or \
                 its storing fails, so a stage that waits for its decision when Handshake stops cannot be \
                 requested again after its lease ends: its recoveries fail, and when its three attempts \
                 are used up the execution ends as Failed. If another stage of the same wave fails, the \
                 remaining stages are cancelled. Recovering a local or Official CLI stage whose ending was delayed generates \
                 again, within the attempt limit; a repeated Official CLI stage uses the subscription \
                 again. A cloud lane is launched only once, because one \
                 consent covers one launch: a recovered cloud stage whose lane was already stored is \
                 stored as Failed before anything is generated. A BYOK cloud model cannot run as a stage of a \
                 routed workflow at present: the stage is refused before the provider is called and is stored \
                 as Failed. An Official CLI model can run as the cloud stage, and a local model as a local \
                 stage. The request must still carry a `cloud_consent_receipt_ref` for the cloud stage. \
                 For an Official CLI stage a stored consent must be approved, not withdrawn and inside \
                 its time window at every start of the stage: the first one, a retry, a recovery and a \
                 later wave. Otherwise the stage is stored as Failed with the reason and the program is \
                 not started; when the consent cannot be read, nothing starts either. A consent that the same \
                 person gave in an earlier login refuses the start too: give it again in the present login. A reference to any other \
                 consent that is not stored is only recorded, not checked. A resumed Official CLI stage \
                 sends its prompt again, after its consent was checked again. Withdrawing the consent \
                 cancels a running Official CLI or local stage of the route. A \
                 third expired attempt is still stored as Failed, which can start the cloud stage. \
                 Routing recovery preserves the canonical lane_id: \
                 `dispatch_ready_routing_stages` sets \
                 `DexterityLaunchContract::restart_generation` to the generation of the stored lane \
                 plus one, or to zero when no lane is stored; an attempt that stored no lane uses up \
                 no generation. While the stored lane has not ended, the stage is not launched and \
                 stays in flight until its lease ends. After a hard stop of Handshake nothing ends the \
                 stored lane of an interrupted local or Official CLI stage, so that stage uses up its \
                 attempts without launching and is then stored as Failed. A Completed lane is never launched again: the \
                 stage is stored as Failed. Generation zero keeps the \
                 legacy EventLedger idempotency key; later generations use generation-scoped \
                 launch and terminal keys. A stable lane may advance only one generation from \
                 Failed or Cancelled, and a skipped generation or changed stable lane authority \
                 fails closed as an idempotency conflict. A \
                 runtime terminal Failed state records a `terminal-failure://dexterity/<lane_id>` \
                 failure ref instead of leaving the ModelLane failure shape incomplete. Official \
                 CLI execution uses the HandshakeNative attached-sandbox contract: the sandbox \
                 creates the ProcessOwnershipLedger START authority, owns the child for its full \
                 lifetime, and on success, failure, timeout, cancellation, or unwind performs \
                 terminate/reap-before-STOP. If termination, reap, or durable STOP recording fails, \
                 recovery keeps the lifecycle open or cleanup-pending and retries reconciliation; \
                 it never reports a terminal STOP merely because a queue accepted a row.",
            ),
            section(
                "hooks",
                "Tools and diagnostics",
                "Tool-capable lanes must pass capability checks before execution; unsupported \
                 tool capabilities fail before persistence. MT-003 records launch-time ToolGate \
                 decision refs and capability snapshots. Every declared launch kind persists and \
                 replays only under its exact `owner_account_id`, `actor_principal_id`, \
                 `authenticated_session_id`, `access_space_id`, and `workspace_id`. Live cloud \
                 consent revocation through `SwarmCoordinator::revoke_cloud_consent_receipt` \
                 fences the canonical exact-scoped lane, cancels its runtime, and records \
                 Cancelled/CX-MM-007 terminal authority while preserving those five immutable \
                 scope fields in the terminal EventLedger payload. A context switched in any one \
                 scope dimension observes absence and cannot terminalize or retarget the lane; the \
                 original exact owner retains scoped audit and recovery access. A same-lane-id \
                 mutable projection collision with any different scope dimension \
                 fails closed without overwriting the foreign row or retargeting canonical \
                 exact-owner EventLedger authority. Full cross-lane \
                 tool execution and projection fanout remain in later MTs. \
                 HBR-INT-009 posture: Flight Recorder/EventLedger is WIRED through \
                  `dexterity_model_lane` rows; internal_diagnostics is WIRED through the native producer and Problems projection. Palmistry is WIRED as a local watcher: the app starts it and it keeps freeze and crash records on this computer, and \
                 Handshake imports the signed reports of freezes and crashes while its watcher is connected. It does not read these records and is \
                 not launch authority.",
            ),
            section(
                "run_commands",
                "Proof commands",
                "Exact MT-003 proof commands: \
                 `cargo test --target-dir ..\\Handshake_Artifacts\\handshake-cargo-target --manifest-path src/backend/handshake_core/Cargo.toml --features test-utils,surreal-test-support --test model_lane_launch_surreal_tests model_lane_launch_all_lane_kinds_carry_owner_and_exact_scope -- --exact`; \
                 `cargo test --target-dir ..\\Handshake_Artifacts\\handshake-cargo-target --manifest-path src/backend/handshake_core/Cargo.toml --features test-utils,surreal-test-support --test model_lane_launch_surreal_tests model_lane_cloud_launch_is_no_egress_and_fail_closed_without_authority -- --exact`; \
                 `cargo test --target-dir ..\\Handshake_Artifacts\\handshake-cargo-target --manifest-path src/backend/handshake_core/Cargo.toml --features test-utils,surreal-test-support --test model_lane_launch_surreal_tests model_lane_launch_revocation_and_context_switch_fail_closed_on_a_live_launch -- --exact`; \
                 `cargo test --target-dir ..\\Handshake_Artifacts\\handshake-cargo-target --manifest-path src/backend/handshake_core/Cargo.toml --features test-utils,surreal-test-support --test model_lane_launch_surreal_tests model_lane_scoped_revoke_without_workspace_update_authority_is_denied_without_writes -- --exact`; \
                 `cargo test --target-dir ..\\Handshake_Artifacts\\handshake-cargo-target --manifest-path src/backend/handshake_core/Cargo.toml --features test-utils,surreal-test-support --test model_lane_launch_surreal_tests operator_chat_scoped_selection_route_records_durable_audit -- --exact`; \
                 `cargo test --target-dir ..\\Handshake_Artifacts\\handshake-cargo-target --manifest-path src/backend/handshake_core/Cargo.toml --features test-utils --test model_lane_launch_tests model_lane_launch_rejects_direct_endpoint_frontend_tauri_and_terminal_bypass -- --exact`; \
                 `cargo test --target-dir ..\\Handshake_Artifacts\\handshake-cargo-target --manifest-path src/backend/handshake_core/Cargo.toml --features test-utils --lib model_runtime::cloud::official_cli_bridge::tests::explicit_failed_terminate_leaves_start_open_without_stop -- --exact`; \
                 `cargo test --target-dir ..\\Handshake_Artifacts\\handshake-cargo-target --manifest-path src/backend/handshake_core/Cargo.toml --features test-utils --test cloud_official_cli_bridge_tests failed_termination_with_never_eof_pipe_returns_within_cleanup_deadline -- --exact`; \
                 `cargo test --target-dir ..\\Handshake_Artifacts\\handshake-cargo-target --manifest-path src/backend/handshake_core/Cargo.toml --features test-utils --test cloud_official_cli_bridge_tests continuous_output_cannot_starve_live_timeout_polling -- --exact`; \
                 `cargo test --target-dir ..\\Handshake_Artifacts\\handshake-cargo-target --manifest-path src/backend/handshake_core/Cargo.toml --features test-utils --test cloud_official_cli_bridge_tests continuous_output_cannot_starve_live_cancellation_polling -- --exact`; \
                 `cargo test --target-dir ..\\Handshake_Artifacts\\handshake-cargo-target --manifest-path src/backend/handshake_core/Cargo.toml --features test-utils,surreal-test-support --test model_lane_schema_surreal_tests dexterity_launch_records_real_swarm_spawn_session_runtime_path -- --exact`; \
                 `cargo test --target-dir ..\\Handshake_Artifacts\\handshake-cargo-target --manifest-path src/backend/handshake_core/Cargo.toml --features test-utils --test user_manual_behavior_coverage_tests user_manual_names_only_surfaces_that_exist_in_compiled_product_code -- --exact`; \
                 `cargo test --target-dir ..\\Handshake_Artifacts\\handshake-cargo-target --manifest-path src/backend/handshake_core/Cargo.toml --features test-utils --test user_manual_behavior_coverage_tests user_manual_names_only_surfaces_that_exist_in_compiled_product_code -- --exact`. \
                 These exercise real Rust backend registry normalization and SwarmCoordinator \
                 launch records with deterministic provider fakes: every lane kind carries its \
                 owner and exact five-field scope and stays invisible to a foreign context, a \
                 cloud launch without authority fails closed with no egress, an authorized \
                 revocation terminates a live launch while a foreign context switch cannot, a \
                 scoped revoke without Workspace Update authority writes nothing, and direct \
                 endpoint, frontend, Tauri and terminal bypasses are rejected. No command in \
                 this list performs a live provider generation. `docs/model-manual`, `app/MODEL_MANUAL.md`, \
                 and npm/JavaScript proof are reference-only and never launch authority.",
            ),
        ],
        anchors: vec![
            spec_anchor("4.3.9.2.5"),
            page_link("model-lane-schema"),
            page_link("model-lane-promotion"),
            NewManualAnchor {
                anchor_kind: "test",
                anchor_value: "model_lane_launch_tests".into(),
                http_method: "",
            },
            NewManualAnchor {
                anchor_kind: "test",
                anchor_value: "official_cli_attached_lifecycle_tests".into(),
                http_method: "",
            },
        ],
    }
}

fn page_model_lane_promotion() -> NewUserManualPage {
    NewUserManualPage {
        slug: "model-lane-promotion".into(),
        title: "Dexterity Routing and Promotion".into(),
        page_kind: "surface_guide",
        audience: "model_and_operator",
        spec_anchors: vec!["4.3.9.2.5".into()],
        sections: vec![
            section(
                "purpose",
                "What promotion does",
                "Dexterity keeps model output advisory until Handshake records an explicit \
                 `ModelLanePromotionDecision`. Local models, cloud models, CLI lanes, human \
                 operator lanes, subagents, and validator lanes can propose or critique, but \
                 only the Rust backend writes authority after deterministic checks. The stable \
                 machine schema is `hsk.model_lane_promotion_decision@1`; the EventLedger \
                 aggregate is `model_lane_promotion_decision` and the source component is \
                 `dexterity_model_lane`. The Rust input record is \
                 `NewModelLanePromotionDecision`; replay returns \
                 `ModelLanePromotionDecisionRecord`.",
            ),
            section_with_json(
                "schema",
                "Routing policies and decision fields",
                "MT-004 routing policies are typed Rust data: `local_first`, `cloud_review`, \
                 `cloud_plan_local_execute`, `parallel_debate`, `validator_lane`, and \
                 `operator_lane`. In `validator_lane` a designated validator reviews the approved artifact \
                 before the start and the candidate at the end, see [[operator-chat-launch]]. A promotion decision records stable sorted `input_refs`, \
                 `selected_input_refs`, `rejected_input_refs`, validator/operator authority \
                 refs, expected EventLedger aggregate/version, DB-derived current CRDT \
                 `current_base_snapshot_ref` and `current_state_vector`, schema guard, \
                 deterministic tie-break rule, `promotion_gate_ref`, optional \
                 `promotion_receipt_ref`, promoted artifact `ref`/`sha256`/`version`, \
                 trace/span links, idempotency key, Locus WP/MT/task-board ownership, \
                 `final_state`, and a canonical decision hash that is stable across input-ref \
                 ordering. When the document has a later update than the selected message, the decision \
                 is a stored `stale_state_vector` denial that carries the state vector of the document \
                 head, and a repeated request returns its first stored answer. \
                 New `ModelLaneMessage` writes also carry typed routing metadata: \
                 `target_role`, `target_session`, `correlation_id`, `requires_ack`, and \
                 optional `ack_for`.",
                json!({
                    "kernel": "Dexterity",
                    "schema_id": "hsk.model_lane_promotion_decision@1",
                    "aggregate_type": "model_lane_promotion_decision",
                    "state_machine": [
                        "advisory",
                        "promotion_requested",
                        "pending_policy",
                        "pending_approval",
                        "approved",
                        "denied",
                        "expired",
                        "executing",
                        "executed",
                        "skipped",
                        "unsupported"
                    ],
                    "routing_policies": [
                        "local_first",
                        "cloud_review",
                        "cloud_plan_local_execute",
                        "parallel_debate",
                        "validator_lane",
                        "operator_lane"
                    ],
                    "required_guards": [
                        "expected_event_ledger_aggregate_type",
                        "expected_event_ledger_aggregate_id",
                        "expected_event_ledger_version",
                        "base_snapshot_ref",
                        "state_vector",
                        "schema_id",
                        "deterministic_tie_break_rule",
                        "validator_authority_ref",
                        "operator_authority_ref",
                        "promotion_gate_ref",
                        "promotion_receipt_ref",
                        "promoted_artifact_ref",
                        "promoted_artifact_sha256",
                        "promoted_artifact_version",
                        "idempotency_key"
                    ],
                    "message_routing_fields": [
                        "target_role",
                        "target_session",
                        "correlation_id",
                        "requires_ack",
                        "ack_for"
                    ],
                    "canonical_hash_excludes": [
                        "decision row id",
                        "idempotency_key",
                        "timestamps",
                        "EventLedger event id"
                    ]
                }),
            ),
            section(
                "workflows",
                "Promotion workflow",
                "Write advisory `ModelLaneMessage` rows first. Then call \
                 `ModelLaneStore::record_promotion_decision` with all candidate refs and the \
                 expected CRDT/EventLedger/schema state. In the product only the start of a `validator_lane` \
                 route records a final promotion decision. The decision checks its operator and validator references against stored \
                 evidence. It does not look up `promotion_receipt_ref`: that field must only be non-empty \
                 text, so an approved decision does not prove that such a receipt exists. Dexterity \
                 resolves every `model-lane-message://...` ref from embedded SurrealDB, derives current CRDT \
                 base/state from the selected advisory rows, and rejects phantom, cross-run, or \
                 non-advisory refs. Approved decisions walk the deterministic \
                 state path `advisory -> promotion_requested -> pending_policy -> \
                 pending_approval -> approved -> executing -> executed`. Denied decisions walk \
                 `advisory -> promotion_requested -> pending_policy -> denied`. Only after an \
                 approved decision exists can `record_message` accept a \
                 `ModelLaneAuthority::Promoted` message for the matching \
                 `promotion_decision_id`, `promotion_gate_ref`, `promotion_receipt_ref`, \
                 `promoted_artifact_ref`, `promoted_artifact_sha256`, and \
                 `promoted_artifact_version`; direct promoted messages fail closed with \
                 PromotionGate resolution wording. The artifact binding of the decision must \
                 already be stored in the same run and scope with the same sha256 and version. \
                 The same check runs on every later read: `ModelLaneStore::replay_run` returns \
                 the promoted message only while its decision and artifact binding still match.",
            ),
            section(
                "workflows",
                "Account and AccessSpace authority",
                "Promotion runs only through `ModelLaneStore::new_scoped` with complete, \
                 server-derived `owner_account_id`, `actor_principal_id`, \
                 `authenticated_session_id`, `access_space_id`, and `workspace_id` authority. \
                 An approved `ModelLanePromotionDecision`, its EventLedger receipt, and the \
                 resulting promoted `ModelLaneMessage` inherit those exact five fields; caller \
                 payloads cannot select or widen them. A foreign account, Principal, session, \
                 AccessSpace, or workspace cannot discover or consume another scope's decision, \
                 and the denial occurs before any promoted-message or EventLedger authority \
                 mutation. The gate durably denies mixed resources from incompatible scopes as \
                 `InputRefMismatch`; PromotionGate never widens a derived artifact to \
                 make mixed-source promotion succeed.",
            ),
            section(
                "workflows",
                "Disagreement and stalled progress",
                "For `parallel_debate`, cloud/local disagreement stays advisory until a \
                 promotion decision selects the winning `Proposal` or `PromotionRequest` and \
                 records rejected `Critique` refs. Stalled work should emit a `Recovery` message with \
                 `recovery_hint_ref`, preserve the ContextBundle handoff, and let validator or \
                 operator lanes append the next advisory verdict. Promotion never makes a \
                 model-authored edit authoritative by itself; the deterministic Rust host records \
                 the EventLedger decision and Locus ownership first.",
            ),
            section(
                "failure_modes",
                "Failure modes",
                "Promotion denies durably when the current EventLedger aggregate/version is \
                 stale or missing (`AggregateVersionMismatch`), the schema id does not match \
                 the current ModelLane registry row (`SchemaMismatch`), the CRDT base snapshot \
                 is stale (`StaleBase`), the CRDT state vector is stale \
                 (`StaleStateVector`), input refs are missing, cross-run, non-advisory, or lack \
                 selected CRDT state (`InputRefMismatch`), the request reports a direct authority \
                 mutation attempt (`DirectAuthorityMutation`), the validator or the operator \
                 authority is missing (both are required, `MissingPromotionAuthority`), or an otherwise approvable decision lacks \
                 a promoted artifact binding (`MissingPromotedArtifactBinding`). \
                 Same `idempotency_key` plus changed canonical content returns an explicit \
                 idempotency conflict instead of appending another decision.",
            ),
            section(
                "recovery",
                "Recovery and diagnostics",
                "Recover by replaying embedded SurrealDB rows through \
                 `ModelLaneStore::replay_promotion_decisions(run_id)` ordered by \
                 `event_ledger_seq`, then compare each row to its `kernel_event_ledger` receipt. \
                 Replay returns an integrity error, not a shorter list, when a recorded decision \
                 is missing or differs from its receipt. Do not read that error as a run without \
                 decisions. `ModelLaneStore::replay_run` does the same for a message whose stored \
                 row differs from its receipt, also when the receipt lost its scope or identity. \
                 Still left out without an error are such a message about a document that this \
                 reader may not read, and a decision whose consumption receipt was changed. \
                 `ModelLaneStore::replay_run` and \
                 `ModelLaneStore::recover_run_after_restart` return an error when a lane of the run \
                 has a receipt but its stored row is missing or differs from it. A planned lane that \
                 was never stored refuses nothing. A lane whose receipt lost its scope or identity \
                 is noticed by `replay_run`, but not by `recover_run_after_restart`. \
                 Inspect `canonical_hash_basis`, `canonical_decision_hash`, \
                 `current_event_ledger_version`, `current_schema_id`, `denial_reason`, \
                 `state_history`, `final_state`, `promotion_gate_ref`, \
                 `promotion_receipt_ref`, `promotion_decision_id`, \
                 `promoted_artifact_ref`, `promoted_artifact_sha256`, \
                 `promoted_artifact_version`, and message routing fields. \
                 HBR-INT-009 posture: Flight Recorder/EventLedger authority is WIRED through \
                  `dexterity_model_lane` promotion-decision rows, but direct Flight Recorder event emission for promotion decisions is DEFERRED-with-reason to the FR-EVT-DEXTERITY follow-on wiring (promotion writes durable EventLedger rows + evidence refs today; a dedicated FlightRecorderEvent stream is not yet emitted). internal_diagnostics is WIRED through the native producer and Problems projection. Palmistry is WIRED as a local watcher: the app starts it and it keeps freeze and crash records on this computer, and \
                 Handshake imports the signed reports of freezes and crashes while its watcher is connected. It does not read promotion rows and is not their \
                 authority.",
            ),
            section(
                "run_commands",
                "Proof commands",
                "Exact MT-004 proof commands: \
                 `cargo test --target-dir ..\\Handshake_Artifacts\\handshake-cargo-target --manifest-path src/backend/handshake_core/Cargo.toml --features test-utils,surreal-test-support --test user_manual_api_tests model_lane_promotion_user_manual_entry_is_current -- --exact`; \
                 `cargo test --target-dir ..\\Handshake_Artifacts\\handshake-cargo-target\\mt004-operator-proof --manifest-path src/backend/handshake_core/Cargo.toml --features app-runtime,test-utils,surreal-test-support,os-keychain --test model_lane_promotion_surreal_tests model_lane_promotion_appends_eventledger_and_replays_decision -- --exact`; \
                 `cargo test --target-dir ..\\Handshake_Artifacts\\handshake-cargo-target\\mt004-operator-proof --manifest-path src/backend/handshake_core/Cargo.toml --features app-runtime,test-utils,surreal-test-support,os-keychain --test model_lane_promotion_surreal_tests model_lane_promotion_rejects_stale_base_schema_mismatch_and_direct_mutation -- --exact`; \
                 `cargo test --target-dir ..\\Handshake_Artifacts\\handshake-cargo-target\\mt004-operator-proof --manifest-path src/backend/handshake_core/Cargo.toml --features app-runtime,test-utils,surreal-test-support,os-keychain --test model_lane_promotion_surreal_tests model_lane_promotion_reordered_inputs_keep_same_decision_hash -- --exact`; \
                 `cargo test --target-dir ..\\Handshake_Artifacts\\handshake-cargo-target\\mt004-operator-proof --manifest-path src/backend/handshake_core/Cargo.toml --features app-runtime,test-utils,surreal-test-support,os-keychain --test model_lane_promotion_surreal_tests model_lane_promotion_preserves_exact_scope_and_denies_foreign_or_mixed_sources -- --exact`; \
                 `cargo test --target-dir ..\\Handshake_Artifacts\\handshake-cargo-target\\mt004-operator-proof --manifest-path src/backend/handshake_core/Cargo.toml --features test-utils,surreal-test-support --test user_manual_behavior_coverage_tests user_manual_names_only_surfaces_that_exist_in_compiled_product_code -- --exact`. \
                 These exercise real embedded SurrealDB, EventLedger append/replay, schema registry \
                 rows, DB-derived CRDT base/state-vector guards, exact promotion decision and \
                 artifact binding, phantom input-ref denial, direct authority mutation rejection, \
                 duplicate idempotency conflict, deterministic sorted refs, typed message routing, \
                 exact owner/Principal/session/AccessSpace/workspace inheritance, cross-scope \
                 default denial before mutation, mixed-source non-widening, and manual parity. \
                 There is no embedded SurrealDB, mock, app/src, app/src-tauri, TypeScript, or structs-only \
                 proof path for Dexterity promotion.",
            ),
        ],
        anchors: vec![
            spec_anchor("4.3.9.2.5"),
            page_link("model-lane-schema"),
            page_link("model-lane-launch-adapters"),
            page_link("model-lane-context-bundle-handoff"),
            NewManualAnchor {
                anchor_kind: "test",
                anchor_value: "worktree_model_lane_live_surreal_tests".into(),
                http_method: "",
            },
        ],
    }
}

fn page_model_lane_context_bundle_handoff() -> NewUserManualPage {
    NewUserManualPage {
        slug: "model-lane-context-bundle-handoff".into(),
        title: "Dexterity ContextBundle Handoffs".into(),
        page_kind: "surface_guide",
        audience: "model_and_operator",
        spec_anchors: vec!["4.3.9.2.5".into()],
        sections: vec![
            section(
                "purpose",
                "What ContextBundle handoffs do",
                "Dexterity uses artifact-backed `ModelLaneContextBundleHandoff` rows to move \
                 model output between local, cloud, CLI, human, subagent, and validator lanes. \
                 A downstream lane receives only replayable artifact refs and typed context \
                 entries; hidden provider memory, chat history, and prompt-only state are never \
                 authority. The stable schemas are \
                 `hsk.model_lane_context_bundle_artifact@1` and \
                 `hsk.model_lane_context_bundle_handoff@1`, the EventLedger aggregate types are \
                 `model_lane_context_bundle_artifact` and \
                 `model_lane_context_bundle_handoff`, and the Rust APIs are \
                 `ModelLaneStore::record_context_bundle_artifact_binding`, \
                 `ModelLaneStore::record_context_bundle_handoff`, \
                 `ModelLaneStore::replay_context_bundle_handoffs`, \
                 `ModelLaneStore::consume_context_bundle_for_downstream`, \
                 `SwarmCoordinator::context_bundle_for_downstream_lane`, \
                 `SwarmCoordinator::invoke_downstream_context_bundle`, and \
                 `model_lane_context_bundle_id_for_handoff`.",
            ),
            section_with_json(
                "schema",
                "Handoff fields",
                "Each artifact binding stores `artifact_binding_id`, run/trace span data, \
                 `artifact_ref`, `artifact_sha256`, required `content_hash`, `artifact_kind`, \
                 `artifact_manifest_ref`, `artifact_payload_ref`, canonical `payload_json`, \
                 EventLedger stream refs, Locus WP/MT/task-board ownership, idempotency key, \
                 `artifact_binding_hash`, and `record_json` in \
                 `model_lane_context_bundle_artifacts`. Each handoff stores `handoff_id`, \
                 deterministic `context_bundle_id`, required `downstream_lane_id`, \
                 `source_lane_id`, `source_message_id`, `artifact_ref`, `artifact_sha256`, \
                 required `content_hash`, `source_kind`, `authority_state`, `selection_state`, \
                 `reason_code`, optional `decision_ref` and `reviewer_ref`, `replay_hint`, \
                 optional `crdt_payload`, `loom_refs`, `memory_pack_refs`, EventLedger stream \
                 refs, required `work_packet_id`, `micro_task_id`, `task_board_id`, \
                 idempotency key, replay order key, and diagnostic payload. Selection state is one of \
                 `selected`, `rejected`, `unresolved`, or `superseded`. The row-level \
                 `context_bundle_hash` covers the replayable handoff payload while the \
                 `context_bundle_id` groups multiple handoffs for one downstream replay. Both \
                 artifact bindings and handoffs retain the server-derived exact resource scope: \
                 `owner_account_id`, `actor_principal_id`, `authenticated_session_id`, \
                 `access_space_id`, and `workspace_id`.",
                json!({
                    "kernel": "Dexterity",
                    "artifact_schema_id": "hsk.model_lane_context_bundle_artifact@1",
                    "schema_id": "hsk.model_lane_context_bundle_handoff@1",
                    "artifact_table": "model_lane_context_bundle_artifacts",
                    "aggregate_type": "model_lane_context_bundle_handoff",
                    "selection_states": [
                        "selected",
                        "rejected",
                        "unresolved",
                        "superseded"
                    ],
                    "handoff_types": [
                        "ModelLaneContextBundleArtifactBindingRecord",
                        "NewModelLaneContextBundleArtifactBinding",
                        "ModelLaneContextBundleHandoffRecord",
                        "NewModelLaneContextBundleHandoff",
                        "ModelLaneDownstreamContextBundle",
                        "ModelLaneCrdtHandoffMetadata",
                        "ModelLaneLoomHandoffRef",
                        "ModelLaneMemoryPackHandoffRef"
                    ],
                    "artifact_api": "ModelLaneStore::record_context_bundle_artifact_binding",
                    "replay_api": "ModelLaneStore::replay_context_bundle_handoffs(run_id, context_bundle_id)",
                    "downstream_api": "ModelLaneStore::consume_context_bundle_for_downstream(run_id, context_bundle_id, downstream_lane_id)",
                    "coordinator_api": "SwarmCoordinator::context_bundle_for_downstream_lane(run_id, context_bundle_id, downstream_lane_id)",
                    "adapter_invocation_api": "SwarmCoordinator::invoke_downstream_context_bundle(run_id, context_bundle_id, downstream_lane_id, adapter, actor)",
                    "kernel_conversion": "ModelLaneDownstreamContextBundle::to_kernel_context_bundle"
                    ,"resource_scope_fields": [
                        "owner_account_id",
                        "actor_principal_id",
                        "authenticated_session_id",
                        "access_space_id",
                        "workspace_id"
                    ]
                }),
            ),
            section(
                "workflows",
                "Model-to-model handoff workflow",
                "Record source `ModelLaneMessage` rows first, then record one \
                 `NewModelLaneContextBundleArtifactBinding` for the payload with \
                 `record_context_bundle_artifact_binding`. The binding requires canonical \
                 `payload_json` whose sha256 equals `artifact_sha256` and `content_hash`, \
                 writes `model_lane_context_bundle_artifacts`, and appends \
                 `ARTIFACT_STORED` to EventLedger. Build a `NewModelLaneContextBundleHandoff` \
                 for every output the downstream lane may see, derive the shared \
                 `context_bundle_id` with `model_lane_context_bundle_id_for_handoff`, then call \
                 `record_context_bundle_handoff`. Dexterity resolves `source_message_id` and \
                 the artifact binding from embedded SurrealDB inside the transaction, checks same-run \
                 and source-lane parity, requires `artifact_ref`, `artifact_sha256`, and \
                 `content_hash` to match both the source message and artifact binding, appends \
                 `CONTEXT_BUNDLE_RECORDED` to EventLedger, stamps the final EventLedger id/seq \
                 plus the exact five-field resource scope into the row and EventLedger payload, \
                 and stores the replay row. Construct the store with `ModelLaneStore::new_scoped`; \
                 its server-derived scope is authority, and a derivative cannot retarget any \
                 owner, Principal, authenticated session, AccessSpace, or workspace field. \
                 A downstream lane uses \
                 `ModelLaneStore::consume_context_bundle_for_downstream` or \
                 `SwarmCoordinator::context_bundle_for_downstream_lane` to resolve only \
                 handoffs addressed to its lane in `event_ledger_seq` order under the exact \
                 server-derived owner account, acting Principal, authenticated session, \
                 AccessSpace, and workspace. Foreign account, Principal, session, AccessSpace, \
                 or workspace contexts are default-denied without disclosing handoff or artifact \
                 identifiers. Mixed-scope source derivation is rejected before a store or consume \
                 can be constructed, so downstream consumption never unions records across source \
                 scopes or widens a derived ContextBundle. The returned lane-local \
                 `ModelLaneDownstreamContextBundle` can be converted with `to_kernel_context_bundle`. \
                 `to_kernel_context_bundle` preserves the downstream context hash and derives the \
                 kernel `CTX-<hash>` id required by ContextBundle V1. \
                 `SwarmCoordinator::invoke_downstream_context_bundle` then passes that kernel \
                 `ContextBundle` to the adapter boundary through `ModelAdapterRequest`.",
            ),
            section(
                "workflows",
                "CRDT, Loom, and FEMS rules",
                "CRDT handoffs use `ModelLaneCrdtHandoffMetadata` with \
                 `schema_id = hsk.model_lane_crdt_payload@1`, `document_id`, `workspace_id`, \
                 `actor_id`, `actor_kind`, `lane_id`, `crdt_site_id`, positive `update_seq`, \
                 Yjs-compatible format `yjs_update_v1` only, \
                 `update_bytes_ref`, `update_sha256`, `state_vector`, \
                 `base_snapshot_ref`, `materialized_projection_hash`, object \
                 `replay_metadata`, `promotion_gate_ref`, optional `promotion_receipt_ref`, \
                 `validation_runner_ref`, and `authority_effect = advisory_only`. Canonical \
                 CRDT authority is the append-only `kernel_crdt_snapshots` and \
                 `kernel_crdt_updates` rows joined to their identity-, payload-, and hash-checked \
                 `kernel_event_ledger` events. Validation locks and replays the cited snapshot \
                 followed by the contiguous, dependency-resolved update chain, derives actor/site \
                 attribution, the state vector, and the Yjs v1 materialization, and verifies \
                 `materialized_projection_hash`. CRDT-bearing source-message admission also resolves \
                 exactly one active `knowledge_crdt_agent_lane_leases` row. Its lane, actor, actor \
                 kind, session, and `correlation_id` must match the resolved update trace; its scope \
                 must be either `workspace:<workspace_id>` or \
                 `document:<crdt_document_id>`; and the database admission timestamp must satisfy \
                 `claimed_at_utc <= lease_admitted_at_utc < expires_at_utc` while \
                 `released_at_utc IS NULL`. Zero matches and multiple covering workspace/document \
                 matches both fail closed. The server-derived `ModelLaneCrdtAuthorityBinding` stores \
                 `lease_id`, `lease_correlation_id`, `lease_scope_kind`, `lease_scope_id`, \
                 `lease_claimed_at_utc`, `lease_expires_at_utc`, and \
                 `lease_admitted_at_utc` in both the message projection and its immutable \
                 `MODEL_RESPONSE_RECORDED` EventLedger payload. The existing `replay_metadata` object is \
                 authoritative: its `replay_order_key`, `dependency_update_ids`, and \
                 `schema_version` must exactly match the persisted embedded SurrealDB update replay \
                 metadata. `promotion_gate_ref` must equal \
                 `promotion-gate://model-lane-message/<source_message_id>`, \
                 `validation_runner_ref` must equal `eventledger://<update_event_id>`, and \
                 `promotion_receipt_ref` remains null while `authority_effect = advisory_only`. If the source \
                 message carries CRDT refs, the handoff must carry CRDT metadata and \
                 `update_bytes_ref` must match the source `crdt_update_ref`. Loom handoffs use \
                 `ModelLaneLoomHandoffRef` with workspace/block ids, optional source/target block \
                 ids, optional materialized artifact ref, content hash/version, \
                 `event_ledger_evidence_ref` beginning with `eventledger://`, and \
                 `flight_recorder_evidence_ref` beginning with `flight-recorder://`; \
                 loom_refs exceeds bounded limit at 64 refs. FEMS context uses explicit \
                 `ModelLaneMemoryPackHandoffRef` rows with `memory_pack_ref`, \
                 `memory_pack_hash`, `scope_tag`, `review_status`, `cloud_safe`, \
                 `classification`, optional `projection_ref`, and `evidence_ref`; \
                 `review_status must be reviewed`, operator_reviewed, or validator_reviewed, \
                 `classification` must be cloud_safe_context, local_only_context, or \
                 operator_reviewed_context, `evidence_ref` must begin with `eventledger://` or \
                 `flight-recorder://`, and `memory_pack_refs exceeds bounded FEMS limit` at 16 \
                 refs. Cloud lanes reject missing, non-cloud-safe, or local_only_context memory \
                 packs. Hidden provider/session memory checks trim and normalize URI case, and \
                 apply to both `memory_pack_ref` and `projection_ref`.",
            ),
            section(
                "failure_modes",
                "Failure modes",
                "ContextBundle handoff writes fail closed when `context_bundle_id` does not match \
                 the deterministic shared context, `source_message_id` is missing or not \
                 replayable, source run/lane/kind/authority differs, `downstream_lane_id`, \
                 `work_packet_id`, `micro_task_id`, or `task_board_id` is missing, \
                 `artifact_ref`, `artifact_sha256`, or `content_hash` differs from the source \
                 message or `ArtifactStore/EventLedger authority`, canonical `payload_json` \
                 does not hash to the artifact content hash, a cloud downstream receives no \
                 `MemoryPack` refs, a `cloud_safe = false` ref, or local_only_context memory, \
                 hidden provider/session memory is supplied through `memory_pack_ref` or \
                 `projection_ref`, `memory_pack_refs exceeds bounded FEMS limit`, \
                 `loom_refs exceeds bounded limit`, `review_status` is not reviewed, \
                 operator_reviewed, or validator_reviewed, CRDT source messages lack \
                 `crdt_payload`, `update_bytes_ref` does not match source `crdt_update_ref`, \
                 `replay_metadata` does not declare Yjs v1 or its `replay_order_key`, \
                 `dependency_update_ids`, or `schema_version` differs from the persisted update, \
                 the snapshot/update rows or their \
                 EventLedger identity/payload/hash evidence disagree, replay is non-contiguous or \
                 has an unresolved dependency, actor/site/vector/materialization derivation fails, \
                 `materialized_projection_hash` differs, run/lane/session/trace ownership crosses, \
                 no exact active lease exists at admission, the lease is released or expired, its \
                 correlation or scope differs, or both workspace and document leases ambiguously \
                 cover the same message, \
                 `promotion_gate_ref` or `validation_runner_ref` differs from its exact derived \
                 value, `authority_effect` is not `advisory_only`, or \
                 `promotion_receipt_ref` is non-null while advisory, Loom evidence refs are missing or use non-EventLedger / \
                 non-Flight Recorder prefixes, or idempotency is reused with a different \
                 `context_bundle_hash` or `artifact_binding_hash`. Missing or mismatched exact \
                 owner/Principal/session/AccessSpace/workspace authority is default-denied at \
                 SQL and post-decode boundaries; a session or AccessSpace switch cannot retarget \
                 an existing ContextBundle or derived artifact ref. Fabricated CRDT authority, \
                 mismatched artifact/lease refs, and tampered projections are rejected inside the \
                 admission transaction: these forged values fail closed before any handoff row is written, \
                 so no `model_lane_context_bundle_handoffs` row is persisted on any denied path.",
            ),
            section(
                "recovery",
                "Recovery and diagnostics",
                "Recover by querying `model_lane_context_bundle_artifacts` for the \
                 `artifact_ref`/hash binding, then query `model_lane_context_bundle_handoffs` \
                 through `ModelLaneStore::replay_context_bundle_handoffs(run_id, \
                 context_bundle_id)` or the downstream-only \
                 `ModelLaneStore::consume_context_bundle_for_downstream`. Creation, idempotent \
                 retry, downstream consume, replay, promotion, and recovery all fail closed through \
                 the same stored-authority validators. A CRDT-bearing message projection must equal \
                 its exact `MODEL_RESPONSE_RECORDED` EventLedger record and full \
                 `crdt_authority_binding`; a ContextBundle projection must recompute its canonical \
                 `context_bundle_hash` and equal its exact `CONTEXT_BUNDLE_RECORDED` EventLedger \
                 record. Old rows with a missing binding are rejected rather than trusted. Inspect \
                 `artifact_manifest_ref`, `artifact_payload_ref`, `payload_json`, \
                 `artifact_binding_hash`, `selection_state`, `source_message_id`, \
                 `downstream_lane_id`, `artifact_ref`, `artifact_sha256`, `content_hash`, \
                 `context_bundle_hash`, `event_ledger_event_id`, `event_ledger_seq`, \
                 `work_packet_id`, `micro_task_id`, `task_board_id`, `owner_account_id`, \
                 `actor_principal_id`, `authenticated_session_id`, `access_space_id`, `workspace_id`, \
                 `crdt_payload.state_vector`, `crdt_payload.base_snapshot_ref`, \
                 `crdt_payload.materialized_projection_hash`, `crdt_payload.replay_metadata`, \
                 `crdt_payload.promotion_gate_ref`, `crdt_payload.validation_runner_ref`, and the \
                 source message's full `crdt_authority_binding` across run, lane, lane/model/CRDT \
                 sessions, lane/CRDT traces, workspace/document/CRDT document, actor/kind/site, \
                 lease id/correlation/scope/claimed/expiry/admission evidence, \
                 update id/sequence/bytes ref, snapshot ref, vector, projection hash, proposal ref, \
                 and update EventLedger event. Lease claim, renew, release, expiry, takeover, \
                 and ModelLane admission share one embedded SurrealDB transaction advisory-lock domain. \
                 Locks are ordered deterministically by `workspace:<workspace_id>` then \
                 `crdt_document:<crdt_document_id>`, so release, expiry, and a second covering claim \
                 cannot appear as phantoms between admission and `MODEL_RESPONSE_RECORDED`. No background \
                 task marks an expired lease; a write under one is denied. Re-run \
                 the locked snapshot-to-update replay and \
                 compare the binding, `replay_metadata` order/dependencies/schema version, derived \
                 vector, materialized hash, and EventLedger evidence; \
                 historical replay resolves the exact persisted `lease_id` and proves that the \
                 lease covered the lane/update at `lease_admitted_at_utc`. A later release or natural \
                 expiry is valid and must not invalidate the immutable admission receipt; a release \
                 at or before admission, shortened expiry, changed identity/scope/correlation, missing \
                 lease row, changed binding, mutable projection/EventLedger disagreement, or \
                 recomputed ContextBundle hash disagreement fails closed. \
                 Do not rewrite the append-only CRDT update or snapshot rows. Also inspect \
                 `loom_refs` and `memory_pack_refs`. \
                 HBR-INT-009 posture: EventLedger is WIRED through `ARTIFACT_STORED` and \
                 `CONTEXT_BUNDLE_RECORDED` rows. Flight Recorder/EventLedger recovery for MT-005 \
                 uses those EventLedger rows plus `flight_recorder_evidence_ref` fields; direct \
                 Flight Recorder event emission is DEFERRED-with-reason until the MT-008 \
                  diagnostics surface. internal_diagnostics is WIRED through the native producer and Problems projection. Palmistry is WIRED as a local watcher: the app starts it and it keeps freeze and crash records on this computer, and \
                 Handshake imports the signed reports of freezes and crashes while its watcher is connected. It does not read handoff rows and is not their authority.",
            ),
            section(
                "run_commands",
                "Proof commands",
                "Exact MT-005 proof commands: \
                 `cargo test --target-dir ..\\Handshake_Artifacts\\handshake-cargo-target --manifest-path src/backend/handshake_core/Cargo.toml --features test-utils,surreal-test-support --test user_manual_api_tests model_lane_context_bundle_user_manual_entry_is_current -- --exact`; \
                 `cargo test --target-dir ..\\Handshake_Artifacts\\handshake-cargo-target\\mt005-operator-proof --manifest-path src/backend/handshake_core/Cargo.toml --features test-utils,surreal-test-support --test model_lane_context_bundle_surreal_tests model_lane_context_bundle_persists_selection_state_and_replays -- --exact`; \
                 `cargo test --target-dir ..\\Handshake_Artifacts\\handshake-cargo-target\\mt005-operator-proof --manifest-path src/backend/handshake_core/Cargo.toml --features test-utils,surreal-test-support --test model_lane_context_bundle_surreal_tests model_lane_context_bundle_missing_artifact_ref_fails_closed -- --exact`; \
                 `cargo test --target-dir ..\\Handshake_Artifacts\\handshake-cargo-target\\mt005-operator-proof --manifest-path src/backend/handshake_core/Cargo.toml --features test-utils,surreal-test-support --test model_lane_context_bundle_surreal_tests model_lane_context_bundle_crdt_state_vector_and_loom_refs_are_replayable -- --exact`; \
                 `cargo test --target-dir ..\\Handshake_Artifacts\\handshake-cargo-target\\mt005-operator-proof --manifest-path src/backend/handshake_core/Cargo.toml --features test-utils,surreal-test-support --test model_lane_context_bundle_surreal_tests model_lane_context_bundle_consume_preserves_exact_scope_and_denies_foreign_or_mixed_sources -- --exact`; \
                 `cargo test --target-dir ..\\Handshake_Artifacts\\handshake-cargo-target\\mt005-operator-proof --manifest-path src/backend/handshake_core/Cargo.toml --features test-utils,surreal-test-support --test user_manual_behavior_coverage_tests user_manual_names_only_surfaces_that_exist_in_compiled_product_code -- --exact`. \
                 These exercise real embedded SurrealDB, EventLedger append/replay, schema registry rows, \
                 selected/rejected/unresolved/superseded replay, artifact binding authority, \
                 downstream-only consumption, coordinator adapter invocation, kernel \
                 ContextBundle CTX-hash conversion, fail-closed \
                 artifact mismatch, missing replay source, cloud-safe FEMS MemoryPack \
                 enforcement, local_only_context cloud rejection, hidden projection_ref \
                 rejection, normalized hidden-memory URI rejection, bounded Loom/FEMS refs, CRDT \
                 state-vector and Yjs update ref validation, exact active lease admission, \
                 released/expired/correlation/scope/ambiguity denial probes, historical replay \
                 after lease release, exact-owner downstream consume, foreign-scope default deny, \
                 mixed-source non-widening without embedded SurrealDB or EventLedger mutation, Loom evidence refs, Flight Recorder \
                 refs, and manual parity. There is no embedded SurrealDB, mock, \
                 app/src, app/src-tauri, TypeScript, \
                 prompt-only, or hidden-memory proof path for Dexterity ContextBundle handoffs.",
            ),
        ],
        anchors: vec![
            spec_anchor("4.3.9.2.5"),
            page_link("model-lane-schema"),
            page_link("model-lane-promotion"),
            NewManualAnchor {
                anchor_kind: "test",
                anchor_value: "worktree_model_lane_live_surreal_tests".into(),
                http_method: "",
            },
        ],
    }
}

fn page_model_lane_cloud_projection_consent() -> NewUserManualPage {
    NewUserManualPage {
        slug: "model-lane-cloud-projection-consent".into(),
        title: "Dexterity Cloud Projection and Consent".into(),
        page_kind: "surface_guide",
        audience: "model_and_operator",
        spec_anchors: vec!["4.3.9.2.5".into(), "5.8".into(), "6.13".into()],
        sections: vec![
            section(
                "purpose",
                "What this cloud boundary does",
                "Dexterity cloud lanes use durable embedded SurrealDB/EventLedger authority before any \
                 BYOK provider call. A cloud launch must resolve \
                 `ModelLaneCloudProjectionPlanRecord` and \
                 `ModelLaneCloudConsentReceiptRecord` rows through \
                 `ModelLaneStore::record_cloud_projection_plan`, \
                 `ModelLaneStore::record_cloud_consent_receipt`, and \
                 `ModelLaneStore::preflight_cloud_spawn_request`. String refs alone are not \
                 authority. The cloud provider is never allowed to become the source of \
                 truth; cloud output stays `ModelLaneAuthority::Advisory` until an approved \
                 PromotionGate decision creates authority.",
            ),
            section_with_json(
                "schema",
                "Durable records",
                "The stable machine schemas are `hsk.model_lane_cloud_projection_plan@2` and \
                 `hsk.model_lane_cloud_consent_receipt@2`. The embedded SurrealDB authority \
                 tables are `model_lane_cloud_authority` and \
                 `model_lane_cloud_event_ledger`; there is no embedded SurrealDB or embedded SurrealDB fallback. \
                 `single_lane` authority binds `run_id`, \
                 `lane_id`, `model_session_id`, `provider_kind`, and `requested_model_id` \
                 exactly. `single_run` authority covers one run and names each of its lanes in \
                 `target_bindings`: `lane_id`, `model_session_id`, `provider_kind`, \
                 `requested_model_id`, `capability_snapshot_ref`, and `provider_endpoint_ref`. A lane \
                 may start only when exactly one binding equals it in all six fields; the service and \
                 the database both check that. A `single_run` consent from before these bindings can \
                 be read and revoked but starts nothing. After a failed batch, retry with a new run, \
                 plan and consent id, because the failed launch revokes its consent. If Handshake \
                 stops during that clean-up, the consent can stay valid until it expires; revoke it by \
                 hand. Both scopes also bind `scope_hash`, \
                 source artifact refs, payload artifact refs, hashes, retention/export \
                 posture, fan-out targets, EventLedger event id/seq, `user_manual_behavior_ref`, \
                 and Locus fields. Replay uses \
                 `ModelLaneStore::replay_cloud_consent_authority(run_id)` and \
                 `ModelLaneStore::replay_run(run_id)`.\n\n\
                 WHO APPROVED IS A TYPED VALUE, NOT A STRING (HBR-PRIV-005/007). \
                 `NewModelLaneCloudConsentReceipt` carries a REQUIRED `approver` of type \
                 `AccountBoundAuthority` — either `AccountBoundAuthority::Account` (owning \
                 account plus actor principal, and optionally authenticated session, access \
                 space, and workspace) or `AccountBoundAuthority::Unattributed` with a stable \
                 machine-readable reason. It is DERIVED SERVER-SIDE from the persisted \
                 product-local exact scope today (authenticated request authority remains \
                 WP-KERNEL-006/007 work) and can never be supplied by the \
                 caller's payload: a receipt naming an account the store may not write as is \
                 refused. Only `approver` decides whether a receipt may authorize a cloud \
                 export; an `AccountBoundAuthority::Unattributed` approver satisfies no \
                 account-scoped launch.\n\n\
                 `approved_by_ref` is RETAINED FOR PROVENANCE AND READ BY NOTHING. It used to \
                 be the only approval surface and it was self-issued — the operator-chat path \
                 wrote `operator://{owner_session}/cloud-selection`, where `owner_session` is a \
                 governance ROLE LABEL, so subject and issuer were the same string. That exact \
                 self-issuance shape is now REJECTED at write time; the column survives so real \
                 lineage is not rewritten, but no gate consults it. Without complete exact \
                 product scope the operator-chat cloud path fails before writing either record. \
                 Legacy unattributed authority may remain readable for migration analysis, but \
                 it cannot create a cloud runtime lane.\n\n\
                 EVERY ProjectionPlan CARRIES AN EXPORT DELEGATION (HBR-PRIV-007). \
                 `NewModelLaneCloudProjectionPlan.export_delegation` is a required \
                 `CloudExportDelegation` with `audience_refs` (the exact third-party endpoints \
                 this projection may reach), `source_scope` (the LOCAL account-bound visibility \
                 the export was derived from, as an `AccountBoundAuthority`), and an optional \
                 `authorization_receipt_ref`. `audience_refs` must be NON-EMPTY and a SUBSET of \
                 the plan's `fan_out_targets`, so an export can never name a destination the \
                 plan did not already disclose; the pair check additionally requires \
                 `export_delegation.source_scope` and the receipt's `approver` to name the SAME \
                 owning account, and enforces `authorization_receipt_ref` against the paired \
                 `consent_receipt_id` when it is present.\n\n\
                 VALIDITY IS 12 HOURS, NOT A YEAR. Operator-chat auto-issued receipts set \
                 `valid_until_utc` to `OPERATOR_CHAT_CLOUD_CONSENT_VALIDITY_HOURS` (12) after \
                 mint time and backdate `valid_from_utc` by \
                 `OPERATOR_CHAT_CLOUD_CONSENT_BACKDATE_MINUTES` (5) for clock skew. Revocation \
                 remains the immediate kill switch; the bounded window is the backstop for a \
                 receipt nobody remembers to revoke, and it cannot survive into the next \
                 working day.",
                json!({
                    "projection_plan": {
                        "table": "model_lane_cloud_authority",
                        "schema_id": "hsk.model_lane_cloud_projection_plan@2",
                        "record": "ModelLaneCloudProjectionPlanRecord",
                        "input": "NewModelLaneCloudProjectionPlan",
                        "event_type": "ARTIFACT_STORED",
                        "aggregate_type": "model_lane_cloud_projection_plan",
                        "required_export_delegation": {
                            "type": "CloudExportDelegation",
                            "audience_refs": "non-empty, subset of fan_out_targets (non-widening)",
                            "source_scope": "AccountBoundAuthority",
                            "authorization_receipt_ref": "optional; enforced equal to consent_receipt_id when present"
                        }
                    },
                    "consent_receipt": {
                        "table": "model_lane_cloud_authority",
                        "schema_id": "hsk.model_lane_cloud_consent_receipt@2",
                        "record": "ModelLaneCloudConsentReceiptRecord",
                        "input": "NewModelLaneCloudConsentReceipt",
                        "event_type": "ARTIFACT_STORED",
                        "aggregate_type": "model_lane_cloud_consent_receipt",
                        "authorization_surface": {
                            "approver": "AccountBoundAuthority (REQUIRED, server-derived, the only value any gate reads)",
                            "approved_by_ref": "provenance only; read by nothing; self-issued operator://{owner_session}/... is rejected at write time",
                            "validity_hours": "OPERATOR_CHAT_CLOUD_CONSENT_VALIDITY_HOURS",
                            "backdate_minutes": "OPERATOR_CHAT_CLOUD_CONSENT_BACKDATE_MINUTES"
                        }
                    },
                    "denial": {
                        "schema_id": "hsk.model_lane_cloud_consent_denial@1",
                        "table": "model_lane_cloud_event_ledger",
                        "reason_code": "CX-MM-007",
                        "aggregate_type": "model_lane_cloud_consent_denial",
                        "provider_call_attempted": false,
                        "partial_authority_state_created": false
                    }
                }),
            ),
            section(
                "workflows",
                "Launch workflow",
                "Use durable ArtifactStore/ContextBundle refs for redacted cloud payload \
                 authority. When the run already exists, create or replay the redacted cloud \
                 payload through ArtifactStore/ContextBundle first, then record a ProjectionPlan, \
                 record a matching ConsentReceipt, attach their refs to the cloud lane, and call \
                 `SwarmCoordinator::spawn_session`. The Owner, signed in as a person, starts a cloud chat with \
                 `POST /operator-chat/launch`. The launch stores the projection plan and the consent of the \
                 Owner itself, before the provider is asked: \
                 operator-chat cloud launches precompute \
                 deterministic ArtifactStore refs (`cloud-input.json` and \
                 `cloud-projection-payload.json`) in the ProjectionPlan before cloud consent \
                 preflight; after `spawn_session` records the ModelLaneRun, \
                 `OperatorChatLaunchService` records both refs with \
                 `ModelLaneStore::record_context_bundle_artifact_binding` before output capture. \
                 If that post-run binding fails, the spawned session is cancelled instead of \
                 continuing with partial cloud authority. The \
                 coordinator invokes `ModelLaneStore::preflight_cloud_spawn_request` before \
                 `factory.create`, so missing, expired, mismatched, or revoked consent returns \
                 `CX-MM-007` with EventLedger evidence (for an exception see `Failure and recovery`) \
                 and no provider call. Consent binding \
                 checks for `single_lane` cover `projection_plan_hash`, `run_id`, `lane_id`, \
                 `model_session_id`, `provider_kind`, `requested_model_id`, `scope_hash`, retention \
                 policy, export posture, and fan-out targets. Checks for `single_run` cover \
                 `projection_plan_hash`, `run_id`, `scope_hash`, `target_bindings`, retention policy, \
                 export posture, and fan-out targets, and reject top-level lane identity fields.\n\n\
                 ONE CONSENT FOR SEVERAL CLOUD LANES. `POST /operator-chat/cloud/single-run/grant-launch` \
                 takes a grant and at least two cloud selections. Sending it is the approval: it \
                 stores one consent and starts every lane under it. The server derives the bindings, \
                 the endpoints, the audience, `scope_hash`, `payload_sha256`, and `redaction_summary` from \
                 the launch and ignores what the body says there. The content that the hash covers is \
                 stored in the plan as `diagnostic_payload.payload`: one entry per lane, in the order \
                 sent, with the lane, the model, the checkout, and the SHA-256 of the prompt instead of \
                 the prompt. The hash is the SHA-256 of its canonical JSON. No screen shows this content \
                 before the launch. The launch starts the sessions and sends no prompt. The prompt hash \
                 is only what the caller announced: nothing compares a prompt that is sent later with \
                 it. The plan stores these fields in the caller's words: `payload_artifact_ref`, \
                 `source_artifact_refs`, `redaction_policy_ref`, `provider_profile_ref`, \
                 `retention_policy`, and `export_posture`. This route stores nothing at \
                 `payload_artifact_ref`. The answer returns the stored `target_bindings`, `payload_sha256`, \
                 and the `instance_ids`. `valid_until_utc` may lie at most 12 hours ahead. The login must \
                 hold workspace Update as well as Create, because a failed launch revokes its \
                 consent; without it the answer is 403 `single_run_revocation_authority_required` \
                 and nothing starts. The number of lanes, the budget, the run, and the checkouts are \
                 checked before the consent is stored.\n\n\
                 The lanes of one such launch may share a checkout, because they start no local \
                 program. They must then name the same working directory and the same \
                 `worktree_id`; if only one of the two is equal the launch is refused. Every other \
                 launch gets `SWARM_CHECKOUT_LEASE_CONFLICT` for that checkout until the last of \
                 these lanes has finished its cleanup. Official CLI lanes never share.\n\n\
                 If one lane fails, the started lanes are cancelled and the consent is revoked, also \
                 when the caller has disconnected. When that cleanup does not finish, the error \
                 answer has a `cleanup` object with the code `single_run_cleanup_incomplete`, the \
                 lanes that were not cancelled, and `retry_revocation`. Send exactly the object in \
                 `retry_revocation` to `/operator-chat/cloud/single-run/revoke` until it succeeds. It \
                 is null when you or someone else revoked the consent first; repeat that revocation \
                 instead. A launch that succeeds after its caller disconnected leaves its lanes running: revoke \
                 the consent to end them.\n\n\
                 A BYOK routing stage cannot use a `single_run` consent: a routing lifecycle with such a \
                 stage is refused before it starts with `routing_single_run_consent_unsupported`. Give \
                 each BYOK stage a `single_lane` consent. An Official CLI stage accepts either scope, \
                 because only the approval, the withdrawal and the time window of a stored consent are \
                 checked for it.\n\n\
                 WIRE CONTRACT CHANGE — `POST /operator-chat/cloud/single-run/grant-launch` now \
                 REQUIRES `export_delegation` inside `projection_plan`. A grant body whose \
                 `projection_plan` omits it does not deserialize, so a caller that worked before \
                 this change must add the delegation block. Minimal shape: \
                 `{\"audience_refs\": [<one or more entries of fan_out_targets>], \"source_scope\": \
                 {\"authority_kind\": \"account\"|\"unattributed\", ...}}`, with an optional \
                 `\"authorization_receipt_ref\": <consent_receipt_id>`. The grant's \
                 `approved_by_ref` field is still accepted and still stored, but it no longer \
                 authorizes anything: the receipt's `approver` is derived from the store's \
                 account context regardless of what the body says.",
            ),
            section(
                "failure_modes",
                "Failure and recovery",
                "Failures are durable and typed: missing ProjectionPlan, missing ConsentReceipt, \
                 expired validity window, mismatched projection hash, provider mismatch, model \
                 session mismatch, scope mismatch, retention/export/fan-out mismatch, revoked \
                 ConsentReceipt, hidden provider/session memory refs, and attempted promoted \
                 cloud output without PromotionGate approval all fail closed. Denials append \
                 `model_lane_cloud_consent_denial` EventLedger rows with `CX-MM-007`, \
                 `consent_status`, `provider_call_attempted = false`, and \
                 `user_manual_behavior_ref`; every denial payload and its idempotency basis carry \
                 exact owner, Principal, authenticated session, AccessSpace, and workspace \
                 attribution. Within that attribution a lane name has at most one stored denial. When \
                 another run already has it, a launch with the same `lane_id` that is refused gets the same \
                 `CX-MM-007` answer but leaves no EventLedger row, only a warning in the log. Use \
                 `SwarmCoordinator::revoke_cloud_consent_receipt` to revoke a receipt; it cancels \
                 covered non-terminal lanes as `ModelLaneStatus::Cancelled`, sets \
                 `failstate_code = CX-MM-007`, writes a `model_lane_terminal` EventLedger row, \
                 and keeps the lane replayable. A lane that already ended keeps its end. If its \
                 ordinary cleanup had begun but not ended the lane, the revocation ends it, that \
                 cleanup still stops the runtime under its own reason, and \
                 `provider_call_cancelled` stays false. When such a cleanup does not finish in time \
                 the call returns an error: the consent is already revoked, so repeat the revocation \
                 with the same actor and reason. If the program of a covered lane does not end, or the \
                 call breaks off before its turn, a cancel, an expired lease or an orderly shutdown can end it later. The lane stays open until the revocation is repeated, \
                 and the repeat then sets `provider_call_cancelled` only when the stored STOP of that program \
                 carries the reason of the revocation. A cloud session that completes after its consent \
                 ran out ends as `Failed` with the reason \
                 `cloud_consent_expired_before_completion` in its terminal event and cleanup \
                 receipt. The completing call then returns an error that contains that reason; the \
                 session is closed, its slot is free and captured output is kept. The process STOP \
                 keeps `completed` with exit code 0, because the process ended normally. A routing \
                 stage whose output is already stored stays `Succeeded`, and the log names the \
                 difference with the same reason code.\n\n\
                 REVOCATION NOW READS AS REVOCATION. A revoked receipt is stored with \
                 `approved` set to false alongside its `Revoked` status, \
                 `revoked_at_utc`, `revocation_ref`, and a `revocation_input_hash`; it no longer \
                 claims to be approved and withdrawn at the same time. The launch gate also \
                 checks revocation BEFORE the approval flag, so a revoked receipt is refused \
                 with `ConsentReceipt is revoked` instead of the misleading \
                 `ConsentReceipt is not approved`. Both orderings fail closed — only one names \
                 the true cause, and until this change the revoked error this page documents was \
                 unreachable on the revocation path. Diagnosing a refusal: \
                 `ConsentReceipt is revoked` means someone withdrew consent (re-grant a new \
                 receipt); `ConsentReceipt is not approved` now means the receipt was never \
                 approved (status is not `Approved`, or `approved` is false); \
                 `ConsentReceipt validity window is not current` means the 12-hour window \
                 elapsed or has not opened yet (mint a fresh grant, or check clock skew against \
                 the 5-minute backdate). At the start of an Official CLI, `belongs to an earlier login` means the \
                 same person gave the consent before logging in again (give it again in the present login).\n\n\
                 ACCOUNT-BOUND AUTHORIZATION FAILURES (HBR-PRIV-005/007), all fail closed with \
                 no provider call: a self-issued `approved_by_ref` whose identity component is \
                 the row's own `owner_session` is refused at WRITE time, before any receipt \
                 exists; an `approver` naming an account the writing store may not write as is \
                 refused with `CX-MM-007`; and at launch time, when the request carries an \
                 exact account context, `AccountBoundAuthority::Unattributed` and another account's \
                 `AccountBoundAuthority::Account` are both refused with `CX-MM-007` plus the \
                 stable scope reason code (`RESOURCE_SCOPE_UNATTRIBUTED`, \
                 `RESOURCE_SCOPE_OWNER_MISMATCH`, or `RESOURCE_SCOPE_WORKSPACE_MISMATCH`) and \
                 never the restricted row's identifiers. The HTTP grant-launch, revocation, and \
                 generic `/operator-chat/launch` cloud handlers require the scoped product router, \
                 compare its immutable exact scope \
                 with the durable `ModelLaneStore`, and refuse a missing, incomplete, or mismatched \
                 scope before recording a ProjectionPlan, ConsentReceipt, lane, denial, or provider \
                 side effect. With a matching scope, `/operator-chat/launch` starts a cloud selection only for \
                 the Owner, signed in as a person. Production HTTP launch consumption is therefore fail-closed: a \
                 system or legacy-unscoped store cannot grant, revoke, or consume cloud authority \
                 through these routes. The lower `ModelLaneStore::record_prepared_launch` and \
                 `record_lane` boundaries independently reject every cloud write without complete \
                 exact scope, so even retained NULL-owner ProjectionPlan/ConsentReceipt rows from \
                 migration analysis cannot create a runtime lane or launch EventLedger side \
                 effect. The delegation is checked too: empty `audience_refs`, an audience \
                 entry that is not in `fan_out_targets` (a widening export), a \
                 `source_scope` owned by a different account than the receipt's `approver`, and \
                 an `authorization_receipt_ref` naming a different receipt each fail closed \
                 before the provider is contacted. Recovery for all of them is the same: record \
                 a fresh ProjectionPlan and ConsentReceipt through the account-scoped store, \
                 then relaunch — never hand-edit a stored row.",
            ),
            section(
                "recovery",
                "Flight Recorder and Palmistry posture",
                "EventLedger is WIRED through embedded SurrealDB `model_lane_cloud_event_ledger` rows for projection, \
                 consent, denial, advisory cloud output, and revocation terminal state. Direct \
                 Flight Recorder event emission is DEFERRED-with-reason until the FR-EVT-CLOUD \
                  emitter is wired to these EventLedger rows. internal_diagnostics is WIRED through the native producer and Problems projection. Palmistry is WIRED as a local watcher: the app starts it and it keeps freeze and crash records on this computer, and \
                 Handshake imports the signed reports of freezes and crashes while its watcher is connected. Its records hold no `run_id`, `lane_id`, \
                 `model_session_id` or EventLedger ref, and it is not launch authority.",
            ),
            section(
                "run_commands",
                "Proof commands",
                "Exact MT-006 proof commands: \
                 `cargo test --locked -j 1 --target-dir ..\\Handshake_Artifacts\\handshake-cargo-target --manifest-path src/backend/handshake_core/Cargo.toml --features test-utils,surreal-test-support --test cloud_model_lane_policy_surreal_tests cloud_projection_and_consent_receipts_persist_and_replay -- --exact --nocapture`; \
                 `cargo test --locked -j 1 --target-dir ..\\Handshake_Artifacts\\handshake-cargo-target --manifest-path src/backend/handshake_core/Cargo.toml --features test-utils,surreal-test-support --test cloud_model_lane_policy_surreal_tests cloud_lane_rejects_missing_expired_mismatched_revoked_and_unscoped_consent_before_provider_call -- --exact --nocapture`; \
                 `cargo test --locked -j 1 --target-dir ..\\Handshake_Artifacts\\handshake-cargo-target --manifest-path src/backend/handshake_core/Cargo.toml --features test-utils,surreal-test-support --test cloud_model_lane_policy_surreal_tests cloud_consent_revocation_and_context_switch_cancel_covered_lanes_with_eventledger_evidence -- --exact --nocapture`; \
                 `cargo test --locked -j 1 --target-dir ..\\Handshake_Artifacts\\handshake-cargo-target --manifest-path src/backend/handshake_core/Cargo.toml --features test-utils,surreal-test-support --test cloud_model_lane_policy_surreal_tests cloud_http_launch_enforces_cross_account_and_delegated_audience_scope -- --exact --nocapture`; \
                 `cargo test --target-dir ..\\Handshake_Artifacts\\handshake-cargo-target --manifest-path src/backend/handshake_core/Cargo.toml --features test-utils --test user_manual_behavior_coverage_tests user_manual_names_only_surfaces_that_exist_in_compiled_product_code -- --exact`. \
                 Use `-j 1` locally because the embedded RocksDB native build is intentionally \
                 bounded on Windows. Passing tests use isolated embedded SurrealDB plus \
                 EventLedger and must not rely on embedded SurrealDB, embedded SurrealDB, prompt-only state, synthetic refs, \
                 or frontend/Tauri launch authority.",
            ),
        ],
        anchors: vec![
            page_link("model-lane-launch-adapters"),
            page_link("model-lane-context-bundle-handoff"),
            page_link("model-lane-promotion"),
            route_anchor("POST", "/operator-chat/cloud/single-run/grant-launch"),
            route_anchor("POST", "/operator-chat/cloud/single-run/revoke"),
            NewManualAnchor {
                anchor_kind: "test",
                anchor_value: "cloud_model_lane_policy_surreal_tests".into(),
                http_method: "",
            },
            NewManualAnchor {
                anchor_kind: "test",
                anchor_value: "model_lane_cloud_consent_scope_surreal_tests".into(),
                http_method: "",
            },
        ],
    }
}

fn page_model_lane_recovery() -> NewUserManualPage {
    NewUserManualPage {
        slug: "model-lane-recovery".into(),
        title: "Dexterity Recovery and Replay".into(),
        page_kind: "state_recovery",
        audience: "model_and_operator",
        spec_anchors: vec!["4.3.9.2.5".into(), "5.8".into(), "6.13".into()],
        sections: vec![
            section(
                "purpose",
                "What recovery reconstructs",
                "Dexterity recovery reconstructs ModelLaneRun, ModelLane, ModelLaneMessage, \
                 ArtifactStore payload refs, lane leases, diagnostic posture, and MT runtime \
                 status from embedded SurrealDB plus kernel_event_ledger. It must not depend on chat \
                 history, terminal scrollback, UI rows, provider traces, or prompt-only state. \
                 Models keep proposing; Handshake performs deterministic checkpoint, replay, \
                 validation, and typed failure recording.",
            ),
            section_with_json(
                "schema",
                "Checkpoint and event records",
                "Recovery checkpoints use `hsk.model_lane_recovery_checkpoint@1` in \
                 `model_lane_recovery_checkpoints`. Each checkpoint carries `run_id`, \
                 `lane_id`, `session_id`, `model_session_id`, lane `status`, \
                 `last_event_ledger_seq`, `last_message_id`, open payload refs, `lease_id`, \
                 `idempotency_scope`, and `recovery_state`. Recovery events use \
                 `hsk.model_lane_recovery_event@1` in `model_lane_recovery_events` and map \
                 canonical event families such as RUN_CREATED, LANE_STARTED, \
                 MESSAGE_RECORDED, PAYLOAD_REF_MISSING, RECOVERY_REQUESTED, \
                 REPLAY_RECONSTRUCTED, RECOVERY_FAILED, and ORPHAN_DETECTED to \
                 EventLedger rows with trace/span/session/model-session metadata.\n\n\
                 Handshake writes a checkpoint after the launch of a lane and after its end, also after the \
                 end that a restart records for a lane that was left over. `capture_lane_checkpoint` \
                 builds it from the stored run and keeps one for each stored version of the lane. \
                 `last_message_id` and the open payload refs mean what the checkpoint saw: a later \
                 message is not in it, and recovery reads that message from the store. Open payload refs \
                 belong to messages for lanes that have not ended. The lane status is that of the lane; \
                 `recovery_state` is that of the run and stays `restartable` while one of its lanes \
                 runs.\n\n\
                 A checkpoint never fails a launch, an end or a shutdown. It may take two seconds, and \
                 during a shutdown all end checkpoints together may take two seconds. What does not fit is \
                 left out with a warning in the log, and the earlier checkpoints stay valid. There is \
                 also no new checkpoint, only a warning, when the lane names no work packet, microtask or \
                 task board, when the end was stored without the workspace Create of the caller, and when \
                 a message of the run is damaged or may not be read by the caller. A failed launch, the \
                 operator's own lane in a chat and the end of a cloud lane through the withdrawal of its \
                 consent get none either.",
                json!({
                    "checkpoint_schema": "hsk.model_lane_recovery_checkpoint@1",
                    "event_schema": "hsk.model_lane_recovery_event@1",
                    "lease_schema": "hsk.model_lane_lease@1",
                    "diagnostic_schema": "hsk.model_lane_diagnostic_tier@1",
                    "mt_status_schema": "hsk.model_lane_mt_runtime_status@1",
                    "tables": [
                        "model_lane_recovery_checkpoints",
                        "model_lane_recovery_events",
                        "model_lane_leases",
                        "model_lane_diagnostic_tier_statuses",
                        "model_lane_mt_runtime_statuses",
                        "model_lane_context_bundle_artifacts",
                        "kernel_event_ledger"
                    ],
                    "failure_codes": ["CX-MM-006", "CX-MM-009", "CX-MM-012", "CX-MM-013", "CX-MM-014"]
                }),
            ),
            section(
                "workflows",
                "Recovery workflow",
                "Call `ModelLaneStore::recover_run_after_restart(run_id)`. Recovery loads the \
                 latest checkpoint, validates the checkpoint EventLedger high-watermark, replays \
                 recovery events up to that high-watermark in `replay_order_seq`, rejects \
                 divergent duplicate idempotency, resolves payload refs through \
                 `model_lane_context_bundle_artifacts` plus EventLedger, verifies CRDT \
                 `base_snapshot_ref` and `state_vector` against recorded ModelLaneMessage rows, \
                 reconstructs run/lane/message state from checkpoint-bounded EventLedger \
                 payloads, and restores checkpoint/forward-bound MT runtime status refs. A refused cloud \
                 launch is returned in `cloud_consent_denials` when its denial was stored before the \
                 checkpoint read the denials of the run; find a later one, also one stored while the \
                 checkpoint was being written, in `model_lane_cloud_event_ledger`. Lane leases are not \
                 replay adjunct state: recovery separately reads the latest committed EventLedger \
                 authority for every lease in the run, so a lease acquired after the checkpoint is \
                 surfaced as active or reclaimed as expired without widening the deterministic \
                 replay watermark or injecting a post-checkpoint lane into `ModelLaneReplay`.",
            ),
            section(
                "failure_modes",
                "Failure modes",
                "Missing/corrupt payload refs return `CX-MM-006` with recovery hints. \
                 Corrupt checkpoints, missing checkpoint high-watermarks, EventLedger sequence \
                 gaps, missing source EventLedger rows, divergent duplicate idempotency keys, \
                 stale CRDT bases, and expired active lease orphans fail closed or record typed \
                 recovery status. Orphan recovery records durable CX-MM-009 `orphan_detected` \
                 recovery events for expired leases found through current lease authority before \
                 takeover or denial. A post-checkpoint lease is therefore never hidden merely \
                 because replay remains checkpoint-bounded.",
            ),
            section(
                "safety",
                "Recovery scope and stale authority",
                "Every account-owned recovery child write inherits the canonical run's exact \
                 five-dimensional resource scope: owner account, actor principal, authenticated \
                 session, AccessSpace, and workspace. The parent run and lane must match that \
                 server-owned scope before the write; a caller cannot retarget a checkpoint, \
                 recovery event, lease, diagnostic tier, or MT runtime status by supplying a run \
                 or lane identifier from another scope. The same resource_scope is recorded in \
                 the recovery child's EventLedger payload and checked against the canonical run \
                 during restart recovery. A stale successor session and each other wrong scope \
                 receive the same absent-shaped result with no restricted identifiers. If the \
                 account-facing server has no complete ResourceScopeQuery, recovery navigation \
                 fails closed as RESOURCE_SCOPE_AUTHORITY_UNAVAILABLE. No recovery path reads \
                 across owners, and Handshake does not recover ModelLane runs by itself when it starts: \
                 see [[backend-navigation-and-identity]].",
            ),
            section(
                "navigation",
                "Diagnostics and operators",
                "HBR-INT-009 is represented by `ModelLaneDiagnosticTierStatusRecord` with \
                 `behavior_id`, tier, state, reason, `follow_up_ref`, and `evidence_ref`. \
                  Flight Recorder/EventLedger evidence alone must fail. `internal_diagnostics` is WIRED through the native producer and Problems projection. Palmistry is WIRED as a local watcher: the app starts it and it keeps freeze and crash records on this computer, and \
                 Handshake imports the signed reports of freezes and crashes while its watcher is connected. Operator-facing recovery \
                 should inspect this page, \
                 the model_lane_recovery_surreal_tests target, and the native diagnostic surface from MT-008.",
            ),
            section(
                "safety",
                "HBR-INT-009 run-level posture",
                "Each ModelLaneRun has ONE correlated three-tier HBR-INT-009 \
                 envelope (a single Flight Recorder + \
                 internal_diagnostics + Palmistry triplet), recorded in \
                 `model_lane_diagnostic_tier_statuses` under \
                 `behavior_id = HBR-INT-009` and validated by \
                 `ModelLaneStore::validate_diagnostic_tier_posture(run_id, \"HBR-INT-009\")` \
                 against durable `internal-diagnostics://session/` and \
                 `palmistry-observation://session/` evidence refs. \
                 internal_diagnostics is WIRED through the native producer and \
                 Problems projection. Palmistry is WIRED as a local watcher: the app \
                 starts it and it keeps freeze and crash records on this computer, \
                 and Handshake imports the signed reports of freezes and crashes while its watcher is connected. The connection that \
                 would add their two run-level observations is not active yet: for a \
                 run started in Operator Chat, Handshake records Flight Recorder as \
                 WIRED and the other two tiers as DEFERRED-with-reason, and they stay \
                 that way. There is no separate observation for each of the \
                 24 wp1.model_lane.* behaviors: every per-behavior UserManual \
                 coverage row references that single run-level envelope (coverage \
                 posture RUN_LEVEL_WIRED), and `verify_model_lane_behavior_evidence` \
                 holds only when the run's durable run-level records exist — absent, \
                 deferred or Flight-Recorder-only evidence fails closed. A tier that is \
                 genuinely unavailable in a worktree is instead recorded as \
                 NOT_APPLICABLE-with-reason or DEFERRED-with-reason with a \
                 follow_up_ref, never silently skipped.",
            ),
            section(
                "safety",
                "Tier-to-evidence-URI binding and diagnostic privacy",
                "Each HBR-INT-009 tier is bound to exactly ONE evidence URI and \
                 `verify_diagnostic_tier_evidence_uri` rejects any other: Tier-1 \
                 Flight Recorder must use `eventledger://kernel/`, Tier-2 \
                 internal_diagnostics must use `internal-diagnostics://session/`, \
                 and Tier-3 Palmistry must use `palmistry-observation://session/`. \
                 Offering one tier's scheme as another tier's evidence is refused \
                 with `DIAGNOSTIC_EVIDENCE_CROSS_TIER_SCHEME_SUBSTITUTION`, because \
                 Tier-2 is Handshake's own in-process self-diagnostics ring while \
                 Tier-3 is the external out-of-process watcher that survives a \
                 freeze or crash: they observe different failure classes and are \
                 never interchangeable. A URI with no bound diagnostic scheme is \
                 refused with `DIAGNOSTIC_EVIDENCE_UNBOUND_SCHEME` and the right \
                 scheme under the wrong root with \
                 `DIAGNOSTIC_EVIDENCE_WRONG_AUTHORITY_ROOT`. The run-level gate also \
                 requires each tier record to be WIRED, since RUN_LEVEL_WIRED is a \
                 liveness claim. Diagnostic privacy (HBR-PRIV-004/HBR-PRIV-005): \
                 `model_lane_diagnostic_tier_statuses` rows carry the migration-0363 \
                 scope columns `owner_account_id`, `actor_principal_id`, \
                 `authenticated_session_id`, `access_space_id`, and `workspace_id`, \
                 and every diagnostic tier read is filtered by the caller's \
                 `ResourceScopeQuery` in the SQL predicate and re-authorized after \
                 deserialization. Another account's or another workspace's \
                 diagnostic reasons, evidence refs, and payloads are therefore \
                 absent rather than denied-with-detail, a row with no owning \
                 account is refused as `RESOURCE_SCOPE_UNATTRIBUTED`, and no denial \
                 message carries the restricted row's identifiers.",
            ),
            section(
                "run_commands",
                "Proof commands",
                "Exact MT-007 proof commands: \
                `cargo test --target-dir ..\\Handshake_Artifacts\\handshake-cargo-target --manifest-path src/backend/handshake_core/Cargo.toml --features test-utils,surreal-test-support --test model_lane_recovery_surreal_tests recovery_replays_checkpoint_events_leases_diagnostics_and_mt_status_after_restart -- --exact`; \
                `cargo test --target-dir ..\\Handshake_Artifacts\\handshake-cargo-target --manifest-path src/backend/handshake_core/Cargo.toml --features test-utils,surreal-test-support --test model_lane_recovery_surreal_tests recovery_bounds_returned_replay_but_reconciles_current_leases_and_forward_messages -- --exact`; \
                `cargo test --target-dir ..\\Handshake_Artifacts\\handshake-cargo-target --manifest-path src/backend/handshake_core/Cargo.toml --features test-utils,surreal-test-support --test model_lane_recovery_surreal_tests recovery_rejects_cross_stream_checkpoint_and_event_sequence_gap_without_mutation -- --exact`; \
                `cargo test --target-dir ..\\Handshake_Artifacts\\handshake-cargo-target --manifest-path src/backend/handshake_core/Cargo.toml --features test-utils,surreal-test-support --test model_lane_recovery_surreal_tests recovery_rejects_checkpoint_projection_and_receipt_corruption_at_boot_and_direct_read -- --exact`; \
                `cargo test --target-dir ..\\Handshake_Artifacts\\handshake-cargo-target --manifest-path src/backend/handshake_core/Cargo.toml --features test-utils,surreal-test-support --test model_lane_recovery_surreal_tests recovery_diagnostic_posture_rejects_missing_and_fr_only_but_preserves_reason_states -- --exact`; \
                `cargo test --target-dir ..\\Handshake_Artifacts\\handshake-cargo-target --manifest-path src/backend/handshake_core/Cargo.toml --features test-utils,surreal-test-support --test model_lane_recovery_surreal_tests recovery_rejects_missing_open_payload_and_late_repair_at_the_original_checkpoint -- --exact`; \
                `cargo test --target-dir ..\\Handshake_Artifacts\\handshake-cargo-target --manifest-path src/backend/handshake_core/Cargo.toml --features test-utils,surreal-test-support --test model_lane_recovery_surreal_tests recovery_rejects_stale_crdt_admission_and_in_bound_recovery_event -- --exact`; \
                `cargo test --target-dir ..\\Handshake_Artifacts\\handshake-cargo-target --manifest-path src/backend/handshake_core/Cargo.toml --features test-utils,surreal-test-support --test model_lane_recovery_surreal_tests recovery_checkpoint_rejects_stale_true_head_and_event_idempotency_conflict_without_mutation -- --exact`; \
                `cargo test --target-dir ..\\Handshake_Artifacts\\handshake-cargo-target --manifest-path src/backend/handshake_core/Cargo.toml --features test-utils,surreal-test-support --test model_lane_recovery_surreal_tests recovery_children_and_ledger_receipts_preserve_all_five_scope_fields_and_navigation -- --exact`; \
                `cargo test --target-dir ..\\Handshake_Artifacts\\handshake-cargo-target --manifest-path src/backend/handshake_core/Cargo.toml --features app-runtime,test-utils,surreal-test-support --test model_lane_recovery_scope_api_surreal_tests composed_http_recovery_uses_authenticated_launch_and_preserves_get_state -- --exact`; \
                `cargo test --target-dir ..\\Handshake_Artifacts\\handshake-cargo-target --manifest-path src/backend/handshake_core/Cargo.toml --features test-utils,surreal-test-support --test model_lane_recovery_scope_api_surreal_tests recovery_denies_each_scope_mismatch_stale_revoked_and_incomplete_context -- --exact`; \
                 `cargo test --target-dir ..\\Handshake_Artifacts\\handshake-cargo-target --manifest-path src/backend/handshake_core/Cargo.toml --features test-utils,surreal-test-support --test user_manual_behavior_coverage_tests user_manual_names_only_surfaces_that_exist_in_compiled_product_code -- --exact`.",
            ),
        ],
        anchors: vec![
            page_link("model-lane-schema"),
            page_link("model-lane-context-bundle-handoff"),
            page_link("model-lane-cloud-projection-consent"),
            NewManualAnchor {
                anchor_kind: "test",
                anchor_value: "worktree_model_lane_live_surreal_tests".into(),
                http_method: "",
            },
        ],
    }
}

fn page_model_lane_diagnostics() -> NewUserManualPage {
    NewUserManualPage {
        slug: "model-lane-diagnostics".into(),
        title: "Dexterity Lane Diagnostics".into(),
        page_kind: "surface_guide",
        audience: "model_and_operator",
        spec_anchors: vec!["4.3.9.2.5".into(), "5.8".into(), "6.13".into()],
        sections: vec![
            section(
                "purpose",
                "What the diagnostics pane proves",
                "Dexterity Lane Diagnostics is the native Rust operator/model surface for \
                 inspecting live and recovered ModelLaneRun state. It reads \
                 `ModelLaneStore::diagnostics_projection(run_id)` through embedded SurrealDB plus \
                 kernel_event_ledger, never from chat history, terminal scrollback, \
                 provider state, Tauri/WebView authority, React state, or prompt-only \
                 diagnostics. Models propose lane work; Handshake records, projects, \
                 filters, and drills into deterministic state.",
            ),
            section_with_json(
                "schema",
                "Projection contract",
                "The native pane consumes `native_swarm_lane_diagnostics`. The projection \
                 includes run identity, lane status and message counts, payload errors, \
                 orphan and reclaimable lease state, message payload refs, promotion state, \
                 trace/span/link IDs, EventLedger event IDs, FlightRecorder correlation \
                 IDs, HBR-INT-009 diagnostic tiers, Locus/Loom/FEMS refs, ContextBundle \
                 refs, memory pack refs and hashes, ArtifactStore refs, and CRDT \
                 base/state-vector refs.",
                json!({
                    "surface_contract_id": "native_swarm_lane_diagnostics",
                    "backend_methods": [
                        "ModelLaneStore::diagnostics_projection",
                        "ModelLaneStore::latest_diagnostics_projection"
                    ],
                    "http_routes": [
                        "GET /swarm/model-lanes/diagnostics/latest",
                        "GET /swarm/model-lanes/diagnostics/{run_id}"
                    ],
                    "native_author_ids": [
                        "swarm-lane-diagnostics.surface",
                        "swarm-lane-diagnostics.filter.run",
                        "swarm-lane-diagnostics.filter.lane",
                        "swarm-lane-diagnostics.filter.message",
                        "swarm-lane-diagnostics.action.refresh"
                    ],
                    "required_tiers": ["flight_recorder", "internal_diagnostics", "palmistry"],
                    "authority_tables": [
                        "model_lane_runs",
                        "model_lanes",
                        "model_lane_messages",
                        "model_lane_leases",
                        "model_lane_diagnostic_tier_statuses",
                        "model_lane_mt_runtime_statuses",
                        "kernel_event_ledger"
                    ]
                }),
            ),
            section(
                "workflows",
                "Operator and model workflow",
                "Open the pane from the `Lane Diagnostics` tab of `LAB` or `STUDIO`, or with the \
                 Settings feature button `settings.feature.open.swarm-lane-diagnostics`. Each \
                 native author id of the pane ends in `.pane.<pane token>`. In the pane, use the run, \
                 lane, and message filters to narrow a run; use payload and promotion \
                 drilldowns to inspect message payload authority, EventLedger linkage, \
                 FlightRecorder correlation, CRDT base/state-vector refs, Locus/Loom/FEMS \
                 refs, and PromotionGate state. In this diagnostics path, \
                 `flight_recorder_correlation_id` is an EventLedger-backed alias: the \
                 EventLedger event ID is the durable FlightRecorder correlation until a \
                 distinct FlightRecorder row is emitted for the same lane/message.",
            ),
            section(
                "failure_modes",
                "Failure modes",
                "The native surface rejects projections with a wrong surface contract, \
                 empty run ID, lane/message count mismatch, missing stable lane author IDs, \
                 missing payload refs, missing EventLedger/FlightRecorder evidence, or \
                 missing HBR-INT-009 tiers. The diagnostics read answers 500 \
                 `MODEL_LANE_DIAGNOSTICS_INTEGRITY_FAILURE` and names the kind and the run when a \
                 recorded lane, message, lease, diagnostic tier or MT runtime status of a readable run \
                 is not readable, or when the record or its receipt is damaged. If the stored text of a \
                 record, the run's own included, is not valid JSON, the read answers 503 \
                 `MODEL_LANE_DIAGNOSTICS_AUTHORITY_UNAVAILABLE` instead and names neither the kind nor \
                 the run. If it is the run's own record, the read of the latest run also answers 503; read \
                 another run by its id. No action of the product stores such a record: \
                 it means that the store was damaged. A message that names a \
                 document which the reader may not read is left out without an error. A run whose own \
                 row is missing, damaged or not attributed to the reader answers like a run that does \
                 not exist; if its row or its first receipt still shows the reader that it was \
                 recorded, the server log has one warning with the run id. Backend projection failures surface as a pane \
                 error with author ID `swarm-lane-diagnostics.error`. If the initial load fails, \
                 use `swarm-lane-diagnostics.action.refresh` (with its pane suffix) after the backend is available. \
                 Refresh uses the pane's Run filter. Clear it to load the latest run. A later \
                 refresh failure keeps the last successful projection marked STALE. Closing the \
                 tab discards its pending result. Reopening the run starts a fresh load. The request \
                 client records a typed completion, including local authorization rejection \
                 before network dispatch, through internal_diagnostics for the standalone \
                 Palmistry ring reader. The marker contains no run IDs or error text. It carries \
                 no business-event or survivor verdict. Flight Recorder-only \
                 diagnostics are not enough. Tier-2 internal_diagnostics is WIRED for typed \
                 panic-latch, UI heartbeat, frame-time, resource, backend-route, GUI-action and \
                 mechanical-job events. The native panic hook durably writes a bounded, content-free \
                 crash record containing build/session/process identity, payload class only, a hashed \
                 source location, at most 128 hashed backtrace lines, and at most 32 recent typed \
                 mechanical events; raw panic payloads, source paths, stack text, prompts, keys, and \
                 project content are not fields in that record. Tier-3 Palmistry is WIRED as a quiet separate process \
                 that the app starts. It observes freezes and unexpected exits and keeps its records on this \
                 computer. Settings -> Diagnostics shows them, and the signed reports of freezes and crashes are \
                 imported into Flight Recorder while the watcher is connected.",
            ),
            section(
                "recovery",
                "Palmistry crash and freeze recovery",
                "Open the Problems pane from the `Problems` tab of `MAIN`, `CKC`, `INGEST` or `STAGE`, from \
                 `Open Problems` in the context menu of the health item in the status bar, or with the Settings \
                 feature button `settings.feature.open.problems`, to inspect the live internal_diagnostics heartbeat, frame \
                 and resource counters and recent typed events. Its list `Recovered Palmistry records` does not \
                 show the records of the watcher described here.\n\n\
                 The app starts the Palmistry watcher as a separate process without a window, before its own \
                 window opens. It runs `palmistry.exe` from the folder of the app, or the file named in \
                 `HANDSHAKE_PALMISTRY_EXE`. If the watcher cannot start, the app runs without it. It never \
                 starts while `HANDSHAKE_HOST_SCOPE_ID` is not set for the app, see \
                 [[startup-and-run-commands]]; a restart of Handshake then helps only with the value set. After a normal \
                 exit the app asks the watcher to stop, and no crash is recorded. The signing key of the watcher \
                 reaches only that watcher, over a one-shot inherited pipe. Unsigned ZIPs are development-only and \
                 are not production installers.\n\n\
                 When the app freezes, ends unexpectedly, or a watched child process stalls, the watcher writes \
                 a JSON record to the `survivors` folder of the app diagnostics (on Windows \
                 `%LOCALAPPDATA%/Handshake/diagnostics/survivors`, or `survivors` in the folder named in \
                 `HANDSHAKE_DIAGNOSTICS_DIR`), or to the folder named in `HANDSHAKE_PALMISTRY_SURVIVOR_DIR`. \
                 Records of earlier versions stay in `handshake/palmistry/survivors` in the local application \
                 data folder and are still shown. A record holds numbers, typed codes, times and local paths, no \
                 project content. For each app session it keeps the latest freeze and the latest crash, and for \
                 each watched child process its latest stall.\n\n\
                 On Windows the watcher also writes a signed report, `survivor-<time>-<record id>.json`, for a \
                 freeze and for an unexpected end of the app. Do not edit it: its signature would no longer fit. \
                 While the watcher of the present run is connected, the app sends the signed reports of earlier \
                 runs to the backend, which checks the signature, stores them and records them in Flight \
                 Recorder. The app then says at the top of the window, in one line for each report, what \
                 happened and when, for example that Handshake ended unexpectedly. Nothing is asked of you. \
                 \"Details\" (`crash-notices.details`) holds the exit code and whether a minidump was written. \
                 \"Show record\" (`crash-notices.show-record`) opens Settings -> Diagnostics; it needs an open \
                 workspace. \"Close\" (`crash-notices.close`) only hides the notice; nothing continues the \
                 earlier run. A \
                 report that cannot be read or stored at the moment stays in its folder and is tried again. A \
                 report that is damaged, does not fit its watcher or is older than 30 days is moved to the \
                 folder `rejected` and is not imported. A report can only be imported by the same person and on \
                 the same computer, and only if the watcher of its run was connected. It also waits until the \
                 watcher of the present run is one that was registered in the same workspace. If \
                 `HANDSHAKE_PALMISTRY_SURVIVOR_DIR` names another folder, the reports there are not imported.\n\n\
                 To read the local records, open Settings -> Diagnostics (`settings.section.diagnostics`) and \
                 look at \"Crash records\" (`diagnostics_palmistry`), the first part of that section. Its first \
                 line (`diagnostics_palmistry_connection`) \
                 says whether the watcher is connected and, if not, why. It connects only after a login, in a \
                 workspace with a work profile, and Handshake has no screen for choosing one yet. If the first \
                 workspace has no fitting work profile, or the login has no right there, the app tries again in \
                 the next workspace that you open. The watcher then belongs to the login and to the workspace in \
                 which it was registered. When only the backend starts again, or when you open another workspace \
                 in the same login, the app connects the same watcher again by itself, normally within a minute; \
                 until then the line can still say that it is connected. Another login, also of the same person, \
                 cannot take over a watcher that an earlier login of this app run has registered. The line then \
                 asks for a restart of Handshake, which starts a new watcher. Until then the watcher still runs \
                 and writes its local records, but no reports are imported and Argus actions get no durable \
                 receipt. Below, the newest record comes first with its kind, its time and one of the words \
                 explained here. Its \"Details\" (`diagnostics_palmistry.details.0` for the first record) holds \
                 the process id, how long a freeze lasted when it was confirmed, the exit code of a crash, the \
                 path of the minidump if one was written, and the recorded events. \
                 `imported` means that the backend has stored the report. `pending` means that it has not. \
                 `cannot be checked` means that no signed report for the record lies in the folder: there never \
                 was one, as for records of earlier versions and for a stalled child process, or it was moved to \
                 `rejected`, which after 30 days also happens to an imported report. Such a record will not be \
                 imported from now on. You can also open the JSON files and the minidump yourself. The minidump \
                 is never sent. For models: the route POST `/internal-diagnostics/palmistry/start` connects the \
                 watcher that the app has started and never starts a process. The app calls it by itself with \
                 the mode `REGISTER_WATCHER` or `ADOPT_EXISTING`. A request without a mode, or with the mode \
                 LEGACY, gets 400 before anything is looked at or done.\n\n\
                 The diagnostic ring supports `PresentStalled` (code 14), but the current heartbeat \
                 producer still uses `SlowFrame`. For a compatible reader, `Degraded/Warn` marks a \
                 presentation stall and `Recovered/Info` marks its end. Check the thread ID, event \
                 sequence and monotonic timestamp in nanoseconds. Read `counter_a` as the previous \
                 published beat, `counter_b` as the watched-window count and `metric_micros` as the \
                 elapsed wait in microseconds. A mapped event alone does not establish a freeze or \
                 durable recovery. Compare both transitions in the mapped ring with the original \
                 survivor record when available. The default `evidence` feature includes event \
                 serialization and three-tier JSON evidence. Disabling default features on the \
                 standalone ring keeps the wire format but omits both. Upgrade readers before \
                 enabling code 14. Older readers may skip it or reject a mixed snapshot. Disable \
                 emission before rolling back readers and keep the original records and a \
                 compatible reader for recovery. \
                 For code 14, FLIGHT_RECORDER is NOT_APPLICABLE because presentation timing is \
                 mechanical and carries no business authority. \
                 INTERNAL_DIAGNOSTICS is DEFERRED because the standalone check covers typed \
                 mapped read-back only. MT-215 must wire and verify the live producer. \
                 PALMISTRY is DEFERRED because a record eligible for a survivor snapshot still \
                 needs live reader and producer verification together in MT-215 and MT-214. \
                 Code 14 adds no watcher, detection rule or process.",
            ),
            section(
                "safety",
                "HBR-INT-009 run-level posture",
                "Each ModelLaneRun has ONE correlated three-tier HBR-INT-009 \
                 envelope (a single Flight Recorder + \
                 internal_diagnostics + Palmistry triplet), recorded in \
                 `model_lane_diagnostic_tier_statuses` under \
                 `behavior_id = HBR-INT-009` and validated by \
                 `ModelLaneStore::validate_diagnostic_tier_posture(run_id, \"HBR-INT-009\")` \
                 against durable `internal-diagnostics://session/` and \
                 `palmistry-observation://session/` evidence refs. \
                 internal_diagnostics is WIRED through the native producer and \
                 Problems projection. Palmistry is WIRED as a local watcher: the app \
                 starts it and it keeps freeze and crash records on this computer, \
                 and Handshake imports the signed reports of freezes and crashes while its watcher is connected. The connection that \
                 would add their two run-level observations is not active yet: for a \
                 run started in Operator Chat, Handshake records Flight Recorder as \
                 WIRED and the other two tiers as DEFERRED-with-reason, and they stay \
                 that way. There is no separate \
                 observation for each of the 24 wp1.model_lane.* behaviors: every \
                 per-behavior UserManual coverage row references that single \
                 run-level envelope (coverage posture RUN_LEVEL_WIRED), and \
                 `verify_model_lane_behavior_evidence` holds only when the run's \
                 durable run-level records exist — absent, deferred or \
                 Flight-Recorder-only evidence fails closed. A tier that is genuinely unavailable in a \
                 worktree is instead recorded as NOT_APPLICABLE-with-reason or \
                 DEFERRED-with-reason with a follow_up_ref, never silently skipped.",
            ),
            section(
                "safety",
                "Tier-to-evidence-URI binding and diagnostic privacy",
                "Each HBR-INT-009 tier is bound to exactly ONE evidence URI and \
                 `verify_diagnostic_tier_evidence_uri` rejects any other: Tier-1 \
                 Flight Recorder must use `eventledger://kernel/`, Tier-2 \
                 internal_diagnostics must use `internal-diagnostics://session/`, \
                 and Tier-3 Palmistry must use `palmistry-observation://session/`. \
                 Offering one tier's scheme as another tier's evidence is refused \
                 with `DIAGNOSTIC_EVIDENCE_CROSS_TIER_SCHEME_SUBSTITUTION`, because \
                 Tier-2 is Handshake's own in-process self-diagnostics ring (panic \
                 hook, UI-thread heartbeat, frame-time, CPU/RSS/GPU counters) while \
                 Tier-3 is the external out-of-process watcher that survives a \
                 freeze or crash: they observe different failure classes and are \
                 never interchangeable, so a run that only produced Palmistry \
                 observations has no in-process diagnostics coverage at all. A URI \
                 with no bound diagnostic scheme is refused with \
                 `DIAGNOSTIC_EVIDENCE_UNBOUND_SCHEME` and the right scheme under the \
                 wrong root with `DIAGNOSTIC_EVIDENCE_WRONG_AUTHORITY_ROOT`. The \
                 machine-readable coverage matrix `hsk.user_manual_behavior_coverage@1` \
                 carries that binding alongside every behavior row, so a serialized \
                 matrix cannot advertise a looser contract than the compiled gate. \
                 Diagnostic privacy (HBR-PRIV-004/HBR-PRIV-005): \
                 `model_lane_diagnostic_tier_statuses` rows carry the migration-0363 \
                 scope columns `owner_account_id`, `actor_principal_id`, \
                 `authenticated_session_id`, `access_space_id`, and `workspace_id`, \
                 and every diagnostic tier read is filtered by the caller's \
                 `ResourceScopeQuery` in the SQL predicate and re-authorized after \
                 deserialization. Another account's or another workspace's \
                 diagnostic reasons, evidence refs, and payloads are therefore \
                 absent rather than denied-with-detail; a cross-account read is \
                 reported as `RESOURCE_SCOPE_OWNER_MISMATCH`, a row with no owning \
                 account as `RESOURCE_SCOPE_UNATTRIBUTED`, and no denial message \
                 carries the restricted row's identifiers. There is no cross-owner \
                 diagnostic read: a `ModelLaneStore` without the exact five-field \
                 scope, also one that holds a `SystemScopeAuthority`, is refused.",
            ),
            section(
                "navigation",
                "Diagnostics and related pillars",
                "Dexterity Lane Diagnostics bridges the model-lane kernel to Argus, \
                 FlightRecorder/EventLedger, Locus, Loom, and FEMS. Argus observes the \
                 native AccessKit author IDs instead of a WebView DOM. FlightRecorder and \
                 EventLedger provide durable business-event evidence. An Argus click is applied only \
                 after the exact target handler acknowledges that action ID and a newer render revision \
                 is published; target removal or unrelated semantic drift is never success evidence. A \
                 non-secret SetValue requires its exact requested value in the newer target snapshot. \
                 The action result is independent from evidence durability. \
                 Durable receipts for Argus actions exist only while the Palmistry watcher of the app is \
                 connected: the route POST `/internal-diagnostics/argus/action-receipt` accepts a receipt only \
                 for a connected watcher. Settings -> Diagnostics says whether it is, see `Palmistry crash and \
                 freeze recovery` above. If the store fails while the receipt is checked, it answers 500 \
                 `internal_error`; a refusal stays 403. Without a receipt an action can still be applied: its \
                 result then carries a `durability_error`, and no EventLedger receipt or Flight Recorder copy is \
                 written for it. The error does not change the observed UI result. Action values, \
                 errors, prompts, and content are excluded from the route's closed request shape. MT-008 uses the \
                 EventLedger event ID as the FlightRecorder correlation alias for the lane \
                 diagnostics projection. Locus/Loom/FEMS refs \
                 keep model messages connected to workspace locality, artifact libraries, \
                 and typed memory capsules. The surface is part of the Rust native frontend \
                 and Rust backend; it does not rely on React, TypeScript, Tauri command \
                 authority, npm tests, or WebView inspection.",
            ),
            section(
                "run_commands",
                "Proof commands",
                "The backend posture test checks canonical run/tier/latest projection and rejects \
                 FlightRecorder-only posture; the route test checks persisted session, capability, \
                 and workspace-grant admission. These are commands to run, not recorded verdicts: \
                 `cargo test --target-dir ..\\Handshake_Artifacts\\handshake-cargo-target --manifest-path src/backend/handshake_core/Cargo.toml --features test-utils,surreal-test-support --test model_lane_diagnostics_surreal_tests diagnostics_require_complete_hbr_posture_and_project_canonical_receipts -- --exact`; \
                 `cargo test --target-dir ..\\Handshake_Artifacts\\handshake-cargo-target --manifest-path src/backend/handshake_core/Cargo.toml --features test-utils,surreal-test-support --test model_lane_diagnostics_surreal_tests diagnostics_route_requires_persisted_session_capability_and_workspace_grant -- --exact`; \
                 `cargo test --target-dir ..\\Handshake_Artifacts\\handshake-cargo-target --manifest-path src/frontend/handshake_native_composition_tests/Cargo.toml --test test_swarm_lane_diagnostics_argus swarm_lane_diagnostics_argus_lists_filters_and_drills_down -- --exact`; \
                 `cargo test --target-dir ..\\Handshake_Artifacts\\handshake-cargo-target --manifest-path src/frontend/handshake_native_composition_tests/Cargo.toml --test test_swarm_lane_diagnostics_argus swarm_lane_diagnostics_argus_rejects_missing_author_id_and_count_mismatch -- --exact`; \
                 `cargo test --target-dir ..\\Handshake_Artifacts\\handshake-cargo-target --manifest-path src/backend/handshake_core/Cargo.toml --features test-utils --test user_manual_behavior_coverage_tests user_manual_names_only_surfaces_that_exist_in_compiled_product_code -- --exact`.",
            ),
        ],
        anchors: vec![
            page_link("model-lane-recovery"),
            page_link("model-lane-context-bundle-handoff"),
            page_link("usermanual-surface"),
            route_anchor("GET", "/swarm/model-lanes/diagnostics/latest"),
            route_anchor("GET", "/swarm/model-lanes/diagnostics/:run_id"),
            NewManualAnchor {
                anchor_kind: "test",
                anchor_value: "user_manual_behavior_coverage_tests".into(),
                http_method: "",
            },
        ],
    }
}

fn page_model_lane_navigation() -> NewUserManualPage {
    surface_page(
        "model-lane-navigation",
        "Dexterity ModelLane Backend Navigation",
        SurfaceGroup::ModelLaneNavigation,
        "Dexterity ModelLane navigation is the no-context lookup surface for model-lane \
         runtime state. It resolves runs, lanes, messages, artifact/context bundle rows, \
         traces/spans, diagnostic tiers, and recovery rows from embedded SurrealDB plus \
         kernel_event_ledger. Navigation is read-only. Use the linked EventLedger receipts \
         to identify authorized sources before following up in the owning tools.",
        vec![
            section_with_json(
                "schema",
                "Projection contract",
                "All eight GET routes accept the `hsk.model_lane_navigation_request@1` contract \
                 and return `hsk.model_lane_navigation@2` as `ModelLaneNavigationProjection`. \
                 The historical `hsk.model_lane_navigation@1` response described full records. \
                 Read `route_id`, `lookup_kind`, `lookup_ref`, input/output schema refs, manual \
                 refs, error codes, and recovery routes from the current projection. Runs, lanes, \
                 and messages carry a nested `source` with identifiers and EventLedger receipt \
                 coordinates. Artifacts, context handoffs, recovery checkpoints and events, \
                 leases, diagnostic tiers and MT status expose these fields directly. \
                 Run `memory_pack`, artifact `aliases`, and MT status `micro_task_id` can be \
                 absent. Never infer hidden data from another row. The current projection \
                 leaves `flight_recorder_refs` empty. Lookup keys include `run_id`, \
                 `lane_id`, `message_id`, `model_session_id`, `session_id`, `wp_id`, \
                 `mt_id`, `task_board_id`, `artifact_ref`, `context_bundle_id`, Locus refs, Loom refs, FEMS refs, \
                 MemoryPack refs, EventLedger event IDs/sequences, `trace_id`, `span_id`, \
                 and error codes carried by the recovered rows. \
                 `locus_ref` and `locus_binding_ref` match only the Locus binding stored on a \
                 run or lane, never text inside a payload. `memory_pack_ref` and \
                 `memory_pack_hash` match only the value stored on a run, and only when that \
                 pack is stored and verified and the caller may read it. Reading needs \
                 `memory.read` for the workspace's memory packs and read access to every source \
                 of the pack: `fs.read` for a document, its own read grant for an artifact. \
                 Otherwise the answer is the same `not_found` as for an unknown value. Known \
                 limit: packs that the product writes with document sources are not recognised \
                 yet and answer `not_found` even with all permissions. `fems_ref` is another name \
                 for `memory_pack_ref`: it finds only the pack stored on the run, not the \
                 `memory_pack_refs` of a context handoff, and no other FEMS reference. \
                 `loom_block_id` finds the run whose stored context handoff names that Loom \
                 block and the workspace of the request together in one `loom_refs` entry; the \
                 block of a rich document has the id of the document. \
                 `loom_ref` takes the same id with or without one leading `loom://`. The caller \
                 needs the right to read the block; otherwise, and \
                 when the block was deleted, the answer is the same `not_found` as for an \
                 unknown block. A hit means that a stored handoff names the block, not that its \
                 content was used. Known limit: no normal product workflow stores context \
                 handoffs yet, so a Loom lookup finds only handoffs that another caller of \
                 `ModelLaneStore::record_context_bundle_handoff` stored. A handoff counts when the \
                 caller may read it, its source message, the sending lane and its artifact. With a \
                 `crdt_payload` the caller must also be allowed to read the CRDT document. Without one, \
                 the source message must have no CRDT fields either, and every other message or \
                 handoff of the run that names the same artifact must be readable and without CRDT \
                 data too. The same rules apply to every lookup that uses a handoff. \
                 `context_bundle_id` finds the handoffs with that id. When no handoff of the run \
                 carries it, it finds the run whose own `context_bundle_id` is equal. `artifact_ref` \
                 also finds an artifact that no handoff names, unless a message that names it is not \
                 readable, has CRDT data or names another hash. An artifact that no message names \
                 stays hidden while one of the caller's own messages in that run is damaged. `error_code` finds the code of a lane \
                 or recovery event. When none in the run has it, it finds the context handoffs whose \
                 `reason_code` is equal; the answer then leaves out the other handoffs of the run. \
                 `error_codes` also lists the reason code of every handoff in the answer, and the failure \
                 code of the run and of its messages and the code of the failure kind of a recovery \
                 event; `error_code` does not search the last three. An empty \
                 value, or an `event_ledger_seq` that is not a whole number, answers 400 \
                 `bad_request`, whatever is stored. Only an empty `behavior_id`, `tier` or `mt_id` of the \
                 diagnostics route answers 200: the run with no diagnostic tier, or for `mt_id` with no \
                 microtask status. `lookup_kind` names the kind of the requested value; \
                 `lookup_ref` repeats that value and does not prove that a matching row exists. \
                 The trace route returns `lookup_kind` `trace_span` \
                 with the span id, or the trace id when no span was given. A missing run alone does \
                 not mean that a span is unknown: the span matched nothing when the run is absent \
                 and lanes, messages, context handoffs, and recovery events are all empty. The \
                 diagnostics route returns `diagnostic_tier` with the first given value of behavior \
                 id, tier, and MT id, or the run id. The recovery route returns `recovery` with the \
                 run id. `recovery_routes` lists two GET routes, then \
                 `ModelLaneStore::recover_run_after_restart` and `ModelLaneStore::replay_run`, \
                 which are method names, not HTTP routes. Selectors that are not \
                 natural route path parameters use `GET /swarm/model-lanes/navigation/lookup` \
                 with exactly one query selector.",
                json!({
                    "schema_id": "hsk.model_lane_navigation@2",
                    "input_schema_ref": "hsk.model_lane_navigation_request@1",
                    "output_schema_ref": "hsk.model_lane_navigation@2",
                    "surface_contract_id": "native_swarm_lane_diagnostics",
                    "backend_methods": [
                        "ModelLaneStore::navigation_by_run",
                        "ModelLaneStore::navigation_by_lane",
                        "ModelLaneStore::navigation_by_message",
                        "ModelLaneStore::navigation_by_artifact_or_context",
                        "ModelLaneStore::navigation_by_trace",
                        "ModelLaneStore::navigation_by_diagnostics",
                        "ModelLaneStore::navigation_by_recovery",
                        "ModelLaneStore::navigation_by_lookup"
                    ],
                    "routes": [
                        "GET /swarm/model-lanes/navigation/runs/{run_id}",
                        "GET /swarm/model-lanes/navigation/lanes/{lane_id}",
                        "GET /swarm/model-lanes/navigation/messages/{message_id}",
                        "GET /swarm/model-lanes/navigation/artifacts",
                        "GET /swarm/model-lanes/navigation/traces/{trace_id}",
                        "GET /swarm/model-lanes/navigation/diagnostics/{run_id}",
                        "GET /swarm/model-lanes/navigation/recovery/{run_id}",
                        "GET /swarm/model-lanes/navigation/lookup",
                        "GET /swarm/model-lanes/navigation/earlier-runs"
                    ],
                    "authority": [
                        "embedded SurrealDB",
                        "kernel_event_ledger",
                        "model_lane_runs",
                        "model_lanes",
                        "model_lane_messages",
                        "model_lane_context_bundle_artifacts",
                        "model_lane_context_bundle_handoffs",
                        "model_lane_recovery_checkpoints",
                        "model_lane_recovery_events",
                        "model_lane_leases",
                        "model_lane_diagnostic_tier_statuses",
                        "model_lane_mt_runtime_statuses"
                    ]
                }),
            ),
            section(
                "workflows",
                "Lookup workflow",
                "Start with the narrowest stable id. Use `/runs/:run_id` for a run projection, \
                 `/lanes/:lane_id` for a lane and its messages/recovery rows, \
                 `/messages/:message_id` for message receipts, `/artifacts` with \
                 `artifact_ref`, `artifact_binding_id`, `artifact_manifest_ref`, \
                 `artifact_payload_ref`, `artifact_sha256`, `content_hash`, or \
                 `context_bundle_id` for ContextBundle handoff recovery, \
                 `/traces/:trace_id?span_id=` for trace \
                 drilldown, `/diagnostics/:run_id?behavior_id=&tier=&mt_id=` for HBR/MT \
                 posture, `/recovery/:run_id` for checkpoint/event/lease recovery, and \
                 `/lookup` for `model_session_id`, `session_id`, `wp_id`, `mt_id`, \
                 `task_board_id`, `Locus`, `Loom`, `FEMS`, `MemoryPack`, EventLedger, \
                 trace/span, or error-code selectors. Use \
                 returned EventLedger refs for correlation. Inspect Flight Recorder evidence \
                 separately through authorized diagnostics before trusting UI rows or provider traces.",
            ),
            section(
                "failure_modes",
                "Failure modes",
                "Navigation fails closed when the id token is empty, the row is absent, the \
                 artifact/context query omits both an artifact selector and \
                 `context_bundle_id`, multiple distinct artifact selector values are supplied, \
                 a shared artifact hash spans multiple runs without `run_id`, a MemoryPack \
                 reference or hash is stored on several runs whose pack the caller may read, a \
                 readable Loom block is named by handoffs of several runs, \
                 embedded SurrealDB is unavailable, or diagnostics detects mutable \
                  projection drift against EventLedger authority. Treat empty `event_ledger_refs` \
                  as a producing-lane defect. internal_diagnostics is WIRED through the native producer and Problems projection. Palmistry is WIRED as a local watcher: the app starts it and it keeps freeze and crash records on this computer, and \
                 Handshake imports the signed reports of freezes and crashes while its watcher is connected. None of \
                 these gaps permits inference from chat history.\n\n\
                 Foreign callers (MT-172): a navigation read whose exact five-ID scope is not the \
                 scope of the signed-in session (for example another account's record \
                 user) answers the same constant `NotFound` (`navigation target`) as a navigation \
                 target that does not exist; every other failed authority check still answers \
                 `TransactionAuthorityRequired`, never an absence. EventLedger receipts behind \
                 navigation rows are readable to a record user only when the receipt is the \
                 event_ledger_event_id link of exactly one `model_lane_authority` row the caller \
                 already reads under the same source read with the identical five-ID tuple, or, for \
                 `model_lane_crdt` receipts read for navigation or a proposal, when the receipt's own \
                 stored five-ID tuple equals the caller's (its workspace is the operation's workspace). \
                 A foreign account, the same account's other session, another access space, another \
                 workspace or another purpose sees no row. Under a navigation read such an own-tuple \
                 receipt exposes its payload hash but never its payload. A role-evidence row read back \
                 during its own creation must also lie in the creation's workspace.",
            ),
            section(
                "recovery",
                "Recovery and related pillars",
                "For operator recovery, open `model-lane-recovery` and \
                 `model-lane-diagnostics`, then use this page's routes to find the exact row \
                 and EventLedger receipt. Locus links identify the work locality, Loom refs \
                 identify workspace artifacts, FEMS/MemoryPack refs identify bounded memory \
                 capsules, ContextBundle refs identify model-to-model handoff payloads, and \
                 Palmistry refs are observation evidence only; none of these replace \
                 embedded SurrealDB/EventLedger authority.\n\n\
                 Runs that were cut off. When Handshake ends without closing its sessions, for example in a \
                 crash, their lanes stay open, and a new login cannot open those runs. \
                 `GET /swarm/model-lanes/navigation/earlier-runs` lists them for the person who started them, \
                 the newest first, with `limit` from 1 to 50 and `before` for the next page. The list is for \
                 reading only. A row marked `damaged` cannot be read: a run then still shows its lanes, but its \
                 `run_id` can be missing, and a lane shows only its id. A page can hold fewer runs than asked \
                 for, so follow `next` until it is null. While the list is not complete after a start, the \
                 answer is 503 `earlier_runs_not_listed_yet`. The list holds only runs that are proven to be cut \
                 off. The others may still be working, \
                 so `not_listed` gives only their number, and their lanes stand in the log. `crash_report` says \
                 what is known of a crash report from the login that began the run: `none` (no crash watcher was \
                 connected when the run began), `watcher_not_proven_ended` (the watcher may still run), \
                 `not_imported` (the watcher has ended, and no report from the time after the start of the run was \
                 imported) or `imported`, with the id, kind and time of the newest report when the login may read \
                 it. Such a report does not say that this crash ended the run. For an open lane `open_because` \
                 gives one of the words below, or `waiting` while the clean-up still works. For a lane that the \
                 clean-up ended, `closed` says when and why; the cause `end_not_recorded` with the stop reason \
                 `completed` and exit code 0 is no crash: the program finished, but its result was not recorded, \
                 for example because the login had ended.\n\n\
                 Handshake ends such sessions by itself. It begins about 35 seconds after a login opened the \
                 workspace and looks again every 30 seconds while a session waits, but begins no new look after 10 \
                 minutes. It stops at the logout or when the workspace closes. The next login goes on with the \
                 rest. It ends only sessions \
                 of the same person in the same workspace from an earlier login, and only when the end of the \
                 process is recorded, its program was seen dead twice, no other process of the session is open and \
                 the login may create in the workspace. A lane takes the end that its session had recorded. Without \
                 one it becomes `failed` with the code `CX-MM-013`: the process ended before the end of the \
                 session was stored. Nothing is started again, and a lane that has already ended is not changed. \
                 It does not run while Handshake is open for recovery only, because then nobody is signed in.\n\n\
                 The log target `handshake_core::session_clean_up` has a line for each lane that was ended and, at \
                 the end, one for each that stays open, with the reason: `next_sign_in`, `changed`, `time_limit` or \
                 `store_error` (a later try can end it), `owner_alive_or_unknown` (its program may still run), \
                 `open_sibling` (another process of the session has no recorded end), `no_process`, \
                 `process_row_missing`, `owner_unknown`, `no_stop`, `stop_before_start` or `stop_reason_unknown` \
                 (the end of the process is not proven), `cloud_completion` or `cloud_lane_not_ready` (a cloud \
                 lane that cannot be ended this way), `revocation_receipt` (the withdrawal of a consent owns this \
                 end), `lane_missing` or `receipt_without_lane` (the receipt fits no lane), `no_write_right` or \
                 `refused` (the database did not allow it) and `row_damaged` (a stored record cannot be read). A \
                 lane without a process of its own, for example that of a validator, stays open.",
            ),
            section(
                "run_commands",
                "Proof commands",
                "`model_lane_navigation_routes_return_every_settled_observation` and \
                 `model_lane_navigation_user_manual_registry_rows_match_runtime_routes` are \
                 designed to check the @2 response. Their lookup, error, and recovery assertions \
                 still require runtime proof. The test with the original name, \
                 `model_lane_navigation_routes_return_run_lane_message_artifact_trace_and_recovery`, \
                 holds four open points, all Flight Recorder refs. It stays red while they are open. Manual checks cannot replace \
                 those assertions. Current commands include \
                 `cargo test --target-dir ..\\Handshake_Artifacts\\handshake-cargo-target --manifest-path src/backend/handshake_core/Cargo.toml --features test-utils,surreal-test-support --test user_manual_api_tests model_lane_navigation_user_manual_entries_are_current -- --exact`; \
                 `cargo test --target-dir ..\\Handshake_Artifacts\\handshake-cargo-target --manifest-path src/backend/handshake_core/Cargo.toml --features test-utils,surreal-test-support --test user_manual_behavior_coverage_tests user_manual_names_only_surfaces_that_exist_in_compiled_product_code -- --exact`.",
            ),
        ],
        vec![
            page_link("model-lane-schema"),
            page_link("model-lane-diagnostics"),
            page_link("model-lane-recovery"),
            page_link("model-lane-validation-harness"),
        ],
        vec![
            "4.3.9.2.5".into(),
            "5.8".into(),
            "6.13".into(),
            "10.15.8".into(),
        ],
    )
}

fn page_model_lane_validation_harness() -> NewUserManualPage {
    NewUserManualPage {
        slug: "model-lane-validation-harness".into(),
        title: "Dexterity Mixed-Lane Validation Harness".into(),
        page_kind: "surface_guide",
        audience: "model_and_operator",
        spec_anchors: vec!["4.3.9.2.5".into(), "5.8".into(), "6.13".into()],
        sections: vec![
            section(
                "purpose",
                "What the validation harness proves",
                "The mixed-lane validation harness proves that Dexterity can create a \
                 mixed local/cloud/subagent ModelLaneRun using deterministic provider fakes, \
                 persist it through embedded SurrealDB and kernel_event_ledger, replay and recover it \
                 after restart, inspect it through native_swarm_lane_diagnostics, and fail \
                 closed for direct endpoints, missing consent, stale CRDT base state, missing \
                 payload authority, and FlightRecorder-only diagnostic posture. The harness is \
                 explicit that a subagent lane is created through \
                 `SwarmCoordinator::launch_operator_subagent_model_lane`: it is a \
                 SubagentManager-owned no-OS lane and never invokes ModelSessionFactory. The \
                 coordinator returns an unforgeable `OperatorSubagentManagerLane` receipt. \
                 The checked entry point for manager output is \
                 `record_operator_subagent_manager_output`, which rechecks run/lane/owner and \
                 no-OS launch authority, then atomically commits the typed ModelLaneMessage and \
                 payload binding. The store methods themselves do not check the receipt, so a \
                 receipt reference in a stored message is no proof. After a restart of the lane \
                 under the same id the old receipt works again. The store accepts `operator_decision` \
                 only from a lane of kind `human_operator` and `validator_verdict` only from a lane of \
                 kind `validator`, so it refuses both for manager output. `record_message` does not look \
                 up the reference text of such a message. The operator-chat path keeps no receipt and records no manager \
                 output, so do not report any for a lane that it created. A cancelled terminal \
                 lane rejects both rows. The \
                 harness is also the proof surface for mid-stream cancellation: coordinator-owned generation \
                 persists each newline-complete activity before polling the next chunk, so a \
                 captured prefix remains replayable; a cancelled terminal lane receipt is durable; \
                 and captures that reach the terminal gate cannot create later message, tool, \
                 artifact-binding, or Flight Recorder activity authority. A Flight Recorder event \
                 for a capture that was already durably accepted may be emitted after the terminal \
                 receipt as delayed diagnostic correlation, never as a standalone capture claim. \
                 CRDT update receipts are atomically committed with append-only embedded SurrealDB \
                 `kernel_crdt_updates` and EventLedger evidence; append-only snapshot rows retain \
                 explicit EventLedger linkage and promotion evidence. Canonical resolution locks \
                 the cited snapshot and contiguous dependency-resolved update chain, validates \
                 EventLedger identity/payload/hash parity, derives actor/site/vector state and the \
                 Yjs v1 materialization, and verifies `materialized_projection_hash`. Existing \
                 ContextBundle `replay_metadata.replay_order_key`, `dependency_update_ids`, and \
                 `schema_version` must exactly equal the canonical persisted update metadata; \
                 forged values fail closed before any handoff row is written. Each \
                 CRDT-bearing message persists a server-derived `crdt_authority_binding` across \
                 run/lane, lane/model/CRDT sessions, lane/CRDT traces, workspace/document/CRDT \
                 document, actor/kind/site, update id/sequence/bytes ref, snapshot ref, vector, \
                 materialized hash, proposal ref, and update EventLedger event; cross-run, \
                 cross-lane, cross-session, or cross-trace attribution is rejected. ContextBundle \
                 metadata accepts only `yjs_update_v1`; its `promotion_gate_ref` is exactly \
                 `promotion-gate://model-lane-message/<source_message_id>`, its \
                 `validation_runner_ref` is exactly `eventledger://<update_event_id>`, and its \
                 `promotion_receipt_ref` is null while `authority_effect = advisory_only`. \
                 Ordinary generated routing text is an advisory Proposal, not a CRDT \
                 mutation: `proposal_ref`, `crdt_update_ref`, `crdt_base_snapshot_ref`, \
                 `crdt_state_vector`, `crdt_proposal_ref`, and `crdt_stale_base_ref` remain null \
                 for all six routing policies. Non-null CRDT posture is accepted only as a \
                 complete set backed by canonical embedded SurrealDB Yjs bytes (format `yjs_update_v1`), a \
                 verified update hash, \
                 and the post-update state vector; partial, missing, hash-mismatched, stale, or \
                 replay-reordered CRDT authority fails closed. \
                 A `Proposal`-kind CRDT-bearing message additionally requires a \
                 `crdt_proposal_ref` of the exact form `crdt-proposal://<proposal_id>` resolving \
                 to an APPROVED (or promoted) `knowledge_crdt_ai_edit_proposals` row. Two \
                 SEPARATE hash spaces meet on that row and must never be equated: \
                 `applied_update_sha256` is the approved-DIFF hash \
                 (`sha256(serde_json::to_vec(applied_diff))`, pinned to `diff_sha256` by the \
                 canonical Surreal schema), while `kernel_crdt_updates.update_sha256` is the hash of the \
                 Yjs v1 BINARY update. Yjs update identity is carried SOLELY by \
                 `applied_update_id`, which together with the proposal's \
                 workspace/document/crdt_document columns pins the full `kernel_crdt_updates` \
                 record identity; the canonical Surreal schema makes that identity binding an \
                 invariant and retains `applied_update_sha256 = diff_sha256` with clarified \
                 diff-hash semantics. Admission therefore checks identity \
                 (`applied_update_id == kernel_crdt_updates.update_id`) plus internal \
                 consistency (`applied_update_sha256 == the proposal's own diff_sha256`) plus \
                 workspace/document/crdt_document/actor/actor_kind/session/correlation equality \
                 with the resolved update; the referenced row's byte integrity \
                 (`sha256(update_bytes)` parity and `Update::decode_v1`) is proven once by the \
                 CRDT resolver and is not re-derived on the proposal path. The binder \
                 (`apply_approved_ai_edit`) performs an EXISTENCE probe for the cited update row \
                 and refuses with a durable `ai_edit_applied_update_missing` receipt when none \
                 exists. Identity failure and internal-consistency failure emit DISTINCT \
                 CX-MM-006 denial reasons so they are diagnosable apart. \
                 The harness is \
                 Rust-only product validation; React, TypeScript, Tauri/WebView, npm tests, \
                 terminal scrollback, provider chat history, and chat memory are not authority.",
            ),
            section_with_json(
                "schema",
                "Behavior coverage matrix",
                "The Rust function `model_lane_behavior_coverage_matrix()` is the \
                 machine-readable coverage matrix for this WP. It is keyed by behavior_id and \
                 carries schema/event family, runtime surface id, UserManual page/tool id, \
                 EventLedger/FlightRecorder evidence path, internal_diagnostics posture, \
                 Palmistry posture, computed consistency proof, deferred reason, and follow-up \
                 ref. The consistency proof resolves the exact runtime id through a typed \
                 compile anchor or the canonical HTTP surface registry, then checks schema, \
                 page, tool, event-evidence, and diagnostic-posture authorities. A renamed or \
                 deleted claimed Rust symbol fails compilation; an unknown nonempty string \
                 fails consistency. Operator Chat and Model Access route rows are generated \
                 from the shipped route registry rather than a duplicated expected list. Private \
                 helper names retained in procedural detail are descriptive disclosure only; the \
                 consistency contract anchors their public owning type, method, event, or route \
                 boundary and does not label the private helper itself verified.",
                json!({
                    "schema_id": "hsk.user_manual_behavior_coverage@1",
                    "matrix_function": "user_manual::model_lane_behavior_coverage_matrix",
                    "verification_function": "user_manual::verify_model_lane_behavior_coverage",
                    "computed_consistency": "BehaviorCoverageRow::self_consistency_result -> Result<BehaviorConsistencyProof, Vec<BehaviorCoverageError>>",
                    "runtime_anchor_registry": "compiled internal Rust function/type anchors plus wp009_surface_registry route anchors",
                    "required_tiers": ["flight_recorder", "internal_diagnostics", "palmistry"],
                    "palmistry_policy": "WIRED as a local watcher: the app starts it and it keeps freeze and crash records on this computer, and \
                 Handshake imports the signed reports of freezes and crashes while its watcher is connected; follow_up_ref remains a stable diagnostic correlation URI",
                    "authority_inputs": [
                        "ModelLaneStore::schema_registry_rows",
                        "UserManualStore::list_pages",
                        "UserManualStore::list_tool_entries",
                        "kernel_event_ledger"
                    ]
                }),
            ),
            section(
                "inputs_outputs",
                "Inputs and outputs",
                "Inputs are deterministic local/cloud/subagent lane fixtures, ProjectionPlan \
                 and ConsentReceipt rows for cloud lanes, bounded artifact payload refs, CRDT \
                 base snapshot/state-vector refs, ProcessOwnershipLedger-equivalent lane refs, \
                 cancellation refs, recovery checkpoints, diagnostic tier rows, and MT runtime \
                 status rows. Outputs are ModelLaneRun/ModelLane/ModelLaneMessage rows, \
                 EventLedger event IDs/sequences, diagnostics projections, recovery replay \
                 status, Rust UserManual behavior coverage matrix entries, and native AccessKit author IDs \
                 visible to Argus. Message payload bindings and their ModelLaneMessage are \
                 persisted together, so a terminal-write rejection cannot leave a detached \
                 ArtifactStore payload authority row.",
            ),
            section(
                "failure_modes",
                "Mandatory fail-closed cases",
                "Negative proof must reject direct endpoint/app-src/Tauri/terminal launch \
                 authority, cloud lane launch without durable ProjectionPlan and approved \
                 ConsentReceipt, unbounded retry/backpressure posture, hidden provider \
                 payloads, missing model_lane_context_bundle_artifacts payload authority, \
                 stale CRDT base_snapshot_ref/state_vector, non-v1 encoding, missing or mismatched \
                 EventLedger identity/payload/hash, replay gaps or unresolved dependencies, wrong \
                 replay-metadata order/dependencies/schema version, \
                 actor/site/vector/materialization, mismatched `materialized_projection_hash`, \
                 cross-run/lane/session/trace binding, non-exact promotion/validation refs, or a \
                 non-null advisory promotion receipt, corrupt recovery checkpoint or \
                 replay order gaps, Argus projection count mismatch or missing author IDs, \
                 and FlightRecorder-only diagnostics that omit internal_diagnostics or \
                 Palmistry posture. Once a lane is Completed, Failed, or Cancelled, every \
                 later source/target ModelLaneMessage (including ToolRequest) must fail closed; \
                 the terminal receipt and the prefix captured before cancellation remain the \
                 only replayable authority. Production routing permits at most three durable \
                 attempts for one stage (`MAX_STAGE_ATTEMPTS`). When the third attempt also loses its \
                 lease or is interrupted, recovery marks the stage Failed; it never \
                 creates attempt four, and an AfterFailure fallback receives the canonical initial \
                 input plus typed failed-predecessor state and causal message-span linkage. A \
                 recovered routing attempt keeps the canonical lane_id and takes the \
                 `restart_generation` of its stored lane plus one, or zero without a stored lane. The ModelLane projection advances only from a \
                 durable Failed or Cancelled prior generation, and EventLedger launch/terminal \
                 idempotency keys are generation-scoped after generation zero. Never \
                 repair an advisory routing output by inventing a `crdt-*://` URI; either keep all \
                 CRDT fields null or commit a real Yjs v1 update and derived state vector first. \
                 On the `Proposal`-kind CRDT path, negative proof must also reject a fabricated \
                 `crdt_proposal_ref` that resolves to no row, an un-approved proposal, an \
                 approved proposal with no applied binding, an applied binding whose \
                 `applied_update_id` names a DIFFERENT real persisted update than the message's \
                 `crdt_update_ref`, and an internally inconsistent applied binding whose \
                 `applied_update_sha256` is not the proposal's own `diff_sha256`. Recovery is \
                 never to relax those gates: mint the proposal through \
                 `record_ai_edit_proposal` -> `decide_ai_edit_proposal` -> \
                 `apply_approved_ai_edit` against a REAL persisted Yjs update, and never bind by \
                 raw INSERT. Flight Recorder evidence for every arm is the \
                 `kernel_event_ledger` `model_lane_message` aggregate (zero appends on denial) \
                 plus the `knowledge_crdt_denial_receipts` row for a refused binding; \
                 internal_diagnostics and Palmistry posture for this surface follow the \
                 HBR-INT-009 tier record carried by the ModelLane diagnostic tier rows.",
            ),
            section(
                "run_commands",
                "Proof commands",
                "Exact MT-009 proof commands: \
                 `cargo test --target-dir ..\\Handshake_Artifacts\\handshake-cargo-target --manifest-path src/backend/handshake_core/Cargo.toml --features test-utils,surreal-test-support --test mixed_model_lane_integration_surreal_tests row7_mixed_cloud_local_run_persists_both_lanes_with_cloud_only_authority -- --exact`; \
                 `cargo test --target-dir ..\\Handshake_Artifacts\\handshake-cargo-target --manifest-path src/backend/handshake_core/Cargo.toml --features test-utils,surreal-test-support --test mixed_model_lane_integration_surreal_tests row7_local_only_run_persists_and_replays_without_cloud_authority -- --exact`; \
                 `cargo test --target-dir ..\\Handshake_Artifacts\\handshake-cargo-target --manifest-path src/backend/handshake_core/Cargo.toml --features test-utils,surreal-test-support --test mixed_model_lane_integration_surreal_tests row7_parallel_debate_disagreement_is_adjudicated_and_recorded -- --exact`; \
                 `cargo test --target-dir ..\\Handshake_Artifacts\\handshake-cargo-target --manifest-path src/backend/handshake_core/Cargo.toml --features test-utils,surreal-test-support --test routing_execution_surreal_tests initial_creation_retry_extra_event_and_restart_share_one_event_authority -- --exact`; \
                 `cargo test --target-dir ..\\Handshake_Artifacts\\handshake-cargo-target --manifest-path src/backend/handshake_core/Cargo.toml --features test-utils,surreal-test-support --test routing_execution_surreal_tests stale_cas_event_set_conflict_and_stale_fence_cannot_mutate_cancellation -- --exact`; \
                 `cargo test --target-dir ..\\Handshake_Artifacts\\handshake-cargo-target --manifest-path src/backend/handshake_core/Cargo.toml --features test-utils,surreal-test-support --test operator_chat_surreal_tests operator_chat_surreal_cancellation_failure_retry_and_cleanup_recovery -- --exact`; \
                 `cargo test --target-dir ..\\Handshake_Artifacts\\handshake-cargo-target --manifest-path src/backend/handshake_core/Cargo.toml --features test-utils,surreal-test-support --test operator_chat_surreal_tests operator_chat_surreal_terminal_commit_failure_retry_releases_session -- --exact`; \
                 `cargo test --target-dir ..\\Handshake_Artifacts\\handshake-cargo-target --manifest-path src/backend/handshake_core/Cargo.toml --features test-utils,surreal-test-support --test operator_chat_surreal_tests operator_chat_surreal_terminal_retry_after_login_revocation_is_refused -- --exact`; \
                 `cargo test --target-dir ..\\Handshake_Artifacts\\handshake-cargo-target --manifest-path src/backend/handshake_core/Cargo.toml --features test-utils,surreal-test-support --test operator_chat_surreal_tests operator_chat_surreal_route_local_cloud_cli_subagent_end_to_end -- --exact`; \
                 `cargo test --target-dir ..\\Handshake_Artifacts\\handshake-cargo-target --manifest-path src/backend/handshake_core/Cargo.toml --features test-utils --test user_manual_behavior_coverage_tests external_compat_engine_import_lane_is_documented_and_toc_reachable -- --exact`; \
                 `cargo test --target-dir ..\\Handshake_Artifacts\\handshake-cargo-target --manifest-path src/backend/handshake_core/Cargo.toml --features test-utils --test user_manual_behavior_coverage_tests swarm_budget_rejection_and_recovery_is_documented_and_toc_reachable -- --exact`; \
                 Routing-policy, gate-evidence and promotion-authority proof commands (AC9). A canonical gate \
                 decision, its review receipt, artifact and validation are read back unchanged after the store is \
                 closed and reopened: \
                 `cargo test --target-dir ..\\Handshake_Artifacts\\handshake-cargo-target --manifest-path src/backend/handshake_core/Cargo.toml --features test-utils,surreal-test-support --lib swarm_orchestration::tests::ac9_lifecycle_surreal_tests::ac9_canonical_gate_evidence_survives_actual_store_reopen -- --exact`; \
                 an unknown gate event ID and one from another run do not resolve: \
                 `cargo test --target-dir ..\\Handshake_Artifacts\\handshake-cargo-target --manifest-path src/backend/handshake_core/Cargo.toml --features test-utils,surreal-test-support --lib swarm_orchestration::tests::ac9_lifecycle_surreal_tests::ac9_canonical_gate_resolver_rejects_unresolved_and_cross_run_event_ids -- --exact`; \
                 a promotion with an unresolved receipt is recorded as `denied` and creates no approval: \
                 `cargo test --target-dir ..\\Handshake_Artifacts\\handshake-cargo-target --manifest-path src/backend/handshake_core/Cargo.toml --features test-utils,surreal-test-support --lib swarm_orchestration::tests::ac9_lifecycle_surreal_tests::ac9_production_promotion_rejects_unresolved_receipt_without_authority_mutation -- --exact`; \
                 with that unresolved receipt, an unknown gate, a gate or operator review from another run, and a \
                 missing operator reference are also refused (combined denials, so not proof that the gate alone \
                 causes them): \
                 `cargo test --target-dir ..\\Handshake_Artifacts\\handshake-cargo-target --manifest-path src/backend/handshake_core/Cargo.toml --features test-utils,surreal-test-support --lib swarm_orchestration::tests::ac9_policy_surreal_tests::ac9_production_rejects_unresolved_receipt_with_forged_or_cross_run_authority -- --exact`; \
                 the memory capsule record and the initial input are re-read from the store, a wrong capability \
                 snapshot is refused, and an in-process participant without an OS PID gets matching START and \
                 STOP rows (no model is dispatched): \
                 `cargo test --target-dir ..\\Handshake_Artifacts\\handshake-cargo-target --manifest-path src/backend/handshake_core/Cargo.toml --features test-utils,surreal-test-support --lib swarm_orchestration::tests::ac9_policy_surreal_tests::ac9_local_input_producers_reread_memory_and_stop_the_pidless_lifecycle -- --exact`; \
                 all six policy graphs refuse reordered, relabelled, duplicated, missing or ungated stages \
                 (in-memory validation): \
                 `cargo test --target-dir ..\\Handshake_Artifacts\\handshake-cargo-target --manifest-path src/backend/handshake_core/Cargo.toml --features test-utils,surreal-test-support --lib swarm_orchestration::tests::ac9_policy_surreal_tests::ac9_six_policy_graphs_reject_reordering_relabelling_and_removed_gates -- --exact`; \
                 the public API refuses reversed stages for every policy: \
                 `cargo test --target-dir ..\\Handshake_Artifacts\\handshake-cargo-target --manifest-path src/backend/handshake_core/Cargo.toml --features test-utils --test mixed_model_lane_integration_pg_tests ac9_rejects_policy_labelled_arbitrary_dags_and_exposes_only_production_wrapper -- --exact`; \
                 Proposal-anchored CRDT admission (MT-018) proof commands: \
                 `cargo test --target-dir ..\\Handshake_Artifacts\\handshake-cargo-target --manifest-path src/backend/handshake_core/Cargo.toml --features test-utils,surreal-test-support --test mixed_model_lane_integration_surreal_tests mt018_ -- --test-threads=1`; \
                 `cargo test --target-dir ..\\Handshake_Artifacts\\handshake-cargo-target --manifest-path src/backend/handshake_core/Cargo.toml --features test-utils,surreal-test-support --test knowledge_crdt_proposal_surreal_tests -- --test-threads=1`; \
                 `cargo test --target-dir ..\\Handshake_Artifacts\\handshake-cargo-target --manifest-path src/backend/handshake_core/Cargo.toml --features test-utils --test knowledge_crdt_proposal_tests -- --test-threads=1`; \
                 The native Argus command below consumes a backend-generated typed \
                 projection/provenance artifact and requires the producer's \
                 `HANDSHAKE_MT009_DIAGNOSTICS_PROOF_NONCE` in the same shell. No backend test in \
                 the current tree writes that artifact, so the command fails at its missing input \
                 until a producer exists; never hand-write the artifact: \
                 `cargo test --target-dir ..\\Handshake_Artifacts\\handshake-cargo-target --manifest-path src/frontend/handshake_native_composition_tests/Cargo.toml --test test_swarm_lane_diagnostics_argus mixed_model_lane_run_is_inspectable_through_argus -- --exact`; \
                 `cargo test --target-dir ..\\Handshake_Artifacts\\handshake-cargo-target --manifest-path src/backend/handshake_core/Cargo.toml --features test-utils --test user_manual_behavior_coverage_tests user_manual_names_only_surfaces_that_exist_in_compiled_product_code -- --exact`; \
                 `cargo test --target-dir ..\\Handshake_Artifacts\\handshake-cargo-target --manifest-path src/backend/handshake_core/Cargo.toml --features test-utils --test user_manual_behavior_coverage_tests mixed_model_lane_behaviors_have_manual_coverage -- --exact`.",
            ),
            section(
                "recovery",
                "Recovery steps",
                "When a mixed run fails validation, first replay `ModelLaneStore::replay_run` \
                 and compare backend lane/message counts to native diagnostics rows. Then \
                 inspect `ModelLaneStore::recover_run_after_restart` for checkpoint high-water \
                 mark, recovery events, active/reclaimable leases, and MT runtime status. A refused cloud \
                  launch is in `cloud_consent_denials` of that result when its denial was stored before the \
                  checkpoint read the denials of the run, a later one only in `model_lane_cloud_event_ledger`. For a routing-stage crash, check the \
                  durable lane `restart_generation`, which can be lower than `claim.attempt` minus one, verify the prior generation is terminal, \
                  and inspect generation-scoped `model-lane:<run>:<lane>:restart:<generation>` \
                  and `model-lane-terminal:<lane>:restart:<generation>` EventLedger keys. For \
                  CRDT failures, lock and replay the cited append-only \
                  snapshot plus contiguous dependency-resolved updates, then compare the durable \
                  authority binding, derived vector, materialized projection hash, and EventLedger \
                  identity/payload/hash evidence before promotion. internal_diagnostics is WIRED through the native producer and Problems projection. Palmistry is WIRED as a local watcher: the app starts it and it keeps freeze and crash records on this computer, and \
                 Handshake imports the signed reports of freezes and crashes while its watcher is connected.",
            ),
        ],
        anchors: vec![
            page_link("model-lane-launch-adapters"),
            page_link("model-lane-cloud-projection-consent"),
            page_link("model-lane-recovery"),
            page_link("model-lane-diagnostics"),
            NewManualAnchor {
                anchor_kind: "test",
                anchor_value: "worktree_model_lane_live_surreal_tests".into(),
                http_method: "",
            },
            NewManualAnchor {
                anchor_kind: "primitive",
                anchor_value: "hsk.user_manual_behavior_coverage@1".into(),
                http_method: "",
            },
        ],
    }
}

fn page_missing_storage_behavior() -> NewUserManualPage {
    NewUserManualPage {
        slug: "missing-storage-behavior".into(),
        title: "Missing embedded SurrealDB Behavior".into(),
        page_kind: "failure_recovery",
        audience: "model_and_operator",
        spec_anchors: vec!["2.3.13.11".into()],
        sections: vec![
            section(
                "failure_modes",
                "What happens without the database",
                "embedded SurrealDB is the only authority store — there is no alternate database, \
                 in-memory authority, or mock fallback anywhere in the product. Behavior when it is unavailable:\n\n\
                 - **Product runtime**: knowledge routes FAIL CLOSED with 500 \
                 `internal_error`/`storage_error` envelopes; no fail-open path serves data when \
                 the store errors.\n\
                 - **Startup**: the server opens its embedded store under `HANDSHAKE_DATA_DIR` \
                 before serving and closes it through the bounded storage shutdown barrier.\n\
                 - **Tests**: `IsolatedSurrealTestStore` allocates an exact private store plus \
                 namespace/database and proves cleanup. An unavailable store fails hard; a green \
                 run cannot come from a mock or skipped proof.",
            ),
            section(
                "recovery",
                "Recovery",
                "1. Probe: `curl http://127.0.0.1:37501/health` and inspect the embedded-storage diagnostic.\n\
                 2. Restart the backend so startup reopens the configured embedded store.\n\
                 3. If the data dir is corrupt, the storage diagnostics name the failure; the \
                 EventLedger and all manual/knowledge rows live IN embedded SurrealDB, so never delete \
                 `Handshake_Artifacts/embedded_store` to 'fix' a startup error without a backup.\n\
                 4. Re-run the smallest scoped test that exercises your surface to confirm \
                 recovery.",
            ),
        ],
        anchors: vec![
            page_link("startup-and-run-commands"),
            page_link("state-recovery-guide"),
        ],
    }
}

fn page_microvm_sandbox() -> NewUserManualPage {
    NewUserManualPage {
        slug: "microvm-sandbox-kvm".into(),
        title: "Built-in MicroVM Sandbox (KVM / cloud-hypervisor)".into(),
        page_kind: "workflow",
        audience: "model_and_operator",
        spec_anchors: vec!["10.15.8".into()],
        sections: vec![
            section(
                "purpose",
                "Why this page exists",
                "Handshake can run a model inside a hardware-isolated microVM instead of beside \
                 your files. The VM gets its own kernel, its own memory, and only what you put \
                 in its image; it cannot read the host filesystem. A worktree lane copies only \
                 its canonical worktree into the guest as the read-only `/worktree` bind. This \
                 is the isolation wall for running untrusted or experimental model work, and it \
                 is what makes it safe to hand a model a scoped folder and let it act.\n\n\
                 IMPORTANT TERMINOLOGY: Handshake does not, and cannot, 'contain a /dev/kvm'. \
                 `/dev/kvm` is a Linux kernel device node exposed by the kvm module. What \
                 Handshake does is BUNDLE AND DRIVE a virtual machine monitor that talks to it. \
                 The VMM is cloud-hypervisor, which is written in Rust and open source.",
            ),
            section(
                "schema",
                "What the pieces are",
                "- VMM: `cloud-hypervisor` (Rust). Boots the guest and owns its lifecycle. \
                 `ch-remote` drives pause/snapshot/restore against a running VM's API socket.\n\
                 - Hardware interface: `/dev/kvm` on Linux (including WSL2 with \
                 `nestedVirtualization=true`). The invoking account must be able to read and \
                 write that device, normally by membership of the `kvm` group. Root is NOT \
                 required.\n\
                 - Guest kernel: an uncompressed `vmlinux` image.\n\
                 - Guest image: an initramfs (cpio) holding busybox, the inference binary, model \
                 weights, and declared bind contents. Everything the model may touch is copied \
                 into this file, which is precisely why the isolation holds.\n\
                 - Guest binary: the inference executable MUST be statically linked. A busybox \
                 initramfs has no libc, so a dynamically linked binary cannot start.\n\
                 - Worktree authority: `WorktreeVmRegistry` durably maps the five-part resource \
                 scope (`owner_account_id`, `actor_principal_id`, `authenticated_session_id`, \
                 `access_space_id`, and `workspace_id`) plus `worktree_id` to the adapter handle, \
                 snapshot, lifecycle state, and generation in embedded SurrealDB. Reads and mutations \
                 re-check the same scope. One exception: after a new login the same person, in \
                 the same access space and workspace, may start a new VM for the worktree or \
                 restore their own snapshot, but only once the end of the earlier VM is proven. \
                 Without that proof the request is refused.\n\
                 - Launch path: `ModelLaneStore -> SwarmCoordinator -> \
                 ProductionModelSessionFactory -> WorktreeVmRegistry -> \
                 CloudHypervisorAdapter -> hsk-warm-agent -> llama-server`. The worktree never \
                 bypasses this chain in the production proof.\n\
                 - Guest channel: the resident warm agent multiplexes the JSONL model protocol \
                 with the adapter's bounded `HSK-EXEC` channel, so the same live VM can prove its \
                 worktree identity and then stream model tokens.",
            ),
            section(
                "workflows",
                "Running a model inside the VM",
                "1. Confirm the hardware path: `/dev/kvm` exists and the WSL account can read and \
                 write it. Adapter startup and every VM start ask again only in the measured cold-boot \
                 case where all static resources are ready but `/dev/kvm` cannot be used yet, for at \
                 most the larger of the command timeout and the probe timeout (60 seconds by \
                 default); a missing static resource is refused at once.\n\
                 2. Configure the VMM, kernel, work root, memory, CPU, command timeout, and probe \
                 timeout through `HANDSHAKE_CH_*`. The larger of the two timeouts also limits each wait \
                 for a VM to start or restore and each build of a guest image. The default paths lie \
                 below one sandbox root: the absolute WSL path in `HANDSHAKE_SANDBOX_ROOT`, otherwise \
                 `handshake-sandbox` in the home directory of the WSL user. If that folder holds no \
                 `bin/cloud-hypervisor` and `HANDSHAKE_CH_BIN` is not set, the adapter is refused; the \
                 message names `HANDSHAKE_SANDBOX_ROOT` and any `/home/*/handshake-sandbox` of another \
                 user, which is never used unless you set it. Single paths win over the root: \
                 `HANDSHAKE_CH_BIN` (absolute), `HANDSHAKE_CH_REMOTE_BIN`, `HANDSHAKE_CH_KERNEL`, \
                 `HANDSHAKE_CH_INITRAMFS`, `HANDSHAKE_CH_BUSYBOX`, `HANDSHAKE_CH_WORK_DIR` and, for \
                 a different WSL distribution, `HANDSHAKE_CH_DISTRO`.\n\
                 3. Build and validate the static guest package with `hsk-warm-agent-package`. \
                 `HANDSHAKE_CH_WARM_AGENT_HOST_PATH` must point at its manifest-matched agent and \
                 `HANDSHAKE_SANDBOX_LLAMA_CLI_HOST_PATH` at its sibling static `llama-server`.\n\
                 4. Opening a workspace probes every sandbox once; a probe that ran into its time \
                 limit is repeated once. `ProbedSandboxes::into_process_registry` builds the registry \
                 from that result, `ProcessReclaimRuntime` receives it, and \
                 `routes_with_process_reclaim_runtime` passes \
                 `process_runtime.sandbox_registry()` to the production launch factory. For a \
                 programmatic VM lane, create a scoped `ModelLaneStore`, use \
                 `build_production_swarm_coordinator_with_sandbox_registry`, and attach the \
                 `DexterityLaunchContract` to a local LlamaCpp `SpawnRequest` with \
                 `IsolationTier::Tier3Microvm`, `with_warm_vm_execution()`, `worktree_id`, the \
                 canonical working directory, GGUF path, and GGUF SHA-256. Missing worktree, \
                 package, scope, hash, selector, or adapter fails closed before a lane is exposed \
                 as READY.\n\
                 5. Expected outputs are a READY coordinator session, a scoped durable running \
                 VM binding, real token frames from the guest model, then a terminal binding and \
                 ProcessOwnershipLedger START/STOP after cancel or teardown.\n\
                 6. From the product worktree root, set a per-owner external \
                 `CARGO_TARGET_DIR`, then run \
                 `cargo test --manifest-path src/backend/handshake_core/Cargo.toml -j 4 \
                 --test worktree_model_lane_live_surreal_tests \
                 mt023_real_worktree_model_lane_runs_inside_microvm -- --ignored --exact \
                 --nocapture --test-threads=1`. Store selection has two mutually exclusive modes. \
                 The proof uses the test-store mode: set `HANDSHAKE_SURREAL_TEST_STORE_ROOT` to an \
                 external test-store root and `IsolatedSurrealTestStore` allocates a private store \
                 with a generated namespace and database beneath it. The running application uses \
                 the product mode: it opens the store under `HANDSHAKE_DATA_DIR`. The proof never \
                 opens the `HANDSHAKE_DATA_DIR` store, and the application never opens a test \
                 store. The proof also requires `HANDSHAKE_MT023_LIVE=1`, the worktree root in \
                 `HANDSHAKE_MT023_WORKTREE_ROOT`, the GGUF in `HANDSHAKE_SBX_GGUF` with its hash in \
                 `HANDSHAKE_SBX_GGUF_SHA256`, the static package paths from step 3, and the Cloud \
                 Hypervisor resource/time budgets.",
            ),
            section_with_json(
                "workflows",
                "Proven runtime evidence",
                "This page documents behaviour that was observed, not intended. A 68M-parameter \
                 GGUF model was loaded INSIDE the guest and generated real tokens, while the \
                 lane then generated real tokens. The guest independently hashed \
                 `/worktree/AGENTS.md` and read `/worktree/.git`; both matched the canonical host \
                 worktree while unrelated host filesystem content remained absent.",
                json!({
                    "vmm": "cloud-hypervisor v52.0",
                    "guest_kernel": "vmlinux-6.1.102",
                    "guest_cpus": 4,
                    "guest_memory_mib": 3072,
                    "host_filesystem_visible_to_guest": false,
                    "model_params": "68.03 M",
                    "model_buffer": "48.10 MiB CPU_Mapped",
                    "decoded_tokens": 24,
                    "speed_tokens_per_second": 287.74,
                    "exit": "rc=0 then ACPI S5 power down",
                    "production_chain": [
                        "ModelLaneStore",
                        "SwarmCoordinator",
                        "ProductionModelSessionFactory",
                        "WorktreeVmRegistry",
                        "CloudHypervisorAdapter"
                    ],
                    "worktree_identity_verified_in_guest": true,
                    "durable_scope_verified": [
                        "owner_account_id",
                        "actor_principal_id",
                        "authenticated_session_id",
                        "access_space_id",
                        "workspace_id"
                    ],
                    "worktree_id_bound_separately": true,
                    "cross_account_control_denied": true,
                    "real_guest_tokens_generated": true,
                    "fresh_adapter_can_inspect_and_reclaim_durable_vm": true,
                    "cancel_left_no_live_vm_or_persistent_root": true
                }),
            ),
            section(
                "failure_modes",
                "Failure modes and what they actually mean",
                "- `/dev/kvm` missing: the host is not exposing hardware virtualization. Under \
                 WSL2 set `nestedVirtualization=true` in `.wslconfig` AND restart the utility VM \
                 (`wsl --shutdown`) - the setting does not apply to an already-running VM. A \
                 check taken before that restart reports absence and is STALE, not permanent.\n\
                 - `/dev/kvm` present but permission denied: the account is not in the `kvm` \
                 group.\n\
                 - VMM not found: `command -v cloud-hypervisor` is the WRONG probe. The adapter \
                 resolves ABSOLUTE paths, so a binary installed outside `PATH` is fully usable \
                 and a PATH probe will wrongly report it missing. Check the configured path.\n\
                 - Guest binary fails to start with no output: it is probably dynamically \
                 linked. Rebuild statically.\n\
                 - Static link fails with 'attempted static link of dynamic object libgomp.so': \
                 OpenMP is dynamic-only on that host. Build with OpenMP disabled.\n\
                 - Guest boots but the model is absent: the weights or validated warm package were \
                 not copied INTO the image. The guest cannot reach arbitrary host paths - that is \
                 the isolation working.\n\
                 - Canonical host bind begins `\\\\?\\D:\\...`: this is the normal \
                 `std::fs::canonicalize` form on Windows. The adapter translates canonical drive \
                 paths to `/mnt/<drive>/...`; relative and UNC paths still fail closed.\n\
                 - Warm JSON decode reports leading NUL evidence: Cloud Hypervisor's serial \
                 boundary may prefix a newly connected line with `0x00`. The guest strips only \
                 leading NUL padding; interior/trailing NULs still fail protocol decoding.\n\
                 - Durable binding survives but the warm transport was owned by the old adapter: \
                 a fresh Cloud Hypervisor adapter can inspect and reclaim the exact durable VM, \
                 but cannot resume the lost in-memory token transport. Call \
                 `WorktreeVmRegistry::teardown_worktree_vm`, verify the binding becomes terminal, \
                 then relaunch or restore rather than treating a embedded SurrealDB row as a live channel.\n\
                 - A virtual machine that an older Handshake build started may still run without an owner marker. \
                 When Handshake cleans up leftovers it does not end a running machine that it cannot identify; \
                 the log names its folder with `running VM without a known owner left alone`. A machine whose \
                 process entry names that folder still ends when that entry is reclaimed. A restored machine of \
                 such a build does not, because its entry names another folder than the `restore-*` folder it runs \
                 in. While such a machine runs in a folder that does not hold both `.hsk-owner-pid` and \
                 `.hsk-owner-token`, status and reclaim of a restored machine whose own folder is gone stop \
                 with exit 45, and the message names the process and the folder. End that machine, or the \
                 Handshake that started it, and repeat the reclaim. A leftover folder without a running machine \
                 does not block. A machine in an `exec-*` folder \
                 without a marker must be ended by hand as well. The general clean-up only writes the log line above \
                 for it. The clean-up of a one-time command after a restart has two refusals. `left orphan VM \
                 roots: ...` names folders that no living Handshake owns and that could not be removed: repeat the \
                 clean-up. `a VM that nobody is known to own runs or may still run on ...` names `exec-*` \
                 folders of a machine without a known owner, or of an older Handshake that may still run. One \
                 such machine blocks the clean-up of every one-time command until you end it, or the Handshake \
                 that started it, and repeat the clean-up.\n\
                 - The async production registry omits `cloud_hypervisor`: its real availability \
                 probe failed, so startup skipped an unavailable Tier-3 adapter. Check the \
                 configured binary, kernel, initramfs, work root, `/dev/kvm`, and probe timeout; \
                 the exact live registry proof sets `HANDSHAKE_CH_REQUIRE=1` so omission fails.\n\
                 - Public `/operator-chat/launch` receives the full shipped registry but does not \
                 yet expose `Tier3Microvm` / `WarmVm` selection. A local request through that \
                 public contract remains an ordinary local lane; use the governed programmatic \
                 SpawnRequest path above until the public selector is shipped.",
            ),
            section(
                "failure_modes",
                "HBR-INT-009 diagnostic posture",
                "- Tier 1 durable lane and lifecycle evidence: WIRED. The runtime proof replays the \
                 scoped ModelLane row, reconstructs the durable WorktreeVmRegistry binding through \
                 a fresh registry component, and reads the matching ProcessOwnershipLedger \
                 START/STOP after operator cancellation.\n\
                 - Tier 2 internal_diagnostics: DEFERRED-with-reason. The tier IS present in this \
                 worktree (`handshake_native::internal_diagnostics`); what is deferred is this \
                 path's use of it - no VM lifecycle event is emitted into the native producer \
                 while WP-KERNEL-012 is unshipped.\n\
                 - Tier 3 Palmistry: DEFERRED-with-reason. The external watcher IS present \
                 (`sandbox::palmistry_watcher`); what is deferred is registering the VM as a \
                 tracked child while WP-KERNEL-012 is unshipped, so an abandoned guest is not yet \
                 observable through that tier if Handshake freezes.",
            ),
            section(
                "recovery",
                "Current status - read this before trusting the surface",
                "PROVEN: a real worktree-scoped model lane now runs through ModelLaneStore -> \
                 SwarmCoordinator -> WorktreeVmRegistry -> CloudHypervisorAdapter, loads a real \
                 GGUF inside KVM, verifies the intended `/worktree` inside the guest, generates \
                 real tokens, persists scoped VM authority in embedded SurrealDB, denies cross-account \
                 control, and cancels without a live VM or persistent scratch root.\n\n\
                 SHIPPED REGISTRATION: opening a workspace performs the real adapter probes, and \
                 `ProbedSandboxes::into_process_registry` includes `CloudHypervisorAdapter` when \
                 available; the \
                 application-owned `ProcessReclaimRuntime` shares that exact registry with \
                 operator-chat launch and reclaim. This composition is runtime-proven.\n\n\
                 BOUNDARY: registry availability is not a request selector. The public \
                 `/operator-chat/launch` request currently has no Tier3/WarmVm field, so the \
                 proven VM lane is reached through the governed programmatic SpawnRequest path.\n\n\
                 RECOVERY: after full host-process loss, reconstruct the scoped \
                 `WorktreeVmRegistry` from embedded SurrealDB and call \
                 `WorktreeVmRegistry::teardown_worktree_vm`. A fresh adapter verifies the exact \
                 executable and VM root, reclaims that durable handle, removes its root, and marks \
                 the binding terminal. If continued inference is required, relaunch or restore to \
                 establish a new warm transport; never treat a durable row alone as a live token \
                 channel.",
            ),
        ],
        anchors: vec![
            page_link("model-lane-launch-adapters"),
            page_link("model-lane-diagnostics"),
            page_link("permissions-and-safety"),
        ],
    }
}


fn page_legacy_bridge() -> NewUserManualPage {
    let plan = naming_migration_plan();
    NewUserManualPage {
        slug: "legacy-model-manual-bridge".into(),
        title: "Legacy ModelManual Bridge".into(),
        page_kind: "legacy_bridge",
        audience: "model_and_operator",
        spec_anchors: vec!["10.15.8".into()],
        sections: vec![
            section(
                "purpose",
                "The bridge law",
                "UserManual is the canonical term (operator decision; spec 10.15.8). Legacy \
                 `ModelManual` / `model_manual` paths remain ONLY while they map \
                 deterministically onto UserManual authority and emit a compatibility receipt \
                 when used. The mapping is queryable: `GET /usermanual/legacy/aliases`; the \
                 bridge route `GET /usermanual/legacy/model-manual` answers legacy callers with \
                 the canonical payload AND a `KNOWLEDGE_USER_MANUAL_ENTRY_RECORDED` \
                 compatibility receipt.",
            ),
            section_with_json(
                "navigation",
                "Migration plan",
                "The full machine-readable plan: `GET /usermanual/migration-plan`. Summary of \
                 phases:\n\n\
                 - **P1 (this WP)**: canonical `user_manual` module + embedded SurrealDB authority + \
                 aliases + receipts (DONE by MT-193..MT-208).\n\
                 - **P2 (frontend lane)**: rename Tauri commands \
                 (`model_manual_get` -> canonical `/usermanual` routes), app help surface.\n\
                 - **P3 (later WP)**: retire the static legacy module files.",
                json!({
                    "rows": plan.rows
                        .iter()
                        .map(|r| json!({
                            "row_id": r.row_id,
                            "legacy_id": r.legacy_id,
                            "canonical_ref": r.canonical_ref,
                            "phase": r.phase.as_str(),
                            "shim_state": r.shim_state.as_str(),
                        }))
                        .collect::<Vec<_>>()
                }),
            ),
        ],
        anchors: vec![
            route_anchor("GET", "/usermanual/legacy/model-manual"),
            route_anchor("GET", "/usermanual/legacy/aliases"),
            route_anchor("GET", "/usermanual/migration-plan"),
            spec_anchor("10.15.8"),
        ],
    }
}

// ---------------------------------------------------------------------------
// MT-199 quickstart pages.
// ---------------------------------------------------------------------------

pub const QUICKSTART_AREAS: &[&str] = &[
    "index",
    "editor",
    "loom",
    "retrieval",
    "validation",
    "state-recovery",
    "posekit",
];

fn quickstart(
    area: &str,
    title: &str,
    steps_md: &str,
    anchors: Vec<NewManualAnchor>,
) -> NewUserManualPage {
    NewUserManualPage {
        slug: format!("quickstart-{area}"),
        title: title.into(),
        page_kind: "quickstart",
        audience: "model",
        spec_anchors: vec!["10.15.8".into()],
        sections: vec![
            section(
                "startup",
                "Prerequisites",
                "Backend running on `127.0.0.1:37501` ([[startup-and-run-commands]]); knowledge \
                 surfaces need identity headers ([[backend-navigation-and-identity]]).",
            ),
            section("workflows", "Steps", steps_md),
        ],
        anchors,
    }
}

fn quickstart_pages() -> Vec<NewUserManualPage> {
    vec![
        quickstart(
            "index",
            "Quickstart — Index A Project",
            "1. `GET /knowledge/ingestion/roots` — see configured roots.\n\
             2. `POST /knowledge/ingestion/runs` — index; watch for \
             `KNOWLEDGE_INDEX_RUN_COMPLETED`.\n\
             3. `GET /knowledge/code/symbols?workspace_id=<ws>&name=<symbol>` — find symbols.\n\
             4. `GET /knowledge/code/symbols/:entity_id/references` — navigate the graph.\n\
             5. `GET /knowledge/ingestion/repairs` — confirm the queue is empty (or work it).",
            vec![
                page_link("knowledge-index-surface"),
                page_link("startup-and-run-commands"),
                page_link("backend-navigation-and-identity"),
            ],
        ),
        quickstart(
            "editor",
            "Quickstart — Rich Document Editing",
            "1. `POST /workspaces` {name} — get a workspace id.\n\
             2. `POST /knowledge/documents` {workspace_id, title, content_json} — doc_version 1.\n\
             3. `PUT /knowledge/documents/:document_id/save` {expected_version: 1, content_json} — \
             version 2; a 409 means reload + merge.\n\
             4. `GET /knowledge/documents/:document_id/history?limit=10&offset=0` — revisions.\n\
             5. `GET /knowledge/documents/:document_id/projection?format=html` — the primary export \
             projection.",
            vec![
                page_link("rich-documents-surface"),
                page_link("permissions-and-safety"),
                page_link("startup-and-run-commands"),
            ],
        ),
        quickstart(
            "loom",
            "Quickstart — Notes/Loom Navigation",
            "1. `POST /workspaces` {name} — workspace.\n\
             2. `POST /workspaces/:workspace_id/loom/blocks` — create two blocks.\n\
             3. `POST /workspaces/:workspace_id/loom/edges` — link them.\n\
             4. `GET /workspaces/:workspace_id/loom/blocks/:block_id/backlinks` — backlinks with context.\n\
             5. `GET /workspaces/:workspace_id/loom/graph/local?...` — the local graph.\n\
             6. `GET /workspaces/:workspace_id/loom/graph-search?q=<term>` — search with \
             `hsk.loom_retrieval_bias@1` reasons on Loom block hits.\n\
             7. `GET /workspaces/:workspace_id/loom/blocks/:block_id/knowledge` — the authority bridge row \
             (entity + receipt).",
            vec![
                page_link("notes-loom-surface"),
                page_link("startup-and-run-commands"),
            ],
        ),
        quickstart(
            "retrieval",
            "Quickstart — Retrieval And Context Bundles",
            "1. `GET /knowledge/retrieval/catalog` — modes and scopes.\n\
             2. Load a bundle: `GET /knowledge/retrieval/bundles/:bundle_id` (items carry \
             citations + decisions).\n\
             3. `GET .../staleness` — verify before consuming.\n\
             4. `POST .../repair` — recompile when stale.\n\
             5. `GET .../export` — the AI-ready evidence manifest.",
            vec![
                page_link("retrieval-and-context-bundles-surface"),
                page_link("backend-navigation-and-identity"),
            ],
        ),
        quickstart(
            "validation",
            "Quickstart — Validation",
            "1. For a migrated target named in the legacy-to-Surreal validation matrix, run its \
             SCOPED test target on real embedded SurrealDB ([[startup-and-run-commands]]). Before \
             running any other `<surface>_tests` target, inspect that target's current backend; \
             unmigrated legacy targets can still contain legacy server database setup or skip behavior.\n\
             2. For a migrated embedded target, SurrealDB availability failure is NOT a pass — \
             repair the configured store path.\n\
             3. Check negative fixtures stay red-on-defect (stale, missing, denied, conflict \
             paths).\n\
             4. `GET /usermanual/freshness` — manual-vs-product drift must be `current`.\n\
             5. Cite test names + counts + receipt ids in evidence; runtime proof only \
             (DEC-007: status text proves nothing).",
            vec![
                page_link("startup-and-run-commands"),
                route_anchor("GET", "/usermanual/freshness"),
            ],
        ),
        quickstart(
            "state-recovery",
            "Quickstart — State Recovery",
            "1. `GET /usermanual/pages/state-recovery-guide` — the full guide.\n\
             2. `curl http://127.0.0.1:37501/health` — is the product up?\n\
             3. Re-read your MT contract; replay your EventLedger receipts.\n\
             4. Work the repair queues ([[repair-queues-and-staleness]]).\n\
             5. Re-run the smallest scoped test for your surface.",
            vec![
                page_link("state-recovery-guide"),
                page_link("repair-queues-and-staleness"),
            ],
        ),
        quickstart(
            "posekit",
            "Quickstart — PoseKit",
            "In the native app, signed in and with a workspace open:\n\n\
             1. Open WINDOW > ATELIER > CastKit (`menu-window`, `module-atelier`, `module-ckc`) and choose \
             the PoseKit tab (`atelier-tab-posekit`).\n\
             2. Type a source ref into Source image (`atelier-pose-source-ref`). It must not be empty, \
             contain spaces or be a file path. Only `atelier://media/<uuid>` of a stored image loads the image into \
             the left view (`atelier-pose-3d-viewport`); with any other ref that view stays empty and the \
             export still works.\n\
             3. Leave Rig id (`atelier-pose-rig-id`) empty unless you have the id of a stored rig. No \
             screen and no route creates a rig at present.\n\
             4. Turn the pose with `atelier-pose-yaw-minus` and `atelier-pose-yaw-plus`; \
             `atelier-pose-reset` resets the view and also clears the marker edits, the framing and the last export. Keep at least one of `atelier-pose-face-toggle`, \
             `atelier-pose-body-toggle` and `atelier-pose-hands-toggle` on.\n\
             5. Press Export OpenPose (`atelier-pose-export-openpose`). `atelier-pose-export-status` says \
             whether it worked; `atelier-pose-export-ref` then shows the refs of the 768x768 PNG, the \
             OpenPose JSON and the receipt, and the right view (`atelier-pose-openpose-viewport`) shows the \
             exported keypoints.\n\n\
             Without a rig the PNG is stored, but it cannot be loaded back: its byte route answers 404 and \
             the right view keeps the keypoints.\n\n\
             The same over the API, with the headers of a signed-in session:\n\n\
             1. `POST /atelier/posekit/openpose-export` with `source_ref`, `yaw_deg` (-180 to 180), \
             `pitch_deg` (-45 to 45), `zoom` (0.4 to 2.2), `include_face`, `include_body` and \
             `include_hands`; `rig_id`, `marker_edits` and `framing` are optional. Leave out \
             `x-hsk-actor-id` or send the principal id of the session; any other value answers 400. The \
             export is stored under that principal, also when a model clicks the button on the screen: \
             only the Argus receipt names the agent.\n\
             2. Read `openpose_json`, `openpose_png_artifact`, `openpose_json_artifact` and `receipt_ref` \
             from the answer.\n\
             3. `GET /atelier/posekit/openpose-png/bytes?artifact_ref=<ref>` returns the PNG of an export \
             that named a stored rig.",
            vec![
                page_link("startup-and-run-commands"),
                page_link("atelier-storage-authority"),
                route_anchor("POST", "/atelier/posekit/openpose-export"),
                route_anchor("GET", "/atelier/posekit/openpose-png/bytes"),
            ],
        ),
    ]
}

// ---------------------------------------------------------------------------
// MT-197 tool + feature entries.
// ---------------------------------------------------------------------------

fn group_common_errors(group: SurfaceGroup) -> Vec<String> {
    match group {
        SurfaceGroup::KnowledgeIngestion => vec![
            "403 HSK-403-PROTECTED-RESOURCE (no account session or no grant; decided before identity-header and field validation)".into(),
            "400 / 415 / 422 plain text (query or body cannot be parsed; may be answered before the 403)".into(),
            "400 bad_request (missing identity headers / malformed params)".into(),
            "404 not_found (unknown root/source/repair id)".into(),
            "409 conflict / policy_denied (allowlist or secret policy refused)".into(),
            "io_error (source unreadable; queues a repair)".into(),
            "500 internal_error (embedded SurrealDB unavailable; fail-closed)".into(),
        ],
        SurfaceGroup::CodeNavigation => vec![
            "403 HSK-403-PROTECTED-RESOURCE (no account session or no grant; decided before identity-header and field validation)".into(),
            "400 / 415 / 422 plain text (index run only: JSON body cannot be parsed; may be answered before the 403)".into(),
            "400 bad_request (missing identity headers)".into(),
            "404 not_found (unknown symbol/file)".into(),
            "policy_denied / io_error (index run refused or source unreadable)".into(),
            "serialize_failed / receipt_build_failed / quiet_receipt_failed".into(),
            "500 internal_error (fail-closed storage path)".into(),
        ],
        SurfaceGroup::RichDocuments => vec![
            "403 HSK-403-PROTECTED-RESOURCE (no account session or no grant; decided in route middleware, before headers, query and body)".into(),
            "400 bad_request (missing headers, unknown actor-kind token, embed-target violation)".into(),
            "403 forbidden (cloud_model_write_denied / validator_write_denied / unauthenticated_write_denied)".into(),
            "404 not_found (unknown document/revision/embed)".into(),
            "409 conflict (stale expected_version)".into(),
            "500 internal_error / receipt_build_failed (fail-closed)".into(),
        ],
        SurfaceGroup::Retrieval => vec![
            "403 HSK-403-PROTECTED-RESOURCE (no account session or no grant; decided before identity-header and field validation)".into(),
            "400 / 415 / 422 plain text (query or body cannot be parsed; may be answered before the 403)".into(),
            "400 bad_request (missing identity headers)".into(),
            "404 not_found (unknown bundle)".into(),
            "stale bundle verdicts (source_stale / missing evidence) — check /staleness".into(),
            "500 internal_error (fail-closed)".into(),
        ],
        SurfaceGroup::MemoryClaims => vec![
            "403 HSK-403-PROTECTED-RESOURCE (no account session or no grant; decided before identity-header and field validation)".into(),
            "400 plain text (query cannot be parsed; may be answered before the 403)".into(),
            "400 bad_request (missing identity headers)".into(),
            "404 not_found (unknown claim/fact/entity)".into(),
            "500 internal_error (fail-closed)".into(),
        ],
        SurfaceGroup::CrdtCollaboration => vec![
            "403 HSK-403-PROTECTED-RESOURCE (no account session or no grant; decided before identity-header and field validation)".into(),
            "400 / 415 / 422 plain text (query or body cannot be parsed; may be answered before the 403)".into(),
            "400 knowledge_crdt_navigation_ids_required (empty actor, session or trace/correlation id)".into(),
            "409 denied push with a typed reason (invalid envelope, not based on the current head, update_id stored with other content)".into(),
            "500 knowledge_crdt_push_failed (storage or EventLedger failure)".into(),
            "a refused push leaves neither an update nor a KNOWLEDGE_CRDT_UPDATE_RECORDED receipt; after a 500 or a lost answer the pull shows whether the update is stored".into(),
            "lease write denied (expired/foreign lease)".into(),
        ],
        SurfaceGroup::NotesLoom => vec![
            "403 HSK-403-PROTECTED-RESOURCE (no account session or no grant; decided before identity-header and field validation)".into(),
            "400 / 415 / 422 plain text (query or body cannot be parsed; may be answered before the 403)".into(),
            "400 HSK-400-LOOM-VALIDATION (malformed payload)".into(),
            "404 workspace_not_found / not_found".into(),
            "400 HSK-400-LOOM-* / HSK-400-WIKI-PAGE-CAP (request-specific; full list on the failure-modes-and-recovery page)".into(),
            "403 HSK-403-SILENT-EDIT (unattributed write refused)".into(),
            "403 HSK-403-LOOM-AI-PROMOTION-DENIED (this actor may not decide an AI suggestion)".into(),
            "409 HSK-409-LOOM-AI-NO-MODEL / HSK-409-LOOM-AI-NOT-PENDING (no model configured or it declined; suggestion already decided)".into(),
            "409 with the storage conflict code in `error`".into(),
            "500 HSK-500-LOOM".into(),
        ],
        SurfaceGroup::UserManual => vec![
            "400 bad_request (empty query / bad token)".into(),
            "404 not_found (unknown slug/tool/area)".into(),
            "403 forbidden (resync by cloud_model/unauthenticated)".into(),
        ],
        SurfaceGroup::ModelAccess => vec![
            "400 empty_api_key (BYOK key body is empty)".into(),
            "404 provider_not_offered (provider is excluded or unknown)".into(),
            "503 keychain_unavailable (fail-closed when no OS keychain vault is wired)".into(),
            "500 vault_error (vault refused the write/delete without exposing key material)".into(),
            "500 internal_error (the store failed while the rights were checked)".into(),
        ],
        SurfaceGroup::ModelRuntimeRegistry => vec![
            "400 MODEL_RUNTIME_SELECTION_INVALID (missing, oversized, or control-bearing selection input)".into(),
            "409 MODEL_RUNTIME_SELECTION_REJECTED (stale current model, non-READY target, timeout, or audit failure)".into(),
            "500 MODEL_RUNTIME_REGISTRY_INTEGRITY_ERROR (durable/catalog identity drift)".into(),
            "503 MODEL_RUNTIME_REGISTRY_UNAVAILABLE (embedded SurrealDB authority unavailable)".into(),
        ],
        SurfaceGroup::OperatorChat => vec![
            "400 bad_request (invalid operator chat launch selection, or a local model without an engine profile)".into(),
            "400 engine_profile_prompt_too_long (prompt and answer do not fit into the context limit; tokens_too_many)".into(),
            "503 launch_not_wired / transcript_not_wired / routing_not_wired (live coordinator or ModelLaneStore absent)"
                .into(),
            "500 launch_failed_closed / model_lane_error / recorder_error (fail-closed authority path)"
                .into(),
            "409 folder_in_use (another launch still runs in this folder or Git repository)".into(),
            "409 chat_stopped (the person stopped the answer) / 404 chat_not_running (nothing to stop) / 409 launch_id_in_use".into(),
            "409 a limit under Settings > Swarm refused the launch (the code names it, such as token_limit_reached)".into(),
            "409 validator_runner_refused / artifact_approval_id_used / routing_decision_refused (see Review an artifact with a validator)".into(),
            "503 earlier_runs_not_listed_yet (the list of earlier chats is not complete after a start)".into(),
            "500 selection_audit_failed (durable selection audit write failed)".into(),
        ],
        SurfaceGroup::ModelLaneCloudConsent => vec![
            "400 bad_request (invalid run-scoped authority or mismatched identity fields)".into(),
            "409 consent/revocation conflict (stale or incompatible canonical authority)".into(),
            "500 launch or revocation finalization failed closed with durable retry state".into(),
        ],
        SurfaceGroup::Authority => vec![
            "403 HSK-403-PROTECTED-RESOURCE (every refusal; for the member enrollment routes also a malformed body and a write whose end is unknown)".into(),
            "404 not_found (activation read: not a workspace or an activation of this session)".into(),
            "400 plain text (activation read: operation_id is no UUID)".into(),
            "503 activation_unavailable (activation read: the store or the mounted backend cannot answer)".into(),
            "503 store_unavailable (activation read and administrator confirmation: the store failed while the login was checked)".into(),
        ],
        SurfaceGroup::ModelLaneDiagnostics => vec![
            "403 HSK-403-PROTECTED-RESOURCE (no account session, no right to read diagnostics, or a wrong scope header)".into(),
            "403 MODEL_LANE_DIAGNOSTICS_SCOPE_DENIED (the rights ended while the run was being read)".into(),
            "404 MODEL_LANE_DIAGNOSTICS_NOT_FOUND (no such run, or a run the caller may not read)".into(),
            "500 MODEL_LANE_DIAGNOSTICS_INTEGRITY_FAILURE (a recorded row or its receipt is damaged)".into(),
            "503 MODEL_LANE_DIAGNOSTICS_AUTHORITY_UNAVAILABLE (the store cannot answer) or code workspace_activation_required (no workspace is mounted)".into(),
        ],
        SurfaceGroup::ModelLaneNavigation => vec![
            "400 bad_request / invalid input (empty lookup token or missing artifact/context query)"
                .into(),
            "404 not_found (unknown run/lane/message/trace/artifact/context id)".into(),
            "diagnostics projection row drift against kernel_event_ledger".into(),
            "500 internal_error (embedded SurrealDB unavailable; fail-closed)".into(),
        ],
        SurfaceGroup::Wp1OrchestrationConsole => vec![
            "reader fell behind the broadcast ring (global dropped counts are suppressed to prevent cross-scope volume disclosure; reconnect for bounded scoped replay)".into(),
            "empty stream / only keep-alive comments (no WP-1 orchestration activity yet — trigger a lane launch)".into(),
            "connection closed (backend restarted; the console is a display buffer, so reconnect and rely on EventLedger/Flight Recorder for durable history)".into(),
        ],
        SurfaceGroup::Atelier => vec![
            "400 (PoseKit export: value out of range, unusable source_ref, no marker layer, or an x-hsk-actor-id that is not the principal of the session)".into(),
            "404 (PoseKit: unknown rig, or a PNG that was exported without a rig)".into(),
            "403 HSK-403-PROTECTED-RESOURCE (no live account session, or it lacks fs.read for a read and fs.write for a change)".into(),
            "400 and 404 not_found (intake and facial: unusable request; an item, batch or artifact that is missing or another account's)".into(),
            "500 internal_error (embedded SurrealDB unavailable or Atelier readiness gate refused)".into(),
        ],
        SurfaceGroup::KernelEvents => vec![
            "400 bad_request (malformed aggregate params)".into(),
            "500 internal_error (EventLedger read failed; fail-closed)".into(),
        ],
        SurfaceGroup::Jobs => vec![
            "403 HSK-403-PROTECTED-RESOURCE (no account session, no workspace named, no grant, or a job the caller cannot see)".into(),
            "409 HSK-409-JOB-NOT-RESUMABLE / HSK-409-JOB-NOT-AWAITING-USER (the job is in another state)".into(),
            "500 HSK-500-WORKFLOW (resume or consent write failed; fail-closed)".into(),
            "500 HSK-500-DB (the store failed while the job or its rights were checked)".into(),
            "plain-text message body instead of JSON (job creation or listing rejected its input or failed)".into(),
        ],
        SurfaceGroup::DocumentBreakpoints => vec![
            "403 HSK-403-PROTECTED-RESOURCE (no account session or no grant on the document)".into(),
            "400 (workspace_id missing or not the document's workspace)".into(),
            "409 (a source_url and line pair is repeated; nothing changes)".into(),
        ],
        SurfaceGroup::ProductScreenshotCapture => vec![
            "401 HSK-401-SESSION-REQUIRED (no account session or no live channel binding)".into(),
            "403 HSK-403-PROTECTED-RESOURCE (the exact capability is not delegated)".into(),
            "400 kernel_product_screenshot_capture_caller_path_rejected (caller chose the binary or adapter)".into(),
            "409 kernel_product_screenshot_capture_request_id_conflict (request_id already used)".into(),
            "504 kernel_product_screenshot_capture_timeout (child process killed after its wall-clock bound)".into(),
        ],
    }
}

fn group_recovery_steps(group: SurfaceGroup) -> Vec<String> {
    match group {
        SurfaceGroup::KnowledgeIngestion => vec![
            "List the repair queue (GET /knowledge/ingestion/repairs) and retry rows".into(),
            "Re-run the index (POST /knowledge/ingestion/runs) — idempotent on relationship ids".into(),
        ],
        SurfaceGroup::CodeNavigation => vec![
            "Stale symbol verdicts heal on the next successful index run of the owning file".into(),
            "Missing symbols: confirm the file's root is registered and the run completed".into(),
        ],
        SurfaceGroup::RichDocuments => vec![
            "409: reload the document, merge, re-save with the fresh expected_version".into(),
            "Broken embeds: GET .../embeds/broken then POST embeds/:embed_id/repair (relink|reresolve|remove)".into(),
            "Backlink drift: POST /knowledge/documents/:document_id/backlinks rebuilds".into(),
        ],
        SurfaceGroup::Retrieval => vec![
            "POST /knowledge/retrieval/bundles/:bundle_id/repair recompiles a stale bundle".into(),
            "Re-ingest vanished sources first, then repair the bundle".into(),
        ],
        SurfaceGroup::MemoryClaims => vec![
            "Resolve conflicts via the conflict-resolution flow (receipted)".into(),
        ],
        SurfaceGroup::CrdtCollaboration => vec![
            "After a failed or denied push: pull the current head, rebase, send with a new update_id".into(),
            "Inspect conflict_state for lease holders before takeover".into(),
        ],
        SurfaceGroup::NotesLoom => vec![
            "Regenerate stale wiki projections (POST .../regenerate)".into(),
            "Recompute metrics (POST .../loom/metrics/recompute)".into(),
        ],
        SurfaceGroup::UserManual => vec![
            "POST /usermanual/resync (gated) re-seeds changed pages idempotently and removes built-in pages the seed does not declare".into(),
            "GET /usermanual/freshness names the exact stale/uncovered/dangling item".into(),
        ],
        SurfaceGroup::ModelAccess => vec![
            "GET /model-access/providers to confirm non-secret provider status before retrying a launch.".into(),
            "DELETE /model-access/byok/:provider/key, then PUT a fresh key if the operator rotates credentials.".into(),
            "If keychain_unavailable persists, keep the provider unavailable rather than writing secrets to a fallback store.".into(),
        ],
        SurfaceGroup::ModelRuntimeRegistry => vec![
            "Refresh GET /model-runtime/registry and select only a current READY live_model_id.".into(),
            "On selection rejection, keep the prior active model and inspect the returned integrity/audit detail before retrying.".into(),
        ],
        SurfaceGroup::OperatorChat => vec![
            "If launch_not_wired appears, wire a live OperatorChatLaunchService before retrying POST /operator-chat/launch.".into(),
            "If transcript_not_wired appears, use ModelLane navigation/EventLedger refs until the ModelLaneStore-backed transcript route is wired.".into(),
            "If selection audit fails, inspect the ModelCatalog recorder path before trusting the picker state.".into(),
            "On 403 HSK-403-PROTECTED-RESOURCE, sign in and use the session the workspace is mounted for; the refusal never tells whether a run or owner session exists. 503 workspace_activation_required means that no workspace is mounted; activate one, or retry while a change is in progress.".into(),
        ],
        SurfaceGroup::ModelLaneCloudConsent => vec![
            "Reload the canonical ProjectionPlan and ConsentReceipt before retrying a failed grant-launch.".into(),
            "Retry revocation with the same consent_receipt_ref until every covered lane has durable cleanup and terminal evidence.".into(),
        ],
        SurfaceGroup::Authority => vec![
            "404 or outcome unresolved after an activation: mount the workspace again with a new operation_id".into(),
            "403 on a member enrollment route: read the metadata before a new attempt; the operation_id of an invitation is the request_id that was sent to issue it; leave passwords and the invitation secret to the person".into(),
        ],
        SurfaceGroup::ModelLaneDiagnostics => vec![
            "403: sign in and use the session the workspace is mounted for".into(),
            "500 or 503 on the latest run: read another run by its id".into(),
        ],
        SurfaceGroup::ModelLaneNavigation => vec![
            "Use the narrowest known id first, then follow event_ledger_refs to kernel_event_ledger authority.".into(),
            "If artifact/context lookup fails, recover through model_lane_context_bundle_artifacts and model_lane_context_bundle_handoffs before trusting a payload ref.".into(),
            "If diagnostic rows drift, repair the producing ModelLane writer and rerun the MT-009 negative guard before trusting navigation.".into(),
        ],
        SurfaceGroup::Wp1OrchestrationConsole => vec![
            "Reconnect to GET /wp1/diagnostics/console/stream; the bounded recent history replays on connect".into(),
            "If the stream ended and a new connection gets 403 HSK-403-PROTECTED-RESOURCE, the session or its grant has ended, or the workspace is now mounted for another session; sign in and activate the workspace first. 503 workspace_activation_required means that no workspace is mounted; activate one, or retry while a change is in progress".into(),
            "For durable/complete history use the Flight Recorder + EventLedger authority (this console is a best-effort display tee, never the authority)".into(),
            "If the reader falls behind, reconnect for bounded scoped replay; use Flight Recorder/EventLedger for durable completeness because no global lag count is exposed".into(),
        ],
        SurfaceGroup::Atelier => vec![
            "Inspect the Surreal schema lineage error first, then the Atelier readiness error; restart the backend after repairing the canonical schema path".into(),
            "403 or 404: sign in as the account that owns the batch or artifact; a facial item stays undecoded until it names a media asset of that account".into(),
        ],
        SurfaceGroup::KernelEvents => vec![
            "Re-read the aggregate; EventLedger appends are durable and replay after restart".into(),
        ],
        SurfaceGroup::Jobs => vec![
            "403: sign in, name the workspace, and hold its fs.write grant (fs.read for reads)".into(),
            "409: re-read the job (GET /jobs/:id) and act on its current state".into(),
        ],
        SurfaceGroup::DocumentBreakpoints => vec![
            "Re-read the set (GET), correct the body, and PUT the whole set again; a refused PUT changes nothing".into(),
        ],
        SurfaceGroup::ProductScreenshotCapture => vec![
            "Retry only with a new, unused request_id; check the adapter and the page under capture after a 504".into(),
            "403: have the Operator provision a principal with the exact capability".into(),
        ],
    }
}

fn seed_tool_entries() -> Vec<UserManualToolEntry> {
    let mut tools = Vec::new();

    // WP-009 surfaces from the registry (origin wp009_surface). MT-197 +
    // closes the MT-112 deferred manual registration for /knowledge/code/*.
    for s in wp009_surface_registry() {
        let content_hash = sha256_hex(
            &serde_json::to_string(&json!({
                "surface_id": s.surface_id,
                "method": s.method,
                "route": s.route,
                "summary": s.summary,
                "expected_input": s.expected_input,
                "expected_output": s.expected_output,
                "manual_version": USER_MANUAL_VERSION,
            }))
            .expect("surface serializes"),
        );
        tools.push(UserManualToolEntry {
            tool_id: s.surface_id.to_string(),
            page_id: None,
            name: format!("{} {}", s.method, s.route),
            status: "wired".into(),
            ipc_channel: None,
            tauri_command: None,
            cli_flag: None,
            http_route: Some(s.route.to_string()),
            http_method: s.method.to_string(),
            description: s.summary.to_string(),
            expected_input: s.expected_input.to_string(),
            expected_output: s.expected_output.to_string(),
            schema_fields: Vec::new(),
            common_errors: group_common_errors(s.group),
            recovery_steps: group_recovery_steps(s.group),
            origin: "wp009_surface".into(),
            content_hash,
            manual_version: USER_MANUAL_VERSION.into(),
        });
    }

    // Legacy static manifest import (origin legacy_model_manual): the
    // deterministic 10.15.8 mapping — every legacy CommandReference becomes a
    // canonical tool entry, preserving content exactly.
    for command in model_manual().command_reference {
        let status = match command.status {
            CommandStatus::Wired => "wired",
            CommandStatus::Planned => "planned",
        };
        let content_hash = sha256_hex(
            &serde_json::to_string(&json!({
                "id": command.id,
                "name": command.name,
                "status": status,
                "ipc_channel": command.ipc_channel,
                "tauri_command": command.tauri_command,
                "cli_flag": command.cli_flag,
                "description": command.description,
                "expected_input": command.expected_input,
                "expected_output": command.expected_output,
                "schema_fields": command.schema_fields,
                "common_errors": command.common_errors,
                "recovery_steps": command.recovery_steps,
                "manual_version": USER_MANUAL_VERSION,
            }))
            .expect("command serializes"),
        );
        tools.push(UserManualToolEntry {
            tool_id: command.id.to_string(),
            page_id: None,
            name: command.name.to_string(),
            status: status.into(),
            ipc_channel: command.ipc_channel.map(str::to_string),
            tauri_command: command.tauri_command.map(str::to_string),
            cli_flag: command.cli_flag.map(str::to_string),
            http_route: None,
            http_method: String::new(),
            description: command.description.to_string(),
            expected_input: command.expected_input.to_string(),
            expected_output: command.expected_output.to_string(),
            schema_fields: command
                .schema_fields
                .iter()
                .map(|s| s.to_string())
                .collect(),
            common_errors: command
                .common_errors
                .iter()
                .map(|s| s.to_string())
                .collect(),
            recovery_steps: command
                .recovery_steps
                .iter()
                .map(|s| s.to_string())
                .collect(),
            origin: "legacy_model_manual".into(),
            content_hash,
            manual_version: USER_MANUAL_VERSION.into(),
        });
    }
    let model_access_route_tool_hash = sha256_hex(
        &serde_json::to_string(&json!({
            "id": "model_access_route_tests",
            "name": "MT-015 model-access route behavior proof",
            "status": "wired",
            "cli_flag": "cargo test --target-dir ..\\Handshake_Artifacts\\handshake-cargo-target --manifest-path src/backend/handshake_core/Cargo.toml --features test-utils --test model_access_route_tests",
            "manual_version": USER_MANUAL_VERSION,
        }))
        .expect("model access route tool serializes"),
    );
    tools.push(UserManualToolEntry {
        tool_id: "model_access_route_tests".into(),
        page_id: None,
        name: "MT-015 model-access route behavior proof".into(),
        status: "wired".into(),
        ipc_channel: None,
        tauri_command: None,
        cli_flag: Some(
            "cargo test --target-dir ..\\Handshake_Artifacts\\handshake-cargo-target --manifest-path src/backend/handshake_core/Cargo.toml --features test-utils --test model_access_route_tests".into(),
        ),
        http_route: Some("/model-access/providers".into()),
        http_method: String::new(),
        description:
            "Exact Rust route proof targets for MT-015 model-access HTTP behavior: non-secret provider enumeration, typed auth-status wire mapping without account fields or Gemini, backend-owned CLI login returning only an opaque pid handle, BYOK store without echoing the key, idempotent delete/rotate, Gemini exclusion, empty-key rejection, and keychain-unavailable fail-closed 503. Production parser, attached-runner, pinned foreground launcher, and picker-launchability proofs are separate unit/integration targets documented on the Cloud Model Access page."
                .into(),
        expected_input:
            "test-utils feature enabled; injected InMemorySecretsVault provider for 200/400/404/delete paths; injected KeychainUnavailableProvider for 503 path; loopback Axum model-access router."
                .into(),
        expected_output:
            "GET /model-access/providers returns non-secret BYOK configured/unavailable rows, typed CLI auth_status rows, and excluded=[gemini]; POST /model-access/cli-bridge/{provider}/login starts an in-app pseudo-terminal login session and returns only the provider plus a backend-owned session snapshot (no executable path, argv, or child pid); GET/POST /model-access/cli-bridge-login/{session}[/input|/cancel] poll, answer, and stop that session, with 404 cli_login_session_not_found for an unknown id; PUT stores only in the injected vault and never echoes the key; DELETE removes the vault key idempotently; invalid providers and empty keys return stable errors."
                .into(),
        schema_fields: vec![
            "GET /model-access/providers".into(),
            "PUT /model-access/byok/{provider}/key".into(),
            "DELETE /model-access/byok/{provider}/key".into(),
            "POST /model-access/cli-bridge/{provider}/login".into(),
            "put_store_returns_200_and_never_echoes_the_key".into(),
            "delete_byok_key_is_idempotent_and_updates_status".into(),
            "get_providers_reflects_configured_and_excludes_gemini".into(),
            "cli_bridge_typed_status_wire_mapping_excludes_account_fields_and_gemini".into(),
            "cli_login_route_returns_only_backend_owned_launch_handle".into(),
            "put_empty_key_is_400".into(),
            "put_gemini_is_404_excluded".into(),
            "keychain_unavailable_is_503".into(),
        ],
        common_errors: vec![
            "key_echoed_in_response".into(),
            "cli_auth_probe_leaked_credentials_or_inherited_api_key".into(),
            "gemini_offered".into(),
            "delete_not_idempotent".into(),
            "plaintext_fallback_on_keychain_unavailable".into(),
        ],
        recovery_steps: vec![
            "If the key appears in any HTTP response, inspect StoreKeyBody handling and response JSON before touching the vault.".into(),
            "If CLI auth status is wrong, inspect the canonical launch-target wiring, exact provider grammar, and attached auxiliary runner; do not add PATH rediscovery or free-text expiry inference.".into(),
            "If Gemini appears, inspect ByokProvider::all and the excluded provider list.".into(),
            "If delete fails or leaves configured status, inspect CloudModelAccess::remove_byok_key and the enumeration registry status.".into(),
        ],
        origin: "wp1_mt015_cloud_model_access".into(),
        content_hash: model_access_route_tool_hash,
        manual_version: USER_MANUAL_VERSION.into(),
    });

    let official_cli_attached_lifecycle_tool_hash = sha256_hex(
        &serde_json::to_string(&json!({
            "id": "official_cli_attached_lifecycle_tests",
            "name": "Official CLI attached-sandbox lifecycle proof",
            "status": "wired",
            "runtime_anchors": [
                "LiveCliSpawner::spawn",
                "HandshakeNativeSandboxAdapter::spawn_attached_owned_with_stdio",
                "GuardedCliChild::terminate_and_collect"
            ],
            "exact_commands": [
                "cargo test --target-dir ..\\Handshake_Artifacts\\handshake-cargo-target --manifest-path src/backend/handshake_core/Cargo.toml --features test-utils --lib model_runtime::cloud::official_cli_bridge::tests::explicit_failed_terminate_leaves_start_open_without_stop -- --exact",
                "cargo test --target-dir ..\\Handshake_Artifacts\\handshake-cargo-target --manifest-path src/backend/handshake_core/Cargo.toml --features test-utils --test cloud_official_cli_bridge_tests failed_termination_with_never_eof_pipe_returns_within_cleanup_deadline -- --exact",
                "cargo test --target-dir ..\\Handshake_Artifacts\\handshake-cargo-target --manifest-path src/backend/handshake_core/Cargo.toml --features test-utils --test cloud_official_cli_bridge_tests continuous_output_cannot_starve_live_timeout_polling -- --exact",
                "cargo test --target-dir ..\\Handshake_Artifacts\\handshake-cargo-target --manifest-path src/backend/handshake_core/Cargo.toml --features test-utils --test cloud_official_cli_bridge_tests continuous_output_cannot_starve_live_cancellation_polling -- --exact"
            ],
            "manual_version": USER_MANUAL_VERSION,
        }))
        .expect("official CLI attached lifecycle tool serializes"),
    );
    tools.push(UserManualToolEntry {
        tool_id: "official_cli_attached_lifecycle_tests".into(),
        page_id: None,
        name: "Official CLI attached-sandbox lifecycle proof".into(),
        status: "wired".into(),
        ipc_channel: None,
        tauri_command: None,
        cli_flag: Some(
            "cargo test --target-dir ..\\Handshake_Artifacts\\handshake-cargo-target --manifest-path src/backend/handshake_core/Cargo.toml --features test-utils --lib model_runtime::cloud::official_cli_bridge::tests::explicit_failed_terminate_leaves_start_open_without_stop -- --exact".into(),
        ),
        http_route: None,
        http_method: String::new(),
        description:
            "Exact Rust proof for official CLI spawn through the HandshakeNative attached-sandbox and guarded process cleanup path."
                .into(),
        expected_input:
            "LiveCliSpawner configuration pinned to HandshakeNativeSandboxAdapter; test-utils feature enabled."
                .into(),
        expected_output:
            "LiveCliSpawner::spawn delegates OS-process creation to HandshakeNativeSandboxAdapter::spawn_attached_owned_with_stdio. All terminal paths—success, failure, timeout, cancellation, and unwind—converge on GuardedCliChild::terminate_and_collect; ProcessOwnershipLedger STOP is recorded only after termination and reap succeed. An unreaped termination leaves the durable START open with no fabricated STOP so reconciliation can recover it."
                .into(),
        schema_fields: vec![
            "LiveCliSpawner::spawn".into(),
            "HandshakeNativeSandboxAdapter::spawn_attached_owned_with_stdio".into(),
            "GuardedCliChild::terminate_and_collect".into(),
            "ProcessOwnershipLedger START".into(),
            "ProcessOwnershipLedger STOP".into(),
            "official_cli_bridge".into(),
        ],
        common_errors: vec![
            "official CLI process spawned outside the HandshakeNative attached-sandbox".into(),
            "timeout, cancellation, or unwind bypasses terminate-and-reap cleanup".into(),
            "termination or reap fails while the process lifecycle START is open".into(),
            "STOP is fabricated before successful termination and reap".into(),
        ],
        recovery_steps: vec![
            "Inspect the open official_cli_bridge ProcessOwnershipLedger START and preserve it as cleanup-pending evidence.".into(),
            "Retry process-tree termination and reap through GuardedCliChild::terminate_and_collect; do not synthesize STOP while the child remains unreaped.".into(),
            "Record STOP only after termination and reap are proven, then reconcile the durable lifecycle row.".into(),
        ],
        origin: "wp1_model_lane".into(),
        content_hash: official_cli_attached_lifecycle_tool_hash,
        manual_version: USER_MANUAL_VERSION.into(),
    });

    let cloud_byok_leak_tool_hash = sha256_hex(
        &serde_json::to_string(&json!({
            "id": "cloud_byok_access_config_leak_tests",
            "name": "MT-015 BYOK OS-keychain leak guard proof",
            "status": "wired",
            "cli_flag": "cargo test --target-dir ..\\Handshake_Artifacts\\handshake-cargo-target --manifest-path src/backend/handshake_core/Cargo.toml --features \"test-utils,os-keychain\" --test cloud_byok_access_config_leak_tests byok_canary_key_never_leaks_and_round_trips_only_through_os_keychain -- --exact",
            "manual_version": USER_MANUAL_VERSION,
        }))
        .expect("cloud BYOK leak tool serializes"),
    );
    tools.push(UserManualToolEntry {
        tool_id: "cloud_byok_access_config_leak_tests".into(),
        page_id: None,
        name: "MT-015 BYOK OS-keychain leak guard proof".into(),
        status: "wired".into(),
        ipc_channel: None,
        tauri_command: None,
        cli_flag: Some(
            "cargo test --target-dir ..\\Handshake_Artifacts\\handshake-cargo-target --manifest-path src/backend/handshake_core/Cargo.toml --features \"test-utils,os-keychain\" --test cloud_byok_access_config_leak_tests byok_canary_key_never_leaks_and_round_trips_only_through_os_keychain -- --exact".into(),
        ),
        http_route: Some("/model-access/byok/:provider/key".into()),
        http_method: "PUT".into(),
        description:
            "Security-critical MT-015 canary proof that BYOK keys are stored only in OsKeychainSecretsVault, round-trip only for provider Authorization use, create no consent approval, and never leak into logs, Flight Recorder-adjacent tracing, cloud invocation audit rows, Debug output, enumeration JSON, or HTTP bodies."
                .into(),
        expected_input:
            "Windows target with os-keychain feature enabled; unique test keychain namespace; wiremock OpenAI-compatible endpoint; canary BYOK key."
                .into(),
        expected_output:
            "The canary appears only in the required provider Authorization header and the OS keychain round-trip; every non-keychain surface is canary-free and the keychain entry is deleted before assertions."
                .into(),
        schema_fields: vec![
            "CloudModelAccess::production".into(),
            "OsKeychainSecretsVault".into(),
            "VaultApiKeyProvider".into(),
            "cloud_invocations".into(),
            "byok_canary_key_never_leaks_and_round_trips_only_through_os_keychain".into(),
        ],
        common_errors: vec![
            "in_memory_vault_used_in_production".into(),
            "canary_leaked_to_debug_or_logs".into(),
            "consent_preapproved_on_key_save".into(),
        ],
        recovery_steps: vec![
            "If the production service is not OsKeychainSecretsVault, inspect CloudModelAccess::production wiring.".into(),
            "If the canary leaks, inspect the failing sink first and remove key formatting or body echoing before rerunning.".into(),
            "If consent is preapproved by key save, separate CloudModelAccess from ConsentGate state.".into(),
        ],
        origin: "wp1_mt015_cloud_model_access".into(),
        content_hash: cloud_byok_leak_tool_hash,
        manual_version: USER_MANUAL_VERSION.into(),
    });

    let cloud_models_argus_tool_hash = sha256_hex(
        &serde_json::to_string(&json!({
            "id": "test_cloud_models_settings_argus",
            "name": "MT-015 Cloud Models Settings Argus proof",
            "status": "wired",
            "cli_flag": "cargo test --target-dir ..\\Handshake_Artifacts\\handshake-cargo-target --manifest-path src/frontend/handshake_native/Cargo.toml --test test_cloud_models_settings_argus",
            "manual_version": USER_MANUAL_VERSION,
        }))
        .expect("cloud models Argus tool serializes"),
    );
    tools.push(UserManualToolEntry {
        tool_id: "test_cloud_models_settings_argus".into(),
        page_id: None,
        name: "MT-015 Cloud Models Settings Argus proof".into(),
        status: "wired".into(),
        ipc_channel: None,
        tauri_command: None,
        cli_flag: Some(
            "cargo test --target-dir ..\\Handshake_Artifacts\\handshake-cargo-target --manifest-path src/frontend/handshake_native/Cargo.toml --test test_cloud_models_settings_argus".into(),
        ),
        http_route: None,
        http_method: String::new(),
        description:
            "Native Argus/AccessKit proof for Settings > Cloud Models: stable provider author IDs, visible logged-in/logged-out/expired states for Claude Code and Codex, no Gemini controls, static BYOK key-entry fallback when the backend is unreachable, UI key-buffer clearing on save/close, an addressable in-app login confirmation that never promises a new terminal or a focus change, an in-app login panel that renders the provider's own prompt and routes the operator's typed answer back to the running login session, and fixed provider-owned official CLI login commands without spawning a login child during headless tests. The same controls are reachable in BOTH settings hosts: the main-window modal (Argus window `main`, root node `settings.dialog`) and the detached Settings window (Argus window `popout-settings`, root node `popout-window-settings`, title `Handshake – Settings`) entered via `settings.popout` and left via `settings.redock`."
                .into(),
        expected_input:
            "egui_kittest harness with AccessKit enabled; seeded CloudAccessSnapshot for positive rows and empty snapshot/no client for backend-unreachable fallback."
                .into(),
        expected_output:
            "Addressable settings.cloud.* author IDs for Anthropic/OpenAI BYOK and Claude Code/Codex CLI rows; each CLI status target renders logged in, logged out, and session expired; no gemini author IDs; typed BYOK drafts are wiped; the first login click only opens confirmation; the confirmation text states the login runs inside Handshake and never claims a new terminal or focus change; the confirmed fixed provider CLI command is recorded while the backend login request remains suppressed in the test shell; the in-app login panel exposes settings.cloud.cli.{provider}.login.transcript, .login.state, .login.input, .login.send, and .login.stop."
                .into(),
        schema_fields: vec![
            "settings.cloud.byok.anthropic.key".into(),
            "settings.cloud.byok.openai.key".into(),
            "settings.cloud.cli.claude_code.login".into(),
            "settings.cloud.cli.codex.login".into(),
            // Detached Settings window (MT-015): the same surface hosted in its own OS window. These are
            // the targeting handles a driver needs; the exact proofs live in test_cloud_models_detached_settings_argus (see
            // the cloud-model-access page's navigation + behavior-matrix sections).
            "settings.popout".into(),
            "settings.redock".into(),
            "popout-settings".into(),
            "popout-window-settings".into(),
            "cloud_models_controls_are_addressable_and_gemini_is_never_offered".into(),
            "cli_bridge_auth_status_renders_all_three_states_for_claude_and_codex".into(),
            "typing_and_saving_a_byok_key_clears_the_ui_buffer".into(),
            "cloud_models_key_entry_renders_when_backend_unreachable".into(),
            "typed_byok_key_is_wiped_from_egui_memory_after_close".into(),
            "cli_bridge_login_records_the_official_command_without_stealing_focus".into(),
            "in_app_login_panel_renders_the_provider_prompt_and_routes_the_typed_answer".into(),
            "login_confirmation_never_promises_a_new_terminal_or_focus_change".into(),
        ],
        common_errors: vec![
            "missing_accesskit_author_id".into(),
            "cli_auth_status_missing_or_mislabeled".into(),
            "gemini_control_rendered".into(),
            "key_buffer_lingers_after_save_or_close".into(),
            "login_command_not_provider_owned".into(),
            "login_confirmation_claims_a_new_terminal_or_focus_change".into(),
            "login_panel_missing_prompt_or_input_control".into(),
        ],
        recovery_steps: vec![
            "If a provider control is missing, inspect render_cloud_models_body and cloud_byok_*_author_id helpers.".into(),
            "If CLI auth state is wrong, inspect CliBridgeAuthStatus parsing, the model-access auth probe, and CloudCliAuthStatus::from_wire.".into(),
            "If a typed key remains in UI memory, inspect CloudModelsSettingsState::clear_key_drafts and reset_cloud_key_edit_memory.".into(),
            "If login launches the wrong command, inspect CloudCliRow login_program/login_args plumbing.".into(),
            "If the in-app login panel shows no prompt, inspect render_cli_login_panel and the CloudAccessClient poll_cli_login delivery path.".into(),
            "If the confirmation still promises a new terminal, inspect cloud_cli_login_confirmation_line -- the launch is a Handshake-hosted pty, not an OS console.".into(),
        ],
        origin: "wp1_mt015_cloud_model_access".into(),
        content_hash: cloud_models_argus_tool_hash,
        manual_version: USER_MANUAL_VERSION.into(),
    });

    let model_lane_tool_hash = sha256_hex(
        &serde_json::to_string(&json!({
            "id": "model_lane_launch_tests",
            "name": "Dexterity ModelLane embedded SurrealDB proof",
            "status": "wired",
            "cli_flag": "cargo test --locked --manifest-path src/backend/handshake_core/Cargo.toml --features test-utils,surreal-test-support --test model_lane_schema_surreal_tests",
            "exact_commands": [
                "cargo test --locked --manifest-path src/backend/handshake_core/Cargo.toml --features test-utils,surreal-test-support --test model_lane_schema_surreal_tests model_lane_schema_persists_and_replays_eventledger_rows -- --exact",
                "cargo test --locked --manifest-path src/backend/handshake_core/Cargo.toml --features test-utils,surreal-test-support --test model_lane_schema_surreal_tests dexterity_launch_records_real_swarm_spawn_session_runtime_path -- --exact",
                "cargo test --locked --manifest-path src/backend/handshake_core/Cargo.toml --features test-utils,surreal-test-support --test model_lane_schema_surreal_tests model_lane_schema_serializes_competing_terminal_updates -- --exact",
                "cargo test --locked --manifest-path src/backend/handshake_core/Cargo.toml --features test-utils,surreal-test-support --test model_lane_schema_surreal_tests model_lane_schema_rejects_missing_locus_binding_and_idempotency_conflict -- --exact",
                "cargo test --locked --manifest-path src/backend/handshake_core/Cargo.toml --features test-utils,surreal-test-support --test model_lane_schema_surreal_tests model_lane_schema_denies_incomplete_attribution_rows_without_grandfathering -- --exact"
            ],
            "manual_version": USER_MANUAL_VERSION,
        }))
        .expect("model lane tool serializes"),
    );
    tools.push(UserManualToolEntry {
        tool_id: "model_lane_launch_tests".into(),
        page_id: None,
        name: "Dexterity ModelLane embedded SurrealDB proof".into(),
        status: "wired".into(),
        ipc_channel: None,
        tauri_command: None,
        cli_flag: Some(
            "cargo test --locked --manifest-path src/backend/handshake_core/Cargo.toml --features test-utils,surreal-test-support --test model_lane_schema_surreal_tests".into(),
        ),
        http_route: None,
        http_method: String::new(),
        description:
            "Exact Rust proof targets for Dexterity ModelLaneRun, ModelLane, ModelLaneMessage storage, and SwarmCoordinator runtime launch wiring."
                .into(),
        expected_input:
            "An IsolatedSurrealTestStore rooted under HANDSHAKE_SURREAL_TEST_STORE_ROOT; test-utils feature enabled."
                .into(),
        expected_output:
            "EventLedger-backed ModelLane rows, schema registry rows, runtime spawn_session launch rows, idempotency behavior, and replay ordered by event_ledger_seq."
                .into(),
        schema_fields: vec![
            "ModelLaneRun".into(),
            "ModelLane".into(),
            "ModelLaneMessage".into(),
            "DexterityLaunchContract".into(),
            "SpawnRequest::with_dexterity_launch".into(),
            "locus_binding_ref".into(),
            "event_ledger_seq".into(),
            "payload_sha256".into(),
            "replay_order_key".into(),
            "recovery_state".into(),
            "promotion_receipt_ref".into(),
            "memory_pack_ref".into(),
            "memory_pack_hash".into(),
            "determinism_mode".into(),
            "budget_summary_ref".into(),
            "selected_model_id".into(),
            "candidate_model_ids".into(),
            "procedural_review_status".into(),
            "truncation_warning_ref".into(),
            "rejection_reason_refs".into(),
            "ArtifactStore".into(),
            "CRDT".into(),
            "Flight Recorder".into(),
            "internal_diagnostics".into(),
            "Palmistry".into(),
        ],
        common_errors: vec![
            "missing embedded SurrealDB/EventLedger migration".into(),
            "missing locus_binding_ref".into(),
            "mismatched Locus WP/MT/task-board/session owner".into(),
            "unsupported provider_kind or missing capability snapshot".into(),
            "malformed trace/span linkage".into(),
            "proposal without CRDT base snapshot".into(),
            "payload_sha256 is not lowercase sha256 hex".into(),
            "idempotency conflict".into(),
        ],
        recovery_steps: vec![
            "Run migrations against the active embedded SurrealDB authority.".into(),
            "Replay by event_ledger_seq and compare ModelLane records to EventLedger rows.".into(),
            "Reuse the same idempotency_key only when payload_sha256 is unchanged.".into(),
            "For HBR-INT-009, inspect Flight Recorder/EventLedger rows; internal_diagnostics is WIRED through the native producer and Problems projection, and Palmistry is WIRED as a local watcher: the app starts it and it keeps freeze and crash records on this computer, and \
                 Handshake imports the signed reports of freezes and crashes while its watcher is connected.".into(),
        ],
        origin: "wp1_model_lane".into(),
        content_hash: model_lane_tool_hash,
        manual_version: USER_MANUAL_VERSION.into(),
    });

    let model_lane_launch_tool_hash = sha256_hex(
        &serde_json::to_string(&json!({
            "id": "model_lane_launch_tests",
            "name": "Dexterity launch adapter runtime proof",
            "status": "wired",
            "cli_flag": "cargo test --target-dir ..\\Handshake_Artifacts\\handshake-cargo-target --manifest-path src/backend/handshake_core/Cargo.toml --features test-utils,surreal-test-support --test model_lane_launch_surreal_tests --test model_lane_launch_tests",
            "exact_commands": [
                "cargo test --target-dir ..\\Handshake_Artifacts\\handshake-cargo-target --manifest-path src/backend/handshake_core/Cargo.toml --features test-utils,surreal-test-support --test model_lane_launch_surreal_tests model_lane_launch_all_lane_kinds_carry_owner_and_exact_scope -- --exact",
                "cargo test --target-dir ..\\Handshake_Artifacts\\handshake-cargo-target --manifest-path src/backend/handshake_core/Cargo.toml --features test-utils,surreal-test-support --test model_lane_launch_surreal_tests model_lane_cloud_launch_is_no_egress_and_fail_closed_without_authority -- --exact",
                "cargo test --target-dir ..\\Handshake_Artifacts\\handshake-cargo-target --manifest-path src/backend/handshake_core/Cargo.toml --features test-utils,surreal-test-support --test model_lane_launch_surreal_tests model_lane_launch_revocation_and_context_switch_fail_closed_on_a_live_launch -- --exact",
                "cargo test --target-dir ..\\Handshake_Artifacts\\handshake-cargo-target --manifest-path src/backend/handshake_core/Cargo.toml --features test-utils,surreal-test-support --test model_lane_launch_surreal_tests model_lane_scoped_revoke_without_workspace_update_authority_is_denied_without_writes -- --exact",
                "cargo test --target-dir ..\\Handshake_Artifacts\\handshake-cargo-target --manifest-path src/backend/handshake_core/Cargo.toml --features test-utils,surreal-test-support --test model_lane_launch_surreal_tests operator_chat_scoped_selection_route_records_durable_audit -- --exact",
                "cargo test --target-dir ..\\Handshake_Artifacts\\handshake-cargo-target --manifest-path src/backend/handshake_core/Cargo.toml --features test-utils --test model_lane_launch_tests model_lane_launch_rejects_direct_endpoint_frontend_tauri_and_terminal_bypass -- --exact",
                "cargo test --target-dir ..\\Handshake_Artifacts\\handshake-cargo-target --manifest-path src/backend/handshake_core/Cargo.toml --features test-utils,surreal-test-support --test model_lane_schema_surreal_tests dexterity_launch_records_real_swarm_spawn_session_runtime_path -- --exact",
                "cargo test --target-dir ..\\Handshake_Artifacts\\handshake-cargo-target --manifest-path src/backend/handshake_core/Cargo.toml --features test-utils --test user_manual_behavior_coverage_tests user_manual_names_only_surfaces_that_exist_in_compiled_product_code -- --exact",
                "cargo test --target-dir ..\\Handshake_Artifacts\\handshake-cargo-target --manifest-path src/backend/handshake_core/Cargo.toml --features test-utils --test user_manual_behavior_coverage_tests user_manual_names_only_surfaces_that_exist_in_compiled_product_code -- --exact"
            ],
            "manual_version": USER_MANUAL_VERSION,
        }))
        .expect("model lane launch tool serializes"),
    );
    tools.push(UserManualToolEntry {
        tool_id: "model_lane_launch_tests".into(),
        page_id: None,
        name: "Dexterity launch adapter runtime proof".into(),
        status: "wired".into(),
        ipc_channel: None,
        tauri_command: None,
        cli_flag: Some(
            "cargo test --target-dir ..\\Handshake_Artifacts\\handshake-cargo-target --manifest-path src/backend/handshake_core/Cargo.toml --features test-utils,surreal-test-support --test model_lane_launch_surreal_tests --test model_lane_launch_tests".into(),
        ),
        http_route: None,
        http_method: String::new(),
        description:
            "Exact Rust proof targets for Dexterity launch adapter normalization and runtime-owned launch paths across local, cloud, CLI, human, subagent, and validator lanes."
                .into(),
        expected_input:
            "An IsolatedSurrealTestStore rooted under HANDSHAKE_SURREAL_TEST_STORE_ROOT; test-utils feature enabled."
                .into(),
        expected_output:
            "Registry-normalized launches for every lane kind with owner and exact five-field scope, foreign-context invisibility, cloud launch refused with no egress when authority is missing, live-launch revocation and context-switch behavior, scoped revoke denied without Workspace Update authority and without writes, durable audit of the scoped selection route, and direct endpoint/frontend/Tauri/terminal bypass rejection."
                .into(),
        schema_fields: vec![
            "DexterityLaunchAdapterRegistry".into(),
            "DexterityNormalizedLaunch".into(),
            "SwarmCoordinator::spawn_session".into(),
            "ModelRuntime".into(),
            "CloudLane/BYOK".into(),
            "CliBridge".into(),
            "Operator".into(),
            "SubagentManager".into(),
            "ValidatorRunner".into(),
            "cancellation_ref".into(),
            "reclaim_policy_ref".into(),
            "terminal_status_mapping_ref".into(),
            "process_ownership_ref".into(),
            "no_os_process_reason_ref".into(),
            "startup_failure_ref".into(),
            "event_ledger_stream_id".into(),
            "DexterityNoOsLaunchCaller".into(),
            "model_lane_terminal".into(),
            "provider_feature_profile_ref".into(),
            "requested_execution_policy_ref".into(),
            "effective_execution_policy_ref".into(),
            "Flight Recorder".into(),
            "EventLedger".into(),
            "Palmistry".into(),
        ],
        common_errors: vec![
            "direct endpoint launch bypass".into(),
            "app/src or app/src-tauri launch authority".into(),
            "terminal-only CLI launch state".into(),
            "missing ModelLaneStore".into(),
            "ModelLaneStore-backed coordinator without SpawnRequest::with_dexterity_launch".into(),
            "missing cancellation or reclaim metadata".into(),
            "unsupported tool capability".into(),
            "BYOK cloud missing provider/projection/consent refs".into(),
            "human/subagent/validator lane without no-OS-process equivalent".into(),
            "Ready transition before ModelLane persistence commit".into(),
            "terminal state write failure before runtime teardown".into(),
            "stale no-OS caller receipt after authority session removal".into(),
        ],
        recovery_steps: vec![
            "Route through DexterityLaunchAdapterRegistry, attach SpawnRequest::with_dexterity_launch, and call SwarmCoordinator before runtime creation.".into(),
            "Use ModelLaneStore on the same embedded SurrealDB/EventLedger authority path as the runtime.".into(),
            "For cloud lanes, provide explicit BYOK provider, projection_plan_ref, and consent_receipt_ref.".into(),
            "For no-OS lanes, authorize from a live Ready/Generating authority session and record no_os_process_reason_ref instead of faking a process.".into(),
            "If terminal lane persistence fails, retry the terminal action while the live handle still exists; terminal writes serialize by lane_id.".into(),
            "For HBR-INT-009, inspect Flight Recorder/EventLedger rows; internal_diagnostics is WIRED through the native producer and Problems projection, and Palmistry is WIRED as a local watcher: the app starts it and it keeps freeze and crash records on this computer, and \
                 Handshake imports the signed reports of freezes and crashes while its watcher is connected.".into(),
        ],
        origin: "wp1_model_lane".into(),
        content_hash: model_lane_launch_tool_hash,
        manual_version: USER_MANUAL_VERSION.into(),
    });

    let model_lane_promotion_tool_hash = sha256_hex(
        &serde_json::to_string(&json!({
            "id": "worktree_model_lane_live_surreal_tests",
            "name": "Dexterity promotion decision runtime proof",
            "status": "wired",
            "cli_flag": "cargo test --target-dir ..\\Handshake_Artifacts\\handshake-cargo-target --manifest-path src/backend/handshake_core/Cargo.toml --features app-runtime,test-utils,surreal-test-support,os-keychain --test model_lane_promotion_surreal_tests",
            "exact_commands": [
                "cargo test --target-dir ..\\Handshake_Artifacts\\handshake-cargo-target --manifest-path src/backend/handshake_core/Cargo.toml --features app-runtime,test-utils,surreal-test-support,os-keychain --test model_lane_promotion_surreal_tests model_lane_promotion_appends_eventledger_and_replays_decision -- --exact",
                "cargo test --target-dir ..\\Handshake_Artifacts\\handshake-cargo-target --manifest-path src/backend/handshake_core/Cargo.toml --features app-runtime,test-utils,surreal-test-support,os-keychain --test model_lane_promotion_surreal_tests model_lane_promotion_rejects_stale_base_schema_mismatch_and_direct_mutation -- --exact",
                "cargo test --target-dir ..\\Handshake_Artifacts\\handshake-cargo-target --manifest-path src/backend/handshake_core/Cargo.toml --features app-runtime,test-utils,surreal-test-support,os-keychain --test model_lane_promotion_surreal_tests model_lane_promotion_reordered_inputs_keep_same_decision_hash -- --exact",
                "cargo test --target-dir ..\\Handshake_Artifacts\\handshake-cargo-target --manifest-path src/backend/handshake_core/Cargo.toml --features test-utils --test user_manual_behavior_coverage_tests user_manual_names_only_surfaces_that_exist_in_compiled_product_code -- --exact"
            ],
            "hardening": [
                "final_state",
                "typed_message_routing",
                "db_derived_crdt_current_state",
                "exact_promotion_decision_and_artifact_binding",
                "phantom_input_ref_denial"
            ],
            "manual_version": USER_MANUAL_VERSION,
        }))
        .expect("model lane promotion tool serializes"),
    );
    tools.push(UserManualToolEntry {
        tool_id: "worktree_model_lane_live_surreal_tests".into(),
        page_id: None,
        name: "Dexterity promotion decision runtime proof".into(),
        status: "wired".into(),
        ipc_channel: None,
        tauri_command: None,
        cli_flag: Some(
            "cargo test --target-dir ..\\Handshake_Artifacts\\handshake-cargo-target --manifest-path src/backend/handshake_core/Cargo.toml --features app-runtime,test-utils,surreal-test-support,os-keychain --test model_lane_promotion_surreal_tests".into(),
        ),
        http_route: None,
        http_method: String::new(),
        description:
            "Exact Rust proof targets for Dexterity routing policies and advisory-to-authority promotion decisions."
                .into(),
        expected_input:
            "An IsolatedSurrealTestStore rooted under HANDSHAKE_SURREAL_TEST_STORE_ROOT; test-utils feature enabled; advisory ModelLaneMessage rows with CRDT refs."
                .into(),
        expected_output:
            "EventLedger-backed ModelLanePromotionDecision rows, replay ordered by event_ledger_seq, typed approved/denied state_history plus final_state, DB-derived CRDT base/state-vector denials, schema and aggregate-version denials, phantom input-ref denial, exact promotion_decision_id and promoted artifact binding, direct authority mutation rejection, duplicate idempotency conflict, typed message routing, and canonical decision hash stable across reordered input refs."
                .into(),
        schema_fields: vec![
            "ModelLaneRoutingPolicy".into(),
            "ModelLaneRoutingMetadata".into(),
            "ModelLanePromotionDecision".into(),
            "NewModelLanePromotionDecision".into(),
            "hsk.model_lane_promotion_decision@1".into(),
            "model_lane_promotion_decision".into(),
            "local_first".into(),
            "cloud_review".into(),
            "cloud_plan_local_execute".into(),
            "parallel_debate".into(),
            "validator_lane".into(),
            "operator_lane".into(),
            "input_refs".into(),
            "selected_input_refs".into(),
            "rejected_input_refs".into(),
            "target_role".into(),
            "target_session".into(),
            "correlation_id".into(),
            "requires_ack".into(),
            "ack_for".into(),
            "canonical_hash_basis".into(),
            "canonical_decision_hash".into(),
            "final_state".into(),
            "expected_event_ledger_version".into(),
            "current_event_ledger_version".into(),
            "base_snapshot_ref".into(),
            "current_base_snapshot_ref".into(),
            "state_vector".into(),
            "current_state_vector".into(),
            "schema_id".into(),
            "promotion_decision_id".into(),
            "promotion_gate_ref".into(),
            "promotion_receipt_ref".into(),
            "promoted_artifact_ref".into(),
            "promoted_artifact_sha256".into(),
            "promoted_artifact_version".into(),
            "event_ledger_seq".into(),
            "Flight Recorder".into(),
            "EventLedger".into(),
            "internal_diagnostics".into(),
            "Palmistry".into(),
        ],
        common_errors: vec![
            "AggregateVersionMismatch".into(),
            "SchemaMismatch".into(),
            "StaleBase".into(),
            "StaleStateVector".into(),
            "InputRefMismatch".into(),
            "DirectAuthorityMutation".into(),
            "MissingPromotionAuthority".into(),
            "MissingPromotedArtifactBinding".into(),
            "Promoted ModelLaneMessage without approved PromotionGate resolution".into(),
            "idempotency conflict".into(),
        ],
        recovery_steps: vec![
            "Replay promotion decisions by run_id with ModelLaneStore::replay_promotion_decisions and compare event_ledger_seq to kernel_event_ledger. An integrity error means that a recorded decision is missing or differs from its receipt; it does not mean that the run has no decisions.".into(),
            "For stale CRDT denials, inspect the selected advisory ModelLaneMessage rows because current_base_snapshot_ref/current_state_vector are DB-derived, then request promotion again with a new idempotency_key.".into(),
            "For schema denials, compare schema_id to model_lane_schema_registry before retry.".into(),
            "For aggregate version denials, read the current kernel_event_ledger aggregate version and rebuild the decision input.".into(),
            "For input-ref denials, verify every model-lane-message:// ref exists in the same run, is advisory or promotion_candidate, and carries selected CRDT state.".into(),
            "Never write ModelLaneAuthority::Promoted directly; first record an approved ModelLanePromotionDecision with matching promotion_decision_id, promotion_gate_ref, promotion_receipt_ref, promoted_artifact_ref, promoted_artifact_sha256, and promoted_artifact_version.".into(),
            "For HBR-INT-009, inspect Flight Recorder/EventLedger rows; internal_diagnostics is WIRED through the native producer and Problems projection, and Palmistry is WIRED as a local watcher: the app starts it and it keeps freeze and crash records on this computer, and \
                 Handshake imports the signed reports of freezes and crashes while its watcher is connected.".into(),
        ],
        origin: "wp1_model_lane".into(),
        content_hash: model_lane_promotion_tool_hash,
        manual_version: USER_MANUAL_VERSION.into(),
    });

    let model_lane_context_bundle_tool_hash = sha256_hex(
        &serde_json::to_string(&json!({
            "id": "worktree_model_lane_live_surreal_tests",
            "name": "Dexterity ContextBundle handoff runtime proof",
            "status": "wired",
            "cli_flag": "cargo test --target-dir ..\\Handshake_Artifacts\\handshake-cargo-target --manifest-path src/backend/handshake_core/Cargo.toml --features test-utils,surreal-test-support --test model_lane_context_bundle_surreal_tests",
            "exact_commands": [
                "cargo test --target-dir ..\\Handshake_Artifacts\\handshake-cargo-target --manifest-path src/backend/handshake_core/Cargo.toml --features test-utils,surreal-test-support --test model_lane_context_bundle_surreal_tests model_lane_context_bundle_persists_selection_state_and_replays -- --exact",
                "cargo test --target-dir ..\\Handshake_Artifacts\\handshake-cargo-target --manifest-path src/backend/handshake_core/Cargo.toml --features test-utils,surreal-test-support --test model_lane_context_bundle_surreal_tests model_lane_context_bundle_missing_artifact_ref_fails_closed -- --exact",
                "cargo test --target-dir ..\\Handshake_Artifacts\\handshake-cargo-target --manifest-path src/backend/handshake_core/Cargo.toml --features test-utils,surreal-test-support --test model_lane_context_bundle_surreal_tests model_lane_context_bundle_crdt_state_vector_and_loom_refs_are_replayable -- --exact",
                "cargo test --target-dir ..\\Handshake_Artifacts\\handshake-cargo-target --manifest-path src/backend/handshake_core/Cargo.toml --features test-utils --test user_manual_behavior_coverage_tests user_manual_names_only_surfaces_that_exist_in_compiled_product_code -- --exact"
            ],
            "hardening": [
                "artifact_binding_authority_table",
                "dedicated_surrealdb_handoff_table",
                "eventledger_artifact_stored",
                "eventledger_context_bundle_recorded",
                "source_message_artifact_ref_hash_match",
                "artifact_binding_hash_match",
                "downstream_lane_consumption",
                "coordinator_adapter_invocation",
                "kernel_context_bundle_v1_identity",
                "selected_rejected_unresolved_superseded_replay",
                "crdt_update_bytes_ref_state_vector_base_snapshot",
                "yjs_compatible_replay_metadata",
                "loom_flight_recorder_evidence",
                "fems_memory_pack_cloud_safe",
                "fems_local_only_cloud_rejection",
                "hidden_projection_ref_rejection",
                "normalized_hidden_memory_uri_rejection",
                "bounded_loom_and_memory_refs"
            ],
            "manual_version": USER_MANUAL_VERSION,
        }))
        .expect("model lane ContextBundle tool serializes"),
    );
    tools.push(UserManualToolEntry {
        tool_id: "worktree_model_lane_live_surreal_tests".into(),
        page_id: None,
        name: "Dexterity ContextBundle handoff runtime proof".into(),
        status: "wired".into(),
        ipc_channel: None,
        tauri_command: None,
        cli_flag: Some(
            "cargo test --target-dir ..\\Handshake_Artifacts\\handshake-cargo-target --manifest-path src/backend/handshake_core/Cargo.toml --features test-utils,surreal-test-support --test model_lane_context_bundle_surreal_tests".into(),
        ),
        http_route: None,
        http_method: String::new(),
        description:
            "Exact Rust proof targets for Dexterity model-to-model ContextBundle handoff persistence with artifact binding, downstream replay, CRDT/Loom/FEMS binding, and fail-closed artifact refs."
                .into(),
        expected_input:
            "An IsolatedSurrealTestStore rooted under HANDSHAKE_SURREAL_TEST_STORE_ROOT; test-utils feature enabled; ModelLaneStore::new_scoped with server-derived exact owner_account_id/actor_principal_id/authenticated_session_id/access_space_id/workspace_id authority; source ModelLaneMessage rows with replayable payload refs; NewModelLaneContextBundleArtifactBinding rows whose payload_json sha256 equals artifact_sha256/content_hash; downstream_lane_id; work_packet_id; micro_task_id; task_board_id; explicit reviewed MemoryPack refs for cloud lanes."
                .into(),
        expected_output:
            "EventLedger-backed ModelLaneContextBundleArtifactBindingRecord and ModelLaneContextBundleHandoff rows, exact five-field resource scope retained on ContextBundle and derived artifact refs, SQL plus post-decode default-deny across owner/Principal/authenticated session/AccessSpace/workspace switches, ARTIFACT_STORED payload stamping, model_lane_context_bundle_artifacts authority rows with artifact_manifest_ref/artifact_payload_ref/payload_json/artifact_binding_hash, replay ordered by event_ledger_seq for one context_bundle_id, downstream-only ModelLaneDownstreamContextBundle consumption through ModelLaneStore::consume_context_bundle_for_downstream and SwarmCoordinator::context_bundle_for_downstream_lane, SwarmCoordinator::invoke_downstream_context_bundle adapter invocation, to_kernel_context_bundle conversion with ContextBundle V1 CTX-<hash> identity, selected/rejected/unresolved/superseded selection states, schema registry rows hsk.model_lane_context_bundle_artifact@1 and hsk.model_lane_context_bundle_handoff@1, fail-closed missing source and artifact_ref/artifact_sha256/content_hash mismatch against ArtifactStore/EventLedger authority, cloud-safe FEMS MemoryPack enforcement, local_only_context cloud rejection, review_status reviewed, operator_reviewed, or validator_reviewed, hidden provider/session memory rejection including projection_ref and normalized hidden-memory URI checks, memory_pack_refs exceeds bounded FEMS limit, canonical append-only embedded SurrealDB/EventLedger CRDT state_vector/base_snapshot_ref/update_bytes_ref validation with Yjs-compatible format yjs_update_v1 only, exact replay_metadata replay_order_key/dependency_update_ids/schema_version parity with the persisted update, forged replay metadata producing no handoff row, full crdt_authority_binding parity, exact promotion/validation refs, null advisory promotion receipt, materialized_projection_hash verification, Loom event_ledger_evidence_ref and flight_recorder_evidence_ref replay, loom_refs exceeds bounded limit, duplicate idempotency returning the original context_bundle_hash, and manual parity."
                .into(),
        schema_fields: vec![
            "ModelLaneContextBundleArtifactBindingRecord".into(),
            "NewModelLaneContextBundleArtifactBinding".into(),
            "ModelLaneContextBundleHandoffRecord".into(),
            "NewModelLaneContextBundleHandoff".into(),
            "ModelLaneDownstreamContextBundle".into(),
            "ModelLaneCrdtHandoffMetadata".into(),
            "ModelLaneLoomHandoffRef".into(),
            "ModelLaneMemoryPackHandoffRef".into(),
            "hsk.model_lane_context_bundle_artifact@1".into(),
            "hsk.model_lane_context_bundle_handoff@1".into(),
            "model_lane_context_bundle_artifacts".into(),
            "model_lane_context_bundle_handoff".into(),
            "context_bundle_id".into(),
            "context_bundle_hash".into(),
            "artifact_binding_hash".into(),
            "artifact_manifest_ref".into(),
            "artifact_payload_ref".into(),
            "payload_json".into(),
            "downstream_lane_id".into(),
            "SwarmCoordinator::invoke_downstream_context_bundle".into(),
            "ModelAdapterRequest".into(),
            "source_message_id".into(),
            "artifact_ref".into(),
            "artifact_sha256".into(),
            "content_hash".into(),
            "work_packet_id".into(),
            "micro_task_id".into(),
            "task_board_id".into(),
            "owner_account_id".into(),
            "actor_principal_id".into(),
            "authenticated_session_id".into(),
            "access_space_id".into(),
            "to_kernel_context_bundle".into(),
            "CTX-<hash>".into(),
            "selected".into(),
            "rejected".into(),
            "unresolved".into(),
            "superseded".into(),
            "schema_id".into(),
            "document_id".into(),
            "workspace_id".into(),
            "actor_id".into(),
            "actor_kind".into(),
            "lane_id".into(),
            "crdt_site_id".into(),
            "update_seq".into(),
            "update_bytes_ref".into(),
            "update_sha256".into(),
            "state_vector".into(),
            "base_snapshot_ref".into(),
            "materialized_projection_hash".into(),
            "replay_metadata".into(),
            "replay_order_key".into(),
            "dependency_update_ids".into(),
            "schema_version".into(),
            "yjs_update_v1".into(),
            "promotion_gate_ref".into(),
            "validation_runner_ref".into(),
            "authority_effect".into(),
            "loom_refs".into(),
            "event_ledger_evidence_ref".into(),
            "flight_recorder_evidence_ref".into(),
            "memory_pack_ref".into(),
            "memory_pack_hash".into(),
            "scope_tag".into(),
            "review_status".into(),
            "cloud_safe".into(),
            "classification".into(),
            "projection_ref".into(),
            "Flight Recorder".into(),
            "EventLedger".into(),
            "internal_diagnostics".into(),
            "Palmistry".into(),
        ],
        common_errors: vec![
            "artifact binding must exist before context handoff".into(),
            "artifact_payload_ref must match artifact_ref".into(),
            "payload_json sha256 must match content_hash".into(),
            "source_message_id is not replayable".into(),
            "handoff.artifact_ref must match source.payload_ref".into(),
            "handoff.artifact_sha256 must match source.payload_sha256".into(),
            "handoff.content_hash must match source.payload_sha256".into(),
            "handoff artifact hash must match ArtifactStore/EventLedger authority".into(),
            "downstream_lane_id is required".into(),
            "work_packet_id is required".into(),
            "micro_task_id is required".into(),
            "task_board_id is required".into(),
            "cloud downstream handoff requires every MemoryPack ref to be cloud_safe".into(),
            "cloud downstream handoff cannot use local_only_context MemoryPack refs".into(),
            "MemoryPack handoff cannot use hidden provider/session memory as authority".into(),
            "MemoryPack handoff projection_ref cannot use hidden provider/session memory as authority".into(),
            "MemoryPack review_status must be reviewed, operator_reviewed, or validator_reviewed".into(),
            "memory_pack_refs exceeds bounded FEMS limit".into(),
            "CRDT ModelLaneMessage handoff requires crdt_payload metadata".into(),
            "crdt_payload.update_bytes_ref must match source.crdt_update_ref".into(),
            "crdt_payload.replay_metadata must declare Yjs-compatible format yjs_update_v1".into(),
            "crdt_payload.replay_metadata must exactly match persisted replay_order_key, dependency_update_ids, and schema_version".into(),
            "crdt_payload.authority_effect must be advisory_only before promotion".into(),
            "loom_refs exceeds bounded limit".into(),
            "idempotency conflict".into(),
            "missing or mismatched exact resource scope is default-denied".into(),
        ],
        recovery_steps: vec![
            "Recover artifact authority first with ModelLaneStore::record_context_bundle_artifact_binding and verify model_lane_context_bundle_artifacts.payload_json hashes to artifact_sha256/content_hash.".into(),
            "Replay handoffs with ModelLaneStore::replay_context_bundle_handoffs(run_id, context_bundle_id) and compare event_ledger_seq to kernel_event_ledger.".into(),
            "For downstream recovery, call ModelLaneStore::consume_context_bundle_for_downstream or SwarmCoordinator::context_bundle_for_downstream_lane, convert ModelLaneDownstreamContextBundle with to_kernel_context_bundle, and verify the kernel ContextBundle id follows CTX-<hash>.".into(),
            "For runtime model invocation, call SwarmCoordinator::invoke_downstream_context_bundle so the adapter receives ModelAdapterRequest.context_bundle from embedded SurrealDB/EventLedger replay.".into(),
            "For missing source failures, record the source ModelLaneMessage first and retry with a new idempotency_key.".into(),
            "For artifact failures, copy artifact_ref/artifact_sha256/content_hash from the source ModelLaneMessage row instead of trusting caller memory.".into(),
            "For scope denial, restore the original server-derived owner/Principal/authenticated session/AccessSpace/workspace context; never copy or retarget scope fields from a payload or foreign row.".into(),
            "For cloud handoff failures, use explicit reviewed MemoryPack refs with memory_pack_hash, scope_tag, classification, projection_ref, evidence_ref, cloud_safe = true, and classification other than local_only_context.".into(),
            "For CRDT failures, copy update_bytes_ref, state_vector, and base_snapshot_ref from the source ModelLaneMessage CRDT fields and keep authority_effect = advisory_only until PromotionGate approval.".into(),
            "For Loom failures, include workspace/block refs plus EventLedger and Flight Recorder evidence refs before retry.".into(),
            "For HBR-INT-009, inspect EventLedger rows and Flight Recorder evidence refs; direct Flight Recorder event emission is DEFERRED-with-reason to MT-008, internal_diagnostics is WIRED through the native producer and Problems projection, and Palmistry is WIRED as a local watcher: the app starts it and it keeps freeze and crash records on this computer, and \
                 Handshake imports the signed reports of freezes and crashes while its watcher is connected.".into(),
        ],
        origin: "wp1_model_lane".into(),
        content_hash: model_lane_context_bundle_tool_hash,
        manual_version: USER_MANUAL_VERSION.into(),
    });

    let cloud_model_lane_policy_tool_hash = sha256_hex(
        &serde_json::to_string(&json!({
            "id": "cloud_model_lane_policy_surreal_tests",
            "name": "Dexterity cloud ProjectionPlan and ConsentReceipt runtime proof",
            "status": "wired",
            "cli_flag": "cargo test --locked -j 1 --target-dir ..\\Handshake_Artifacts\\handshake-cargo-target --manifest-path src/backend/handshake_core/Cargo.toml --features test-utils,surreal-test-support --test cloud_model_lane_policy_surreal_tests",
            "exact_commands": [
                "cargo test --locked -j 1 --target-dir ..\\Handshake_Artifacts\\handshake-cargo-target --manifest-path src/backend/handshake_core/Cargo.toml --features test-utils,surreal-test-support --test cloud_model_lane_policy_surreal_tests cloud_projection_and_consent_receipts_persist_and_replay -- --exact --nocapture",
                "cargo test --locked -j 1 --target-dir ..\\Handshake_Artifacts\\handshake-cargo-target --manifest-path src/backend/handshake_core/Cargo.toml --features test-utils,surreal-test-support --test cloud_model_lane_policy_surreal_tests cloud_lane_rejects_missing_expired_mismatched_revoked_and_unscoped_consent_before_provider_call -- --exact --nocapture",
                "cargo test --locked -j 1 --target-dir ..\\Handshake_Artifacts\\handshake-cargo-target --manifest-path src/backend/handshake_core/Cargo.toml --features test-utils,surreal-test-support --test cloud_model_lane_policy_surreal_tests cloud_consent_revocation_and_context_switch_cancel_covered_lanes_with_eventledger_evidence -- --exact --nocapture",
                "cargo test --locked -j 1 --target-dir ..\\Handshake_Artifacts\\handshake-cargo-target --manifest-path src/backend/handshake_core/Cargo.toml --features test-utils,surreal-test-support --test cloud_model_lane_policy_surreal_tests cloud_http_launch_enforces_cross_account_and_delegated_audience_scope -- --exact --nocapture",
                "cargo test --target-dir ..\\Handshake_Artifacts\\handshake-cargo-target --manifest-path src/backend/handshake_core/Cargo.toml --features test-utils --test user_manual_behavior_coverage_tests user_manual_names_only_surfaces_that_exist_in_compiled_product_code -- --exact"
            ],
            "hardening": [
                "durable_projection_plan_table",
                "durable_consent_receipt_table",
                "eventledger_denial_rows",
                "pre_factory_provider_suppression",
                "cx_mm_007_consent_status",
                "revocation_cancels_covered_lanes",
                "advisory_until_promotion"
            ],
            "manual_version": USER_MANUAL_VERSION,
        }))
        .expect("cloud model-lane policy tool serializes"),
    );
    tools.push(UserManualToolEntry {
        tool_id: "cloud_model_lane_policy_surreal_tests".into(),
        page_id: None,
        name: "Dexterity cloud ProjectionPlan and ConsentReceipt runtime proof".into(),
        status: "wired".into(),
        ipc_channel: None,
        tauri_command: None,
        cli_flag: Some(
            "cargo test --locked -j 1 --target-dir ..\\Handshake_Artifacts\\handshake-cargo-target --manifest-path src/backend/handshake_core/Cargo.toml --features test-utils,surreal-test-support --test cloud_model_lane_policy_surreal_tests".into(),
        ),
        http_route: None,
        http_method: String::new(),
        description:
            "Exact Rust proof targets for Dexterity cloud ProjectionPlan/ConsentReceipt persistence, CX-MM-007 denial evidence, pre-factory provider suppression, advisory cloud outputs, and revocation cancellation."
                .into(),
        expected_input:
            "An isolated embedded SurrealDB namespace/database; test-utils and surreal-test-support features; generated inert BYOK identifiers; deterministic no-egress provider recorder; NewModelLaneCloudProjectionPlan and NewModelLaneCloudConsentReceipt rows; cloud ModelLane rows with projection_plan_ref and consent_receipt_ref; revoked receipt id for cancellation proof."
                .into(),
        expected_output:
            "EventLedger-backed ModelLaneCloudProjectionPlanRecord and ModelLaneCloudConsentReceiptRecord rows in embedded SurrealDB model_lane_cloud_authority and model_lane_cloud_event_ledger, with no embedded SurrealDB/embedded SurrealDB fallback; replay through ModelLaneStore::replay_cloud_consent_authority; missing/expired/mismatched/revoked consent rejected with CX-MM-007 before provider call; revocation cancels durable covered lanes with failstate_code CX-MM-007 and terminal SurrealDB EventLedger evidence."
                .into(),
        schema_fields: vec![
            "NewModelLaneCloudProjectionPlan".into(),
            "ModelLaneCloudProjectionPlanRecord".into(),
            "NewModelLaneCloudConsentReceipt".into(),
            "ModelLaneCloudConsentReceiptRecord".into(),
            "ModelLaneCloudConsentAuthorityReplay".into(),
            "ModelLaneStore::record_cloud_projection_plan".into(),
            "ModelLaneStore::record_cloud_consent_receipt".into(),
            "ModelLaneStore::replay_cloud_consent_authority".into(),
            "ModelLaneStore::preflight_cloud_spawn_request".into(),
            "SwarmCoordinator::revoke_cloud_consent_receipt".into(),
            "hsk.model_lane_cloud_projection_plan@2".into(),
            "hsk.model_lane_cloud_consent_receipt@2".into(),
            "hsk.model_lane_cloud_consent_denial@1".into(),
            "model_lane_cloud_authority".into(),
            "model_lane_cloud_event_ledger".into(),
            "model_lane_cloud_consent_denial".into(),
            "model_lane_terminal".into(),
            "CX-MM-007".into(),
            "consent_status".into(),
            "provider_call_attempted".into(),
            "projection_plan_hash".into(),
            "scope_hash".into(),
            "retention_policy".into(),
            "export_posture".into(),
            "fan_out_targets".into(),
            "redaction_policy_ref".into(),
            "user_manual_behavior_ref".into(),
            "Flight Recorder".into(),
            "EventLedger".into(),
            "internal_diagnostics".into(),
            "Palmistry".into(),
        ],
        common_errors: vec![
            "ProjectionPlan is not durable".into(),
            "ConsentReceipt is not durable".into(),
            "ConsentReceipt validity window is not current".into(),
            "ConsentReceipt is revoked".into(),
            "ConsentReceipt <id> belongs to an earlier login; give the consent again in this login".into(),
            "ConsentReceipt policy fields must match ProjectionPlan scope, retention, export, and fan-out".into(),
            "cloud lane launch denied before provider call".into(),
            "Promoted ModelLaneMessage requires approved PromotionGate resolution".into(),
            "source_artifact_refs cannot use hidden provider/session memory".into(),
            "idempotency conflict".into(),
        ],
        recovery_steps: vec![
            "Record or replay the ProjectionPlan with ModelLaneStore::record_cloud_projection_plan, then compare projection_plan_hash and event_ledger_seq to model_lane_cloud_event_ledger.".into(),
            "Record or replay the ConsentReceipt with ModelLaneStore::record_cloud_consent_receipt. For single_lane verify projection_plan_hash/run_id/lane_id/model_session_id/provider_kind/requested_model_id/scope_hash/retention/export/fan_out_targets; for single_run verify projection_plan_hash/run_id/scope_hash/target_bindings/retention/export/fan_out_targets and confirm that exactly one target binding equals the lane.".into(),
            "For CX-MM-007 denials, inspect model_lane_cloud_consent_denial payloads and confirm provider_call_attempted = false before retrying with a new valid receipt.".into(),
            "For revocations, call SwarmCoordinator::revoke_cloud_consent_receipt and replay the affected run to confirm Cancelled lanes with failstate_code CX-MM-007.".into(),
            "For a consent of an earlier login, record a new ProjectionPlan and ConsentReceipt in the present login, then start the Official CLI again.".into(),
            "For cloud outputs, keep ModelLaneAuthority::Advisory until a PromotionGate decision exists; never write ModelLaneAuthority::Promoted directly.".into(),
            "For HBR-INT-009, inspect EventLedger rows; direct Flight Recorder event emission is DEFERRED-with-reason to FR-EVT-CLOUD wiring, internal_diagnostics is WIRED through the native producer and Problems projection, and Palmistry is WIRED as a local watcher: the app starts it and it keeps freeze and crash records on this computer, and \
                 Handshake imports the signed reports of freezes and crashes while its watcher is connected.".into(),
        ],
        origin: "wp1_model_lane".into(),
        content_hash: cloud_model_lane_policy_tool_hash,
        manual_version: USER_MANUAL_VERSION.into(),
    });

    let cloud_consent_scope_tool_hash = sha256_hex(
        &serde_json::to_string(&json!({
            "id": "model_lane_cloud_consent_scope_surreal_tests",
            "name": "Cloud consent exact ResourceScope privacy proof",
            "status": "wired",
            "cli_flag": "cargo test --locked -j 1 --target-dir ..\\Handshake_Artifacts\\handshake-cargo-target --manifest-path src/backend/handshake_core/Cargo.toml --features test-utils,surreal-test-support --test knowledge_crdt_proposal_surreal_tests consent_scope::two_accounts_cannot_read_or_reuse_each_others_cloud_consent_authority -- --exact",
            "test_names": [
                "two_accounts_cannot_read_or_reuse_each_others_cloud_consent_authority"
            ],
            "manual_version": USER_MANUAL_VERSION,
        }))
        .expect("cloud consent exact-scope tool serializes"),
    );
    tools.push(UserManualToolEntry {
        tool_id: "model_lane_cloud_consent_scope_surreal_tests".into(),
        page_id: None,
        name: "Cloud consent exact ResourceScope privacy proof".into(),
        status: "wired".into(),
        ipc_channel: None,
        tauri_command: None,
        cli_flag: Some(
            "cargo test --locked -j 1 --target-dir ..\\Handshake_Artifacts\\handshake-cargo-target --manifest-path src/backend/handshake_core/Cargo.toml --features test-utils,surreal-test-support --test knowledge_crdt_proposal_surreal_tests consent_scope::two_accounts_cannot_read_or_reuse_each_others_cloud_consent_authority -- --exact".into(),
        ),
        http_route: None,
        http_method: String::new(),
        description:
            "Embedded-SurrealDB privacy proof that one account can neither read nor reuse the cloud ProjectionPlan and ConsentReceipt of another account."
                .into(),
        expected_input:
            "An isolated embedded SurrealDB namespace/database; test-utils and surreal-test-support features; two accounts with their own session, AccessSpace and workspace; no provider is called."
                .into(),
        expected_output:
            "two_accounts_cannot_read_or_reuse_each_others_cloud_consent_authority: the first account stores a plan and a receipt; the second account's replay of the same run shows no rows, and its receipt on that plan is refused with CX-MM-007."
                .into(),
        schema_fields: vec![
            "owner_account_id".into(),
            "actor_principal_id".into(),
            "authenticated_session_id".into(),
            "access_space_id".into(),
            "workspace_id".into(),
            "AccountBoundAuthority".into(),
            "RESOURCE_SCOPE_MISMATCH".into(),
            "CX-MM-007".into(),
        ],
        common_errors: vec![
            "RESOURCE_SCOPE_REQUIRED".into(),
            "RESOURCE_SCOPE_MISMATCH".into(),
            "RESOURCE_SCOPE_UNATTRIBUTED".into(),
            "RESOURCE_SCOPE_OWNER_MISMATCH".into(),
            "CX-MM-007".into(),
        ],
        recovery_steps: vec![
            "Re-enter through the scoped product router with the original server-derived account, Principal, authenticated session, AccessSpace, and workspace; never copy scope fields from a client payload or foreign row.".into(),
            "For legacy NULL-owner rows, mint a fresh ProjectionPlan and ConsentReceipt through the account-scoped production path; legacy-unattributed authority cannot be promoted into account launch authority.".into(),
            "Missing or mismatched exact-scope boundary requests intentionally create no denial row because scope validation precedes resource existence disclosure; after exact-scope authorization, inspect the five-dimension-attributed model_lane_cloud_consent_denial row for consent-policy failures.".into(),
        ],
        origin: "wp1_model_lane".into(),
        content_hash: cloud_consent_scope_tool_hash,
        manual_version: USER_MANUAL_VERSION.into(),
    });

    let model_lane_recovery_tool_hash = sha256_hex(
        &serde_json::to_string(&json!({
            "id": "worktree_model_lane_live_surreal_tests",
            "name": "Dexterity recovery and replay runtime proof",
            "status": "wired",
            "cli_flag": "cargo test --target-dir ..\\Handshake_Artifacts\\handshake-cargo-target --manifest-path src/backend/handshake_core/Cargo.toml --features test-utils,surreal-test-support --test model_lane_recovery_surreal_tests",
            "exact_commands": [
                "cargo test --target-dir ..\\Handshake_Artifacts\\handshake-cargo-target --manifest-path src/backend/handshake_core/Cargo.toml --features test-utils,surreal-test-support --test model_lane_recovery_surreal_tests recovery_replays_checkpoint_events_leases_diagnostics_and_mt_status_after_restart -- --exact",
                "cargo test --target-dir ..\\Handshake_Artifacts\\handshake-cargo-target --manifest-path src/backend/handshake_core/Cargo.toml --features test-utils,surreal-test-support --test model_lane_recovery_surreal_tests recovery_bounds_returned_replay_but_reconciles_current_leases_and_forward_messages -- --exact",
                "cargo test --target-dir ..\\Handshake_Artifacts\\handshake-cargo-target --manifest-path src/backend/handshake_core/Cargo.toml --features test-utils,surreal-test-support --test model_lane_recovery_surreal_tests recovery_rejects_cross_stream_checkpoint_and_event_sequence_gap_without_mutation -- --exact",
                "cargo test --target-dir ..\\Handshake_Artifacts\\handshake-cargo-target --manifest-path src/backend/handshake_core/Cargo.toml --features test-utils,surreal-test-support --test model_lane_recovery_surreal_tests recovery_rejects_checkpoint_projection_and_receipt_corruption_at_boot_and_direct_read -- --exact",
                "cargo test --target-dir ..\\Handshake_Artifacts\\handshake-cargo-target --manifest-path src/backend/handshake_core/Cargo.toml --features test-utils,surreal-test-support --test model_lane_recovery_surreal_tests recovery_diagnostic_posture_rejects_missing_and_fr_only_but_preserves_reason_states -- --exact",
                "cargo test --target-dir ..\\Handshake_Artifacts\\handshake-cargo-target --manifest-path src/backend/handshake_core/Cargo.toml --features test-utils,surreal-test-support --test model_lane_recovery_surreal_tests recovery_rejects_missing_open_payload_and_late_repair_at_the_original_checkpoint -- --exact",
                "cargo test --target-dir ..\\Handshake_Artifacts\\handshake-cargo-target --manifest-path src/backend/handshake_core/Cargo.toml --features test-utils,surreal-test-support --test model_lane_recovery_surreal_tests recovery_rejects_stale_crdt_admission_and_in_bound_recovery_event -- --exact",
                "cargo test --target-dir ..\\Handshake_Artifacts\\handshake-cargo-target --manifest-path src/backend/handshake_core/Cargo.toml --features test-utils,surreal-test-support --test model_lane_recovery_surreal_tests recovery_checkpoint_rejects_stale_true_head_and_event_idempotency_conflict_without_mutation -- --exact",
                "cargo test --target-dir ..\\Handshake_Artifacts\\handshake-cargo-target --manifest-path src/backend/handshake_core/Cargo.toml --features test-utils,surreal-test-support --test model_lane_recovery_surreal_tests recovery_children_and_ledger_receipts_preserve_all_five_scope_fields_and_navigation -- --exact",
                "cargo test --target-dir ..\\Handshake_Artifacts\\handshake-cargo-target --manifest-path src/backend/handshake_core/Cargo.toml --features app-runtime,test-utils,surreal-test-support --test model_lane_recovery_scope_api_surreal_tests composed_http_recovery_uses_authenticated_launch_and_preserves_get_state -- --exact",
                "cargo test --target-dir ..\\Handshake_Artifacts\\handshake-cargo-target --manifest-path src/backend/handshake_core/Cargo.toml --features test-utils,surreal-test-support --test model_lane_recovery_scope_api_surreal_tests recovery_denies_each_scope_mismatch_stale_revoked_and_incomplete_context -- --exact",
                "cargo test --target-dir ..\\Handshake_Artifacts\\handshake-cargo-target --manifest-path src/backend/handshake_core/Cargo.toml --features test-utils --test user_manual_behavior_coverage_tests user_manual_names_only_surfaces_that_exist_in_compiled_product_code -- --exact"
            ],
            "manual_version": USER_MANUAL_VERSION,
        }))
        .expect("model-lane recovery tool serializes"),
    );
    tools.push(UserManualToolEntry {
        tool_id: "worktree_model_lane_live_surreal_tests".into(),
        page_id: None,
        name: "Dexterity recovery and replay runtime proof".into(),
        status: "wired".into(),
        ipc_channel: None,
        tauri_command: None,
        cli_flag: Some(
            "cargo test --target-dir ..\\Handshake_Artifacts\\handshake-cargo-target --manifest-path src/backend/handshake_core/Cargo.toml --features test-utils,surreal-test-support --test model_lane_recovery_surreal_tests".into(),
        ),
        http_route: None,
        http_method: String::new(),
        description:
            "Exact Rust proof targets for Dexterity checkpoint/EventLedger recovery, lane leases, payload authority, CRDT stale-base rejection, MT runtime status restoration, and HBR-INT-009 diagnostic posture."
                .into(),
        expected_input:
            "An IsolatedSurrealTestStore rooted under HANDSHAKE_SURREAL_TEST_STORE_ROOT; test-utils feature enabled; ModelLaneRun/ModelLane/ModelLaneMessage rows; ArtifactStore context-bundle artifact bindings; recovery checkpoint/event/lease/diagnostic/MT-status rows."
                .into(),
        expected_output:
            "EventLedger-backed ModelLaneRecoveryCheckpointRecord, ModelLaneRecoveryEventRecord, ModelLaneLeaseRecord, ModelLaneDiagnosticTierStatusRecord, and ModelLaneMtRuntimeStatusRecord rows; checkpoint-bounded replay through ModelLaneStore::recover_run_after_restart; payload refs resolved through model_lane_context_bundle_artifacts plus kernel_event_ledger; CRDT base/state-vector validation; active versus expired lease classification from latest committed current lease authority without widening replay; durable CX-MM-009 orphan_detected events for expired leases including post-checkpoint leases; divergent idempotency rejected; CX-MM-006 and CX-MM-009 failure paths; Flight Recorder-only HBR-INT-009 evidence rejected; manual parity."
                .into(),
        schema_fields: vec![
            "NewModelLaneRecoveryCheckpoint".into(),
            "ModelLaneRecoveryCheckpointRecord".into(),
            "NewModelLaneRecoveryEvent".into(),
            "ModelLaneRecoveryEventRecord".into(),
            "NewModelLaneLease".into(),
            "ModelLaneLeaseRecord".into(),
            "NewModelLaneDiagnosticTierStatus".into(),
            "ModelLaneDiagnosticTierStatusRecord".into(),
            "NewModelLaneMtRuntimeStatus".into(),
            "ModelLaneMtRuntimeStatusRecord".into(),
            "ModelLaneStore::recover_run_after_restart".into(),
            "hsk.model_lane_recovery_checkpoint@1".into(),
            "hsk.model_lane_recovery_event@1".into(),
            "hsk.model_lane_lease@1".into(),
            "hsk.model_lane_diagnostic_tier@1".into(),
            "hsk.model_lane_mt_runtime_status@1".into(),
            "model_lane_recovery_checkpoints".into(),
            "model_lane_recovery_events".into(),
            "model_lane_leases".into(),
            "model_lane_diagnostic_tier_statuses".into(),
            "model_lane_mt_runtime_statuses".into(),
            "kernel_event_ledger".into(),
            "EventLedger".into(),
            "Flight Recorder".into(),
            "model_lane_context_bundle_artifacts".into(),
            "CX-MM-006".into(),
            "CX-MM-009".into(),
            "internal_diagnostics".into(),
            "Palmistry".into(),
        ],
        common_errors: vec![
            "missing_payload_authority".into(),
            "event_ledger_sequence_gap".into(),
            "stale_crdt_base".into(),
            "orphaned_subagent".into(),
            "idempotency conflict".into(),
            "FlightRecorder-only".into(),
        ],
        recovery_steps: vec![
            "Call ModelLaneStore::recover_run_after_restart(run_id) and inspect the checkpoint high-watermark plus recovery_events replay_order_seq.".into(),
            "For CX-MM-006, create or repair a model_lane_context_bundle_artifacts row whose artifact_ref/artifact_payload_ref matches the message payload ref and whose kernel_event_ledger row matches.".into(),
            "For stale CRDT, replay the advisory ModelLaneMessage CRDT base_snapshot_ref and state_vector before retrying recovery.".into(),
            "For orphaned subagents, compare the latest EventLedger-backed current lease authority and lease_expires_at_utc before takeover; do not widen checkpoint replay to discover post-checkpoint leases; use CX-MM-009 for unrecoverable orphan paths.".into(),
            "For HBR-INT-009, require EventLedger/Flight Recorder; internal_diagnostics is WIRED through the native producer and Problems projection, and Palmistry is WIRED as a local watcher: the app starts it and it keeps freeze and crash records on this computer, and \
                 Handshake imports the signed reports of freezes and crashes while its watcher is connected.".into(),
        ],
        origin: "wp1_model_lane".into(),
        content_hash: model_lane_recovery_tool_hash,
        manual_version: USER_MANUAL_VERSION.into(),
    });

    let swarm_lane_diagnostics_tool_hash = sha256_hex(
        &serde_json::to_string(&json!({
            "id": "swarm_lane_diagnostics_runtime_proof",
            "name": "Dexterity lane diagnostics runtime proof",
            "status": "wired",
            "http_routes": [
                "GET /swarm/model-lanes/diagnostics/latest",
                "GET /swarm/model-lanes/diagnostics/{run_id}"
            ],
            "cli_flag": "cargo test --target-dir ..\\Handshake_Artifacts\\handshake-cargo-target --manifest-path src/backend/handshake_core/Cargo.toml --features test-utils,surreal-test-support --test user_manual_behavior_coverage_tests",
            "exact_commands": [
                "cargo test --target-dir ..\\Handshake_Artifacts\\handshake-cargo-target --manifest-path src/backend/handshake_core/Cargo.toml --features test-utils,surreal-test-support --test model_lane_diagnostics_surreal_tests diagnostics_require_complete_hbr_posture_and_project_canonical_receipts -- --exact",
                "cargo test --target-dir ..\\Handshake_Artifacts\\handshake-cargo-target --manifest-path src/backend/handshake_core/Cargo.toml --features test-utils,surreal-test-support --test model_lane_diagnostics_surreal_tests diagnostics_route_requires_persisted_session_capability_and_workspace_grant -- --exact",
                "cargo test --target-dir ..\\Handshake_Artifacts\\handshake-cargo-target --manifest-path src/frontend/handshake_native_composition_tests/Cargo.toml --test test_swarm_lane_diagnostics_argus swarm_lane_diagnostics_argus_lists_filters_and_drills_down -- --exact",
                "cargo test --target-dir ..\\Handshake_Artifacts\\handshake-cargo-target --manifest-path src/frontend/handshake_native_composition_tests/Cargo.toml --test test_swarm_lane_diagnostics_argus swarm_lane_diagnostics_argus_rejects_missing_author_id_and_count_mismatch -- --exact",
                "cargo test --target-dir ..\\Handshake_Artifacts\\handshake-cargo-target --manifest-path src/backend/handshake_core/Cargo.toml --features test-utils,surreal-test-support --test user_manual_behavior_coverage_tests user_manual_names_only_surfaces_that_exist_in_compiled_product_code -- --exact",
                "$env:HANDSHAKE_ARGUS_LIVE_BACKEND_READY='1'; $env:HANDSHAKE_DIAGNOSTICS_DIR='<absolute-shared-diagnostics-dir>'; $env:HANDSHAKE_PROOF_ARTIFACT_DIR='<absolute-proof-root>'; $env:HANDSHAKE_MT008_ARGUS_PROOF_NONCE='<fresh-single-use-nonce>'; cargo test --target-dir ..\\Handshake_Artifacts\\handshake-cargo-target --manifest-path src/frontend/handshake_native/Cargo.toml --test test_argus_production_socket_live mt008_production_socket_diagnostics_scope_and_detached_capture -- --ignored --exact --test-threads=1"
            ],
            "manual_version": USER_MANUAL_VERSION,
        }))
        .expect("swarm lane diagnostics tool serializes"),
    );
    tools.push(UserManualToolEntry {
        tool_id: "swarm_lane_diagnostics_runtime_proof".into(),
        page_id: None,
        name: "Dexterity lane diagnostics runtime proof".into(),
        status: "wired".into(),
        ipc_channel: None,
        tauri_command: None,
        cli_flag: Some(
            "cargo test --target-dir ..\\Handshake_Artifacts\\handshake-cargo-target --manifest-path src/backend/handshake_core/Cargo.toml --features test-utils,surreal-test-support --test user_manual_behavior_coverage_tests".into(),
        ),
        http_route: Some("/swarm/model-lanes/diagnostics/latest".into()),
        http_method: "GET".into(),
        description:
            "Exact Rust proof targets for the Dexterity Lane Diagnostics native pane, backend diagnostics projection, module-tab and Settings paths, five-dimensional privacy scope and metadata-safe denial posture, docked/edge/main-while-detached/constrained-detached visual matrix, renderer/runtime scan, and HBR-INT-009 posture."
                .into(),
        expected_input:
            "An IsolatedSurrealTestStore rooted under HANDSHAKE_SURREAL_TEST_STORE_ROOT; test-utils feature enabled; ModelLaneRun/ModelLane/ModelLaneMessage rows; EventLedger rows; diagnostic tier and MT runtime status rows; native Rust app AccessKit/Argus harness. The ignored production-socket proof additionally requires a running Palmistry-ready handshake_core on 127.0.0.1:37501, HANDSHAKE_ARGUS_LIVE_BACKEND_READY=1, an absolute shared HANDSHAKE_DIAGNOSTICS_DIR, an absolute HANDSHAKE_PROOF_ARTIFACT_DIR, and a fresh single-use HANDSHAKE_MT008_ARGUS_PROOF_NONCE. That proof cannot pass yet, because it demands durable Argus receipts and those are not written yet."
                .into(),
        expected_output:
            "A native_swarm_lane_diagnostics projection from ModelLaneStore::diagnostics_projection; GET /swarm/model-lanes/diagnostics/latest and GET /swarm/model-lanes/diagnostics/{run_id}; stable AccessKit author IDs, each ending in .pane.<pane token>, for swarm-lane-diagnostics.surface, run/lane/message filters, payload and promotion drilldowns, visible active-account/Principal/session/AccessSpace/workspace backend-process-keyed fingerprint rows, explicit exact-scope visibility and metadata-safe denial posture. Fingerprints are stable only within one backend process, preventing offline guessing and persistent cross-run correlation. The production-socket proof publishes a nonce-scoped ten-file bundle: main.png, edge-empty.png, main-detached.png, popout.png, transcript_commitment.json, backend_commitment.json, provenance.json with typed action-id/method/window/target/evidence bindings, evidence_chain.json, visual_inspection.json, and renderer_error_scan.json. Raw scope identifiers remain absent from Argus transcript and capture-bound UI evidence. Lanes and messages remain linked to EventLedger, FlightRecorder, trace/span/link, CRDT, Locus/Loom/FEMS, context bundle, memory pack, artifact, HBR-INT-009 tier, and MT runtime status refs."
                .into(),
        schema_fields: vec![
            "ModelLaneDiagnosticsProjection".into(),
            "SwarmLaneDiagnosticsProjection".into(),
            "SwarmLaneDiagnosticsPaneFactory".into(),
            "SwarmLaneDiagnosticsClient".into(),
            "ModelLaneStore::diagnostics_projection".into(),
            "ModelLaneStore::latest_diagnostics_projection".into(),
            "native_swarm_lane_diagnostics".into(),
            "swarm-lane-diagnostics.surface".into(),
            "swarm-lane-diagnostics.filter.run".into(),
            "swarm-lane-diagnostics.filter.lane".into(),
            "swarm-lane-diagnostics.filter.message".into(),
            "swarm-lane-diagnostics.messages.empty".into(),
            "swarm-lane-diagnostics.privacy.visibility".into(),
            "swarm-lane-diagnostics.privacy.denial-posture".into(),
            "resource_scope.owner_account_fingerprint".into(),
            "resource_scope.actor_principal_fingerprint".into(),
            "resource_scope.authenticated_session_fingerprint".into(),
            "resource_scope.access_space_fingerprint".into(),
            "resource_scope.workspace_fingerprint".into(),
            "resource_scope.visibility".into(),
            "resource_scope.denial_posture".into(),
            "handshake.argus.mt008_visual_inspection@1".into(),
            "handshake.argus.renderer_runtime_error_scan@1".into(),
            "GET /swarm/model-lanes/diagnostics/latest".into(),
            "GET /swarm/model-lanes/diagnostics/{run_id}".into(),
            "kernel_event_ledger".into(),
            "EventLedger".into(),
            "model_lane_diagnostic_tier_statuses".into(),
            "model_lane_mt_runtime_statuses".into(),
            "FlightRecorder".into(),
            "Flight Recorder".into(),
            "internal_diagnostics".into(),
            "Palmistry".into(),
            "Locus".into(),
            "Loom".into(),
            "FEMS".into(),
        ],
        common_errors: vec![
            "projection_contract_mismatch".into(),
            "lane_message_count_mismatch".into(),
            "missing_stable_author_id".into(),
            "missing_payload_ref".into(),
            "missing_eventledger_evidence".into(),
            "missing_flightrecorder_correlation".into(),
            "missing_hbr_int_009_tier".into(),
            "schema_id_mismatch".into(),
            "missing_hbr_tier_state".into(),
            "missing_deferred_follow_up_ref".into(),
            "foreign_scope_metadata_leak".into(),
            "stale_or_reused_proof_nonce".into(),
            "missing_shared_diagnostics_ring".into(),
            "uncaught_renderer_or_runtime_error".into(),
            "incomplete_visual_state_matrix".into(),
        ],
        recovery_steps: vec![
            "If the pane shows swarm-lane-diagnostics.error, fetch GET /swarm/model-lanes/diagnostics/{run_id} and inspect the backend projection error first.".into(),
            "If lane/message counts disagree, replay ModelLaneStore::replay_run(run_id) and compare model_lanes.message_count with model_lane_messages rows.".into(),
            "If author IDs are missing, repair the native Rust pane row/drilldown construction before relying on Argus inspection.".into(),
            "If EventLedger or FlightRecorder refs are missing, repair the model lane event linkage instead of treating UI rows as authority.".into(),
            "If HBR posture is suspected to be FlightRecorder-only, run cargo test --target-dir ..\\Handshake_Artifacts\\handshake-cargo-target --manifest-path src/backend/handshake_core/Cargo.toml --features test-utils,surreal-test-support --test model_lane_diagnostics_surreal_tests diagnostics_require_complete_hbr_posture_and_project_canonical_receipts -- --exact before trusting the diagnostics pane; this test explicitly rejects FlightRecorder-only posture. This instruction is not a recorded passing verdict.".into(),
            "internal_diagnostics is WIRED through the native producer and Problems projection. Palmistry is WIRED as a local watcher: the app starts it and it keeps freeze and crash records on this computer, and \
                 Handshake imports the signed reports of freezes and crashes while its watcher is connected; do not silently skip HBR-INT-009.".into(),
            "The HBR-INT-009 envelope is emitted once per ModelLaneRun (run-level, coverage posture RUN_LEVEL_WIRED, proven by verify_model_lane_behavior_evidence against the run's durable records), not per behavior; a tier that is genuinely unavailable is recorded as NOT_APPLICABLE-with-reason or DEFERRED-with-reason with a follow_up_ref, never fabricated per behavior.".into(),
            "If the production-socket proof cannot start, first verify the embedded-SurrealDB-backed handshake_core is listening on 127.0.0.1:37501, Palmistry readiness is present, and HANDSHAKE_DIAGNOSTICS_DIR names the same absolute directory used by the backend and native child; do not replace this with a mock backend.".into(),
            "If proof publication rejects the nonce, set HANDSHAKE_MT008_ARGUS_PROOF_NONCE to a new single-use value and rerun the exact ignored test; never overwrite or reuse a published nonce-scoped bundle.".into(),
            "If renderer_error_scan.json reports any failed event, panic, panic_observed, or ring_publish_failed event, inspect that exact child process in the shared internal_diagnostics ring, remediate the runtime failure, and recapture all four visual states.".into(),
            "If privacy validation fails, compare the authorized backend resource_scope across owner_account_id, actor_principal_id, authenticated_session_id, access_space_id, and workspace_id; expose only backend-process-keyed opaque fingerprints plus visible denial posture in UI/provenance and rerun the raw-value HTTP/transcript plus encoded/decoded capture scans. Fingerprints are stable only for the backend process and must not be treated as persistent cross-run identifiers.".into(),
        ],
        origin: "wp1_model_lane".into(),
        content_hash: swarm_lane_diagnostics_tool_hash,
        manual_version: USER_MANUAL_VERSION.into(),
    });


    let model_lane_navigation_commands = [
        "cargo test --target-dir ..\\Handshake_Artifacts\\handshake-cargo-target --manifest-path src/backend/handshake_core/Cargo.toml --features test-utils,surreal-test-support --test model_lane_navigation_surreal_tests all_eight_navigation_surfaces_replay_after_same_namespace_restart -- --exact",
        "cargo test --target-dir ..\\Handshake_Artifacts\\handshake-cargo-target --manifest-path src/backend/handshake_core/Cargo.toml --features test-utils,surreal-test-support --test model_lane_navigation_api_surreal_tests real_axum_navigation_and_recovery_are_exact_scoped_absent_shaped_and_non_mutating -- --exact",
        "cargo test --target-dir ..\\Handshake_Artifacts\\handshake-cargo-target --manifest-path src/backend/handshake_core/Cargo.toml --features test-utils,surreal-test-support --test user_manual_api_tests model_lane_navigation_user_manual_entries_are_current -- --exact",
    ];
    let model_lane_navigation_tool_hash = sha256_hex(
        &serde_json::to_string(&json!({
            "id": "model_lane_navigation_api_tests",
            "name": "Dexterity ModelLane Backend Navigation",
            "status": "wired",
            "http_route": "/swarm/model-lanes/navigation/lookup",
            "http_method": "GET",
            "exact_commands": model_lane_navigation_commands,
            "manual_version": USER_MANUAL_VERSION,
        }))
        .expect("model lane navigation tool serializes"),
    );
    tools.push(UserManualToolEntry {
        tool_id: "model_lane_navigation_api_tests".into(),
        page_id: None,
        name: "Dexterity ModelLane Backend Navigation".into(),
        status: "wired".into(),
        ipc_channel: None,
        tauri_command: None,
        cli_flag: Some(model_lane_navigation_commands.join("\n")),
        http_route: Some("/swarm/model-lanes/navigation/lookup".into()),
        http_method: "GET".into(),
        description: "Read-only lookup of ModelLane runs, lanes, messages, artifact/context bindings, traces/spans, diagnostic tiers, and recovery through the existing authenticated routes. Wired describes the callable surface; listed commands are unrun instructions, not passing verdicts.".into(),
        expected_input: "An authenticated account session and workspace read grant, one supported lookup selector, and the existing test-utils,surreal-test-support features for the listed proof commands.".into(),
        expected_output: "ModelLaneNavigationProjection from canonical embedded SurrealDB/EventLedger authority. Flight Recorder, internal_diagnostics, and Palmistry labels describe related diagnostic context. The current privacy projection omits opaque Flight Recorder refs and error-code output; their presence is not promised. Locus, Loom, FEMS, ContextBundle, and MemoryPack identify related context, not replacement authority.".into(),
        schema_fields: vec![
            "ModelLaneNavigationProjection".into(),
            "ModelLaneNavigationLookup".into(),
            "ModelLaneStore::navigation_by_run".into(),
            "ModelLaneStore::navigation_by_lane".into(),
            "ModelLaneStore::navigation_by_message".into(),
            "ModelLaneStore::navigation_by_artifact_or_context".into(),
            "ModelLaneStore::navigation_by_trace".into(),
            "ModelLaneStore::navigation_by_diagnostics".into(),
            "ModelLaneStore::navigation_by_recovery".into(),
            "ModelLaneStore::navigation_by_lookup".into(),
            "GET /swarm/model-lanes/navigation/runs/{run_id}".into(),
            "GET /swarm/model-lanes/navigation/lanes/{lane_id}".into(),
            "GET /swarm/model-lanes/navigation/messages/{message_id}".into(),
            "GET /swarm/model-lanes/navigation/artifacts".into(),
            "GET /swarm/model-lanes/navigation/traces/{trace_id}".into(),
            "GET /swarm/model-lanes/navigation/diagnostics/{run_id}".into(),
            "GET /swarm/model-lanes/navigation/recovery/{run_id}".into(),
            "GET /swarm/model-lanes/navigation/lookup".into(),
            "model_lane.navigation.lookup".into(),
            "event_ledger_event_id".into(),
            "event_ledger_seq".into(),
            "trace_id".into(),
            "span_id".into(),
            "error_code".into(),
            "Flight Recorder".into(),
            "EventLedger".into(),
            "internal_diagnostics".into(),
            "Palmistry".into(),
            "Locus".into(),
            "Loom".into(),
            "FEMS".into(),
            "ContextBundle".into(),
            "MemoryPack".into(),
        ],
        common_errors: vec![
            "missing authenticated session or workspace read grant".into(),
            "absent row or mismatched exact resource scope".into(),
            "missing server workspace scope".into(),
            "400 bad_request: the artifacts route has neither an artifact selector nor context_bundle_id, or has two different artifact selector values; the lookup route does not have exactly one selector".into(),
            "404 not_found: unknown run_id, lane_id, message_id or trace_id; a row of another scope gives the same answer".into(),
            "409 ambiguous_lookup: the value belongs to several runs of the caller's scope".into(),
            "503 navigation_authority_unavailable: the server cannot check the caller's authority now".into(),
            "empty event_ledger_refs in a returned projection: a defect of the lane that wrote the rows".into(),
        ],
        recovery_steps: vec![
            "Use the narrowest supported lookup selector and the current authenticated workspace context.".into(),
            "With a known run id, start with GET /swarm/model-lanes/navigation/runs/{run_id}, then narrow to the lane, message, artifact, trace, diagnostics or recovery route.".into(),
            "For an artifact, query GET /swarm/model-lanes/navigation/artifacts with one value of artifact_ref, artifact_binding_id, artifact_manifest_ref, artifact_payload_ref, artifact_sha256 or content_hash, or with context_bundle_id. After 409 on this route, add run_id.".into(),
            "For HBR-INT-009 gaps, compare the tier rows of GET /swarm/model-lanes/navigation/diagnostics/{run_id} with the model-lane-diagnostics page. Palmistry refs are observation evidence only.".into(),
            "If a route or manual check fails after a route change, add the route, its registry row, its page anchor and its tool entry in the same change.".into(),
            "Compare returned canonical receipts with the source run before trusting a derived projection; navigation does not mutate authority.".into(),
            "Run the listed storage/restart, HTTP scope/denial, and UserManual commands separately; command metadata is not execution evidence.".into(),
        ],
        origin: "wp1_model_lane".into(),
        content_hash: model_lane_navigation_tool_hash,
        manual_version: USER_MANUAL_VERSION.into(),
    });

    let mixed_model_lane_validation_tool_hash = sha256_hex(
        &serde_json::to_string(&json!({
            "id": "worktree_model_lane_live_surreal_tests",
            "name": "Dexterity mixed-lane validation harness",
            "status": "wired",
            "cli_flag": "cargo test --target-dir ..\\Handshake_Artifacts\\handshake-cargo-target --manifest-path src/backend/handshake_core/Cargo.toml --features test-utils,surreal-test-support --test mixed_model_lane_integration_surreal_tests",
            "exact_commands": [
                "cargo test --target-dir ..\\Handshake_Artifacts\\handshake-cargo-target --manifest-path src/backend/handshake_core/Cargo.toml --features test-utils,surreal-test-support --test mixed_model_lane_integration_surreal_tests row7_mixed_cloud_local_run_persists_both_lanes_with_cloud_only_authority -- --exact",
                "cargo test --target-dir ..\\Handshake_Artifacts\\handshake-cargo-target --manifest-path src/backend/handshake_core/Cargo.toml --features test-utils,surreal-test-support --test mixed_model_lane_integration_surreal_tests row7_local_only_run_persists_and_replays_without_cloud_authority -- --exact",
                "cargo test --target-dir ..\\Handshake_Artifacts\\handshake-cargo-target --manifest-path src/backend/handshake_core/Cargo.toml --features test-utils,surreal-test-support --test mixed_model_lane_integration_surreal_tests row7_parallel_debate_disagreement_is_adjudicated_and_recorded -- --exact",
                "cargo test --target-dir ..\\Handshake_Artifacts\\handshake-cargo-target --manifest-path src/backend/handshake_core/Cargo.toml --features test-utils,surreal-test-support --test routing_execution_surreal_tests initial_creation_retry_extra_event_and_restart_share_one_event_authority -- --exact",
                "cargo test --target-dir ..\\Handshake_Artifacts\\handshake-cargo-target --manifest-path src/backend/handshake_core/Cargo.toml --features test-utils,surreal-test-support --test routing_execution_surreal_tests stale_cas_event_set_conflict_and_stale_fence_cannot_mutate_cancellation -- --exact",
                "cargo test --target-dir ..\\Handshake_Artifacts\\handshake-cargo-target --manifest-path src/backend/handshake_core/Cargo.toml --features test-utils,surreal-test-support --test operator_chat_surreal_tests operator_chat_surreal_cancellation_failure_retry_and_cleanup_recovery -- --exact",
                "cargo test --target-dir ..\\Handshake_Artifacts\\handshake-cargo-target --manifest-path src/backend/handshake_core/Cargo.toml --features test-utils,surreal-test-support --test operator_chat_surreal_tests operator_chat_surreal_terminal_commit_failure_retry_releases_session -- --exact",
                "cargo test --target-dir ..\\Handshake_Artifacts\\handshake-cargo-target --manifest-path src/backend/handshake_core/Cargo.toml --features test-utils,surreal-test-support --test operator_chat_surreal_tests operator_chat_surreal_terminal_retry_after_login_revocation_is_refused -- --exact",
                "cargo test --target-dir ..\\Handshake_Artifacts\\handshake-cargo-target --manifest-path src/backend/handshake_core/Cargo.toml --features test-utils,surreal-test-support --test operator_chat_surreal_tests operator_chat_surreal_route_local_cloud_cli_subagent_end_to_end -- --exact",
                "cargo test --target-dir ..\\Handshake_Artifacts\\handshake-cargo-target --manifest-path src/backend/handshake_core/Cargo.toml --features test-utils --test user_manual_behavior_coverage_tests external_compat_engine_import_lane_is_documented_and_toc_reachable -- --exact",
                "cargo test --target-dir ..\\Handshake_Artifacts\\handshake-cargo-target --manifest-path src/backend/handshake_core/Cargo.toml --features test-utils --test user_manual_behavior_coverage_tests swarm_budget_rejection_and_recovery_is_documented_and_toc_reachable -- --exact",
                "cargo test --target-dir ..\\Handshake_Artifacts\\handshake-cargo-target --manifest-path src/frontend/handshake_native_composition_tests/Cargo.toml --test test_swarm_lane_diagnostics_argus mixed_model_lane_run_is_inspectable_through_argus -- --exact",
                "cargo test --target-dir ..\\Handshake_Artifacts\\handshake-cargo-target --manifest-path src/backend/handshake_core/Cargo.toml --features test-utils --test user_manual_behavior_coverage_tests user_manual_names_only_surfaces_that_exist_in_compiled_product_code -- --exact",
                "cargo test --target-dir ..\\Handshake_Artifacts\\handshake-cargo-target --manifest-path src/backend/handshake_core/Cargo.toml --features test-utils --test user_manual_behavior_coverage_tests mixed_model_lane_behaviors_have_manual_coverage -- --exact"
            ],
            "manual_version": USER_MANUAL_VERSION,
        }))
        .expect("mixed model lane validation tool serializes"),
    );
    tools.push(UserManualToolEntry {
        tool_id: "worktree_model_lane_live_surreal_tests".into(),
        page_id: None,
        name: "Dexterity mixed-lane validation harness".into(),
        status: "wired".into(),
        ipc_channel: None,
        tauri_command: None,
        cli_flag: Some(
            "cargo test --target-dir ..\\Handshake_Artifacts\\handshake-cargo-target --manifest-path src/backend/handshake_core/Cargo.toml --features test-utils,surreal-test-support --test mixed_model_lane_integration_surreal_tests".into(),
        ),
        http_route: None,
        http_method: "".into(),
        description:
            "Exact Rust proof targets for mixed local/cloud/subagent ModelLaneRun persistence, replay, recovery, diagnostics projection, negative guards, real Yjs atomicity, coordinator-owned cancellation capture, and UserManual behavior coverage."
                .into(),
        expected_input:
            "Real embedded SurrealDB/EventLedger test schema; deterministic local/cloud/subagent lane fixtures; ProjectionPlan/ConsentReceipt rows; bounded payload artifacts; CRDT base/state-vector refs; recovery checkpoints; diagnostic tier rows; native AccessKit Argus harness."
                .into(),
        expected_output:
            "Replayable local-only and mixed cloud/local ModelLaneRuns in which only the cloud lane carries cloud authority; a recorded and adjudicated parallel-debate disagreement; proposal-anchored CRDT admission that denies stale, revoked, mixed, and incomplete rows without mutation; routing creation, retry, and restart under one event authority with stale CAS and stale fence refusal; operator-chat failure, cancellation, and retry with bounded cleanup receipts; hsk.user_manual_behavior_coverage@1 Rust coverage matrix/contract entries covering every model-lane behavior with FlightRecorder/internal_diagnostics/Palmistry posture."
                .into(),
        schema_fields: vec![
            "hsk.user_manual_behavior_coverage@1".into(),
            "ModelLaneStore::replay_run".into(),
            "ModelLaneStore::recover_run_after_restart".into(),
            "ModelLaneStore::diagnostics_projection".into(),
            "model_lane_behavior_coverage_matrix".into(),
            "verify_model_lane_behavior_coverage".into(),
            "kernel_event_ledger".into(),
            "EventLedger".into(),
            "Flight Recorder".into(),
            "native_swarm_lane_diagnostics".into(),
            "ProcessOwnershipLedger".into(),
            "restart_generation".into(),
            "ContextBundle".into(),
            "CRDT".into(),
            "Locus".into(),
            "Loom".into(),
            "FEMS".into(),
        ],
        common_errors: vec![
            "direct_endpoint_bypass".into(),
            "missing_cloud_consent".into(),
            "missing_payload_authority".into(),
            "stale_crdt_base".into(),
            "replay_order_gap".into(),
            "argus_count_mismatch".into(),
            "missing_manual_coverage".into(),
            "FlightRecorder-only".into(),
            "model_lane_restart_generation_conflict".into(),
            "orphaned_session_teardown".into(),
        ],
        recovery_steps: vec![
            "cargo test --target-dir ..\\Handshake_Artifacts\\handshake-cargo-target --manifest-path src/backend/handshake_core/Cargo.toml --features test-utils,surreal-test-support --test mixed_model_lane_integration_surreal_tests row7_mixed_cloud_local_run_persists_both_lanes_with_cloud_only_authority -- --exact".into(),
            "cargo test --target-dir ..\\Handshake_Artifacts\\handshake-cargo-target --manifest-path src/backend/handshake_core/Cargo.toml --features test-utils,surreal-test-support --test mixed_model_lane_integration_surreal_tests row7_local_only_run_persists_and_replays_without_cloud_authority -- --exact".into(),
            "cargo test --target-dir ..\\Handshake_Artifacts\\handshake-cargo-target --manifest-path src/backend/handshake_core/Cargo.toml --features test-utils,surreal-test-support --test mixed_model_lane_integration_surreal_tests row7_parallel_debate_disagreement_is_adjudicated_and_recorded -- --exact".into(),
            "cargo test --target-dir ..\\Handshake_Artifacts\\handshake-cargo-target --manifest-path src/backend/handshake_core/Cargo.toml --features test-utils,surreal-test-support --test routing_execution_surreal_tests initial_creation_retry_extra_event_and_restart_share_one_event_authority -- --exact".into(),
            "cargo test --target-dir ..\\Handshake_Artifacts\\handshake-cargo-target --manifest-path src/backend/handshake_core/Cargo.toml --features test-utils,surreal-test-support --test routing_execution_surreal_tests stale_cas_event_set_conflict_and_stale_fence_cannot_mutate_cancellation -- --exact".into(),
            "cargo test --target-dir ..\\Handshake_Artifacts\\handshake-cargo-target --manifest-path src/backend/handshake_core/Cargo.toml --features test-utils,surreal-test-support --test operator_chat_surreal_tests operator_chat_surreal_cancellation_failure_retry_and_cleanup_recovery -- --exact".into(),
            "cargo test --target-dir ..\\Handshake_Artifacts\\handshake-cargo-target --manifest-path src/backend/handshake_core/Cargo.toml --features test-utils,surreal-test-support --test operator_chat_surreal_tests operator_chat_surreal_terminal_commit_failure_retry_releases_session -- --exact".into(),
            "cargo test --target-dir ..\\Handshake_Artifacts\\handshake-cargo-target --manifest-path src/backend/handshake_core/Cargo.toml --features test-utils,surreal-test-support --test operator_chat_surreal_tests operator_chat_surreal_terminal_retry_after_login_revocation_is_refused -- --exact".into(),
            "cargo test --target-dir ..\\Handshake_Artifacts\\handshake-cargo-target --manifest-path src/backend/handshake_core/Cargo.toml --features test-utils,surreal-test-support --test operator_chat_surreal_tests operator_chat_surreal_route_local_cloud_cli_subagent_end_to_end -- --exact".into(),
            "cargo test --target-dir ..\\Handshake_Artifacts\\handshake-cargo-target --manifest-path src/backend/handshake_core/Cargo.toml --features test-utils --test user_manual_behavior_coverage_tests external_compat_engine_import_lane_is_documented_and_toc_reachable -- --exact".into(),
            "cargo test --target-dir ..\\Handshake_Artifacts\\handshake-cargo-target --manifest-path src/backend/handshake_core/Cargo.toml --features test-utils --test user_manual_behavior_coverage_tests swarm_budget_rejection_and_recovery_is_documented_and_toc_reachable -- --exact".into(),
            "cargo test --target-dir ..\\Handshake_Artifacts\\handshake-cargo-target --manifest-path src/frontend/handshake_native_composition_tests/Cargo.toml --test test_swarm_lane_diagnostics_argus mixed_model_lane_run_is_inspectable_through_argus -- --exact".into(),
            "cargo test --target-dir ..\\Handshake_Artifacts\\handshake-cargo-target --manifest-path src/backend/handshake_core/Cargo.toml --features test-utils --test user_manual_behavior_coverage_tests user_manual_names_only_surfaces_that_exist_in_compiled_product_code -- --exact".into(),
            "cargo test --target-dir ..\\Handshake_Artifacts\\handshake-cargo-target --manifest-path src/backend/handshake_core/Cargo.toml --features test-utils --test user_manual_behavior_coverage_tests mixed_model_lane_behaviors_have_manual_coverage -- --exact".into(),
            "Replay ModelLaneStore::replay_run(run_id) before trusting UI row counts.".into(),
            "Use ModelLaneStore::recover_run_after_restart(run_id) to reconstruct checkpoint, recovery events, leases, and MT runtime status from embedded SurrealDB/EventLedger. A refused cloud launch is returned in cloud_consent_denials when its denial was stored before the checkpoint read the denials of the run; a later one is only in model_lane_cloud_event_ledger.".into(),
            "For routing retry conflicts, compare the restart_generation of the launch with the durable one of the stored lane plus one (zero without a stored lane), not with claim.attempt, and inspect the generation-scoped model_lane/model_lane_terminal EventLedger keys before changing code or assertions.".into(),
            "Repair missing payloads by recording model_lane_context_bundle_artifacts rows that bind payload_ref to bounded artifact refs and EventLedger evidence.".into(),
            "Reject stale CRDT bases until state_vector and base_snapshot_ref match the current replay posture.".into(),
            "Repair UserManual gaps by adding canonical UserManual page/tool entries and hsk.user_manual_behavior_coverage@1 Rust contract entries; do not use markdown-only docs as proof.".into(),
        ],
        origin: "wp1_model_lane".into(),
        content_hash: mixed_model_lane_validation_tool_hash,
        manual_version: USER_MANUAL_VERSION.into(),
    });

    // WP-1 MT-013 (AC#5): tool entries backing the embedded-model lifecycle
    // ledger + fail-closed/embedding Flight Recorder behavior coverage rows.
    let embedded_model_ledger_tool_hash = sha256_hex(
        &serde_json::to_string(&json!({
            "id": "embedded_model_ledger_tests",
            "name": "Embedded model ProcessOwnershipLedger START/STOP proof",
            "status": "wired",
            "cli_flag": "cargo test -j 4 --manifest-path src/backend/handshake_core/Cargo.toml --features test-utils,surreal-test-support --test embedded_model_surreal_ledger_tests",
            "manual_version": USER_MANUAL_VERSION,
        }))
        .expect("embedded model ledger tool serializes"),
    );
    tools.push(UserManualToolEntry {
        tool_id: "embedded_model_ledger_tests".into(),
        page_id: None,
        name: "Embedded model ProcessOwnershipLedger START/STOP proof".into(),
        status: "wired".into(),
        ipc_channel: None,
        tauri_command: None,
        cli_flag: Some(
            "cargo test -j 4 --manifest-path src/backend/handshake_core/Cargo.toml --features test-utils,surreal-test-support --test embedded_model_surreal_ledger_tests".into(),
        ),
        http_route: None,
        http_method: String::new(),
        description:
             "Exact Rust proof targets for the embedded-model ProcessOwnershipLedger obligation: all-or-none pre-artifact START+STOP reservation, store-acknowledged pid-less START on load (normally keyed on the minted UUIDv7, with a distinct quarantine UUID for invalid/duplicate returned identities), a pre-reserved STOP emitted only after worker quiescence and offered to a bounded background-writer drain, and a START that stays open when the unload fails. These proofs do not cover how a later start closes an open pid-less embedded START after a crash."
                .into(),
        expected_input:
            "test-utils feature enabled; CARGO_TARGET_DIR set to an absolute per-owner child of the external artifacts root; HANDSHAKE_SURREAL_TEST_STORE_ROOT set to an external test-store root; IsolatedSurrealTestStore owns the generated private store and exact namespace/database."
                .into(),
        expected_output:
             "A store-acknowledged pid-less ProcessOwnershipLedger START row (os_pid=NULL; valid path process_uuid == model UUIDv7; identity-contract failures use a distinct quarantine UUID and metadata), a matching pre-reserved STOP emitted via LlmClient::shutdown_gracefully only after the exact runtime workers exit and durably flushed on a successful drain-and-join. When shutdown or drain cannot prove success, the START can stay open until a later start on the same host closes it."
                .into(),
        schema_fields: vec![
            "EmbeddedModelProcess::record_reserved_load_with_durable_ack".into(),
            "EmbeddedModelProcess::shutdown".into(),
            "LlmClient::shutdown_gracefully".into(),
            "LlmClient::leave_open_for_reconciliation".into(),
            "drain_and_join_ledger_writer".into(),
            "reconcile_restart_orphans_at_boot".into(),
            "acquire_embedded_runtime_instance_lease".into(),
            "kernel_process_lifecycle".into(),
        ],
        common_errors: vec![
            "missing_start_row".into(),
            "missing_stop_row".into(),
            "synthetic_pid_forbidden".into(),
            "orphan_not_reconciled".into(),
            "reserved_stop_retained_batch_loss".into(),
            "runtime_quiescence_timeout".into(),
            "boot_reconcile_timeout_fail_closed".into(),
            "processes_kill_failed_fail_open_retry".into(),
            "pidless_embedded_start_left_open".into(),
            "token_stream_terminal_missing_under_backpressure".into(),
        ],
        recovery_steps: vec![
            "If the STOP row is missing after Ctrl-C/SIGTERM, confirm Axum completed its connection drain, the exact runtime worker barriers reached idle, and the process-ledger drain completed before embedded-store shutdown and final OS-lease release. Connection-drain or quiescence timeout intentionally leaves START open rather than reporting a graceful STOP; a later start closes it with stop_reason in_process_runtime_ended.".into(),
            "If an orphan row persists, inspect runtime_instance_schema_id, runtime_instance_id, runtime_host_scope_id, runtime_lease_protocol, runtime_lease_address, and runtime_lease_port. Reconciliation intentionally skips missing, malformed, foreign-host, conflicting, or address-in-use evidence; never force-close it from age alone.".into(),
            "If the retained boot reconcile report shows processes_kill_failed, sweep_reclaim_errors, or session_errors, the affected START rows are truthfully open and that pass wrote no STOP, unless their own runtime owner has ended them meanwhile. Do not take their claim for released: a kill operation still in progress, or a recorded kill that is not confirmed, keeps it. The periodic restart tick retries them every 30s. A boot-reconcile timeout fails closed and aborts startup. A pid-less embedded START (no parent_session_id, no os_pid) stays open while its owning backend process runs or its state is unknown. Once that process has ended, start Handshake on the same host and leave it running: the periodic pass closes the row after two observations at least 30s apart. Never rewrite terminal columns by hand.".into(),
        ],
        origin: "wp1_mt013_embedded_model".into(),
        content_hash: embedded_model_ledger_tool_hash,
        manual_version: USER_MANUAL_VERSION.into(),
    });

    let candle_real_load_ledger_tool_hash = sha256_hex(
        &serde_json::to_string(&json!({
            "id": "candle_e2e_smoke::mt013_real_candle_default_load_emits_process_ledger_start_stop",
            "name": "MT-013 real Candle default-load ProcessOwnershipLedger START/STOP proof",
            "status": "wired",
            "cli_flag": "cargo test -j 4 --manifest-path src/backend/handshake_core/Cargo.toml --features \"test-utils,candle-runtime-engine\" --test candle_e2e_smoke mt013_real_candle_default_load_emits_process_ledger_start_stop -- --ignored --exact --nocapture",
            "manual_version": USER_MANUAL_VERSION,
        }))
        .expect("real Candle ledger tool serializes"),
    );
    tools.push(UserManualToolEntry {
        tool_id:
            "candle_e2e_smoke::mt013_real_candle_default_load_emits_process_ledger_start_stop"
                .into(),
        page_id: None,
        name: "MT-013 real Candle default-load ProcessOwnershipLedger START/STOP proof".into(),
        status: "wired".into(),
        ipc_channel: None,
        tauri_command: None,
        cli_flag: Some(
            "cargo test -j 4 --manifest-path src/backend/handshake_core/Cargo.toml --features \"test-utils,candle-runtime-engine\" --test candle_e2e_smoke mt013_real_candle_default_load_emits_process_ledger_start_stop -- --ignored --exact --nocapture".into(),
        ),
        http_route: None,
        http_method: String::new(),
        description:
            "Non-skipping MT-013 managed-resource proof for the default embedded LlmClient path: it loads real Candle weights through build_default_local_client, drains the ProcessOwnershipLedger, calls LlmClient::shutdown_gracefully to quiesce real workers before STOP, drains again, and prints [MT-013_REAL_CANDLE_LEDGER_DUMP] containing the matching pid-less START/STOP rows."
                .into(),
        expected_input:
            "Features test-utils,candle-runtime-engine enabled; HANDSHAKE_TEST_CANDLE_MODEL_DIR set to a directory containing real model.safetensors and tokenizer.json; CARGO_TARGET_DIR set to an absolute per-owner child of the external artifacts root; external HANDSHAKE_SURREAL_TEST_STORE_ROOT set to the dedicated test database with template-mode variables unset."
                .into(),
        expected_output:
            "Exactly one real Candle START row keyed on the LlmClient profile UUIDv7, os_pid=NULL with os_pid_absent_reason=in_process_library_load_no_os_process, model_artifact_sha256 matching the real artifact, then exactly one STOP row with stop_reason=llm-client-shutdown; missing model env fails loudly, not skipped."
                .into(),
        schema_fields: vec![
            "build_default_local_client".into(),
            "CandleRuntime::load".into(),
            "EmbeddedModelProcess::record_reserved_load_with_durable_ack".into(),
            "LlmClient::shutdown_gracefully".into(),
            "MT-013_REAL_CANDLE_LEDGER_DUMP".into(),
        ],
        common_errors: vec![
            "HANDSHAKE_TEST_CANDLE_MODEL_DIR_unset".into(),
            "missing_model_safetensors".into(),
            "missing_tokenizer_json".into(),
            "missing_real_start_row".into(),
            "missing_real_stop_row".into(),
        ],
        recovery_steps: vec![
            "Set HANDSHAKE_TEST_CANDLE_MODEL_DIR to a real Candle model directory and rerun the exact ignored test command.".into(),
            "If START is missing after load, inspect EmbeddedModelProcess::record_reserved_load_with_durable_ack and the supplied LedgerBatcher; the default path must fail closed rather than continue unledgered.".into(),
            "If STOP is missing after shutdown, inspect LocalModelRuntimeLlmClient::shutdown_gracefully, runtime quiescence, and the manual/spawned ledger drain before moving MT-013 to READY_FOR_VALIDATION.".into(),
        ],
        origin: "wp1_mt013_embedded_model".into(),
        content_hash: candle_real_load_ledger_tool_hash,
        manual_version: USER_MANUAL_VERSION.into(),
    });

    // WP-1 MT-012: operator chat/launch capture proof tool entry backing the
    // operator-chat behavior coverage rows.
    let operator_chat_capture_tool_hash = sha256_hex(
        &serde_json::to_string(&json!({
            "id": "operator_chat_capture_tests",
            "name": "Operator chat/launch: spawn_session launch + CLI-capture -> ModelLaneMessage proof",
            "status": "wired",
            "cli_flag": "cargo test --target-dir ..\\Handshake_Artifacts\\handshake-cargo-target --manifest-path src/backend/handshake_core/Cargo.toml --features test-utils,surreal-test-support --test operator_chat_capture_tests",
            "manual_version": USER_MANUAL_VERSION,
        }))
        .expect("operator chat capture tool serializes"),
    );
    tools.push(UserManualToolEntry {
        tool_id: "operator_chat_capture_tests".into(),
        page_id: None,
        name: "Operator chat/launch: spawn_session launch + CLI-capture -> ModelLaneMessage proof".into(),
        status: "wired".into(),
        ipc_channel: None,
        tauri_command: None,
        cli_flag: Some(
            "cargo test --target-dir ..\\Handshake_Artifacts\\handshake-cargo-target --manifest-path src/backend/handshake_core/Cargo.toml --features test-utils,surreal-test-support --test operator_chat_capture_tests".into(),
        ),
        http_route: Some("/operator-chat/launch".into()),
        http_method: "POST".into(),
        description:
            "Exact Rust proof targets for the MT-012 operator chat/launch surface: a non-mocked lane launch through SwarmCoordinator::spawn_session persists ModelLaneRun/ModelLane; a realistic multi-line stream-json turn yields exactly ONE ModelLaneMessage per completed activity block (ToolCall->ToolRequest, rendered tool_result->ToolResult, prompt/answer/thought->Status discriminated by diagnostic_payload.activity_kind) with a matching FR-EVT-AGENT-* event; the operator prompt is a HUMAN_OPERATOR message; the selection decision emits FR-EVT-MODEL-SELECTION-RECORDED; a launch without a ModelLaneStore fails closed; the operator working_dir is the real CLI subprocess cwd."
                .into(),
        expected_input:
            "test-utils feature enabled; an IsolatedSurrealTestStore (or the embedded storage test backend, which also needs an absolute HANDSHAKE_ARTIFACTS_ROOT that contains the store root) rooted under HANDSHAKE_SURREAL_TEST_STORE_ROOT; the real parse_agent_activity_line parser + a capturing FlightRecorder; the LiveCliSpawner for the real-cwd leg."
                .into(),
        expected_output:
            "One ModelLaneMessage per completed activity block persisted + replayable under the run; typed kinds and activity_kind labels; a capturing recorder holding FR-EVT-AGENT-* and FR-EVT-MODEL-SELECTION-RECORDED events; a fail-closed LedgerFailed error when the coordinator has no ModelLaneStore; a launched subprocess whose cwd equals the operator selection."
                .into(),
        schema_fields: vec![
            "OperatorChatLaunchService::launch".into(),
            "ModelLaneCaptureRecorder::capture_cli_stream".into(),
            "ModelLaneCaptureRecorder::record_operator_prompt".into(),
            "ModelLaneStore::record_message".into(),
            "cli_bridge_config_with_working_dir".into(),
            "flight_recorder".into(),
        ],
        common_errors: vec![
            "launch_not_fail_closed_without_store".into(),
            "duplicate_message_per_delta_line".into(),
            "thought_coerced_to_unlabelled_status".into(),
            "working_dir_not_applied_to_subprocess".into(),
        ],
        recovery_steps: vec![
            "If more than one message is recorded for a streaming turn, confirm capture iterates parse_agent_activity_line output (one per completed block) and not raw delta lines.".into(),
            "If a launch without a ModelLaneStore does not error, confirm the coordinator was built with new_with_model_lane_store only for the positive path and that spawn_session's fail-closed guard is reached.".into(),
        ],
        origin: "wp1_mt012_operator_chat".into(),
        content_hash: operator_chat_capture_tool_hash,
        manual_version: USER_MANUAL_VERSION.into(),
    });

    let llm_local_routing_tool_hash = sha256_hex(
        &serde_json::to_string(&json!({
            "id": "llm_client_local_routing_tests",
            "name": "LlmClient fail-closed + embedding Flight Recorder proof",
            "status": "wired",
            "cli_flag": "cargo test -j 4 --manifest-path src/backend/handshake_core/Cargo.toml --features test-utils --test llm_client_local_routing_tests",
            "manual_version": USER_MANUAL_VERSION,
        }))
        .expect("llm local routing tool serializes"),
    );
    tools.push(UserManualToolEntry {
        tool_id: "llm_client_local_routing_tests".into(),
        page_id: None,
        name: "LlmClient fail-closed + embedding Flight Recorder proof".into(),
        status: "wired".into(),
        ipc_channel: None,
        tauri_command: None,
        cli_flag: Some(
            "cargo test -j 4 --manifest-path src/backend/handshake_core/Cargo.toml --features test-utils --test llm_client_local_routing_tests".into(),
        ),
        http_route: None,
        http_method: String::new(),
        description:
            "Exact Rust proof targets for master-spec §4.2.3.2(3) Flight Recorder emission on EVERY LlmClient call path: fail-closed DisabledLlmClient::completion and ::embedding, local completion error branches, and the embedding lane (success + error) — all emitted at CALL TIME, never at construction."
                .into(),
        expected_input:
            "test-utils feature enabled; CARGO_TARGET_DIR set to an absolute per-owner child of the external artifacts root; an IsolatedSurrealTestStore rooted under HANDSHAKE_SURREAL_TEST_STORE_ROOT; a capturing FlightRecorder; configurable in-process ModelRuntime and a recorder-wired DisabledLlmClient fallback."
                .into(),
        expected_output:
            "One Flight Recorder event per call: zeroed-usage llm_inference events (error_kind llm_disabled / llm_error / embedding_disabled) on error/disabled paths and data_embedding_computed on embedding success; no construction-time emission."
                .into(),
        schema_fields: vec![
            "DisabledLlmClient::completion".into(),
            "DisabledLlmClient::embedding".into(),
            "LocalModelRuntimeLlmClient::embedding".into(),
            "emit_llm_call_error_event".into(),
            "FlightRecorderEventType::LlmInference".into(),
            "FlightRecorderEventType::DataEmbeddingComputed".into(),
        ],
        common_errors: vec![
            "missing_fr_event_on_error_path".into(),
            "construction_time_emit_false_green".into(),
            "embedding_unsupported_silent".into(),
        ],
        recovery_steps: vec![
            "If an error path emits no FR event, route it through emit_llm_call_error_event at call time.".into(),
            "If DisabledLlmClient::embedding is silent, confirm the ::embedding override emits before returning EmbeddingUnsupported.".into(),
        ],
        origin: "wp1_mt013_embedded_model".into(),
        content_hash: llm_local_routing_tool_hash,
        manual_version: USER_MANUAL_VERSION.into(),
    });

    let dedicated_embedding_tool_hash = sha256_hex(
        &serde_json::to_string(&json!({
            "id": "dedicated_embedding_model_tests",
            "name": "Dedicated embedding model routing proof",
            "status": "wired",
            "cli_flag": "cargo test --target-dir ..\\Handshake_Artifacts\\handshake-cargo-target --manifest-path src/backend/handshake_core/Cargo.toml --features test-utils,surreal-test-support --test mt016_surreal_loom_search_tests mt016_surreal_registration_index_search_are_idempotent_and_restart_stable -- --exact",
            "manual_version": USER_MANUAL_VERSION,
        }))
        .expect("dedicated embedding model tool serializes"),
    );
    tools.push(UserManualToolEntry {
        tool_id: "dedicated_embedding_model_tests".into(),
        page_id: None,
        name: "Dedicated embedding model routing proof".into(),
        status: "wired".into(),
        ipc_channel: None,
        tauri_command: None,
        cli_flag: Some(
            "cargo test --target-dir ..\\Handshake_Artifacts\\handshake-cargo-target --manifest-path src/backend/handshake_core/Cargo.toml --features test-utils,surreal-test-support --test mt016_surreal_loom_search_tests mt016_surreal_registration_index_search_are_idempotent_and_restart_stable -- --exact".into(),
        ),
        http_route: None,
        http_method: String::new(),
        description:
            "Representative Rust proof target plus machine-readable references for the full MT-016 proof suite: ModelCapabilities consistency, ready catalog selection by embedding dimension, shared boot registry with distinct chat and embedding registrations, LoomSearchV2 reindex/search using the stable embedding-space id, no chat embedding fallback, and UserManual behavior coverage."
                .into(),
        expected_input:
            "test-utils feature enabled; in-process fake ModelRuntime for boot proof; a private temporary embedded SurrealDB store, opened by the test and removed after shutdown, for LoomSearchV2 storage proof; model catalog fixtures with chat-only and embedding-capable registrations."
                .into(),
        expected_output:
            "The chat/completion model remains profile().model_id; ModelCatalog selects the READY supports_embedding=true embedding_dimension=768 registration; LocalRouter rejects chat UUIDv7 embedding calls before runtime dispatch; LoomSearchV2 routes calls with the dedicated embedding model UUID but stores and queries with the stable embedding-space id; embedded SurrealDB vector scoring ignores rows from another embedding space; no-model fallback does not call the chat model."
                .into(),
        schema_fields: vec![
            "ModelCapabilities::supports_embedding".into(),
            "ModelCapabilities::embedding_dimension".into(),
            "ModelCatalogEntry::embedding_space_id".into(),
            "ModelCatalog::embedding_model_for_dim".into(),
            "LocalRouter::require_embedding_model".into(),
            "LoomSearchV2Request::query_embedding_model".into(),
            "loom_block_search_index.embedding_model".into(),
            "SemanticUnavailableReason::NoModel".into(),
            "FR-EVT-LOOM-SEMANTIC-DEGRADED".into(),
            "proof:model_registry_tests::mt016_model_capabilities_declare_embedding_dimension_and_validate_consistency".into(),
            "proof:model_catalog_tests::mt016_catalog_selects_ready_embedding_capable_model_distinct_from_chat".into(),
            "proof:llm_default_boot_resolution_tests::mt016_default_boot_registers_distinct_embedding_model_when_configured".into(),
            "proof:mt016_surreal_loom_search_tests::mt016_surreal_registration_index_search_are_idempotent_and_restart_stable".into(),
            "proof:mt016_surreal_loom_search_tests::mt016_no_dedicated_embedding_selection_never_calls_chat_fallback".into(),
            "proof:user_manual_behavior_coverage_tests::dedicated_embedding_model_behaviors_have_manual_coverage".into(),
        ],
        common_errors: vec![
            "chat_model_used_for_embedding".into(),
            "missing_embedding_dimension".into(),
            "wrong_embedding_dimension".into(),
            "cross_model_vector_space_scored".into(),
            "semantic_degrade_silent".into(),
        ],
        recovery_steps: vec![
            "Configure HANDSHAKE_LOCAL_EMBEDDING_MODEL_PATH and HANDSHAKE_LOCAL_EMBEDDING_MODEL_SHA256 for the dedicated embedding artifact.".into(),
            "Set HANDSHAKE_LOCAL_EMBEDDING_MODEL_DIMENSION to 768 or leave it unset for the 768 default.".into(),
            "Reindex Loom blocks after changing the embedding model so loom_block_search_index.embedding_model matches the active model.".into(),
            "If semantic search is unavailable, inspect the catalog for a READY supports_embedding=true embedding_dimension=768 row before debugging embedded SurrealDB.".into(),
        ],
        origin: "wp1_mt016_dedicated_embedding_model".into(),
        content_hash: dedicated_embedding_tool_hash,
        manual_version: USER_MANUAL_VERSION.into(),
    });


    normalize_tool_entries(tools)
}

/// Canonical rows retain distinct complete values, not variant associations or multiplicity.
fn normalize_tool_entries(tools: Vec<UserManualToolEntry>) -> Vec<UserManualToolEntry> {
    let mut groups: Vec<Vec<UserManualToolEntry>> = Vec::new();
    let mut indices = std::collections::BTreeMap::new();
    for tool in tools {
        let next_index = groups.len();
        let index = *indices.entry(tool.tool_id.clone()).or_insert(next_index);
        if index == next_index {
            groups.push(Vec::new());
        }
        groups[index].push(tool);
    }

    groups
        .into_iter()
        .map(|group| {
            let mut row = group[0].clone();
            for variant in &group[1..] {
                assert_eq!(
                    (
                        &row.tool_id, &row.page_id, &row.status, &row.ipc_channel,
                        &row.tauri_command, &row.http_route, &row.http_method,
                        &row.origin, &row.manual_version,
                    ),
                    (
                        &variant.tool_id, &variant.page_id, &variant.status, &variant.ipc_channel,
                        &variant.tauri_command, &variant.http_route, &variant.http_method,
                        &variant.origin, &variant.manual_version,
                    ),
                    "UserManual duplicate tool metadata mismatch: {}", row.tool_id,
                );
            }
            let distinct = |values: Vec<String>| {
                let mut result = Vec::new();
                for value in values {
                    if !result.contains(&value) {
                        result.push(value);
                    }
                }
                result
            };
            row.name = distinct(group.iter().map(|tool| tool.name.clone()).collect()).join("\n");
            row.description = distinct(group.iter().map(|tool| tool.description.clone()).collect()).join("\n");
            row.expected_input = distinct(group.iter().map(|tool| tool.expected_input.clone()).collect()).join("\n");
            row.expected_output = distinct(group.iter().map(|tool| tool.expected_output.clone()).collect()).join("\n");
            // cli_flag is descriptive serialized text; each full command stays intact.
            let commands = distinct(group.iter().filter_map(|tool| tool.cli_flag.clone()).collect());
            row.cli_flag = (!commands.is_empty()).then(|| commands.join("\n"));
            row.schema_fields = distinct(group.iter().flat_map(|tool| tool.schema_fields.clone()).collect());
            row.common_errors = distinct(group.iter().flat_map(|tool| tool.common_errors.clone()).collect());
            row.recovery_steps = distinct(group.iter().flat_map(|tool| tool.recovery_steps.clone()).collect());
            let mut persisted = serde_json::to_value(&row).expect("manual tool serializes");
            persisted.as_object_mut().expect("manual tool is an object").remove("content_hash");
            row.content_hash = sha256_hex(&serde_json::to_string(&persisted).expect("manual tool fields serialize"));
            row
        })
        .collect()
}

fn seed_feature_entries() -> Vec<UserManualFeatureEntry> {
    let mut features = Vec::new();

    // One feature entry per WP-009 surface group.
    for group in [
        SurfaceGroup::KnowledgeIngestion,
        SurfaceGroup::CodeNavigation,
        SurfaceGroup::RichDocuments,
        SurfaceGroup::Retrieval,
        SurfaceGroup::MemoryClaims,
        SurfaceGroup::CrdtCollaboration,
        SurfaceGroup::NotesLoom,
        SurfaceGroup::UserManual,
        SurfaceGroup::ModelLaneNavigation,
        SurfaceGroup::Atelier,
        SurfaceGroup::KernelEvents,
        SurfaceGroup::Jobs,
        SurfaceGroup::DocumentBreakpoints,
        SurfaceGroup::ProductScreenshotCapture,
    ] {
        let tool_ids: Vec<String> = wp009_surface_registry()
            .iter()
            .filter(|s| s.group == group)
            .map(|s| s.surface_id.to_string())
            .collect();
        let title = format!("WP-009 {}", group.as_str().replace('_', " "));
        let description = format!(
            "WP-KERNEL-009 {} surfaces; documented on UserManual page '{}'.",
            group.as_str().replace('_', " "),
            group.page_slug()
        );
        let content_hash = sha256_hex(
            &serde_json::to_string(&json!({
                "group": group.as_str(),
                "title": title,
                "description": description,
                "tool_ids": tool_ids,
                "manual_version": USER_MANUAL_VERSION,
            }))
            .expect("feature serializes"),
        );
        features.push(UserManualFeatureEntry {
            feature_id: format!("wp009.{}", group.as_str()),
            title,
            description,
            tool_ids,
            origin: "wp009_surface".into(),
            content_hash,
            manual_version: USER_MANUAL_VERSION.into(),
        });
    }

    // Legacy feature groups, imported deterministically.
    for group in model_manual().feature_groups {
        let tool_ids: Vec<String> = group.commands.iter().map(|c| c.to_string()).collect();
        let content_hash = sha256_hex(
            &serde_json::to_string(&json!({
                "id": group.id,
                "title": group.title,
                "description": group.description,
                "tool_ids": tool_ids,
                "manual_version": USER_MANUAL_VERSION,
            }))
            .expect("legacy feature serializes"),
        );
        features.push(UserManualFeatureEntry {
            feature_id: group.id.to_string(),
            title: group.title.to_string(),
            description: group.description.to_string(),
            tool_ids,
            origin: "legacy_model_manual".into(),
            content_hash,
            manual_version: USER_MANUAL_VERSION.into(),
        });
    }
    let tool_ids = vec![
        "model_lane_launch_tests".to_string(),
        "model_lane_launch_tests".to_string(),
        "official_cli_attached_lifecycle_tests".to_string(),
        "worktree_model_lane_live_surreal_tests".to_string(),
        "worktree_model_lane_live_surreal_tests".to_string(),
        "cloud_model_lane_policy_surreal_tests".to_string(),
        "worktree_model_lane_live_surreal_tests".to_string(),
        "swarm_lane_diagnostics_runtime_proof".to_string(),
        "worktree_model_lane_live_surreal_tests".to_string(),
    ];
    let title = "WP-1 Dexterity model-lane launch, storage, promotion, handoff, cloud consent, recovery, and diagnostics"
        .to_string();
    let description = "Dexterity ModelLaneRun/ModelLane/ModelLaneMessage storage, launch adapter normalization, advisory-to-authority promotion decisions, ContextBundle model-to-model handoffs, durable cloud ProjectionPlan/ConsentReceipt policy, checkpoint/EventLedger recovery, native lane diagnostics, runtime proof, and operator manual coverage.".to_string();
    let content_hash = sha256_hex(
        &serde_json::to_string(&json!({
            "id": "wp1.dexterity_model_lane",
            "title": title,
            "description": description,
            "tool_ids": tool_ids,
            "manual_version": USER_MANUAL_VERSION,
        }))
        .expect("model lane feature serializes"),
    );
    features.push(UserManualFeatureEntry {
        feature_id: "wp1.dexterity_model_lane".into(),
        title,
        description,
        tool_ids,
        origin: "wp1_model_lane".into(),
        content_hash,
        manual_version: USER_MANUAL_VERSION.into(),
    });

    // WP-1 MT-014: the shared enumerable/labeled model catalog, the LoomSearchV2
    // embedding-dimension degrade-not-error contract, and the Work Profiles
    // provider_ref resolver — the surfaces a no-context model needs to list the
    // configured local model, understand why a semantic search degraded, and
    // resolve a legacy provider_ref.
    let tool_ids = vec![
        "mt014_catalog_enumerates_and_labels_configured_model".to_string(),
        "mt014_catalog_empty_registry_is_empty_list".to_string(),
        "mt014_catalog_unknown_model_id_sentinel_label".to_string(),
        "mt014_catalog_records_selection_decision_event".to_string(),
        "registry_restart_recovers_configured_set_defaults_and_stable_receipts".to_string(),
        "boot_set_conflict_rolls_back_every_earlier_row_in_the_transaction".to_string(),
        "receipt_and_projection_tampering_fail_closed".to_string(),
        "selection_cas_preserves_stable_identity_and_lost_response_retry".to_string(),
        "canonical_selection_audit_fault_is_finite_atomic_and_request_specific".to_string(),
        "model_runtime_registry_behaviors_have_canonical_manual_coverage".to_string(),
        "model_runtime_selection_failure_recovery_rows_match_compiled_api_contract".to_string(),
        "user_manual_names_only_surfaces_that_exist_in_compiled_product_code".to_string(),
        "mt014_dim_mismatch_degrades_not_errors_on_reindex_and_search".to_string(),
        "mt014_provider_ref_migrates_ollama_to_local_runtime".to_string(),
    ];
    let title = "WP-1 MT-014 durable model-runtime registry, shared catalog, Loom embedding-dim degrade, and provider_ref resolver".to_string();
    let description = concat!(
        "PURPOSE: persist the selected embedded runtime adapter in embedded SurrealDB, then expose the ",
        "same successfully loaded registration through one shared, enumerable, labeled live ",
        "catalog. STARTUP: the normal handshake_core binary opens embedded SurrealDB, ",
        "bootstraps the canonical schema, and passes that storage handle into `ModelRegistryStore` ",
        "before resolving a configured local model. No separate ",
        "registry daemon or operator-started database is required. INPUTS: ",
        "`HANDSHAKE_LOCAL_MODEL_PATH`, `HANDSHAKE_LOCAL_MODEL_SHA256`, ",
        "`HANDSHAKE_LOCAL_MODEL_BINDING`, and optional `HANDSHAKE_LOCAL_MODEL_NAME`; the ",
        "equivalent `HANDSHAKE_LOCAL_EMBEDDING_MODEL_*` variables add the MT-016 dedicated ",
        "embedding registration. The artifact SHA-256 is the durable, relocation-safe identity; ",
        "the path and display/base-model label are current-boot observation metadata. WORKFLOW: ",
        "DECLARED PROOF TARGETS are not executed by UserManual coverage validation; the tool_ids ",
        "below are exact targets to run separately, and an executed verdict requires the Cargo ",
        "test result or its durable proof receipt. ",
        "PostgreSQL proof retired; replacement runtime proof pending. ",
        "production boot verifies the registry schema and recovers the configured immutable ",
        "artifact-to-adapter/capability/runtime-role selection before reading model weights. It loads through ",
        "the existing in-process Candle/llama.cpp ModelRuntime, atomically persists and reads ",
        "back the complete primary-plus-embedding boot set, appending ",
        "`KernelEventType::ModelRuntimeSelectionRecorded` as the typed EventLedger evidence for ",
        "each persistent adapter selection, and only then exposes the client and ",
        "live `ModelCatalog`. OUTPUTS: each embedded SurrealDB row carries `schema_id`, stable artifact ",
        "locator/hash, selected runtime binding, explicit runtime role/default eligibility and capabilities, selection revision, mutable ",
        "last-observed runtime UUID/label/actor/timestamp, and the EventLedger audit reference. ",
        "Every read validates the complete causation-linked EventLedger selection chain, canonical ",
        "payload hashes, revisions, endpoints, and immutable-selection continuity in the same ",
        "embedded SurrealDB snapshot. A normal restart preserves selection revision. ",
        "A display-name or path change preserves it too, but no declared proof target covers that; a conflicting adapter/capability choice fails closed, including any conflicting runtime-role choice. embedded SurrealDB separately owns `application/default` and `embeddings/default` by stable artifact SHA-256; a start in the same login restores both before routing exposure, and the first start in a new login takes the application default that the same person last switched to in this access space and workspace, if that model is registered now, otherwise the configured model. The panel switches only ",
        "`application/default` between current READY completion-role models; an embedding-role row may own `embeddings/default` but is not eligible for that application switch and is excluded from Operator Chat default-model inventory. It never rewrites durable artifact-to-adapter binding. A ",
        "non-active READY row posts `POST /model-runtime/selection`. The local runtime serializes ",
        "the SwapRequest after the API prevalidates the durable/catalog projection, current selection, and target UUIDv7/READY/default-selectable state, resolves ",
        "the actual runtime, appends the active-selection EventLedger record and compare-and-set in one embedded SurrealDB transaction, then publishes the committed model to the current router projection and cancels old-default in-flight requests. Success advances the already-validated projection in memory and returns `selection_receipt_ref`. Audit failure, embedded SurrealDB revision conflict, stale ",
        "invalid target_model_id, actor, or reason input, stale current selection, non-READY or embedding-role target, integrity failure, or timeout keeps the prior active model. For invalid input, a non-READY target, an integrity failure, a timeout, an unavailable registry and the kept prior model, the declared proof target checks only the coverage row and, where it has one, its response code, not the behavior itself. NAVIGATION: in the Rust-native app choose ",
        "`STUDIO` then `Model Runtime`; ",
        "the pane fetches `GET /model-runtime/registry` off the frame thread and exposes stable ",
        "AccessKit author ids under `model-runtime.registry.*` for parallel model inspection. ",
        "Refresh re-reads the durable projection (`hsk.model_runtime_registry_projection@3`). Rows show active purposes/revision, model id, canonical artifact path plus SHA-256, selected adapter/runtime state, KV bytes/cap/hit rate/quantization, ordered LoRA ids/strengths, typed steering availability, ProcessOwnershipLedger link, tokens/s, VRAM, last call, action availability/reasons, selection ",
        "revision, artifact SHA-256 locator, audit reference, and `LIVE / READY` versus ",
        "`DORMANT`; a dormant row never exposes its last-observed boot UUID as currently loaded. ",
        "The backend rejects any READY or unloaded catalog row that has no durable row, duplicates ",
        "an artifact SHA-256, or disagrees on adapter, persisted runtime role/default eligibility, or catalog-visible embedding capabilities. A ",
        "READY UUID and label must also equal the row's atomically committed last observation. ",
        "Only READY rows expose `LIVE` plus a current UUID; a matching unloaded row remains ",
        "`DORMANT` with no UUID. `AppState::model_catalog()` returns the live ",
        "projection when the configured client exposes one; `ModelCatalog::list()` enumerates ",
        "`{model_id (per-boot UUIDv7), display_name/base_model_tag, artifact_sha256 (stable), ",
        "runtime_binding, runtime_role, default_selectable, embedding capability/dimension, ready}`. `label_for(model_id)` returns ",
        "the 'unknown model' sentinel for an unknown id (never panic/blank); an empty registry ",
        "lists nothing. `ModelCatalog::record_selection_decision` separately emits ",
        "`FR-EVT-MODEL-SELECTION-RECORDED` for interactive picker decisions. FAILURE/RECOVERY: ",
        "missing migration, malformed schema/constraints/nullability, embedded SurrealDB failure (`503 MODEL_RUNTIME_REGISTRY_UNAVAILABLE`), ",
        "selection conflict, invalid EventLedger selection chain, or partial primary/embedding conflict blocks ",
        "model exposure and returns a typed disabled-client reason. Restore the current migration ",
        "chain/database authority and restore configuration to the persisted SHA/binding. Inspect ",
        "the durable selection revision and audit reference to diagnose a conflict; never edit or ",
        "delete database rows, event refs, or revisions to bypass it. Moving ",
        "the project or model file needs only a valid current path with the same artifact hash. ",
        "LOOM CONTRACT: when the ",
        "configured model returns an embedding whose dimensionality != 768, LoomSearchV2 ",
        "reindex and search DEGRADE to keyword/trigram (they do NOT hard-error or 400): they ",
        "emit `FR-EVT-LOOM-SEMANTIC-DEGRADED` and set the response's typed ",
        "`semantic_unavailable_reason = DimMismatch{expected, actual}` so the drop is never ",
        "silent; recovery is to configure the MT-016 dedicated embedding model with the required ",
        "dimension. Work Profiles `provider_ref` resolves against the canonical ",
        "provider id set (`local_runtime`, `openai_compat`); the retired `ollama` id migrates ",
        "deterministically to `local_runtime`, surfaced via an `FR-EVT-PROFILE-` event (never a ",
        "silent rewrite); an unrecognized provider_ref resolves to a typed Unknown. ",
        "HBR-INT-009 posture: embedded SurrealDB/EventLedger authority and Tier-1 Flight Recorder events ",
        "are WIRED for durable adapter selection inspection, interactive selection, semantic ",
        "degrade, and provider_ref migration; Tier-2 internal_diagnostics is WIRED through the native producer and Problems projection; ",
        "Tier-3 Palmistry is WIRED as a local watcher: the app starts it and it keeps freeze and crash records on this computer, and \
                 Handshake imports the signed reports of freezes and crashes while its watcher is connected.",
        " The coverage validator checks this typed-event and WIRED declaration against ",
        "compiled canonical anchors and the deployed UserManual row; it does not claim to query ",
        "live EventLedger or diagnostic-tier rows.",
        " ENGINE PROFILES: Scoped Engine Profiles reads return immutable histories and active identity. Scoped Engine Profiles mutations preserve revisions and emit ENGINE_PROFILE_MUTATION_RECORDED. Settings uses the authenticated workspace GET/POST route and CAS conflict recovery. Operator Chat retains the full immutable snapshot through the same ordinary audited launch and rejects stale acknowledgements. Configured availability is not child/device/cleanup proof; Engine Profiles runtime/diagnostic evidence remains separately required. Coverage declares targets, never execution."
    )
    .to_string();
    let content_hash = sha256_hex(
        &serde_json::to_string(&json!({
            "id": "wp1.mt014_model_catalog_and_loom_degrade",
            "title": title,
            "description": description,
            "tool_ids": tool_ids,
            "manual_version": USER_MANUAL_VERSION,
        }))
        .expect("mt014 feature serializes"),
    );
    features.push(UserManualFeatureEntry {
        feature_id: "wp1.mt014_model_catalog_and_loom_degrade".into(),
        title,
        description,
        tool_ids,
        origin: "wp1_mt014".into(),
        content_hash,
        manual_version: USER_MANUAL_VERSION.into(),
    });

    features
}

fn seed_aliases() -> Vec<LegacyAliasRow> {
    naming_migration_plan()
        .aliases
        .iter()
        .map(|a| LegacyAliasRow {
            alias: a.alias.to_string(),
            alias_kind: a.alias_kind.as_str().to_string(),
            canonical_kind: a.canonical_kind.to_string(),
            canonical_ref: a.canonical_ref.to_string(),
            deprecation_note: a.deprecation_note.to_string(),
            manual_version: USER_MANUAL_VERSION.to_string(),
        })
        .collect()
}

// ---------------------------------------------------------------------------
// The idempotent seeder.
// ---------------------------------------------------------------------------

/// Materialize canonical page projections without inventing a second manual.
pub fn projected_manual_pages(corpus: &SeedCorpus) -> Vec<UserManualPage> {
    let now = Utc::now();
    corpus
        .pages
        .iter()
        .map(|page| UserManualPage {
            page_id: page.slug.clone(),
            slug: page.slug.clone(),
            title: page.title.clone(),
            page_kind: page.page_kind.to_owned(),
            audience: page.audience.to_owned(),
            body: page.body_json(),
            content_hash: page.content_hash(),
            manual_version: USER_MANUAL_VERSION.to_owned(),
            source_kind: "builtin_seed".to_owned(),
            spec_anchors: page.spec_anchors.clone(),
            status: "current".to_owned(),
            superseded_by_slug: None,
            ledger_event_id: None,
            created_at: now,
            updated_at: now,
        })
        .collect()
}

/// Read one canonical page hash through the production embedded-store lease.
pub async fn seeded_page_content_hash(
    storage: &SurrealStorage,
    slug: &str,
) -> StorageResult<Option<String>> {
    let database = SurrealDatabase::new(storage.clone());
    let store = UserManualStore::new(&database);
    Ok(store
        .get_page_by_slug(slug)
        .await?
        .map(|(page, _, _)| page.content_hash))
}

/// Seed (or re-sync) the UserManual corpus into embedded SurrealDB. Idempotent: rows
/// short-circuit on content hash; receipts are appended only for changed
/// pages plus one summary receipt when anything changed. Stored `builtin_seed`
/// pages that the corpus does not declare are removed, each with a receipt;
/// pages of another source kind stay. Also rewrites a
/// `user_manual_versions` row whose hash or counts differ from the corpus.
pub async fn ensure_seeded(db: &SurrealDatabase) -> StorageResult<SeedReport> {
    let store = UserManualStore::new(db);
    let corpus = seed_corpus();
    let seed_hash = corpus_hash(&corpus);

    let existing_version = store.get_version(USER_MANUAL_VERSION).await?;
    let prior_seed = existing_version
        .as_ref()
        .filter(|version| version.seed_content_hash == seed_hash);
    let mut page_receipts = std::collections::BTreeMap::new();
    let mut pages_changed = 0usize;
    for page in &corpus.pages {
        let (_, changed, receipt) = store
            .upsert_seed_page(page, USER_MANUAL_VERSION, "current", prior_seed)
            .await?;
        if let Some(receipt) = receipt {
            page_receipts.insert(page.slug.as_str(), receipt);
        }
        if changed {
            pages_changed += 1;
        }
    }
    let declared: std::collections::BTreeSet<&str> =
        corpus.pages.iter().map(|page| page.slug.as_str()).collect();
    let mut pages_removed = 0usize;
    for stored in store.list_pages(None, None, LIST_CAP).await? {
        if !declared.contains(stored.slug.as_str())
            && store.remove_surplus_seed_page(&stored.slug).await?
        {
            pages_removed += 1;
        }
    }
    let mut tools_changed = 0usize;
    for tool in &corpus.tools {
        if store.upsert_tool_entry(tool).await? {
            tools_changed += 1;
        }
    }
    let mut features_changed = 0usize;
    for feature in &corpus.features {
        if store.upsert_feature_entry(feature).await? {
            features_changed += 1;
        }
    }
    let mut aliases_changed = 0usize;
    for alias in &corpus.aliases {
        if store.upsert_legacy_alias(alias).await? {
            aliases_changed += 1;
        }
    }

    let anything_changed =
        pages_changed + pages_removed + tools_changed + features_changed + aliases_changed > 0;
    let version_metadata_changed = existing_version.as_ref().is_some_and(|row| {
        row.seed_content_hash != seed_hash
            || row.page_count != corpus.pages.len() as i32
            || row.tool_count != corpus.tools.len() as i32
            || row.feature_count != corpus.features.len() as i32
    });
    let version_receipt = if anything_changed
        || existing_version.is_none()
        || version_metadata_changed
    {
        Some(
            store
                .record_version_with_receipt(
                    USER_MANUAL_VERSION,
                    &seed_hash,
                    corpus.pages.len() as i32,
                    corpus.tools.len() as i32,
                    corpus.features.len() as i32,
                    json!({
                        "seed_content_hash": seed_hash,
                        "page_receipts": page_receipts,
                        "pages_changed": pages_changed,
                        "pages_removed": pages_removed,
                        "tools_changed": tools_changed,
                        "features_changed": features_changed,
                        "aliases_changed": aliases_changed,
                    }),
                    "WP-KERNEL-009 MT-193..MT-208 built-in seed corpus",
                )
                .await?,
        )
    } else {
        None
    };

    Ok(SeedReport {
        manual_version: USER_MANUAL_VERSION.into(),
        seed_content_hash: seed_hash,
        pages_total: corpus.pages.len(),
        pages_changed,
        pages_removed,
        tools_total: corpus.tools.len(),
        tools_changed,
        features_total: corpus.features.len(),
        features_changed,
        aliases_total: corpus.aliases.len(),
        aliases_changed,
        version_receipt_event_id: version_receipt,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;

    /// The check of the push route accepts the request of the manual, so its fixed values, the derived site, the hash,
    /// the client id inside the update and the state vectors agree with the code. The text and the registry row name
    /// every field of the envelope.
    #[test]
    fn the_push_request_of_the_crdt_page_passes_the_check_of_the_route() {
        use crate::kernel::crdt::actor_site::derive_knowledge_site_id;
        use crate::kernel::crdt::yjs_bridge::{validate_yjs_update_envelope, YjsUpdateEnvelopeV1};

        let page = page_crdt_surface();
        let section = page
            .sections
            .iter()
            .find(|section| section.title == "Push an update")
            .expect("the CRDT page has the section");
        let (_, rest) = section
            .body_md
            .split_once("```json\n")
            .expect("the text has the request");
        let (request, _) = rest.split_once("\n```").expect("the request ends");
        let request: serde_json::Value =
            serde_json::from_str(request).expect("the request is JSON");
        assert_eq!(section.body_json.as_ref(), Some(&request));

        let sent = &request["envelope"];
        let envelope: YjsUpdateEnvelopeV1 =
            serde_json::from_value(sent.clone()).expect("every field is there");
        assert_eq!(
            &serde_json::to_value(&envelope).expect("the envelope is JSON"),
            sent,
            "and no other"
        );
        let checked =
            validate_yjs_update_envelope(&envelope).expect("the route accepts the request");
        assert_eq!(envelope.document_schema_id, RICH_DOCUMENT_SCHEMA_ID);
        assert!(checked.before.is_empty(), "a new draft");
        let mut next = checked.before.clone();
        next.increment(&envelope.site_id);
        assert_eq!(checked.after, next, "exactly one step");

        let site = derive_knowledge_site_id(
            &envelope.workspace_id,
            &envelope.crdt_document_id,
            &checked.actor,
        );
        let client_id = format!(
            "the client id {}, from the digits `{:08x}`",
            site.yjs_client_id, site.yjs_client_id
        );
        assert!(section.body_md.contains(&client_id), "{client_id}");
        assert!(site
            .site_id
            .starts_with(&format!("site-{:08x}", site.yjs_client_id)));

        let row = wp009_surface_registry()
            .iter()
            .find(|surface| surface.surface_id == "knowledge.crdt.push")
            .expect("the push route is registered");
        assert!(
            row.expected_input.contains(page.slug.as_str())
                && row.expected_input.contains("'Push an update'")
        );
        let (rules, _) = section
            .body_md
            .split_once("```json")
            .expect("the text has the request");
        for field in sent.as_object().expect("the envelope is an object").keys() {
            assert!(
                row.expected_input.contains(field.as_str()),
                "the registry row lacks {field}"
            );
            assert!(
                rules.contains(&format!("`{field}`")),
                "the text lacks {field}"
            );
        }
    }

    /// The consent page tells in which order an operator-chat cloud launch binds its two artifacts.
    #[test]
    fn cloud_projection_consent_page_documents_operator_chat_artifact_binding_order() {
        let corpus = seed_corpus();
        let page = corpus
            .pages
            .iter()
            .find(|page| page.slug == "model-lane-cloud-projection-consent")
            .expect("cloud ProjectionPlan/ConsentReceipt page is seeded");
        let body = page
            .sections
            .iter()
            .map(|section| section.body_md.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        let mut rest = body.as_str();
        for required in [
            "operator-chat cloud launches precompute deterministic ArtifactStore refs",
            "cloud-input.json",
            "cloud-projection-payload.json",
            "after `spawn_session` records the ModelLaneRun",
            "ModelLaneStore::record_context_bundle_artifact_binding",
            "before output capture",
        ] {
            let at = rest.find(required).unwrap_or_else(|| {
                panic!("cloud ProjectionPlan/ConsentReceipt page must document {required} in this order")
            });
            rest = &rest[at + required.len()..];
        }
    }

    #[test]
    fn corpus_slugs_are_unique_and_kebab() {
        let corpus = seed_corpus();
        let mut slugs = BTreeSet::new();
        for page in &corpus.pages {
            assert!(slugs.insert(page.slug.clone()), "dup slug {}", page.slug);
            assert_eq!(page.slug, page.slug.to_lowercase());
            assert!(!page.slug.contains(' '));
            assert!(!page.sections.is_empty(), "{} has no sections", page.slug);
        }
    }

    #[test]
    fn every_section_body_json_matches_the_surreal_object_contract() {
        for page in seed_corpus().pages {
            for section in page.sections {
                if let Some(body_json) = section.body_json {
                    assert!(
                        body_json.is_object(),
                        "{}.{} body_json must be an object for the embedded SurrealDB schema",
                        page.slug,
                        section.title
                    );
                }
            }
        }
    }

    #[test]
    fn page_anchor_identities_are_unique_for_the_surreal_index() {
        for page in seed_corpus().pages {
            let mut identities = BTreeSet::new();
            for anchor in page.anchors {
                let identity = (
                    anchor.anchor_kind,
                    anchor.anchor_value.clone(),
                    anchor.http_method,
                );
                assert!(
                    identities.insert(identity),
                    "{} repeats anchor identity ({}, {}, {})",
                    page.slug,
                    anchor.anchor_kind,
                    anchor.anchor_value,
                    anchor.http_method
                );
            }
        }
    }

    #[test]
    fn every_registry_surface_group_page_slug_exists_in_the_corpus() {
        let corpus = seed_corpus();
        let slugs: BTreeSet<_> = corpus.pages.iter().map(|page| page.slug.as_str()).collect();
        for surface in wp009_surface_registry() {
            let slug = surface.group.page_slug();
            assert!(slugs.contains(slug), "registry surface {} maps to missing page {slug}", surface.surface_id);
        }
    }

    #[test]
    fn toc_links_every_page_and_every_page_is_reachable() {
        let corpus = seed_corpus();
        let slugs: BTreeSet<String> = corpus.pages.iter().map(|p| p.slug.clone()).collect();
        // Every page_link anchor targets an existing page (no dangling links).
        for page in &corpus.pages {
            for anchor in &page.anchors {
                if anchor.anchor_kind == "page_link" {
                    assert!(
                        slugs.contains(&anchor.anchor_value),
                        "{} links to missing page {}",
                        page.slug,
                        anchor.anchor_value
                    );
                }
            }
        }
        // Every non-TOC page is reachable from manual-toc (BFS over page_link).
        let mut reachable = BTreeSet::new();
        let mut queue = vec!["manual-toc".to_string()];
        while let Some(slug) = queue.pop() {
            if !reachable.insert(slug.clone()) {
                continue;
            }
            if let Some(page) = corpus.pages.iter().find(|p| p.slug == slug) {
                for anchor in &page.anchors {
                    if anchor.anchor_kind == "page_link" {
                        queue.push(anchor.anchor_value.clone());
                    }
                }
            }
        }
        for slug in &slugs {
            assert!(
                reachable.contains(slug),
                "page {} is not reachable from manual-toc",
                slug
            );
        }
    }

    #[test]
    fn every_registry_surface_is_anchor_covered_in_the_corpus() {
        // The MT-195 build-update gate, compile-time edition: every registry
        // surface must be documented by an http_route anchor on some page.
        let corpus = seed_corpus();
        let mut covered = BTreeSet::new();
        for page in &corpus.pages {
            for anchor in &page.anchors {
                if anchor.anchor_kind == "http_route" {
                    covered.insert((anchor.http_method, anchor.anchor_value.clone()));
                }
            }
        }
        for s in wp009_surface_registry() {
            assert!(
                covered.contains(&(s.method, s.route.to_string())),
                "registry surface {} {} ({}) has NO UserManual route anchor — \
                 update the seed corpus in the same implementation unit (spec 10.15.8)",
                s.method,
                s.route,
                s.surface_id
            );
        }
    }

    #[test]
    fn tool_catalog_covers_registry_and_legacy_without_id_collisions() {
        let corpus = seed_corpus();
        let mut ids = BTreeSet::new();
        for tool in &corpus.tools {
            assert!(
                ids.insert(tool.tool_id.clone()),
                "dup tool id {}",
                tool.tool_id
            );
        }
        for s in wp009_surface_registry() {
            assert!(
                ids.contains(s.surface_id),
                "registry surface {} missing from tool catalog",
                s.surface_id
            );
        }
        for command in crate::model_manual::model_manual().command_reference {
            assert!(
                ids.contains(command.id),
                "legacy command {} missing from tool catalog",
                command.id
            );
        }
    }

    #[test]
    fn corpus_hash_is_deterministic() {
        assert_eq!(corpus_hash(&seed_corpus()), corpus_hash(&seed_corpus()));
    }

    #[test]
    fn quickstart_pages_cover_all_contract_areas() {
        let corpus = seed_corpus();
        for area in QUICKSTART_AREAS {
            let slug = format!("quickstart-{area}");
            assert!(
                corpus.pages.iter().any(|p| p.slug == slug),
                "missing quickstart page {slug}"
            );
        }
    }

    #[test]
    fn mt137_manual_covers_embedded_lifecycle_persistence() {
        let page = seed_corpus()
            .pages
            .into_iter()
            .find(|page| page.slug == "embedded-store-recovery")
            .expect("embedded storage behavior page");
        let body = page
            .sections
            .iter()
            .map(|section| section.body_md.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        for required in [
            "kernel_process_lifecycle",
            "kernel_session_checkpoint",
            "kernel_event_ledger",
            "Every duplicate checkpoint id is ignored without replacing the original row",
            "later independent checkpoints in the same retained batch still persist",
            "stable event id and idempotency key",
            "no legacy server database compatibility or fallback path",
        ] {
            assert!(
                body.contains(required),
                "missing MT-137 manual text: {required}"
            );
        }
    }

    #[test]
    fn mt138_manual_covers_atelier_storage_authority_and_restart_gate() {
        let page = seed_corpus()
            .pages
            .into_iter()
            .find(|page| page.slug == "atelier-storage-authority")
            .expect("Atelier storage authority page");
        let body = page
            .sections
            .iter()
            .map(|section| section.body_md.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        for required in [
            "global Surreal bootstrap",
            "AtelierStore::bootstrap_schema",
            "AtelierStore::ensure_schema",
            "every canonical `atelier_*` table",
            "fields, indexes, and events, not only table names",
            "one shared bootstrap mutex",
            "DDL applies in one transaction",
            "fails startup closed",
            "bootstrap_builtin_command_corpus",
            "removes obsolete builtin descriptors and blocked records",
            "no corpus mutation, timestamp refresh, or event append",
            "Restarting reopens the same data directory",
            "There is no legacy server database, alternate local database, in-memory, mock, compatibility, or fallback database path",
            "ordinary `400`, `404`, and `409` domain outcomes",
            "Divergent lineage is refused, not overwritten",
            "GET /atelier/overview",
            "GET /atelier/command-corpus",
        ] {
            assert!(
                body.contains(required),
                "missing MT-138 manual text: {required}"
            );
        }
    }

    #[test]
    fn mt139_manual_covers_declarative_schema_authority() {
        let page = seed_corpus()
            .pages
            .into_iter()
            .find(|page| page.slug == "atelier-storage-authority")
            .expect("Atelier storage authority page");
        let body = page
            .sections
            .iter()
            .map(|section| section.body_md.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        let schema_authority = page
            .sections
            .iter()
            .find(|section| section.section_kind == "schema")
            .and_then(|section| section.body_json.as_ref())
            .expect("schema authority machine-readable contract");
        let predecessor_transition = &schema_authority["supported_predecessor_transition"];
        assert_eq!(
            predecessor_transition["allowlist"].as_str(),
            Some("exact_state_schema_info_and_61_row_predecessor_registry_sha256")
        );
        assert_eq!(
            predecessor_transition["registry_rewrite"].as_str(),
            // MT-142 re-pin: the title-anchor registry row makes the current registry 63 rows.
            Some("61_historical_migration_file_rows_to_63_current_schema_source_rows")
        );
        for required in [
            "schema.surql",
            "GENERATED_SURREALQL_SHA256",
            "DECLARATIVE_SCHEMA_CATALOG_SHA256",
            "ROUTING_SUCCESSOR_BASE_INFO",
            "ROUTING_SUCCESSOR_PRODUCTION_INFO",
            "`EXPECTED_SCHEMA_INFO_SHA256` is not a live check",
            "HANDSHAKE_SURREAL_SCHEMA_UNSUPPORTED_LINEAGE",
            "surrealdb 3.2.0",
            "close/reopen",
            "fail_closed",
        ] {
            assert!(
                body.contains(required),
                "missing MT-139 manual text: {required}"
            );
        }
        assert_eq!(
            schema_authority["proof_layers"],
            json!([
                "GENERATED_SURREALQL_SHA256",
                "DECLARATIVE_SCHEMA_CATALOG_SHA256",
                "ROUTING_SUCCESSOR_BASE_INFO",
                "ROUTING_SUCCESSOR_PRODUCTION_INFO"
            ]),
            "the listed proof layers must be the pins that are checked"
        );
        // The documented counts are the schema's own pinned constants, so a schema
        // re-pin that does not update this page fails here.
        let schema_source = mt142_read(&mt142_crate_root().join("src/storage/surreal/schema.rs"));
        let pinned = |name: &str| -> u64 {
            let declaration = format!("const {name}: usize = ");
            let mut values = schema_source
                .lines()
                .filter_map(|line| line.trim_start().strip_prefix(declaration.as_str()))
                .map(|value| {
                    value
                        .trim_end()
                        .trim_end_matches(';')
                        .parse::<u64>()
                        .unwrap_or_else(|error| panic!("{name} is not a literal: {error}"))
                });
            let value = values
                .next()
                .unwrap_or_else(|| panic!("{name} is not declared in schema.rs"));
            assert!(values.next().is_none(), "{name} is declared more than once");
            value
        };
        let grouped = |value: u64| {
            if value < 1000 {
                value.to_string()
            } else {
                format!("{},{:03}", value / 1000, value % 1000)
            }
        };
        let counts = &schema_authority["catalog_counts"];
        for (key, label, expected) in [
            ("tables", "tables", pinned("TABLE_DEFINITION_COUNT")),
            (
                "authored_fields",
                "authored fields",
                pinned("SOURCE_FIELD_DEFINITION_COUNT")
                    + pinned("FLEXIBLE_WILDCARD_FIELD_DEFINITION_COUNT"),
            ),
            ("indexes", "indexes", pinned("INDEX_DEFINITION_COUNT")),
            ("events", "events", pinned("EVENT_DEFINITION_COUNT")),
        ] {
            assert_eq!(
                counts[key].as_u64(),
                Some(expected),
                "schema count {key} drifted from schema.rs"
            );
            let required = format!("{} {label}", grouped(expected));
            assert!(
                body.contains(&required),
                "missing MT-139 manual count: {required}"
            );
        }
        assert_eq!(
            counts["views"].as_u64(),
            Some(pinned("VIEW_DEFINITION_COUNT"))
        );
        assert_eq!(
            counts["sequences"].as_u64(),
            Some(pinned("SEQUENCE_DEFINITION_COUNT"))
        );
    }

    // -----------------------------------------------------------------------
    // MT-142 (AC-142-11, PT-142-10): the swarm page is pinned to the code.
    // -----------------------------------------------------------------------

    fn mt142_page() -> NewUserManualPage {
        seed_corpus()
            .pages
            .into_iter()
            .find(|page| page.slug == SURREAL_SWARM_PAGE_SLUG)
            .expect("MT-142 swarm concurrency page")
    }

    fn mt142_body(page: &NewUserManualPage) -> String {
        page.sections
            .iter()
            .map(|section| section.body_md.as_str())
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn mt142_section_json<'a>(page: &'a NewUserManualPage, title: &str) -> &'a serde_json::Value {
        page.sections
            .iter()
            .find(|section| section.title == title)
            .and_then(|section| section.body_json.as_ref())
            .unwrap_or_else(|| panic!("MT-142 section '{title}' must carry body_json"))
    }

    fn mt142_crate_root() -> std::path::PathBuf {
        std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
    }

    fn mt142_read(path: &std::path::Path) -> String {
        std::fs::read_to_string(path)
            .unwrap_or_else(|error| panic!("read {}: {error}", path.display()))
    }

    /// `pub <name>:` fields of the struct whose declaration line is `header`.
    fn mt142_struct_fields(source: &str, header: &str) -> Vec<String> {
        let mut fields = Vec::new();
        let mut inside = false;
        for line in source.lines() {
            let trimmed = line.trim();
            if !inside {
                inside = trimmed == header;
                continue;
            }
            if trimmed == "}" {
                break;
            }
            if let Some((name, _)) = trimmed
                .strip_prefix("pub ")
                .and_then(|rest| rest.split_once(':'))
            {
                fields.push(name.trim().to_string());
            }
        }
        assert!(!fields.is_empty(), "no fields parsed under `{header}`");
        fields
    }

    /// Variant names of the enum whose declaration line is `header`.
    fn mt142_enum_variants(source: &str, header: &str) -> Vec<String> {
        let mut variants = Vec::new();
        let mut inside = false;
        for line in source.lines() {
            let trimmed = line.trim();
            if !inside {
                inside = trimmed == header;
                continue;
            }
            if trimmed == "}" {
                break;
            }
            if trimmed.is_empty() || trimmed.starts_with("//") || trimmed.starts_with("#[") {
                continue;
            }
            let name: String = trimmed
                .chars()
                .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
                .collect();
            if !name.is_empty() {
                variants.push(name);
            }
        }
        assert!(!variants.is_empty(), "no variants parsed under `{header}`");
        variants
    }

    /// serde `rename_all = "snake_case"` spelling of a CamelCase variant name.
    fn mt142_snake(name: &str) -> String {
        let mut out = String::new();
        for (index, ch) in name.chars().enumerate() {
            if ch.is_ascii_uppercase() {
                if index > 0 {
                    out.push('_');
                }
                out.push(ch.to_ascii_lowercase());
            } else {
                out.push(ch);
            }
        }
        out
    }

    /// Lane B swarm test sources: `tests/surreal_swarm_*.rs`, everything under
    /// `tests/swarm_support/`, the modules those files include through
    /// `mod x;` / `#[path = ".."] mod x;` (transitively), and the canonical
    /// embedded fixture `src/storage/tests.rs` when the corpus opens it through
    /// `embedded_test_backend`.
    fn mt142_swarm_test_corpus() -> (Vec<std::path::PathBuf>, String) {
        fn canonical(path: &std::path::Path) -> std::path::PathBuf {
            dunce::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
        }
        fn push_rs_files(dir: &std::path::Path, files: &mut Vec<std::path::PathBuf>) {
            let Ok(entries) = std::fs::read_dir(dir) else {
                return;
            };
            let mut paths: Vec<_> = entries.flatten().map(|entry| entry.path()).collect();
            paths.sort();
            for path in paths {
                if path.is_dir() {
                    push_rs_files(&path, files);
                } else if path.extension().is_some_and(|ext| ext == "rs") {
                    let path = canonical(&path);
                    if !files.contains(&path) {
                        files.push(path);
                    }
                }
            }
        }

        let crate_root = mt142_crate_root();
        let tests_dir = crate_root.join("tests");
        let mut files: Vec<std::path::PathBuf> = Vec::new();
        let mut roots: Vec<_> = std::fs::read_dir(&tests_dir)
            .expect("read tests/")
            .flatten()
            .map(|entry| entry.path())
            .filter(|path| {
                path.is_file()
                    && path
                        .file_name()
                        .and_then(|name| name.to_str())
                        .is_some_and(|name| {
                            name.starts_with("surreal_swarm_") && name.ends_with(".rs")
                        })
            })
            .collect();
        roots.sort();
        for root in roots {
            files.push(canonical(&root));
        }
        push_rs_files(&tests_dir.join("swarm_support"), &mut files);

        let mut index = 0;
        while index < files.len() {
            let file = files[index].clone();
            let dir = file.parent().expect("test file parent").to_path_buf();
            let source = mt142_read(&file);
            let mut pending_path: Option<String> = None;
            for line in source.lines() {
                let trimmed = line.trim();
                if let Some(rest) = trimmed.strip_prefix("#[path = \"") {
                    pending_path = rest.split('"').next().map(str::to_string);
                    continue;
                }
                if trimmed.starts_with("#[") || trimmed.starts_with("#![") {
                    continue;
                }
                let declaration = trimmed.strip_prefix("pub ").unwrap_or(trimmed);
                let Some(rest) = declaration.strip_prefix("mod ") else {
                    pending_path = None;
                    continue;
                };
                let name = rest.trim_end_matches(';').trim();
                if !name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
                    pending_path = None;
                    continue;
                }
                let candidates = match pending_path.take() {
                    Some(relative) => vec![dir.join(relative)],
                    None => vec![
                        dir.join(format!("{name}.rs")),
                        dir.join(name).join("mod.rs"),
                    ],
                };
                for candidate in candidates {
                    if candidate.is_file() {
                        let candidate = canonical(&candidate);
                        if !files.contains(&candidate) {
                            files.push(candidate);
                        }
                    }
                }
            }
            index += 1;
        }

        let mut text = files
            .iter()
            .map(|file| mt142_read(file))
            .collect::<Vec<_>>()
            .join("\n");
        if text.contains("embedded_test_backend") {
            let fixture = canonical(&crate_root.join("src/storage/tests.rs"));
            text.push('\n');
            text.push_str(&mt142_read(&fixture));
            files.push(fixture);
        }
        (files, text)
    }

    /// MT-142 (AC-142-11, PT-142-10) self-consistency: the swarm page exists
    /// under its slug, names every `SwarmLoadReport` field and verdict
    /// vocabulary read from `storage/surreal/swarm_load_report.rs` (never a
    /// copied list), states `RetryPolicy::CONTRACT` and its schedule, both
    /// load-profile commands, the retry-exhaustion conflict code, the
    /// multi-process prohibition, and the shutdown defaults from the code.
    #[test]
    fn mt142_manual_covers_surreal_swarm_concurrency_and_load() {
        use crate::storage::surreal::keyed_lock::KeyedLockRegistry;
        use crate::storage::surreal::retry::RetryPolicy;
        use crate::storage::surreal::swarm_load_report::{
            EngineMode, RemoteProofStatus, REQUIRED_OPERATION_CLASSES, SWARM_LOAD_REPORT_SCHEMA_ID,
        };
        let corpus = seed_corpus();
        let toc = corpus
            .pages
            .iter()
            .find(|page| page.slug == "manual-toc")
            .expect("manual-toc");
        assert!(
            toc.anchors.iter().any(|anchor| {
                anchor.anchor_kind == "page_link" && anchor.anchor_value == SURREAL_SWARM_PAGE_SLUG
            }),
            "manual-toc must link {SURREAL_SWARM_PAGE_SLUG}"
        );
        let page = mt142_page();
        assert_eq!(page.page_kind, "surface_guide");
        let body = mt142_body(&page);

        // Report fields come from the schema source so a field added, renamed
        // or removed by the storage lane fails this test.
        let report_source =
            mt142_read(&mt142_crate_root().join("src/storage/surreal/swarm_load_report.rs"));
        let fields = mt142_struct_fields(&report_source, "pub struct SwarmLoadReport {");
        assert!(
            fields.len() >= 31,
            "SwarmLoadReport has {} fields; the contract lists 30 plus machine_context",
            fields.len()
        );
        let report_json = mt142_section_json(&page, "Reading hsk.surreal_swarm_load_report@1");
        let documented: Vec<&str> = report_json["fields"]
            .as_array()
            .expect("fields array")
            .iter()
            .map(|value| value.as_str().expect("field name"))
            .collect();
        for field in &fields {
            assert!(
                body.contains(&format!("`{field}`")),
                "missing MT-142 manual text for report field: {field}"
            );
            assert!(
                documented.contains(&field.as_str()),
                "body_json fields list lacks report field {field}"
            );
        }
        for field in &documented {
            assert!(
                fields.iter().any(|actual| actual == field),
                "page documents phantom report field {field}"
            );
        }
        // Nested field vocabularies the page teaches a model to read.
        for (header, owner) in [
            ("pub struct EffectiveParallelism {", "effective_parallelism"),
            ("pub struct LoadBudgets {", "budgets"),
        ] {
            for field in mt142_struct_fields(&report_source, header) {
                assert!(
                    body.contains(&format!("`{field}")),
                    "missing MT-142 manual text for {owner} field: {field}"
                );
            }
        }
        assert!(body.contains(SWARM_LOAD_REPORT_SCHEMA_ID));
        assert_eq!(report_json["schema_id"], SWARM_LOAD_REPORT_SCHEMA_ID);

        // Verdict vocabularies come from the enum sources; the snake_case
        // converter is pinned to serde's own rendering first.
        assert_eq!(
            serde_json::to_value(RemoteProofStatus::NotRunUnconfigured).expect("serializes"),
            mt142_snake("NotRunUnconfigured")
        );
        assert_eq!(
            serde_json::to_value(EngineMode::EmbeddedRocksDb).expect("serializes"),
            mt142_snake("EmbeddedRocksDb")
        );
        for (header, json_key) in [
            ("pub enum IntegrityVerdict {", "integrity_verdict"),
            ("pub enum RemoteProofStatus {", "remote_proof_status"),
            ("pub enum FailureClass {", "failure_classes"),
            ("pub enum EngineMode {", "engine_mode"),
            ("pub enum BudgetVerdict {", "budget_verdict"),
            ("pub enum BudgetLabel {", "budget_label"),
        ] {
            let variants = mt142_enum_variants(&report_source, header);
            let listed = report_json[json_key].as_array().expect(json_key);
            assert_eq!(
                listed.len(),
                variants.len(),
                "body_json {json_key} drifted from `{header}`"
            );
            for variant in variants {
                let snake = mt142_snake(&variant);
                assert!(
                    body.contains(&format!("`{snake}`")),
                    "missing MT-142 manual text for {json_key} value: {snake}"
                );
                assert!(
                    listed
                        .iter()
                        .any(|value| value.as_str() == Some(snake.as_str())),
                    "body_json {json_key} lacks {snake}"
                );
            }
        }
        for class in REQUIRED_OPERATION_CLASSES {
            let name = serde_json::to_value(class).expect("serializes");
            let name = name.as_str().expect("snake_case class name");
            assert!(
                body.contains(&format!("`{name}`")),
                "missing MT-142 manual text for required operation class: {name}"
            );
        }

        // Retry policy numbers and schedule come from the code constant.
        let policy = RetryPolicy::CONTRACT;
        let retry_json =
            &mt142_section_json(&page, "Contention, retry, and retry exhaustion")["retry_policy"];
        let millis =
            |duration: std::time::Duration| u64::try_from(duration.as_millis()).expect("fits u64");
        assert_eq!(
            retry_json["base_delay_ms"].as_u64(),
            Some(millis(policy.base_delay))
        );
        assert_eq!(
            retry_json["maximum_delay_ms"].as_u64(),
            Some(millis(policy.maximum_delay))
        );
        assert_eq!(
            retry_json["maximum_attempts"].as_u64(),
            Some(u64::from(policy.maximum_attempts))
        );
        assert_eq!(
            retry_json["maximum_elapsed_ms"].as_u64(),
            Some(millis(policy.maximum_elapsed))
        );
        let schedule: Vec<u64> = (0..policy.effective_maximum_attempts().saturating_sub(1))
            .map(|retry_index| millis(policy.backoff_upper_bound(retry_index)))
            .collect();
        let documented_schedule: Vec<u64> = retry_json["sleep_upper_bounds_ms"]
            .as_array()
            .expect("sleep_upper_bounds_ms")
            .iter()
            .map(|value| value.as_u64().expect("ms"))
            .collect();
        assert_eq!(
            documented_schedule, schedule,
            "documented sleep schedule drifted"
        );
        assert_eq!(
            retry_json["worst_case_sleep_sum_ms"].as_u64(),
            Some(schedule.iter().sum::<u64>())
        );
        // The worst-case wall clock for one logical mutation is derived from the
        // constants, so raising either the attempt count or the statement bound
        // fails here instead of leaving a stale number on the page.
        for required in [
            format!("NOT {} x that", policy.maximum_attempts),
            format!("default {} s", DEFAULT_STATEMENT_TIMEOUT.as_secs()),
            format!("whole {} ms", millis(policy.maximum_elapsed)),
        ] {
            assert!(
                body.contains(&required),
                "missing MT-142 manual text for the one-mutation bound: {required}"
            );
        }
        let mutation_bound = &mt142_section_json(&page, "Contention, retry, and retry exhaustion")
            ["one_logical_mutation_bound"];
        assert_eq!(
            mutation_bound["worst_case"].as_str(),
            Some("one statement_timeout (not maximum_attempts x statement_timeout)")
        );

        let schedule_text = schedule
            .iter()
            .map(u64::to_string)
            .collect::<Vec<_>>()
            .join(", ");
        for required in [
            format!("{} ms base delay", millis(policy.base_delay)),
            format!("{} ms cap", millis(policy.maximum_delay)),
            format!("{} attempts", policy.maximum_attempts),
            format!("{} ms maximum elapsed", millis(policy.maximum_elapsed)),
            format!("{schedule_text} ms"),
            format!("worst case {} ms of sleep", schedule.iter().sum::<u64>()),
            "full jitter".to_string(),
        ] {
            assert!(
                body.contains(&required),
                "missing MT-142 manual text: {required}"
            );
        }

        // Codes, commands, prohibitions, report rules, shutdown symbols.
        for required in [
            "HSK-STORAGE-RETRY-EXHAUSTED",
            "HSK-KRD-SAVE-STALE",
            "HSK-KIDEM-RACE",
            "HSK-STORAGE-LOCK-WAIT-TIMEOUT",
            "StatementTimeout",
            "knowledge_rich_document_title_anchors",
            "keyed-lock shaping is inert for HTTP traffic",
            "`db_for`",
            "engine timeouts are OFF by default",
            "EVERY data operation of EVERY store",
            "D-142-4",
            "`call_boundary_high_water`",
            "`engine_window_lease_high_water`",
            "`diagnostics.concurrency_measures`",
            "`effective_parallelism`",
            "`budget_verdict`",
            "`expected_stale_or_conflict`",
            "`lease_high_water()`",
            "MT-142-D-006-DERIVED-BACKLINK-STALENESS",
            "`replace_knowledge_document_backlinks`",
            "bounds the SLEEP SCHEDULE, not the operation",
            "`SurrealStorage::with_operation_deadline`",
            "HSK-STORAGE-NO-RETRY-WINDOW",
            "`no_retry_window`: the budget ended before any replay could run, so `attempts=1`",
            "a caller deadline later than 2000 ms is honoured in full",
            "`RUST_TEST_THREADS=1`",
            "`SWARM_TEMPLATE_BOOTSTRAP_MS`",
            "4,467 DDL statements",
            "ddl_apply_ms=358385",
            "surrealdb 3.2.0",
            "A second process on the same store path is NOT supported",
            "a second embedded engine on the same path inside this process is NOT supported",
            "never describe them, or any same-path second engine, as distributed concurrency or as a distributed proof",
            "do not simulate a remote topology by opening the same store path twice",
            "`not_run` means no samples; it is NOT a zero-latency pass",
            "`{ numerator, denominator, rate }`",
            "never read `rate` without its numerator and denominator",
            "`not_run_unconfigured` is never a PASS",
            "`measured`",
            "ShutdownReport { drained, cancelled, elapsed }",
            "RICH_DOCUMENT_MUTATION_LOCK",
            "KNOWLEDGE_UPSERT_LOCK",
            "HANDSHAKE_SWARM_EXTENDED=1",
            "HANDSHAKE_SWARM_SEED",
            "HANDSHAKE_SWARM_LOAD_REPORT_DIR",
            "HANDSHAKE_ARTIFACTS_ROOT",
            "HANDSHAKE_WORKSPACE_ROOT",
        ] {
            assert!(body.contains(required), "missing MT-142 manual text: {required}");
        }
        let runbook = mt142_section_json(
            &page,
            "Running the deterministic CI profile and the extended local profile",
        );
        let commands = runbook["commands"].as_array().expect("commands");
        for profile in ["ci_deterministic", "extended_local"] {
            assert!(
                commands.iter().any(|command| command["profile"] == profile),
                "missing MT-142 load-profile command: {profile}"
            );
        }
        for command in commands {
            let text = command["command"].as_str().expect("command string");
            assert!(text.starts_with("cargo test "), "{text}");
            assert!(
                text.contains("--features surreal-test-support,test-utils"),
                "{text}"
            );
            assert!(
                body.contains(text),
                "command not in the page text verbatim: {text}"
            );
        }
        // Shutdown defaults, the ShutdownReport shape and every runtime symbol the
        // page names come from the storage sources.
        let shutdown_json = mt142_section_json(&page, "Shutdown under load and the ShutdownReport");
        for (key, default, symbol) in [
            (
                "shutdown_wait_default_ms",
                DEFAULT_SHUTDOWN_WAIT,
                "DEFAULT_SHUTDOWN_WAIT",
            ),
            (
                "drain_grace_default_ms",
                DEFAULT_DRAIN_GRACE,
                "DEFAULT_DRAIN_GRACE",
            ),
            (
                "statement_timeout_default_ms",
                DEFAULT_STATEMENT_TIMEOUT,
                "DEFAULT_STATEMENT_TIMEOUT",
            ),
            (
                "engine_query_timeout_opt_in_ms",
                DEFAULT_ENGINE_QUERY_TIMEOUT,
                "DEFAULT_ENGINE_QUERY_TIMEOUT",
            ),
            (
                "engine_transaction_timeout_opt_in_ms",
                DEFAULT_ENGINE_TRANSACTION_TIMEOUT,
                "DEFAULT_ENGINE_TRANSACTION_TIMEOUT",
            ),
        ] {
            assert_eq!(
                shutdown_json[key].as_u64(),
                Some(millis(default)),
                "body_json {key} drifted"
            );
            let required = format!("`{symbol}` {} s", default.as_secs());
            assert!(
                body.contains(&required),
                "missing MT-142 manual text: {required}"
            );
        }
        let crate_root = mt142_crate_root();
        let surreal_source = mt142_read(&crate_root.join("src/storage/surreal.rs"));
        let report_fields = mt142_struct_fields(&surreal_source, "pub struct ShutdownReport {");
        let documented_report_fields: Vec<&str> = shutdown_json["report"]["fields"]
            .as_array()
            .expect("report fields")
            .iter()
            .map(|value| value.as_str().expect("field name"))
            .collect();
        assert_eq!(
            documented_report_fields, report_fields,
            "ShutdownReport fields drifted"
        );
        for field in &report_fields {
            assert!(
                body.contains(&format!("`{field}")),
                "missing MT-142 manual text for ShutdownReport field: {field}"
            );
        }
        let storage_sources = [
            surreal_source,
            mt142_read(&crate_root.join("src/storage/surreal/database.rs")),
            mt142_read(&crate_root.join("src/storage/surreal/knowledge.rs")),
            mt142_read(&crate_root.join("src/storage/surreal/retry.rs")),
        ]
        .join("\n");
        for symbol in shutdown_json["runtime_symbols"]
            .as_array()
            .expect("runtime_symbols")
        {
            let symbol = symbol.as_str().expect("symbol");
            let leaf = symbol.rsplit("::").next().expect("symbol leaf");
            assert!(
                storage_sources.contains(leaf),
                "storage sources no longer define {symbol}; update the MT-142 manual"
            );
            assert!(
                body.contains(leaf),
                "manual text does not name runtime symbol {symbol}"
            );
        }
        for code in [
            "HSK-STORAGE-RETRY-EXHAUSTED",
            "HSK-STORAGE-NO-RETRY-WINDOW",
            "HSK-STORAGE-LOCK-WAIT-TIMEOUT",
        ] {
            assert!(
                storage_sources.contains(&format!("\"{code}\"")),
                "storage sources no longer define conflict code {code}"
            );
        }
        let swarm_json = mt142_section_json(&page, "Safe parallel swarm use");
        assert_eq!(
            swarm_json["keyed_lock"]["idle_entry_bound"].as_u64(),
            Some(u64::try_from(KeyedLockRegistry::keyed().entry_count()).expect("fits u64"))
        );
    }

    /// MT-142 no-context runbook: every command the page documents names a
    /// `tests/<target>.rs` that exists (and, when it names a test, that test
    /// fn is defined there); every env var the page names is read by the swarm
    /// test sources (`read_by_swarm_tests`) or by its declared consumer file;
    /// every printed marker the page teaches a model to look for is emitted by
    /// those sources.
    #[test]
    fn mt142_manual_runbook_targets_and_env_vars_exist() {
        let page = mt142_page();
        let body = mt142_body(&page);
        let runbook = mt142_section_json(
            &page,
            "Running the deterministic CI profile and the extended local profile",
        );
        let crate_root = mt142_crate_root();
        let tests_dir = crate_root.join("tests");
        let (files, corpus) = mt142_swarm_test_corpus();
        assert!(
            !files.is_empty(),
            "no tests/surreal_swarm_*.rs target exists; the runbook documents nothing real"
        );

        for command in runbook["commands"].as_array().expect("commands") {
            let target = command["target"].as_str().expect("target");
            let text = command["command"].as_str().expect("command string");
            let target_file = tests_dir.join(format!("{target}.rs"));
            assert!(
                target_file.is_file(),
                "documented target {target} has no {}",
                target_file.display()
            );
            assert!(
                text.contains(&format!("--test {target} ")),
                "command does not run --test {target}: {text}"
            );
            assert!(
                body.contains(text),
                "command not in the page text verbatim: {text}"
            );
            if let Some(filter) = command["test_filter"].as_str() {
                let source = mt142_read(&target_file);
                assert!(
                    source.contains(&format!("fn {filter}(")),
                    "{target}.rs defines no test fn {filter}"
                );
                assert!(
                    text.contains(&format!(" {filter} ")),
                    "command does not select {filter}: {text}"
                );
            }
        }

        for env in runbook["env_vars"].as_array().expect("env_vars") {
            let name = env["name"].as_str().expect("env var name");
            assert!(
                body.contains(name),
                "env var {name} not named in the page text"
            );
            if env["read_by_swarm_tests"].as_bool() == Some(true) {
                assert!(
                    corpus.contains(name),
                    "{name} is documented as swarm-test input but no swarm test source reads it; sources: {files:?}"
                );
            }
            if let Some(consumer) = env["consumer"].as_str() {
                let consumer_source = mt142_read(&crate_root.join(consumer));
                assert!(
                    consumer_source.contains(name),
                    "documented consumer {consumer} does not read {name}"
                );
            }
        }

        for marker in runbook["printed_markers"]
            .as_array()
            .expect("printed_markers")
        {
            let marker = marker.as_str().expect("marker");
            assert!(
                body.contains(marker),
                "marker {marker} not in the page text"
            );
            assert!(
                corpus.contains(marker),
                "swarm test sources neither print nor write documented marker {marker}; sources: {files:?}"
            );
        }
    }

    /// MT-155: the screenshot-capture route section states code facts (status codes, bodies,
    /// capability id, server defaults, timeout), so each is pinned to the source that owns it.
    #[test]
    fn mt155_manual_screenshot_capture_route_pins_code() {
        use crate::kernel::product_screenshot_capture::{
            PRODUCT_SCREENSHOT_ADAPTER_TIMEOUT, PRODUCT_SCREENSHOT_CAPTURE_EXECUTE_CAPABILITY,
            PRODUCT_SCREENSHOT_DEFAULT_ADAPTER_SCRIPT_PATH, PRODUCT_SCREENSHOT_DEFAULT_NODE_BINARY,
        };
        let page = seed_corpus()
            .pages
            .into_iter()
            .find(|page| page.slug == "permissions-and-safety")
            .expect("permissions-and-safety page");
        let section = page
            .sections
            .iter()
            .find(|section| section.title == MT155_SCREENSHOT_SECTION_TITLE)
            .expect("MT-155 screenshot capture section");
        let facts = section
            .body_json
            .as_ref()
            .expect("MT-155 section body_json");
        let body = &section.body_md;

        assert_eq!(
            facts["capability"],
            PRODUCT_SCREENSHOT_CAPTURE_EXECUTE_CAPABILITY
        );
        assert!(body.contains(PRODUCT_SCREENSHOT_CAPTURE_EXECUTE_CAPABILITY));
        assert_eq!(
            facts["timeout"]["seconds"],
            PRODUCT_SCREENSHOT_ADAPTER_TIMEOUT.as_secs()
        );
        assert!(body.contains(&format!(
            "{} s wall-clock bound",
            PRODUCT_SCREENSHOT_ADAPTER_TIMEOUT.as_secs()
        )));
        assert_eq!(
            facts["server_defaults"]["node_binary"],
            PRODUCT_SCREENSHOT_DEFAULT_NODE_BINARY
        );
        assert_eq!(
            facts["server_defaults"]["adapter_script_path"],
            PRODUCT_SCREENSHOT_DEFAULT_ADAPTER_SCRIPT_PATH
        );
        assert!(body.contains(PRODUCT_SCREENSHOT_DEFAULT_ADAPTER_SCRIPT_PATH));

        let crate_root = mt142_crate_root();
        let kernel_api = mt142_read(&crate_root.join("src/api/kernel.rs"));
        let authority = mt142_read(&crate_root.join("src/api/authority.rs"));
        let capture = mt142_read(&crate_root.join("src/kernel/product_screenshot_capture.rs"));
        let anonymous_error = facts["anonymous"]["body"]["error"]
            .as_str()
            .expect("anonymous error");
        assert!(kernel_api.contains(&format!("\"{anonymous_error}\"")));
        assert!(kernel_api.contains("StatusCode::UNAUTHORIZED"));
        assert!(authority.contains(
            facts["missing_capability"]["body"]["error"]
                .as_str()
                .expect("denial error")
        ));
        for code in [
            facts["caller_path_rejection"]["code"]
                .as_str()
                .expect("code"),
            facts["timeout"]["code"].as_str().expect("code"),
            facts["request_id_conflict"]["code"].as_str().expect("code"),
        ] {
            assert!(
                kernel_api.contains(&format!("\"{code}\"")),
                "api/kernel.rs lacks {code}"
            );
            assert!(body.contains(code), "section text lacks {code}");
        }
        assert!(kernel_api.contains("StatusCode::GATEWAY_TIMEOUT"));
        assert!(capture.contains(facts["timeout"]["error_variant"].as_str().expect("variant")));
        assert!(kernel_api.contains("StatusCode::CONFLICT"));
        assert!(kernel_api.contains("reserve_product_screenshot_request("));
        assert!(capture.contains("pub fn reserve_product_screenshot_request("));
        assert!(capture.contains(".create_new(true)"));
        assert!(capture.contains("join(\"reservations\")"));
        let conflict_variant = facts["request_id_conflict"]["error_variant"]
            .as_str()
            .expect("variant");
        assert!(capture.contains(conflict_variant));
        assert!(body.contains(conflict_variant));
        assert!(authority.contains("fn session_holds_capability("));
        assert!(authority.contains("capability_id != \"*\""));
        assert!(crate_root
            .join(facts["proof_tests"].as_str().expect("proof tests"))
            .is_file());
    }

    /// MT-152 AC-152-5: the lock-migration section states code facts, so the
    /// code is pinned here. Every retired process-global mutex must be absent
    /// from `src/` as a definition or an acquisition (history comments are
    /// allowed), every named database guard must exist in the schema or store
    /// sources, the HTTP per-request wrapper claim must hold, and the section
    /// must name each of them.
    #[test]
    fn mt152_manual_lock_migration_pins_code() {
        let page = mt142_page();
        let body = mt142_body(&page);
        let section =
            mt142_section_json(&page, "MT-152 lock migration: what shapes contention now");
        let crate_root = mt142_crate_root();
        let src_root = crate_root.join("src");

        fn rs_files(dir: &std::path::Path, out: &mut Vec<std::path::PathBuf>) {
            let Ok(entries) = std::fs::read_dir(dir) else {
                return;
            };
            for entry in entries.flatten() {
                let path = entry.path();
                if path.is_dir() {
                    rs_files(&path, out);
                } else if path.extension().is_some_and(|ext| ext == "rs") {
                    out.push(path);
                }
            }
        }
        let mut files = Vec::new();
        rs_files(&src_root, &mut files);
        assert!(
            !files.is_empty(),
            "no .rs files under {}",
            src_root.display()
        );
        // The manual's own source carries the pinned names as string literals.
        let manual_dir = src_root.join("user_manual");
        let sources: Vec<(std::path::PathBuf, String)> = files
            .into_iter()
            .filter(|path| !path.starts_with(&manual_dir))
            .map(|path| (path.clone(), mt142_read(&path)))
            .collect();

        let documented: Vec<&str> = section["retired_process_global_mutexes"]
            .as_array()
            .expect("retired_process_global_mutexes")
            .iter()
            .map(|value| value.as_str().expect("mutex name"))
            .collect();
        assert_eq!(documented, MT152_RETIRED_STORAGE_MUTEXES.to_vec());
        assert_eq!(
            documented.len(),
            10,
            "the contract retires exactly ten mutexes"
        );
        for name in MT152_RETIRED_STORAGE_MUTEXES {
            assert!(body.contains(name), "section does not name {name}");
            assert!(
                !body.contains(&format!("`{name}`")),
                "section presents retired {name} as an existing name"
            );
            for (path, source) in &sources {
                for line in source.lines() {
                    let code = line.split("//").next().unwrap_or("");
                    if !code.contains(name) {
                        continue;
                    }
                    let trimmed = code.trim_start();
                    let is_sql_comment = trimmed.starts_with("\"--") || trimmed.starts_with("--");
                    assert!(
                        is_sql_comment,
                        "{name} still appears in code at {}: {line}",
                        path.display()
                    );
                }
            }
        }

        let schema = mt142_read(&crate_root.join("src/storage/surreal/schema.surql"));
        let store_sources = [
            mt142_read(&crate_root.join("src/storage/surreal/loom_store.rs")),
            mt142_read(&crate_root.join("src/storage/surreal/locus_store.rs")),
        ]
        .join("\n");
        let guards_json = section["database_guards"]
            .as_array()
            .expect("database_guards");
        assert_eq!(guards_json.len(), MT152_DATABASE_GUARDS.len());
        for (mt, guard) in MT152_DATABASE_GUARDS {
            assert!(
                schema.contains(guard) || store_sources.contains(guard),
                "documented {mt} guard {guard} is not defined in schema.surql or the store sources"
            );
            assert!(body.contains(guard), "section does not name guard {guard}");
            assert!(
                guards_json
                    .iter()
                    .any(|entry| entry["guard"] == *guard && entry["added_by"] == *mt),
                "body_json database_guards lacks {mt} {guard}"
            );
        }
        for present in ["fems_workspace_write_anchors", "sibling_key"] {
            assert!(
                schema.contains(present),
                "schema.surql lacks MT-152 guard {present}"
            );
        }

        let database = mt142_read(&crate_root.join("src/storage/surreal/database.rs"));
        assert!(
            database.contains("async fn guarded_mutation"),
            "SurrealDatabase::guarded_mutation moved"
        );
        assert!(
            database.contains("KeyedLockRegistry::keyed()"),
            "SurrealDatabase::new no longer uses the keyed registry"
        );
        // MT-153 (routed to MT-152): 22c64a06 moved the keyed lock into handshake_storage_support;
        // handshake_core keeps a re-export, and the sort/dedup the manual documents lives there.
        let keyed_lock_reexport = mt142_read(&crate_root.join("src/storage/surreal/keyed_lock.rs"));
        assert!(
            keyed_lock_reexport.contains("pub use handshake_storage_support::keyed_lock::*;"),
            "storage/surreal/keyed_lock.rs no longer re-exports the canonical keyed lock"
        );
        let keyed_lock =
            mt142_read(&crate_root.join("../handshake_storage_support/src/keyed_lock.rs"));
        assert!(keyed_lock.contains("keys.sort();") && keyed_lock.contains("keys.dedup();"));
        let knowledge = mt142_read(&crate_root.join("src/storage/surreal/knowledge.rs"));
        assert!(
            knowledge.contains("fn title_anchor_reclaim_statement"),
            "title anchor reclamation moved"
        );
        let per_request = [
            "src/api/knowledge_documents.rs",
            "src/api/knowledge_code_nav.rs",
        ];
        for file in per_request {
            let source = mt142_read(&crate_root.join(file));
            assert!(
                source.contains("SurrealDatabase::new(state.surreal.clone())"),
                "{file} no longer builds a SurrealDatabase per request; update the MT-152 section"
            );
        }
    }
}
