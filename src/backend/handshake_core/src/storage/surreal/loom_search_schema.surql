-- MT-016 dedicated embedding-model and LoomSearchV2 authority extension.
-- The shared schema owns workspaces, loom_blocks, loom_edges,
-- knowledge_retrieval_traces, and kernel_event_ledger. This file adds the
-- exact-scope fields and dedicated durable projections required by MT-016.

DEFINE FIELD OVERWRITE owner_account_id ON TABLE loom_blocks TYPE option<string> ASSERT $value = NONE OR string::trim($value) != '';
DEFINE FIELD OVERWRITE actor_principal_id ON TABLE loom_blocks TYPE option<string> ASSERT $value = NONE OR string::trim($value) != '';
DEFINE FIELD OVERWRITE authenticated_session_id ON TABLE loom_blocks TYPE option<string> ASSERT $value = NONE OR string::trim($value) != '';
DEFINE FIELD OVERWRITE access_space_id ON TABLE loom_blocks TYPE option<string> ASSERT $value = NONE OR string::trim($value) != '';
DEFINE FIELD OVERWRITE favorite ON TABLE loom_blocks TYPE bool DEFAULT false;
DEFINE FIELD OVERWRITE pin_order ON TABLE loom_blocks TYPE option<int>;
DEFINE INDEX OVERWRITE idx_loom_blocks_exact_scope ON TABLE loom_blocks FIELDS owner_account_id, actor_principal_id, authenticated_session_id, access_space_id, workspace_id;

DEFINE FIELD OVERWRITE block_id ON TABLE loom_block_search_index TYPE record<loom_blocks> ASSERT record::exists($value) AND record::id($value) = record::id($this.id) REFERENCE ON DELETE CASCADE;
DEFINE FIELD OVERWRITE owner_account_id ON TABLE loom_block_search_index TYPE option<string> ASSERT $value = NONE OR (string::trim($value) != '' AND $this.index_event_id != NONE);
DEFINE FIELD OVERWRITE actor_principal_id ON TABLE loom_block_search_index TYPE option<string> ASSERT $value = NONE OR (string::trim($value) != '' AND $this.index_event_id != NONE);
DEFINE FIELD OVERWRITE authenticated_session_id ON TABLE loom_block_search_index TYPE option<string> ASSERT $value = NONE OR (string::trim($value) != '' AND $this.index_event_id != NONE);
DEFINE FIELD OVERWRITE access_space_id ON TABLE loom_block_search_index TYPE option<string> ASSERT $value = NONE OR (string::trim($value) != '' AND $this.index_event_id != NONE);
DEFINE FIELD OVERWRITE workspace_id ON TABLE loom_block_search_index TYPE record<workspaces> ASSERT record::exists($value) REFERENCE ON DELETE CASCADE;
DEFINE FIELD OVERWRITE content_type ON TABLE loom_block_search_index TYPE string ASSERT string::trim($value) != '';
DEFINE FIELD OVERWRITE search_text ON TABLE loom_block_search_index TYPE string;
DEFINE FIELD OVERWRITE source_content_hash ON TABLE loom_block_search_index TYPE option<string> ASSERT $value = NONE OR (string::len($value) = 64 AND $this.index_event_id != NONE);
DEFINE FIELD OVERWRITE embedding ON TABLE loom_block_search_index TYPE option<array<float>> ASSERT $value = NONE OR array::len($value) = 768;
DEFINE FIELD OVERWRITE embedding_model ON TABLE loom_block_search_index TYPE option<string> ASSERT ($value = NONE) = ($this.embedding = NONE);
DEFINE FIELD OVERWRITE embedding_dimension ON TABLE loom_block_search_index TYPE option<int> ASSERT ($value = NONE AND $this.embedding = NONE) OR ($value = 768 AND $this.embedding != NONE);
DEFINE FIELD OVERWRITE lifecycle_state ON TABLE loom_block_search_index TYPE 'active' | 'stale' | 'revoked' DEFAULT 'active';
DEFINE FIELD OVERWRITE mutation_fingerprint ON TABLE loom_block_search_index TYPE option<string> ASSERT $value = NONE OR (string::len($value) = 64 AND $this.index_event_id != NONE);
DEFINE FIELD OVERWRITE index_event_id ON TABLE loom_block_search_index TYPE option<record<kernel_event_ledger>> ASSERT $value = NONE OR (record::exists($value) AND $this.owner_account_id != NONE AND $this.actor_principal_id != NONE AND $this.authenticated_session_id != NONE AND $this.access_space_id != NONE AND $this.source_content_hash != NONE AND $this.mutation_fingerprint != NONE) REFERENCE ON DELETE REJECT;
DEFINE FIELD OVERWRITE indexed_at ON TABLE loom_block_search_index TYPE datetime DEFAULT time::now();
DEFINE INDEX OVERWRITE pk_loom_block_search_index ON TABLE loom_block_search_index FIELDS block_id UNIQUE;
DEFINE INDEX OVERWRITE idx_loom_block_search_exact_scope ON TABLE loom_block_search_index FIELDS owner_account_id, actor_principal_id, authenticated_session_id, access_space_id, workspace_id, content_type;
DEFINE INDEX OVERWRITE idx_loom_block_search_embedding_space ON TABLE loom_block_search_index FIELDS owner_account_id, actor_principal_id, authenticated_session_id, access_space_id, workspace_id, embedding_model;
DEFINE INDEX OVERWRITE idx_loom_block_search_exact_scope_state ON TABLE loom_block_search_index FIELDS owner_account_id, actor_principal_id, authenticated_session_id, access_space_id, workspace_id, lifecycle_state;
DEFINE INDEX OVERWRITE idx_loom_block_search_receipt ON TABLE loom_block_search_index FIELDS index_event_id UNIQUE;
DEFINE INDEX OVERWRITE idx_loom_block_search_embedding_hnsw ON TABLE loom_block_search_index FIELDS embedding HNSW DIMENSION 768 TYPE F32 DIST COSINE;

DEFINE FIELD OVERWRITE owner_account_id ON TABLE knowledge_retrieval_traces TYPE option<string> ASSERT $value = NONE OR string::trim($value) != '';
DEFINE FIELD OVERWRITE actor_principal_id ON TABLE knowledge_retrieval_traces TYPE option<string> ASSERT $value = NONE OR string::trim($value) != '';
DEFINE FIELD OVERWRITE authenticated_session_id ON TABLE knowledge_retrieval_traces TYPE option<string> ASSERT $value = NONE OR string::trim($value) != '';
DEFINE FIELD OVERWRITE access_space_id ON TABLE knowledge_retrieval_traces TYPE option<string> ASSERT $value = NONE OR string::trim($value) != '';
DEFINE FIELD OVERWRITE query_fingerprint ON TABLE knowledge_retrieval_traces TYPE option<string> ASSERT $value = NONE OR string::len($value) = 64;
DEFINE FIELD OVERWRITE result_set_fingerprint ON TABLE knowledge_retrieval_traces TYPE option<string> ASSERT $value = NONE OR string::len($value) = 64;
DEFINE INDEX OVERWRITE idx_knowledge_retrieval_traces_exact_scope ON TABLE knowledge_retrieval_traces FIELDS owner_account_id, actor_principal_id, authenticated_session_id, access_space_id, workspace_id, created_at;

DEFINE FUNCTION OVERWRITE fn::wp012_search_hits_stored($row: object) {
    -- Whether every hit of this result set is stored exactly as its receipt names it. Only the rule of the table asks this,
    -- so it sees every row, and no hit asks its own rule. The rights to all blocks are asked before.
    LET $set = $row.id;
    LET $stored = SELECT * FROM loom_search_results WHERE result_set_id = $set ORDER BY ordinal;
    LET $own = $stored[WHERE owner_account_id = $row.owner_account_id AND actor_principal_id = $row.actor_principal_id
        AND authenticated_session_id = $row.authenticated_session_id AND access_space_id = $row.access_space_id
        AND workspace_id = $row.workspace_id AND result_set_fingerprint = $row.result_set_fingerprint];
    LET $shown = array::map($own, |$hit| { result_id: $hit.result_id, block_id: record::id($hit.block_id), ordinal: $hit.ordinal,
        source_index_event_id: record::id($hit.source_index_event_id), score: $hit.score, fts_rank: $hit.fts_rank,
        trgm_sim: $hit.trgm_sim, vector_sim: $hit.vector_sim, edge_degree: $hit.edge_degree, highlight: $hit.highlight });
    LET $named = array::map($row.receipt_event_id.payload.ordered_hits, |$hit| object::remove($hit, 'source_index_fingerprint'));
    RETURN array::len($stored) = $row.total AND $shown = $named;
};

DEFINE TABLE OVERWRITE loom_search_result_sets SCHEMAFULL PERMISSIONS FOR select WHERE fn::wp012_search_evidence($this) AND receipt_event_id.payload.contributor_manifest = contributor_manifest AND trace_id.contributor_manifest = contributor_manifest AND trace_id.trace_receipt_event_id = receipt_event_id AND trace_id.owner_account_id = owner_account_id AND trace_id.actor_principal_id = actor_principal_id AND trace_id.authenticated_session_id = authenticated_session_id AND trace_id.access_space_id = access_space_id AND trace_id.workspace_id = workspace_id AND trace_id.query_fingerprint = query_fingerprint AND trace_id.result_set_fingerprint = result_set_fingerprint AND receipt_event_id.payload.result_set_id = result_set_id AND receipt_event_id.payload.result_set_fingerprint = result_set_fingerprint AND fn::wp012_search_hits_stored($this) FOR create WHERE fn::wp012_search_evidence($this) AND receipt_event_id.payload.contributor_manifest = contributor_manifest AND trace_id.contributor_manifest = contributor_manifest AND trace_id.trace_receipt_event_id = receipt_event_id AND trace_id.owner_account_id = owner_account_id AND trace_id.actor_principal_id = actor_principal_id AND trace_id.authenticated_session_id = authenticated_session_id AND trace_id.access_space_id = access_space_id AND trace_id.workspace_id = workspace_id AND trace_id.query_fingerprint = query_fingerprint AND trace_id.result_set_fingerprint = result_set_fingerprint AND receipt_event_id.payload.result_set_id = result_set_id AND receipt_event_id.payload.result_set_fingerprint = result_set_fingerprint FOR update, delete NONE;
DEFINE FIELD OVERWRITE result_set_id ON TABLE loom_search_result_sets TYPE string ASSERT $value = record::id($this.id);
DEFINE FIELD OVERWRITE trace_id ON TABLE loom_search_result_sets TYPE record<knowledge_retrieval_traces> ASSERT record::exists($value) REFERENCE ON DELETE CASCADE;
DEFINE FIELD OVERWRITE owner_account_id ON TABLE loom_search_result_sets TYPE string ASSERT string::trim($value) != '';
DEFINE FIELD OVERWRITE actor_principal_id ON TABLE loom_search_result_sets TYPE string ASSERT string::trim($value) != '';
DEFINE FIELD OVERWRITE authenticated_session_id ON TABLE loom_search_result_sets TYPE string ASSERT string::trim($value) != '';
DEFINE FIELD OVERWRITE access_space_id ON TABLE loom_search_result_sets TYPE string ASSERT string::trim($value) != '';
DEFINE FIELD OVERWRITE workspace_id ON TABLE loom_search_result_sets TYPE record<workspaces> ASSERT record::exists($value) REFERENCE ON DELETE CASCADE;
DEFINE FIELD OVERWRITE query_fingerprint ON TABLE loom_search_result_sets TYPE string ASSERT string::len($value) = 64;
DEFINE FIELD OVERWRITE result_set_fingerprint ON TABLE loom_search_result_sets TYPE string ASSERT string::len($value) = 64;
DEFINE FIELD OVERWRITE semantic_available ON TABLE loom_search_result_sets TYPE bool;
DEFINE FIELD OVERWRITE embedding_model ON TABLE loom_search_result_sets TYPE option<string>;
DEFINE FIELD OVERWRITE total ON TABLE loom_search_result_sets TYPE int ASSERT $value >= 0;
DEFINE FIELD OVERWRITE receipt_event_id ON TABLE loom_search_result_sets TYPE record<kernel_event_ledger> ASSERT record::exists($value) REFERENCE ON DELETE REJECT;
DEFINE FIELD OVERWRITE created_at ON TABLE loom_search_result_sets TYPE datetime DEFAULT time::now();
DEFINE INDEX OVERWRITE pk_loom_search_result_sets ON TABLE loom_search_result_sets FIELDS result_set_id UNIQUE;
DEFINE INDEX OVERWRITE uq_loom_search_result_scope_fingerprint ON TABLE loom_search_result_sets FIELDS owner_account_id, actor_principal_id, authenticated_session_id, access_space_id, workspace_id, query_fingerprint, result_set_fingerprint UNIQUE;
DEFINE INDEX OVERWRITE idx_loom_search_result_receipt ON TABLE loom_search_result_sets FIELDS receipt_event_id UNIQUE;

DEFINE EVENT OVERWRITE wp012_search_result_set_hits ON TABLE loom_search_result_sets WHEN $event = 'CREATE' THEN {
    -- Runs after the create rule of the result set was true, in the same transaction. That rule has compared the hits of the
    -- receipt with the rights of the login. No login may write a hit itself.
    LET $set = $after;
    FOR $hit IN $set.receipt_event_id.payload.ordered_hits {
        CREATE type::record('loom_search_results', $hit.result_id) CONTENT {
            result_id: $hit.result_id, result_set_id: $set.id, block_id: type::record('loom_blocks', $hit.block_id),
            owner_account_id: $set.owner_account_id, actor_principal_id: $set.actor_principal_id,
            authenticated_session_id: $set.authenticated_session_id, access_space_id: $set.access_space_id,
            workspace_id: $set.workspace_id, result_set_fingerprint: $set.result_set_fingerprint, ordinal: $hit.ordinal,
            score: $hit.score, fts_rank: $hit.fts_rank, trgm_sim: $hit.trgm_sim, vector_sim: $hit.vector_sim,
            edge_degree: $hit.edge_degree, highlight: $hit.highlight,
            source_index_event_id: type::record('kernel_event_ledger', $hit.source_index_event_id)
        } RETURN NONE;
    };
};

DEFINE FUNCTION OVERWRITE fn::wp012_search_hit($row: object) {
    -- The hit that the receipt names at the place of this row. The place must be a parameter: behind a record link the
    -- engine knows no current row, so a field name in [ ] is NONE there and finds no hit.
    LET $ordinal = $row.ordinal;
    LET $hit = $row.result_set_id.receipt_event_id.payload.ordered_hits[$ordinal];
    RETURN $hit.result_id = $row.result_id
        AND $hit.block_id = record::id($row.block_id)
        AND $hit.ordinal = $row.ordinal
        AND $hit.source_index_event_id = record::id($row.source_index_event_id)
        AND $hit.source_index_fingerprint = type::record('loom_block_search_index', record::id($row.block_id)).mutation_fingerprint
        AND $hit.score = $row.score
        AND $hit.fts_rank = $row.fts_rank
        AND $hit.trgm_sim = $row.trgm_sim
        AND $hit.vector_sim = $row.vector_sim
        AND $hit.edge_degree = $row.edge_degree
        AND $hit.highlight = $row.highlight;
};

DEFINE TABLE OVERWRITE loom_search_results SCHEMAFULL PERMISSIONS FOR select WHERE fn::wp012_search_evidence({ result_set_id: result_set_id.result_set_id, trace_id: result_set_id.trace_id, receipt_event_id: result_set_id.receipt_event_id, owner_account_id: result_set_id.owner_account_id, actor_principal_id: result_set_id.actor_principal_id, authenticated_session_id: result_set_id.authenticated_session_id, access_space_id: result_set_id.access_space_id, workspace_id: result_set_id.workspace_id, query_fingerprint: result_set_id.query_fingerprint, result_set_fingerprint: result_set_id.result_set_fingerprint, contributor_manifest: result_set_id.contributor_manifest, total: result_set_id.total, semantic_available: result_set_id.semantic_available, embedding_model: result_set_id.embedding_model }) AND result_set_id.workspace_id = workspace_id AND result_set_id.result_set_fingerprint = result_set_fingerprint AND result_set_id.owner_account_id = owner_account_id AND result_set_id.actor_principal_id = actor_principal_id AND result_set_id.authenticated_session_id = authenticated_session_id AND result_set_id.access_space_id = access_space_id AND block_id.workspace_id = workspace_id AND (fn::mt120_loom_endpoint_access(block_id, record::id(workspace_id), 'read', 'fs.read') OR (block_id.source_rich_document_id = NONE AND block_id.content_type = 'view_def' AND fn::mt109_has_workspace_access(record::id(workspace_id), 'read', 'fs.read'))) AND ordinal >= 0 AND ordinal < result_set_id.total AND fn::wp012_search_hit($this) AND source_index_event_id = type::record('loom_block_search_index', record::id(block_id)).index_event_id FOR create, update, delete NONE;
DEFINE FIELD OVERWRITE result_id ON TABLE loom_search_results TYPE string ASSERT $value = record::id($this.id);
DEFINE FIELD OVERWRITE result_set_id ON TABLE loom_search_results TYPE record<loom_search_result_sets> ASSERT record::exists($value) REFERENCE ON DELETE CASCADE;
DEFINE FIELD OVERWRITE block_id ON TABLE loom_search_results TYPE record<loom_blocks> ASSERT record::exists($value) REFERENCE ON DELETE CASCADE;
DEFINE FIELD OVERWRITE owner_account_id ON TABLE loom_search_results TYPE string ASSERT string::trim($value) != '';
DEFINE FIELD OVERWRITE actor_principal_id ON TABLE loom_search_results TYPE string ASSERT string::trim($value) != '';
DEFINE FIELD OVERWRITE authenticated_session_id ON TABLE loom_search_results TYPE string ASSERT string::trim($value) != '';
DEFINE FIELD OVERWRITE access_space_id ON TABLE loom_search_results TYPE string ASSERT string::trim($value) != '';
DEFINE FIELD OVERWRITE workspace_id ON TABLE loom_search_results TYPE record<workspaces> ASSERT record::exists($value) REFERENCE ON DELETE CASCADE;
DEFINE FIELD OVERWRITE result_set_fingerprint ON TABLE loom_search_results TYPE string ASSERT string::len($value) = 64;
DEFINE FIELD OVERWRITE ordinal ON TABLE loom_search_results TYPE int ASSERT $value >= 0;
DEFINE FIELD OVERWRITE score ON TABLE loom_search_results TYPE float;
DEFINE FIELD OVERWRITE fts_rank ON TABLE loom_search_results TYPE float;
DEFINE FIELD OVERWRITE trgm_sim ON TABLE loom_search_results TYPE float;
DEFINE FIELD OVERWRITE vector_sim ON TABLE loom_search_results TYPE float;
DEFINE FIELD OVERWRITE edge_degree ON TABLE loom_search_results TYPE int ASSERT $value >= 0;
DEFINE FIELD OVERWRITE highlight ON TABLE loom_search_results TYPE string;
DEFINE FIELD OVERWRITE source_index_event_id ON TABLE loom_search_results TYPE record<kernel_event_ledger> ASSERT record::exists($value) REFERENCE ON DELETE REJECT;
DEFINE FIELD OVERWRITE created_at ON TABLE loom_search_results TYPE datetime DEFAULT time::now();
DEFINE INDEX OVERWRITE pk_loom_search_results ON TABLE loom_search_results FIELDS result_id UNIQUE;
DEFINE INDEX OVERWRITE uq_loom_search_results_ordinal ON TABLE loom_search_results FIELDS result_set_id, ordinal UNIQUE;
DEFINE INDEX OVERWRITE idx_loom_search_results_scope_set ON TABLE loom_search_results FIELDS owner_account_id, actor_principal_id, authenticated_session_id, access_space_id, workspace_id, result_set_id;

DEFINE FIELD OVERWRITE contributor_manifest ON TABLE loom_search_result_sets TYPE array<object> FLEXIBLE;
DEFINE FIELD OVERWRITE contributor_manifest.*.* ON TABLE loom_search_result_sets TYPE any;
