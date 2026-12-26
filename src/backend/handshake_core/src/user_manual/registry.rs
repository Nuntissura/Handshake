//! MT-195 UserManualBuildUpdateRule + MT-200 UserManualInAppAccess: the typed
//! WP-009 surface registry and the in-app access-point registry.
//!
//! Build-update law (spec 10.15.8): "New WP-KERNEL-009 surfaces MUST add or
//! update UserManual coverage in the same implementation unit as the wired
//! surface. A ... route ... without UserManual coverage is a build-rule
//! defect." This registry is the enforcement substrate:
//!
//! * Every WP-009 model-callable HTTP surface is a [`SurfaceDescriptor`] row.
//! * The MT-195 gate test (`tests/user_manual_storage_tests.rs`) fails when a
//!   registry row has no `http_route` anchor on a seeded UserManual page —
//!   adding a surface here without seeding coverage breaks the build.
//! * The MT-204 freshness check flips the direction: an `http_route` anchor
//!   with no registry row is a `dangling_anchor` (stale docs), and a registry
//!   row without an anchor is an `uncovered_surface`.
//! * The doc-vs-runtime consistency test mounts the REAL `api::routes` router
//!   and probes every registry row: a documented route that 404s at the
//!   router level (or 405s on its documented method) is a defect — the manual
//!   can never describe a surface the product does not serve.
//!
//! Rows describe surfaces that are COMMITTED on feat/WP-KERNEL-009. Surfaces
//! added by later groups must land here in the same implementation unit
//! (that is the build rule).

use serde::Serialize;

/// Which product surface family a row belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SurfaceGroup {
    KnowledgeIngestion,
    CodeNavigation,
    RichDocuments,
    Retrieval,
    MemoryClaims,
    CrdtCollaboration,
    NotesLoom,
    ModelAccess,
    ModelRuntimeRegistry,
    OperatorChat,
    ModelLaneCloudConsent,
    ModelLaneNavigation,
    /// Read of one recorded model-lane run for the diagnostics pane.
    ModelLaneDiagnostics,
    /// Workspace activation outcome and member enrollment (`/authority`).
    Authority,
    UserManual,
    /// WP-1 live orchestration debug console (SSE observability tee).
    Wp1OrchestrationConsole,
    /// Atelier storage-authority surfaces (MT-138 readiness gate).
    Atelier,
    /// Kernel EventLedger read surfaces (MT-072 preference receipts).
    KernelEvents,
    /// Job creation, reads, resume and cloud-escalation consent (MT-158/MT-159).
    Jobs,
    /// Durable debugger breakpoints per rich document (MT-157).
    DocumentBreakpoints,
    /// Product screenshot capture; starts local processes (MT-155).
    ProductScreenshotCapture,
}

impl SurfaceGroup {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::KnowledgeIngestion => "knowledge_ingestion",
            Self::CodeNavigation => "code_navigation",
            Self::RichDocuments => "rich_documents",
            Self::Retrieval => "retrieval",
            Self::MemoryClaims => "memory_claims",
            Self::CrdtCollaboration => "crdt_collaboration",
            Self::NotesLoom => "notes_loom",
            Self::ModelAccess => "model_access",
            Self::ModelRuntimeRegistry => "model_runtime_registry",
            Self::OperatorChat => "operator_chat",
            Self::ModelLaneCloudConsent => "model_lane_cloud_consent",
            Self::ModelLaneNavigation => "model_lane_navigation",
            Self::ModelLaneDiagnostics => "model_lane_diagnostics",
            Self::Authority => "authority",
            Self::UserManual => "user_manual",
            Self::Wp1OrchestrationConsole => "wp1_orchestration_console",
            Self::Atelier => "atelier",
            Self::KernelEvents => "kernel_events",
            Self::Jobs => "jobs",
            Self::DocumentBreakpoints => "document_breakpoints",
            Self::ProductScreenshotCapture => "product_screenshot_capture",
        }
    }

    /// The UserManual page slug that documents this group's surfaces.
    pub fn page_slug(self) -> &'static str {
        match self {
            Self::KnowledgeIngestion | Self::CodeNavigation => "knowledge-index-surface",
            Self::RichDocuments => "rich-documents-surface",
            Self::Retrieval => "retrieval-and-context-bundles-surface",
            Self::MemoryClaims => "memory-and-claims-surface",
            Self::CrdtCollaboration => "crdt-collaboration-surface",
            Self::NotesLoom => "notes-loom-surface",
            Self::ModelAccess => "cloud-model-access",
            Self::ModelRuntimeRegistry => "model-runtime-registry-and-loom-degrade",
            Self::OperatorChat => "operator-chat-launch",
            Self::ModelLaneCloudConsent => "model-lane-cloud-projection-consent",
            Self::ModelLaneNavigation => "model-lane-navigation",
            Self::ModelLaneDiagnostics => "model-lane-diagnostics",
            Self::Authority => "startup-and-run-commands",
            Self::UserManual => "usermanual-surface",
            Self::Wp1OrchestrationConsole => "wp1-orchestration-console",
            Self::Atelier => "atelier-storage-authority",
            // The page that anchors the aggregate route and explains the receipt reads.
            Self::KernelEvents => "rich-documents-surface",
            Self::Jobs | Self::DocumentBreakpoints | Self::ProductScreenshotCapture => {
                "permissions-and-safety"
            }
        }
    }

    /// Whether the group's endpoints REQUIRE the x-hsk identity headers
    /// (400 without them, once the account session is authenticated). Notes/Loom
    /// needs the session but no identity headers; only the UserManual read
    /// surface accepts anonymous reads and synthesizes a bootstrap identity.
    pub fn requires_identity_headers(self) -> bool {
        match self {
            Self::KnowledgeIngestion
            | Self::CodeNavigation
            | Self::RichDocuments
            | Self::Retrieval
            | Self::MemoryClaims
            | Self::CrdtCollaboration => true,
            Self::NotesLoom
            | Self::ModelAccess
            | Self::ModelRuntimeRegistry
            | Self::OperatorChat
            | Self::ModelLaneCloudConsent
            | Self::ModelLaneNavigation
            | Self::ModelLaneDiagnostics
            | Self::Authority
            | Self::UserManual
            | Self::Wp1OrchestrationConsole
            | Self::Atelier
            | Self::KernelEvents
            | Self::Jobs
            | Self::DocumentBreakpoints
            | Self::ProductScreenshotCapture => false,
        }
    }
}

/// One model-callable WP-009 HTTP surface.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct SurfaceDescriptor {
    /// Stable id; doubles as the `user_manual_tool_entries.tool_id`.
    pub surface_id: &'static str,
    pub group: SurfaceGroup,
    /// `GET` | `POST` | `PUT` | `DELETE` | `PATCH`.
    pub method: &'static str,
    /// The axum route pattern exactly as registered.
    pub route: &'static str,
    pub summary: &'static str,
    pub expected_input: &'static str,
    pub expected_output: &'static str,
}

/// The committed WP-009 surface inventory. Ordering is stable (group, route).
pub fn wp009_surface_registry() -> &'static [SurfaceDescriptor] {
    SURFACES
}

macro_rules! surface {
    ($id:literal, $group:expr, $method:literal, $route:literal, $summary:literal, $in:literal, $out:literal) => {
        SurfaceDescriptor {
            surface_id: $id,
            group: $group,
            method: $method,
            route: $route,
            summary: $summary,
            expected_input: $in,
            expected_output: $out,
        }
    };
}

const SURFACES: &[SurfaceDescriptor] = &[
    // -- knowledge_ingestion (api/knowledge_ingestion.rs) ------------------
    surface!(
        "knowledge.companion.pair",
        SurfaceGroup::KnowledgeIngestion,
        "POST",
        "/companion/pair",
        "Pair the approved browser companion for one reviewed text selection.",
        "Native operator only. Current project workspace_id, fresh UUIDv7 pairing, approve_external_import true, memory.read and memory.propose.",
        "A protected single-use pairing code and the authorized destination. Never log the code."
    ),
    surface!(
        "knowledge.companion.operation",
        SurfaceGroup::KnowledgeIngestion,
        "POST",
        "/companion/operation",
        "Check the exact verified operation for a current pairing.",
        "Authenticated native channel, current workspace_id and original pairing UUID. Set approve_external_import to false.",
        "Canonical receipt ID or null. A missing receipt does not prove that an in-flight import failed."
    ),
    surface!(
        "knowledge.companion.revoke",
        SurfaceGroup::KnowledgeIngestion,
        "POST",
        "/companion/revoke",
        "Revoke this session's active pairing without deleting accepted imports.",
        "Authenticated native channel, current workspace_id and original pairing UUID. Set approve_external_import to false.",
        "HTTP 204 on revocation."
    ),
    surface!(
        "knowledge.ingestion.roots.list",
        SurfaceGroup::KnowledgeIngestion,
        "GET",
        "/knowledge/ingestion/roots",
        "List registered ingestion source roots with allowlist policy state.",
        "Account session + live channel binding (Read+memory.read on the workspace); required workspace_id query.",
        "JSON array of source-root rows (root_id, root_kind, policy)."
    ),
    surface!(
        "knowledge.ingestion.root_sources.list",
        SurfaceGroup::KnowledgeIngestion,
        "GET",
        "/knowledge/ingestion/roots/:root_id/sources",
        "List sources under a root with hashes and extraction status.",
        "Account session + live channel binding (Read+memory.read); root_id path param; required workspace_id query.",
        "JSON array of source rows (source_id, path, content hash, status)."
    ),
    surface!(
        "knowledge.ingestion.runs.start",
        SurfaceGroup::KnowledgeIngestion,
        "POST",
        "/knowledge/ingestion/runs",
        "Start an ingestion/index run over configured roots; emits KNOWLEDGE_INDEX_RUN_* receipts.",
        "Account session + live channel binding (Create+memory.propose); identity headers; JSON {workspace_id, root_id, fs_anchor (absolute existing directory)}.",
        "JSON run row (run_id, state) plus EventLedger receipt id."
    ),
    surface!(
        "knowledge.ingestion.source_receipts.list",
        SurfaceGroup::KnowledgeIngestion,
        "GET",
        "/knowledge/ingestion/sources/:source_id/receipts",
        "List extraction receipts for one source (success, partial, failed).",
        "Account session + live channel binding (Read+memory.read); source_id path param; required workspace_id query.",
        "JSON array of extraction receipts with error classes."
    ),
    surface!(
        "knowledge.ingestion.repairs.list",
        SurfaceGroup::KnowledgeIngestion,
        "GET",
        "/knowledge/ingestion/repairs",
        "The ingestion repair queue: failed/partial extractions awaiting retry.",
        "Account session + live channel binding (Read+memory.read); required workspace_id query.",
        "JSON array of repair rows (repair_id, source, error_class, state)."
    ),
    surface!(
        "knowledge.ingestion.repairs.retry",
        SurfaceGroup::KnowledgeIngestion,
        "POST",
        "/knowledge/ingestion/repairs/:repair_id/retry",
        "Retry one failed ingestion repair; never silent-skips.",
        "Account session + live channel binding (Create+memory.propose); identity headers; repair_id path param; JSON {workspace_id, fs_anchor}.",
        "JSON updated repair row + receipt id."
    ),
    // -- knowledge_code_nav (api/knowledge_code_nav.rs; closes the MT-112
    //    deferred model-manual registration for /knowledge/code/*) ---------
    surface!(
        "knowledge.code.symbols.lookup",
        SurfaceGroup::CodeNavigation,
        "GET",
        "/knowledge/code/symbols",
        "Symbol lookup by simple name and/or file path over the indexed code graph (no external LSP).",
        "Identity headers; workspace_id + name/path/limit query params.",
        "JSON symbol list (entity_id, kind, file, span) + retrieval receipt id; 400 bad_request without workspace_id."
    ),
    surface!(
        "knowledge.code.symbols.get",
        SurfaceGroup::CodeNavigation,
        "GET",
        "/knowledge/code/symbols/:entity_id",
        "One symbol with definition span, doc, owning file, and staleness verdict.",
        "Identity headers; entity_id path param.",
        "JSON symbol detail incl. staleness + receipt id."
    ),
    surface!(
        "knowledge.code.symbols.references",
        SurfaceGroup::CodeNavigation,
        "GET",
        "/knowledge/code/symbols/:entity_id/references",
        "Outgoing references (callees) and incoming references (callers) with evidence spans.",
        "Identity headers; entity_id path param.",
        "JSON {outgoing, incoming} edge lists with span citations + receipt id."
    ),
    surface!(
        "knowledge.code.symbols.tests",
        SurfaceGroup::CodeNavigation,
        "GET",
        "/knowledge/code/symbols/:entity_id/tests",
        "Tests that validate this symbol (validates edges).",
        "Identity headers; entity_id path param.",
        "JSON test-entity list + receipt id."
    ),
    surface!(
        "knowledge.code.symbols.spans",
        SurfaceGroup::CodeNavigation,
        "GET",
        "/knowledge/code/symbols/:entity_id/spans",
        "The source spans (citations) the symbol was detected from.",
        "Identity headers; entity_id path param.",
        "JSON span list (path, range, content hash) + receipt id."
    ),
    surface!(
        "knowledge.code.file_lens",
        SurfaceGroup::CodeNavigation,
        "GET",
        "/knowledge/code/files/:path/lens",
        "Monaco code-lens payload for a file (symbols, references, tests per line).",
        "Identity headers; URL-encoded repo-relative path; workspace_id query.",
        "JSON code-lens payload + staleness + receipt id; 400 bad_request without workspace_id."
    ),
    surface!(
        "knowledge.code.workspace_index",
        SurfaceGroup::CodeNavigation,
        "POST",
        "/workspaces/:workspace_id/code-nav/index",
        "Index a configured local workspace root through the real ingestion and code-index pipelines; bounded per-file fanout keeps the embedded SurrealDB store responsive and every run finishes with a terminal receipt.",
        "Required identity headers; JSON {root_path, full?, background?, paths?} for the operator-configured local root; a file whose content did not change is not written again unless full is true; background answers at once with 202 {run_id, state} and 409 index_running while a run is active; paths (relative, forward slashes) indexes only those files, after a save for example, and marks a missing one stale. Per-file fanout uses bounded local concurrency while reserving control-plane capacity; a single available worker remains serial.",
        "JSON {symbol_count, files_ingested, files_indexed, files_unchanged, files_failed, files_skipped, root_id, index_run_id}; inspect the index-run record and EventLedger receipt on failure or retry."
    ),
    surface!(
        "knowledge.code.workspace_index_status",
        SurfaceGroup::CodeNavigation,
        "GET",
        "/workspaces/:workspace_id/code-nav/index/status",
        "Read how far the latest background index run of a workspace is; kept in memory, so it is idle after a restart.",
        "Required identity headers.",
        "JSON {run_id, state: idle|running|stopping|stopped|completed|failed, root_path, files_total (null while the folder is read), files_done, files_unchanged, files_failed, symbol_count, error}."
    ),
    surface!(
        "knowledge.code.workspace_index_stop",
        SurfaceGroup::CodeNavigation,
        "POST",
        "/workspaces/:workspace_id/code-nav/index/stop",
        "Stop a background index run after the files it is writing; everything written stays, and a new run writes only what is missing.",
        "Required identity headers; JSON {run_id}.",
        "202 JSON {run_id, state: stopping}; 409 not_running when that run is not active."
    ),
    // -- knowledge_documents (api/knowledge_documents.rs) ------------------
    surface!(
        "knowledge.documents.create",
        SurfaceGroup::RichDocuments,
        "POST",
        "/knowledge/documents",
        "Create a RichDocument (Tiptap/ProseMirror JSON authority row); KNOWLEDGE_RICH_DOCUMENT_SAVED receipt.",
        "Identity headers (actor-kind write permission enforced); JSON {workspace_id, title, content_json}.",
        "JSON document row (document_id, doc_version 1) + receipt id."
    ),
    surface!(
        "knowledge.documents.import",
        SurfaceGroup::RichDocuments,
        "POST",
        "/knowledge/documents/import",
        "Import markdown/HTML/plain/ProseMirror-JSON (incl. ImportedRaw fail-closed fallback) into a new document.",
        "Identity headers; JSON {workspace_id, format, content}; HTML sanitized fail-closed.",
        "JSON imported document row + import report (lossy notes, raw fallback)."
    ),
    surface!(
        "knowledge.documents.delete",
        SurfaceGroup::RichDocuments,
        "DELETE",
        "/knowledge/documents/:document_id",
        "Delete a document with its folder entries, its origin, its Canvas placements and its edges, all or nothing.",
        "document_id path param. Account session + live channel binding with Delete+fs.write on the document, and memory.propose on its index entry when it is indexed; identity headers. No body.",
        "JSON {deleted, rich_document_id, deleted_receipt_event_id, source_marked_stale, backlinks_deleted, loom_block_deleted}. When something linked to the document may not be changed: the constant 403, and nothing changes."
    ),
    surface!(
        "knowledge.documents.load",
        SurfaceGroup::RichDocuments,
        "GET",
        "/knowledge/documents/:document_id",
        "Load a RichDocument authority row with its typed block tree.",
        "Identity headers; document_id path param.",
        "JSON document + blocks (stable block ids, Raw/Derived/Display)."
    ),
    surface!(
        "knowledge.documents.save",
        SurfaceGroup::RichDocuments,
        "PUT",
        "/knowledge/documents/:document_id/save",
        "Optimistic-concurrency save: expected doc_version must match or 409 conflict.",
        "Identity headers; JSON {expected_version, content_json, automatic?}; embeds validated against the embed-target law.",
        "JSON saved row (doc_version+1) + KNOWLEDGE_RICH_DOCUMENT_SAVED receipt id; 409 {error: conflict} on stale version."
    ),
    surface!(
        "knowledge.documents.blocks",
        SurfaceGroup::RichDocuments,
        "GET",
        "/knowledge/documents/:document_id/blocks",
        "The typed block tree only (block ids, kinds, depth) for stable rendering.",
        "Identity headers; document_id path param.",
        "JSON block list."
    ),
    surface!(
        "knowledge.documents.history.list",
        SurfaceGroup::RichDocuments,
        "GET",
        "/knowledge/documents/:document_id/history",
        "Revision history, PAGINATED (limit/offset), oldest first. Numbers can be missing: automatic saves of one login share one version.",
        "Identity headers; limit+offset query params (bounded).",
        "JSON revision list (doc_version, saved_by, receipt id, content hash)."
    ),
    surface!(
        "knowledge.documents.history.version",
        SurfaceGroup::RichDocuments,
        "GET",
        "/knowledge/documents/:document_id/history/:doc_version",
        "One historical revision payload.",
        "Identity headers; doc_version path param.",
        "JSON revision row with content_json."
    ),
    surface!(
        "knowledge.documents.projection",
        SurfaceGroup::RichDocuments,
        "GET",
        "/knowledge/documents/:document_id/projection",
        "Render a projection (markdown lossy / HTML structure-aware / text / json) of the authority row.",
        "Identity headers; format query param.",
        "JSON {format, rendered} — projection only, never authority."
    ),
    surface!(
        "knowledge.documents.embeds.list",
        SurfaceGroup::RichDocuments,
        "GET",
        "/knowledge/documents/:document_id/embeds",
        "List the document's typed embed references (artifact/media/source/url).",
        "Identity headers; document_id path param.",
        "JSON embed rows with resolution state."
    ),
    surface!(
        "knowledge.documents.embeds.broken",
        SurfaceGroup::RichDocuments,
        "GET",
        "/knowledge/documents/:document_id/embeds/broken",
        "The broken-embed repair queue for a document (typed broken state, never a blank node).",
        "Identity headers; document_id path param.",
        "JSON broken-embed rows each offering retarget/remove/keep repair actions."
    ),
    surface!(
        "knowledge.documents.embeds.repair",
        SurfaceGroup::RichDocuments,
        "POST",
        "/knowledge/documents/embeds/:embed_id/repair",
        "Apply one repair action to a broken embed.",
        "Identity headers (write permission); JSON {action, new_target?}.",
        "JSON repaired embed row + receipt id."
    ),
    surface!(
        "knowledge.documents.backlinks.list",
        SurfaceGroup::RichDocuments,
        "GET",
        "/knowledge/documents/:document_id/backlinks",
        "Forward links and reverse backlinks for a document (stable relationship ids).",
        "Identity headers; document_id path param.",
        "JSON {outgoing, incoming} link rows."
    ),
    surface!(
        "knowledge.documents.backlinks.rebuild",
        SurfaceGroup::RichDocuments,
        "POST",
        "/knowledge/documents/:document_id/backlinks",
        "Rebuild the document's backlink index rows (index permission enforced).",
        "Identity headers; document_id path param.",
        "JSON rebuilt link rows + receipt id."
    ),
    surface!(
        "knowledge.documents.rename",
        SurfaceGroup::RichDocuments,
        "POST",
        "/knowledge/documents/:document_id/rename",
        "Rename a document; backlink display text stays consistent.",
        "Identity headers (write permission); JSON {new_title}.",
        "JSON updated row + receipt id."
    ),
    surface!(
        "knowledge.documents.move",
        SurfaceGroup::RichDocuments,
        "POST",
        "/knowledge/documents/:document_id/move",
        "Move a document between projects/folders.",
        "Identity headers (write permission); JSON {target}.",
        "JSON updated row + receipt id."
    ),
    surface!(
        "knowledge.documents.batch",
        SurfaceGroup::RichDocuments,
        "POST",
        "/knowledge/documents/batch",
        "Safe batch rename/move/set_authority_label over MANY documents (canonical set, not a UI subset).",
        "Identity headers (write permission); JSON {operations: [{op, document_id, ...}]}: rename with title, move with project_ref and/or folder_ref, set_authority_label with authority_label.",
        "JSON per-document results (no silent partial success); 400 bad_request for a body that is not valid, over 8 MiB, or with no or more than 100 operations."
    ),
    // -- knowledge_retrieval (api/knowledge_retrieval.rs) ------------------
    surface!(
        "knowledge.retrieval.bundle.get",
        SurfaceGroup::Retrieval,
        "GET",
        "/knowledge/retrieval/bundles/:bundle_id",
        "Load a compiled context bundle with per-item retrieval decisions and citations.",
        "Account session + live channel binding (Read+fs.read); identity headers; bundle_id (CTX-...) path param; required workspace_id query.",
        "JSON bundle + items (ref_kind, decision, citation, tokens)."
    ),
    surface!(
        "knowledge.retrieval.bundle.export",
        SurfaceGroup::Retrieval,
        "GET",
        "/knowledge/retrieval/bundles/:bundle_id/export",
        "AI-ready evidence export manifest reconstructed from bundle + trace rows.",
        "Account session + live channel binding (Read+fs.read); identity headers; bundle_id path param; required workspace_id query.",
        "JSON ai_ready_evidence_export@1 manifest."
    ),
    surface!(
        "knowledge.retrieval.bundle.staleness",
        SurfaceGroup::Retrieval,
        "GET",
        "/knowledge/retrieval/bundles/:bundle_id/staleness",
        "Explicit staleness verdict for a bundle (source hash drift per item).",
        "Account session + live channel binding (Read+fs.read); identity headers; bundle_id path param; required workspace_id query.",
        "JSON staleness verdict rows (current/stale per cited source)."
    ),
    surface!(
        "knowledge.retrieval.bundle.repair",
        SurfaceGroup::Retrieval,
        "POST",
        "/knowledge/retrieval/bundles/:bundle_id/repair",
        "Recompile a stale bundle against current sources; new bundle + trace.",
        "Account session + live channel binding (Create+fs.write); identity headers; bundle_id path param; required workspace_id query.",
        "JSON {old_bundle_id, new_bundle_id, trace_id} + receipt id."
    ),
    surface!(
        "knowledge.retrieval.catalog",
        SurfaceGroup::Retrieval,
        "GET",
        "/knowledge/retrieval/catalog",
        "The semantic retrieval catalog: addressable retrieval modes and scopes.",
        "Account session + live channel binding (Read+fs.read); identity headers; required workspace_id query.",
        "JSON catalog rows."
    ),
    // -- knowledge_memory (api/knowledge_memory.rs) ------------------------
    surface!(
        "knowledge.memory.claim.get",
        SurfaceGroup::MemoryClaims,
        "GET",
        "/knowledge/memory/claims/:claim_id",
        "One memory claim with lifecycle state and evidence spans.",
        "Account session + live channel binding (Read+fs.read); identity headers; claim_id path param; required workspace_id query.",
        "JSON claim row (probationary/stable/rejected/superseded/conflicted)."
    ),
    surface!(
        "knowledge.memory.conflicts.list",
        SurfaceGroup::MemoryClaims,
        "GET",
        "/knowledge/memory/conflicts",
        "Open memory conflicts awaiting resolution.",
        "Account session + live channel binding (Read+fs.read); identity headers; required workspace_id query; optional open_only/limit.",
        "JSON conflict rows with contradicting claim ids."
    ),
    surface!(
        "knowledge.memory.fact.get",
        SurfaceGroup::MemoryClaims,
        "GET",
        "/knowledge/memory/facts/:fact_id",
        "One memory fact with provenance.",
        "Account session + live channel binding (Read+fs.read); identity headers; fact_id path param; required workspace_id query.",
        "JSON fact row."
    ),
    surface!(
        "knowledge.memory.neighborhood",
        SurfaceGroup::MemoryClaims,
        "GET",
        "/knowledge/memory/entities/:entity_id/neighborhood",
        "Graph neighborhood of an entity (bridge edges, bounded traversal).",
        "Account session + live channel binding (Read+fs.read); identity headers; entity_id path param; required workspace_id query.",
        "JSON neighborhood (entities + edges)."
    ),
    surface!(
        "knowledge.memory.visual_debug",
        SurfaceGroup::MemoryClaims,
        "GET",
        "/knowledge/memory/visual-debug",
        "Visual-debug projection of memory state for the diagnostics surface.",
        "Account session + live channel binding (Read+fs.read); identity headers; required workspace_id query.",
        "JSON visual-debug payload (stable selectors)."
    ),
    // -- knowledge_crdt (api/knowledge_crdt.rs) ----------------------------
    surface!(
        "knowledge.crdt.push",
        SurfaceGroup::CrdtCollaboration,
        "POST",
        "/knowledge/crdt/updates/push",
        "Push a Yjs-compatible CRDT update for a document draft; KNOWLEDGE_CRDT_UPDATE_RECORDED receipt.",
        "Account session + live channel binding (Update+fs.write on the RichDocument and its workspace); JSON {envelope: {schema_id, encoding, workspace_id, document_id (an owned RichDocument), crdt_document_id, update_id, actor_id, site_id, session_id, trace_id, document_schema_id, update_b64, update_sha256, state_vector_before, state_vector_after}}, all required. The page crdt-collaboration-surface, section 'Push an update', has the value of each field, the order of the steps and a complete request. Set doc.clientID to the derived client id before the first edit and again after every applied update.",
        "JSON result (stored, already_stored or denied) + navigation receipt; 409 when denied: invalid envelope (also content of another client id, an XML hook (Y.XmlHook), or an update without any change), not based on the current head, or update_id stored with other content."
    ),
    surface!(
        "knowledge.crdt.pull",
        SurfaceGroup::CrdtCollaboration,
        "GET",
        "/knowledge/crdt/updates/pull",
        "Pull the CRDT updates after since_update_seq for draft sync.",
        "Account session + live channel binding (Read+fs.read on the RichDocument and its workspace); workspace_id, document_id, crdt_document_id, since_update_seq, document_schema_id + actor/session/correlation ids query params.",
        "JSON update batch (base64) + head state."
    ),
    surface!(
        "knowledge.crdt.conflict_state",
        SurfaceGroup::CrdtCollaboration,
        "GET",
        "/knowledge/crdt/conflict_state",
        "Current CRDT conflict/lease state for a document draft.",
        "Account session + live channel binding (Read+fs.read on the RichDocument and its workspace); workspace_id, document_id, crdt_document_id + actor/session/correlation ids query params.",
        "JSON conflict state (head, leases, pending conflicts)."
    ),
    // -- Notes/Loom (api/loom.rs; operator surface name is 'Notes',
    //    'Loom' is the engine term — DEC-001) ------------------------------
    surface!(
        "workspaces.create",
        SurfaceGroup::NotesLoom,
        "POST",
        "/workspaces",
        "Create a workspace (PREREQUISITE surface from api/workspaces.rs: every Notes/Loom and document route is workspace-scoped).",
        "JSON {name}.",
        "JSON created workspace row (id)."
    ),
    surface!(
        "loom.blocks.create",
        SurfaceGroup::NotesLoom,
        "POST",
        "/workspaces/:workspace_id/loom/blocks",
        "Create a LoomBlock (note/document/tag/media atom of the Notes surface).",
        "JSON NewLoomBlock {content_type, title, content...}.",
        "JSON created block row (block_id)."
    ),
    surface!(
        "loom.blocks.get",
        SurfaceGroup::NotesLoom,
        "GET",
        "/workspaces/:workspace_id/loom/blocks/:block_id",
        "Load one LoomBlock with derived metrics.",
        "workspace_id + block_id path params.",
        "JSON block row; 404 {error} when absent."
    ),
    surface!(
        "loom.blocks.patch",
        SurfaceGroup::NotesLoom,
        "PATCH",
        "/workspaces/:workspace_id/loom/blocks/:block_id",
        "Update LoomBlock fields (title, content, tags).",
        "JSON LoomBlockUpdate subset.",
        "JSON updated block row."
    ),
    surface!(
        "loom.blocks.delete",
        SurfaceGroup::NotesLoom,
        "DELETE",
        "/workspaces/:workspace_id/loom/blocks/:block_id",
        "Delete a LoomBlock (bridge rows cascade; knowledge entity retired by service layer).",
        "workspace_id + block_id path params.",
        "Empty success; 404 when absent."
    ),
    surface!(
        "loom.blocks.metrics.recompute",
        SurfaceGroup::NotesLoom,
        "POST",
        "/workspaces/:workspace_id/loom/blocks/:block_id/metrics/recompute",
        "Recompute derived metrics for one block.",
        "Path params.",
        "JSON recomputed derived metrics."
    ),
    surface!(
        "loom.blocks.knowledge",
        SurfaceGroup::NotesLoom,
        "GET",
        "/workspaces/:workspace_id/loom/blocks/:block_id/knowledge",
        "The block's ProjectKnowledgeIndex bridge: knowledge entity + EventLedger receipt (authority binding).",
        "Path params.",
        "JSON {entity_id, ledger_event_id} bridge row."
    ),
    surface!(
        "loom.journals.open",
        SurfaceGroup::NotesLoom,
        "PUT",
        "/workspaces/:workspace_id/loom/journals/:journal_date",
        "Open or create the daily journal block for one ISO date.",
        "workspace_id + journal_date path params; the date is exactly YYYY-MM-DD, otherwise 400 HSK-400-LOOM-JOURNAL-DATE.",
        "JSON Loom block row; opening the same date again returns the same block."
    ),
    surface!(
        "loom.blocks.transclusion",
        SurfaceGroup::NotesLoom,
        "GET",
        "/workspaces/:workspace_id/loom/blocks/:block_id/transclusion",
        "Resolve a Loom block to its source rich document for non-copying transclusion.",
        "workspace_id + block_id path params.",
        "JSON {block_id, workspace_id, source_document_id, source_doc_version, content_json, resolved, unresolved_reason}; resolved false carries source_rich_document_missing; 404 when the block is absent."
    ),
    surface!(
        "loom.assets.tiers.list",
        SurfaceGroup::NotesLoom,
        "GET",
        "/workspaces/:workspace_id/assets/:asset_id/tiers",
        "Inspect the persisted media-cache tier state for an asset.",
        "workspace_id + asset_id path params.",
        "JSON {tiers: [{tier, status, tier_asset_id, content_hash, failure_reason, attempt_count}]}; tier is thumb, preview, poster or full; status is pending, ready or failed; 404 when the asset is absent."
    ),
    surface!(
        "loom.assets.tiers.retry",
        SurfaceGroup::NotesLoom,
        "POST",
        "/workspaces/:workspace_id/assets/:asset_id/tiers/:tier/retry",
        "Retry one failed media-cache tier operation.",
        "workspace_id + asset_id + tier path params; tier is thumb, preview, poster or full, otherwise 400 invalid_tier.",
        "JSON {tier, status, attempt_count, requeued}; the tier is pending again and a preview job is queued; 404 loom_block_not_found when no Loom block owns the asset."
    ),
    surface!(
        "loom.collections.create",
        SurfaceGroup::NotesLoom,
        "POST",
        "/workspaces/:workspace_id/loom/collections",
        "Create a persisted Loom media collection.",
        "workspace_id path param; JSON {title?, asset_ids?}; the order of asset_ids is the order of the members.",
        "JSON {collection_id, title, members} with the member asset ids in their stored order."
    ),
    surface!(
        "loom.collections.get",
        SurfaceGroup::NotesLoom,
        "GET",
        "/workspaces/:workspace_id/loom/collections/:collection_id",
        "Load one persisted Loom media collection.",
        "workspace_id + collection_id path params.",
        "JSON {collection_id, title, members} with the member asset ids in their stored order; 404 when absent."
    ),
    surface!(
        "loom.collections.order",
        SurfaceGroup::NotesLoom,
        "PUT",
        "/workspaces/:workspace_id/loom/collections/:collection_id/order",
        "Persist the exact item order for a Loom media collection.",
        "workspace_id + collection_id path params; JSON {asset_ids} in the wanted order.",
        "JSON {collection_id, title, members} with the member asset ids in their stored order; 404 when absent."
    ),
    surface!(
        "loom.search.v2",
        SurfaceGroup::NotesLoom,
        "POST",
        "/workspaces/:workspace_id/loom/search-v2",
        "Run embedded-SurrealDB-native graph-blended hybrid Loom search.",
        "workspace_id path param; JSON {query, content_type?, tag_ids?, graph_boost?, limit?, offset?}; limit absent or 0 means 20, above 1000 is 400 HSK-400-LOOM-VALIDATION, as is a graph_boost so large that a score is no longer a finite number.",
        "JSON ranked hits with a score per search kind and highlights, content_type_facets, total, semantic_available and semantic_unavailable_reason; without an embedding model the search runs on keywords and trigrams."
    ),
    surface!(
        "loom.quick_switcher.recents.list",
        SurfaceGroup::NotesLoom,
        "GET",
        "/workspaces/:workspace_id/loom/quick-switcher/recents",
        "List the workspace's persisted Quick Switcher recents.",
        "workspace_id path param; optional limit query param, default 20, kept within 1 and 100.",
        "JSON recent navigation targets, most recent first."
    ),
    surface!(
        "loom.quick_switcher.recents.record",
        SurfaceGroup::NotesLoom,
        "POST",
        "/workspaces/:workspace_id/loom/quick-switcher/recents",
        "Record one Quick Switcher navigation target.",
        "workspace_id path param; JSON {result_kind, source_kind, ref_id, title, excerpt?, metadata?}.",
        "JSON persisted recent entry."
    ),
    surface!(
        "loom.ai.jobs.run",
        SurfaceGroup::NotesLoom,
        "POST",
        "/workspaces/:workspace_id/loom/ai-jobs",
        "Run a Loom AI proposal job such as auto-tag, auto-caption, or link-suggest.",
        "workspace_id path param; JSON {kind, block_ids, tag_candidates?} with kind auto_tag, auto_caption or link_suggest; optional x-hsk-actor-kind and x-hsk-actor-id headers. Empty block_ids is 400 HSK-400-LOOM-AI-NO-BLOCKS, a bad actor id 400 HSK-400-LOOM-AI-ACTOR.",
        "JSON {job_id, kind, suggestions}, every suggestion pending; one missing block fails the whole job; 409 HSK-409-LOOM-AI-NO-MODEL without a usable model, then nothing is stored."
    ),
    surface!(
        "loom.ai.jobs.accept_all",
        SurfaceGroup::NotesLoom,
        "POST",
        "/workspaces/:workspace_id/loom/ai-jobs/:job_id/accept-all",
        "Promote every still-pending suggestion from one Loom AI job.",
        "workspace_id + job_id path params; optional JSON {kind} limits it to one kind. The reviewer is the signed-in session.",
        "JSON {promoted, denied, skipped}; each suggestion is reviewed like a single accept."
    ),
    surface!(
        "loom.ai.suggestions.list",
        SurfaceGroup::NotesLoom,
        "GET",
        "/workspaces/:workspace_id/loom/ai-suggestions",
        "List Loom AI suggestions and their proposal state.",
        "workspace_id path param; optional job_id and state query params; state is pending, accepted or rejected.",
        "JSON suggestion rows."
    ),
    surface!(
        "loom.ai.suggestions.accept",
        SurfaceGroup::NotesLoom,
        "POST",
        "/workspaces/:workspace_id/loom/ai-suggestions/:suggestion_id/accept",
        "Confirm and promote one pending Loom AI suggestion.",
        "workspace_id + suggestion_id path params; optional JSON {reason}. The reviewer is the signed-in session.",
        "JSON accepted suggestion row; 403 HSK-403-LOOM-AI-PROMOTION-DENIED, 409 HSK-409-LOOM-AI-NOT-PENDING, 404 loom_ai_suggestion_not_found."
    ),
    surface!(
        "loom.ai.suggestions.reject",
        SurfaceGroup::NotesLoom,
        "POST",
        "/workspaces/:workspace_id/loom/ai-suggestions/:suggestion_id/reject",
        "Reject one pending Loom AI suggestion without promotion.",
        "workspace_id + suggestion_id path params; optional JSON {reason}. The reviewer is the signed-in session.",
        "JSON rejected suggestion row; 409 HSK-409-LOOM-AI-NOT-PENDING, 404 loom_ai_suggestion_not_found."
    ),
    surface!(
        "loom.canvas.boards.create",
        SurfaceGroup::NotesLoom,
        "POST",
        "/workspaces/:workspace_id/loom/canvas-boards",
        "Create a persisted Loom CanvasBoard.",
        "workspace_id path param; JSON {title?, board_state?}; board_state is {schema_id: hsk.loom_canvas_board@1, pan_x, pan_y, zoom} with finite numbers and zoom above 0, by default 0, 0 and 1.",
        "JSON created board."
    ),
    surface!(
        "loom.canvas.boards.get",
        SurfaceGroup::NotesLoom,
        "GET",
        "/workspaces/:workspace_id/loom/canvas-boards/:block_id",
        "Load one CanvasBoard and its persisted view state.",
        "workspace_id + board block_id path params.",
        "JSON {board, placements, visual_edges}; 404 when absent."
    ),
    surface!(
        "loom.canvas.boards.viewport",
        SurfaceGroup::NotesLoom,
        "PUT",
        "/workspaces/:workspace_id/loom/canvas-boards/:block_id/viewport",
        "Persist CanvasBoard viewport state.",
        "workspace_id + board block_id path params; JSON {board_state, expected_event_ledger_event_id} using the exact current board revision; board_state is {schema_id: hsk.loom_canvas_board@1, pan_x, pan_y, zoom} with finite numbers and zoom above 0.",
        "JSON updated board state with a new EventLedger revision; 409 when the expected revision is stale."
    ),
    surface!(
        "loom.canvas.placements.create",
        SurfaceGroup::NotesLoom,
        "POST",
        "/workspaces/:workspace_id/loom/canvas-boards/:block_id/placements",
        "Place an existing Loom block on a CanvasBoard.",
        "workspace_id + board block_id path params; JSON {placed_block_id, x, y, w, h, z_index?, group_id?}. The placement refers to the block and copies nothing; the caller must be allowed to read that block.",
        "JSON created placement."
    ),
    surface!(
        "loom.canvas.cards.create",
        SurfaceGroup::NotesLoom,
        "POST",
        "/workspaces/:workspace_id/loom/canvas-boards/:block_id/cards",
        "Create a card and place it on a CanvasBoard.",
        "workspace_id + board block_id path params; JSON {title, body?, x, y, w, h, z_index?, stage_provenance?}; a damaged stage_provenance is 400 invalid_canvas_stage_provenance.",
        "JSON {block, rich_document_id, placement, created_by_request}; the card is a real note block with its own rich document."
    ),
    surface!(
        "loom.canvas.stage_cards.compensate",
        SurfaceGroup::NotesLoom,
        "POST",
        "/workspaces/:workspace_id/loom/canvas-boards/:block_id/stage-cards/:placement_id/compensate",
        "Compensate a failed staged CanvasBoard card placement.",
        "workspace_id + board block_id + placement_id path params.",
        "JSON compensation result."
    ),
    surface!(
        "loom.canvas.placements.patch",
        SurfaceGroup::NotesLoom,
        "PATCH",
        "/workspaces/:workspace_id/loom/canvas-placements/:placement_id",
        "Persist a CanvasBoard placement update.",
        "workspace_id + placement_id path params; JSON with any of {x, y, w, h, z_index, group_id, clear_group}; clear_group true takes the placement out of its group.",
        "JSON updated placement."
    ),
    surface!(
        "loom.canvas.placements.delete",
        SurfaceGroup::NotesLoom,
        "DELETE",
        "/workspaces/:workspace_id/loom/canvas-placements/:placement_id",
        "Remove a block placement from a CanvasBoard.",
        "workspace_id + placement_id path params.",
        "JSON exact removal receipt {workspace_id, canvas_block_id, placement_id, placed_block_id, event}; 404 when absent."
    ),
    surface!(
        "loom.canvas.visual_edges.create",
        SurfaceGroup::NotesLoom,
        "POST",
        "/workspaces/:workspace_id/loom/canvas-boards/:block_id/visual-edges",
        "Create a visual-only edge on a CanvasBoard.",
        "workspace_id + board block_id path params; JSON {from_placement_id, to_placement_id, label?}.",
        "JSON created visual edge; it exists only on the board and is no Loom edge."
    ),
    surface!(
        "loom.canvas.visual_edges.delete",
        SurfaceGroup::NotesLoom,
        "DELETE",
        "/workspaces/:workspace_id/loom/canvas-visual-edges/:visual_edge_id",
        "Delete a visual-only CanvasBoard edge.",
        "workspace_id + visual_edge_id path params.",
        "Empty success; 404 when absent."
    ),
    surface!(
        "loom.views.definitions.create",
        SurfaceGroup::NotesLoom,
        "POST",
        "/workspaces/:workspace_id/loom/views/definitions",
        "Create a saved Block Collection View as one atomic view_def authority mutation.",
        "Identity headers; JSON {block_id, title, definition}. block_id is required and retained across retries.",
        "JSON saved view definition; an identical same-id retry converges and changed evidence returns 409."
    ),
    surface!(
        "loom.views.definitions.get",
        SurfaceGroup::NotesLoom,
        "GET",
        "/workspaces/:workspace_id/loom/views/definitions/:block_id",
        "Load one saved Block Collection View definition.",
        "workspace_id + block_id path params.",
        "JSON {block, definition}; 404 when absent."
    ),
    surface!(
        "loom.views.definitions.patch",
        SurfaceGroup::NotesLoom,
        "PATCH",
        "/workspaces/:workspace_id/loom/views/definitions/:block_id",
        "Persist a saved Block Collection View definition update and its recoverable recorder intent.",
        "Identity headers; workspace_id + block_id path params; JSON {definition}.",
        "JSON updated saved view definition."
    ),
    surface!(
        "loom.views.definitions.results",
        SurfaceGroup::NotesLoom,
        "POST",
        "/workspaces/:workspace_id/loom/views/definitions/:block_id/results",
        "Execute a saved Block Collection View against the authoritative Loom query backend.",
        "workspace_id + block_id path params; required JSON body (use {} for defaults, or {limit, offset}); limit is 100 by default and at most 500.",
        "JSON {kind, blocks, groups?, total_returned}; groups only for a grouped Kanban view."
    ),
    surface!(
        "loom.blocks.pin_order",
        SurfaceGroup::NotesLoom,
        "PUT",
        "/workspaces/:workspace_id/loom/blocks/:block_id/pin-order",
        "Set/clear the block's ordinal in the reorderable Pins grid. The set/clear \
         and its durable KNOWLEDGE_LOOM_BLOCK_MUTATED EventLedger receipt commit \
         in one embedded SurrealDB transaction (MT-024 atomic-receipt boundary). Tier 1 \
         Flight Recorder/EventLedger WIRED; Tier 2 internal_diagnostics and Tier 3 \
         Palmistry DEFERRED (not yet shipped in this worktree).",
        "JSON {pin_order} (null clears).",
        "JSON updated pin state."
    ),
    surface!(
        "loom.blocks.remove_pin",
        SurfaceGroup::NotesLoom,
        "POST",
        "/workspaces/:workspace_id/loom/blocks/:block_id/remove-pin",
        "Atomically remove a pin: clear pin_order AND unpin the block in ONE \
         embedded SurrealDB transaction alongside its durable KNOWLEDGE_LOOM_BLOCK_MUTATED \
         EventLedger receipt. Replaces the old two-call PUT /pin-order(null) + PATCH \
         {pinned:false} flow so no partial `cleared-but-still-pinned` state can \
         persist on failure (MT-024 FAIL_V2). Failure rolls the whole mutation back. \
         Tier 1 Flight Recorder/EventLedger WIRED; Tier 2 internal_diagnostics and \
         Tier 3 Palmistry DEFERRED.",
        "Path params (no body).",
        "JSON exact mutation receipt {block, event}; block has pinned=false and pin_order=null, and event carries event_id, event_sequence, and created_at."
    ),
    surface!(
        "loom.blocks.breadcrumbs",
        SurfaceGroup::NotesLoom,
        "GET",
        "/workspaces/:workspace_id/loom/blocks/:block_id/breadcrumbs",
        "Navigation breadcrumbs across the entity spine for a block.",
        "Path params.",
        "JSON breadcrumb chain."
    ),
    surface!(
        "loom.blocks.backlinks",
        SurfaceGroup::NotesLoom,
        "GET",
        "/workspaces/:workspace_id/loom/blocks/:block_id/backlinks",
        "Linked backlinks WITH context snippets for a block.",
        "Path params.",
        "JSON backlink rows."
    ),
    surface!(
        "loom.blocks.unlinked_mentions",
        SurfaceGroup::NotesLoom,
        "GET",
        "/workspaces/:workspace_id/loom/blocks/:block_id/unlinked-mentions",
        "Scan for unlinked mentions of this block's title across the workspace.",
        "Path params.",
        "JSON mention candidates (block, snippet)."
    ),
    surface!(
        "loom.folders.list",
        SurfaceGroup::NotesLoom,
        "GET",
        "/workspaces/:workspace_id/loom/folders",
        "List the folder tree with color labels and sort modes.",
        "workspace_id path param.",
        "JSON folder rows."
    ),
    surface!(
        "loom.folders.create",
        SurfaceGroup::NotesLoom,
        "POST",
        "/workspaces/:workspace_id/loom/folders",
        "Create a folder (color label, parent, sort mode).",
        "JSON folder spec.",
        "JSON created folder row."
    ),
    surface!(
        "loom.folders.get",
        SurfaceGroup::NotesLoom,
        "GET",
        "/workspaces/:workspace_id/loom/folders/:folder_id",
        "Load one folder.",
        "Path params.",
        "JSON folder row."
    ),
    surface!(
        "loom.folders.patch",
        SurfaceGroup::NotesLoom,
        "PATCH",
        "/workspaces/:workspace_id/loom/folders/:folder_id",
        "Update folder name/color/sort.",
        "JSON folder update subset.",
        "JSON updated folder row."
    ),
    surface!(
        "loom.folders.delete",
        SurfaceGroup::NotesLoom,
        "DELETE",
        "/workspaces/:workspace_id/loom/folders/:folder_id",
        "Delete a folder.",
        "Path params.",
        "Empty success; 404 when absent."
    ),
    surface!(
        "loom.folders.blocks.list",
        SurfaceGroup::NotesLoom,
        "GET",
        "/workspaces/:workspace_id/loom/folders/:folder_id/blocks",
        "List blocks in a folder under its sort mode.",
        "Path params.",
        "JSON block rows."
    ),
    surface!(
        "loom.folders.blocks.add",
        SurfaceGroup::NotesLoom,
        "PUT",
        "/workspaces/:workspace_id/loom/folders/:folder_id/blocks/:block_id",
        "Add a block to a folder.",
        "Path params.",
        "JSON membership row."
    ),
    surface!(
        "loom.folders.blocks.remove",
        SurfaceGroup::NotesLoom,
        "DELETE",
        "/workspaces/:workspace_id/loom/folders/:folder_id/blocks/:block_id",
        "Remove a block from a folder.",
        "Path params.",
        "Empty success."
    ),
    surface!(
        "loom.wiki.list",
        SurfaceGroup::NotesLoom,
        "GET",
        "/workspaces/:workspace_id/loom/wiki",
        "List compiled project-wiki pages with staleness verdicts.",
        "workspace_id path param.",
        "JSON wiki page rows with staleness verdicts."
    ),
    surface!(
        "loom.wiki.compile",
        SurfaceGroup::NotesLoom,
        "POST",
        "/workspaces/:workspace_id/loom/wiki",
        "Compile a project-wiki projection over Loom blocks (knowledge-as-compile-target).",
        "JSON wiki compile spec.",
        "JSON projection row (projection_id) + receipt."
    ),
    surface!(
        "loom.wiki.bootstrap",
        SurfaceGroup::NotesLoom,
        "POST",
        "/workspaces/:workspace_id/loom/wiki/bootstrap",
        "Bootstrap project-wiki pages from current Loom authority rows.",
        "JSON bootstrap options.",
        "JSON bootstrap report + receipt."
    ),
    surface!(
        "loom.wiki.drift_check",
        SurfaceGroup::NotesLoom,
        "POST",
        "/workspaces/:workspace_id/loom/wiki/drift-check",
        "Check project-wiki projection drift against Loom authority rows.",
        "JSON drift-check options.",
        "JSON drift verdicts."
    ),
    surface!(
        "loom.wiki.fanout",
        SurfaceGroup::NotesLoom,
        "POST",
        "/workspaces/:workspace_id/loom/wiki/fanout",
        "Fan out incremental project-wiki regeneration for stale pages.",
        "JSON fanout request.",
        "JSON fanout report + receipts."
    ),
    surface!(
        "loom.wiki.get",
        SurfaceGroup::NotesLoom,
        "GET",
        "/workspaces/:workspace_id/loom/wiki/:projection_id",
        "Load a compiled wiki projection (projection only, never authority).",
        "Path params.",
        "JSON projection content."
    ),
    surface!(
        "loom.wiki.delete",
        SurfaceGroup::NotesLoom,
        "DELETE",
        "/workspaces/:workspace_id/loom/wiki/:projection_id",
        "Delete a wiki projection.",
        "Path params.",
        "Empty success."
    ),
    surface!(
        "loom.wiki.regenerate",
        SurfaceGroup::NotesLoom,
        "POST",
        "/workspaces/:workspace_id/loom/wiki/:projection_id/regenerate",
        "Regenerate a stale wiki projection from current authority rows.",
        "Path params.",
        "JSON regenerated projection row + receipt."
    ),
    surface!(
        "loom.wiki.stale",
        SurfaceGroup::NotesLoom,
        "GET",
        "/workspaces/:workspace_id/loom/wiki/:projection_id/stale",
        "Staleness verdict for a wiki projection against source blocks.",
        "Path params.",
        "JSON staleness verdict."
    ),
    surface!(
        "loom.wiki.overlays.list",
        SurfaceGroup::NotesLoom,
        "GET",
        "/workspaces/:workspace_id/loom/wiki/:projection_id/overlays",
        "List editable overlays attached to a wiki projection.",
        "Path params.",
        "JSON overlay rows."
    ),
    surface!(
        "loom.wiki.overlays.add",
        SurfaceGroup::NotesLoom,
        "POST",
        "/workspaces/:workspace_id/loom/wiki/:projection_id/overlays",
        "Attach an editable overlay to a wiki page (operator edits survive \
         regeneration). The overlay insert and its durable KNOWLEDGE_LOOM_WIKI_MUTATED \
         EventLedger receipt commit in ONE embedded SurrealDB transaction (MT-025 FAIL_V2 \
         atomic-receipt boundary); a committed overlay can never lack durable \
         evidence, and a failed receipt rolls the overlay back. Tier 1 Flight \
         Recorder/EventLedger WIRED; Tier 2 internal_diagnostics and Tier 3 \
         Palmistry DEFERRED.",
        "JSON overlay spec.",
        "JSON created overlay row."
    ),
    surface!(
        "loom.wiki.overlays.delete",
        SurfaceGroup::NotesLoom,
        "DELETE",
        "/workspaces/:workspace_id/loom/wiki-overlays/:overlay_id",
        "Delete a wiki overlay.",
        "Path params.",
        "Empty success."
    ),
    surface!(
        "loom.import.markdown",
        SurfaceGroup::NotesLoom,
        "POST",
        "/workspaces/:workspace_id/loom/import/markdown",
        "Import a markdown corpus (Obsidian-style vault) into LoomBlocks with wikilink resolution.",
        "JSON markdown import payload.",
        "JSON import report (blocks created, links resolved)."
    ),
    surface!(
        "loom.import.asset",
        SurfaceGroup::NotesLoom,
        "POST",
        "/workspaces/:workspace_id/loom/import",
        "Import a file asset (media) into the workspace asset store.",
        "JSON {bytes_b64, original_filename, mime}, or {intake_item_id} for an Atelier intake item whose file Atelier holds (404 when it holds only the checksum); a file of at most 64 MiB, above that 413.",
        "JSON asset row (asset_id)."
    ),
    surface!(
        "loom.tags.list",
        SurfaceGroup::NotesLoom,
        "GET",
        "/workspaces/:workspace_id/loom/tags",
        "List tag hubs (tag blocks with usage counts).",
        "workspace_id path param.",
        "JSON tag hub rows."
    ),
    surface!(
        "loom.tags.resolve_name",
        SurfaceGroup::NotesLoom,
        "GET",
        "/workspaces/:workspace_id/loom/tags/resolve-name",
        "Find the tag hub that a tag name leads to. #Home and #home are the same name.",
        "workspace_id path param; canonical_name query param.",
        "JSON status: missing, resolved with block_id, or ambiguous with block_ids."
    ),
    surface!(
        "loom.tags.get",
        SurfaceGroup::NotesLoom,
        "GET",
        "/workspaces/:workspace_id/loom/tags/:tag_block_id",
        "Load one complete tag hub with direct sub-tags, tagged blocks, and the all-edge backlink count.",
        "workspace_id and tag_block_id path params; tag_block_id must identify a tag_hub block.",
        "JSON LoomTagHub row: block, sub_tags, tagged_blocks, backlink_count."
    ),
    surface!(
        "loom.tags.blocks",
        SurfaceGroup::NotesLoom,
        "GET",
        "/workspaces/:workspace_id/loom/tags/:tag_block_id/blocks",
        "List blocks carrying a tag.",
        "Path params.",
        "JSON block rows."
    ),
    surface!(
        "loom.edges.create",
        SurfaceGroup::NotesLoom,
        "POST",
        "/workspaces/:workspace_id/loom/edges",
        "Create a typed LoomEdge (link/reference/tag membership).",
        "JSON NewLoomEdge.",
        "JSON created edge row."
    ),
    surface!(
        "loom.edges.delete",
        SurfaceGroup::NotesLoom,
        "DELETE",
        "/workspaces/:workspace_id/loom/edges/:edge_id",
        "Delete a LoomEdge.",
        "Path params.",
        "Empty success."
    ),
    surface!(
        "loom.assets.get",
        SurfaceGroup::NotesLoom,
        "GET",
        "/workspaces/:workspace_id/assets/:asset_id",
        "Asset metadata (typed embed target for [[HS_images]]/[[HS_slideshow]]).",
        "Path params.",
        "JSON asset metadata."
    ),
    surface!(
        "loom.assets.content",
        SurfaceGroup::NotesLoom,
        "GET",
        "/workspaces/:workspace_id/assets/:asset_id/content",
        "Raw asset bytes.",
        "Path params.",
        "Binary body with content-type."
    ),
    surface!(
        "loom.assets.thumbnail",
        SurfaceGroup::NotesLoom,
        "GET",
        "/workspaces/:workspace_id/assets/:asset_id/thumbnail",
        "Asset thumbnail (preview pipeline output).",
        "Path params.",
        "Binary thumbnail or typed pending state."
    ),
    surface!(
        "loom.views.query",
        SurfaceGroup::NotesLoom,
        "GET",
        "/workspaces/:workspace_id/loom/views/:view_type",
        "Query a saved Loom view (filters + sort over blocks).",
        "view_type path param + filter query params.",
        "JSON view response rows."
    ),
    surface!(
        "loom.graph.traverse",
        SurfaceGroup::NotesLoom,
        "GET",
        "/workspaces/:workspace_id/loom/graph/traverse",
        "Bounded graph traversal from a start block (depth-capped at 8).",
        "start block + depth query params.",
        "JSON traversal (nodes, edges)."
    ),
    surface!(
        "loom.graph.local",
        SurfaceGroup::NotesLoom,
        "GET",
        "/workspaces/:workspace_id/loom/graph/local",
        "Local graph around one block (Obsidian-style local view).",
        "block + depth query params.",
        "JSON local graph."
    ),
    surface!(
        "loom.graph.global",
        SurfaceGroup::NotesLoom,
        "GET",
        "/workspaces/:workspace_id/loom/graph/global",
        "Global workspace graph with filtering.",
        "Filter query params.",
        "JSON global graph."
    ),
    surface!(
        "loom.metrics.recompute_all",
        SurfaceGroup::NotesLoom,
        "POST",
        "/workspaces/:workspace_id/loom/metrics/recompute",
        "Recompute derived metrics for all blocks in the workspace.",
        "workspace_id path param.",
        "JSON recompute report."
    ),
    surface!(
        "loom.search",
        SurfaceGroup::NotesLoom,
        "GET",
        "/workspaces/:workspace_id/loom/search",
        "Search Loom blocks (text + filters, observability-tiered).",
        "q + filter query params.",
        "JSON search hits."
    ),
    surface!(
        "loom.visual_debug",
        SurfaceGroup::NotesLoom,
        "GET",
        "/workspaces/:workspace_id/loom/visual-debug",
        "Bounded visual-debug snapshot of Loom graph, backlink, folder, and search state.",
        "start_block_id + q query params; optional limit.",
        "JSON hsk.loom_visual_debug@1 projection payload."
    ),
    surface!(
        "loom.graph_search",
        SurfaceGroup::NotesLoom,
        "GET",
        "/workspaces/:workspace_id/loom/graph-search",
        "Search across Loom blocks, ProjectKnowledgeIndex entities, and UserManual pages with explainable Loom retrieval-bias metadata.",
        "q + filter query params including source_kinds.",
        "JSON heterogeneous graph-search hits; Loom block hits include hsk.loom_retrieval_bias@1 metadata."
    ),
    // -- Model access configuration (api/model_access.rs) -----------------
    surface!(
        "model_access.providers.list",
        SurfaceGroup::ModelAccess,
        "GET",
        "/model-access/providers",
        "List non-secret cloud provider access status for the operator model picker.",
        "None.",
        "JSON cloud access enumeration with byok, cli_bridge, and excluded provider rows; never key material. 500 internal_error when the store fails during the rights check."
    ),
    surface!(
        "model_access.byok_key.store",
        SurfaceGroup::ModelAccess,
        "PUT",
        "/model-access/byok/:provider/key",
        "Store or rotate a BYOK API key in the injected cloud access vault.",
        "provider path param; JSON {api_key}; key material is accepted only at the transport boundary.",
        "JSON non-secret provider status; 400 empty_api_key, 404 provider_not_offered, 503 keychain_unavailable."
    ),
    surface!(
        "model_access.byok_key.delete",
        SurfaceGroup::ModelAccess,
        "DELETE",
        "/model-access/byok/:provider/key",
        "Delete a BYOK key idempotently through the cloud access vault.",
        "provider path param.",
        "JSON non-secret provider unavailable status; 404 provider_not_offered, 503 keychain_unavailable."
    ),
    surface!(
        "model_access.cli_bridge.login",
        SurfaceGroup::ModelAccess,
        "POST",
        "/model-access/cli-bridge/:provider/login",
        "Start the provider's own official CLI login as an in-app pseudo-terminal session after operator confirmation; no OS console window is opened and no foreground or Z-order change occurs.",
        "provider path param; operator-confirmed start of the provider-owned official login command.",
        "JSON login-session snapshot (session_id, typed status, provider transcript, bounded window); never key material; 404 provider_not_offered."
    ),
    surface!(
        "model_access.cli_bridge.login_session",
        SurfaceGroup::ModelAccess,
        "GET",
        "/model-access/cli-bridge-login/:session",
        "Poll one in-app official-CLI login session for its typed status, the provider's terminal transcript, and the remaining bounded-window budget.",
        "session path param.",
        "JSON login-session snapshot; 404 cli_login_session_not_found."
    ),
    surface!(
        "model_access.cli_bridge.login_session_input",
        SurfaceGroup::ModelAccess,
        "POST",
        "/model-access/cli-bridge-login/:session/input",
        "Deliver one operator response (device code or prompt answer) to the running login process's stdin so the interactive flow can be completed inside Handshake.",
        "session path param; JSON body {\"input\": \"<text>\"}.",
        "JSON login-session snapshot; 404 cli_login_session_not_found, 409 cli_login_session_finished."
    ),
    surface!(
        "model_access.cli_bridge.login_session_cancel",
        SurfaceGroup::ModelAccess,
        "POST",
        "/model-access/cli-bridge-login/:session/cancel",
        "Terminate the running in-app official-CLI login process and evict its session.",
        "session path param.",
        "JSON login-session snapshot with cancelled status; 404 cli_login_session_not_found."
    ),
    // -- ModelRuntime registry/control surface (api/model_runtime_registry.rs)
    surface!(
        "model_runtime.engine_profiles.list",
        SurfaceGroup::ModelRuntimeRegistry,
        "GET",
        "/workspaces/:workspace_id/engine-profiles",
        "Read the currently authorized workspace's durable Engine Profiles registry.",
        "workspace_id path; authenticated account session and current workspace read authority.",
        "JSON EngineProfileRegistryV1: registry_generation, immutable profile revisions/head generations/tombstones, active_generation and optional active identity; scoped authority and receipt integrity checked."
    ),
    surface!(
        "model_runtime.engine_profiles.mutate",
        SurfaceGroup::ModelRuntimeRegistry,
        "POST",
        "/workspaces/:workspace_id/engine-profiles",
        "Create, append a revision, tombstone or activate an Engine Profile through scoped CAS.",
        "JSON EngineProfileMutationRequestV1 {request_id, reason, expected_registry_generation, expected_active_generation, mutation}; mutation.operation=create/new_revision/tombstone/activate with snapshot and/or expected_head plus expected_head_generation. Actor/scope are server-derived.",
        "JSON current EngineProfileRegistryV1; ENGINE_PROFILE_MUTATION_RECORDED evidence. Invalid profile/fingerprint 400, conflict 409, unavailable 404, capacity 413, integrity 500 or storage 503. Failed mutations preserve prior state."
    ),
    surface!(
        "model_runtime.registry.list",
        SurfaceGroup::ModelRuntimeRegistry,
        "GET",
        "/model-runtime/registry",
        "List durable model-runtime registry rows joined to current READY catalog state.",
        "None.",
        "JSON hsk.model_runtime_registry_projection@3 with catalog revision, stable artifact identity, canonical path availability, adapter/runtime state, embedded SurrealDB active purposes, KV/LoRA/steering telemetry availability, ProcessOwnershipLedger link availability, performance availability, capability/compatibility-gated action availability and reasons, audit reference, and current live state."
    ),
    surface!(
        "model_runtime.process_ownership.get",
        SurfaceGroup::ModelRuntimeRegistry,
        "GET",
        "/model-runtime/process-ownership/:process_uuid",
        "Read the stored start and stop of one process of the mounted workspace.",
        "process_uuid path param (UUID). Requires the signed-in session that the workspace is mounted for.",
        "JSON hsk.model_runtime_process_ownership@1 with process_uuid, os_pid, engine_kind, started_at_utc, stopped_at_utc, exit_code, stop_reason, model_artifact_sha256, owner_role, owner_wp and sandbox_adapter_id. A process of another scope answers like an unknown one."
    ),
    surface!(
        "model_runtime.selection.post",
        SurfaceGroup::ModelRuntimeRegistry,
        "POST",
        "/model-runtime/selection",
        "Switch embedded SurrealDB application/default to another current READY completion model through a serialized audited SwapRequest.",
        "JSON {target_model_id, actor, reason}; all fields are bounded and control-free.",
        "JSON hsk.model_runtime_registry_projection@3 with the new application/default row and selection_receipt_ref; stale/non-READY, embedding-role, integrity, timeout, audit, or embedded SurrealDB CAS failures preserve the prior durable selection."
    ),
    surface!(
        "model_runtime.control.post",
        SurfaceGroup::ModelRuntimeRegistry,
        "POST",
        "/model-runtime/control",
        "Request a typed ModelRuntime lifecycle action through the runtime owner.",
        "JSON ModelRuntimeControlRequest schema_version 1 with request_id, current model_id, tagged action, timeout_ms in 1..=30000, optional expected_catalog_revision, and optional expected_selection_revision; unload requires catalog revision and adapter swap requires both revisions.",
        "JSON ModelRuntimeControlReceipt. Quiesce receipts prove admission closure; unload receipts report runtime unload and catalog update plus whether durable ProcessOwnershipLedger STOP committed; compatible-adapter swap requires catalog and selection CAS revisions and reports target START, source unload, durable adapter rebind, catalog replacement, selection rebound, and the source STOP verdict. A receipt with reconciliation_required=true is a truthful partial-state success: product state changed, and STOP durability is unconfirmed or rejected. If the STOP was not stored, nothing closes the open START while the app still runs; a later start on the same host closes it after this process has ended. Do not repeat the mutation."
    ),
    // -- Operator chat launch surface (api/operator_chat.rs) ---------------
    surface!(
        "operator_chat.models.list",
        SurfaceGroup::OperatorChat,
        "GET",
        "/operator-chat/models",
        "List the backend-owned operator-chat picker inventory and governed owner-session choices.",
        "Requires the signed-in session that the workspace is mounted for.",
        "JSON inventory_source, own_session_id (the caller's own chat session in this workspace, for owner_session_id of a launch; reading opens nothing), sessions, running_sessions (the running chat sessions of this login, each with run and runner for a validator designation), local, active_engine_profile, cloud_byok, cloud_cli_bridge, subagents, excluded rows and notes; local profile rows retain engine_profile snapshot/fingerprint and backend readiness; active labels a candidate, not acceptance. chat_requires_engine_profile true on a local row: a chat needs a profile for it first; standard_engine_profile is then the snapshot that a click or a create stores, or no_engine_profile_reason says why there is none (context_length_unknown, model_files_unreadable, has_engine_profile). notes: engine_profiles_unavailable (no profile could be read) or engine_profile_damaged (a damaged one is left out)."
    ),
    surface!(
        "operator_chat.selection.record",
        SurfaceGroup::OperatorChat,
        "POST",
        "/operator-chat/selection",
        "Record an operator chat model selection decision as a durable, Locus-bound selection audit on the scoped product router; the unscoped legacy router denies with 403 resource_scope_unavailable.",
        "JSON selection decision with run_id, selected_model_id and optional lane/model/provider context. Requires the signed-in session that the workspace is mounted for.",
        "JSON {status: recorded, selected_model_id, event_ledger_event_id}; 409 selection_locus_incomplete; 500 selection_audit_failed."
    ),
    surface!(
        "operator_chat.launch",
        SurfaceGroup::OperatorChat,
        "POST",
        "/operator-chat/launch",
        "Launch an operator chat lane through the sanctioned OperatorChatLaunchService. A local model starts only with an engine profile; one inside the backend (candle, llama_cpp), one cloud model, a command-line tool or a helper agent only for the Owner, signed in as a person. With validator_runner {run_id, lifetime_seconds} it starts the session that reviews that run instead of a chat.",
        "JSON ordinary launch inputs with owner_session_id (own_session_id of the model list for a first chat; the launch opens it), working_dir, prompt and lane/model/provider context; local profile launch also carries top-level engine_profile with full canonical snapshot/fingerprint; launch_id (optional, a new UUID of the client) lets the same login read the answer while it is written, and stop it. Requires the signed-in session that the workspace is mounted for.",
        "JSON launched run/lane payload echoing engine_profile for profile launches; without a profile selection_recorded says whether the audit of the selection was stored; genuine same-run admission/audit precede factory effects. The answer comes when the turn has ended; a launch whose caller goes away goes on within its time limits; one that needs longer, or whose login ends, is ended without a stored answer. With validator_runner: {runner, run_id, lane_id, working_dir, ends_at_utc, lifetime_seconds, needed_for_start_seconds}, or 409 validator_runner_refused with a code. 400 engine_profile_prompt_too_long with tokens_too_many; 422 for an unknown field; 503 launch_not_wired or fail-closed launch error envelope."
    ),
    surface!(
        "operator_chat.launch.answer",
        SurfaceGroup::OperatorChat,
        "GET",
        "/operator-chat/launch/:launch_id/answer",
        "Read what the model has written so far of a chat that the same login launched with this launch_id. Only in memory; the stored answer is the transcript.",
        "launch_id path param: the UUID that the launch carried. Requires the signed-in session that the workspace is mounted for, with fs.read on the workspace.",
        "JSON {text, end}: the whole text so far, and end null until the last part, then completed, cancelled or failed. 404 chat_not_running when this login has no such launch, or it ended more than ten seconds ago. 503 routing_not_wired when the coordinator is unavailable."
    ),
    surface!(
        "operator_chat.launch.stop",
        SurfaceGroup::OperatorChat,
        "POST",
        "/operator-chat/launch/:launch_id/stop",
        "Stop the running answer of a chat that the same login launched with this launch_id. No further output is taken, and its lane and model session end as cancelled.",
        "launch_id path param: the UUID that the launch carried. Requires the signed-in session that the workspace is mounted for, with fs.write create on the workspace.",
        "JSON {status: stopping}; the launch request itself then answers 409 chat_stopped. 404 chat_not_running when this login has no such launch now. 503 routing_not_wired when the coordinator is unavailable."
    ),
    surface!(
        "operator_chat.transcript.get",
        SurfaceGroup::OperatorChat,
        "GET",
        "/operator-chat/transcript/:run_id",
        "Fetch captured ModelLane transcript rows for an operator chat run, also of a chat that the same person had in this workspace under an earlier login. Reading only: an earlier chat cannot be continued.",
        "run_id path param. Requires the signed-in session that the workspace is mounted for, with fs.read on the workspace.",
        "JSON {run_id, rows}. 404 not_found for an unknown run, a run of another person or workspace, an earlier run that is no chat, and a chat that still runs under another live login. 500 model_lane_error when an answer inside an earlier chat is missing; a missing prompt or a missing last message is not noticed. 503 transcript_not_wired when the ModelLaneStore is unavailable."
    ),
    surface!(
        "operator_chat.earlier_chats.list",
        SurfaceGroup::OperatorChat,
        "GET",
        "/operator-chat/earlier-chats",
        "List the chats that the same person had in this workspace under other logins, the newest first. Read the text of one with GET /operator-chat/transcript/:run_id.",
        "Optional query: limit (1 to 50, default 20) and before (the next of the previous page). Requires fs.read on the workspace.",
        "JSON {chats: [{run_id, started_at, model, ended}], next}. ended is completed, failed, cancelled, cut_off (closed by the clean-up after a crash), no_end_recorded or damaged. next null is the end. A launch of several cloud models is not in the list. A chat that was cut off is missing until its login is over (up to 12 hours) or the clean-up has closed it. 503 earlier_runs_not_listed_yet while the list is not complete after a start."
    ),
    surface!(
        "operator_chat.artifact_approval",
        SurfaceGroup::OperatorChat,
        "POST",
        "/operator-chat/artifact-approval",
        "Approve the text of a stored chat message as the Owner: the product copies it into a new run with a launch plan and stores the approval. Starts nothing.",
        "JSON {operation_id (new UUID version 7), source_run_id, source_message_id, policy, stages [{stage_id, lane_kind, model_id, cli_provider}]}; an unknown field is refused. Workspace Owner only.",
        "JSON {context, message_id, artifact, launch_plan, validator_lane_id, operator_authority_ref, designation}. 409 artifact_approval_id_used for another request with the same operation_id; 400 for a message without its whole text or a stage with an API key; every caller without the rights gets the constant 403."
    ),
    surface!(
        "operator_chat.validator_designation",
        SurfaceGroup::OperatorChat,
        "POST",
        "/operator-chat/validator-designation",
        "Designate one running session as the validator of one run, as the Owner of the workspace.",
        "JSON {operation_id, action, scope, run, subject, expected, retention, runner {instance_ref, spawn_generation}, requested_task_snapshot}; run and runner come from running_sessions of GET /operator-chat/models; unknown fields are refused. Requires the Owner, signed in as a person in the session that the workspace is mounted for, with Create+fs.write and Read+fs.read.",
        "JSON {request, event, content_hash}. Every caller without the rights gets the constant 403; a session that no longer runs and a failed write answer 500 launch_failed_closed. The operator-chat-launch page lists every refusal."
    ),
    surface!(
        "operator_chat.routing.lifecycle",
        SurfaceGroup::OperatorChat,
        "POST",
        "/operator-chat/routing/lifecycle",
        "Execute one canonical six-policy routing graph through the production ModelLane coordinator.",
        "JSON OperatorChatRoutingLifecycleRequest with execution_id, selecting_decision_id, authority, canonical run context, and stage launch bindings. For validator_lane the Owner sends decision {operation_id, approval_ref, designation_ref, criteria} instead of selecting_decision_id and authority.",
        "JSON hsk.model_lane_routing_execution@5 state and per-stage lifecycle rows; 503 routing_not_wired or a typed fail-closed launch error envelope. cleanup_pending_instance_ids names sessions of the execution whose cleanup has begun and is not finished; it is absent when there is none."
    ),
    surface!(
        "operator_chat.routing.recover",
        SurfaceGroup::OperatorChat,
        "POST",
        "/operator-chat/routing/recover",
        "Recover and resume one durable routing execution from embedded SurrealDB/EventLedger authority.",
        "The original OperatorChatRoutingLifecycleRequest with the same execution_id and canonical run/stage bindings.",
        "JSON hsk.model_lane_routing_execution@5 state after fenced recovery; context or launch-plan drift fails closed. cleanup_pending_instance_ids names sessions of the execution whose cleanup has begun and is not finished; it is absent when there is none."
    ),
    surface!(
        "operator_chat.routing.waiting",
        SurfaceGroup::OperatorChat,
        "GET",
        "/operator-chat/routing/waiting",
        "List the work of the present sign-in in the open workspace that waits for the person or for a designated validator, the newest first.",
        "Optional query: limit (1 to 20, default 20) and before (the next of the previous page). For one entry with its whole texts: execution_id and stage_id, both. Requires fs.read on the workspace.",
        "JSON {waiting: [{execution_id, run_id, stage_id, waits_for, revision, asked_at_utc, lease_ends_at_utc, lease_has_ended, request, work, model, candidate, routing_request, validator}], unreadable: [{execution_id, run_id, stage_id, reason}], next}. A failure is an error status and never an empty list. The operator-chat-launch page explains the fields."
    ),
    surface!(
        "operator_chat.routing.authority",
        SurfaceGroup::OperatorChat,
        "POST",
        "/operator-chat/routing/authority",
        "Complete an awaiting Operator authority stage with the Operator approval and resume its canonical routing lifecycle; a validator stage ends through POST /operator-chat/routing/validator-review.",
        "JSON execution_id, stage_id, the original routing_request, and either the candidate {artifact_ref, artifact_sha256, attempt} that the waiting stage asks about or the message_id of an answer that is already stored; execution ids must match; an unknown field or a null is refused. Requires Read, Create and Update on the workspace.",
        "JSON hsk.model_lane_routing_execution@5 state; mismatched execution authority returns bad_request without mutation; a caller without the rights gets the constant 403. cleanup_pending_instance_ids names sessions of the execution whose cleanup has begun and is not finished; it is absent when there is none."
    ),
    surface!(
        "operator_chat.routing.validator_review",
        SurfaceGroup::OperatorChat,
        "POST",
        "/operator-chat/routing/validator-review",
        "Let the designated validator review the candidate of a waiting validator stage and end the stage with its signed report.",
        "JSON {execution_id, stage_id, designation_ref, operation_id (new UUID version 7), criteria (1 to 128 texts)}. Workspace Owner only.",
        "JSON {review {operation_id, signed, report, unusable_answer, answer_ref, verdict_ref}, validator_runner, execution}; execution is there when the stage has ended. 409 routing_decision_refused with a code, routing_stage_does_not_wait or routing_execution_changed. The operator-chat-launch page lists the codes."
    ),
    surface!(
        "operator_chat.routing.cancel",
        SurfaceGroup::OperatorChat,
        "POST",
        "/operator-chat/routing/cancel",
        "Cancel one durable routing execution and persist its operator-supplied reason.",
        "JSON {execution_id, reason}.",
        "JSON cancelled ModelLaneRoutingExecutionState with compensated/cancelled stage state and EventLedger authority; 500 routing_cancel_cleanup_incomplete {cancelled, cleanup_pending_instance_ids} when the end is stored but the cleanup of these sessions failed: send the same cancel again."
    ),
    // -- Live swarm admission control (api/operator_chat.rs, WP-1 MT-021) ---
    surface!(
        "operator_chat.model_folder.read",
        SurfaceGroup::OperatorChat,
        "GET",
        "/operator-chat/model-folder",
        "List the models of the folder that was chosen on this computer, and which engine preset opens each.",
        "Requires the signed-in session that the workspace is mounted for.",
        "JSON {folder, suggestion (the downloadsFolder of LM Studio), problem, genie_x_problem, models: [{model, name, detail, candle, llama_cpp, genie_x, candle_memory, llama_cpp_memory}]}. An engine field is null when that engine opens the model, else it says why not."
    ),
    surface!(
        "operator_chat.model_folder.choose",
        SurfaceGroup::OperatorChat,
        "PUT",
        "/operator-chat/model-folder",
        "Choose the model folder of this computer. The choice stays after a restart.",
        "JSON {folder: <whole path>}. Requires the signed-in session that the workspace is mounted for.",
        "The same JSON as the read. A path that is no folder keeps the earlier choice and problem says so."
    ),
    surface!(
        "operator_chat.model_folder.profile",
        SurfaceGroup::OperatorChat,
        "POST",
        "/operator-chat/model-folder/profile",
        "Make the Engine Profile of a model of the folder with an engine. It stores no profile.",
        "JSON {model (the model field of the list), engine: candle, llama_cpp or genie_x}.",
        "JSON {state: working, done_bytes, total_bytes} while the backend reads the model files (send the same request again); {state: ready, snapshot, already_saved}; or {state: failed, reason}. Store a snapshot with already_saved false by the operation create of POST /workspaces/:workspace_id/engine-profiles."
    ),
    surface!(
        "operator_chat.swarm.max_concurrent.read",
        SurfaceGroup::OperatorChat,
        "GET",
        "/operator-chat/swarm/max-concurrent",
        "Read the model-session concurrency cap currently IN FORCE plus the live session count.",
        "Requires the signed-in session that the workspace is mounted for.",
        "JSON {max_concurrent, live_sessions}; max_concurrent is the live admission-semaphore cap, never the value the coordinator was constructed with."
    ),
    surface!(
        "operator_chat.swarm.max_concurrent.set",
        SurfaceGroup::OperatorChat,
        "PUT",
        "/operator-chat/swarm/max-concurrent",
        "Change the live model-session concurrency cap without rebuilding the coordinator or killing running sessions.",
        "JSON {max_concurrent: <usize>}; values below 1 are clamped to 1. Requires the signed-in session that the workspace is mounted for. Only the person: a login that is not the person's gets 403 and the cap stays.",
        "JSON {requested, max_concurrent, fully_applied, live_sessions}; lowering is cooperative, so max_concurrent may stay above requested and fully_applied is then false."
    ),
    surface!(
        "operator_chat.swarm.budget.read",
        SurfaceGroup::OperatorChat,
        "GET",
        "/operator-chat/swarm/budget",
        "Read the resource limits in force and what is left of them in this run of the app.",
        "Requires the signed-in session that the workspace is mounted for.",
        "JSON {budget: {max_concurrent, max_concurrent_cold_starts, max_lifetime_spawns, max_total_tokens, max_total_cost_micros, max_committed_memory_bytes, max_concurrent_work_units, refuse_saturated_cold_start}, remaining: {concurrency_permits_available, lifetime_spawns_remaining, tokens_remaining, cost_micros_remaining, cost_usage_unknown, committed_memory_bytes_remaining, exhausted}, live_sessions}; a null limit is not set. 503 swarm_limits_unreadable when the stored limits cannot be read."
    ),
    // -- Run-scoped cloud consent control (api/operator_chat.rs) -----------
    surface!(
        "model_lane.cloud_single_run.grant_launch",
        SurfaceGroup::ModelLaneCloudConsent,
        "POST",
        "/operator-chat/cloud/single-run/grant-launch",
        "Approve one cloud consent for several lanes of one run and start them all; sending the request is the approval.",
        "JSON {grant, selections}: at least two cloud selections; projection_plan.export_delegation (audience_refs, source_scope, authorization_receipt_ref) is REQUIRED. The server derives target_bindings, fan_out_targets, audience_refs, scope_hash, payload_sha256 and redaction_summary from the launch; valid_until_utc is at most 12 hours ahead. Needs workspace Create and Update.",
        "JSON {projection_plan_id, consent_receipt_id, payload_sha256, target_bindings, instance_ids}. A failed launch cancels its lanes and revokes the consent; an unfinished cleanup is reported in the field cleanup (single_run_cleanup_incomplete) with the revocation to repeat."
    ),
    surface!(
        "model_lane.cloud_single_run.revoke",
        SurfaceGroup::ModelLaneCloudConsent,
        "POST",
        "/operator-chat/cloud/single-run/revoke",
        "Revoke one run-scoped cloud consent receipt and cancel every covered lane through durable cleanup/finalization.",
        "JSON canonical consent_receipt_ref plus revocation actor/reason context.",
        "JSON revocation result covering every canonical lane; retries are idempotent and incomplete cleanup remains retryable."
    ),
    // -- Dexterity ModelLane navigation (api/model_lane_navigation.rs) -----
    surface!(
        "model_lane.diagnostics.latest",
        SurfaceGroup::ModelLaneDiagnostics,
        "GET",
        "/swarm/model-lanes/diagnostics/latest",
        "Read the newest recorded run of the caller in the mounted workspace for the diagnostics pane.",
        "Account session + live channel binding with the right to read diagnostics.",
        "JSON run with its lanes, messages, leases, diagnostic tiers, MT runtime status and EventLedger event ids. 404 when the caller has no run."
    ),
    surface!(
        "model_lane.diagnostics.run",
        SurfaceGroup::ModelLaneDiagnostics,
        "GET",
        "/swarm/model-lanes/diagnostics/:run_id",
        "Read one recorded run of the mounted workspace for the diagnostics pane.",
        "run_id path param. Account session + live channel binding with the right to read diagnostics.",
        "The same JSON as the read of the latest run. A run the caller may not read answers like one that does not exist."
    ),
    surface!(
        "authority.workspace_activation.get",
        SurfaceGroup::Authority,
        "GET",
        "/authority/workspaces/:workspace_id/activation/:operation_id",
        "Read the stored outcome of one workspace activation of this session.",
        "workspace_id and operation_id (UUID) of the POST /authority/session that mounted the workspace, in the same session, with model_lane.navigation.read.",
        "JSON hsk.workspace_activation.observation@1 with the scope ids, readiness and outcome (applied with its result, or unresolved)."
    ),
    surface!(
        "authority.member_enrollment.confirm",
        SurfaceGroup::Authority,
        "POST",
        "/authority/member-enrollment-administrator/confirmation",
        "Confirm once, as the Owner, the administrator that may invite members. A person does this, never a model.",
        "JSON {operation_id, first_workspace_operation_id, parent_workspace_external_id, lifetime, password} in the login session of the Owner that created the first workspace; both workspace fields are the id of that workspace.",
        "JSON login token for the new administrator principal, valid for 60 seconds. Never log or show it."
    ),
    surface!(
        "authority.member_enrollment.issue",
        SurfaceGroup::Authority,
        "POST",
        "/authority/member-enrollments",
        "Issue one invitation for a new member account. A person does this, never a model.",
        "JSON {request_id, account_name, workspace_id, administrator_resource, current_password} in the session of the administrator; administrator_resource is administration_resource_id of GET /authority/session.",
        "200 with operation_id, invitation_secret and expiry (at most 60 seconds), or 202 with metadata only when the keychain write is undecided. Never log or show the secret."
    ),
    surface!(
        "authority.member_enrollment.get",
        SurfaceGroup::Authority,
        "GET",
        "/authority/member-enrollments/:operation_id",
        "Read the metadata of one invitation.",
        "operation_id path param (UUID) in the session of the administrator.",
        "JSON operation_id, account_id, principal_id, access_space_id, account_name, status and vault_state; no secret."
    ),
    surface!(
        "authority.member_enrollment.redeem",
        SurfaceGroup::Authority,
        "POST",
        "/authority/member-enrollments/:operation_id/redeem",
        "Redeem an invitation with a password of the invited person. A person does this, never a model.",
        "JSON {invitation_secret, password}; needs no session.",
        "JSON operation_id and outcome: consumed_now or same_attempt_already_consumed."
    ),
    surface!(
        "authority.member_enrollment.revoke",
        SurfaceGroup::Authority,
        "POST",
        "/authority/member-enrollments/:operation_id/revoke",
        "Withdraw an invitation that is active and has not expired. A person does this, never a model.",
        "JSON {request_id, workspace_id, administrator_resource, current_password} in the session of the administrator.",
        "JSON operation_id, request_id, event_id and event_sequence of the stored revocation."
    ),
    surface!(
        "model_lane.navigation.run",
        SurfaceGroup::ModelLaneNavigation,
        "GET",
        "/swarm/model-lanes/navigation/runs/:run_id",
        "Load one Dexterity ModelLane run navigation projection from embedded SurrealDB/EventLedger authority.",
        "run_id path param.",
        "JSON hsk.model_lane_navigation@2 projection with authorized run, lane, message, artifact, recovery and diagnostic identifiers, EventLedger refs and manual refs."
    ),
    surface!(
        "model_lane.navigation.lane",
        SurfaceGroup::ModelLaneNavigation,
        "GET",
        "/swarm/model-lanes/navigation/lanes/:lane_id",
        "Load one lane-scoped Dexterity navigation projection and related messages, leases, and recovery rows.",
        "lane_id path param.",
        "JSON hsk.model_lane_navigation@2 projection with lane and message identifiers and their EventLedger evidence."
    ),
    surface!(
        "model_lane.navigation.message",
        SurfaceGroup::ModelLaneNavigation,
        "GET",
        "/swarm/model-lanes/navigation/messages/:message_id",
        "Load one message-scoped Dexterity navigation projection and related lane/artifact/handoff rows.",
        "message_id path param.",
        "JSON hsk.model_lane_navigation@2 projection with the message identifier, source receipt and any authorized artifact aliases."
    ),
    surface!(
        "model_lane.navigation.artifact_context",
        SurfaceGroup::ModelLaneNavigation,
        "GET",
        "/swarm/model-lanes/navigation/artifacts",
        "Lookup ModelLane artifact and ContextBundle handoff authority by artifact ref, content hash, binding id, or context_bundle_id.",
        "One artifact selector query param (`artifact_ref`, `artifact_binding_id`, `artifact_manifest_ref`, `artifact_payload_ref`, `artifact_sha256`, or `content_hash`) and/or `context_bundle_id`; optional `run_id` narrows shared hashes/refs.",
        "JSON hsk.model_lane_navigation@2 projection with matching artifact and handoff identifiers, authorized aliases and EventLedger refs."
    ),
    surface!(
        "model_lane.navigation.trace_span",
        SurfaceGroup::ModelLaneNavigation,
        "GET",
        "/swarm/model-lanes/navigation/traces/:trace_id",
        "Lookup Dexterity run/lane/message/recovery rows by trace_id and optional span_id.",
        "trace_id path param; optional span_id query param.",
        "JSON hsk.model_lane_navigation@2 projection with matching source identifiers and EventLedger evidence for the trace or span."
    ),
    surface!(
        "model_lane.navigation.diagnostic_tier",
        SurfaceGroup::ModelLaneNavigation,
        "GET",
        "/swarm/model-lanes/navigation/diagnostics/:run_id",
        "Lookup HBR diagnostic tiers and MT runtime status for a Dexterity run.",
        "run_id path param; optional behavior_id, tier, and mt_id query params.",
        "JSON hsk.model_lane_navigation@2 projection with diagnostic tier and MT status identifiers, authorized microtask IDs and recovery links."
    ),
    surface!(
        "model_lane.navigation.recovery",
        SurfaceGroup::ModelLaneNavigation,
        "GET",
        "/swarm/model-lanes/navigation/recovery/:run_id",
        "Lookup checkpoint, recovery event, lease, diagnostic, and MT runtime recovery state for a Dexterity run.",
        "run_id path param.",
        "JSON hsk.model_lane_navigation@2 projection with checkpoint, recovery event, lease, diagnostic and MT status identifiers and EventLedger refs."
    ),
    surface!(
        "model_lane.navigation.lookup",
        SurfaceGroup::ModelLaneNavigation,
        "GET",
        "/swarm/model-lanes/navigation/lookup",
        "Resolve one ModelLane selector from the full no-context lookup matrix to an authoritative navigation projection.",
        "Exactly one query selector: run_id, lane_id, message_id, model_session_id, session_id, wp_id/work_packet_id, mt_id/micro_task_id, task_board_id, artifact_ref, context_bundle_id, locus_ref/locus_binding_ref (the binding stored on a run or lane), loom_block_id, or loom_ref with or without one leading loom:// (a Loom block that a stored context handoff of the run names together with the workspace of the request; needs the right to read the block, otherwise not_found), memory_pack_ref/memory_pack_hash, or fems_ref for the same value as memory_pack_ref (the value stored on a run; needs memory.read for the workspace's memory packs and read access to every source of the pack, otherwise not_found; packs the product writes with document sources are not recognised yet and answer not_found), event_ledger_event_id/seq, trace_id, span_id, or error_code (the code of a lane or recovery event, or the reason_code of a context handoff).",
        "JSON hsk.model_lane_navigation@2 projection for the resolved run. Errors include bad_request, not_found, ambiguous_lookup and internal_error."
    ),
    // -- UserManual (api/user_manual.rs — this group's own surface) --------
    surface!(
        "usermanual.pages.list",
        SurfaceGroup::UserManual,
        "GET",
        "/usermanual/pages",
        "List UserManual pages (filter by kind/audience). THE no-context entry point.",
        "Optional kind/audience/limit query params; identity headers optional (anonymous bootstrap allowed).",
        "JSON page rows (slug, title, page_kind, content_hash, manual_version)."
    ),
    surface!(
        "usermanual.pages.get",
        SurfaceGroup::UserManual,
        "GET",
        "/usermanual/pages/:slug",
        "Read one UserManual page with ordered sections and anchors.",
        "slug path param.",
        "JSON {page, sections, anchors} + bootstrap receipt id for a signed-in account; otherwise receipt null and receipt_reason. While no workspace is mounted: the built-in page."
    ),
    surface!(
        "usermanual.pages.links",
        SurfaceGroup::UserManual,
        "GET",
        "/usermanual/pages/:slug/links",
        "Outbound page links and inbound backlinks for a manual page.",
        "slug path param.",
        "JSON {outbound, inbound} slug lists."
    ),
    surface!(
        "usermanual.pages.projection",
        SurfaceGroup::UserManual,
        "GET",
        "/usermanual/pages/:slug/projection",
        "Render a page as HTML (stable data-hs-manual-* selectors) or markdown — projection only.",
        "slug path param + format=html|markdown query.",
        "JSON {format, rendered}."
    ),
    surface!(
        "usermanual.search",
        SurfaceGroup::UserManual,
        "GET",
        "/usermanual/search",
        "Bounded search across pages, sections, and tool entries.",
        "q + limit query params.",
        "JSON search hits (page/section/tool)."
    ),
    surface!(
        "usermanual.tools.list",
        SurfaceGroup::UserManual,
        "GET",
        "/usermanual/tools",
        "The machine-readable tool/command catalog (legacy + WP-009 surfaces).",
        "Optional status/origin/limit query params.",
        "JSON tool entry rows."
    ),
    surface!(
        "usermanual.tools.get",
        SurfaceGroup::UserManual,
        "GET",
        "/usermanual/tools/:tool_id",
        "One tool entry with schema fields, errors, and recovery steps.",
        "tool_id path param.",
        "JSON tool entry."
    ),
    surface!(
        "usermanual.features.list",
        SurfaceGroup::UserManual,
        "GET",
        "/usermanual/features",
        "Feature groups over tool entries.",
        "Optional limit query param.",
        "JSON feature entry rows."
    ),
    surface!(
        "usermanual.quickstart.get",
        SurfaceGroup::UserManual,
        "GET",
        "/usermanual/quickstarts/:area",
        "No-context quickstart bundle for an area (index|editor|loom|retrieval|validation|state-recovery|posekit).",
        "area path param.",
        "JSON bundled quickstart pages + startup commands + bootstrap receipt id for a signed-in account; otherwise receipt null and receipt_reason. While no workspace is mounted: the built-in pages."
    ),
    surface!(
        "usermanual.freshness",
        SurfaceGroup::UserManual,
        "GET",
        "/usermanual/freshness",
        "Freshness verdicts: seeded pages vs compiled-in corpus vs surface registry.",
        "None.",
        "JSON verdict rows (current/stale_content/uncovered_surface/dangling_anchor/missing_page) + receipt id (null without an account session). 503 workspace_activation_required while no workspace is mounted."
    ),
    surface!(
        "usermanual.access_points.list",
        SurfaceGroup::UserManual,
        "GET",
        "/usermanual/access-points",
        "Where the manual is reachable in-app (editor, Notes, retrieval debug, diagnostics, command palette).",
        "None.",
        "JSON access point rows (host_surface, target page slug, wiring contract)."
    ),
    surface!(
        "usermanual.legacy.model_manual",
        SurfaceGroup::UserManual,
        "GET",
        "/usermanual/legacy/model-manual",
        "Legacy ModelManual bridge: returns the canonical mapped payload AND emits a compatibility receipt (spec 10.15.8).",
        "None (legacy callers).",
        "JSON {deprecated: true, canonical, payload} + compatibility receipt id (null without an account session). Each canonical page carries slug, title and its stored manual_version and content_hash. 503 workspace_activation_required with the quickstart to read instead while no workspace is mounted."
    ),
    surface!(
        "usermanual.legacy.aliases",
        SurfaceGroup::UserManual,
        "GET",
        "/usermanual/legacy/aliases",
        "The deterministic legacy-name -> canonical mapping rows.",
        "None.",
        "JSON alias rows with deprecation notes."
    ),
    surface!(
        "usermanual.migration_plan",
        SurfaceGroup::UserManual,
        "GET",
        "/usermanual/migration-plan",
        "The MT-193 naming migration plan (typed rows, phases, blockers).",
        "None.",
        "JSON plan rows + aliases."
    ),
    surface!(
        "usermanual.spec_enrichment_seed",
        SurfaceGroup::UserManual,
        "GET",
        "/usermanual/spec-enrichment-seed",
        "Master Spec UserManual wording/appendix seed rows for future enrichment (MT-207).",
        "None.",
        "JSON seed rows (target module, anchor, proposed wording)."
    ),
    surface!(
        "usermanual.resync",
        SurfaceGroup::UserManual,
        "POST",
        "/usermanual/resync",
        "Re-seed the manual corpus from the compiled-in seed (idempotent; receipts per changed page). Write-gated.",
        "Account session with fs.write and x-hsk-actor-kind operator|system|local_model required; no session, no fs.write, cloud_model and unauthenticated are DENIED (403).",
        "JSON resync report (pages changed, version row) + receipt ids. 503 workspace_activation_required while no workspace is mounted."
    ),
    // -- atelier storage authority (api/atelier.rs; MT-138 readiness gate) ---
    // Declared here because the seeded `atelier-storage-authority` page
    // documents them with `http_route` anchors; an anchor without a registry row
    // is a dangling anchor in the MT-204 freshness check (MT-141 V2-R5).
    surface!(
        "atelier.overview",
        SurfaceGroup::Atelier,
        "GET",
        "/atelier/overview",
        "Bounded row counts for the curated Atelier tables plus per-family atelier event counts.",
        "None.",
        "JSON overview (table counts, event family counts)."
    ),
    surface!(
        "atelier.command_corpus.list",
        SurfaceGroup::Atelier,
        "GET",
        "/atelier/command-corpus",
        "Durable builtin-command projection descriptors ordered by action_id, capped.",
        "None.",
        "JSON array of command corpus descriptors."
    ),
    surface!(
        "atelier.posekit.openpose_export",
        SurfaceGroup::Atelier,
        "POST",
        "/atelier/posekit/openpose-export",
        "Render an OpenPose PNG and JSON for one view and store both with a receipt.",
        "JSON: source_ref, yaw_deg, pitch_deg, zoom, include_face, include_body, include_hands; optional rig_id, marker_edits, framing.",
        "JSON export: openpose_json, PNG and JSON artifact refs, receipt_ref; sidecars only with a rig."
    ),
    surface!(
        "atelier.posekit.openpose_png_bytes",
        SurfaceGroup::Atelier,
        "GET",
        "/atelier/posekit/openpose-png/bytes",
        "PNG bytes of an OpenPose export that named a stored rig.",
        "artifact_ref query param.",
        "image/png bytes; 404 for an export without a rig."
    ),
    surface!(
        "atelier.intake.folder_import",
        SurfaceGroup::Atelier,
        "POST",
        "/atelier/intake/folder-import",
        "Take one picture of a chosen folder into that folder's batch as a media asset and a pending item. The route reads no path.",
        "Query: folder_ref (64 hex), folder_label, file_name. Body: the picture's bytes, at most 64 MiB.",
        "JSON {batch_id, item_id, already_imported}. 422 names the reason: not_a_picture, broken_picture, picture_too_large, folder_full, batch_closed."
    ),
    surface!(
        "atelier.media_assets.ingest",
        SurfaceGroup::Atelier,
        "POST",
        "/atelier/media-assets",
        "Store one picture or video as a media asset of the caller's account. The route reads no path.",
        "Body: the file's bytes, at most 4 GiB (HANDSHAKE_MEDIA_INGEST_MAX_BYTES). Content-Type: the media type. Optional x-hsk-source-provenance and x-hsk-filename-hint.",
        "201 JSON {asset_id, content_hash, byte_len, mime, artifact_ref, dedup_hit}; 200 with dedup_hit when the account already held the bytes. 413 payload_too_large, 400 empty_payload."
    ),
    surface!(
        "atelier.intake.item_classification",
        SurfaceGroup::Atelier,
        "POST",
        "/atelier/intake/items/:item_id/classification",
        "Move one intake item to a lane; accepted links the media asset with its content_hash.",
        "JSON: lane (accepted|rejected|deferred|skipped|failed); optional reason, metadata. x-hsk-actor-id of the signed-in principal; x-hsk-actor-kind operator, or x-hsk-model-lease-id + x-hsk-session-id of a lease on the batch.",
        "JSON {item, asset_id, collection_id, collection_inserted, requested_by, ...}."
    ),
    surface!(
        "atelier.facial.analyze",
        SurfaceGroup::Atelier,
        "POST",
        "/atelier/intake/batches/:batch_id/facial/analyze",
        "Analyze every item of a batch and store the analysis and its receipt. Only the payload ref of a media asset of this account is opened.",
        "JSON: profile. x-hsk-actor-id of the signed-in principal; x-hsk-actor-kind operator, or x-hsk-model-lease-id + x-hsk-session-id of a lease on the batch.",
        "JSON summary (item_count, decoded_count, ...) with analysis and receipt artifact refs. An undecoded row reads external_ref_not_decoded."
    ),
    surface!(
        "atelier.facial.review.session",
        SurfaceGroup::Atelier,
        "POST",
        "/atelier/intake/batches/:batch_id/facial/review/session",
        "Create a sharded facial review session over a batch.",
        "JSON: optional profile, shard_count, claim_ttl_seconds. x-hsk-actor-id of the signed-in principal; x-hsk-actor-kind operator, or x-hsk-model-lease-id + x-hsk-session-id of a lease on the batch.",
        "JSON command response: status, result.session, result_artifact, receipt_artifact."
    ),
    surface!(
        "atelier.facial.features",
        SurfaceGroup::Atelier,
        "GET",
        "/atelier/facial/features",
        "The facial feature registry and the facial command routes.",
        "None.",
        "JSON features and command_routes."
    ),
    surface!(
        "atelier.facial.artifacts.read",
        SurfaceGroup::Atelier,
        "GET",
        "/atelier/facial/artifacts/read",
        "Read one facial JSON artifact of this account.",
        "artifact_ref query param: artifact://.handshake/artifacts/L1/{artifact_id}/payload.",
        "JSON {payload_schema_id, payload, content_hash, ...}; 404 for a missing artifact and for one of another account."
    ),
    surface!(
        "atelier.facial.review.claims",
        SurfaceGroup::Atelier,
        "POST",
        "/atelier/facial/review/claims",
        "Claim one review shard.",
        "JSON: session_artifact_ref; optional shard, claim_ttl_seconds, steal_expired, existing_claim_artifact_refs, decision_artifact_refs. x-hsk-actor-id of the signed-in principal; x-hsk-actor-kind operator, or x-hsk-model-lease-id + x-hsk-session-id of a lease on the session.",
        "JSON command response: the claim in result and result_artifact, or status blocked with a recovery_hint."
    ),
    surface!(
        "atelier.facial.review.decisions",
        SurfaceGroup::Atelier,
        "POST",
        "/atelier/facial/review/decisions",
        "Record one review decision under a claim.",
        "JSON: session_artifact_ref, claim_artifact_ref, item_id, decision, reason; optional tags, notes. x-hsk-actor-id of the signed-in principal; x-hsk-actor-kind operator, or x-hsk-model-lease-id + x-hsk-session-id of a lease on the session.",
        "JSON command response: the decision receipt."
    ),
    surface!(
        "atelier.facial.review.status",
        SurfaceGroup::Atelier,
        "POST",
        "/atelier/facial/review/status",
        "Status of a review session from its recorded claims and decisions.",
        "JSON: session_artifact_ref; optional claim_artifact_refs, decision_artifact_refs, now_utc. x-hsk-actor-id of the signed-in principal; x-hsk-actor-kind operator, or x-hsk-model-lease-id + x-hsk-session-id of a lease on the session.",
        "JSON command response: counts, shards and claims."
    ),
    surface!(
        "atelier.facial.review.montage",
        SurfaceGroup::Atelier,
        "POST",
        "/atelier/facial/review/montage",
        "Lay out one montage page of a review session.",
        "JSON: session_artifact_ref; optional decision_artifact_refs, page, columns, rows, tile_width, tile_height. x-hsk-actor-id of the signed-in principal; x-hsk-actor-kind operator, or x-hsk-model-lease-id + x-hsk-session-id of a lease on the session.",
        "JSON command response: the montage."
    ),
    surface!(
        "atelier.facial.review.export",
        SurfaceGroup::Atelier,
        "POST",
        "/atelier/facial/review/export",
        "Export the reviewed dataset manifest.",
        "JSON: session_artifact_ref, dataset_name, output_root_ref; optional decision_artifact_refs, repeats, allow_partial. x-hsk-actor-id of the signed-in principal; x-hsk-actor-kind operator, or x-hsk-model-lease-id + x-hsk-session-id of a lease on the session.",
        "JSON command response: the export manifest, or a typed status when blocked."
    ),
    surface!(
        "atelier.intake.batch_classifications",
        SurfaceGroup::Atelier,
        "POST",
        "/atelier/intake/batches/:batch_id/classifications",
        "Classify the items of a batch: a default lane with per-item overrides.",
        "JSON: default_lane; optional default_reason, metadata, overrides[item_id, lane, reason]. x-hsk-actor-id of the signed-in principal; x-hsk-actor-kind operator, or x-hsk-model-lease-id + x-hsk-session-id of a lease on the batch.",
        "JSON counts, a preview of applied rows and per-item failures."
    ),
    surface!(
        "atelier.contact_sheets.export",
        SurfaceGroup::Atelier,
        "POST",
        "/atelier/contact-sheets/export",
        "Render a contact sheet and store it as artifacts. A cell shows a small thumbnail of this account's own picture (rows 1-42, columns 1-24, so one sheet holds a whole batch); an item without a picture keeps a name tile. Thumbnails are kept for the next sheet. Above 64 MiB of thumbnails the rest stay name tiles and the sheet says how many are shown.",
        "JSON: source_kind, source_ref, rows, columns, dpi, items; optional include_labels, thumbnail_fit, output_path. x-hsk-actor-id of the signed-in principal; x-hsk-actor-kind operator, or x-hsk-model-lease-id + x-hsk-session-id of a lease on the sheet source.",
        "JSON artifact refs of the sheet."
    ),
    // -- kernel EventLedger reads (api/kernel.rs; MT-072 preference receipts) --
    surface!(
        "kernel.events.aggregate.list",
        SurfaceGroup::KernelEvents,
        "GET",
        "/kernel/events/aggregates/:aggregate_type/:aggregate_id",
        "Durable EventLedger events for one aggregate (e.g. preference_record receipts).",
        "aggregate_type and aggregate_id path params.",
        "JSON array of kernel events (event_id, event_type, payload, created_at)."
    ),
    // -- jobs (api/jobs.rs) -------------------------------------------------
    surface!(
        "jobs.create",
        SurfaceGroup::Jobs,
        "POST",
        "/jobs",
        "Create a job and run it as the requesting account in the named workspace.",
        "Account session with the workspace's fs.write grant. JSON job_kind, protocol_id, workspace_id (or job_inputs.workspace_id / job_inputs.wsid), optional doc_id and job_inputs. doc_summarize and doc_edit need a document that the account can read, named in job_inputs.doc_id, or in doc_id when job_inputs is absent; if both name one, it must be the same. Otherwise the answer is the constant 403, also when job_inputs names no document or its doc_id is no text, and no job is stored.",
        "JSON workflow run. A rejected or failed job request other than the 403 denial answers a plain-text message instead of JSON, so check the body type and not only the status. If your request ends before the answer, the job goes on. Look it up with GET /jobs before you send it again, otherwise a second job runs beside it."
    ),
    surface!(
        "jobs.list",
        SurfaceGroup::Jobs,
        "GET",
        "/jobs",
        "List the jobs of workspaces the account can read.",
        "Account session. Optional query filters status, job_kind, wsid, from, to.",
        "JSON array of jobs; jobs of other accounts are never listed."
    ),
    surface!(
        "jobs.get",
        SurfaceGroup::Jobs,
        "GET",
        "/jobs/:id",
        "Read one job the account can see.",
        "Account session; job id path param.",
        "JSON job. An unknown id and another account's job both answer the constant 403; a store fault after the login step answers 500 HSK-500-DB."
    ),
    surface!(
        "jobs.resume",
        SurfaceGroup::Jobs,
        "POST",
        "/jobs/:id/resume",
        "Resume a job as the requesting account after re-checking its workspace write grant.",
        "Account session with the workspace's fs.write grant; job id path param; optional JSON body retry_unconfirmed_attempt (the attempt_id from the job output's recovery field) to run an unconfirmed micro task attempt again.",
        "JSON workflow run, or 409 HSK-409-JOB-NOT-RESUMABLE; 400 HSK-400-JOB-RESUME-BODY; 409 HSK-409-WORKFLOW-ATTEMPT-NOT-UNCONFIRMED; 500 HSK-500-DB when the store fails during the check of the job or its rights. If your request ends before the answer, the job goes on. Look it up with GET /jobs/:id before you send it again; while the job runs, a second resume gets the 409."
    ),
    surface!(
        "jobs.cancel",
        SurfaceGroup::Jobs,
        "POST",
        "/jobs/:id/cancel",
        "Stop a running job or end a job that waits, as the requesting account after re-checking its workspace write grant.",
        "Account session with the workspace's fs.write grant; job id path param; no body.",
        "202 with outcome stop_requested, or already_stopping while an earlier stop is in progress (read the job until it is cancelled), 200 with outcome ended or already_ended; 409 HSK-409-WORKFLOW-JOB-NOT-STOPPABLE while a job publishes an artifact."
    ),
    surface!(
        "jobs.cloud_escalation.consent",
        SurfaceGroup::Jobs,
        "POST",
        "/jobs/:id/cloud_escalation/consent",
        "Record the operator's decision on a job that waits for cloud-escalation consent.",
        "Account session with the workspace's fs.write grant; job id path param; JSON request_id, approved, user_id (ignored as authority), optional ui_surface and notes.",
        "JSON status recorded, or 409 HSK-409-JOB-NOT-AWAITING-USER; 500 HSK-500-DB when the store fails during the check of the job or its rights. The receipt names the session principal."
    ),
    // -- debugger breakpoints per document (api/debug_adapter.rs) -----------
    surface!(
        "debug.document_breakpoints.get",
        SurfaceGroup::DocumentBreakpoints,
        "GET",
        "/debug/documents/:rich_document_id/breakpoints",
        "Read the durable debugger breakpoints of one rich document.",
        "Account session with the document's Read + fs.read grant; rich_document_id path param.",
        "JSON rich_document_id and breakpoints ordered by source_url, then line."
    ),
    surface!(
        "debug.document_breakpoints.replace",
        SurfaceGroup::DocumentBreakpoints,
        "PUT",
        "/debug/documents/:rich_document_id/breakpoints",
        "Replace the whole breakpoint set of one rich document and append one EventLedger receipt.",
        "Account session with the document's Update + fs.write grant; JSON workspace_id (the document's workspace) and breakpoints (source_url, line, condition, verified).",
        "JSON rich_document_id and the stored breakpoints."
    ),
    // -- product screenshot capture (api/kernel.rs) -------------------------
    surface!(
        "kernel.product_screenshot_capture.execute",
        SurfaceGroup::ProductScreenshotCapture,
        "POST",
        "/kernel/product_screenshot_capture/execute",
        "Capture one product screenshot by starting the server-chosen local Playwright adapter.",
        "Account session whose delegated capabilities contain exactly kernel.product_screenshot_capture.execute; JSON request (single-use request_id) and source_url.",
        "JSON artifact, durable receipt, proof and execution receipt naming the session principal."
    ),
    // -- WP-1 live orchestration debug console (api/console_stream.rs) -------
    surface!(
        "wp1.orchestration_console.stream",
        SurfaceGroup::Wp1OrchestrationConsole,
        "GET",
        "/wp1/diagnostics/console/stream",
        "Live WP-1 orchestration debug console over Server-Sent Events: model-lane launch/status changes, model invocations, resource/breaker/lease events, and (via the publish API) cloud-access/CLI-bridge login. NON-AUTHORITATIVE observability tee, never the durable store.",
        "Requires the signed-in session that the workspace is mounted for (x-hsk-session-token and x-hsk-channel-binding-token headers). Responds text/event-stream; connect replays the bounded recent history then follows the live tail.",
        "SSE stream of hsk.wp1_console_entry@1 events (seq, ts_unix_ms, severity, category, subject, detail, trace_id); periodic keep-alive comments; no lag notice. The stream ends with the session, its grant or the mount."
    ),
];

// ---------------------------------------------------------------------------
// MT-200: in-app access points.
// ---------------------------------------------------------------------------

/// Where the UserManual is exposed inside the product (MT-200). The backend
/// serves the registry + target routes; the concurrent frontend lane mounts
/// the panels/commands and calls `ui_wiring_route`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct AccessPoint {
    pub access_point_id: &'static str,
    /// `editor` | `notes_loom` | `retrieval_debug` | `diagnostics` |
    /// `command_palette` | `native_top_menu` | `native_user_manual`.
    pub host_surface: &'static str,
    /// `panel` | `command` | `deep_link`.
    pub entry_kind: &'static str,
    /// The manual page the access point opens.
    pub target_page_slug: &'static str,
    /// The backend route that serves the manual to this entry. The native app does not call it.
    pub ui_wiring_route: &'static str,
    /// Stable element id the frontend must use (visual-debug law).
    pub stable_element_id: &'static str,
    pub note: &'static str,
}

pub fn user_manual_access_points() -> &'static [AccessPoint] {
    ACCESS_POINTS
}

const ACCESS_POINTS: &[AccessPoint] = &[
    AccessPoint {
        access_point_id: "ap.editor.help",
        host_surface: "editor",
        entry_kind: "panel",
        target_page_slug: "rich-documents-surface",
        ui_wiring_route: "/usermanual/pages/rich-documents-surface",
        stable_element_id: "hs-usermanual-editor-help",
        note: "Rich editor help panel: save/load, history, projections, embeds, permission model.",
    },
    AccessPoint {
        access_point_id: "ap.editor.failure_help",
        host_surface: "editor",
        entry_kind: "deep_link",
        target_page_slug: "failure-modes-and-recovery",
        ui_wiring_route: "/usermanual/pages/failure-modes-and-recovery",
        stable_element_id: "hs-usermanual-editor-failure-help",
        note: "Shown next to typed editor errors (409 conflict, broken embeds).",
    },
    AccessPoint {
        access_point_id: "ap.notes.help",
        host_surface: "notes_loom",
        entry_kind: "panel",
        target_page_slug: "notes-loom-surface",
        ui_wiring_route: "/usermanual/pages/notes-loom-surface",
        stable_element_id: "hs-usermanual-notes-help",
        note: "Notes surface help: blocks, backlinks, graph, tags, folders, wiki projections.",
    },
    AccessPoint {
        access_point_id: "ap.retrieval_debug.help",
        host_surface: "retrieval_debug",
        entry_kind: "panel",
        target_page_slug: "retrieval-and-context-bundles-surface",
        ui_wiring_route: "/usermanual/pages/retrieval-and-context-bundles-surface",
        stable_element_id: "hs-usermanual-retrieval-help",
        note: "Retrieval trace viewer help: bundles, staleness, repair.",
    },
    AccessPoint {
        access_point_id: "ap.diagnostics.manual_tab",
        host_surface: "diagnostics",
        entry_kind: "panel",
        target_page_slug: "manual-toc",
        ui_wiring_route: "/usermanual/pages/manual-toc",
        stable_element_id: "hs-usermanual-diagnostics-tab",
        note: "Diagnostics manual tab: full TOC (spec 10.15.8 requires the diagnostics manual tab to resolve against UserManual authority).",
    },
    AccessPoint {
        access_point_id: "ap.diagnostics.recovery",
        host_surface: "diagnostics",
        entry_kind: "deep_link",
        target_page_slug: "state-recovery-guide",
        ui_wiring_route: "/usermanual/pages/state-recovery-guide",
        stable_element_id: "hs-usermanual-diagnostics-recovery",
        note: "State recovery guide linked from error reports.",
    },
    AccessPoint {
        access_point_id: "ap.command_palette.open_manual",
        host_surface: "command_palette",
        entry_kind: "command",
        target_page_slug: "manual-toc",
        ui_wiring_route: "/usermanual/pages/manual-toc",
        stable_element_id: "hs-usermanual-palette-open",
        note: "Palette command 'UserManual: Open' lists pages via /usermanual/pages.",
    },
    AccessPoint {
        access_point_id: "ap.command_palette.search_manual",
        host_surface: "command_palette",
        entry_kind: "command",
        target_page_slug: "manual-toc",
        ui_wiring_route: "/usermanual/search",
        stable_element_id: "hs-usermanual-palette-search",
        note: "Palette command 'UserManual: Search' calls /usermanual/search?q=.",
    },
    AccessPoint {
        access_point_id: "ap.native.help_menu.open_manual",
        host_surface: "native_top_menu",
        entry_kind: "command",
        target_page_slug: "manual-toc",
        ui_wiring_route: "/usermanual/pages",
        stable_element_id: "menu.help.user-manual",
        note: "Native app, menu HELP: Open User Manual. Opens the manual pane (ap.native.manual_pane).",
    },
    AccessPoint {
        access_point_id: "ap.native.operator_menu.open_manual",
        host_surface: "native_top_menu",
        entry_kind: "command",
        target_page_slug: "manual-toc",
        ui_wiring_route: "/usermanual/pages",
        stable_element_id: "menu.operator.user-manual",
        note: "Native app, operator menu: Open User Manual. Opens the manual pane (ap.native.manual_pane).",
    },
    AccessPoint {
        access_point_id: "ap.native.manual_pane",
        host_surface: "native_user_manual",
        entry_kind: "panel",
        target_page_slug: "manual-toc",
        ui_wiring_route: "/usermanual/pages",
        stable_element_id: "manual-pane",
        note: "Native manual pane that both menu entries open. It shows the manual of the native editors that is built into the app, with its own topics and search, and makes no backend request. The pages of this manual are not in it: read them over /usermanual/pages.",
    },
];

/// Substitute `:params` in a registered route with plausible probe values so
/// the doc-vs-runtime test can drive the real router. Unknown ids are FINE —
/// a handler 404/400 still proves the route+method are mounted; only a
/// router-level 404 (empty body) or 405 marks the documentation stale.
pub fn probe_path(route: &str) -> String {
    route
        .split('/')
        .map(|segment| match segment {
            s if s.starts_with(':') => match s {
                ":workspace_id" => "WS-PROBE",
                ":view_type" => "documents",
                ":format" => "markdown",
                ":area" => "index",
                ":slug" => "manual-toc",
                ":doc_version" => "1",
                _ => "PROBE-ID",
            },
            other => other,
        })
        .collect::<Vec<_>>()
        .join("/")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;

    #[test]
    fn surface_ids_and_route_method_pairs_are_unique() {
        let mut ids = BTreeSet::new();
        let mut pairs = BTreeSet::new();
        for s in wp009_surface_registry() {
            assert!(ids.insert(s.surface_id), "dup surface id {}", s.surface_id);
            assert!(
                pairs.insert((s.method, s.route)),
                "dup route {} {}",
                s.method,
                s.route
            );
            assert!(matches!(
                s.method,
                "GET" | "POST" | "PUT" | "DELETE" | "PATCH"
            ));
            assert!(s.route.starts_with('/'), "route must be absolute");
            assert!(!s.summary.trim().is_empty());
            assert!(!s.expected_input.trim().is_empty());
            assert!(!s.expected_output.trim().is_empty());
        }
    }

    #[test]
    fn access_points_target_known_slug_shapes_and_routes() {
        let mut ids = BTreeSet::new();
        for ap in user_manual_access_points() {
            assert!(ids.insert(ap.access_point_id), "dup {}", ap.access_point_id);
            assert!(matches!(
                ap.host_surface,
                "editor"
                    | "notes_loom"
                    | "retrieval_debug"
                    | "diagnostics"
                    | "command_palette"
                    | "native_top_menu"
                    | "native_user_manual"
            ));
            assert!(matches!(ap.entry_kind, "panel" | "command" | "deep_link"));
            assert!(ap.ui_wiring_route.starts_with("/usermanual/"));
            match ap.host_surface {
                "native_top_menu" => assert!(matches!(
                    ap.stable_element_id,
                    "menu.help.user-manual" | "menu.operator.user-manual"
                )),
                "native_user_manual" => assert_eq!(ap.stable_element_id, "manual-pane"),
                _ => assert!(ap.stable_element_id.starts_with("hs-usermanual-")),
            }
        }
        // Every host surface named by the MT-200 contract is present.
        let hosts: BTreeSet<_> = user_manual_access_points()
            .iter()
            .map(|ap| ap.host_surface)
            .collect();
        for host in [
            "editor",
            "notes_loom",
            "retrieval_debug",
            "diagnostics",
            "command_palette",
            "native_top_menu",
            "native_user_manual",
        ] {
            assert!(hosts.contains(host), "missing access point host {host}");
        }
    }

    #[test]
    fn probe_path_substitutes_every_param() {
        for s in wp009_surface_registry() {
            let probed = probe_path(s.route);
            assert!(
                !probed.contains(':'),
                "unsubstituted param in {} -> {}",
                s.route,
                probed
            );
        }
    }
}
