DEFINE TABLE IF NOT EXISTS model_lane_schema_state SCHEMAFULL;
DEFINE FIELD IF NOT EXISTS schema_version ON model_lane_schema_state TYPE string;
DEFINE FIELD IF NOT EXISTS schema_revision ON model_lane_schema_state TYPE int;
DEFINE FIELD IF NOT EXISTS apply_state ON model_lane_schema_state TYPE string;

DEFINE TABLE IF NOT EXISTS model_lane_recovery_order SCHEMAFULL;
DEFINE FIELD IF NOT EXISTS run_id ON model_lane_recovery_order TYPE string;
DEFINE FIELD IF NOT EXISTS next_value ON model_lane_recovery_order TYPE int DEFAULT 0;
DEFINE FIELD OVERWRITE owner_account_id ON model_lane_recovery_order TYPE string ASSERT string::trim($value) != '';
DEFINE FIELD OVERWRITE actor_principal_id ON model_lane_recovery_order TYPE string ASSERT string::trim($value) != '';
DEFINE FIELD OVERWRITE authenticated_session_id ON model_lane_recovery_order TYPE string ASSERT string::trim($value) != '';
DEFINE FIELD OVERWRITE access_space_id ON model_lane_recovery_order TYPE string ASSERT string::trim($value) != '';
DEFINE FIELD OVERWRITE workspace_id ON model_lane_recovery_order TYPE string ASSERT string::trim($value) != '';
DEFINE INDEX IF NOT EXISTS model_lane_recovery_order_scope ON model_lane_recovery_order FIELDS run_id, owner_account_id, actor_principal_id, authenticated_session_id, access_space_id, workspace_id UNIQUE;

DEFINE TABLE IF NOT EXISTS model_lane_authority SCHEMAFULL;
DEFINE FIELD IF NOT EXISTS record_kind ON model_lane_authority TYPE string;
DEFINE FIELD IF NOT EXISTS aggregate_id ON model_lane_authority TYPE string;
DEFINE FIELD IF NOT EXISTS run_id ON model_lane_authority TYPE string;
DEFINE FIELD OVERWRITE idempotency_key ON model_lane_authority TYPE string
    PERMISSIONS FOR select WHERE $wp012_recovery_discovery_only != true AND ($wp012_original_purpose != 'navigation_read') AND ($wp012_original_purpose != 'lane_cleanup' OR fn::wp012_cleanup_content($this));
DEFINE FIELD OVERWRITE record_json ON model_lane_authority TYPE string
    PERMISSIONS FOR select WHERE $wp012_recovery_discovery_only != true AND ($wp012_original_purpose != 'navigation_read') AND ($wp012_original_purpose != 'lane_cleanup' OR fn::wp012_cleanup_content($this));
DEFINE FIELD OVERWRITE search_terms ON model_lane_authority TYPE array<string> DEFAULT []
    PERMISSIONS FOR select WHERE $wp012_recovery_discovery_only != true AND ($wp012_original_purpose != 'navigation_read') AND ($wp012_original_purpose != 'lane_cleanup' OR fn::wp012_cleanup_content($this));
DEFINE FIELD IF NOT EXISTS event_id ON model_lane_authority TYPE string;
DEFINE FIELD OVERWRITE event_ledger_event_id ON model_lane_authority TYPE record<kernel_event_ledger> ASSERT record::exists($value) REFERENCE ON DELETE REJECT PERMISSIONS FOR select WHERE $wp012_recovery_discovery_only != true FOR create, update FULL;
DEFINE FIELD IF NOT EXISTS event_seq ON model_lane_authority TYPE int;
DEFINE FIELD IF NOT EXISTS event_stream_version ON model_lane_authority TYPE int;
DEFINE FIELD IF NOT EXISTS transaction_seq ON model_lane_authority TYPE int;
DEFINE FIELD OVERWRITE ordering_seq ON model_lane_authority TYPE option<int> PERMISSIONS FOR select WHERE $wp012_recovery_discovery_only != true FOR create, update FULL;
DEFINE FIELD OVERWRITE owner_account_id ON model_lane_authority TYPE string ASSERT string::trim($value) != '';
DEFINE FIELD OVERWRITE actor_principal_id ON model_lane_authority TYPE string ASSERT string::trim($value) != '';
DEFINE FIELD OVERWRITE authenticated_session_id ON model_lane_authority TYPE string ASSERT string::trim($value) != '';
DEFINE FIELD OVERWRITE access_space_id ON model_lane_authority TYPE string ASSERT string::trim($value) != '';
DEFINE FIELD OVERWRITE workspace_id ON model_lane_authority TYPE string ASSERT string::trim($value) != '';
DEFINE FIELD OVERWRITE created_at ON model_lane_authority TYPE datetime DEFAULT time::now() PERMISSIONS FOR select WHERE $wp012_recovery_discovery_only != true FOR create, update FULL;
DEFINE INDEX IF NOT EXISTS model_lane_authority_aggregate ON model_lane_authority FIELDS record_kind, aggregate_id, owner_account_id, actor_principal_id, authenticated_session_id, access_space_id, workspace_id UNIQUE;
DEFINE INDEX IF NOT EXISTS model_lane_authority_run ON model_lane_authority FIELDS record_kind, run_id, owner_account_id, workspace_id, event_seq;
DEFINE INDEX IF NOT EXISTS model_lane_authority_idempotency ON model_lane_authority FIELDS record_kind, idempotency_key, owner_account_id, actor_principal_id, authenticated_session_id, access_space_id, workspace_id UNIQUE;
DEFINE INDEX IF NOT EXISTS model_lane_authority_event ON model_lane_authority FIELDS event_id UNIQUE;
DEFINE INDEX IF NOT EXISTS model_lane_authority_kernel_event ON model_lane_authority FIELDS event_ledger_event_id;
DEFINE INDEX IF NOT EXISTS model_lane_authority_recovery_order ON model_lane_authority FIELDS record_kind, run_id, ordering_seq, owner_account_id, actor_principal_id, authenticated_session_id, access_space_id, workspace_id;

DEFINE TABLE IF NOT EXISTS model_lane_schema_registry SCHEMAFULL;
DEFINE FIELD IF NOT EXISTS schema_id ON model_lane_schema_registry TYPE string;
DEFINE FIELD IF NOT EXISTS schema_version ON model_lane_schema_registry TYPE int;
DEFINE FIELD IF NOT EXISTS record_kind ON model_lane_schema_registry TYPE string;
DEFINE FIELD IF NOT EXISTS table_name ON model_lane_schema_registry TYPE string;
DEFINE FIELD IF NOT EXISTS source_component ON model_lane_schema_registry TYPE string;
DEFINE FIELD OVERWRITE owner_account_id ON model_lane_schema_registry TYPE string ASSERT string::trim($value) != '';
DEFINE FIELD OVERWRITE actor_principal_id ON model_lane_schema_registry TYPE string ASSERT string::trim($value) != '';
DEFINE FIELD OVERWRITE authenticated_session_id ON model_lane_schema_registry TYPE string ASSERT string::trim($value) != '';
DEFINE FIELD OVERWRITE access_space_id ON model_lane_schema_registry TYPE string ASSERT string::trim($value) != '';
DEFINE FIELD OVERWRITE workspace_id ON model_lane_schema_registry TYPE string ASSERT string::trim($value) != '';
DEFINE INDEX IF NOT EXISTS model_lane_schema_registry_schema_id ON model_lane_schema_registry FIELDS schema_id, owner_account_id, actor_principal_id, authenticated_session_id, access_space_id, workspace_id UNIQUE;

DEFINE TABLE IF NOT EXISTS model_lane_routing_execution SCHEMAFULL;
DEFINE FIELD IF NOT EXISTS execution_id ON model_lane_routing_execution TYPE string;
DEFINE FIELD IF NOT EXISTS run_id ON model_lane_routing_execution TYPE string;
DEFINE FIELD IF NOT EXISTS revision ON model_lane_routing_execution TYPE int;
DEFINE FIELD IF NOT EXISTS context_hash ON model_lane_routing_execution TYPE string ASSERT string::len($value) = 64;
DEFINE FIELD IF NOT EXISTS record_json ON model_lane_routing_execution TYPE object FLEXIBLE;
DEFINE FIELD IF NOT EXISTS record_json.* ON model_lane_routing_execution TYPE any;
DEFINE FIELD IF NOT EXISTS event_ledger_event_id ON model_lane_routing_execution TYPE record<kernel_event_ledger> ASSERT record::exists($value) REFERENCE ON DELETE REJECT;
DEFINE FIELD OVERWRITE event_ledger_seq ON model_lane_routing_execution TYPE int ASSERT $value > 0;
DEFINE FIELD IF NOT EXISTS owner_account_id ON model_lane_routing_execution TYPE string ASSERT string::trim($value) != '';
DEFINE FIELD IF NOT EXISTS actor_principal_id ON model_lane_routing_execution TYPE string ASSERT string::trim($value) != '';
DEFINE FIELD IF NOT EXISTS authenticated_session_id ON model_lane_routing_execution TYPE string ASSERT string::trim($value) != '';
DEFINE FIELD IF NOT EXISTS access_space_id ON model_lane_routing_execution TYPE string ASSERT string::trim($value) != '';
DEFINE FIELD IF NOT EXISTS workspace_id ON model_lane_routing_execution TYPE string ASSERT string::trim($value) != '';
DEFINE INDEX IF NOT EXISTS model_lane_routing_execution_scope_identity ON model_lane_routing_execution FIELDS execution_id, owner_account_id, actor_principal_id, authenticated_session_id, access_space_id, workspace_id UNIQUE;
DEFINE INDEX IF NOT EXISTS model_lane_routing_execution_scope_run ON model_lane_routing_execution FIELDS run_id, owner_account_id, actor_principal_id, authenticated_session_id, access_space_id, workspace_id, event_ledger_seq;

DEFINE TABLE IF NOT EXISTS model_lane_routing_stage_attempt SCHEMAFULL;
DEFINE FIELD IF NOT EXISTS attempt_id ON model_lane_routing_stage_attempt TYPE string;
DEFINE FIELD IF NOT EXISTS execution_id ON model_lane_routing_stage_attempt TYPE string;
DEFINE FIELD IF NOT EXISTS run_id ON model_lane_routing_stage_attempt TYPE string;
DEFINE FIELD IF NOT EXISTS stage_id ON model_lane_routing_stage_attempt TYPE string;
DEFINE FIELD IF NOT EXISTS attempt ON model_lane_routing_stage_attempt TYPE int;
DEFINE FIELD IF NOT EXISTS state ON model_lane_routing_stage_attempt TYPE string;
DEFINE FIELD IF NOT EXISTS lease_owner ON model_lane_routing_stage_attempt TYPE option<string>;
DEFINE FIELD IF NOT EXISTS fencing_token ON model_lane_routing_stage_attempt TYPE option<string>;
DEFINE FIELD IF NOT EXISTS lease_expires_at_unix_ms ON model_lane_routing_stage_attempt TYPE option<int>;
DEFINE FIELD IF NOT EXISTS record_json ON model_lane_routing_stage_attempt TYPE object FLEXIBLE;
DEFINE FIELD IF NOT EXISTS record_json.* ON model_lane_routing_stage_attempt TYPE any;
DEFINE FIELD IF NOT EXISTS event_ledger_event_id ON model_lane_routing_stage_attempt TYPE record<kernel_event_ledger> ASSERT record::exists($value) REFERENCE ON DELETE REJECT;
DEFINE FIELD OVERWRITE event_ledger_seq ON model_lane_routing_stage_attempt TYPE int ASSERT $value > 0;
DEFINE FIELD IF NOT EXISTS owner_account_id ON model_lane_routing_stage_attempt TYPE string ASSERT string::trim($value) != '';
DEFINE FIELD IF NOT EXISTS actor_principal_id ON model_lane_routing_stage_attempt TYPE string ASSERT string::trim($value) != '';
DEFINE FIELD IF NOT EXISTS authenticated_session_id ON model_lane_routing_stage_attempt TYPE string ASSERT string::trim($value) != '';
DEFINE FIELD IF NOT EXISTS access_space_id ON model_lane_routing_stage_attempt TYPE string ASSERT string::trim($value) != '';
DEFINE FIELD IF NOT EXISTS workspace_id ON model_lane_routing_stage_attempt TYPE string ASSERT string::trim($value) != '';
DEFINE INDEX IF NOT EXISTS model_lane_routing_attempt_scope_identity ON model_lane_routing_stage_attempt FIELDS execution_id, stage_id, attempt, owner_account_id, actor_principal_id, authenticated_session_id, access_space_id, workspace_id UNIQUE;
DEFINE INDEX IF NOT EXISTS model_lane_routing_attempt_scope_run ON model_lane_routing_stage_attempt FIELDS run_id, owner_account_id, actor_principal_id, authenticated_session_id, access_space_id, workspace_id, event_ledger_seq;

DEFINE TABLE IF NOT EXISTS model_lane_routing_outbox SCHEMAFULL;
DEFINE FIELD IF NOT EXISTS command_id ON model_lane_routing_outbox TYPE string;
DEFINE FIELD IF NOT EXISTS execution_id ON model_lane_routing_outbox TYPE string;
DEFINE FIELD IF NOT EXISTS run_id ON model_lane_routing_outbox TYPE string;
DEFINE FIELD IF NOT EXISTS stage_id ON model_lane_routing_outbox TYPE string;
DEFINE FIELD IF NOT EXISTS attempt ON model_lane_routing_outbox TYPE int;
DEFINE FIELD IF NOT EXISTS status ON model_lane_routing_outbox TYPE string;
DEFINE FIELD IF NOT EXISTS lease_owner ON model_lane_routing_outbox TYPE option<string>;
DEFINE FIELD IF NOT EXISTS fencing_token ON model_lane_routing_outbox TYPE option<string>;
DEFINE FIELD IF NOT EXISTS lease_expires_at_unix_ms ON model_lane_routing_outbox TYPE option<int>;
DEFINE FIELD IF NOT EXISTS event_ledger_event_id ON model_lane_routing_outbox TYPE record<kernel_event_ledger> ASSERT record::exists($value) REFERENCE ON DELETE REJECT;
DEFINE FIELD OVERWRITE event_ledger_seq ON model_lane_routing_outbox TYPE int ASSERT $value > 0;
DEFINE FIELD IF NOT EXISTS created_at_unix_ms ON model_lane_routing_outbox TYPE int;
DEFINE FIELD IF NOT EXISTS updated_at_unix_ms ON model_lane_routing_outbox TYPE int;
DEFINE FIELD IF NOT EXISTS owner_account_id ON model_lane_routing_outbox TYPE string ASSERT string::trim($value) != '';
DEFINE FIELD IF NOT EXISTS actor_principal_id ON model_lane_routing_outbox TYPE string ASSERT string::trim($value) != '';
DEFINE FIELD IF NOT EXISTS authenticated_session_id ON model_lane_routing_outbox TYPE string ASSERT string::trim($value) != '';
DEFINE FIELD IF NOT EXISTS access_space_id ON model_lane_routing_outbox TYPE string ASSERT string::trim($value) != '';
DEFINE FIELD IF NOT EXISTS workspace_id ON model_lane_routing_outbox TYPE string ASSERT string::trim($value) != '';
DEFINE INDEX IF NOT EXISTS model_lane_routing_outbox_scope_identity ON model_lane_routing_outbox FIELDS command_id, owner_account_id, actor_principal_id, authenticated_session_id, access_space_id, workspace_id UNIQUE;
DEFINE INDEX IF NOT EXISTS model_lane_routing_outbox_scope_run ON model_lane_routing_outbox FIELDS run_id, owner_account_id, actor_principal_id, authenticated_session_id, access_space_id, workspace_id, event_ledger_seq;

DEFINE TABLE IF NOT EXISTS model_lane_routing_extra_event_link SCHEMAFULL;
DEFINE FIELD IF NOT EXISTS execution_id ON model_lane_routing_extra_event_link TYPE string ASSERT string::trim($value) != '';
DEFINE FIELD IF NOT EXISTS run_id ON model_lane_routing_extra_event_link TYPE string ASSERT string::trim($value) != '';
DEFINE FIELD IF NOT EXISTS revision ON model_lane_routing_extra_event_link TYPE int ASSERT $value > 0;
DEFINE FIELD IF NOT EXISTS idempotency_key ON model_lane_routing_extra_event_link TYPE string ASSERT string::trim($value) != '';
DEFINE FIELD IF NOT EXISTS event_ledger_event_id ON model_lane_routing_extra_event_link TYPE record<kernel_event_ledger> ASSERT record::exists($value) REFERENCE ON DELETE REJECT;
DEFINE FIELD OVERWRITE event_ledger_seq ON model_lane_routing_extra_event_link TYPE int ASSERT $value > 0;
DEFINE FIELD IF NOT EXISTS owner_account_id ON model_lane_routing_extra_event_link TYPE string ASSERT string::trim($value) != '';
DEFINE FIELD IF NOT EXISTS actor_principal_id ON model_lane_routing_extra_event_link TYPE string ASSERT string::trim($value) != '';
DEFINE FIELD IF NOT EXISTS authenticated_session_id ON model_lane_routing_extra_event_link TYPE string ASSERT string::trim($value) != '';
DEFINE FIELD IF NOT EXISTS access_space_id ON model_lane_routing_extra_event_link TYPE string ASSERT string::trim($value) != '';
DEFINE FIELD IF NOT EXISTS workspace_id ON model_lane_routing_extra_event_link TYPE string ASSERT string::trim($value) != '';
DEFINE INDEX IF NOT EXISTS model_lane_routing_extra_event_scope_identity ON model_lane_routing_extra_event_link FIELDS execution_id, revision, idempotency_key, owner_account_id, actor_principal_id, authenticated_session_id, access_space_id, workspace_id UNIQUE;
DEFINE INDEX IF NOT EXISTS model_lane_routing_extra_event_scope_replay ON model_lane_routing_extra_event_link FIELDS execution_id, revision, owner_account_id, actor_principal_id, authenticated_session_id, access_space_id, workspace_id, event_ledger_seq;

-- CRDT proposal application identity is consumed by the atomic ModelLane
-- message authority gate. These fields remain on the canonical embedded
-- SurrealDB proposal row; they are not a compatibility projection.
DEFINE FIELD IF NOT EXISTS applied_update_id ON knowledge_crdt_ai_edit_proposals TYPE option<string>;
DEFINE FIELD IF NOT EXISTS applied_update_sha256 ON knowledge_crdt_ai_edit_proposals TYPE option<string>;
DEFINE FIELD OVERWRITE applied_event_id ON knowledge_crdt_ai_edit_proposals TYPE option<record<kernel_event_ledger>> ASSERT $value = NONE OR $this.owner_account_id != NONE OR record::exists($value) REFERENCE ON DELETE REJECT;
DEFINE FIELD OVERWRITE last_transition_event_id ON knowledge_crdt_ai_edit_proposals TYPE option<record<kernel_event_ledger>> ASSERT $value = NONE OR $this.owner_account_id != NONE REFERENCE ON DELETE REJECT;

-- Every CRDT authority row is attributed directly to the same exact
-- five-field ResourceScope used by ModelLane. Missing legacy attribution is
-- intentionally unreadable by the scoped provider.
DEFINE FIELD OVERWRITE owner_account_id ON kernel_crdt_updates TYPE option<string> ASSERT $value = NONE OR ($this.actor_principal_id != NONE AND $this.authenticated_session_id != NONE AND $this.access_space_id != NONE);
DEFINE FIELD OVERWRITE actor_principal_id ON kernel_crdt_updates TYPE option<string> ASSERT $value = NONE OR ($this.owner_account_id != NONE);
DEFINE FIELD OVERWRITE authenticated_session_id ON kernel_crdt_updates TYPE option<string> ASSERT $value = NONE OR ($this.owner_account_id != NONE);
DEFINE FIELD OVERWRITE access_space_id ON kernel_crdt_updates TYPE option<string> ASSERT $value = NONE OR ($this.owner_account_id != NONE);
DEFINE INDEX IF NOT EXISTS model_lane_crdt_update_scope_ref ON kernel_crdt_updates FIELDS owner_account_id, actor_principal_id, authenticated_session_id, access_space_id, workspace_id, update_bytes_ref UNIQUE;
DEFINE INDEX IF NOT EXISTS model_lane_crdt_update_scope_sequence ON kernel_crdt_updates FIELDS owner_account_id, actor_principal_id, authenticated_session_id, access_space_id, workspace_id, document_id, crdt_document_id, update_seq UNIQUE;

DEFINE FIELD OVERWRITE owner_account_id ON kernel_crdt_snapshots TYPE option<string> ASSERT $value = NONE OR ($this.actor_principal_id != NONE AND $this.authenticated_session_id != NONE AND $this.access_space_id != NONE);
DEFINE FIELD OVERWRITE actor_principal_id ON kernel_crdt_snapshots TYPE option<string> ASSERT $value = NONE OR ($this.owner_account_id != NONE);
DEFINE FIELD OVERWRITE authenticated_session_id ON kernel_crdt_snapshots TYPE option<string> ASSERT $value = NONE OR ($this.owner_account_id != NONE);
DEFINE FIELD OVERWRITE access_space_id ON kernel_crdt_snapshots TYPE option<string> ASSERT $value = NONE OR ($this.owner_account_id != NONE);
DEFINE INDEX IF NOT EXISTS model_lane_crdt_snapshot_scope_ref ON kernel_crdt_snapshots FIELDS owner_account_id, actor_principal_id, authenticated_session_id, access_space_id, workspace_id, snapshot_bytes_ref UNIQUE;
DEFINE INDEX IF NOT EXISTS model_lane_crdt_snapshot_scope_sequence ON kernel_crdt_snapshots FIELDS owner_account_id, actor_principal_id, authenticated_session_id, access_space_id, workspace_id, document_id, crdt_document_id, covered_update_seq;

DEFINE FIELD OVERWRITE owner_account_id ON knowledge_crdt_agent_lane_leases TYPE option<string> ASSERT $value = NONE OR ($this.actor_principal_id != NONE AND $this.authenticated_session_id != NONE AND $this.access_space_id != NONE AND $this.workspace_id != NONE AND $this.recorded_event_id != NONE AND $this.last_transition_event_id != NONE);
DEFINE FIELD OVERWRITE actor_principal_id ON knowledge_crdt_agent_lane_leases TYPE option<string> ASSERT $value = NONE OR ($this.owner_account_id != NONE AND $this.authenticated_session_id != NONE AND $this.access_space_id != NONE AND $this.workspace_id != NONE AND $this.recorded_event_id != NONE AND $this.last_transition_event_id != NONE);
DEFINE FIELD OVERWRITE authenticated_session_id ON knowledge_crdt_agent_lane_leases TYPE option<string> ASSERT $value = NONE OR ($this.owner_account_id != NONE AND $this.actor_principal_id != NONE AND $this.access_space_id != NONE AND $this.workspace_id != NONE AND $this.recorded_event_id != NONE AND $this.last_transition_event_id != NONE);
DEFINE FIELD OVERWRITE access_space_id ON knowledge_crdt_agent_lane_leases TYPE option<string> ASSERT $value = NONE OR ($this.owner_account_id != NONE AND $this.actor_principal_id != NONE AND $this.authenticated_session_id != NONE AND $this.workspace_id != NONE AND $this.recorded_event_id != NONE AND $this.last_transition_event_id != NONE);
DEFINE FIELD OVERWRITE workspace_id ON knowledge_crdt_agent_lane_leases TYPE option<string> ASSERT $value = NONE OR ($this.owner_account_id != NONE AND $this.actor_principal_id != NONE AND $this.authenticated_session_id != NONE AND $this.access_space_id != NONE AND $this.recorded_event_id != NONE AND $this.last_transition_event_id != NONE);
DEFINE FIELD IF NOT EXISTS document_id ON knowledge_crdt_agent_lane_leases TYPE option<string>;
DEFINE FIELD IF NOT EXISTS crdt_document_id ON knowledge_crdt_agent_lane_leases TYPE option<string>;
DEFINE FIELD OVERWRITE recorded_event_id ON knowledge_crdt_agent_lane_leases TYPE option<record<kernel_event_ledger>> ASSERT $value = NONE OR ($this.owner_account_id != NONE AND $this.actor_principal_id != NONE AND $this.authenticated_session_id != NONE AND $this.access_space_id != NONE AND $this.workspace_id != NONE AND $this.last_transition_event_id != NONE) REFERENCE ON DELETE REJECT;
DEFINE FIELD OVERWRITE last_transition_event_id ON knowledge_crdt_agent_lane_leases TYPE option<record<kernel_event_ledger>> ASSERT $value = NONE OR ($this.owner_account_id != NONE AND $this.actor_principal_id != NONE AND $this.authenticated_session_id != NONE AND $this.access_space_id != NONE AND $this.workspace_id != NONE AND $this.recorded_event_id != NONE) REFERENCE ON DELETE REJECT;
DEFINE INDEX IF NOT EXISTS model_lane_crdt_lease_scope_identity ON knowledge_crdt_agent_lane_leases FIELDS owner_account_id, actor_principal_id, authenticated_session_id, access_space_id, workspace_id, lease_id UNIQUE;
DEFINE INDEX IF NOT EXISTS model_lane_crdt_lease_scope_document ON knowledge_crdt_agent_lane_leases FIELDS owner_account_id, actor_principal_id, authenticated_session_id, access_space_id, workspace_id, document_id, crdt_document_id, scope_kind, scope_id, expires_at_utc;

DEFINE FIELD OVERWRITE owner_account_id ON knowledge_crdt_ai_edit_proposals TYPE option<string> ASSERT $value = NONE OR ($this.actor_principal_id != NONE AND $this.authenticated_session_id != NONE AND $this.access_space_id != NONE AND $this.last_transition_event_id != NONE);
DEFINE FIELD OVERWRITE actor_principal_id ON knowledge_crdt_ai_edit_proposals TYPE option<string> ASSERT $value = NONE OR ($this.owner_account_id != NONE);
DEFINE FIELD OVERWRITE authenticated_session_id ON knowledge_crdt_ai_edit_proposals TYPE option<string> ASSERT $value = NONE OR ($this.owner_account_id != NONE);
DEFINE FIELD OVERWRITE access_space_id ON knowledge_crdt_ai_edit_proposals TYPE option<string> ASSERT $value = NONE OR ($this.owner_account_id != NONE);
DEFINE INDEX IF NOT EXISTS model_lane_crdt_proposal_scope_identity ON knowledge_crdt_ai_edit_proposals FIELDS owner_account_id, actor_principal_id, authenticated_session_id, access_space_id, workspace_id, proposal_id UNIQUE;
DEFINE INDEX IF NOT EXISTS model_lane_crdt_proposal_scope_document ON knowledge_crdt_ai_edit_proposals FIELDS owner_account_id, actor_principal_id, authenticated_session_id, access_space_id, workspace_id, document_id, crdt_document_id, review_state, created_at_utc;
DEFINE INDEX IF NOT EXISTS model_lane_crdt_proposal_scope_applied_event ON knowledge_crdt_ai_edit_proposals FIELDS owner_account_id, actor_principal_id, authenticated_session_id, access_space_id, workspace_id, applied_event_id;

-- Coordination uses each original operation envelope; it grants no business-row authority.
DEFINE FUNCTION OVERWRITE fn::wp012_context_coordination_key($row: object) {
    RETURN crypto::sha256(type::string([$row.owner_account_id, $row.actor_principal_id,
        $row.authenticated_session_id, $row.access_space_id, $row.workspace_id,
        $row.domain_kind, $row.domain_id]));
};
DEFINE FUNCTION OVERWRITE fn::wp012_model_lane_operation_matrix($kind: string, $purpose: string, $action: string) {
    RETURN ($kind = 'workspace' AND $purpose IN ['consume', 'source_read', 'navigation_read', 'final_promotion_read', 'promotion_decision_read'] AND $action = 'read')
        OR ($kind = 'workspace' AND $purpose IN ['artifact_binding', 'handoff', 'guarded_message', 'run_create', 'lane_create', 'profile_admission_create', 'profile_admission_transition', 'profile_admission_finalization', 'workspace_claim', 'index_run_claim', 'cloud_projection_plan', 'cloud_consent_receipt', 'cloud_run', 'cloud_lane', 'cloud_consent_denial', 'diagnostic_record', 'recovery_checkpoint_record', 'lane_lease_record', 'mt_runtime_status_record'] AND $action = 'create')
        OR ($kind = 'workspace' AND $purpose = 'profile_session_write' AND $action IN ['create', 'update'])
        OR ($kind = 'workspace' AND $purpose = 'recovery_execute' AND $action = 'update')
        OR ($kind = 'workspace' AND $purpose = 'cloud_consent_revocation' AND $action = 'update')
        OR ($kind = 'workspace' AND $purpose IN ['routing_create', 'run_attachment'] AND $action = 'create')
        OR ($kind = 'workspace' AND $purpose = 'routing_transition' AND $action = 'update')
        OR ($kind = 'workspace' AND $purpose = 'routing_diagnostics_read' AND $action = 'read')
        OR ($kind = 'workspace' AND $purpose = 'final_promotion_record' AND $action = 'create')
        OR ($kind = 'rich_document' AND $purpose IN ['crdt_update', 'crdt_snapshot', 'document_claim', 'proposal_record', 'proposal_decide', 'proposal_apply'] AND $action = 'update')
        OR ($kind IN ['workspace', 'rich_document'] AND $purpose IN ['lease_renew', 'lease_release', 'lease_expiry'] AND $action = 'update');
};
DEFINE FUNCTION OVERWRITE fn::wp012_context_coordination_purpose($purpose: string, $action: string) {
    RETURN fn::wp012_model_lane_operation_matrix('workspace', $purpose, $action)
        OR fn::wp012_model_lane_operation_matrix('rich_document', $purpose, $action);
};
DEFINE FUNCTION OVERWRITE fn::wp012_model_lane_resource_domain($resource: record<protected_resources>, $workspace: string, $kind: string, $subject: string) {
    LET $resource_row = $resource.*;
    IF $resource_row.resource_kind != $kind OR $resource_row.external_resource_id != $subject
        OR $resource_row.owner_account_id != $auth.account_id OR $resource_row.access_space_id != $auth.access_space_id
        OR $resource_row.lifecycle_state != 'active' OR $resource_row.created_by_principal_id.status != 'enabled' { RETURN NONE; };
    IF $kind = 'workspace' { RETURN IF $subject = $workspace { $resource } ELSE { NONE }; };
    LET $parent = $resource_row.parent_resource_id;
    IF $kind != 'rich_document' OR $parent = NONE { RETURN NONE; };
    LET $parent_row = $parent.*;
    RETURN IF $parent_row.resource_kind = 'workspace'
        AND $parent_row.external_resource_id = $workspace AND $parent_row.owner_account_id = $auth.account_id
        AND $parent_row.access_space_id = $auth.access_space_id AND $parent_row.lifecycle_state = 'active'
        AND $parent_row.created_by_principal_id.status = 'enabled' { $parent } ELSE { NONE };
};
DEFINE FUNCTION OVERWRITE fn::wp012_model_lane_original_grant($resource: record<protected_resources>, $grant: record<resource_grants>, $capability: string, $action: string) {
    -- fn::mt109_ledger_access re-checks the live session as the last conjunct below.
    LET $grant_row = $grant.*;
    RETURN $grant_row.resource_id = $resource
        AND $grant_row.account_id = $auth.account_id AND $grant_row.principal_id = $auth.principal_id
        AND $grant_row.access_space_id = $auth.access_space_id AND $grant_row.status = 'active'
        AND $grant_row.revoked_at = NONE AND ($grant_row.expires_at = NONE OR $grant_row.expires_at > time::now())
        AND $grant_row.delegation_chain = $auth.delegation_chain AND $grant_row.actions CONTAINS $action
        AND $grant_row.capability_ids CONTAINS $capability AND $resource.policy_version <= $grant_row.policy_version
        AND $grant_row.policy_version <= $auth.policy_version
        AND fn::mt109_ledger_access($resource, $auth.id, $capability, $action);
};
DEFINE FUNCTION OVERWRITE fn::wp012_context_coordination_domain($row: object) {
    IF !fn::mt109_live_session() OR $row.owner_account_id != record::id($auth.account_id)
        OR $row.actor_principal_id != record::id($auth.principal_id)
        OR $row.authenticated_session_id != record::id($auth.id)
        OR $row.access_space_id != record::id($auth.access_space_id)
        OR $row.authority_session_id != $auth.id
        OR $row.domain_key != fn::wp012_context_coordination_key($row) { RETURN false; };
    LET $resource = $row.canonical_workspace.*;
    IF $resource.resource_kind != 'workspace' OR $resource.external_resource_id != $row.workspace_id
        OR $resource.owner_account_id != $auth.account_id OR $resource.access_space_id != $auth.access_space_id
        OR $resource.lifecycle_state != 'active' OR $resource.created_by_principal_id.status != 'enabled' { RETURN false; };
    IF $row.domain_kind = 'workspace' {
        RETURN $row.domain_id = $row.workspace_id AND $row.canonical_run = NONE AND $row.canonical_lane = NONE;
    };
    LET $run = $row.canonical_run.*;
    IF $run = NONE OR $run.record_kind != 'run' OR $run.aggregate_id != $row.run_id
        OR $run.owner_account_id != $row.owner_account_id OR $run.actor_principal_id != $row.actor_principal_id
        OR $run.authenticated_session_id != $row.authenticated_session_id OR $run.access_space_id != $row.access_space_id
        OR $run.workspace_id != $row.workspace_id OR $run.event_id != record::id($run.event_ledger_event_id) { RETURN false; };
    LET $run_event = $run.event_ledger_event_id.*;
    IF $run.event_seq != $run_event.event_sequence
        OR $run_event.owner_account_id != $row.owner_account_id
        OR $run_event.actor_principal_id != $row.actor_principal_id
        OR $run_event.authenticated_session_id != $row.authenticated_session_id
        OR $run_event.access_space_id != $row.access_space_id
        OR $run_event.workspace_id != $row.workspace_id { RETURN false; };
    IF $row.domain_kind = 'run' { RETURN $row.domain_id = $row.run_id AND $row.canonical_lane = NONE; };
    IF $row.domain_kind != 'lane' { RETURN false; };
    LET $lane = $row.canonical_lane.*;
    IF !($lane != NONE AND $lane.record_kind = 'lane'
        AND $lane.aggregate_id = $row.domain_id AND $lane.run_id = $row.run_id
        AND $lane.owner_account_id = $row.owner_account_id AND $lane.actor_principal_id = $row.actor_principal_id
        AND $lane.authenticated_session_id = $row.authenticated_session_id AND $lane.access_space_id = $row.access_space_id
        AND $lane.workspace_id = $row.workspace_id AND $lane.event_id = record::id($lane.event_ledger_event_id)) { RETURN false; };
    LET $lane_event = $lane.event_ledger_event_id.*;
    RETURN $lane.event_seq = $lane_event.event_sequence
        AND $lane_event.owner_account_id = $row.owner_account_id
        AND $lane_event.actor_principal_id = $row.actor_principal_id
        AND $lane_event.authenticated_session_id = $row.authenticated_session_id
        AND $lane_event.access_space_id = $row.access_space_id
        AND $lane_event.workspace_id = $row.workspace_id;
};
DEFINE FUNCTION OVERWRITE fn::wp012_context_coordination_envelope($row: object, $resource: record<protected_resources>, $grant: record<resource_grants>, $capability: string, $action: string, $purpose: string, $kind: string, $subject: string) {
    RETURN fn::wp012_context_coordination_domain($row)
        AND fn::wp012_model_lane_operation_matrix($kind, $purpose, $action)
        AND ($purpose != 'recovery_execute' OR $capability = 'model_lane.recovery.execute')
        AND fn::wp012_model_lane_resource_domain($resource, $row.workspace_id, $kind, $subject) = $row.canonical_workspace
        AND fn::wp012_model_lane_original_grant($resource, $grant, $capability, $action)
        AND ($kind != 'workspace' OR fn::mt109_has_workspace_access($row.workspace_id, $action, $capability));
};
DEFINE FUNCTION OVERWRITE fn::wp012_context_coordination_candidate($row: object, $resource: record<protected_resources>, $grant: record<resource_grants>, $capability: string, $action: string, $purpose: string, $kind: string, $subject: string, $fences: any, $operation: any, $transition_proof: any) {
    IF $purpose = 'lane_create' {
        IF $kind != 'workspace' OR $action != 'create' OR $capability != 'fs.write'
            OR $subject != $row.workspace_id OR $row.domain_kind NOT IN ['run', 'lane', 'workspace']
            OR !fn::wp012_context_coordination_envelope($row, $resource, $grant, $capability, $action, $purpose, $kind, $subject) { RETURN false; };
        IF $row.domain_kind != 'workspace' { RETURN true; };
        -- A held workspace rotates its token before and after publication and releases in reverse order.
        IF $row.holder_operation_id = $operation AND $row.authority_purpose = $purpose
            AND $row.authority_grant_id = $grant AND $row.authority_capability_id = $capability
            AND $row.authority_resource_id = $resource AND $row.authority_action = $action
            AND $row.authority_subject_kind = $kind AND $row.authority_subject_id = $subject
            AND type::is_string($transition_proof)
            AND (crypto::sha256($transition_proof) = $row.token_hash OR $transition_proof = $row.token_proof) { RETURN true; };
        IF !type::is_array($fences) OR array::len($fences) != 2 { RETURN false; };
        LET $held = (SELECT * FROM ONLY type::record('model_lane_context_coordination', $fences[1].domain_key));
        IF $held = NONE OR $held.domain_kind != 'lane' OR $held.canonical_lane = NONE
            OR $held.canonical_lane.event_stream_version != 1 { RETURN false; };
        LET $head = encoding::json::decode($held.canonical_lane.record_json);
        RETURN $head.runtime_binding = 'cloud' AND $head.status = 'ready'
            AND type::is_int($head.restart_generation) AND $head.restart_generation >= 0
            AND $head.lane_id = $held.domain_id AND $head.run_id = $held.run_id
            AND fn::wp012_context_coordination_fence($row, 'run', $held.run_id, record::id($resource), record::id($grant),
                record::id($auth.id), $subject, $capability, $action, $purpose, $kind, $subject, $fences)
            AND fn::wp012_context_coordination_fence($row, 'lane', $held.domain_id, record::id($resource), record::id($grant),
                record::id($auth.id), $subject, $capability, $action, $purpose, $kind, $subject, $fences);
    };
    IF $purpose IN ['lane_lease_record', 'mt_runtime_status_record']
        AND ($capability != 'fs.write' OR $kind != 'workspace' OR $subject != $row.workspace_id
            OR ($row.domain_kind != 'run' AND !($purpose = 'lane_lease_record' AND $row.domain_kind = 'lane'))) { RETURN false; };
    RETURN fn::wp012_context_coordination_envelope($row, $resource, $grant, $capability, $action, $purpose, $kind, $subject);
};
DEFINE FUNCTION OVERWRITE fn::wp012_context_coordination_holder($row: object) {
    RETURN fn::wp012_context_coordination_envelope($row, $row.authority_resource_id, $row.authority_grant_id,
        $row.authority_capability_id, $row.authority_action, $row.authority_purpose,
        $row.authority_subject_kind, $row.authority_subject_id);
};
DEFINE FUNCTION OVERWRITE fn::wp012_context_coordination_candidate_is_holder($row: object, $grant: record<resource_grants>, $capability: string, $action: string, $purpose: string, $kind: string, $subject: string) {
    RETURN $grant = $row.authority_grant_id AND $grant.resource_id = $row.authority_resource_id
        AND $row.authority_subject_kind = $kind AND $row.authority_subject_id = $subject
        AND $capability = $row.authority_capability_id
        AND $action = $row.authority_action AND $purpose = $row.authority_purpose
        AND fn::wp012_context_coordination_holder($row);
};
DEFINE TABLE OVERWRITE model_lane_context_coordination SCHEMAFULL
    PERMISSIONS FOR select WHERE fn::wp012_context_coordination_candidate($this, type::record('protected_resources', $resource_id), type::record('resource_grants', $grant_id), $capability_id, $coordination_action, $coordination_purpose, $subject_kind, $subject_id, $wp012_fences, $operation_id, $token_proof)
    FOR create WHERE fn::wp012_context_coordination_candidate($this, type::record('protected_resources', $resource_id), type::record('resource_grants', $grant_id), $capability_id, $coordination_action, $coordination_purpose, $subject_kind, $subject_id, $wp012_fences, NONE, NONE) AND fn::wp012_context_coordination_candidate_is_holder($this, type::record('resource_grants', $grant_id), $capability_id, $coordination_action, $coordination_purpose, $subject_kind, $subject_id) AND state = 'held'
        AND generation = 1 AND revision = 1 AND admitted_at <= time::now()
        AND deadline > admitted_at AND deadline <= admitted_at + 5m AND released_at = NONE
        AND token_proof = NONE AND validated_admission_at = NONE
    FOR update WHERE fn::wp012_context_coordination_candidate($this, type::record('protected_resources', $resource_id), type::record('resource_grants', $grant_id), $capability_id, $coordination_action, $coordination_purpose, $subject_kind, $subject_id, $wp012_fences, $operation_id, $token_proof)
    FOR delete NONE;
DEFINE FIELD OVERWRITE domain_key ON model_lane_context_coordination TYPE string ASSERT $value = record::id($this.id);
DEFINE FIELD OVERWRITE domain_kind ON model_lane_context_coordination TYPE 'run' | 'lane' | 'workspace';
DEFINE FIELD OVERWRITE domain_id ON model_lane_context_coordination TYPE string ASSERT string::trim($value) != '';
DEFINE FIELD OVERWRITE run_id ON model_lane_context_coordination TYPE option<string>;
DEFINE FIELD OVERWRITE canonical_run ON model_lane_context_coordination TYPE option<record<model_lane_authority>>;
DEFINE FIELD OVERWRITE canonical_lane ON model_lane_context_coordination TYPE option<record<model_lane_authority>>;
DEFINE FIELD OVERWRITE owner_account_id ON model_lane_context_coordination TYPE string;
DEFINE FIELD OVERWRITE actor_principal_id ON model_lane_context_coordination TYPE string;
DEFINE FIELD OVERWRITE authenticated_session_id ON model_lane_context_coordination TYPE string;
DEFINE FIELD OVERWRITE access_space_id ON model_lane_context_coordination TYPE string;
DEFINE FIELD OVERWRITE workspace_id ON model_lane_context_coordination TYPE string;
DEFINE FIELD OVERWRITE canonical_workspace ON model_lane_context_coordination TYPE record<protected_resources>;
DEFINE FIELD OVERWRITE authority_subject_kind ON model_lane_context_coordination TYPE 'workspace' | 'rich_document';
DEFINE FIELD OVERWRITE authority_subject_id ON model_lane_context_coordination TYPE string ASSERT string::trim($value) != '';
DEFINE FIELD OVERWRITE authority_resource_id ON model_lane_context_coordination TYPE record<protected_resources>;
DEFINE FIELD OVERWRITE authority_grant_id ON model_lane_context_coordination TYPE record<resource_grants>;
DEFINE FIELD OVERWRITE authority_session_id ON model_lane_context_coordination TYPE record<authenticated_sessions>;
DEFINE FIELD OVERWRITE authority_capability_id ON model_lane_context_coordination TYPE string;
DEFINE FIELD OVERWRITE authority_action ON model_lane_context_coordination TYPE 'read' | 'create' | 'update';
DEFINE FIELD OVERWRITE authority_purpose ON model_lane_context_coordination TYPE 'consume' | 'recovery_execute' | 'artifact_binding' | 'handoff' | 'guarded_message' | 'lane_create' | 'routing_create' | 'routing_transition' | 'run_attachment' | 'document_claim' | 'workspace_claim' | 'index_run_claim' | 'lease_renew' | 'lease_release' | 'lease_expiry' | 'crdt_update' | 'crdt_snapshot' | 'proposal_record' | 'proposal_decide' | 'proposal_apply' | 'cloud_projection_plan' | 'cloud_consent_receipt' | 'cloud_run' | 'cloud_lane' | 'cloud_consent_denial' | 'cloud_consent_revocation' | 'recovery_checkpoint_record' | 'lane_lease_record' | 'mt_runtime_status_record';
DEFINE FIELD OVERWRITE state ON model_lane_context_coordination TYPE 'held' | 'released';
DEFINE FIELD OVERWRITE holder_operation_id ON model_lane_context_coordination TYPE uuid;
DEFINE FIELD OVERWRITE generation ON model_lane_context_coordination TYPE int ASSERT $value > 0;
DEFINE FIELD OVERWRITE revision ON model_lane_context_coordination TYPE int ASSERT $value > 0;
DEFINE FIELD OVERWRITE token_hash ON model_lane_context_coordination TYPE string ASSERT string::len($value) = 64 PERMISSIONS FOR select NONE;
DEFINE FIELD OVERWRITE token_proof ON model_lane_context_coordination TYPE option<string> PERMISSIONS FOR select NONE;
DEFINE FIELD OVERWRITE admitted_at ON model_lane_context_coordination TYPE datetime
    VALUE IF $before = NONE OR $value != $before { time::now() } ELSE { $before };
DEFINE FIELD OVERWRITE validated_admission_at ON model_lane_context_coordination TYPE option<datetime>
    VALUE IF $value = NONE AND ($before = NONE OR $this.admitted_at > $before) { NONE }
        ELSE IF $before = NONE { time::now() }
        ELSE { $before };
DEFINE FIELD OVERWRITE deadline ON model_lane_context_coordination TYPE datetime;
DEFINE FIELD OVERWRITE released_at ON model_lane_context_coordination TYPE option<datetime>
    VALUE IF $this.state = 'released' { time::now() } ELSE { NONE };
DEFINE INDEX OVERWRITE model_lane_context_coordination_domain ON model_lane_context_coordination
    FIELDS owner_account_id, actor_principal_id, authenticated_session_id, access_space_id, workspace_id, domain_kind, domain_id UNIQUE;
DEFINE EVENT OVERWRITE wp012_context_coordination_transition ON model_lane_context_coordination
WHEN $event = 'UPDATE'
THEN {
    IF !fn::wp012_context_coordination_domain($before) OR !fn::wp012_context_coordination_candidate($after, type::record('protected_resources', $resource_id), type::record('resource_grants', $grant_id), $capability_id, $coordination_action, $coordination_purpose, $subject_kind, $subject_id, $wp012_fences, IF $before.generation = $after.generation { $operation_id } ELSE { NONE }, $token_proof) OR !fn::wp012_context_coordination_candidate_is_holder($after, type::record('resource_grants', $grant_id), $capability_id, $coordination_action, $coordination_purpose, $subject_kind, $subject_id)
        OR $before.id != $after.id OR $before.domain_key != $after.domain_key
        OR $before.domain_kind != $after.domain_kind OR $before.domain_id != $after.domain_id
        OR $before.run_id != $after.run_id OR $before.canonical_run != $after.canonical_run
        OR $before.canonical_lane != $after.canonical_lane OR $before.owner_account_id != $after.owner_account_id
        OR $before.actor_principal_id != $after.actor_principal_id OR $before.authenticated_session_id != $after.authenticated_session_id
        OR $before.access_space_id != $after.access_space_id OR $before.workspace_id != $after.workspace_id
        OR $before.canonical_workspace != $after.canonical_workspace
        OR $before.authority_session_id != $after.authority_session_id OR $after.revision != $before.revision + 1
        OR $after.token_hash = $before.token_hash { THROW 'HSK-403-CONTEXT-COORDINATION'; };
    IF $before.generation = $after.generation AND $before.validated_admission_at != $after.validated_admission_at {
        IF $before.state != 'held' OR $after.state != 'held' OR $before.deadline <= time::now()
            OR $before.validated_admission_at != NONE OR $after.validated_admission_at = NONE
            OR $before.domain_kind != 'workspace' OR $before.authority_purpose != 'guarded_message'
            OR $before.generation != $after.generation { THROW 'HSK-403-CONTEXT-ADMISSION'; };
        LET $covering = SELECT * FROM knowledge_crdt_agent_lane_leases WHERE owner_account_id = $before.owner_account_id
            AND actor_principal_id = $before.actor_principal_id AND authenticated_session_id = $before.authenticated_session_id
            AND access_space_id = $before.access_space_id AND workspace_id = $before.workspace_id
            AND claimed_at_utc <= $after.validated_admission_at AND expires_at_utc > $after.validated_admission_at
            AND released_at_utc = NONE AND expired_at_utc = NONE
            AND ((scope_kind = 'workspace' AND scope_id = $before.workspace_id)
                OR (scope_kind = 'document' AND document_id = $admission_document_id
                    AND crdt_document_id = $admission_crdt_document_id AND scope_id = $admission_crdt_document_id));
        IF array::len($covering) != 1 OR !fn::wp012_model_lane_crdt_lease_identity($covering[0]) {
            THROW 'HSK-403-CONTEXT-ADMISSION';
        };
    };
    IF $before.state = 'held' AND $before.deadline > time::now() {
        IF !fn::wp012_context_coordination_holder($before)
            OR $before.authority_resource_id != $after.authority_resource_id
            OR $before.authority_subject_kind != $after.authority_subject_kind
            OR $before.authority_subject_id != $after.authority_subject_id
            OR $before.authority_grant_id != $after.authority_grant_id
            OR $before.authority_capability_id != $after.authority_capability_id
            OR $before.authority_action != $after.authority_action OR $before.authority_purpose != $after.authority_purpose
            OR $after.holder_operation_id != $before.holder_operation_id OR $after.generation != $before.generation
            OR $after.admitted_at != $before.admitted_at OR $after.token_proof = NONE
            OR crypto::sha256($after.token_proof) != $before.token_hash
            OR !($after.state IN ['held', 'released'])
            OR ($after.state = 'held' AND ($after.deadline <= time::now() OR $after.deadline > time::now() + 5m OR $after.released_at != NONE))
            OR ($after.state = 'released' AND ($after.deadline != $before.deadline OR $after.released_at = NONE OR $after.released_at > time::now())) {
            THROW 'HSK-403-CONTEXT-COORDINATION';
        };
    } ELSE {
        IF $after.state != 'held' OR $after.generation != $before.generation + 1
            OR $after.holder_operation_id = $before.holder_operation_id OR $after.token_proof != NONE
            OR $after.validated_admission_at != NONE
            OR $after.admitted_at > time::now() OR $after.deadline <= time::now()
            OR $after.deadline > time::now() + 5m OR $after.released_at != NONE {
            THROW 'HSK-403-CONTEXT-COORDINATION';
        };
    };
};

-- Proofs authorize only the held coordination domain, never the business mutation.
DEFINE FUNCTION OVERWRITE fn::wp012_context_coordination_fence($row: object, $kind: string, $identity: string, $wp012_original_resource: any, $wp012_original_grant: any, $wp012_original_session: any, $wp012_original_workspace: any, $wp012_original_capability: any, $wp012_original_action: any, $wp012_original_purpose: any, $wp012_original_subject_kind: any, $wp012_original_subject_id: any, $wp012_fences: any) {
    IF !fn::wp012_model_lane_original_operation($row, $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id) OR !type::is_array($wp012_fences) { RETURN false; };
    LET $domain = {
        owner_account_id: $row.owner_account_id, actor_principal_id: $row.actor_principal_id,
        authenticated_session_id: $row.authenticated_session_id, access_space_id: $row.access_space_id,
        workspace_id: $row.workspace_id, domain_kind: $kind, domain_id: $identity
    };
    LET $key = fn::wp012_context_coordination_key($domain);
    LET $proofs = array::filter($wp012_fences, |$proof| $proof.domain_key = $key);
    IF array::len($proofs) != 1 { RETURN false; };
    LET $proof = $proofs[0];
    LET $gate = (SELECT * FROM ONLY type::record('model_lane_context_coordination', $key));
    RETURN fn::wp012_context_coordination_domain($gate)
        AND $gate.state = 'held' AND $gate.deadline > time::now()
        AND $gate.holder_operation_id = $proof.operation_id
        AND $gate.generation = $proof.generation AND $gate.revision = $proof.revision
        AND type::is_string($proof.token) AND crypto::sha256($proof.token) = $gate.token_hash
        AND $gate.authority_resource_id = type::record('protected_resources', $wp012_original_resource)
        AND $gate.authority_grant_id = type::record('resource_grants', $wp012_original_grant)
        AND $gate.authority_session_id = $auth.id
        AND $gate.authority_action = $wp012_original_action
        AND $gate.authority_capability_id = $wp012_original_capability
        AND $gate.authority_purpose = $wp012_original_purpose
        AND fn::wp012_context_coordination_holder($gate);
};

DEFINE FUNCTION OVERWRITE fn::wp012_model_lane_run_create_access($row: object, $operation: object) {
    IF !fn::mt109_live_session()
        OR $operation.purpose != 'run_create' OR $operation.action != 'create' OR $operation.capability != 'fs.write'
        OR $operation.subject_kind != 'workspace' OR $operation.subject_id != $row.workspace_id
        OR $operation.workspace_id != $row.workspace_id OR $operation.session_id != record::id($auth.id)
        OR $row.owner_account_id != record::id($auth.account_id)
        OR $row.actor_principal_id != record::id($auth.principal_id)
        OR $row.authenticated_session_id != record::id($auth.id)
        OR $row.access_space_id != record::id($auth.access_space_id)
        OR !type::is_string($operation.resource_id) OR !type::is_string($operation.grant_id) { RETURN false; };
    LET $resource = type::record('protected_resources', $operation.resource_id);
    LET $grant = type::record('resource_grants', $operation.grant_id);
    RETURN fn::wp012_model_lane_resource_domain($resource, $row.workspace_id, 'workspace', $operation.subject_id) != NONE
        AND fn::wp012_model_lane_original_grant($resource, $grant, $operation.capability, $operation.action)
        AND fn::mt109_has_workspace_access($row.workspace_id, $operation.action, $operation.capability);
};

DEFINE FUNCTION OVERWRITE fn::wp012_model_lane_run_create_receipt($row: object, $write: bool, $operation: object) {
    IF !fn::wp012_model_lane_run_create_access($row, $operation)
        OR $row.source_component != 'model_lane' OR $row.event_type != 'MODEL_LANE_AUTHORITY_RECORDED'
        OR $row.aggregate_type != 'run' OR $row.payload.record_kind != 'run'
        OR $row.kernel_task_run_id != $row.payload.run_id OR $row.payload.event_stream_version != 1
        OR $row.event_version != 'kernel_event_v1' OR $row.event_id != record::id($row.id)
        OR $row.idempotency_key != $row.event_id OR $row.actor_kind != 'principal'
        OR $row.actor_id != $row.actor_principal_id OR $row.authority_session_id != $auth.id
        OR array::len($row.wsids) != 1 OR $row.wsids[0] != $row.workspace_id
        OR crypto::sha256($row.payload.event_payload_json) != $row.payload_hash { RETURN false; };
    IF $write AND (string::starts_with($row.event_id, 'evt-palmistry-adopt-')
        OR $row.authority_resource_id != type::record('protected_resources', $operation.resource_id)
        OR $row.authority_grant_id != type::record('resource_grants', $operation.grant_id)
        OR $row.authority_action != $operation.action OR $row.authority_capability_id != $operation.capability) { RETURN false; };
    LET $payload = encoding::json::decode($row.payload.event_payload_json);
    LET $record = $payload.record;
    RETURN $payload.schema_id = 'hsk.model_lane_run@1' AND $payload.dexterity_kernel = 'Dexterity'
        AND $payload.owner_account_id = $row.owner_account_id AND $payload.actor_principal_id = $row.actor_principal_id
        AND $payload.authenticated_session_id = $row.authenticated_session_id
        AND $payload.access_space_id = $row.access_space_id AND $payload.workspace_id = $row.workspace_id
        AND $record.run_id = $row.aggregate_id AND $record.run_id = $row.kernel_task_run_id
        AND type::is_string($record.event_ledger_stream_id) AND string::trim($record.event_ledger_stream_id) != ''
        AND $record.event_ledger_stream_id = $row.session_run_id;
};

DEFINE FUNCTION OVERWRITE fn::wp012_model_lane_run_create_projection($row: object, $write: bool, $operation: object, $wp012_original_resource: any, $wp012_original_grant: any, $wp012_original_session: any, $wp012_original_workspace: any, $wp012_original_capability: any, $wp012_original_action: any, $wp012_original_purpose: any, $wp012_original_subject_kind: any, $wp012_original_subject_id: any, $wp012_fences: any, $wp012_routing_original: any, $wp012_routing_prior: any, $wp012_routing_ack: any, $wp012_promotion_original: any, $navigation_selection: any, $run_attachment: any, $execution: any, $attempt: any, $outbox: any, $extra_events: any, $expected_claim: any, $has_expected_claim: any, $expected_revision: any, $run_id: any) {
    IF $row.record_kind != 'run' OR !fn::wp012_model_lane_run_create_access($row, $operation) { RETURN false; };
    IF $row.event_ledger_event_id.event_type = 'MODEL_LANE_AUTHORITY_REPLACED' {
        RETURN !$write AND fn::wp012_run_attachment_identity($row, $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id, $wp012_fences, $wp012_routing_original, $wp012_routing_prior, $wp012_routing_ack, $wp012_promotion_original, $navigation_selection, $run_attachment, $execution, $attempt, $outbox, $extra_events, $expected_claim, $has_expected_claim, $expected_revision, $run_id);
    };
    IF !type::is_string($row.aggregate_id) OR string::trim($row.aggregate_id) = ''
        OR $row.run_id != $row.aggregate_id
        OR !type::is_string($row.idempotency_key) OR string::trim($row.idempotency_key) = ''
        OR $row.event_ledger_event_id = NONE { RETURN false; };
    LET $key = crypto::sha256(array::join(['handshake.model-lane.authority.v1', 'run', $row.aggregate_id,
        $row.owner_account_id, $row.actor_principal_id, $row.authenticated_session_id,
        $row.access_space_id, $row.workspace_id], '\u0000'));
    IF record::id($row.id) != $key { RETURN false; };
    LET $ledger = (SELECT * FROM ONLY $row.event_ledger_event_id);
    IF $ledger = NONE OR !fn::wp012_model_lane_run_create_receipt($ledger, $write, $operation)
        OR $ledger.id != $row.event_ledger_event_id OR $ledger.event_id != $row.event_id
        OR $ledger.event_sequence != $row.event_seq OR $row.event_seq != $row.transaction_seq
        OR $row.event_stream_version != 1 OR $ledger.aggregate_id != $row.aggregate_id
        OR $ledger.kernel_task_run_id != $row.run_id { RETURN false; };
    LET $payload = encoding::json::decode($ledger.payload.event_payload_json);
    RETURN $payload.record = encoding::json::decode($row.record_json);
};

DEFINE FUNCTION OVERWRITE fn::wp012_model_lane_lane_create_access($row: object, $operation: object) {
    IF !fn::mt109_live_session()
        OR $operation.purpose != 'lane_create' OR $operation.action != 'create'
        OR !type::is_string($operation.capability) OR string::trim($operation.capability) = ''
        OR ($operation.subject_kind != NONE AND $operation.subject_kind != 'workspace')
        OR ($operation.subject_id != NONE AND $operation.subject_id != $row.workspace_id)
        OR $operation.workspace_id != $row.workspace_id OR $operation.session_id != record::id($auth.id)
        OR $row.owner_account_id != record::id($auth.account_id)
        OR $row.actor_principal_id != record::id($auth.principal_id)
        OR $row.authenticated_session_id != record::id($auth.id)
        OR $row.access_space_id != record::id($auth.access_space_id)
        OR !type::is_string($operation.resource_id) OR !type::is_string($operation.grant_id) { RETURN false; };
    LET $resource = type::record('protected_resources', $operation.resource_id);
    LET $grant = type::record('resource_grants', $operation.grant_id);
    RETURN fn::wp012_model_lane_resource_domain($resource, $row.workspace_id, 'workspace', $row.workspace_id) != NONE
        AND fn::wp012_model_lane_original_grant($resource, $grant, $operation.capability, $operation.action)
        AND fn::mt109_has_workspace_access($row.workspace_id, $operation.action, $operation.capability);
};

DEFINE FUNCTION OVERWRITE fn::wp012_model_lane_lane_create_receipt($row: object, $write: bool, $operation: object) {
    IF $row.event_type = 'MODEL_LANE_AUTHORITY_REPLACED' {
        -- A document claim, the change of a lease and a proposal carry the document, not the workspace. Only for them the receipt is bound
        -- through the workspace that holds its own resource; the document itself is checked by the operation below.
        LET $of_document = $operation.subject_kind = 'rich_document' AND $operation.purpose IN ['document_claim', 'lease_renew', 'lease_release', 'lease_expiry', 'proposal_record'];
        -- An end that the clean-up wrote names no right. The right of the launch that it ends decides who may read it.
        LET $closed = IF $row.authority_session_id = NONE { fn::wp012_model_lane_cleanup_end($row) } ELSE { NONE };
        IF $row.authority_session_id = NONE AND ($write OR $closed = NONE) { RETURN false; };
        LET $bound = IF $closed = NONE { $row } ELSE { $closed };
        IF (!$of_document AND ($operation.subject_kind != 'workspace' OR $operation.subject_id != $row.workspace_id))
            OR $operation.workspace_id != $row.workspace_id OR $operation.session_id != record::id($auth.id)
            OR $row.source_component != 'model_lane' OR $row.aggregate_type != 'lane' OR $row.payload.record_kind != 'lane'
            OR $row.payload.run_id != $row.kernel_task_run_id OR $row.payload.event_stream_version < 2
            OR $row.event_version != 'kernel_event_v1' OR $row.event_id != record::id($row.id)
            OR !string::starts_with($row.event_id, 'evt-model-lane-') OR $row.idempotency_key != $row.event_id
            OR $row.actor_kind != 'principal' OR $row.actor_id != $row.actor_principal_id
            OR $bound.authority_session_id != $auth.id OR $row.wsids != [$row.workspace_id]
            OR $bound.authority_action != 'create' OR $bound.authority_capability_id != 'fs.write'
            OR (!$of_document AND $bound.authority_resource_id != type::record('protected_resources', $operation.resource_id))
            OR ($of_document AND ($bound.authority_resource_id = NONE
                OR fn::wp012_model_lane_resource_domain($bound.authority_resource_id, $row.workspace_id, 'workspace', $row.workspace_id) = NONE))
            OR crypto::sha256($row.payload.event_payload_json) != $row.payload_hash
            OR !type::is_string($row.causation_id) OR $row.causation_id = $row.event_id { RETURN false; };
        IF $operation.purpose = 'lane_create' {
            IF $operation.capability != 'fs.write' OR !fn::wp012_model_lane_lane_create_access($row, $operation)
                OR $bound.authority_grant_id != type::record('resource_grants', $operation.grant_id) { RETURN false; };
        } ELSE IF $operation.purpose = 'cloud_consent_revocation' {
            IF $write OR $operation.action != 'update' OR $operation.capability != 'fs.write'
                OR $operation.completed_target != $row.aggregate_id OR $row.payload.event_stream_version != 2
                OR !fn::wp012_model_lane_original_operation($row, $operation.resource_id, $operation.grant_id, $operation.session_id,
                    $operation.workspace_id, $operation.capability, $operation.action, $operation.purpose,
                    $operation.subject_kind, $operation.subject_id) { RETURN false; };
        } ELSE IF $write
            -- The one list of the operations that read an ended or restarted lane. No other function repeats it.
            -- Reading is not writing: whether the lane may write is asked at the write, by fn::wp012_model_lane_lane_runs.
            OR !(($operation.purpose IN ['source_read', 'consume', 'final_promotion_read'] AND $operation.action = 'read' AND $operation.capability = 'fs.read')
                OR ($operation.purpose = 'routing_diagnostics_read' AND $operation.action = 'read' AND $operation.capability = 'diagnostics.read')
                OR ($operation.purpose = 'navigation_read' AND $operation.action = 'read' AND $operation.capability = 'model_lane.navigation.read')
                OR ($operation.purpose = 'routing_transition' AND $operation.action = 'update' AND $operation.capability = 'fs.write')
                -- Only to end the model session of the lane: engine_profile_session_origin_guard refuses every other change.
                OR ($operation.purpose = 'profile_session_write' AND $operation.action IN ['create', 'update'] AND $operation.capability = 'fs.write')
                OR ((($operation.purpose IN ['handoff', 'recovery_checkpoint_record', 'lane_lease_record'] AND $operation.action = 'create' AND $operation.capability = 'fs.write')
                        OR ($operation.purpose = 'recovery_execute' AND $operation.action = 'update' AND $operation.capability = 'model_lane.recovery.execute'))
                    AND fn::wp012_context_coordination_fence($row, 'run', $row.kernel_task_run_id, $operation.resource_id, $operation.grant_id, $operation.session_id, $operation.workspace_id, $operation.capability, $operation.action, $operation.purpose, $operation.subject_kind, $operation.subject_id, $operation.fences))
                OR ($operation.purpose = 'guarded_message' AND $operation.action = 'create' AND $operation.capability = 'fs.write')
                OR ((($operation.purpose IN ['workspace_claim', 'index_run_claim'] AND $operation.action = 'create')
                        OR ($operation.purpose IN ['document_claim', 'lease_renew', 'lease_release', 'lease_expiry', 'proposal_record'] AND $operation.action = 'update'))
                    AND $operation.capability = 'fs.write'
                    AND fn::wp012_context_coordination_fence($row, 'workspace', $row.workspace_id, $operation.resource_id, $operation.grant_id, $operation.session_id, $operation.workspace_id, $operation.capability, $operation.action, $operation.purpose, $operation.subject_kind, $operation.subject_id, $operation.fences)))
            OR !fn::wp012_model_lane_original_operation($row, $operation.resource_id, $operation.grant_id, $operation.session_id, $operation.workspace_id, $operation.capability, $operation.action, $operation.purpose, $operation.subject_kind, $operation.subject_id) { RETURN false; };
        LET $prior = type::record('kernel_event_ledger', $row.causation_id);
        LET $held = IF $prior.authority_session_id = NONE { fn::wp012_model_lane_cleanup_end((SELECT * FROM ONLY $prior)) } ELSE { $prior };
        IF $held = NONE OR $prior.event_id != $row.causation_id OR $prior.source_component != 'model_lane' OR $prior.aggregate_type != 'lane'
            OR $prior.event_type NOT IN ['MODEL_LANE_AUTHORITY_RECORDED', 'MODEL_LANE_AUTHORITY_REPLACED']
            OR $prior.event_version != 'kernel_event_v1' OR $prior.idempotency_key != $prior.event_id
            OR $prior.event_sequence >= $row.event_sequence OR $prior.payload.event_stream_version + 1 != $row.payload.event_stream_version
            OR $prior.actor_kind != $row.actor_kind OR $prior.actor_id != $row.actor_id
            OR $held.authority_resource_id != $bound.authority_resource_id OR $held.authority_grant_id != $bound.authority_grant_id
            OR $held.authority_action != 'create' OR $held.authority_capability_id != 'fs.write'
            OR $held.authority_session_id != $auth.id OR $prior.aggregate_id != $row.aggregate_id
            OR $prior.owner_account_id != $row.owner_account_id OR $prior.actor_principal_id != $row.actor_principal_id
            OR $prior.access_space_id != $row.access_space_id OR $prior.authenticated_session_id != $row.authenticated_session_id
            OR $prior.workspace_id != $row.workspace_id OR $prior.wsids != $row.wsids
            OR $prior.kernel_task_run_id != $row.kernel_task_run_id OR $prior.session_run_id != $row.session_run_id
            OR crypto::sha256($prior.payload.event_payload_json) != $prior.payload_hash { RETURN false; };
        LET $old = encoding::json::decode($prior.payload.event_payload_json);
        LET $payload = encoding::json::decode($row.payload.event_payload_json);
        LET $previous = $old.record;
        LET $next = $payload.record;
        LET $lane = $row.aggregate_id;
        -- The model id of a local or official CLI lane without an engine profile names one load, so its restart has a new one.
        LET $load = $payload.schema_id = 'hsk.model_lane@1' AND ($previous.engine_profile = NONE OR $previous.engine_profile = NULL)
            AND (($previous.kind = 'local_model' AND $previous.runtime_binding = 'local'
                    AND $previous.launch_authority = 'model_runtime' AND $previous.provider_kind = 'local_runtime')
                OR ($previous.kind = 'cli_model' AND $previous.runtime_binding = 'cli_bridge'
                    AND $previous.launch_authority = 'cli_bridge' AND $previous.provider_kind = 'official_cli'));
        IF $previous.lane_id != $lane OR $previous.run_id != $row.kernel_task_run_id
            OR $previous.event_ledger_stream_id != $row.session_run_id
            OR ($operation.purpose = 'cloud_consent_revocation' AND $previous.runtime_binding != 'cloud')
            OR (!$load AND $next.model_id != $previous.model_id) OR $next.model_stable_anchor != $previous.model_stable_anchor
            OR $next.lane_id != $lane OR $next.run_id != $previous.run_id
            OR $next.event_ledger_stream_id != $previous.event_ledger_stream_id { RETURN false; };
        LET $common = { dexterity_kernel: 'Dexterity', owner_account_id: $row.owner_account_id,
            actor_principal_id: $row.actor_principal_id, authenticated_session_id: $row.authenticated_session_id,
            access_space_id: $row.access_space_id, workspace_id: $row.workspace_id, record: $next };
        LET $cloud = $previous.runtime_binding = 'cloud';
        IF $cloud {
            IF $prior.event_type != 'MODEL_LANE_AUTHORITY_RECORDED' OR $prior.payload.record_kind != 'lane'
                OR $prior.payload.run_id != $previous.run_id OR $prior.payload.event_stream_version != 1
                OR $old != object::extend($common, { schema_id: 'hsk.model_lane@1', record: $previous })
                OR $previous.status != 'ready'
                OR !type::is_int($previous.restart_generation) OR $previous.restart_generation < 0
                OR $previous.kind != 'cloud_model' OR $previous.launch_authority != 'cloud_lane'
                OR !(($previous.provider_kind = 'open_ai' AND $previous.backend = 'cloud_lane_openai' AND $previous.adapter_id = 'openai_byok')
                    OR ($previous.provider_kind = 'anthropic' AND $previous.backend = 'cloud_lane_anthropic' AND $previous.adapter_id = 'anthropic_byok'))
                OR !type::is_string($previous.model_id) OR string::trim($previous.model_id) = ''
                OR !type::is_string($previous.projection_plan_ref) OR string::trim($previous.projection_plan_ref) = ''
                OR !type::is_string($previous.consent_receipt_ref) OR string::trim($previous.consent_receipt_ref) = ''
                OR $payload.schema_id != 'hsk.model_lane_terminal@1' OR $next.status NOT IN ['completed', 'failed', 'cancelled']
                OR ($next.status = 'completed' AND $payload.reason != 'completed') { RETURN false; };
            -- The immutable launch binding has Cloud ledger metadata instead of the model catalog anchor.
            LET $publish = $write OR $operation.publication = true;
            IF $publish OR $operation.purpose = 'cloud_consent_revocation' {
                LET $witnesses = SELECT * FROM model_lane_cloud_authority WHERE owner_account_id = $row.owner_account_id
                    AND actor_principal_id = $row.actor_principal_id AND authenticated_session_id = $row.authenticated_session_id
                    AND access_space_id = $row.access_space_id AND workspace_id = $row.workspace_id
                    AND ((kind IN ['cloud_lane', 'lane_terminal'] AND aggregate_id = $lane)
                        OR (kind = 'projection_plan' AND aggregate_id = $previous.projection_plan_ref)
                        OR (kind = 'consent_receipt' AND aggregate_id = $previous.consent_receipt_ref)
                        OR ($publish AND kind = 'consent_revocation' AND aggregate_id = $previous.consent_receipt_ref));
                LET $lanes = $witnesses[WHERE kind = 'cloud_lane'];
                LET $plans = $witnesses[WHERE kind = 'projection_plan'];
                LET $consents = $witnesses[WHERE kind = 'consent_receipt'];
                IF array::len($witnesses) != 3 OR array::len($lanes) != 1
                    OR array::len($plans) != 1 OR array::len($consents) != 1 { RETURN false; };
                FOR $source IN $witnesses {
                    LET $record = encoding::json::decode($source.record_json);
                    LET $ledger = (SELECT * FROM ONLY $source.receipt_id);
                    LET $body = encoding::json::decode($source.event_payload_json);
                    LET $key = crypto::sha256(array::join(['handshake.model-lane.cloud-authority.v1', $source.kind,
                        $source.idempotency_key, $source.owner_account_id, $source.actor_principal_id,
                        $source.authenticated_session_id, $source.access_space_id, $source.workspace_id], '\u0000'));
                    IF !($ledger != NONE AND $ledger.id = $source.receipt_id AND record::id($source.id) = $key
                        AND $source.run_id = $previous.run_id AND $ledger.run_id = $source.run_id
                        AND $ledger.aggregate_kind = $source.kind AND $ledger.aggregate_id = $source.aggregate_id
                        AND $ledger.event_id = record::id($ledger.id) AND $ledger.event_id = $source.event_id
                        AND $ledger.event_seq > 0 AND $ledger.event_seq = $source.event_seq
                        AND $ledger.event_ledger_stream_id = $record.event_ledger_stream_id
                        AND $record.event_ledger_stream_id = $previous.event_ledger_stream_id
                        AND $ledger.payload_json = $source.event_payload_json AND $ledger.payload_hash = crypto::sha256($ledger.payload_json)
                        AND $body.record = $record AND $body.dexterity_kernel = 'Dexterity'
                        AND (($source.kind = 'cloud_lane' AND $body.schema_id = 'hsk.model_lane@1')
                            OR ($source.kind = 'projection_plan' AND $body.schema_id = 'hsk.model_lane_cloud_projection_plan@2')
                            OR ($source.kind = 'consent_receipt' AND $body.schema_id = 'hsk.model_lane_cloud_consent_receipt@2'))
                        AND $ledger.owner_account_id = $source.owner_account_id AND $ledger.actor_principal_id = $source.actor_principal_id
                        AND $ledger.authenticated_session_id = $source.authenticated_session_id AND $ledger.access_space_id = $source.access_space_id
                        AND $ledger.workspace_id = $source.workspace_id AND $source.authority_session_id = $auth.id
                        AND $source.authority_resource_id = $bound.authority_resource_id AND $source.authority_grant_id = $bound.authority_grant_id
                        AND $source.authority_action = 'create' AND $source.authority_capability_id = 'fs.write'
                        AND $source.authority_purpose = (IF $source.kind = 'projection_plan' { 'cloud_projection_plan' }
                            ELSE IF $source.kind = 'consent_receipt' { 'cloud_consent_receipt' } ELSE { 'cloud_lane' })
                        AND $ledger.authority_session_id = $source.authority_session_id AND $ledger.authority_resource_id = $source.authority_resource_id
                        AND $ledger.authority_grant_id = $source.authority_grant_id AND $ledger.authority_action = $source.authority_action
                        AND $ledger.authority_capability_id = $source.authority_capability_id AND $ledger.authority_purpose = $source.authority_purpose
                        AND fn::wp012_cloud_record_identity($source, $record, $operation.resource_id, $operation.grant_id,
                            $operation.session_id, $operation.workspace_id, $operation.capability, $operation.action,
                            $operation.purpose, $operation.subject_kind, $operation.subject_id)) { RETURN false; };
                };
                LET $plan = encoding::json::decode($plans[0].record_json);
                LET $consent = encoding::json::decode($consents[0].record_json);
                LET $binding = encoding::json::decode($lanes[0].record_json);
                LET $launch = object::from_entries(array::filter(object::entries($previous), |$entry| $entry[0] != 'model_stable_anchor'));
                IF $binding != object::extend($launch, { event_ledger_event_id: $lanes[0].event_id, event_ledger_seq: $lanes[0].event_seq })
                    OR $plan.trace_id != $consent.trace_id OR $plan.work_packet_id != $consent.work_packet_id
                    OR $plan.micro_task_id != $consent.micro_task_id OR $plan.task_board_id != $consent.task_board_id
                    OR $plan.owner_session != $consent.owner_session OR ($consent.revoked_at_utc != NONE AND $consent.revoked_at_utc != NULL)
                    OR ($consent.revocation_ref != NONE AND $consent.revocation_ref != NULL)
                    OR ($plan.export_delegation.authorization_receipt_ref != NONE AND $plan.export_delegation.authorization_receipt_ref != NULL
                        AND $plan.export_delegation.authorization_receipt_ref != $consent.consent_receipt_id) { RETURN false; };
                IF $publish {
                    IF $operation.purpose != 'lane_create' OR !type::is_string($consent.valid_from_utc)
                        OR !type::is_string($consent.valid_until_utc) OR type::datetime($consent.valid_from_utc) > time::now()
                        OR ($next.status = 'completed' AND type::datetime($consent.valid_until_utc) <= time::now())
                        OR !fn::wp012_context_coordination_fence($row, 'workspace', $row.workspace_id, $operation.resource_id,
                            $operation.grant_id, $operation.session_id, $operation.workspace_id, $operation.capability,
                            $operation.action, $operation.purpose, $operation.subject_kind, $operation.subject_id, $operation.fences) { RETURN false; };
                };
            };
        };
        IF $closed != NONE { RETURN true; };
        IF $payload.schema_id = 'hsk.model_lane_terminal@1' {
            LET $status = $next.status;
            IF $old.schema_id != 'hsk.model_lane@1' OR $previous.status IN ['failed', 'completed', 'cancelled']
                OR $status NOT IN ['failed', 'completed', 'cancelled']
                OR !type::is_string($payload.reason) OR string::trim($payload.reason) = '' { RETURN false; };
            RETURN $payload = object::extend($common, {
                schema_id: 'hsk.model_lane_terminal@1', lane_id: $lane, run_id: $previous.run_id,
                status: $status, reason: $payload.reason, previous_event_ledger_event_id: $prior.event_id,
                previous_event_ledger_seq: $prior.event_sequence
            }) AND $next = object::extend($previous, {
                status: $status, recovery_state: IF $status = 'failed' { 'reclaimable' } ELSE { 'terminal' },
                failstate_code: IF $status = 'completed' { NULL } ELSE { $status },
                startup_failure_ref: IF $status = 'failed' AND $previous.startup_failure_ref = NULL {
                    'terminal-failure://dexterity/' + $lane
                } ELSE { $previous.startup_failure_ref },
                reason_ref: 'terminal-reason://dexterity/' + $lane + '/' + $status,
                recovery_hint_ref: 'usermanual://model-lane-launch-adapters#recovery',
                last_runtime_status_ref: 'runtime-status://dexterity/' + $lane + '/' + $status,
                last_recovery_event_ref: $row.event_id
            });
        };
        -- A restart is a new launch of the same lane, never of a cloud lane. $launch is the launch of the generation before: the
        -- event that its ending names, or $prior itself when that launch failed and therefore has no ending.
        IF $payload != object::extend($common, { schema_id: 'hsk.model_lane@1' }) { RETURN false; };
        LET $unstarted = $old.schema_id = 'hsk.model_lane@1';
        IF $unstarted {
            LET $code = $previous.failstate_code;
            IF $prior.event_type != 'MODEL_LANE_AUTHORITY_RECORDED' OR $prior.payload.event_stream_version != 1
                OR $old != object::extend($common, { schema_id: 'hsk.model_lane@1', record: $previous })
                OR $previous.status != 'failed' OR $previous.recovery_state != 'reclaimable'
                OR !type::is_string($code) OR string::trim($code) = ''
                OR !type::is_string($previous.session_id)
                OR $previous.model_session_id != 'failed-model-session:' + string::slice($previous.session_id, 14)
                OR $previous.locus_binding.session_id != $previous.session_id
                OR $previous.locus_binding.model_session_id != $previous.model_session_id
                OR $previous.process_ownership_ref != NULL
                OR $previous.no_os_process_reason_ref != 'no-os-process://factory-create-failed/' + $lane
                OR $previous.reclaim_policy_ref != 'reclaim-policy://failed-startup'
                OR $previous.startup_failure_ref != 'startup-failure://dexterity/' + $previous.run_id + '/' + $lane + '/' + $code
                OR $previous.last_runtime_status_ref != $previous.startup_failure_ref
                OR $previous.reason_ref != 'reason://dexterity/' + $previous.run_id + '/' + $lane + '/' + $code { RETURN false; };
        } ELSE IF $old.schema_id != 'hsk.model_lane_terminal@1' OR $previous.status NOT IN ['failed', 'cancelled']
            OR !type::is_string($prior.causation_id) OR $old.previous_event_ledger_event_id != $prior.causation_id { RETURN false; };
        LET $launch = IF $unstarted { $prior } ELSE { type::record('kernel_event_ledger', $prior.causation_id) };
        LET $start = encoding::json::decode($launch.payload.event_payload_json);
        IF !$unstarted AND !($launch.event_id = $prior.causation_id AND $launch.event_sequence = $old.previous_event_ledger_seq
            AND $launch.source_component = 'model_lane' AND $launch.aggregate_type = 'lane'
            AND $launch.payload.event_stream_version + 1 = $prior.payload.event_stream_version
            AND $launch.aggregate_id = $lane AND $launch.kernel_task_run_id = $row.kernel_task_run_id
            AND $launch.authority_session_id = $auth.id AND $launch.authority_resource_id = $row.authority_resource_id
            AND $launch.authority_grant_id = $row.authority_grant_id AND $launch.wsids = $row.wsids
            AND crypto::sha256($launch.payload.event_payload_json) = $launch.payload_hash
            AND $start.schema_id = 'hsk.model_lane@1' AND $start.record.restart_generation = $previous.restart_generation) { RETURN false; };
        -- The process, its load, its session and its lease times are new. Every other field equals the launch before.
        LET $base = $start.record;
        LET $process = $next.process_ownership_ref;
        LET $instance = $next.session_id;
        -- 'swarm-session:', the planned model of the stage, '#' and the number of the instance.
        LET $worker = /^swarm-session:[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}#[0-9]{1,10}$/;
        LET $time = /^[0-9]{4}-[0-9]{2}-[0-9]{2}T[0-9]{2}:[0-9]{2}:[0-9]{2}([.][0-9]{1,9})?(Z|[+]00:00)$/;
        IF !type::is_string($process) OR !string::starts_with($process, 'process-ledger://')
            OR !string::matches(string::slice($process, 17), /^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/)
            OR $process = $base.process_ownership_ref
            OR ($load AND (!type::is_string($next.model_id)
                OR !string::matches($next.model_id, /^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/)))
            OR !type::is_string($instance) OR !string::matches($instance, $worker)
            OR !type::is_string($base.session_id) OR !string::matches($base.session_id, $worker)
            OR string::slice($instance, 0, 51) != string::slice($base.session_id, 0, 51)
            OR !type::is_object($base.locus_binding) OR !type::is_string($base.heartbeat_at_utc)
            OR !type::is_string($next.heartbeat_at_utc) OR !string::matches($next.heartbeat_at_utc, $time)
            OR !type::is_string($next.lease_expires_at_utc) OR !string::matches($next.lease_expires_at_utc, $time)
            OR !type::is_string($next.reclaim_after_utc) OR !string::matches($next.reclaim_after_utc, $time) { RETURN false; };
        LET $heartbeat = type::datetime($next.heartbeat_at_utc);
        RETURN $heartbeat > type::datetime($base.heartbeat_at_utc) AND $heartbeat <= time::now()
            AND type::datetime($next.lease_expires_at_utc) = $heartbeat + 5m
            AND type::datetime($next.reclaim_after_utc) = $heartbeat + 6m
            AND $next = object::extend($base, {
                model_id: IF $load { $next.model_id } ELSE { $base.model_id },
                reclaim_policy_ref: IF $unstarted { 'reclaim-policy://swarm-coordinator-lease' } ELSE { $base.reclaim_policy_ref },
                restart_generation: $previous.restart_generation + 1, status: 'ready', recovery_state: 'restartable',
                heartbeat_at_utc: $next.heartbeat_at_utc, lease_expires_at_utc: $next.lease_expires_at_utc,
                reclaim_after_utc: $next.reclaim_after_utc, process_ownership_ref: $process, last_runtime_status_ref: $process,
                no_os_process_reason_ref: NULL, last_recovery_event_ref: NULL, failstate_code: NULL,
                startup_failure_ref: NULL, reason_ref: NULL, session_id: $instance, model_session_id: $instance,
                locus_binding: object::extend($base.locus_binding, { session_id: $instance, model_session_id: $instance })
            });
    };
    IF !fn::wp012_model_lane_lane_create_access($row, $operation)
        OR $row.source_component != 'model_lane' OR $row.event_type != 'MODEL_LANE_AUTHORITY_RECORDED'
        OR $row.aggregate_type != 'lane' OR $row.payload.record_kind != 'lane'
        OR $row.kernel_task_run_id != $row.payload.run_id OR $row.payload.event_stream_version != 1
        OR $row.event_version != 'kernel_event_v1' OR $row.event_id != record::id($row.id)
        OR $row.idempotency_key != $row.event_id OR $row.actor_kind != 'principal'
        OR $row.actor_id != $row.actor_principal_id OR $row.authority_session_id != $auth.id
        OR array::len($row.wsids) != 1 OR $row.wsids[0] != $row.workspace_id
        OR crypto::sha256($row.payload.event_payload_json) != $row.payload_hash { RETURN false; };
    IF $write AND (string::starts_with($row.event_id, 'evt-palmistry-adopt-')
        OR $row.authority_resource_id != type::record('protected_resources', $operation.resource_id)
        OR $row.authority_grant_id != type::record('resource_grants', $operation.grant_id)
        OR $row.authority_action != $operation.action OR $row.authority_capability_id != $operation.capability) { RETURN false; };
    LET $payload = encoding::json::decode($row.payload.event_payload_json);
    LET $record = $payload.record;
    RETURN $payload.schema_id = 'hsk.model_lane@1' AND $payload.dexterity_kernel = 'Dexterity'
        AND $payload.owner_account_id = $row.owner_account_id AND $payload.actor_principal_id = $row.actor_principal_id
        AND $payload.authenticated_session_id = $row.authenticated_session_id
        AND $payload.access_space_id = $row.access_space_id AND $payload.workspace_id = $row.workspace_id
        AND $record.lane_id = $row.aggregate_id AND $record.run_id = $row.kernel_task_run_id
        AND type::is_string($record.event_ledger_stream_id) AND string::trim($record.event_ledger_stream_id) != ''
        AND $record.event_ledger_stream_id = $row.session_run_id;
};

DEFINE FUNCTION OVERWRITE fn::wp012_model_lane_lane_create_projection($row: object, $write: bool, $operation: object) {
    IF $row.record_kind != 'lane' OR ($write AND $row.event_stream_version != 1)
        OR ($row.event_stream_version = 1 AND !fn::wp012_model_lane_lane_create_access($row, $operation)) { RETURN false; };
    IF !type::is_string($row.aggregate_id) OR string::trim($row.aggregate_id) = ''
        OR !type::is_string($row.run_id) OR string::trim($row.run_id) = ''
        OR !type::is_string($row.idempotency_key) OR string::trim($row.idempotency_key) = ''
        OR $row.event_ledger_event_id = NONE { RETURN false; };
    LET $key = crypto::sha256(array::join(['handshake.model-lane.authority.v1', 'lane', $row.aggregate_id,
        $row.owner_account_id, $row.actor_principal_id, $row.authenticated_session_id,
        $row.access_space_id, $row.workspace_id], '\u0000'));
    IF record::id($row.id) != $key { RETURN false; };
    LET $ledger = (SELECT * FROM ONLY $row.event_ledger_event_id);
    IF $ledger = NONE OR !fn::wp012_model_lane_lane_create_receipt($ledger, $write, $operation)
        OR $ledger.id != $row.event_ledger_event_id OR $ledger.event_id != $row.event_id
        OR $ledger.event_sequence != $row.event_seq OR $row.event_seq != $row.transaction_seq
        OR $row.event_stream_version != $ledger.payload.event_stream_version OR $ledger.aggregate_id != $row.aggregate_id
        OR $ledger.kernel_task_run_id != $row.run_id { RETURN false; };
    LET $payload = encoding::json::decode($ledger.payload.event_payload_json);
    RETURN $payload.record = encoding::json::decode($row.record_json);
};

DEFINE FUNCTION OVERWRITE fn::wp012_model_lane_lane_runs($row: object, $lane_id: any, $session: any, $operation: object) {
    -- Whether a lane may start new work: a message, a claim, a lease or a proposal. An ended lane may not. A replaced lane may only when its row is
    -- the one of its newest receipt and that receipt is a checked restart, so a receipt that was changed afterwards does not count.
    -- With a session given, that session must still be the one of the lane: a lease from before a restart is not carried on.
    IF !type::is_string($lane_id) OR string::trim($lane_id) = '' { RETURN false; };
    LET $key = crypto::sha256(array::join(['handshake.model-lane.authority.v1', 'lane', $lane_id,
        $row.owner_account_id, $row.actor_principal_id, $row.authenticated_session_id,
        $row.access_space_id, $row.workspace_id], '\u0000'));
    LET $lane = (SELECT * FROM ONLY type::record('model_lane_authority', $key));
    IF $lane = NONE OR $lane.record_kind != 'lane' OR $lane.aggregate_id != $lane_id { RETURN false; };
    LET $record = encoding::json::decode($lane.record_json);
    IF $record.status IN ['failed', 'completed', 'cancelled'] OR ($session != NONE AND $record.session_id != $session) { RETURN false; };
    RETURN $lane.event_stream_version = 1 OR fn::wp012_model_lane_lane_create_projection($lane, false, $operation);
};

DEFINE FUNCTION OVERWRITE fn::wp012_model_lane_launch_event($lane: object) {
    -- The event of the first receipt of a lane, or NONE. The binding of a model session and the attachment of a profile launch name
    -- it, also after the lane has ended. The receipt of the ending names it: fn::wp012_model_lane_receipt stores that receipt only
    -- when its causation_id is the event that the lane has at that moment. A restarted lane is a new launch, so it has no answer here.
    -- The caller checks the identity of a lane that has not ended.
    IF $lane.record_kind != 'lane' OR $lane.event_ledger_event_id = NONE { RETURN NONE; };
    IF $lane.event_stream_version = 1 { RETURN $lane.event_id; };
    IF $lane.event_stream_version != 2 { RETURN NONE; };
    LET $ending = (SELECT * FROM ONLY $lane.event_ledger_event_id);
    -- An end that the clean-up wrote names no right. The right of its launch stands for it.
    LET $bound = IF $ending != NONE AND $ending.authority_session_id = NONE { fn::wp012_model_lane_cleanup_end($ending) } ELSE { $ending };
    IF $ending = NONE OR $ending.id != $lane.event_ledger_event_id OR $ending.event_id != $lane.event_id
        OR $ending.event_id != record::id($ending.id) OR $ending.event_version != 'kernel_event_v1'
        OR $ending.event_type != 'MODEL_LANE_AUTHORITY_REPLACED' OR $ending.source_component != 'model_lane'
        OR $ending.aggregate_type != 'lane' OR $ending.aggregate_id != $lane.aggregate_id
        OR $ending.kernel_task_run_id != $lane.run_id OR $bound.authority_session_id != $auth.id
        OR $ending.event_sequence != $lane.event_seq OR $lane.transaction_seq != $lane.event_seq
        OR $ending.owner_account_id != $lane.owner_account_id OR $ending.actor_principal_id != $lane.actor_principal_id
        OR $ending.authenticated_session_id != $lane.authenticated_session_id
        OR $ending.access_space_id != $lane.access_space_id OR $ending.workspace_id != $lane.workspace_id
        OR $ending.payload.record_kind != 'lane' OR $ending.payload.run_id != $lane.run_id
        OR $ending.payload.event_stream_version != 2
        OR crypto::sha256($ending.payload.event_payload_json) != $ending.payload_hash { RETURN NONE; };
    LET $terminal = encoding::json::decode($ending.payload.event_payload_json);
    IF $terminal.schema_id != 'hsk.model_lane_terminal@1' OR $terminal.lane_id != $lane.aggregate_id
        OR $terminal.run_id != $lane.run_id OR $terminal.record != encoding::json::decode($lane.record_json)
        OR !type::is_string($ending.causation_id) OR $ending.causation_id = $ending.event_id
        OR $terminal.previous_event_ledger_event_id != $ending.causation_id
        OR !type::is_int($terminal.previous_event_ledger_seq)
        OR $terminal.previous_event_ledger_seq >= $ending.event_sequence { RETURN NONE; };
    RETURN $ending.causation_id;
};

-- Catalog metadata is prepared administratively; runtime cannot seed or repair it.
DEFINE FUNCTION OVERWRITE fn::wp012_model_lane_original_operation($row: object, $wp012_original_resource: any, $wp012_original_grant: any, $wp012_original_session: any, $wp012_original_workspace: any, $wp012_original_capability: any, $wp012_original_action: any, $wp012_original_purpose: any, $wp012_original_subject_kind: any, $wp012_original_subject_id: any) {
    -- fn::wp012_model_lane_original_grant below checks the live session.
    IF $auth = NONE OR !type::is_record($auth.id, 'authenticated_sessions') OR $wp012_original_grant = NONE
        OR $wp012_original_workspace != $row.workspace_id
        OR $wp012_original_session != record::id($auth.id)
        OR $row.owner_account_id != record::id($auth.account_id)
        OR $row.actor_principal_id != record::id($auth.principal_id)
        OR $row.authenticated_session_id != record::id($auth.id)
        OR $row.access_space_id != record::id($auth.access_space_id) { RETURN false; };
    LET $resource = type::record('protected_resources', $wp012_original_resource);
    LET $grant = type::record('resource_grants', $wp012_original_grant);
    LET $kind = IF $wp012_original_subject_kind = NONE { 'workspace' } ELSE { $wp012_original_subject_kind };
    LET $subject = IF $wp012_original_subject_id = NONE { $row.workspace_id } ELSE { $wp012_original_subject_id };
    IF fn::wp012_model_lane_resource_domain($resource, $row.workspace_id, $kind, $subject) = NONE { RETURN false; };
    IF !fn::wp012_model_lane_original_grant($resource, $grant, $wp012_original_capability, $wp012_original_action) { RETURN false; };
    LET $admitted = fn::wp012_model_lane_operation_matrix($kind, $wp012_original_purpose, $wp012_original_action)
        AND ($wp012_original_purpose != 'navigation_read' OR $wp012_original_capability = 'model_lane.navigation.read')
        AND ($wp012_original_purpose != 'recovery_execute' OR $wp012_original_capability = 'model_lane.recovery.execute')
        AND ($wp012_original_purpose NOT IN ['routing_create', 'routing_transition', 'run_attachment', 'recovery_checkpoint_record', 'lane_lease_record', 'mt_runtime_status_record'] OR $wp012_original_capability = 'fs.write')
        AND ($wp012_original_purpose != 'routing_diagnostics_read' OR $wp012_original_capability = 'diagnostics.read')
        AND ($wp012_original_capability != 'diagnostics.read' OR $wp012_original_purpose = 'routing_diagnostics_read'
            OR $auth.principal_id.capability_profile_id != 'Operator')
        AND ($wp012_original_purpose NOT IN ['final_promotion_read', 'promotion_decision_read'] OR $wp012_original_capability = 'fs.read')
        AND ($wp012_original_purpose != 'final_promotion_record' OR $wp012_original_capability = 'fs.write')
        AND ($wp012_original_purpose NOT IN ['proposal_record', 'proposal_decide', 'proposal_apply'] OR $wp012_original_capability = 'fs.write')
        AND ($kind != 'workspace' OR fn::mt109_has_workspace_access($row.workspace_id, $wp012_original_action, $wp012_original_capability));
    IF $admitted != true OR $wp012_original_purpose != 'cloud_consent_revocation'
        OR $row.kind NOT IN ['cloud_lane', 'lane_terminal'] { RETURN $admitted; };
    -- Revocation still publishes its receipt. A verified ended head cannot also become a cancellation target.
    -- An unverifiable failed or cancelled head must stay a cancellation target, never abort the revocation.
    IF record::tb($row.id) != 'model_lane_cloud_authority'
        AND !($row.kind = 'lane_terminal' AND record::tb($row.id) = 'model_lane_cloud_event_ledger') { RETURN $admitted; };
    LET $key = crypto::sha256(array::join(['handshake.model-lane.authority.v1', 'lane', $row.aggregate_id,
        $row.owner_account_id, $row.actor_principal_id, $row.authenticated_session_id, $row.access_space_id, $row.workspace_id], '\u0000'));
    LET $current = (SELECT * FROM ONLY type::record('model_lane_authority', $key));
    IF $current = NONE { RETURN $admitted; };
    LET $head = encoding::json::decode($current.record_json);
    LET $ended = $head.status IN ['failed', 'cancelled'] AND $current.event_stream_version = 2;
    IF $head.status != 'completed' AND !$ended { RETURN $admitted; };
    IF $current.event_stream_version != 2 OR $current.aggregate_id != $row.aggregate_id OR $current.run_id != $row.run_id
        OR $current.owner_account_id != $row.owner_account_id OR $current.actor_principal_id != $row.actor_principal_id
        OR $current.authenticated_session_id != $row.authenticated_session_id OR $current.access_space_id != $row.access_space_id
        OR $current.workspace_id != $row.workspace_id OR $head.runtime_binding != 'cloud'
        OR ($row.kind = 'cloud_lane' AND ($row.projection_plan_id != $head.projection_plan_ref OR $row.consent_receipt_id != $head.consent_receipt_ref))
        OR !fn::wp012_model_lane_lane_create_projection($current, false,
            { purpose: $wp012_original_purpose, action: $wp012_original_action, capability: $wp012_original_capability, subject_kind: $wp012_original_subject_kind, subject_id: $wp012_original_subject_id, workspace_id: $wp012_original_workspace, session_id: $wp012_original_session, resource_id: $wp012_original_resource, grant_id: $wp012_original_grant, completed_target: $row.aggregate_id }) {
        IF $ended { RETURN $admitted; };
        THROW 'HSK-CLOUD-COMPLETION-PROVENANCE-UNVERIFIABLE';
    };
    RETURN false;
};
DEFINE FUNCTION OVERWRITE fn::wp012_recovery_discovery_access($row: object, $wp012_original_resource: any, $wp012_original_grant: any, $wp012_original_session: any, $wp012_original_workspace: any, $wp012_original_capability: any, $wp012_original_action: any, $wp012_original_purpose: any, $wp012_original_subject_kind: any, $wp012_original_subject_id: any, $wp012_recovery_discovery_only: any) {
    RETURN $wp012_recovery_discovery_only = true AND $wp012_original_purpose = 'recovery_execute'
        AND $wp012_original_subject_kind = 'workspace' AND $wp012_original_subject_id = $row.workspace_id
        AND $wp012_original_action = 'update' AND $wp012_original_capability = 'model_lane.recovery.execute'
        AND fn::wp012_model_lane_original_operation($row, $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id);
};

DEFINE FUNCTION OVERWRITE fn::wp012_model_lane_catalog_read($row: object, $wp012_original_resource: any, $wp012_original_grant: any, $wp012_original_session: any, $wp012_original_workspace: any, $wp012_original_capability: any, $wp012_original_action: any, $wp012_original_purpose: any, $wp012_original_subject_kind: any, $wp012_original_subject_id: any) {
    IF !fn::wp012_model_lane_original_operation($row, $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id)
        OR $row.record_kind != 'model_lane' OR $row.table_name != 'model_lane_authority'
        OR $row.source_component != 'swarm_orchestration::model_lane' { RETURN false; };
    RETURN $wp012_original_action = 'read'
        OR fn::wp012_context_coordination_purpose($wp012_original_purpose, $wp012_original_action);
};
DEFINE TABLE OVERWRITE model_lane_schema_registry SCHEMAFULL
    PERMISSIONS FOR select WHERE fn::wp012_model_lane_catalog_read($this, $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id)
    FOR create, update, delete NONE;

DEFINE FUNCTION OVERWRITE fn::wp012_model_lane_source_kind($kind: string) {
    RETURN $kind IN ['run', 'lane', 'message', 'context_artifact', 'context_handoff', 'launch_admission', 'launch_admission_transition', 'selection_audit'];
};
DEFINE FUNCTION OVERWRITE fn::wp012_model_lane_crdt_admission($row: object, $wp012_original_resource: any, $wp012_original_grant: any, $wp012_original_session: any, $wp012_original_workspace: any, $wp012_original_capability: any, $wp012_original_action: any, $wp012_original_purpose: any, $wp012_original_subject_kind: any, $wp012_original_subject_id: any, $wp012_fences: any) {
    LET $record = encoding::json::decode($row.record_json);
    LET $binding = $record.crdt_authority_binding;
    IF $binding = NONE OR $binding = NULL { RETURN true; };
    IF !type::is_object($binding) OR $wp012_original_purpose != 'guarded_message'
        OR !fn::wp012_context_coordination_fence($row, 'workspace', $row.workspace_id, $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id, $wp012_fences)
        OR $binding.run_id != $row.run_id OR $binding.workspace_id != $row.workspace_id
        OR $binding.lane_id != $record.inner.from_lane_id { RETURN false; };
    LET $key = fn::wp012_context_coordination_key(object::extend($row, { domain_kind: 'workspace', domain_id: $row.workspace_id }));
    LET $gate = (SELECT * FROM ONLY type::record('model_lane_context_coordination', $key));
    LET $admitted = type::datetime($binding.lease_admitted_at_utc);
    IF $gate.validated_admission_at = NONE OR $admitted != $gate.validated_admission_at { RETURN false; };
    LET $covering = (SELECT * FROM knowledge_crdt_agent_lane_leases
        WHERE owner_account_id = $row.owner_account_id AND actor_principal_id = $row.actor_principal_id
        AND authenticated_session_id = $row.authenticated_session_id AND access_space_id = $row.access_space_id
        AND workspace_id = $row.workspace_id AND claimed_at_utc <= $admitted AND expires_at_utc > $admitted
        AND released_at_utc = NONE AND expired_at_utc = NONE
        AND ((scope_kind = 'workspace' AND scope_id = $row.workspace_id)
            OR (scope_kind = 'document' AND scope_id = $binding.crdt_document_id
                AND document_id = $binding.document_id AND crdt_document_id = $binding.crdt_document_id)));
    IF array::len($covering) != 1 { RETURN false; };
    LET $lease = $covering[0];
    IF $record.inner.kind = 'proposal' AND ($binding.crdt_proposal_ref = NONE OR $binding.crdt_proposal_ref = NULL) { RETURN false; };
    IF $binding.crdt_proposal_ref != NONE AND $binding.crdt_proposal_ref != NULL {
        // The binding carries crdt-proposal://<proposal_id>; the row key is derived from the proposal id.
        IF !type::is_string($binding.crdt_proposal_ref) OR !string::starts_with($binding.crdt_proposal_ref, 'crdt-proposal://') { RETURN false; };
        LET $proposal_id = string::slice($binding.crdt_proposal_ref, 16);
        LET $proposal_key = crypto::sha256(array::join(['handshake.model-lane.authority.v1', 'crdt_proposal', $proposal_id,
            $row.owner_account_id, $row.actor_principal_id, $row.authenticated_session_id,
            $row.access_space_id, $row.workspace_id], '\u0000'));
        LET $proposal = SELECT * FROM ONLY type::record('knowledge_crdt_ai_edit_proposals', $proposal_key);
        IF $proposal = NONE OR $proposal.proposal_id != $proposal_id { RETURN false; };
        IF !fn::wp012_model_lane_proposal_identity($proposal) OR $proposal.review_state NOT IN ['approved', 'promoted']
            OR $proposal.document_id != $binding.document_id OR $proposal.crdt_document_id != $binding.crdt_document_id
            OR $proposal.actor_id != $binding.actor_id OR $proposal.actor_kind != $binding.actor_kind
            OR $proposal.session_id != $binding.crdt_session_id OR $proposal.correlation_id != $binding.crdt_trace_id
            OR $proposal.lease_id != $lease.id OR $proposal.applied_update_id != $binding.update_id
            OR $proposal.applied_update_sha256 != $proposal.diff_sha256
            OR $proposal.applied_event_id.payload.update_event_ledger_event_id != $binding.update_event_ledger_event_id
            OR !fn::wp012_model_lane_application_evidence($proposal,
                (SELECT * FROM ONLY type::record('kernel_crdt_updates', crypto::sha256(array::join([
                    'handshake.model-lane.authority.v1', 'crdt_update', $binding.update_id,
                    $row.owner_account_id, $row.actor_principal_id, $row.authenticated_session_id,
                    $row.access_space_id, $row.workspace_id], '\u0000')))),
                (SELECT * FROM ONLY $proposal.applied_event_id)) {
            RETURN false;
        };
    };
    RETURN fn::wp012_model_lane_crdt_lease_identity($lease)
        AND $lease.lease_id = $binding.lease_id AND $lease.lane_id = $binding.lane_id
        AND $lease.actor_id = $binding.actor_id AND $lease.actor_kind = $binding.actor_kind
        AND $lease.session_id = $binding.crdt_session_id AND $lease.correlation_id = $binding.lease_correlation_id
        AND $lease.correlation_id = $binding.crdt_trace_id
        AND $lease.scope_kind = $binding.lease_scope_kind AND $lease.scope_id = $binding.lease_scope_id
        AND $lease.claimed_at_utc = type::datetime($binding.lease_claimed_at_utc)
        AND $lease.expires_at_utc >= type::datetime($binding.lease_expires_at_utc);
};
-- Navigation exposes scalar columns only. These identities remain bound to
-- the immutable source row and its canonical receipt, not caller provenance.
DEFINE FUNCTION OVERWRITE fn::wp012_model_lane_canonical_record_identity($row: object, $wp012_original_resource: any, $wp012_original_grant: any, $wp012_original_session: any, $wp012_original_workspace: any, $wp012_original_capability: any, $wp012_original_action: any, $wp012_original_purpose: any, $wp012_original_subject_kind: any, $wp012_original_subject_id: any, $wp012_fences: any, $wp012_routing_original: any, $wp012_routing_prior: any, $wp012_routing_ack: any, $wp012_promotion_original: any, $navigation_selection: any, $run_attachment: any, $execution: any, $attempt: any, $outbox: any, $extra_events: any, $expected_claim: any, $has_expected_claim: any, $expected_revision: any, $run_id: any) {
    IF $row.record_kind = 'run' AND $row.event_ledger_event_id.event_type = 'MODEL_LANE_AUTHORITY_REPLACED' {
        RETURN fn::wp012_run_attachment_identity($row, $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id, $wp012_fences, $wp012_routing_original, $wp012_routing_prior, $wp012_routing_ack, $wp012_promotion_original, $navigation_selection, $run_attachment, $execution, $attempt, $outbox, $extra_events, $expected_claim, $has_expected_claim, $expected_revision, $run_id);
    };
    -- Navigation reads an ended or restarted lane by the receipt of that ending or restart.
    IF $row.record_kind = 'lane' AND $row.event_stream_version > 1 AND $wp012_original_purpose = 'navigation_read' {
        RETURN fn::wp012_model_lane_lane_create_projection($row, false, { purpose: $wp012_original_purpose, action: $wp012_original_action, capability: $wp012_original_capability, subject_kind: $wp012_original_subject_kind, subject_id: $wp012_original_subject_id, workspace_id: $wp012_original_workspace, session_id: $wp012_original_session, resource_id: $wp012_original_resource, grant_id: $wp012_original_grant });
    };
    IF $row.record_kind NOT IN ['run', 'lane', 'message', 'context_artifact', 'context_handoff',
            'recovery_checkpoint', 'recovery_event', 'lease', 'diagnostic_tier', 'mt_runtime_status',
            'launch_admission', 'launch_admission_transition']
        OR !type::is_string($row.aggregate_id) OR string::trim($row.aggregate_id) = ''
        OR !type::is_string($row.run_id) OR string::trim($row.run_id) = ''
        OR !type::is_string($row.idempotency_key) OR string::trim($row.idempotency_key) = '' { RETURN false; };
    LET $key = crypto::sha256(array::join(['handshake.model-lane.authority.v1',
        $row.record_kind, $row.aggregate_id, $row.owner_account_id, $row.actor_principal_id,
        $row.authenticated_session_id, $row.access_space_id, $row.workspace_id], '\u0000'));
    LET $ledger_ref = $row.event_ledger_event_id;
    IF record::id($row.id) != $key OR $ledger_ref = NONE OR $row.event_id != record::id($ledger_ref) { RETURN false; };
    LET $ledger = $ledger_ref.*;
    IF $ledger = NONE OR $ledger.event_id != $row.event_id OR $ledger.source_component != 'model_lane'
        OR $ledger.idempotency_key != $row.event_id OR $ledger.actor_kind != 'principal'
        OR $ledger.actor_id != $row.actor_principal_id OR $ledger.authority_session_id != $auth.id
        OR array::len($ledger.wsids) != 1 OR $ledger.wsids[0] != $row.workspace_id
        OR $ledger.event_version != 'kernel_event_v1'
        OR (IF $row.record_kind = 'recovery_event' {
            $ledger.event_type NOT IN ['MODEL_LANE_AUTHORITY_RECORDED', 'MODEL_LANE_RECOVERY_EVENT_RECORDED']
        } ELSE {
            $ledger.event_type != (IF $row.record_kind = 'recovery_checkpoint' { 'MODEL_LANE_RECOVERY_CHECKPOINT_RECORDED' } ELSE IF $row.record_kind = 'message' { 'MODEL_LANE_MESSAGE_RECORDED' } ELSE { 'MODEL_LANE_AUTHORITY_RECORDED' })
        })
        OR ($ledger.event_type = 'MODEL_LANE_MESSAGE_RECORDED' AND $row.record_kind != 'message')
        OR $ledger.payload.record_kind != $row.record_kind
        OR $ledger.aggregate_type != $row.record_kind OR $ledger.aggregate_id != $row.aggregate_id
        OR $ledger.kernel_task_run_id != $row.run_id OR $ledger.payload.run_id != $row.run_id
        OR $ledger.owner_account_id != $row.owner_account_id OR $ledger.actor_principal_id != $row.actor_principal_id
        OR $ledger.authenticated_session_id != $row.authenticated_session_id
        OR $ledger.access_space_id != $row.access_space_id OR $ledger.workspace_id != $row.workspace_id
        OR $row.event_seq != $ledger.event_sequence OR $row.transaction_seq != $row.event_seq
        OR $row.event_stream_version != 1 OR $ledger.payload.event_stream_version != 1
        OR crypto::sha256($ledger.payload.event_payload_json) != $ledger.payload_hash { RETURN false; };
    LET $record = encoding::json::decode($row.record_json);
    LET $payload = encoding::json::decode($ledger.payload.event_payload_json);
    LET $body = IF $row.record_kind = 'message' { $record.inner } ELSE { $record };
    LET $identity = IF $row.record_kind = 'run' { $body.run_id }
        ELSE IF $row.record_kind = 'lane' { $body.lane_id }
        ELSE IF $row.record_kind = 'launch_admission' { $body.run_id }
        ELSE IF $row.record_kind = 'launch_admission_transition' { $body.transition_id }
        ELSE IF $row.record_kind = 'message' { $body.message_id }
        ELSE IF $row.record_kind = 'context_artifact' { $body.artifact_binding_id }
        ELSE IF $row.record_kind = 'context_handoff' { $body.handoff_id }
        ELSE IF $row.record_kind = 'recovery_checkpoint' { $body.checkpoint_id }
        ELSE IF $row.record_kind = 'recovery_event' { $body.recovery_event_id }
        ELSE IF $row.record_kind = 'lease' { $body.lease_id }
        ELSE IF $row.record_kind = 'diagnostic_tier' { $body.diagnostic_status_id }
        ELSE { $body.mt_status_id };
    LET $schemas = IF $row.record_kind = 'run' { ['hsk.model_lane_run@1', 'hsk.model_lane_run_extension@1'] }
        ELSE IF $row.record_kind = 'lane' { ['hsk.model_lane@1'] }
        ELSE IF $row.record_kind = 'launch_admission' { ['hsk.operator_chat_launch_admission@1'] }
        ELSE IF $row.record_kind = 'launch_admission_transition' { ['hsk.operator_chat_launch_admission_transition@1'] }
        ELSE IF $row.record_kind = 'message' { ['hsk.model_lane_message@1'] }
        ELSE IF $row.record_kind = 'context_artifact' { ['hsk.model_lane_context_bundle_artifact@1'] }
        ELSE IF $row.record_kind = 'context_handoff' { ['hsk.model_lane_context_bundle_handoff@1'] }
        ELSE IF $row.record_kind = 'recovery_checkpoint' { ['hsk.model_lane_recovery_checkpoint@1'] }
        ELSE IF $row.record_kind = 'recovery_event' { ['hsk.model_lane_recovery_event@2'] }
        ELSE IF $row.record_kind = 'lease' { ['hsk.model_lane_lease@1'] }
        ELSE IF $row.record_kind = 'diagnostic_tier' { ['hsk.model_lane_diagnostic_tier@1'] }
        ELSE { ['hsk.model_lane_mt_runtime_status@1'] };
    RETURN $identity = $row.aggregate_id AND $payload.schema_id IN $schemas
        AND $payload.dexterity_kernel = 'Dexterity' AND $payload.record = $record
        AND $payload.owner_account_id = $row.owner_account_id
        AND $payload.actor_principal_id = $row.actor_principal_id
        AND $payload.authenticated_session_id = $row.authenticated_session_id
        AND $payload.access_space_id = $row.access_space_id AND $payload.workspace_id = $row.workspace_id
        AND $body.run_id = $row.run_id
        AND type::is_string($body.event_ledger_stream_id) AND string::trim($body.event_ledger_stream_id) != ''
        AND $ledger.session_run_id = $body.event_ledger_stream_id;
};

DEFINE FUNCTION OVERWRITE fn::wp012_model_lane_navigation_identity($row: object, $wp012_original_resource: any, $wp012_original_grant: any, $wp012_original_session: any, $wp012_original_workspace: any, $wp012_original_capability: any, $wp012_original_action: any, $wp012_original_purpose: any, $wp012_original_subject_kind: any, $wp012_original_subject_id: any, $wp012_fences: any, $wp012_routing_original: any, $wp012_routing_prior: any, $wp012_routing_ack: any, $wp012_promotion_original: any, $navigation_selection: any, $run_attachment: any, $execution: any, $attempt: any, $outbox: any, $extra_events: any, $expected_claim: any, $has_expected_claim: any, $expected_revision: any, $run_id: any) {
    RETURN fn::wp012_model_lane_original_operation($row, $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id) AND $wp012_original_purpose = 'navigation_read'
        AND fn::wp012_model_lane_canonical_record_identity($row, $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id, $wp012_fences, $wp012_routing_original, $wp012_routing_prior, $wp012_routing_ack, $wp012_promotion_original, $navigation_selection, $run_attachment, $execution, $attempt, $outbox, $extra_events, $expected_claim, $has_expected_claim, $expected_revision, $run_id);
};
DEFINE FUNCTION OVERWRITE fn::wp012_model_lane_recording_kind($kind: string, $wp012_original_purpose: any) {
    RETURN ($wp012_original_purpose = 'lane_lease_record' AND $kind = 'lease')
        OR ($wp012_original_purpose = 'mt_runtime_status_record' AND $kind = 'mt_runtime_status')
        OR ($wp012_original_purpose = 'diagnostic_record' AND $kind = 'diagnostic_tier')
        OR ($wp012_original_purpose = 'recovery_checkpoint_record' AND $kind = 'recovery_checkpoint');
};

DEFINE FUNCTION OVERWRITE fn::wp012_model_lane_navigation_naming_rows($scope: object, $kind: string, $field: string, $value: string) {
    -- All rows of one kind in the run that name the value, those of other sessions of the account included: a row
    -- the caller may not read still counts as an obstacle. Rows of another account never count. The name comes from
    -- the row's own receipt, whose hash proves its text; record_json is only searched, never decoded, because a
    -- damaged one would refuse the whole answer. A row without its own intact receipt always counts.
    LET $flat = |$text| { string::replace(array::join(string::words($text), ''), '\\', '') };
    LET $needle = $flat(encoding::json::encode($field) + ':' + encoding::json::encode($value));
    LET $names = |$item| {
        LET $receipt = $item.event_ledger_event_id.*;
        LET $text = $receipt.payload.event_payload_json;
        IF $receipt = NONE OR !type::is_string($item.record_json) OR !type::is_string($text)
            OR crypto::sha256($text) != $receipt.payload_hash OR $receipt.event_id != $item.event_id
            OR $receipt.aggregate_type != $kind OR $receipt.aggregate_id != $item.aggregate_id { RETURN true; };
        LET $record = encoding::json::decode($text).record;
        LET $name = IF $kind = 'message' { $record.inner.payload_ref }
            ELSE IF $field = 'context_bundle_id' { $record.context_bundle_id } ELSE { $record.artifact_ref };
        -- The search ignores spacing and backslashes. The writers escape only control characters as \u00xx,
        -- so any other escape is another writer's text, in which the name could be hidden. A record that only quotes
        -- the name, for example in captured output, has the same text in its receipt and does not name the value.
        RETURN $name = $value
            OR (string::contains($flat($item.record_json), $needle) AND !string::contains($flat($text), $needle))
            OR string::matches($item.record_json, '(^|[^\\\\])(\\\\\\\\)*\\\\u([^0]|0[^0]|00[^01])');
    };
    LET $scope_run_id = $scope.run_id;
    RETURN SELECT * FROM model_lane_authority WHERE record_kind = $kind AND run_id = $scope_run_id
        AND owner_account_id = $scope.owner_account_id AND workspace_id = $scope.workspace_id AND $names($this);
};

-- Context provenance is the existing immutable handoff -> source message ->
-- Document/CRDT binding chain. Opaque artifacts and unversioned Loom refs do not
-- acquire authority through a matching string. The owning Rust validator must
-- still realize canonical bytes/site/history/Yjs before response publication.
DEFINE FUNCTION OVERWRITE fn::wp012_model_lane_navigation_context_sources($scope: object, $wp012_original_resource: any, $wp012_original_grant: any, $wp012_original_session: any, $wp012_original_workspace: any, $wp012_original_capability: any, $wp012_original_action: any, $wp012_original_purpose: any, $wp012_original_subject_kind: any, $wp012_original_subject_id: any, $wp012_fences: any, $wp012_routing_original: any, $wp012_routing_prior: any, $wp012_routing_ack: any, $wp012_promotion_original: any, $navigation_selection: any, $run_attachment: any, $execution: any, $attempt: any, $outbox: any, $extra_events: any, $expected_claim: any, $has_expected_claim: any, $expected_revision: any, $run_id: any) {
    LET $scope_run_id = $scope.run_id;
    LET $handoffs = SELECT * FROM model_lane_authority WHERE record_kind = 'context_handoff'
        AND owner_account_id = $scope.owner_account_id AND actor_principal_id = $scope.actor_principal_id
        AND authenticated_session_id = $scope.authenticated_session_id AND access_space_id = $scope.access_space_id
        AND workspace_id = $scope.workspace_id AND run_id = $scope_run_id
        AND fn::wp012_model_lane_navigation_identity($this, $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id, $wp012_fences, $wp012_routing_original, $wp012_routing_prior, $wp012_routing_ack, $wp012_promotion_original, $navigation_selection, $run_attachment, $execution, $attempt, $outbox, $extra_events, $expected_claim, $has_expected_claim, $expected_revision, $run_id);
    -- array::map and array::filter read as the signed-in user, without the operation parameters. A closure
    -- that reads tables or links is therefore called from a SELECT.
    -- A row is sound when it is the caller's own, intact, and its stored input is the derived one. The derived
    -- input leaves absent fields out, so its keys show whether a message has any CRDT field or a binding.
    LET $sound = |$item| {
        RETURN fn::wp012_model_lane_navigation_identity($item, $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id, $wp012_fences, $wp012_routing_original, $wp012_routing_prior, $wp012_routing_ack, $wp012_promotion_original, $navigation_selection, $run_attachment, $execution, $attempt, $outbox, $extra_events, $expected_claim, $has_expected_claim, $expected_revision, $run_id)
            AND $item.navigation_source_input = fn::wp012_model_lane_navigation_source_input($item, false);
    };
    LET $plain = |$message| {
        RETURN $sound($message) = true AND array::len(array::filter(object::keys($message.navigation_source_input), |$key| {
            $key IN ['crdt_update_ref', 'crdt_base_snapshot_ref', 'crdt_state_vector', 'crdt_proposal_ref', 'crdt_stale_base_ref', 'binding'];
        })) = 0;
    };
    LET $advisory = |$handoff| {
        IF $sound($handoff) != true { RETURN false; };
        LET $context = encoding::json::decode($handoff.record_json);
        LET $message = fn::wp012_model_lane_navigation_context_message($handoff, $handoff);
        IF $message = NONE OR ($context.crdt_payload != NONE AND $context.crdt_payload != NULL) { RETURN false; };
        IF $plain($message) != true { RETURN false; };
        LET $source = encoding::json::decode($message.record_json).inner;
        LET $source_from_lane_id = $source.from_lane_id;
        LET $lanes = SELECT * FROM model_lane_authority WHERE record_kind = 'lane'
            AND aggregate_id = $source_from_lane_id AND run_id = $handoff.run_id
            AND owner_account_id = $handoff.owner_account_id AND actor_principal_id = $handoff.actor_principal_id
            AND authenticated_session_id = $handoff.authenticated_session_id AND access_space_id = $handoff.access_space_id
            AND workspace_id = $handoff.workspace_id AND fn::wp012_model_lane_navigation_identity($this, $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id, $wp012_fences, $wp012_routing_original, $wp012_routing_prior, $wp012_routing_ack, $wp012_promotion_original, $navigation_selection, $run_attachment, $execution, $attempt, $outbox, $extra_events, $expected_claim, $has_expected_claim, $expected_revision, $run_id);
        RETURN array::len($lanes) = 1 AND $context.source_lane_id = $source.from_lane_id
            AND $context.artifact_ref = $source.payload_ref AND $context.artifact_sha256 = $source.payload_sha256
            AND $context.content_hash = $source.payload_sha256;
    };
    LET $keep = |$handoff| {
        LET $context = encoding::json::decode($handoff.record_json);
        IF $context.crdt_payload = NONE OR $context.crdt_payload = NULL {
            -- A handoff without CRDT data counts only while every message and handoff that names its artifact is
            -- plain and readable, itself included. Otherwise a new handoff could reveal a refused artifact.
            LET $handed = fn::wp012_model_lane_navigation_naming_rows($handoff, 'context_handoff', 'artifact_ref', $context.artifact_ref);
            LET $named = fn::wp012_model_lane_navigation_naming_rows($handoff, 'message', 'payload_ref', $context.artifact_ref);
            IF $advisory($handoff) != true
                OR array::len((SELECT VALUE id FROM $handed WHERE $advisory($this) != true)) > 0
                OR array::len((SELECT VALUE id FROM $named WHERE $plain($this) != true)) > 0 { RETURN false; };
        } ELSE {
            LET $context_source_message_id = $context.source_message_id;
            LET $messages = SELECT * FROM model_lane_authority WHERE record_kind = 'message'
                AND aggregate_id = $context_source_message_id AND run_id = $handoff.run_id
                AND owner_account_id = $handoff.owner_account_id AND actor_principal_id = $handoff.actor_principal_id
                AND authenticated_session_id = $handoff.authenticated_session_id AND access_space_id = $handoff.access_space_id
                AND workspace_id = $handoff.workspace_id AND fn::wp012_model_lane_navigation_identity($this, $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id, $wp012_fences, $wp012_routing_original, $wp012_routing_prior, $wp012_routing_ack, $wp012_promotion_original, $navigation_selection, $run_attachment, $execution, $attempt, $outbox, $extra_events, $expected_claim, $has_expected_claim, $expected_revision, $run_id);
            IF array::len($messages) != 1 { RETURN false; };
            LET $source = encoding::json::decode($messages[0].record_json);
            LET $binding = $source.crdt_authority_binding;
            LET $crdt = $context.crdt_payload;
            IF $binding = NONE OR $binding = NULL OR $crdt = NONE OR $crdt = NULL
                OR $binding.workspace_id != $scope.workspace_id OR $crdt.workspace_id != $scope.workspace_id
                OR $crdt.schema_id != 'hsk.model_lane_crdt_payload@1'
                OR !fn::wp012_model_lane_navigation_document_read($scope, $binding.document_id, $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id)
                OR $crdt.document_id != $binding.document_id OR $crdt.actor_id != $binding.actor_id
                OR $crdt.actor_kind != $binding.actor_kind OR $crdt.lane_id != $binding.lane_id
                OR $crdt.crdt_site_id != $binding.crdt_site_id OR $crdt.update_seq != $binding.update_seq
                OR $crdt.update_bytes_ref != $binding.update_bytes_ref OR $crdt.base_snapshot_ref != $binding.base_snapshot_ref
                OR $crdt.state_vector != $binding.state_vector
                OR $crdt.materialized_projection_hash != $binding.materialized_projection_hash
                OR $context.source_lane_id != $source.inner.from_lane_id
                OR $context.artifact_ref != $source.inner.payload_ref
                OR $context.artifact_sha256 != $source.inner.payload_sha256
                OR $context.content_hash != $source.inner.payload_sha256 { RETURN false; };
            LET $scope_workspace_id = $scope.workspace_id;
            LET $binding_document_id = $binding.document_id;
            LET $binding_crdt_document_id = $binding.crdt_document_id;
            LET $binding_update_id = $binding.update_id;
            LET $updates = SELECT * FROM kernel_crdt_updates WHERE update_id = $binding_update_id
                AND document_id = $binding_document_id AND crdt_document_id = $binding_crdt_document_id
                AND owner_account_id = $scope.owner_account_id AND actor_principal_id = $scope.actor_principal_id
                AND authenticated_session_id = $scope.authenticated_session_id AND access_space_id = $scope.access_space_id
                AND workspace_id = $scope_workspace_id;
            IF array::len($updates) != 1 OR !fn::wp012_model_lane_crdt_document_identity($updates[0], false)
                OR $updates[0].update_sha256 != $crdt.update_sha256
                OR $updates[0].update_seq != $crdt.update_seq
                OR record::id($updates[0].event_ledger_event_id) != $binding.update_event_ledger_event_id { RETURN false; };
        };
        LET $handoff_run_id = $handoff.run_id;
        LET $artifacts = SELECT * FROM model_lane_authority WHERE record_kind = 'context_artifact'
            AND run_id = $handoff_run_id AND owner_account_id = $handoff.owner_account_id
            AND actor_principal_id = $handoff.actor_principal_id AND authenticated_session_id = $handoff.authenticated_session_id
            AND access_space_id = $handoff.access_space_id AND workspace_id = $handoff.workspace_id
            AND fn::wp012_model_lane_navigation_identity($this, $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id, $wp012_fences, $wp012_routing_original, $wp012_routing_prior, $wp012_routing_ack, $wp012_promotion_original, $navigation_selection, $run_attachment, $execution, $attempt, $outbox, $extra_events, $expected_claim, $has_expected_claim, $expected_revision, $run_id);
        RETURN array::len(array::filter($artifacts, |$artifact| {
            LET $body = encoding::json::decode($artifact.record_json);
            RETURN $body.artifact_ref = $context.artifact_ref AND $body.artifact_sha256 = $context.artifact_sha256
                AND $body.content_hash = $context.content_hash;
        })) = 1;
    };
    LET $sources = SELECT * FROM $handoffs WHERE $keep($this);
    -- An artifact that no handoff names is a source of its own: every message that names it is plain, readable and
    -- names its hash too, or no message names it and no own message of the run is damaged. It is searched for only
    -- when the row is such an artifact or the lookup asks for one.
    LET $wanted = $navigation_selection.artifact_ref ?? (IF $navigation_selection.lookup_kind = 'artifact_ref' { $navigation_selection.lookup_ref } ELSE { NONE });
    IF $scope.record_kind != 'context_artifact' AND $wanted = NONE { RETURN $sources; };
    LET $artifacts = SELECT * FROM model_lane_authority WHERE record_kind = 'context_artifact'
        AND owner_account_id = $scope.owner_account_id AND actor_principal_id = $scope.actor_principal_id
        AND authenticated_session_id = $scope.authenticated_session_id AND access_space_id = $scope.access_space_id
        AND workspace_id = $scope.workspace_id AND run_id = $scope_run_id
        AND ($scope.record_kind != 'context_artifact' OR id = $scope.id)
        AND fn::wp012_model_lane_navigation_identity($this, $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id, $wp012_fences, $wp012_routing_original, $wp012_routing_prior, $wp012_routing_ack, $wp012_promotion_original, $navigation_selection, $run_attachment, $execution, $attempt, $outbox, $extra_events, $expected_claim, $has_expected_claim, $expected_revision, $run_id);
    LET $alone = |$artifact| {
        LET $body = encoding::json::decode($artifact.record_json);
        IF $wanted != NONE AND $wanted NOT IN [$body.artifact_ref, $body.artifact_binding_id, $body.artifact_manifest_ref,
            $body.artifact_payload_ref, $body.artifact_sha256, $body.content_hash] { RETURN false; };
        LET $handed = fn::wp012_model_lane_navigation_naming_rows($artifact, 'context_handoff', 'artifact_ref', $body.artifact_ref);
        IF array::len($handed) > 0 { RETURN false; };
        LET $named = fn::wp012_model_lane_navigation_naming_rows($artifact, 'message', 'payload_ref', $body.artifact_ref);
        IF array::len($named) = 0 {
            LET $artifact_run_id = $artifact.run_id;
            LET $damaged = SELECT VALUE id FROM model_lane_authority WHERE record_kind = 'message' AND run_id = $artifact_run_id
                AND owner_account_id = $artifact.owner_account_id AND actor_principal_id = $artifact.actor_principal_id
                AND authenticated_session_id = $artifact.authenticated_session_id AND access_space_id = $artifact.access_space_id
                AND workspace_id = $artifact.workspace_id AND $sound($this) != true;
            RETURN array::len($damaged) = 0;
        };
        LET $proves = |$message| {
            IF $plain($message) != true { RETURN false; };
            LET $source = encoding::json::decode($message.record_json).inner;
            RETURN $source.payload_ref = $body.artifact_ref AND $source.payload_sha256 = $body.artifact_sha256
                AND $source.payload_sha256 = $body.content_hash;
        };
        RETURN array::len((SELECT VALUE id FROM $named WHERE $proves($this) != true)) = 0;
    };
    RETURN array::concat($sources, (SELECT * FROM $artifacts WHERE $alone($this)));
};
DEFINE FUNCTION OVERWRITE fn::wp012_model_lane_navigation_artifact_alias($row: object, $context: object, $value: string, $wp012_original_resource: any, $wp012_original_grant: any, $wp012_original_session: any, $wp012_original_workspace: any, $wp012_original_capability: any, $wp012_original_action: any, $wp012_original_purpose: any, $wp012_original_subject_kind: any, $wp012_original_subject_id: any, $wp012_fences: any, $wp012_routing_original: any, $wp012_routing_prior: any, $wp012_routing_ack: any, $wp012_promotion_original: any, $navigation_selection: any, $run_attachment: any, $execution: any, $attempt: any, $outbox: any, $extra_events: any, $expected_claim: any, $has_expected_claim: any, $expected_revision: any, $run_id: any) {
    LET $row_run_id = $row.run_id;
    LET $artifacts = SELECT * FROM model_lane_authority WHERE record_kind = 'context_artifact'
        AND run_id = $row_run_id AND owner_account_id = $row.owner_account_id
        AND actor_principal_id = $row.actor_principal_id AND authenticated_session_id = $row.authenticated_session_id
        AND access_space_id = $row.access_space_id AND workspace_id = $row.workspace_id
        AND fn::wp012_model_lane_navigation_identity($this, $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id, $wp012_fences, $wp012_routing_original, $wp012_routing_prior, $wp012_routing_ack, $wp012_promotion_original, $navigation_selection, $run_attachment, $execution, $attempt, $outbox, $extra_events, $expected_claim, $has_expected_claim, $expected_revision, $run_id);
    LET $canonical = array::filter($artifacts, |$artifact| {
        LET $body = encoding::json::decode($artifact.record_json);
        RETURN $body.artifact_ref = $context.artifact_ref AND $body.artifact_sha256 = $context.artifact_sha256
            AND $body.content_hash = $context.content_hash;
    });
    IF array::len($canonical) != 1 { RETURN false; };
    LET $artifact = encoding::json::decode($canonical[0].record_json);
    RETURN $value IN [$artifact.artifact_ref, $artifact.artifact_binding_id, $artifact.artifact_manifest_ref,
        $artifact.artifact_payload_ref, $artifact.artifact_sha256, $artifact.content_hash];
};
DEFINE FUNCTION OVERWRITE fn::wp012_model_lane_navigation_child_match($row: object, $selection: object, $wp012_original_resource: any, $wp012_original_grant: any, $wp012_original_session: any, $wp012_original_workspace: any, $wp012_original_capability: any, $wp012_original_action: any, $wp012_original_purpose: any, $wp012_original_subject_kind: any, $wp012_original_subject_id: any, $wp012_fences: any, $wp012_routing_original: any, $wp012_routing_prior: any, $wp012_routing_ack: any, $wp012_promotion_original: any, $navigation_selection: any, $run_attachment: any, $execution: any, $attempt: any, $outbox: any, $extra_events: any, $expected_claim: any, $has_expected_claim: any, $expected_revision: any, $run_id: any) {
    IF $selection.lookup_kind = 'document_id' AND $row.record_kind NOT IN ['context_artifact', 'context_handoff'] {
        LET $row_run_id = $row.run_id;
        LET $messages = SELECT * FROM model_lane_authority WHERE record_kind = 'message'
            AND run_id = $row_run_id AND owner_account_id = $row.owner_account_id
            AND actor_principal_id = $row.actor_principal_id AND authenticated_session_id = $row.authenticated_session_id
            AND access_space_id = $row.access_space_id AND workspace_id = $row.workspace_id
            AND fn::wp012_model_lane_navigation_identity($this, $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id, $wp012_fences, $wp012_routing_original, $wp012_routing_prior, $wp012_routing_ack, $wp012_promotion_original, $navigation_selection, $run_attachment, $execution, $attempt, $outbox, $extra_events, $expected_claim, $has_expected_claim, $expected_revision, $run_id);
        LET $keep = |$message| {
            LET $source = encoding::json::decode($message.record_json);
            LET $binding = $source.crdt_authority_binding;
            RETURN $binding != NONE AND $binding != NULL AND $binding.workspace_id = $row.workspace_id
                AND $binding.document_id = $selection.lookup_ref
                AND fn::wp012_model_lane_navigation_document_read($row, $binding.document_id, $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id)
                AND ($row.record_kind != 'message' OR $row.id = $message.id)
                AND ($row.record_kind != 'lane' OR $row.aggregate_id = $source.inner.from_lane_id);
        };
        RETURN array::len((SELECT * FROM $messages WHERE $keep($this))) > 0;
    };
    LET $contexts = fn::wp012_model_lane_navigation_context_sources($row, $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id, $wp012_fences, $wp012_routing_original, $wp012_routing_prior, $wp012_routing_ack, $wp012_promotion_original, $navigation_selection, $run_attachment, $execution, $attempt, $outbox, $extra_events, $expected_claim, $has_expected_claim, $expected_revision, $run_id);
    -- The run's own bundle id stands in for that of a handoff only while no handoff of the run carries it.
    LET $row_run_id = $row.run_id;
    LET $own_bundle = IF $selection.artifact_ref = NONE OR $selection.context_bundle_id = NONE { false } ELSE {
        array::len((SELECT VALUE id FROM model_lane_authority WHERE record_kind = 'run' AND run_id = $row_run_id
            AND owner_account_id = $row.owner_account_id AND actor_principal_id = $row.actor_principal_id
            AND authenticated_session_id = $row.authenticated_session_id AND access_space_id = $row.access_space_id
            AND workspace_id = $row.workspace_id AND fn::wp012_model_lane_navigation_identity($this, $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id, $wp012_fences, $wp012_routing_original, $wp012_routing_prior, $wp012_routing_ack, $wp012_promotion_original, $navigation_selection, $run_attachment, $execution, $attempt, $outbox, $extra_events, $expected_claim, $has_expected_claim, $expected_revision, $run_id)
            AND encoding::json::decode(record_json).context_bundle_id = $selection.context_bundle_id)) = 1
        AND array::len(fn::wp012_model_lane_navigation_naming_rows($row, 'context_handoff', 'context_bundle_id', $selection.context_bundle_id)) = 0
    };
    LET $keep = |$context_row| {
        LET $context = encoding::json::decode($context_row.record_json);
        LET $body = encoding::json::decode($row.record_json);
        -- An artifact without a handoff brings along the messages that name it and their sending lanes.
        LET $named = IF $context_row.record_kind = 'context_artifact' AND $row.record_kind IN ['message', 'lane'] {
            fn::wp012_model_lane_navigation_naming_rows($context_row, 'message', 'payload_ref', $context.artifact_ref)
        } ELSE { [] };
        LET $linked = array::len((SELECT VALUE id FROM $named WHERE id = $row.id
            OR ($row.record_kind = 'lane' AND encoding::json::decode(record_json).inner.from_lane_id = $body.lane_id))) > 0;
        IF ($row.record_kind = 'context_handoff' AND $row.id != $context_row.id)
            OR ($row.record_kind = 'context_artifact' AND ($body.artifact_ref != $context.artifact_ref
                OR $body.artifact_sha256 != $context.artifact_sha256 OR $body.content_hash != $context.content_hash))
            OR ($row.record_kind = 'message' AND $body.inner.message_id != $context.source_message_id AND !$linked)
            OR ($row.record_kind = 'lane' AND $body.lane_id NOT IN [$context.source_lane_id, $context.downstream_lane_id] AND !$linked) { RETURN false; };
        IF ($selection.artifact_ref != NONE AND !fn::wp012_model_lane_navigation_artifact_alias($row, $context, $selection.artifact_ref, $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id, $wp012_fences, $wp012_routing_original, $wp012_routing_prior, $wp012_routing_ack, $wp012_promotion_original, $navigation_selection, $run_attachment, $execution, $attempt, $outbox, $extra_events, $expected_claim, $has_expected_claim, $expected_revision, $run_id))
            OR ($selection.context_bundle_id != NONE AND $context.context_bundle_id != $selection.context_bundle_id AND !$own_bundle) { RETURN false; };
        IF $selection.lookup_kind = 'context_bundle_id' { RETURN $context.context_bundle_id = $selection.lookup_ref; };
        IF $selection.lookup_kind = 'artifact_ref' { RETURN fn::wp012_model_lane_navigation_artifact_alias($row, $context, $selection.lookup_ref, $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id, $wp012_fences, $wp012_routing_original, $wp012_routing_prior, $wp012_routing_ack, $wp012_promotion_original, $navigation_selection, $run_attachment, $execution, $attempt, $outbox, $extra_events, $expected_claim, $has_expected_claim, $expected_revision, $run_id); };
        IF $selection.lookup_kind IN ['loom_block_id', 'loom_ref'] {
            LET $block = $selection.loom_block_id;
            RETURN array::len(($context.loom_refs ?? [])[WHERE block_id = $block AND workspace_id = $row.workspace_id]) > 0;
        };
        RETURN $selection.lookup_kind = 'document_id' AND $context.crdt_payload.document_id = $selection.lookup_ref;
    };
    RETURN array::len((SELECT * FROM $contexts WHERE $keep($this))) > 0;
};
-- A selector is an owner scalar or a canonical typed child. Opaque references
-- have no authority mapping and therefore select no row.
DEFINE FUNCTION OVERWRITE fn::wp012_model_lane_navigation_match($row: object, $selection: object, $wp012_original_resource: any, $wp012_original_grant: any, $wp012_original_session: any, $wp012_original_workspace: any, $wp012_original_capability: any, $wp012_original_action: any, $wp012_original_purpose: any, $wp012_original_subject_kind: any, $wp012_original_subject_id: any, $wp012_fences: any, $wp012_routing_original: any, $wp012_routing_prior: any, $wp012_routing_ack: any, $wp012_promotion_original: any, $navigation_selection: any, $run_attachment: any, $execution: any, $attempt: any, $outbox: any, $extra_events: any, $expected_claim: any, $has_expected_claim: any, $expected_revision: any, $run_id: any) {
    IF !fn::wp012_model_lane_navigation_identity($row, $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id, $wp012_fences, $wp012_routing_original, $wp012_routing_prior, $wp012_routing_ack, $wp012_promotion_original, $navigation_selection, $run_attachment, $execution, $attempt, $outbox, $extra_events, $expected_claim, $has_expected_claim, $expected_revision, $run_id)
        OR !type::is_string($selection.lookup_ref) OR string::trim($selection.lookup_ref) = ''
        OR ($selection.run_id != NONE AND $row.run_id != $selection.run_id) { RETURN false; };
    LET $record = encoding::json::decode($row.record_json);
    LET $body = IF $row.record_kind = 'message' { $record.inner } ELSE { $record };
    LET $kind = $selection.lookup_kind;
    LET $value = $selection.lookup_ref;
    IF $kind IN ['run_id', 'recovery', 'diagnostic_tier'] { RETURN $row.run_id = $value; };
    IF $kind = 'lane_id' { RETURN $row.record_kind = 'lane' AND $row.aggregate_id = $value; };
    IF $kind = 'message_id' { RETURN $row.record_kind = 'message' AND $row.aggregate_id = $value; };
    IF $kind = 'model_session_id' { RETURN $body.model_session_id = $value; };
    IF $kind = 'session_id' { RETURN $body.session_id = $value OR $body.coordinator_session_id = $value; };
    IF $kind IN ['wp_id', 'work_packet_id'] { RETURN $body.work_packet_id = $value; };
    IF $kind IN ['mt_id', 'micro_task_id'] { RETURN $body.micro_task_id = $value; };
    IF $kind = 'task_board_id' { RETURN $body.task_board_id = $value; };
    IF $kind = 'trace_id' { RETURN $body.trace_id = $value; };
    IF $kind = 'span_id' {
        RETURN $body.run_span_id = $value OR $body.lane_span_id = $value OR $body.message_span_id = $value
            OR $body.handoff_span_id = $value OR $body.span_id = $value
            OR $body.parent_span_id = $value OR $body.linked_span_contexts CONTAINS $value;
    };
    IF $kind = 'event_ledger_event_id' { RETURN $row.event_id = $value; };
    IF $kind = 'event_ledger_seq' { RETURN type::string($row.event_seq) = $value; };
    IF $kind = 'error_code' {
        RETURN ($row.record_kind = 'lane' AND $body.failstate_code = $value)
            OR ($row.record_kind = 'recovery_event' AND $body.error_code = $value)
            OR ($row.record_kind = 'context_handoff' AND $body.reason_code = $value
                AND array::len(array::filter(fn::wp012_model_lane_navigation_context_sources($row, $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id, $wp012_fences, $wp012_routing_original, $wp012_routing_prior, $wp012_routing_ack, $wp012_promotion_original, $navigation_selection, $run_attachment, $execution, $attempt, $outbox, $extra_events, $expected_claim, $has_expected_claim, $expected_revision, $run_id), |$context| { $context.id = $row.id; })) = 1);
    };
    -- The run's own bundle id matches only while no handoff of the run carries it, readable or not.
    IF $kind = 'context_bundle_id' AND $row.record_kind = 'run' {
        RETURN $body.context_bundle_id = $value
            AND array::len(fn::wp012_model_lane_navigation_naming_rows($row, 'context_handoff', 'context_bundle_id', $value)) = 0;
    };
    -- Every other match goes through a handoff or artifact row, which then matches itself.
    IF $kind IN ['context_bundle_id', 'artifact_ref'] AND $row.record_kind NOT IN ['context_artifact', 'context_handoff'] { RETURN false; };
    IF $kind IN ['context_bundle_id', 'artifact_ref', 'document_id'] {
        RETURN fn::wp012_model_lane_navigation_child_match($row, $selection, $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id, $wp012_fences, $wp012_routing_original, $wp012_routing_prior, $wp012_routing_ack, $wp012_promotion_original, $navigation_selection, $run_attachment, $execution, $attempt, $outbox, $extra_events, $expected_claim, $has_expected_claim, $expected_revision, $run_id);
    };
    -- Only a stored handoff names a Loom block. This comparison does not decide who may read the block: the
    -- reader (navigation_selected_source) reads the block itself before it counts such a run.
    IF $kind IN ['loom_block_id', 'loom_ref'] {
        IF $row.record_kind != 'context_handoff' OR !type::is_string($selection.loom_block_id)
            OR $selection.loom_block_id = '' { RETURN false; };
        RETURN fn::wp012_model_lane_navigation_child_match($row, $selection, $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id, $wp012_fences, $wp012_routing_original, $wp012_routing_prior, $wp012_routing_ack, $wp012_promotion_original, $navigation_selection, $run_attachment, $execution, $attempt, $outbox, $extra_events, $expected_claim, $has_expected_claim, $expected_revision, $run_id);
    };
    -- Only the run row names its pack. This comparison does not decide who may read the pack: the reader
    -- (navigation_selected_source) counts such a run only after its own memory pack was verified.
    -- A FEMS reference is this stored pack reference and nothing else.
    IF $kind IN ['memory_pack_ref', 'fems_ref'] { RETURN $row.record_kind = 'run' AND $body.memory_pack_ref = $value; };
    IF $kind = 'memory_pack_hash' { RETURN $row.record_kind = 'run' AND $body.memory_pack_hash = $value; };
    -- Only the stored binding of a run or lane; free text in a payload is never compared.
    IF $kind IN ['locus_ref', 'locus_binding_ref'] {
        RETURN $row.record_kind IN ['run', 'lane'] AND $body.locus_binding.locus_binding_ref = $value;
    };
    RETURN false;
};
DEFINE FUNCTION OVERWRITE fn::wp012_model_lane_navigation_selector($row: object, $selection: object, $wp012_original_resource: any, $wp012_original_grant: any, $wp012_original_session: any, $wp012_original_workspace: any, $wp012_original_capability: any, $wp012_original_action: any, $wp012_original_purpose: any, $wp012_original_subject_kind: any, $wp012_original_subject_id: any, $wp012_fences: any, $wp012_routing_original: any, $wp012_routing_prior: any, $wp012_routing_ack: any, $wp012_promotion_original: any, $navigation_selection: any, $run_attachment: any, $execution: any, $attempt: any, $outbox: any, $extra_events: any, $expected_claim: any, $has_expected_claim: any, $expected_revision: any, $run_id: any) {
    IF !fn::wp012_model_lane_navigation_identity($row, $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id, $wp012_fences, $wp012_routing_original, $wp012_routing_prior, $wp012_routing_ack, $wp012_promotion_original, $navigation_selection, $run_attachment, $execution, $attempt, $outbox, $extra_events, $expected_claim, $has_expected_claim, $expected_revision, $run_id) { RETURN false; };
    LET $contexts = IF $row.record_kind IN ['context_artifact', 'context_handoff'] {
        fn::wp012_model_lane_navigation_context_sources($row, $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id, $wp012_fences, $wp012_routing_original, $wp012_routing_prior, $wp012_routing_ack, $wp012_promotion_original, $navigation_selection, $run_attachment, $execution, $attempt, $outbox, $extra_events, $expected_claim, $has_expected_claim, $expected_revision, $run_id)
    } ELSE { [] };
    IF $row.record_kind IN ['context_artifact', 'context_handoff'] {
        LET $body = encoding::json::decode($row.record_json);
        IF array::len(array::filter($contexts, |$context| {
            LET $linked = encoding::json::decode($context.record_json);
            RETURN IF $row.record_kind = 'context_handoff' { $context.id = $row.id } ELSE {
                $linked.artifact_ref = $body.artifact_ref AND $linked.artifact_sha256 = $body.artifact_sha256
                    AND $linked.content_hash = $body.content_hash
            };
        })) = 0 { RETURN false; };
    };
    -- Without a handoff that carries the bundle id, only the run's own field selected the run: all its rows belong.
    LET $own_bundle = $selection.lookup_kind = 'context_bundle_id'
        AND array::len(fn::wp012_model_lane_navigation_naming_rows($row, 'context_handoff', 'context_bundle_id', $selection.lookup_ref)) = 0;
    IF !$own_bundle AND $selection.lookup_kind IN ['artifact_ref', 'context_bundle_id', 'document_id', 'loom_block_id', 'loom_ref']
        AND !fn::wp012_model_lane_navigation_child_match($row, $selection, $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id, $wp012_fences, $wp012_routing_original, $wp012_routing_prior, $wp012_routing_ack, $wp012_promotion_original, $navigation_selection, $run_attachment, $execution, $attempt, $outbox, $extra_events, $expected_claim, $has_expected_claim, $expected_revision, $run_id) { RETURN false; };
    -- Only the run of this row is asked for, one matching row is enough, and a row that is not linked is refused
    -- above: the match can read every message and handoff of a run, once for each row that is checked.
    LET $selected_run_id = $row.run_id;
    LET $runs = SELECT VALUE run_id FROM model_lane_authority
        WHERE run_id = $selected_run_id AND owner_account_id = $row.owner_account_id AND actor_principal_id = $row.actor_principal_id
        AND authenticated_session_id = $row.authenticated_session_id AND access_space_id = $row.access_space_id
        AND workspace_id = $row.workspace_id AND fn::wp012_model_lane_navigation_match($this, $selection, $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id, $wp012_fences, $wp012_routing_original, $wp012_routing_prior, $wp012_routing_ack, $wp012_promotion_original, $navigation_selection, $run_attachment, $execution, $attempt, $outbox, $extra_events, $expected_claim, $has_expected_claim, $expected_revision, $run_id)
        LIMIT 1;
    IF $row.run_id NOT IN $runs { RETURN false; };
    LET $record = encoding::json::decode($row.record_json);
    LET $body = IF $row.record_kind = 'message' { $record.inner } ELSE { $record };
    -- A run found only by the reason code of a handoff shows only the handoffs with that code.
    IF $selection.lookup_kind = 'error_code' AND $row.record_kind = 'context_handoff' AND $body.reason_code != $selection.lookup_ref {
        LET $row_run_id = $row.run_id;
        LET $coded_lanes = SELECT VALUE id FROM model_lane_authority WHERE record_kind = 'lane'
            AND run_id = $row_run_id AND owner_account_id = $row.owner_account_id
            AND actor_principal_id = $row.actor_principal_id AND authenticated_session_id = $row.authenticated_session_id
            AND access_space_id = $row.access_space_id AND workspace_id = $row.workspace_id
            AND fn::wp012_model_lane_navigation_match($this, $selection, $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id, $wp012_fences, $wp012_routing_original, $wp012_routing_prior, $wp012_routing_ack, $wp012_promotion_original, $navigation_selection, $run_attachment, $execution, $attempt, $outbox, $extra_events, $expected_claim, $has_expected_claim, $expected_revision, $run_id);
        LET $coded_events = SELECT VALUE id FROM model_lane_authority WHERE record_kind = 'recovery_event'
            AND run_id = $row_run_id AND owner_account_id = $row.owner_account_id
            AND actor_principal_id = $row.actor_principal_id AND authenticated_session_id = $row.authenticated_session_id
            AND access_space_id = $row.access_space_id AND workspace_id = $row.workspace_id
            AND fn::wp012_model_lane_navigation_match($this, $selection, $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id, $wp012_fences, $wp012_routing_original, $wp012_routing_prior, $wp012_routing_ack, $wp012_promotion_original, $navigation_selection, $run_attachment, $execution, $attempt, $outbox, $extra_events, $expected_claim, $has_expected_claim, $expected_revision, $run_id);
        IF array::len($coded_lanes) = 0 AND array::len($coded_events) = 0 { RETURN false; };
    };
    IF $selection.lookup_kind = 'diagnostic_tier' {
        IF $row.record_kind = 'diagnostic_tier' {
            RETURN ($selection.behavior_id = NONE OR $body.behavior_id = $selection.behavior_id)
                AND ($selection.tier = NONE OR $body.tier = $selection.tier);
        };
        IF $row.record_kind = 'mt_runtime_status' {
            RETURN $selection.micro_task_id = NONE OR $body.micro_task_id = $selection.micro_task_id;
        };
    };
    IF $selection.lookup_kind = 'trace_id' {
        IF $row.record_kind IN ['run', 'lane', 'message', 'context_handoff', 'recovery_event'] {
            IF $body.trace_id != $selection.lookup_ref { RETURN false; };
            IF $selection.span_id = NONE { RETURN true; };
            RETURN ($row.record_kind = 'run' AND $body.run_span_id = $selection.span_id)
                OR ($row.record_kind = 'lane' AND $body.lane_span_id = $selection.span_id)
                OR ($row.record_kind = 'message' AND ($body.message_span_id = $selection.span_id
                    OR $body.parent_span_id = $selection.span_id OR $body.linked_span_contexts CONTAINS $selection.span_id))
                OR ($row.record_kind = 'context_handoff' AND $body.handoff_span_id = $selection.span_id)
                OR ($row.record_kind = 'recovery_event' AND $body.span_id = $selection.span_id);
        };
    };
    IF $selection.lookup_kind = 'lane_id' {
        IF $row.record_kind = 'lane' { RETURN $row.aggregate_id = $selection.lookup_ref; };
        IF $row.record_kind = 'message' { RETURN $body.from_lane_id = $selection.lookup_ref OR ($body.to_lane.target_kind = 'lane' AND $body.to_lane.target_id = $selection.lookup_ref); };
        IF $row.record_kind IN ['recovery_checkpoint', 'recovery_event', 'lease'] { RETURN $body.lane_id = $selection.lookup_ref; };
    };
    IF $selection.lookup_kind = 'message_id' {
        IF $row.record_kind = 'lane' {
            LET $message_lookup_ref = $selection.lookup_ref;
            LET $messages = SELECT VALUE record_json FROM model_lane_authority
                WHERE record_kind = 'message' AND aggregate_id = $message_lookup_ref
                AND owner_account_id = $row.owner_account_id AND actor_principal_id = $row.actor_principal_id
                AND authenticated_session_id = $row.authenticated_session_id AND access_space_id = $row.access_space_id
                AND workspace_id = $row.workspace_id AND fn::wp012_model_lane_navigation_identity($this, $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id, $wp012_fences, $wp012_routing_original, $wp012_routing_prior, $wp012_routing_ack, $wp012_promotion_original, $navigation_selection, $run_attachment, $execution, $attempt, $outbox, $extra_events, $expected_claim, $has_expected_claim, $expected_revision, $run_id);
            IF array::len($messages) != 1 { RETURN false; };
            LET $message = encoding::json::decode($messages[0]).inner;
            RETURN $row.aggregate_id = $message.from_lane_id
                OR ($message.to_lane.target_kind = 'lane' AND $row.aggregate_id = $message.to_lane.target_id);
        };
        IF $row.record_kind = 'message' { RETURN $row.aggregate_id = $selection.lookup_ref; };
        IF $row.record_kind = 'context_handoff' { RETURN $body.source_message_id = $selection.lookup_ref; };
        IF $row.record_kind = 'context_artifact' {
            LET $message_lookup_ref = $selection.lookup_ref;
            LET $messages = SELECT * FROM model_lane_authority WHERE record_kind = 'message'
                AND aggregate_id = $message_lookup_ref AND run_id = $row.run_id
                AND owner_account_id = $row.owner_account_id AND actor_principal_id = $row.actor_principal_id
                AND authenticated_session_id = $row.authenticated_session_id AND access_space_id = $row.access_space_id
                AND workspace_id = $row.workspace_id AND fn::wp012_model_lane_navigation_identity($this, $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id, $wp012_fences, $wp012_routing_original, $wp012_routing_prior, $wp012_routing_ack, $wp012_promotion_original, $navigation_selection, $run_attachment, $execution, $attempt, $outbox, $extra_events, $expected_claim, $has_expected_claim, $expected_revision, $run_id);
            IF array::len($messages) != 1 { RETURN false; };
            LET $message = encoding::json::decode($messages[0].record_json).inner;
            -- Without a handoff only the reference and the hash together tie the artifact to the message.
            IF array::len(array::filter($contexts, |$context| { $context.id = $row.id; })) = 1 {
                RETURN $body.artifact_ref = $message.payload_ref AND $body.artifact_sha256 = $message.payload_sha256
                    AND $body.content_hash = $message.payload_sha256;
            };
            RETURN $body.artifact_ref = $message.payload_ref OR $body.artifact_payload_ref = $message.payload_ref
                OR $body.artifact_sha256 = $message.payload_sha256 OR $body.content_hash = $message.payload_sha256;
        };
    };
    RETURN true;
};

-- Narrow internal inputs are derived from immutable canonical JSON, not a
-- second authority. They are not navigation response DTOs or source hashes.
DEFINE FUNCTION OVERWRITE fn::wp012_model_lane_navigation_sender_lane($row: object) {
    IF $row.record_kind != 'message' { RETURN NONE; };
    LET $message = encoding::json::decode($row.record_json);
    IF $message.crdt_authority_binding = NONE OR $message.crdt_authority_binding = NULL { RETURN NONE; };
    LET $message_from_lane_id = $message.inner.from_lane_id;
    LET $lanes = SELECT * FROM model_lane_authority WHERE record_kind = 'lane'
        AND aggregate_id = $message_from_lane_id AND run_id = $row.run_id
        AND owner_account_id = $row.owner_account_id AND actor_principal_id = $row.actor_principal_id
        AND authenticated_session_id = $row.authenticated_session_id AND access_space_id = $row.access_space_id
        AND workspace_id = $row.workspace_id;
    IF array::len($lanes) != 1 { RETURN NONE; };
    RETURN $lanes[0];
};
DEFINE FUNCTION OVERWRITE fn::wp012_model_lane_navigation_message_lane_input($row: object) {
    IF $row.record_kind NOT IN ['message', 'lane'] { RETURN NONE; };
    LET $record = encoding::json::decode($row.record_json);
    LET $body = IF $row.record_kind = 'message' { $record.inner } ELSE { $record };
    LET $sender = fn::wp012_model_lane_navigation_sender_lane($row);
    LET $lane = IF $sender = NONE { NONE } ELSE { encoding::json::decode($sender.record_json) };
    LET $sender_input = IF $lane = NONE { NONE } ELSE {
        { lane: { source_kind: 'lane', lane_id: $lane.lane_id, run_id: $lane.run_id,
            session_id: $lane.session_id, model_session_id: $lane.model_session_id,
            trace_id: $lane.trace_id, kind: $lane.kind },
          event_id: $sender.event_id, event_seq: $sender.event_seq, ordering_seq: $sender.ordering_seq }
    };
    LET $input = IF $row.record_kind = 'message' {
        { source_kind: 'message', message_id: $body.message_id, run_id: $body.run_id,
          source_event_id: $row.event_id, source_event_seq: $row.event_seq,
          from_lane_id: $body.from_lane_id, to_lane: $body.to_lane, source_lane: $sender_input, kind: $body.kind,
          crdt_update_ref: $body.crdt_update_ref, crdt_base_snapshot_ref: $body.crdt_base_snapshot_ref,
          crdt_state_vector: $body.crdt_state_vector, crdt_proposal_ref: $body.crdt_proposal_ref,
          crdt_stale_base_ref: $body.crdt_stale_base_ref, binding: $record.crdt_authority_binding }
    } ELSE {
        { source_kind: 'lane', lane_id: $body.lane_id, run_id: $body.run_id,
          session_id: $body.session_id, model_session_id: $body.model_session_id,
          trace_id: $body.trace_id, kind: $body.kind, failstate_code: $body.failstate_code }
    };
    RETURN object::from_entries(array::filter(object::entries($input), |$entry| { $entry[1] != NONE AND $entry[1] != NULL }));
};
-- Derivation is independent of caller authorization so startup can backfill it.
-- Visibility separately requires every candidate's actual canonical child chain.
DEFINE FUNCTION OVERWRITE fn::wp012_model_lane_navigation_context_candidates($row: object) {
    IF $row.record_kind NOT IN ['context_handoff', 'context_artifact'] { RETURN []; };
    LET $body = encoding::json::decode($row.record_json);
    LET $row_run_id = $row.run_id;
    LET $handoffs = SELECT * FROM model_lane_authority WHERE record_kind = 'context_handoff'
        AND run_id = $row_run_id AND owner_account_id = $row.owner_account_id
        AND actor_principal_id = $row.actor_principal_id AND authenticated_session_id = $row.authenticated_session_id
        AND access_space_id = $row.access_space_id AND workspace_id = $row.workspace_id ORDER BY event_id ASC;
    RETURN array::filter($handoffs, |$handoff| {
        LET $context = encoding::json::decode($handoff.record_json);
        RETURN IF $row.record_kind = 'context_handoff' { $handoff.id = $row.id } ELSE {
            $context.artifact_ref = $body.artifact_ref AND $context.artifact_sha256 = $body.artifact_sha256
                AND $context.content_hash = $body.content_hash
        };
    });
};
DEFINE FUNCTION OVERWRITE fn::wp012_model_lane_navigation_context_message($row: object, $context: object) {
    LET $body = encoding::json::decode($context.record_json);
    LET $body_source_message_id = $body.source_message_id;
    LET $messages = SELECT * FROM model_lane_authority WHERE record_kind = 'message'
        AND aggregate_id = $body_source_message_id AND run_id = $row.run_id
        AND owner_account_id = $row.owner_account_id AND actor_principal_id = $row.actor_principal_id
        AND authenticated_session_id = $row.authenticated_session_id AND access_space_id = $row.access_space_id
        AND workspace_id = $row.workspace_id;
    IF array::len($messages) != 1 { RETURN NONE; };
    RETURN $messages[0];
};
DEFINE FUNCTION OVERWRITE fn::wp012_model_lane_navigation_without_sender($input: any) {
    IF $input = NONE { RETURN NONE; };
    RETURN object::from_entries(array::filter(object::entries($input), |$entry| { $entry[0] != 'source_lane' }));
};

DEFINE FUNCTION OVERWRITE fn::wp012_model_lane_navigation_source_input($row: object, $wp012_recovery_discovery_only: any) {
    IF $wp012_recovery_discovery_only = true { RETURN NONE; };
    IF $row.record_kind = 'run' {
        LET $body = encoding::json::decode($row.record_json);
        IF $body.failstate_code != NONE AND $body.failstate_code != NULL {
            RETURN { source_kind: 'run', run_id: $body.run_id, kind: 'run',
                source_event_id: $row.event_id, source_event_seq: $row.event_seq,
                memory_pack_ref: $body.memory_pack_ref, memory_pack_hash: $body.memory_pack_hash,
                failstate_code: $body.failstate_code };
        };
        RETURN { source_kind: 'run', run_id: $body.run_id, kind: 'run',
            source_event_id: $row.event_id, source_event_seq: $row.event_seq,
            memory_pack_ref: $body.memory_pack_ref, memory_pack_hash: $body.memory_pack_hash };
    };
    IF $row.record_kind = 'mt_runtime_status' {
        LET $body = encoding::json::decode($row.record_json);
        RETURN { source_kind: 'mt_runtime_status', kind: 'mt_runtime_status',
            mt_status_id: $body.mt_status_id, run_id: $body.run_id, micro_task_id: $body.micro_task_id,
            source_event_id: $row.event_id, source_event_seq: $row.event_seq };
    };
    -- DX-172-G02-D1: the stored input carries no sender lane; the read check derives it at
    -- read time (fn::wp012_model_lane_navigation_sender_lane) and the reader resolves the
    -- sender lane's canonical input under its own navigation grant.
    IF $row.record_kind = 'message' {
        LET $code = encoding::json::decode($row.record_json).inner.failstate_code;
        IF $code != NONE AND $code != NULL {
            RETURN object::extend(fn::wp012_model_lane_navigation_without_sender(fn::wp012_model_lane_navigation_message_lane_input($row)),
                { failstate_code: $code });
        };
    };
    IF $row.record_kind IN ['message', 'lane'] { RETURN fn::wp012_model_lane_navigation_without_sender(fn::wp012_model_lane_navigation_message_lane_input($row)); };
    IF $row.record_kind = 'recovery_event' {
        LET $body = encoding::json::decode($row.record_json);
        -- MT-172 batch-14: a recovery event without an error code serializes it as JSON null;
        -- navigation_source_input.error_code is option<string>, so an absent code is left out. A stored object
        -- drops a key that holds NONE and is then no longer equal to the derived one.
        LET $input = { source_kind: 'recovery_event', run_id: $row.run_id, kind: $row.record_kind };
        LET $coded = IF $body.error_code = NONE OR $body.error_code = NULL { $input }
            ELSE { object::extend($input, { error_code: $body.error_code }) };
        -- The declared field failstate_code carries the kind of the failure; the reader turns it into its code.
        RETURN IF $body.failure_kind = NONE OR $body.failure_kind = NULL { $coded }
            ELSE { object::extend($coded, { failstate_code: $body.failure_kind }) };
    };
    IF $row.record_kind NOT IN ['context_handoff', 'context_artifact'] { RETURN NONE; };
    LET $body = encoding::json::decode($row.record_json);
    -- A context row stores only what its own record says. The handoffs, messages and sender lanes it refers
    -- to are read by the reader through their own navigation_source_input; the read check requires all of them.
    IF $row.record_kind = 'context_handoff' {
        RETURN { source_kind: 'context_sources', run_id: $row.run_id, kind: $row.record_kind,
            context: { source_message_id: $body.source_message_id, artifact_ref: $body.artifact_ref,
                artifact_sha256: $body.artifact_sha256, content_hash: $body.content_hash,
                reason_code: $body.reason_code } };
    };
    RETURN { source_kind: 'context_sources', run_id: $row.run_id, kind: $row.record_kind,
        artifact: { source_kind: 'context_artifact', run_id: $body.run_id, artifact_binding_id: $body.artifact_binding_id,
          source_event_id: $row.event_id, source_event_seq: $row.event_seq,
          artifact_ref: $body.artifact_ref, artifact_manifest_ref: $body.artifact_manifest_ref,
          artifact_payload_ref: $body.artifact_payload_ref, artifact_sha256: $body.artifact_sha256,
          content_hash: $body.content_hash, payload_json: encoding::json::encode($body.payload_json) } };
};
DEFINE FUNCTION OVERWRITE fn::wp012_model_lane_navigation_source_input_access($row: object, $wp012_original_resource: any, $wp012_original_grant: any, $wp012_original_session: any, $wp012_original_workspace: any, $wp012_original_capability: any, $wp012_original_action: any, $wp012_original_purpose: any, $wp012_original_subject_kind: any, $wp012_original_subject_id: any, $wp012_fences: any, $wp012_recovery_discovery_only: any, $wp012_routing_original: any, $wp012_routing_prior: any, $wp012_routing_ack: any, $wp012_promotion_original: any, $navigation_selection: any, $run_attachment: any, $execution: any, $attempt: any, $outbox: any, $extra_events: any, $expected_claim: any, $has_expected_claim: any, $expected_revision: any, $run_id: any) {
    IF $row.navigation_source_input != fn::wp012_model_lane_navigation_source_input($row, $wp012_recovery_discovery_only)
        OR !fn::wp012_model_lane_navigation_selector($row, $navigation_selection, $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id, $wp012_fences, $wp012_routing_original, $wp012_routing_prior, $wp012_routing_ack, $wp012_promotion_original, $navigation_selection, $run_attachment, $execution, $attempt, $outbox, $extra_events, $expected_claim, $has_expected_claim, $expected_revision, $run_id) { RETURN false; };
    IF $row.record_kind = 'run' { RETURN fn::wp012_model_lane_navigation_identity($row, $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id, $wp012_fences, $wp012_routing_original, $wp012_routing_prior, $wp012_routing_ack, $wp012_promotion_original, $navigation_selection, $run_attachment, $execution, $attempt, $outbox, $extra_events, $expected_claim, $has_expected_claim, $expected_revision, $run_id); };
    IF $row.record_kind = 'mt_runtime_status' { RETURN fn::wp012_model_lane_navigation_identity($row, $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id, $wp012_fences, $wp012_routing_original, $wp012_routing_prior, $wp012_routing_ack, $wp012_promotion_original, $navigation_selection, $run_attachment, $execution, $attempt, $outbox, $extra_events, $expected_claim, $has_expected_claim, $expected_revision, $run_id); };
    IF $row.record_kind IN ['lane', 'recovery_event'] { RETURN true; };
    IF $row.record_kind IN ['context_handoff', 'context_artifact'] {
        LET $candidates = fn::wp012_model_lane_navigation_context_candidates($row);
        LET $authorized = fn::wp012_model_lane_navigation_context_sources($row, $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id, $wp012_fences, $wp012_routing_original, $wp012_routing_prior, $wp012_routing_ack, $wp012_promotion_original, $navigation_selection, $run_attachment, $execution, $attempt, $outbox, $extra_events, $expected_claim, $has_expected_claim, $expected_revision, $run_id);
        -- navigation_context_sources decides alone about an artifact that no handoff names.
        IF $row.record_kind = 'context_artifact' AND array::len($candidates) = 0 {
            RETURN array::len(array::filter($authorized, |$item| { $item.id = $row.id; })) = 1;
        };
        LET $keep = |$context| {
            -- A handoff whose stored input differs from its own record is hidden from the reader, so the row
            -- that depends on it must not be shown either.
            IF $context.navigation_source_input != fn::wp012_model_lane_navigation_source_input($context, $wp012_recovery_discovery_only) { RETURN false; };
            LET $message = fn::wp012_model_lane_navigation_context_message($row, $context);
            IF $message = NONE OR !fn::wp012_model_lane_navigation_identity($message, $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id, $wp012_fences, $wp012_routing_original, $wp012_routing_prior, $wp012_routing_ack, $wp012_promotion_original, $navigation_selection, $run_attachment, $execution, $attempt, $outbox, $extra_events, $expected_claim, $has_expected_claim, $expected_revision, $run_id) { RETURN false; };
            IF array::len(array::filter($authorized, |$item| { $item.id = $context.id; })) != 1 { RETURN false; };
            -- Without CRDT data the sending lane was checked with the handoff; the derived sender needs a binding.
            LET $crdt = encoding::json::decode($context.record_json).crdt_payload;
            IF $crdt = NONE OR $crdt = NULL { RETURN true; };
            LET $sender = fn::wp012_model_lane_navigation_sender_lane($message);
            RETURN $sender != NONE AND fn::wp012_model_lane_navigation_identity($sender, $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id, $wp012_fences, $wp012_routing_original, $wp012_routing_prior, $wp012_routing_ack, $wp012_promotion_original, $navigation_selection, $run_attachment, $execution, $attempt, $outbox, $extra_events, $expected_claim, $has_expected_claim, $expected_revision, $run_id);
        };
        -- Each handoff proves only its own message. An artifact is shown only while every other handoff and message of
        -- the run that names it is readable too, also one of another login of the account.
        LET $artifact_ref = IF $row.record_kind = 'context_artifact' { encoding::json::decode($row.record_json).artifact_ref } ELSE { NONE };
        LET $handed = IF $artifact_ref = NONE { [] } ELSE { fn::wp012_model_lane_navigation_naming_rows($row, 'context_handoff', 'artifact_ref', $artifact_ref) };
        LET $named = IF $artifact_ref = NONE { [] } ELSE { fn::wp012_model_lane_navigation_naming_rows($row, 'message', 'payload_ref', $artifact_ref) };
        LET $known = array::map($candidates, |$item| $item.id);
        LET $readable = |$message| {
            IF !fn::wp012_model_lane_navigation_identity($message, $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id, $wp012_fences, $wp012_routing_original, $wp012_routing_prior, $wp012_routing_ack, $wp012_promotion_original, $navigation_selection, $run_attachment, $execution, $attempt, $outbox, $extra_events, $expected_claim, $has_expected_claim, $expected_revision, $run_id)
                OR $message.navigation_source_input != fn::wp012_model_lane_navigation_source_input($message, false) { RETURN false; };
            LET $binding = encoding::json::decode($message.record_json).crdt_authority_binding;
            IF array::len(array::filter(object::keys($message.navigation_source_input), |$key| {
                $key IN ['crdt_update_ref', 'crdt_base_snapshot_ref', 'crdt_state_vector', 'crdt_proposal_ref', 'crdt_stale_base_ref'];
            })) = 0 { RETURN $binding = NONE OR $binding = NULL; };
            LET $sender = fn::wp012_model_lane_navigation_sender_lane($message);
            RETURN $binding != NONE AND $binding != NULL AND $binding.workspace_id = $message.workspace_id
                AND $sender != NONE AND fn::wp012_model_lane_navigation_identity($sender, $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id, $wp012_fences, $wp012_routing_original, $wp012_routing_prior, $wp012_routing_ack, $wp012_promotion_original, $navigation_selection, $run_attachment, $execution, $attempt, $outbox, $extra_events, $expected_claim, $has_expected_claim, $expected_revision, $run_id)
                AND fn::wp012_model_lane_navigation_document_read($message, $binding.document_id, $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id);
        };
        IF array::len((SELECT VALUE id FROM $handed WHERE id NOT IN $known)) > 0
            OR array::len((SELECT VALUE id FROM $named WHERE $readable($this) != true)) > 0 { RETURN false; };
        RETURN array::len($candidates) > 0 AND array::len((SELECT * FROM $candidates WHERE $keep($this))) = array::len($candidates);
    };
    LET $record = encoding::json::decode($row.record_json);
    LET $body = $record.inner;
    LET $has_crdt = ($body.crdt_update_ref != NONE AND $body.crdt_update_ref != NULL)
        OR ($body.crdt_base_snapshot_ref != NONE AND $body.crdt_base_snapshot_ref != NULL)
        OR ($body.crdt_state_vector != NONE AND $body.crdt_state_vector != NULL)
        OR ($body.crdt_proposal_ref != NONE AND $body.crdt_proposal_ref != NULL)
        OR ($body.crdt_stale_base_ref != NONE AND $body.crdt_stale_base_ref != NULL);
    LET $binding = $record.crdt_authority_binding;
    RETURN IF !$has_crdt { $binding = NONE OR $binding = NULL } ELSE {
        LET $sender = fn::wp012_model_lane_navigation_sender_lane($row);
        RETURN $binding != NONE AND $binding != NULL AND $binding.workspace_id = $row.workspace_id
            AND $sender != NONE AND fn::wp012_model_lane_navigation_identity($sender, $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id, $wp012_fences, $wp012_routing_original, $wp012_routing_prior, $wp012_routing_ack, $wp012_promotion_original, $navigation_selection, $run_attachment, $execution, $attempt, $outbox, $extra_events, $expected_claim, $has_expected_claim, $expected_revision, $run_id)
            AND fn::wp012_model_lane_navigation_document_read($row, $binding.document_id, $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id);
    };
};
DEFINE FIELD OVERWRITE navigation_source_input ON model_lane_authority TYPE option<object>
    VALUE fn::wp012_model_lane_navigation_source_input($this, $wp012_recovery_discovery_only)
    ASSERT $value = fn::wp012_model_lane_navigation_source_input($this, $wp012_recovery_discovery_only)
    PERMISSIONS FOR select WHERE $wp012_recovery_discovery_only != true AND ($wp012_original_purpose = 'navigation_read'
        AND fn::wp012_model_lane_navigation_source_input_access($this, $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id, $wp012_fences, $wp012_recovery_discovery_only, $wp012_routing_original, $wp012_routing_prior, $wp012_routing_ack, $wp012_promotion_original, $navigation_selection, $run_attachment, $execution, $attempt, $outbox, $extra_events, $expected_claim, $has_expected_claim, $expected_revision, $run_id));
DEFINE FIELD OVERWRITE navigation_source_input.source_kind ON model_lane_authority TYPE string PERMISSIONS FOR select WHERE $wp012_recovery_discovery_only != true FOR create, update FULL;
DEFINE FIELD OVERWRITE navigation_source_input.run_id ON model_lane_authority TYPE string PERMISSIONS FOR select WHERE $wp012_recovery_discovery_only != true FOR create, update FULL;
DEFINE FIELD OVERWRITE navigation_source_input.kind ON model_lane_authority TYPE string PERMISSIONS FOR select WHERE $wp012_recovery_discovery_only != true FOR create, update FULL;
DEFINE FIELD OVERWRITE navigation_source_input.failstate_code ON model_lane_authority TYPE option<string> PERMISSIONS FOR select WHERE $wp012_recovery_discovery_only != true FOR create, update FULL;
DEFINE FIELD OVERWRITE navigation_source_input.error_code ON model_lane_authority TYPE option<string> PERMISSIONS FOR select WHERE $wp012_recovery_discovery_only != true FOR create, update FULL;
DEFINE FIELD OVERWRITE navigation_source_input.source_event_id ON model_lane_authority TYPE option<string> PERMISSIONS FOR select WHERE $wp012_recovery_discovery_only != true FOR create, update FULL;
DEFINE FIELD OVERWRITE navigation_source_input.source_event_seq ON model_lane_authority TYPE option<int> PERMISSIONS FOR select WHERE $wp012_recovery_discovery_only != true FOR create, update FULL;
DEFINE FIELD OVERWRITE navigation_source_input.mt_status_id ON model_lane_authority TYPE option<string> PERMISSIONS FOR select WHERE $wp012_recovery_discovery_only != true FOR create, update FULL;
DEFINE FIELD OVERWRITE navigation_source_input.micro_task_id ON model_lane_authority TYPE option<string> PERMISSIONS FOR select WHERE $wp012_recovery_discovery_only != true FOR create, update FULL;
DEFINE FIELD OVERWRITE navigation_source_input.memory_pack_ref ON model_lane_authority TYPE option<string> PERMISSIONS FOR select WHERE $wp012_recovery_discovery_only != true FOR create, update FULL;
DEFINE FIELD OVERWRITE navigation_source_input.memory_pack_hash ON model_lane_authority TYPE option<string> PERMISSIONS FOR select WHERE $wp012_recovery_discovery_only != true FOR create, update FULL;
DEFINE FIELD OVERWRITE navigation_source_input.message_id ON model_lane_authority TYPE option<string> PERMISSIONS FOR select WHERE $wp012_recovery_discovery_only != true FOR create, update FULL;
DEFINE FIELD OVERWRITE navigation_source_input.from_lane_id ON model_lane_authority TYPE option<string> PERMISSIONS FOR select WHERE $wp012_recovery_discovery_only != true FOR create, update FULL;
DEFINE FIELD OVERWRITE navigation_source_input.to_lane ON model_lane_authority TYPE option<object> PERMISSIONS FOR select WHERE $wp012_recovery_discovery_only != true FOR create, update FULL;
DEFINE FIELD OVERWRITE navigation_source_input.to_lane.target_kind ON model_lane_authority TYPE 'lane' | 'broadcast' | 'coordinator' PERMISSIONS FOR select WHERE $wp012_recovery_discovery_only != true FOR create, update FULL;
DEFINE FIELD OVERWRITE navigation_source_input.to_lane.target_id ON model_lane_authority TYPE option<string> PERMISSIONS FOR select WHERE $wp012_recovery_discovery_only != true FOR create, update FULL;
DEFINE FIELD OVERWRITE navigation_source_input.source_lane ON model_lane_authority TYPE option<object> PERMISSIONS FOR select WHERE $wp012_recovery_discovery_only != true FOR create, update FULL;
DEFINE FIELD OVERWRITE navigation_source_input.source_lane.event_id ON model_lane_authority TYPE string PERMISSIONS FOR select WHERE $wp012_recovery_discovery_only != true FOR create, update FULL;
DEFINE FIELD OVERWRITE navigation_source_input.source_lane.event_seq ON model_lane_authority TYPE int PERMISSIONS FOR select WHERE $wp012_recovery_discovery_only != true FOR create, update FULL;
DEFINE FIELD OVERWRITE navigation_source_input.source_lane.ordering_seq ON model_lane_authority TYPE option<int> PERMISSIONS FOR select WHERE $wp012_recovery_discovery_only != true FOR create, update FULL;
DEFINE FIELD OVERWRITE navigation_source_input.source_lane.lane ON model_lane_authority TYPE object PERMISSIONS FOR select WHERE $wp012_recovery_discovery_only != true FOR create, update FULL;
DEFINE FIELD OVERWRITE navigation_source_input.source_lane.lane.source_kind ON model_lane_authority TYPE 'lane' PERMISSIONS FOR select WHERE $wp012_recovery_discovery_only != true FOR create, update FULL;
DEFINE FIELD OVERWRITE navigation_source_input.source_lane.lane.lane_id ON model_lane_authority TYPE string PERMISSIONS FOR select WHERE $wp012_recovery_discovery_only != true FOR create, update FULL;
DEFINE FIELD OVERWRITE navigation_source_input.source_lane.lane.run_id ON model_lane_authority TYPE string PERMISSIONS FOR select WHERE $wp012_recovery_discovery_only != true FOR create, update FULL;
DEFINE FIELD OVERWRITE navigation_source_input.source_lane.lane.session_id ON model_lane_authority TYPE string PERMISSIONS FOR select WHERE $wp012_recovery_discovery_only != true FOR create, update FULL;
DEFINE FIELD OVERWRITE navigation_source_input.source_lane.lane.model_session_id ON model_lane_authority TYPE string PERMISSIONS FOR select WHERE $wp012_recovery_discovery_only != true FOR create, update FULL;
DEFINE FIELD OVERWRITE navigation_source_input.source_lane.lane.trace_id ON model_lane_authority TYPE string PERMISSIONS FOR select WHERE $wp012_recovery_discovery_only != true FOR create, update FULL;
DEFINE FIELD OVERWRITE navigation_source_input.source_lane.lane.kind ON model_lane_authority TYPE string PERMISSIONS FOR select WHERE $wp012_recovery_discovery_only != true FOR create, update FULL;
DEFINE FIELD OVERWRITE navigation_source_input.lane_id ON model_lane_authority TYPE option<string> PERMISSIONS FOR select WHERE $wp012_recovery_discovery_only != true FOR create, update FULL;
DEFINE FIELD OVERWRITE navigation_source_input.session_id ON model_lane_authority TYPE option<string> PERMISSIONS FOR select WHERE $wp012_recovery_discovery_only != true FOR create, update FULL;
DEFINE FIELD OVERWRITE navigation_source_input.model_session_id ON model_lane_authority TYPE option<string> PERMISSIONS FOR select WHERE $wp012_recovery_discovery_only != true FOR create, update FULL;
DEFINE FIELD OVERWRITE navigation_source_input.trace_id ON model_lane_authority TYPE option<string> PERMISSIONS FOR select WHERE $wp012_recovery_discovery_only != true FOR create, update FULL;
DEFINE FIELD OVERWRITE navigation_source_input.crdt_update_ref ON model_lane_authority TYPE option<string> PERMISSIONS FOR select WHERE $wp012_recovery_discovery_only != true FOR create, update FULL;
DEFINE FIELD OVERWRITE navigation_source_input.crdt_base_snapshot_ref ON model_lane_authority TYPE option<string> PERMISSIONS FOR select WHERE $wp012_recovery_discovery_only != true FOR create, update FULL;
DEFINE FIELD OVERWRITE navigation_source_input.crdt_state_vector ON model_lane_authority TYPE option<string> PERMISSIONS FOR select WHERE $wp012_recovery_discovery_only != true FOR create, update FULL;
DEFINE FIELD OVERWRITE navigation_source_input.crdt_proposal_ref ON model_lane_authority TYPE option<string> PERMISSIONS FOR select WHERE $wp012_recovery_discovery_only != true FOR create, update FULL;
DEFINE FIELD OVERWRITE navigation_source_input.crdt_stale_base_ref ON model_lane_authority TYPE option<string> PERMISSIONS FOR select WHERE $wp012_recovery_discovery_only != true FOR create, update FULL;
-- Only the existing complete canonical binding is carried; its owning strict
-- serde decoder is reused under a bounded internal reader, not duplicated here.
DEFINE FIELD OVERWRITE navigation_source_input.binding ON model_lane_authority TYPE option<object> FLEXIBLE PERMISSIONS FOR select WHERE $wp012_recovery_discovery_only != true FOR create, update FULL;
DEFINE FIELD OVERWRITE navigation_source_input.artifact ON model_lane_authority TYPE option<object> PERMISSIONS FOR select WHERE $wp012_recovery_discovery_only != true FOR create, update FULL;
DEFINE FIELD OVERWRITE navigation_source_input.artifact.source_kind ON model_lane_authority TYPE string PERMISSIONS FOR select WHERE $wp012_recovery_discovery_only != true FOR create, update FULL;
DEFINE FIELD OVERWRITE navigation_source_input.artifact.run_id ON model_lane_authority TYPE string PERMISSIONS FOR select WHERE $wp012_recovery_discovery_only != true FOR create, update FULL;
DEFINE FIELD OVERWRITE navigation_source_input.artifact.artifact_binding_id ON model_lane_authority TYPE string PERMISSIONS FOR select WHERE $wp012_recovery_discovery_only != true FOR create, update FULL;
DEFINE FIELD OVERWRITE navigation_source_input.artifact.source_event_id ON model_lane_authority TYPE string PERMISSIONS FOR select WHERE $wp012_recovery_discovery_only != true FOR create, update FULL;
DEFINE FIELD OVERWRITE navigation_source_input.artifact.artifact_ref ON model_lane_authority TYPE string PERMISSIONS FOR select WHERE $wp012_recovery_discovery_only != true FOR create, update FULL;
DEFINE FIELD OVERWRITE navigation_source_input.artifact.artifact_manifest_ref ON model_lane_authority TYPE string PERMISSIONS FOR select WHERE $wp012_recovery_discovery_only != true FOR create, update FULL;
DEFINE FIELD OVERWRITE navigation_source_input.artifact.artifact_payload_ref ON model_lane_authority TYPE string PERMISSIONS FOR select WHERE $wp012_recovery_discovery_only != true FOR create, update FULL;
DEFINE FIELD OVERWRITE navigation_source_input.artifact.artifact_sha256 ON model_lane_authority TYPE string PERMISSIONS FOR select WHERE $wp012_recovery_discovery_only != true FOR create, update FULL;
DEFINE FIELD OVERWRITE navigation_source_input.artifact.content_hash ON model_lane_authority TYPE string PERMISSIONS FOR select WHERE $wp012_recovery_discovery_only != true FOR create, update FULL;
DEFINE FIELD OVERWRITE navigation_source_input.artifact.payload_json ON model_lane_authority TYPE string PERMISSIONS FOR select WHERE $wp012_recovery_discovery_only != true FOR create, update FULL;
DEFINE FIELD OVERWRITE navigation_source_input.artifact.source_event_seq ON model_lane_authority TYPE int PERMISSIONS FOR select WHERE $wp012_recovery_discovery_only != true FOR create, update FULL;
DEFINE FIELD OVERWRITE navigation_source_input.context ON model_lane_authority TYPE option<object> FLEXIBLE PERMISSIONS FOR select WHERE $wp012_recovery_discovery_only != true FOR create, update FULL;

DEFINE FIELD OVERWRITE navigation_source_input.inputs ON model_lane_authority TYPE option<array<object>> PERMISSIONS FOR select WHERE $wp012_recovery_discovery_only != true FOR create, update FULL;
DEFINE FIELD OVERWRITE navigation_source_input.inputs.*.context_event_id ON model_lane_authority TYPE string PERMISSIONS FOR select WHERE $wp012_recovery_discovery_only != true FOR create, update FULL;
DEFINE FIELD OVERWRITE navigation_source_input.inputs.*.context_event_seq ON model_lane_authority TYPE int PERMISSIONS FOR select WHERE $wp012_recovery_discovery_only != true FOR create, update FULL;
DEFINE FIELD OVERWRITE navigation_source_input.inputs.*.input ON model_lane_authority TYPE option<object> PERMISSIONS FOR select WHERE $wp012_recovery_discovery_only != true FOR create, update FULL;
DEFINE FIELD OVERWRITE navigation_source_input.inputs.*.input.source_kind ON model_lane_authority TYPE string PERMISSIONS FOR select WHERE $wp012_recovery_discovery_only != true FOR create, update FULL;
DEFINE FIELD OVERWRITE navigation_source_input.inputs.*.input.run_id ON model_lane_authority TYPE string PERMISSIONS FOR select WHERE $wp012_recovery_discovery_only != true FOR create, update FULL;
DEFINE FIELD OVERWRITE navigation_source_input.inputs.*.input.kind ON model_lane_authority TYPE string PERMISSIONS FOR select WHERE $wp012_recovery_discovery_only != true FOR create, update FULL;
DEFINE FIELD OVERWRITE navigation_source_input.inputs.*.input.source_event_id ON model_lane_authority TYPE option<string> PERMISSIONS FOR select WHERE $wp012_recovery_discovery_only != true FOR create, update FULL;
DEFINE FIELD OVERWRITE navigation_source_input.inputs.*.input.source_event_seq ON model_lane_authority TYPE option<int> PERMISSIONS FOR select WHERE $wp012_recovery_discovery_only != true FOR create, update FULL;
DEFINE FIELD OVERWRITE navigation_source_input.inputs.*.input.message_id ON model_lane_authority TYPE option<string> PERMISSIONS FOR select WHERE $wp012_recovery_discovery_only != true FOR create, update FULL;
DEFINE FIELD OVERWRITE navigation_source_input.inputs.*.input.from_lane_id ON model_lane_authority TYPE option<string> PERMISSIONS FOR select WHERE $wp012_recovery_discovery_only != true FOR create, update FULL;
DEFINE FIELD OVERWRITE navigation_source_input.inputs.*.input.to_lane ON model_lane_authority TYPE option<object> PERMISSIONS FOR select WHERE $wp012_recovery_discovery_only != true FOR create, update FULL;
DEFINE FIELD OVERWRITE navigation_source_input.inputs.*.input.to_lane.target_kind ON model_lane_authority TYPE 'lane' | 'broadcast' | 'coordinator' PERMISSIONS FOR select WHERE $wp012_recovery_discovery_only != true FOR create, update FULL;
DEFINE FIELD OVERWRITE navigation_source_input.inputs.*.input.to_lane.target_id ON model_lane_authority TYPE option<string> PERMISSIONS FOR select WHERE $wp012_recovery_discovery_only != true FOR create, update FULL;
DEFINE FIELD OVERWRITE navigation_source_input.inputs.*.input.source_lane ON model_lane_authority TYPE option<object> PERMISSIONS FOR select WHERE $wp012_recovery_discovery_only != true FOR create, update FULL;
DEFINE FIELD OVERWRITE navigation_source_input.inputs.*.input.source_lane.event_id ON model_lane_authority TYPE string PERMISSIONS FOR select WHERE $wp012_recovery_discovery_only != true FOR create, update FULL;
DEFINE FIELD OVERWRITE navigation_source_input.inputs.*.input.source_lane.event_seq ON model_lane_authority TYPE int PERMISSIONS FOR select WHERE $wp012_recovery_discovery_only != true FOR create, update FULL;
DEFINE FIELD OVERWRITE navigation_source_input.inputs.*.input.source_lane.ordering_seq ON model_lane_authority TYPE option<int> PERMISSIONS FOR select WHERE $wp012_recovery_discovery_only != true FOR create, update FULL;
DEFINE FIELD OVERWRITE navigation_source_input.inputs.*.input.source_lane.lane ON model_lane_authority TYPE object PERMISSIONS FOR select WHERE $wp012_recovery_discovery_only != true FOR create, update FULL;
DEFINE FIELD OVERWRITE navigation_source_input.inputs.*.input.source_lane.lane.source_kind ON model_lane_authority TYPE 'lane' PERMISSIONS FOR select WHERE $wp012_recovery_discovery_only != true FOR create, update FULL;
DEFINE FIELD OVERWRITE navigation_source_input.inputs.*.input.source_lane.lane.lane_id ON model_lane_authority TYPE string PERMISSIONS FOR select WHERE $wp012_recovery_discovery_only != true FOR create, update FULL;
DEFINE FIELD OVERWRITE navigation_source_input.inputs.*.input.source_lane.lane.run_id ON model_lane_authority TYPE string PERMISSIONS FOR select WHERE $wp012_recovery_discovery_only != true FOR create, update FULL;
DEFINE FIELD OVERWRITE navigation_source_input.inputs.*.input.source_lane.lane.session_id ON model_lane_authority TYPE string PERMISSIONS FOR select WHERE $wp012_recovery_discovery_only != true FOR create, update FULL;
DEFINE FIELD OVERWRITE navigation_source_input.inputs.*.input.source_lane.lane.model_session_id ON model_lane_authority TYPE string PERMISSIONS FOR select WHERE $wp012_recovery_discovery_only != true FOR create, update FULL;
DEFINE FIELD OVERWRITE navigation_source_input.inputs.*.input.source_lane.lane.trace_id ON model_lane_authority TYPE string PERMISSIONS FOR select WHERE $wp012_recovery_discovery_only != true FOR create, update FULL;
DEFINE FIELD OVERWRITE navigation_source_input.inputs.*.input.source_lane.lane.kind ON model_lane_authority TYPE string PERMISSIONS FOR select WHERE $wp012_recovery_discovery_only != true FOR create, update FULL;
DEFINE FIELD OVERWRITE navigation_source_input.inputs.*.input.lane_id ON model_lane_authority TYPE option<string> PERMISSIONS FOR select WHERE $wp012_recovery_discovery_only != true FOR create, update FULL;
DEFINE FIELD OVERWRITE navigation_source_input.inputs.*.input.session_id ON model_lane_authority TYPE option<string> PERMISSIONS FOR select WHERE $wp012_recovery_discovery_only != true FOR create, update FULL;
DEFINE FIELD OVERWRITE navigation_source_input.inputs.*.input.model_session_id ON model_lane_authority TYPE option<string> PERMISSIONS FOR select WHERE $wp012_recovery_discovery_only != true FOR create, update FULL;
DEFINE FIELD OVERWRITE navigation_source_input.inputs.*.input.trace_id ON model_lane_authority TYPE option<string> PERMISSIONS FOR select WHERE $wp012_recovery_discovery_only != true FOR create, update FULL;
DEFINE FIELD OVERWRITE navigation_source_input.inputs.*.input.crdt_update_ref ON model_lane_authority TYPE option<string> PERMISSIONS FOR select WHERE $wp012_recovery_discovery_only != true FOR create, update FULL;
DEFINE FIELD OVERWRITE navigation_source_input.inputs.*.input.crdt_base_snapshot_ref ON model_lane_authority TYPE option<string> PERMISSIONS FOR select WHERE $wp012_recovery_discovery_only != true FOR create, update FULL;
DEFINE FIELD OVERWRITE navigation_source_input.inputs.*.input.crdt_state_vector ON model_lane_authority TYPE option<string> PERMISSIONS FOR select WHERE $wp012_recovery_discovery_only != true FOR create, update FULL;
DEFINE FIELD OVERWRITE navigation_source_input.inputs.*.input.crdt_proposal_ref ON model_lane_authority TYPE option<string> PERMISSIONS FOR select WHERE $wp012_recovery_discovery_only != true FOR create, update FULL;
DEFINE FIELD OVERWRITE navigation_source_input.inputs.*.input.crdt_stale_base_ref ON model_lane_authority TYPE option<string> PERMISSIONS FOR select WHERE $wp012_recovery_discovery_only != true FOR create, update FULL;
DEFINE FIELD OVERWRITE navigation_source_input.inputs.*.input.binding ON model_lane_authority TYPE option<object> FLEXIBLE PERMISSIONS FOR select WHERE $wp012_recovery_discovery_only != true FOR create, update FULL;

-- Canonical selected messages determine the dependency set; query-local IDs
-- never supply provenance or expand the original workspace navigation envelope.
DEFINE FUNCTION OVERWRITE fn::wp012_model_lane_navigation_dependency_sources($scope: object, $wp012_original_resource: any, $wp012_original_grant: any, $wp012_original_session: any, $wp012_original_workspace: any, $wp012_original_capability: any, $wp012_original_action: any, $wp012_original_purpose: any, $wp012_original_subject_kind: any, $wp012_original_subject_id: any, $wp012_fences: any, $wp012_routing_original: any, $wp012_routing_prior: any, $wp012_routing_ack: any, $wp012_promotion_original: any, $navigation_selection: any, $run_attachment: any, $execution: any, $attempt: any, $outbox: any, $extra_events: any, $expected_claim: any, $has_expected_claim: any, $expected_revision: any, $run_id: any) {
    IF !fn::wp012_model_lane_original_operation($scope, $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id) OR $wp012_original_purpose != 'navigation_read'
        OR $navigation_selection = NONE { RETURN []; };
    LET $selected = SELECT * FROM model_lane_authority WHERE record_kind IN ['message', 'context_handoff', 'context_artifact']
        AND owner_account_id = $scope.owner_account_id AND actor_principal_id = $scope.actor_principal_id
        AND authenticated_session_id = $scope.authenticated_session_id AND access_space_id = $scope.access_space_id
        AND workspace_id = $scope.workspace_id AND fn::wp012_model_lane_navigation_selector($this, $navigation_selection, $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id, $wp012_fences, $wp012_routing_original, $wp012_routing_prior, $wp012_routing_ack, $wp012_promotion_original, $navigation_selection, $run_attachment, $execution, $attempt, $outbox, $extra_events, $expected_claim, $has_expected_claim, $expected_revision, $run_id)
        ORDER BY event_id ASC;
    LET $make = |$row| {
        IF $row.record_kind = 'message' { RETURN [$row]; };
        LET $contexts = fn::wp012_model_lane_navigation_context_sources($row, $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id, $wp012_fences, $wp012_routing_original, $wp012_routing_prior, $wp012_routing_ack, $wp012_promotion_original, $navigation_selection, $run_attachment, $execution, $attempt, $outbox, $extra_events, $expected_claim, $has_expected_claim, $expected_revision, $run_id);
        LET $candidates = fn::wp012_model_lane_navigation_context_candidates($row);
        LET $source = |$context| {
            IF array::len(array::filter($contexts, |$authorized| { $authorized.id = $context.id; })) != 1 { RETURN NONE; };
            LET $message = fn::wp012_model_lane_navigation_context_message($row, $context);
            RETURN IF $message != NONE AND fn::wp012_model_lane_navigation_identity($message, $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id, $wp012_fences, $wp012_routing_original, $wp012_routing_prior, $wp012_routing_ack, $wp012_promotion_original, $navigation_selection, $run_attachment, $execution, $attempt, $outbox, $extra_events, $expected_claim, $has_expected_claim, $expected_revision, $run_id) { $message } ELSE { NONE };
        };
        LET $messages = SELECT VALUE $source($this) FROM $candidates;
        RETURN array::filter($messages, |$message| { $message != NONE AND $message != NULL; });
    };
    LET $sources = SELECT VALUE $make($this) FROM $selected;
    RETURN array::flatten($sources);
};
DEFINE FUNCTION OVERWRITE fn::wp012_model_lane_navigation_document_read($scope: object, $document: string, $wp012_original_resource: any, $wp012_original_grant: any, $wp012_original_session: any, $wp012_original_workspace: any, $wp012_original_capability: any, $wp012_original_action: any, $wp012_original_purpose: any, $wp012_original_subject_kind: any, $wp012_original_subject_id: any) {
    LET $canonical = type::record('knowledge_rich_documents', $document);
    RETURN fn::wp012_model_lane_original_operation($scope, $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id) AND $wp012_original_purpose = 'navigation_read'
        AND record::exists($canonical) AND $canonical.workspace_id = type::record('workspaces', $scope.workspace_id)
        AND fn::mt120_document_access($document, $scope.workspace_id, 'read', 'fs.read');
};
DEFINE FUNCTION OVERWRITE fn::wp012_model_lane_navigation_memory_runs($scope: object, $selection: object, $wp012_original_resource: any, $wp012_original_grant: any, $wp012_original_session: any, $wp012_original_workspace: any, $wp012_original_capability: any, $wp012_original_action: any, $wp012_original_purpose: any, $wp012_original_subject_kind: any, $wp012_original_subject_id: any, $wp012_fences: any, $wp012_routing_original: any, $wp012_routing_prior: any, $wp012_routing_ack: any, $wp012_promotion_original: any, $navigation_selection: any, $run_attachment: any, $execution: any, $attempt: any, $outbox: any, $extra_events: any, $expected_claim: any, $has_expected_claim: any, $expected_revision: any, $run_id: any) {
    LET $wp012_navigation_memory_metadata_only = true;
    IF $wp012_original_purpose != 'navigation_read' OR $selection = NONE OR $selection != $navigation_selection
        OR !fn::wp012_model_lane_original_operation($scope, $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id) { RETURN []; };
    -- In a direct read the field permissions of navigation_read hide record_json, idempotency_key and
    -- search_terms, so the selector cannot decode the row here. Such a row shows navigation_source_input only
    -- when navigation_source_input_access has run the same selector on the complete row, for the selection that
    -- is compared with $navigation_selection above. All three hidden fields are required ones: a stored row that
    -- lacks record_json alone goes to the selector, which refuses it. In a permission nothing is hidden and the
    -- selector decides.
    LET $runs = SELECT run_id, event_id, event_seq, navigation_source_input AS input FROM model_lane_authority
        WHERE record_kind = 'run' AND owner_account_id = $scope.owner_account_id
        AND actor_principal_id = $scope.actor_principal_id AND authenticated_session_id = $scope.authenticated_session_id
        AND access_space_id = $scope.access_space_id AND workspace_id = $scope.workspace_id
        AND ((record_json = NONE AND idempotency_key = NONE AND search_terms = NONE AND navigation_source_input != NONE)
            OR fn::wp012_model_lane_navigation_selector($this, $selection, $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id, $wp012_fences, $wp012_routing_original, $wp012_routing_prior, $wp012_routing_ack, $wp012_promotion_original, $navigation_selection, $run_attachment, $execution, $attempt, $outbox, $extra_events, $expected_claim, $has_expected_claim, $expected_revision, $run_id))
        ORDER BY run_id ASC, event_id ASC, event_seq ASC;
    LET $candidates = array::filter($runs, |$run| {
        $run.input != NONE AND $run.input != NULL
            AND type::is_string($run.input.memory_pack_ref) AND string::trim($run.input.memory_pack_ref) != ''
            AND type::is_string($run.input.memory_pack_hash) AND string::trim($run.input.memory_pack_hash) != '';
    });
    IF !array::all(array::map($candidates, |$run| {
        $run.input.source_kind = 'run' AND $run.input.run_id = $run.run_id
            AND $run.input.source_event_id = $run.event_id AND $run.input.source_event_seq = $run.event_seq
            AND string::len($run.input.memory_pack_hash) = 64;
    })) { THROW 'ModelLane navigation canonical run MemoryPack input is malformed'; };
    RETURN array::map($candidates, |$run| { $run.input; });
};

DEFINE FUNCTION OVERWRITE fn::wp012_model_lane_navigation_memory_metadata_access($row: object, $wp012_original_resource: any, $wp012_original_grant: any, $wp012_original_session: any, $wp012_original_workspace: any, $wp012_original_capability: any, $wp012_original_action: any, $wp012_original_purpose: any, $wp012_original_subject_kind: any, $wp012_original_subject_id: any, $wp012_fences: any, $wp012_routing_original: any, $wp012_routing_prior: any, $wp012_routing_ack: any, $wp012_promotion_original: any, $navigation_selection: any, $run_attachment: any, $execution: any, $attempt: any, $outbox: any, $extra_events: any, $expected_claim: any, $has_expected_claim: any, $expected_revision: any, $run_id: any) {
    LET $wp012_navigation_memory_metadata_only = true;
    LET $scope = { owner_account_id: record::id($auth.account_id), actor_principal_id: record::id($auth.principal_id),
        authenticated_session_id: record::id($auth.id), access_space_id: record::id($auth.access_space_id),
        workspace_id: $wp012_original_workspace };
    IF $wp012_original_purpose != 'navigation_read' OR $row.workspace_id != type::record('workspaces', $scope.workspace_id)
        OR $row.pack_id != record::id($row.id) OR $row.navigation_memory_pack_id != $row.pack_id { RETURN false; };
    LET $runs = fn::wp012_model_lane_navigation_memory_runs($scope, $navigation_selection, $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id, $wp012_fences, $wp012_routing_original, $wp012_routing_prior, $wp012_routing_ack, $wp012_promotion_original, $navigation_selection, $run_attachment, $execution, $attempt, $outbox, $extra_events, $expected_claim, $has_expected_claim, $expected_revision, $run_id);
    RETURN array::len(array::filter($runs, |$run| {
        $run.memory_pack_ref = record::id($row.id) AND $run.memory_pack_hash = $row.navigation_memory_pack_hash;
    })) > 0;
};

DEFINE FUNCTION OVERWRITE fn::wp012_model_lane_navigation_memory_metadata($scope: object, $selection: object, $wp012_original_resource: any, $wp012_original_grant: any, $wp012_original_session: any, $wp012_original_workspace: any, $wp012_original_capability: any, $wp012_original_action: any, $wp012_original_purpose: any, $wp012_original_subject_kind: any, $wp012_original_subject_id: any, $wp012_fences: any, $wp012_routing_original: any, $wp012_routing_prior: any, $wp012_routing_ack: any, $wp012_promotion_original: any, $navigation_selection: any, $run_attachment: any, $execution: any, $attempt: any, $outbox: any, $extra_events: any, $expected_claim: any, $has_expected_claim: any, $expected_revision: any, $run_id: any) {
    LET $wp012_navigation_memory_metadata_only = true;
    LET $runs = fn::wp012_model_lane_navigation_memory_runs($scope, $selection, $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id, $wp012_fences, $wp012_routing_original, $wp012_routing_prior, $wp012_routing_ack, $wp012_promotion_original, $navigation_selection, $run_attachment, $execution, $attempt, $outbox, $extra_events, $expected_claim, $has_expected_claim, $expected_revision, $run_id);
    -- Rows are read outside the closures; inside array::map the operation parameters are absent.
    LET $keys = array::distinct(array::map($runs, |$run| { type::record('fems_memory_packs', $run.memory_pack_ref) }));
    LET $rows = SELECT id, pack_id, workspace_id, navigation_memory_pack_id,
        navigation_memory_pack_hash, navigation_memory_source_membership FROM $keys;
    LET $metadata = array::map($runs, |$run| {
        LET $packs = array::filter($rows, |$pack| {
            $pack.id = type::record('fems_memory_packs', $run.memory_pack_ref)
                AND $pack.pack_id = $run.memory_pack_ref AND $pack.navigation_memory_pack_id = $run.memory_pack_ref
                AND $pack.navigation_memory_pack_hash = $run.memory_pack_hash
                AND $pack.workspace_id = type::record('workspaces', $scope.workspace_id);
        });
        IF array::len($packs) = 0 { RETURN NONE; };
        IF array::len($packs) = 1 AND ($packs[0].navigation_memory_source_membership = NONE
            OR $packs[0].navigation_memory_source_membership = NULL) { RETURN NONE; };
        IF array::len($packs) != 1 OR !type::is_array($packs[0].navigation_memory_source_membership) {
            THROW 'ModelLane navigation persisted MemoryPack metadata differs from canonical run';
        };
        RETURN { run_id: $run.run_id, source_event_id: $run.source_event_id, source_event_seq: $run.source_event_seq,
            memory_pack_ref: $run.memory_pack_ref, memory_pack_hash: $run.memory_pack_hash,
            record_pack_id: record::id($packs[0].id), record_workspace_id: record::id($packs[0].workspace_id),
            source_membership: $packs[0].navigation_memory_source_membership, pack_record: $packs[0].id };
    });
    RETURN array::filter($metadata, |$row| { $row != NONE AND $row != NULL; });
};

DEFINE FUNCTION OVERWRITE fn::wp012_model_lane_navigation_memory_block_metadata_access($row: object, $wp012_original_resource: any, $wp012_original_grant: any, $wp012_original_session: any, $wp012_original_workspace: any, $wp012_original_capability: any, $wp012_original_action: any, $wp012_original_purpose: any, $wp012_original_subject_kind: any, $wp012_original_subject_id: any, $wp012_fences: any, $wp012_routing_original: any, $wp012_routing_prior: any, $wp012_routing_ack: any, $wp012_promotion_original: any, $navigation_selection: any, $run_attachment: any, $execution: any, $attempt: any, $outbox: any, $extra_events: any, $expected_claim: any, $has_expected_claim: any, $expected_revision: any, $run_id: any) {
    LET $wp012_navigation_memory_metadata_only = true;
    LET $scope = { owner_account_id: record::id($auth.account_id), actor_principal_id: record::id($auth.principal_id),
        authenticated_session_id: record::id($auth.id), access_space_id: record::id($auth.access_space_id), workspace_id: $wp012_original_workspace };
    IF $wp012_original_purpose != 'navigation_read' OR $navigation_selection = NONE
        OR !fn::wp012_model_lane_original_operation($scope, $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id)
        OR !type::is_string(record::id($row.id)) OR $row.id != type::record('blocks', record::id($row.id))
        OR !type::is_string(record::id($row.document_id)) OR $row.document_id != type::record('documents', record::id($row.document_id)) { RETURN false; };
    LET $row_document_id = $row.document_id;
    LET $documents = SELECT VALUE id FROM documents WHERE id = $row_document_id
        AND workspace_id = type::record('workspaces', $scope.workspace_id) LIMIT 2;
    IF array::len($documents) != 1 OR !fn::mt120_document_access(record::id($row.document_id), $scope.workspace_id, 'read', 'fs.read') { RETURN false; };
    LET $packs = fn::wp012_model_lane_navigation_memory_metadata($scope, $navigation_selection, $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id, $wp012_fences, $wp012_routing_original, $wp012_routing_prior, $wp012_routing_ack, $wp012_promotion_original, $navigation_selection, $run_attachment, $execution, $attempt, $outbox, $extra_events, $expected_claim, $has_expected_claim, $expected_revision, $run_id);
    LET $sources = array::flatten(array::map($packs, |$pack| { $pack.source_membership; }));
    RETURN array::len(array::filter($sources, |$source| {
        $source.kind = 'doc_block' AND type::is_string($source.id) AND $source.id = record::id($row.id);
    })) > 0;
};

DEFINE FUNCTION OVERWRITE fn::wp012_model_lane_navigation_memory_document_metadata_access($row: object, $wp012_original_resource: any, $wp012_original_grant: any, $wp012_original_session: any, $wp012_original_workspace: any, $wp012_original_capability: any, $wp012_original_action: any, $wp012_original_purpose: any, $wp012_original_subject_kind: any, $wp012_original_subject_id: any, $navigation_selection: any) {
    LET $wp012_navigation_memory_metadata_only = true;
    LET $scope = { owner_account_id: record::id($auth.account_id), actor_principal_id: record::id($auth.principal_id),
        authenticated_session_id: record::id($auth.id), access_space_id: record::id($auth.access_space_id), workspace_id: $wp012_original_workspace };
    IF $wp012_original_purpose != 'navigation_read' OR $navigation_selection = NONE
        OR !fn::wp012_model_lane_original_operation($scope, $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id)
        OR !type::is_string(record::id($row.id)) OR $row.id != type::record('documents', record::id($row.id))
        OR $row.workspace_id != type::record('workspaces', $scope.workspace_id) { RETURN false; };
    RETURN fn::mt120_document_access(record::id($row.id), $scope.workspace_id, 'read', 'fs.read');
};

DEFINE FUNCTION OVERWRITE fn::wp012_model_lane_navigation_memory_document_links($scope: object, $selection: object, $wp012_original_resource: any, $wp012_original_grant: any, $wp012_original_session: any, $wp012_original_workspace: any, $wp012_original_capability: any, $wp012_original_action: any, $wp012_original_purpose: any, $wp012_original_subject_kind: any, $wp012_original_subject_id: any, $wp012_fences: any, $wp012_routing_original: any, $wp012_routing_prior: any, $wp012_routing_ack: any, $wp012_promotion_original: any, $navigation_selection: any, $run_attachment: any, $execution: any, $attempt: any, $outbox: any, $extra_events: any, $expected_claim: any, $has_expected_claim: any, $expected_revision: any, $run_id: any) {
    LET $wp012_navigation_memory_metadata_only = true;
    IF $selection = NONE OR $selection != $navigation_selection OR $wp012_original_purpose != 'navigation_read'
        OR !fn::wp012_model_lane_original_operation($scope, $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id) { RETURN []; };
    LET $packs = fn::wp012_model_lane_navigation_memory_metadata($scope, $selection, $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id, $wp012_fences, $wp012_routing_original, $wp012_routing_prior, $wp012_routing_ack, $wp012_promotion_original, $navigation_selection, $run_attachment, $execution, $attempt, $outbox, $extra_events, $expected_claim, $has_expected_claim, $expected_revision, $run_id);
    LET $sources = array::flatten(array::map($packs, |$pack| { $pack.source_membership; }));
    LET $doc_sources = array::filter($sources, |$source| { $source.kind = 'doc_block' AND type::is_string($source.id) AND string::trim($source.id) != ''; });
    -- Rows are read outside the closures; inside array::map the operation parameters are absent.
    LET $block_keys = array::distinct(array::map($doc_sources, |$source| { type::record('blocks', $source.id) }));
    LET $block_rows = SELECT id, document_id, created_at, updated_at FROM $block_keys
        WHERE type::is_string(record::id(id)) AND type::is_string(record::id(document_id))
        AND document_id = type::record('documents', record::id(document_id));
    LET $document_keys = array::distinct(array::map($block_rows, |$block| { $block.document_id }));
    LET $document_rows = SELECT id, workspace_id FROM $document_keys
        WHERE type::is_string(record::id(id)) AND id = type::record('documents', record::id(id))
        AND workspace_id = type::record('workspaces', $scope.workspace_id)
        AND fn::mt120_document_access(record::id(id), $scope.workspace_id, 'read', 'fs.read');
    LET $resolved = array::filter(array::map($doc_sources, |$source| {
        LET $blocks = array::filter($block_rows, |$block| { record::id($block.id) = $source.id });
        IF array::len($blocks) != 1 OR $blocks[0].created_at = NONE OR $blocks[0].updated_at = NONE { RETURN NONE; };
        LET $documents = array::filter($document_rows, |$document| { $document.id = $blocks[0].document_id });
        IF array::len($documents) != 1 { RETURN NONE; };
        RETURN { source_id: $source.id, block_key: record::id($blocks[0].id), document_key: record::id($documents[0].id),
            created_at: $blocks[0].created_at, updated_at: $blocks[0].updated_at };
    }), |$link| { $link != NONE AND $link != NULL; });
    LET $canonical_links = array::distinct($resolved);
    RETURN SELECT source_id, block_key, document_key, created_at, updated_at FROM $canonical_links
        ORDER BY source_id ASC, block_key ASC, document_key ASC, created_at ASC, updated_at ASC;
};

DEFINE FUNCTION OVERWRITE fn::wp012_model_lane_navigation_memory_artifact_metadata_access($row: object, $wp012_original_resource: any, $wp012_original_grant: any, $wp012_original_session: any, $wp012_original_workspace: any, $wp012_original_capability: any, $wp012_original_action: any, $wp012_original_purpose: any, $wp012_original_subject_kind: any, $wp012_original_subject_id: any, $wp012_fences: any, $wp012_routing_original: any, $wp012_routing_prior: any, $wp012_routing_ack: any, $wp012_promotion_original: any, $navigation_selection: any, $run_attachment: any, $execution: any, $attempt: any, $outbox: any, $extra_events: any, $expected_claim: any, $has_expected_claim: any, $expected_revision: any, $run_id: any) {
    LET $wp012_navigation_memory_metadata_only = true;
    LET $scope = { owner_account_id: record::id($auth.account_id), actor_principal_id: record::id($auth.principal_id),
        authenticated_session_id: record::id($auth.id), access_space_id: record::id($auth.access_space_id), workspace_id: $wp012_original_workspace };
    IF $wp012_original_purpose != 'navigation_read' OR $navigation_selection = NONE
        OR !fn::wp012_model_lane_original_operation($scope, $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id) OR $row.workspace_external_id != $scope.workspace_id
        OR !fn::wp012_artifact_publication_association($row) { RETURN false; };
    LET $packs = fn::wp012_model_lane_navigation_memory_metadata($scope, $navigation_selection, $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id, $wp012_fences, $wp012_routing_original, $wp012_routing_prior, $wp012_routing_ack, $wp012_promotion_original, $navigation_selection, $run_attachment, $execution, $attempt, $outbox, $extra_events, $expected_claim, $has_expected_claim, $expected_revision, $run_id);
    LET $sources = array::flatten(array::map($packs, |$pack| { $pack.source_membership; }));
    RETURN array::len(array::filter($sources, |$source| {
        $source.kind = 'artifact' AND type::is_string($source.id) AND type::is_string($source.hash)
            AND $source.id = $row.artifact_id;
    })) > 0;
};

DEFINE FUNCTION OVERWRITE fn::wp012_model_lane_navigation_memory_artifact_metadata($scope: object, $selection: object, $wp012_original_resource: any, $wp012_original_grant: any, $wp012_original_session: any, $wp012_original_workspace: any, $wp012_original_capability: any, $wp012_original_action: any, $wp012_original_purpose: any, $wp012_original_subject_kind: any, $wp012_original_subject_id: any, $wp012_fences: any, $wp012_routing_original: any, $wp012_routing_prior: any, $wp012_routing_ack: any, $wp012_promotion_original: any, $navigation_selection: any, $run_attachment: any, $execution: any, $attempt: any, $outbox: any, $extra_events: any, $expected_claim: any, $has_expected_claim: any, $expected_revision: any, $run_id: any) {
    LET $wp012_navigation_memory_metadata_only = true;
    IF $selection = NONE OR $selection != $navigation_selection OR $wp012_original_purpose != 'navigation_read'
        OR !fn::wp012_model_lane_original_operation($scope, $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id) { RETURN []; };
    LET $packs = fn::wp012_model_lane_navigation_memory_metadata($scope, $selection, $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id, $wp012_fences, $wp012_routing_original, $wp012_routing_prior, $wp012_routing_ack, $wp012_promotion_original, $navigation_selection, $run_attachment, $execution, $attempt, $outbox, $extra_events, $expected_claim, $has_expected_claim, $expected_revision, $run_id);
    LET $sources = array::flatten(array::map($packs, |$pack| { $pack.source_membership; }));
    LET $artifacts = array::filter($sources, |$source| { $source.kind = 'artifact' AND type::is_string($source.id) AND type::is_string($source.hash); });
    -- Rows are read outside the closures; inside array::map the operation parameters are absent.
    LET $keys = array::distinct(array::map($artifacts, |$source| { type::record('artifact_publication', $source.id) }));
    LET $found = SELECT artifact_id, artifact_resource_id, workspace_external_id, workspace_resource_id,
        manifest_sha256, producer_operation_id, registration_version FROM $keys
        WHERE id = type::record('artifact_publication', artifact_id)
        AND workspace_external_id = $scope.workspace_id AND registration_version = 1;
    LET $rows = array::filter(array::map($artifacts, |$source| {
        LET $publications = array::filter($found, |$row| { $row.artifact_id = $source.id });
        IF array::len($publications) != 1 { RETURN NONE; };
        RETURN $publications[0];
    }), |$row| { $row != NONE AND $row != NULL; });
    LET $canonical = array::distinct($rows);
    RETURN SELECT artifact_id, artifact_resource_id, workspace_external_id, workspace_resource_id,
        manifest_sha256, producer_operation_id, registration_version FROM $canonical ORDER BY artifact_id ASC;
};

DEFINE FUNCTION OVERWRITE fn::wp012_model_lane_navigation_memory_artifact_publications($scope: object, $selection: object, $wp012_original_resource: any, $wp012_original_grant: any, $wp012_original_session: any, $wp012_original_workspace: any, $wp012_original_capability: any, $wp012_original_action: any, $wp012_original_purpose: any, $wp012_original_subject_kind: any, $wp012_original_subject_id: any, $wp012_fences: any, $wp012_routing_original: any, $wp012_routing_prior: any, $wp012_routing_ack: any, $wp012_promotion_original: any, $navigation_selection: any, $run_attachment: any, $execution: any, $attempt: any, $outbox: any, $extra_events: any, $expected_claim: any, $has_expected_claim: any, $expected_revision: any, $run_id: any) {
    LET $wp012_navigation_memory_metadata_only = true;
    LET $metadata = fn::wp012_model_lane_navigation_memory_artifact_metadata($scope, $selection, $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id, $wp012_fences, $wp012_routing_original, $wp012_routing_prior, $wp012_routing_ack, $wp012_promotion_original, $navigation_selection, $run_attachment, $execution, $attempt, $outbox, $extra_events, $expected_claim, $has_expected_claim, $expected_revision, $run_id);
    -- Rows are read outside the closures; inside array::map the operation parameters are absent.
    LET $packs = fn::wp012_model_lane_navigation_memory_metadata($scope, $selection, $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id, $wp012_fences, $wp012_routing_original, $wp012_routing_prior, $wp012_routing_ack, $wp012_promotion_original, $navigation_selection, $run_attachment, $execution, $attempt, $outbox, $extra_events, $expected_claim, $has_expected_claim, $expected_revision, $run_id);
    LET $sources = array::flatten(array::map($packs, |$pack| { $pack.source_membership; }));
    LET $keys = array::map($metadata, |$row| { type::record('artifact_publication', $row.artifact_id) });
    LET $found = SELECT artifact_id, artifact_resource_id, workspace_external_id, workspace_resource_id,
        manifest_json, manifest_sha256, producer_operation_id, registration_version FROM $keys
        WHERE workspace_external_id = $scope.workspace_id AND registration_version = 1
        AND fn::wp012_artifact_publication_full_read($this, $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id, $wp012_fences, $wp012_routing_original, $wp012_routing_prior, $wp012_routing_ack, $wp012_promotion_original, $navigation_selection, $run_attachment, $execution, $attempt, $outbox, $extra_events, $expected_claim, $has_expected_claim, $expected_revision, $run_id);
    LET $rows = array::filter(array::map($metadata, |$row| {
        LET $publications = array::filter($found, |$item| {
            $item.artifact_id = $row.artifact_id
                AND $item.artifact_resource_id = $row.artifact_resource_id AND $item.workspace_resource_id = $row.workspace_resource_id
                AND $item.manifest_sha256 = $row.manifest_sha256 AND $item.producer_operation_id = $row.producer_operation_id;
        });
        IF array::len($publications) = 0 { RETURN NONE; };
        IF array::len($publications) != 1 { THROW 'ModelLane navigation Artifact publication is ambiguous'; };
        LET $publication = $publications[0];
        LET $manifest = encoding::json::decode($publication.manifest_json);
        IF crypto::sha256($publication.manifest_json) != $publication.manifest_sha256 OR $manifest.artifact_id != $publication.artifact_id {
            THROW 'ModelLane navigation Artifact manifest differs from immutable registration';
        };
        IF array::len(array::filter($sources, |$source| {
            $source.kind = 'artifact' AND $source.id = $publication.artifact_id
                AND type::is_string($source.hash) AND $source.hash = $manifest.content_hash;
        })) = 0 { RETURN NONE; };
        RETURN $publication;
    }), |$row| { $row != NONE AND $row != NULL; });
    RETURN SELECT artifact_id, artifact_resource_id, workspace_external_id, workspace_resource_id,
        manifest_json, manifest_sha256, producer_operation_id, registration_version FROM $rows ORDER BY artifact_id ASC;
};

DEFINE FUNCTION OVERWRITE fn::wp012_model_lane_navigation_memory_raw_access($row: object, $scope: object, $selection: object, $wp012_original_resource: any, $wp012_original_grant: any, $wp012_original_session: any, $wp012_original_workspace: any, $wp012_original_capability: any, $wp012_original_action: any, $wp012_original_purpose: any, $wp012_original_subject_kind: any, $wp012_original_subject_id: any, $wp012_fences: any, $wp012_routing_original: any, $wp012_routing_prior: any, $wp012_routing_ack: any, $wp012_promotion_original: any, $navigation_selection: any, $run_attachment: any, $execution: any, $attempt: any, $outbox: any, $extra_events: any, $expected_claim: any, $has_expected_claim: any, $expected_revision: any, $run_id: any) {
    IF $selection != $navigation_selection OR !fn::wp012_model_lane_navigation_memory_metadata_access($row, $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id, $wp012_fences, $wp012_routing_original, $wp012_routing_prior, $wp012_routing_ack, $wp012_promotion_original, $navigation_selection, $run_attachment, $execution, $attempt, $outbox, $extra_events, $expected_claim, $has_expected_claim, $expected_revision, $run_id)
        OR $row.workspace_id != type::record('workspaces', $scope.workspace_id)
        OR !fn::wp012_model_lane_original_operation($scope, $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id)
        OR !fn::mt109_has_grant('memory_pack', $scope.workspace_id, 'read', 'memory.read')
        OR !type::is_array($row.navigation_memory_source_membership) { RETURN false; };
    LET $links = fn::wp012_model_lane_navigation_memory_document_links($scope, $selection, $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id, $wp012_fences, $wp012_routing_original, $wp012_routing_prior, $wp012_routing_ack, $wp012_promotion_original, $navigation_selection, $run_attachment, $execution, $attempt, $outbox, $extra_events, $expected_claim, $has_expected_claim, $expected_revision, $run_id);
    LET $artifacts = fn::wp012_model_lane_navigation_memory_artifact_publications($scope, $selection, $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id, $wp012_fences, $wp012_routing_original, $wp012_routing_prior, $wp012_routing_ack, $wp012_promotion_original, $navigation_selection, $run_attachment, $execution, $attempt, $outbox, $extra_events, $expected_claim, $has_expected_claim, $expected_revision, $run_id);
    -- Rows are read outside the closures; inside array::map the operation parameters are absent.
    LET $readable = SELECT * FROM $links WHERE fn::mt120_document_access(document_key, $scope.workspace_id, 'read', 'fs.read');
    RETURN array::all(array::map($row.navigation_memory_source_membership, |$source| {
        IF $source.kind = 'doc_block' AND type::is_string($source.id) {
            RETURN array::len(array::filter($readable, |$link| {
                $link.source_id = $source.id AND $link.block_key = $source.id;
            })) > 0;
        };
        IF $source.kind = 'artifact' AND type::is_string($source.id) AND type::is_string($source.hash) {
            RETURN array::len(array::filter($artifacts, |$artifact| {
                $artifact.artifact_id = $source.id AND encoding::json::decode($artifact.manifest_json).content_hash = $source.hash;
            })) = 1;
        };
        -- Other source adapters remain unresolved.
        RETURN false;
    }));
};

DEFINE FUNCTION OVERWRITE fn::wp012_model_lane_navigation_memory_packs($scope: object, $selection: object, $wp012_original_resource: any, $wp012_original_grant: any, $wp012_original_session: any, $wp012_original_workspace: any, $wp012_original_capability: any, $wp012_original_action: any, $wp012_original_purpose: any, $wp012_original_subject_kind: any, $wp012_original_subject_id: any, $wp012_fences: any, $wp012_routing_original: any, $wp012_routing_prior: any, $wp012_routing_ack: any, $wp012_promotion_original: any, $navigation_selection: any, $run_attachment: any, $execution: any, $attempt: any, $outbox: any, $extra_events: any, $expected_claim: any, $has_expected_claim: any, $expected_revision: any, $run_id: any) {
    -- Only for direct reads by the signed-in user. Never call this from a permission: there the pack field
    -- is not hidden, so this would return raw content the user may not read.
    LET $metadata = fn::wp012_model_lane_navigation_memory_metadata($scope, $selection, $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id, $wp012_fences, $wp012_routing_original, $wp012_routing_prior, $wp012_routing_ack, $wp012_promotion_original, $navigation_selection, $run_attachment, $execution, $attempt, $outbox, $extra_events, $expected_claim, $has_expected_claim, $expected_revision, $run_id);
    -- The field permission of pack needs the operation parameters; without them it would grant. Read it outside the closure.
    LET $keys = array::distinct(array::map($metadata, |$source| { $source.pack_record }));
    LET $rows = SELECT id, pack FROM $keys;
    RETURN array::map($metadata, |$source| {
        LET $raw = array::filter($rows, |$row| { $row.id = $source.pack_record });
        RETURN { run_id: $source.run_id, source_event_id: $source.source_event_id, source_event_seq: $source.source_event_seq,
            memory_pack_ref: $source.memory_pack_ref, memory_pack_hash: $source.memory_pack_hash,
            record_pack_id: $source.record_pack_id, record_workspace_id: $source.record_workspace_id,
            source_membership: $source.source_membership, pack: IF array::len($raw) = 1 { $raw[0].pack } ELSE { NONE } };
    });
};


DEFINE FUNCTION OVERWRITE fn::wp012_model_lane_navigation_consulted_grant($grant: object, $wp012_original_resource: any, $wp012_original_grant: any, $wp012_original_session: any, $wp012_original_workspace: any, $wp012_original_capability: any, $wp012_original_action: any, $wp012_original_purpose: any, $wp012_original_subject_kind: any, $wp012_original_subject_id: any, $wp012_fences: any, $wp012_routing_original: any, $wp012_routing_prior: any, $wp012_routing_ack: any, $wp012_promotion_original: any, $navigation_selection: any, $run_attachment: any, $execution: any, $attempt: any, $outbox: any, $extra_events: any, $expected_claim: any, $has_expected_claim: any, $expected_revision: any, $run_id: any) {
    LET $wp012_navigation_memory_metadata_only = true;
    IF $navigation_selection = NONE OR $wp012_original_purpose != 'navigation_read'
        OR $wp012_original_subject_kind != 'workspace' OR $wp012_original_action != 'read'
        OR $wp012_original_capability != 'model_lane.navigation.read' { RETURN false; };
    LET $scope = { owner_account_id: record::id($auth.account_id), actor_principal_id: record::id($auth.principal_id),
        authenticated_session_id: record::id($auth.id), access_space_id: record::id($auth.access_space_id),
        workspace_id: $wp012_original_workspace };
    IF !fn::wp012_model_lane_original_operation($scope, $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id) { RETURN false; };
    IF record::id($grant.id) = $wp012_original_grant {
        RETURN fn::wp012_model_lane_original_grant(type::record('protected_resources', $wp012_original_resource),
            $grant.id, 'model_lane.navigation.read', 'read');
    };
    LET $memory = fn::wp012_model_lane_navigation_memory_metadata($scope, $navigation_selection, $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id, $wp012_fences, $wp012_routing_original, $wp012_routing_prior, $wp012_routing_ack, $wp012_promotion_original, $navigation_selection, $run_attachment, $execution, $attempt, $outbox, $extra_events, $expected_claim, $has_expected_claim, $expected_revision, $run_id);
    LET $resource = $grant.resource_id;
    IF array::len($memory) > 0 AND $resource.resource_kind = 'memory_pack'
        AND $resource.external_resource_id = $scope.workspace_id AND $resource.lifecycle_state = 'active'
        AND $resource.owner_account_id = $auth.account_id AND $resource.access_space_id = $auth.access_space_id
        AND $resource.created_by_principal_id.status = 'enabled'
        AND fn::wp012_model_lane_original_grant($resource, $grant.id, 'memory.read', 'read') { RETURN true; };
    LET $artifact_publications = fn::wp012_model_lane_navigation_memory_artifact_metadata($scope, $navigation_selection, $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id, $wp012_fences, $wp012_routing_original, $wp012_routing_prior, $wp012_routing_ack, $wp012_promotion_original, $navigation_selection, $run_attachment, $execution, $attempt, $outbox, $extra_events, $expected_claim, $has_expected_claim, $expected_revision, $run_id);
    LET $by_artifact = |$publication| {
        RETURN $resource = type::record('protected_resources', $publication.artifact_resource_id)
            AND $resource.resource_kind = 'artifact' AND $resource.external_resource_id = $publication.artifact_id
            AND $resource.parent_resource_id = type::record('protected_resources', $publication.workspace_resource_id)
            AND $resource.owner_account_id = $auth.account_id AND $resource.access_space_id = $auth.access_space_id
            AND $resource.lifecycle_state = 'active' AND $resource.created_by_principal_id.status = 'enabled'
            AND $resource.parent_resource_id.resource_kind = 'workspace'
            AND $resource.parent_resource_id.external_resource_id = $scope.workspace_id
            AND $resource.parent_resource_id.lifecycle_state = 'active'
            AND $resource.parent_resource_id.owner_account_id = $auth.account_id
            AND $resource.parent_resource_id.access_space_id = $auth.access_space_id
            AND $resource.parent_resource_id.created_by_principal_id.status = 'enabled'
            AND $grant.policy_version >= $resource.parent_resource_id.policy_version
            AND fn::wp012_model_lane_original_grant($resource, $grant.id, 'artifact.read', 'read');
    };
    IF array::len((SELECT * FROM $artifact_publications WHERE $by_artifact($this))) > 0 { RETURN true; };
    LET $memory_links = fn::wp012_model_lane_navigation_memory_document_links($scope, $navigation_selection, $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id, $wp012_fences, $wp012_routing_original, $wp012_routing_prior, $wp012_routing_ack, $wp012_promotion_original, $navigation_selection, $run_attachment, $execution, $attempt, $outbox, $extra_events, $expected_claim, $has_expected_claim, $expected_revision, $run_id);
    LET $by_link = |$link| {
        LET $document = fn::wp012_model_lane_resource_domain($resource, $scope.workspace_id, 'rich_document', $link.document_key);
        LET $workspace = fn::wp012_model_lane_resource_domain($resource, $scope.workspace_id, 'workspace', $scope.workspace_id);
        RETURN ($document != NONE OR $workspace != NONE)
            AND fn::wp012_model_lane_original_grant($resource, $grant.id, 'fs.read', 'read');
    };
    IF array::len((SELECT * FROM $memory_links WHERE $by_link($this))) > 0 { RETURN true; };
    LET $sources = fn::wp012_model_lane_navigation_dependency_sources($scope, $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id, $wp012_fences, $wp012_routing_original, $wp012_routing_prior, $wp012_routing_ack, $wp012_promotion_original, $navigation_selection, $run_attachment, $execution, $attempt, $outbox, $extra_events, $expected_claim, $has_expected_claim, $expected_revision, $run_id);
    LET $by_source = |$source| {
        IF $source.record_json = NONE { RETURN false; };
        LET $binding = encoding::json::decode($source.record_json).crdt_authority_binding;
        IF $binding = NONE OR $binding.workspace_id != $scope.workspace_id
            OR !fn::wp012_model_lane_navigation_document_read($scope, $binding.document_id, $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id) { RETURN false; };
        LET $resource = $grant.resource_id;
        LET $document = fn::wp012_model_lane_resource_domain($resource, $scope.workspace_id, 'rich_document', $binding.document_id);
        RETURN (($document != NONE AND $resource.resource_kind = 'rich_document')
                OR ($resource.resource_kind = 'workspace'
                    AND $resource = type::record('protected_resources', $wp012_original_resource)
                    AND $resource.external_resource_id = $scope.workspace_id))
            AND fn::wp012_model_lane_original_grant($resource, $grant.id, 'fs.read', 'read');
    };
    RETURN array::len((SELECT * FROM $sources WHERE $by_source($this))) > 0;
};

-- Historical dependency reads retain the original navigation envelope and
-- exact canonical source binding. No current admission/fence is acquired.
DEFINE FUNCTION OVERWRITE fn::wp012_model_lane_navigation_crdt_dependency($row: object, $kind: string, $wp012_original_resource: any, $wp012_original_grant: any, $wp012_original_session: any, $wp012_original_workspace: any, $wp012_original_capability: any, $wp012_original_action: any, $wp012_original_purpose: any, $wp012_original_subject_kind: any, $wp012_original_subject_id: any, $wp012_fences: any, $wp012_routing_original: any, $wp012_routing_prior: any, $wp012_routing_ack: any, $wp012_promotion_original: any, $navigation_selection: any, $run_attachment: any, $execution: any, $attempt: any, $outbox: any, $extra_events: any, $expected_claim: any, $has_expected_claim: any, $expected_revision: any, $run_id: any) {
    IF !fn::wp012_model_lane_original_operation($row, $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id) OR $wp012_original_purpose != 'navigation_read' { RETURN false; };
    LET $sources = fn::wp012_model_lane_navigation_dependency_sources($row, $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id, $wp012_fences, $wp012_routing_original, $wp012_routing_prior, $wp012_routing_ack, $wp012_promotion_original, $navigation_selection, $run_attachment, $execution, $attempt, $outbox, $extra_events, $expected_claim, $has_expected_claim, $expected_revision, $run_id);
    FOR $source IN $sources {
        IF $source.record_json = NONE { CONTINUE; };
        LET $binding = encoding::json::decode($source.record_json).crdt_authority_binding;
        IF $binding = NONE OR $binding = NULL OR $binding.workspace_id != $row.workspace_id
            OR !fn::wp012_model_lane_navigation_document_read($row, $binding.document_id, $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id) { CONTINUE; };
        IF $kind = 'lease' {
            IF $row.lease_id = $binding.lease_id AND fn::wp012_model_lane_crdt_lease_identity($row)
                AND (($row.scope_kind = 'workspace' AND $row.scope_id = $row.workspace_id)
                    OR ($row.scope_kind = 'document' AND $row.document_id = $binding.document_id
                        AND $row.crdt_document_id = $binding.crdt_document_id AND $row.scope_id = $binding.crdt_document_id)) { RETURN true; };
            CONTINUE;
        };
        IF $row.document_id != $binding.document_id OR $row.crdt_document_id != $binding.crdt_document_id { CONTINUE; };
        IF $kind = 'update' {
            IF $row.update_seq <= $binding.update_seq AND fn::wp012_model_lane_crdt_document_identity($row, false) { RETURN true; };
            CONTINUE;
        };
        IF $kind = 'snapshot' {
            IF $row.covered_update_seq <= $binding.update_seq AND fn::wp012_model_lane_crdt_document_identity($row, true) { RETURN true; };
            CONTINUE;
        };
        IF $kind = 'proposal' AND $binding.crdt_proposal_ref = string::concat('crdt-proposal://', $row.proposal_id)
            AND fn::wp012_model_lane_proposal_identity($row) { RETURN true; };
    };
    RETURN false;
};
DEFINE FUNCTION OVERWRITE fn::wp012_model_lane_navigation_crdt_receipt($row: object, $wp012_original_resource: any, $wp012_original_grant: any, $wp012_original_session: any, $wp012_original_workspace: any, $wp012_original_capability: any, $wp012_original_action: any, $wp012_original_purpose: any, $wp012_original_subject_kind: any, $wp012_original_subject_id: any, $wp012_fences: any, $wp012_routing_original: any, $wp012_routing_prior: any, $wp012_routing_ack: any, $wp012_promotion_original: any, $navigation_selection: any, $run_attachment: any, $execution: any, $attempt: any, $outbox: any, $extra_events: any, $expected_claim: any, $has_expected_claim: any, $expected_revision: any, $run_id: any) {
    IF !fn::wp012_model_lane_original_operation($row, $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id) OR $wp012_original_purpose != 'navigation_read'
        OR $row.event_version != 'kernel_event_v1' OR $row.event_id != record::id($row.id)
        OR $row.authority_session_id != $auth.id OR $row.wsids != [$row.workspace_id]
        OR crypto::sha256(encoding::json::encode($row.payload)) != $row.payload_hash { RETURN false; };
    IF $row.aggregate_type = 'knowledge_crdt_document' {
        IF $row.source_component != 'model_lane_crdt'
            OR $row.event_type NOT IN ['KNOWLEDGE_CRDT_UPDATE_RECORDED', 'KNOWLEDGE_CRDT_SNAPSHOT_RECORDED'] { RETURN false; };
        LET $snapshot = $row.event_type = 'KNOWLEDGE_CRDT_SNAPSHOT_RECORDED';
        LET $kind = IF $snapshot { 'crdt_snapshot' } ELSE { 'crdt_update' };
        LET $identity = IF $snapshot { $row.payload.snapshot_id } ELSE { $row.payload.update_id };
        LET $key = crypto::sha256(array::join(['handshake.model-lane.authority.v1', $kind, $identity,
            $row.owner_account_id, $row.actor_principal_id, $row.authenticated_session_id,
            $row.access_space_id, $row.workspace_id], '\u0000'));
        LET $source = (SELECT * FROM ONLY type::record(IF $snapshot { 'kernel_crdt_snapshots' } ELSE { 'kernel_crdt_updates' }, $key));
        RETURN $source.event_ledger_event_id = $row.id
            AND fn::wp012_model_lane_navigation_crdt_dependency($source, IF $snapshot { 'snapshot' } ELSE { 'update' }, $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id, $wp012_fences, $wp012_routing_original, $wp012_routing_prior, $wp012_routing_ack, $wp012_promotion_original, $navigation_selection, $run_attachment, $execution, $attempt, $outbox, $extra_events, $expected_claim, $has_expected_claim, $expected_revision, $run_id);
    };
    LET $row_owner_account_id = $row.owner_account_id;
    LET $row_actor_principal_id = $row.actor_principal_id;
    LET $row_authenticated_session_id = $row.authenticated_session_id;
    IF $row.aggregate_type = 'knowledge_crdt_lease' {
        LET $leases = SELECT * FROM knowledge_crdt_agent_lane_leases
            WHERE owner_account_id = $row_owner_account_id AND actor_principal_id = $row_actor_principal_id
            AND authenticated_session_id = $row_authenticated_session_id AND access_space_id = $row.access_space_id
            AND workspace_id = $row.workspace_id AND (recorded_event_id = $row.id OR last_transition_event_id = $row.id);
        RETURN array::len($leases) = 1 AND fn::wp012_model_lane_navigation_crdt_dependency($leases[0], 'lease', $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id, $wp012_fences, $wp012_routing_original, $wp012_routing_prior, $wp012_routing_ack, $wp012_promotion_original, $navigation_selection, $run_attachment, $execution, $attempt, $outbox, $extra_events, $expected_claim, $has_expected_claim, $expected_revision, $run_id);
    };
    IF $row.aggregate_type NOT IN ['knowledge_crdt_ai_edit_proposal', 'knowledge_ai_edit_promotion'] { RETURN false; };
    LET $proposals = SELECT * FROM knowledge_crdt_ai_edit_proposals WHERE proposal_id = $row.aggregate_id
        AND owner_account_id = $row_owner_account_id AND actor_principal_id = $row_actor_principal_id
        AND authenticated_session_id = $row_authenticated_session_id AND access_space_id = $row.access_space_id
        AND workspace_id = $row.workspace_id;
    IF array::len($proposals) != 1 OR !fn::wp012_model_lane_navigation_crdt_dependency($proposals[0], 'proposal', $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id, $wp012_fences, $wp012_routing_original, $wp012_routing_prior, $wp012_routing_ack, $wp012_promotion_original, $navigation_selection, $run_attachment, $execution, $attempt, $outbox, $extra_events, $expected_claim, $has_expected_claim, $expected_revision, $run_id) { RETURN false; };
    LET $proposal = $proposals[0];
    IF $row.id NOT IN [$proposal.recorded_event_id, $proposal.decided_event_id, $proposal.applied_event_id,
        $proposal.promotion_requested_event_id, $proposal.promotion_accepted_event_id] { RETURN false; };
    IF $row.id != $proposal.applied_event_id { RETURN true; };
    LET $updates = SELECT * FROM kernel_crdt_updates WHERE update_id = $proposal.applied_update_id
        AND owner_account_id = $row_owner_account_id AND actor_principal_id = $row_actor_principal_id
        AND authenticated_session_id = $row_authenticated_session_id AND access_space_id = $row.access_space_id
        AND workspace_id = $row.workspace_id;
    RETURN array::len($updates) = 1 AND fn::wp012_model_lane_crdt_document_identity($updates[0], false)
        AND fn::wp012_model_lane_application_evidence($proposal, $updates[0], $row);
};
DEFINE FUNCTION OVERWRITE fn::wp012_model_lane_navigation_receipt_input_access($row: object, $wp012_original_resource: any, $wp012_original_grant: any, $wp012_original_session: any, $wp012_original_workspace: any, $wp012_original_capability: any, $wp012_original_action: any, $wp012_original_purpose: any, $wp012_original_subject_kind: any, $wp012_original_subject_id: any, $wp012_fences: any, $wp012_recovery_discovery_only: any, $wp012_routing_original: any, $wp012_routing_prior: any, $wp012_routing_ack: any, $wp012_promotion_original: any, $navigation_selection: any, $run_attachment: any, $execution: any, $attempt: any, $outbox: any, $extra_events: any, $expected_claim: any, $has_expected_claim: any, $expected_revision: any, $run_id: any) {
    RETURN $row.navigation_semantic_input != NONE
        AND $row.navigation_semantic_input = fn::wp012_navigation_receipt_semantics($row, $wp012_recovery_discovery_only)
        AND fn::wp012_model_lane_navigation_crdt_receipt($row, $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id, $wp012_fences, $wp012_routing_original, $wp012_routing_prior, $wp012_routing_ack, $wp012_promotion_original, $navigation_selection, $run_attachment, $execution, $attempt, $outbox, $extra_events, $expected_claim, $has_expected_claim, $expected_revision, $run_id);
};

DEFINE FIELD OVERWRITE grant_version ON TABLE resource_grants TYPE int ASSERT $value >= 1
    PERMISSIONS FOR select WHERE $wp012_original_purpose != 'navigation_read'
        OR ($wp012_navigation_memory_metadata_only != true
            AND fn::wp012_model_lane_navigation_consulted_grant($this, $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id, $wp012_fences, $wp012_routing_original, $wp012_routing_prior, $wp012_routing_ack, $wp012_promotion_original, $navigation_selection, $run_attachment, $execution, $attempt, $outbox, $extra_events, $expected_claim, $has_expected_claim, $expected_revision, $run_id));

-- Field restrictions run on the original row before output reduction. No raw
-- child bytes or hash evidence are projected under the workspace navigation grant.
DEFINE FIELD OVERWRITE payload_hash ON kernel_event_ledger TYPE string
    PERMISSIONS FOR select WHERE $wp012_recovery_discovery_only != true AND ($wp012_recovery_head_only != true AND (($wp012_original_purpose != 'navigation_read' OR ($this.source_component = 'model_lane_crdt' AND fn::wp012_model_lane_crdt_own_ledger_read($this, 'navigation_read', $wp012_original_workspace))) AND ($wp012_original_purpose != 'recovery_checkpoint_record' OR $this.aggregate_type IN ['run', 'lane', 'recovery_checkpoint', 'launch_admission_transition'])));
DEFINE FIELD OVERWRITE payload ON kernel_event_ledger TYPE object FLEXIBLE
    PERMISSIONS FOR select WHERE $wp012_recovery_discovery_only != true AND ($wp012_recovery_head_only != true AND ($wp012_original_purpose != 'navigation_read' AND ($wp012_original_purpose != 'recovery_checkpoint_record' OR $this.aggregate_type IN ['run', 'lane', 'recovery_checkpoint', 'launch_admission_transition'])));
DEFINE FIELD OVERWRITE payload.* ON kernel_event_ledger TYPE any
    PERMISSIONS FOR select WHERE $wp012_recovery_discovery_only != true AND ($wp012_recovery_head_only != true AND ($wp012_original_purpose != 'navigation_read' AND ($wp012_original_purpose != 'recovery_checkpoint_record' OR $this.aggregate_type IN ['run', 'lane', 'recovery_checkpoint', 'launch_admission_transition'])));

DEFINE FUNCTION OVERWRITE fn::wp012_model_lane_role_record_identity($row: object, $issuer: object) {
    IF $row.record_kind NOT IN ['role_evidence', 'validator_designation']
        OR $row.owner_account_id != $issuer.owner_account_id
        OR $row.actor_principal_id != $issuer.actor_principal_id
        OR $row.authenticated_session_id != $issuer.authenticated_session_id
        OR $row.access_space_id != $issuer.access_space_id OR $row.workspace_id != $issuer.workspace_id { RETURN false; };
    LET $record = encoding::json::decode($row.record_json);
    LET $body = IF $row.record_kind = 'role_evidence' { $record.body } ELSE { $record.request };
    LET $identity = IF $row.record_kind = 'role_evidence' { $body.action.idempotency_key } ELSE { $body.action.action_id };
    IF !type::is_string($identity) OR string::trim($identity) = ''
        OR $body.scope != $issuer OR $row.aggregate_id != $body.action.action_id
        OR $row.idempotency_key != $body.action.idempotency_key OR $row.run_id != $body.run.run_id
        OR record::id($row.id) != crypto::sha256(array::join([
            'handshake.model-lane.authority.v1', $row.record_kind, $identity,
            $issuer.owner_account_id, $issuer.actor_principal_id, $issuer.authenticated_session_id,
            $issuer.access_space_id, $issuer.workspace_id], '\u0000')) { RETURN false; };
    LET $ledger = $row.event_ledger_event_id;
    IF $ledger = NONE OR $row.event_id != record::id($ledger) OR $ledger.event_id != $row.event_id
        OR $row.event_seq <= 0 OR $row.event_seq != $ledger.event_sequence
        OR $row.transaction_seq != $row.event_seq OR $row.event_stream_version != 1
        OR $ledger.event_type != 'MODEL_LANE_AUTHORITY_RECORDED' OR $ledger.source_component != 'model_lane'
        OR $ledger.aggregate_type != $row.record_kind OR $ledger.aggregate_id != $row.aggregate_id
        OR $ledger.kernel_task_run_id != $row.run_id OR $ledger.idempotency_key != $row.event_id
        OR $ledger.actor_kind != 'principal' OR $ledger.actor_id != $issuer.actor_principal_id
        OR $ledger.owner_account_id != $issuer.owner_account_id
        OR $ledger.actor_principal_id != $issuer.actor_principal_id
        OR $ledger.authenticated_session_id != $issuer.authenticated_session_id
        OR $ledger.access_space_id != $issuer.access_space_id OR $ledger.workspace_id != $issuer.workspace_id
        OR $ledger.authority_session_id != type::record('authenticated_sessions', $issuer.authenticated_session_id)
        OR $ledger.wsids != [$issuer.workspace_id]
        OR $ledger.payload.record_kind != $row.record_kind OR $ledger.payload.run_id != $row.run_id
        OR $ledger.payload.event_stream_version != $row.event_stream_version
        OR $ledger.payload.event_payload_json != $row.record_json
        OR $ledger.payload_hash != crypto::sha256($row.record_json) { RETURN false; };
    IF $row.record_kind = 'role_evidence' {
        RETURN $record.event.event_id = $row.event_id AND $record.event.event_seq = $row.event_seq
            AND $record.event.transaction_seq = $row.transaction_seq
            AND $record.event.stream_id = $ledger.session_run_id
            AND $ledger.session_run_id = 'role-authority:' + $row.run_id;
    };
    RETURN $record.event_ledger_stream_id = $body.run.run_id AND $ledger.session_run_id = $body.run.run_id;
};

DEFINE FUNCTION OVERWRITE fn::wp012_model_lane_role_consumption_identity($row: object) {
    IF $row.record_kind != 'role_evidence_consumption' { RETURN false; };
    LET $body = encoding::json::decode($row.record_json);
    LET $scope = $body.issuer_scope;
    LET $operation = <string>$body.operation_id;
    LET $key = crypto::sha256(array::join(['handshake.model-lane.authority.v1',
        'role_evidence_consumption', $operation, $scope.owner_account_id, $scope.actor_principal_id,
        $scope.authenticated_session_id, $scope.access_space_id, $scope.workspace_id], '\u0000'));
    LET $ledger = $row.event_ledger_event_id;
    RETURN $body.schema_id = 'handshake.role-evidence-consumption@1'
        AND type::is_string($body.operation_id) AND string::is_uuid($operation)
        AND $row.aggregate_id = $operation AND $row.idempotency_key = $operation
        AND record::id($row.id) = $key AND $row.event_id = 'evt-' + $key
        AND $row.owner_account_id = $scope.owner_account_id AND $row.actor_principal_id = $scope.actor_principal_id
        AND $row.authenticated_session_id = $scope.authenticated_session_id
        AND $row.access_space_id = $scope.access_space_id AND $row.workspace_id = $scope.workspace_id
        AND $row.run_id = $body.run.run_id AND $row.event_seq > 0
        AND $row.transaction_seq = $row.event_seq AND $row.event_stream_version = 1
        AND $ledger != NONE AND record::id($ledger) = $row.event_id AND $ledger.event_id = $row.event_id
        AND $ledger.event_sequence = $row.event_seq AND $ledger.event_version = 'kernel_event_v1'
        AND $ledger.source_component = 'model_lane' AND $ledger.event_type = 'MODEL_LANE_AUTHORITY_RECORDED'
        AND $ledger.aggregate_type = $row.record_kind AND $ledger.aggregate_id = $operation
        AND $ledger.kernel_task_run_id = $row.run_id AND $ledger.idempotency_key = $row.event_id
        AND $ledger.actor_kind = 'principal' AND $ledger.actor_id = $scope.actor_principal_id
        AND $ledger.owner_account_id = $scope.owner_account_id AND $ledger.actor_principal_id = $scope.actor_principal_id
        AND $ledger.authenticated_session_id = $scope.authenticated_session_id
        AND $ledger.access_space_id = $scope.access_space_id AND $ledger.workspace_id = $scope.workspace_id
        AND $ledger.authority_session_id = type::record('authenticated_sessions', $scope.authenticated_session_id)
        AND $ledger.wsids = [$scope.workspace_id] AND $ledger.payload.record_kind = $row.record_kind
        AND $ledger.payload.run_id = $row.run_id AND $ledger.payload.event_stream_version = 1
        AND $ledger.payload.event_payload_json = $row.record_json
        AND $ledger.payload_hash = crypto::sha256($row.record_json);
};

DEFINE FUNCTION OVERWRITE fn::wp012_model_lane_role_read_authority($basis: object, $scope: object) {
    LET $authority_session = type::record('authenticated_sessions', $basis.session_id);
    LET $grant = type::record('resource_grants', $basis.grant_id);
    LET $resource = type::record('protected_resources', $basis.resource_id);
    RETURN $basis.action = 'read' AND $basis.capability_id = 'fs.read'
        AND $basis.session_id = $scope.authenticated_session_id AND fn::mt109_session_live($authority_session)
        AND record::id($authority_session.account_id) = $scope.owner_account_id
        AND record::id($authority_session.principal_id) = $scope.actor_principal_id
        AND record::id($authority_session.access_space_id) = $scope.access_space_id
        AND ($authority_session.delegated_capabilities CONTAINS '*' OR $authority_session.delegated_capabilities CONTAINS 'fs.read')
        AND ($authority_session.principal_id.delegated_capabilities CONTAINS '*' OR $authority_session.principal_id.delegated_capabilities CONTAINS 'fs.read')
        AND $resource.resource_kind = 'workspace' AND $resource.external_resource_id = $scope.workspace_id
        AND $resource.owner_account_id = $authority_session.account_id AND $resource.access_space_id = $authority_session.access_space_id
        AND $resource.lifecycle_state = 'active' AND $resource.created_by_principal_id.status = 'enabled'
        AND $grant.account_id = $authority_session.account_id AND $grant.principal_id = $authority_session.principal_id
        AND $grant.access_space_id = $authority_session.access_space_id AND $grant.resource_id = $resource
        AND $grant.status = 'active' AND $grant.revoked_at = NONE
        AND ($grant.expires_at = NONE OR $grant.expires_at > time::now())
        AND $grant.grant_version = $basis.grant_version AND $grant.delegation_chain = $authority_session.delegation_chain
        AND $grant.actions CONTAINS 'read' AND $grant.capability_ids CONTAINS 'fs.read'
        AND $resource.policy_version <= $grant.policy_version AND $grant.policy_version <= $authority_session.policy_version;
};

DEFINE FUNCTION OVERWRITE fn::wp012_model_lane_role_source_identity($row: object) {
    IF $row.record_kind NOT IN ['context_artifact', 'message', 'lane']
        OR !type::is_string($row.aggregate_id) OR string::trim($row.aggregate_id) = ''
        OR !type::is_string($row.run_id) OR string::trim($row.run_id) = ''
        OR !type::is_string($row.idempotency_key) OR string::trim($row.idempotency_key) = '' { RETURN false; };
    LET $key = crypto::sha256(array::join([
        'handshake.model-lane.authority.v1', $row.record_kind, $row.aggregate_id,
        $row.owner_account_id, $row.actor_principal_id, $row.authenticated_session_id,
        $row.access_space_id, $row.workspace_id], '\u0000'));
    IF record::id($row.id) != $key { RETURN false; };
    LET $ledger = $row.event_ledger_event_id;
    IF $ledger.authority_session_id != type::record('authenticated_sessions', $row.authenticated_session_id) { RETURN false; };
    IF $ledger = NONE OR $row.event_id != record::id($ledger)
        OR $ledger.event_id != $row.event_id OR $row.event_seq != $ledger.event_sequence
        OR $row.transaction_seq != $row.event_seq OR $row.event_stream_version != 1
        OR $ledger.source_component != 'model_lane'
        OR !($ledger.event_type = 'MODEL_LANE_AUTHORITY_RECORDED' OR ($row.record_kind = 'message' AND $ledger.event_type = 'MODEL_LANE_MESSAGE_RECORDED'))
        OR $ledger.aggregate_type != $row.record_kind OR $ledger.aggregate_id != $row.aggregate_id
        OR $ledger.kernel_task_run_id != $row.run_id OR $ledger.payload.record_kind != $row.record_kind
        OR $ledger.payload.run_id != $row.run_id OR $ledger.payload.event_stream_version != 1
        OR $ledger.owner_account_id != $row.owner_account_id OR $ledger.actor_principal_id != $row.actor_principal_id
        OR $ledger.authenticated_session_id != $row.authenticated_session_id OR $ledger.access_space_id != $row.access_space_id
        OR $ledger.workspace_id != $row.workspace_id
        OR crypto::sha256($ledger.payload.event_payload_json) != $ledger.payload_hash { RETURN false; };
    LET $payload = encoding::json::decode($ledger.payload.event_payload_json);
    LET $record = encoding::json::decode($row.record_json);
    LET $body = IF $row.record_kind = 'message' { $record.inner } ELSE { $record };
    RETURN $payload.dexterity_kernel = 'Dexterity' AND $payload.owner_account_id = $row.owner_account_id
        AND $payload.actor_principal_id = $row.actor_principal_id
        AND $payload.authenticated_session_id = $row.authenticated_session_id
        AND $payload.access_space_id = $row.access_space_id AND $payload.workspace_id = $row.workspace_id
        AND $payload.record = $record AND $body.run_id = $row.run_id
        AND type::is_string($body.event_ledger_stream_id) AND string::trim($body.event_ledger_stream_id) != ''
        AND $ledger.session_run_id = $body.event_ledger_stream_id;
};

DEFINE FUNCTION OVERWRITE fn::wp012_model_lane_role_read_authority_snapshot($expected: object, $basis: object, $scope: object) {
    IF $expected = NONE OR $expected.grant_id != type::record('resource_grants', $basis.grant_id)
        OR $expected.resource_id != type::record('protected_resources', $basis.resource_id)
        OR $expected.session_id != type::record('authenticated_sessions', $basis.session_id)
        OR $expected.grant_version != $basis.grant_version
        OR !fn::wp012_model_lane_role_read_authority($basis, $scope) { RETURN false; };
    LET $grant = $expected.grant_id;
    LET $authority_session = $expected.session_id;
    LET $current = {
        grant_id: $grant, resource_id: $grant.resource_id, account_id: $grant.account_id,
        principal_id: $grant.principal_id, actor_kind: $grant.principal_id.actor_kind,
        actor_id: $grant.principal_id.actor_id, session_id: $authority_session, access_space_id: $grant.access_space_id,
        grant_version: $grant.grant_version,
        policy_versions: [$grant.policy_version, $grant.resource_id.policy_version, $grant.account_id.policy_version,
            $grant.principal_id.policy_version, $grant.access_space_id.policy_version, $authority_session.policy_version],
        revocation_epochs: [$grant.account_id.revocation_epoch, $grant.principal_id.revocation_epoch,
            $grant.access_space_id.revocation_epoch, $authority_session.account_revocation_epoch,
            $authority_session.principal_revocation_epoch, $authority_session.space_revocation_epoch],
        actions: $grant.actions, capability_ids: $grant.capability_ids, delegation_chain: $grant.delegation_chain,
        session_capabilities: $authority_session.delegated_capabilities,
        principal_capabilities: $grant.principal_id.delegated_capabilities,
        capability_profile_id: $grant.principal_id.capability_profile_id,
        statuses: [$grant.status, $grant.resource_id.lifecycle_state, $grant.account_id.status,
            $grant.principal_id.status, $grant.access_space_id.status],
        resource_kind: $grant.resource_id.resource_kind, grant_expires_at: $grant.expires_at,
        session_expires_at: $authority_session.expires_at,
        administration_lifetime: $grant.resource_id.account_administration_lifetime
    };
    RETURN $current = $expected;
};

DEFINE FUNCTION OVERWRITE fn::wp012_model_lane_role_consumption_authority($body: object) {
    LET $owner = $body.issuer_scope;
    LET $child = $body.exact_consumer_scope;
    LET $authority_session = type::record('authenticated_sessions', $child.authenticated_session_id);
    IF $owner.owner_account_id != $child.owner_account_id OR $owner.access_space_id != $child.access_space_id
        OR $owner.workspace_id != $child.workspace_id
        OR $body.owner_read.resource_id != $body.child_read.resource_id
        OR $authority_session.parent_session_id != type::record('authenticated_sessions', $owner.authenticated_session_id)
        OR !($authority_session.ancestor_session_ids CONTAINS type::record('authenticated_sessions', $owner.authenticated_session_id))
        OR $body.producer.producer_registered_principal != $child.actor_principal_id
        OR !type::is_string($body.producer.producer_registration_ref) OR string::trim($body.producer.producer_registration_ref) = ''
        OR !type::is_string($body.producer.producer_instance_ref) OR string::trim($body.producer.producer_instance_ref) = ''
        OR $body.producer.producer_spawn_generation <= 0
        OR !fn::wp012_model_lane_role_read_authority($body.owner_read, $owner)
        OR !fn::wp012_model_lane_role_read_authority($body.child_read, $child) { RETURN false; };
    LET $edges = array::filter($authority_session.delegation_grant_edges, |$edge| {
        $edge.child_grant_id = type::record('resource_grants', $body.child_read.grant_id)
        AND $edge.parent_grant_id = type::record('resource_grants', $body.owner_read.grant_id)
    });
    IF array::len($edges) != 1 OR !string::starts_with($body.designation_ref, 'eventledger://validator-designation/') { RETURN false; };
    LET $designation_event = string::replace($body.designation_ref, 'eventledger://validator-designation/', '');
    LET $designations = SELECT * FROM model_lane_authority
        WHERE record_kind = 'validator_designation' AND event_id = $designation_event LIMIT 2;
    IF array::len($designations) != 1 OR !fn::wp012_model_lane_role_record_identity($designations[0], $owner) { RETURN false; };
    LET $designation = encoding::json::decode($designations[0].record_json).request;
    RETURN $designation.runner = $body.producer AND $designation.run = $body.run
        AND $designation.subject = $body.subject AND $designation.expected = $body.expected;
};

DEFINE FUNCTION OVERWRITE fn::wp012_model_lane_role_target_capture($row: object, $wp012_role_evidence_capture: any) {
    LET $capture = $wp012_role_evidence_capture;
    IF $capture = NONE OR $capture.record_kind NOT IN ['role_evidence', 'validator_designation']
        OR $row.record_kind != $capture.record_kind OR $row.event_id != $capture.event_id
        OR !type::is_string($capture.operation_id) OR !string::is_uuid($capture.operation_id)
        OR !type::is_string($capture.consumer_operation_id) OR !string::is_uuid($capture.consumer_operation_id)
        OR $capture.issuer_scope.owner_account_id != record::id($auth.account_id)
        OR $capture.issuer_scope.actor_principal_id != record::id($auth.principal_id)
        OR $capture.issuer_scope.authenticated_session_id != record::id($auth.id)
        OR $capture.issuer_scope.access_space_id != record::id($auth.access_space_id)
        OR $capture.issuer_scope.workspace_id != $row.workspace_id OR !fn::mt109_live_session()
        OR !fn::wp012_model_lane_role_record_identity($row, $capture.issuer_scope) { RETURN false; };
    LET $owner = $capture.expected_owner_read;
    LET $owner_basis = { grant_id: <string>record::id($owner.grant_id), grant_version: $owner.grant_version,
        resource_id: <string>record::id($owner.resource_id), session_id: <string>record::id($owner.session_id),
        capability_id: 'fs.read', action: 'read' };
    IF !fn::wp012_model_lane_role_read_authority_snapshot($owner, $owner_basis, $capture.issuer_scope)
        OR $capture.exact_consumer_scope.owner_account_id != $capture.issuer_scope.owner_account_id
        OR $capture.exact_consumer_scope.access_space_id != $capture.issuer_scope.access_space_id
        OR $capture.exact_consumer_scope.workspace_id != $capture.issuer_scope.workspace_id
        OR !fn::wp012_model_lane_role_creation_read_snapshots({
            issuer_scope: $capture.exact_consumer_scope,
            expected_owner_read: $capture.expected_owner_read,
            expected_child_read: $capture.expected_child_read
        }) { RETURN false; };
    LET $selection = encoding::json::decode($capture.selection_json);
    IF $row.run_id != $selection.run.run_id
        OR $selection.producer.producer_registered_principal != $capture.exact_consumer_scope.actor_principal_id
        OR !type::is_string($selection.producer.producer_registration_ref)
        OR string::trim($selection.producer.producer_registration_ref) = ''
        OR !type::is_string($selection.producer.producer_instance_ref)
        OR string::trim($selection.producer.producer_instance_ref) = ''
        OR $selection.producer.producer_spawn_generation <= 0 { RETURN false; };
    LET $record = encoding::json::decode($row.record_json);
    IF $row.record_kind = 'role_evidence' {
        RETURN $capture.operator_ref = 'eventledger://role-authority/' + $row.event_id
            AND $record.body.run = $selection.run AND $record.body.subject = $selection.subject
            AND $record.body.expected = $selection.expected AND $record.body.purpose = $selection.purpose;
    };
    RETURN $capture.designation_ref = 'eventledger://validator-designation/' + $row.event_id
        AND $record.request.run = $selection.run AND $record.request.subject = $selection.subject
        AND $record.request.expected = $selection.expected AND $record.request.runner = $selection.producer;
};

DEFINE FUNCTION OVERWRITE fn::wp012_model_lane_role_consume($row: object, $wp012_role_evidence_consume: any) {
    LET $selection = $wp012_role_evidence_consume;
    IF $selection = NONE OR !type::is_string($selection.consumer_operation_id)
        OR !fn::mt109_live_session() { RETURN false; };
    LET $selected_binding_event_id = $selection.binding_event_id;
    LET $bindings = SELECT * FROM model_lane_authority
        WHERE record_kind = 'role_evidence_consumption' AND event_id = $selected_binding_event_id LIMIT 2;
    IF array::len($bindings) != 1 OR !fn::wp012_model_lane_role_consumption_identity($bindings[0]) { RETURN false; };
    LET $binding = $bindings[0];
    LET $body = encoding::json::decode($binding.record_json);
    LET $owner = $body.issuer_scope;
    LET $child = $body.exact_consumer_scope;
    IF $body.consumer_operation_id != $selection.consumer_operation_id
        OR !fn::wp012_model_lane_role_read_authority_snapshot($selection.expected_child_read, $body.child_read, $body.exact_consumer_scope)
        OR !fn::wp012_model_lane_role_read_authority_snapshot($selection.expected_owner_read, $body.owner_read, $body.issuer_scope)
        OR $child.owner_account_id != record::id($auth.account_id)
        OR $child.actor_principal_id != record::id($auth.principal_id)
        OR $child.authenticated_session_id != record::id($auth.id)
        OR $child.access_space_id != record::id($auth.access_space_id)
        OR $owner.owner_account_id != $child.owner_account_id OR $owner.access_space_id != $child.access_space_id
        OR $owner.workspace_id != $child.workspace_id OR $row.workspace_id != $child.workspace_id
        OR $body.producer.producer_registered_principal != $child.actor_principal_id
        OR $body.owner_read.resource_id != $body.child_read.resource_id
        OR $auth.parent_session_id != type::record('authenticated_sessions', $owner.authenticated_session_id)
        OR !($auth.ancestor_session_ids CONTAINS type::record('authenticated_sessions', $owner.authenticated_session_id))
        OR !fn::wp012_model_lane_role_read_authority($body.owner_read, $owner)
        OR !fn::wp012_model_lane_role_read_authority($body.child_read, $child) { RETURN false; };
    LET $edges = array::filter($auth.delegation_grant_edges, |$edge| {
        $edge.child_grant_id = type::record('resource_grants', $body.child_read.grant_id)
        AND $edge.parent_grant_id = type::record('resource_grants', $body.owner_read.grant_id)
    });
    IF array::len($edges) != 1 OR !string::starts_with($body.designation_ref, 'eventledger://validator-designation/') { RETURN false; };
    LET $designation_event = string::replace($body.designation_ref, 'eventledger://validator-designation/', '');
    LET $designations = SELECT * FROM model_lane_authority
        WHERE record_kind = 'validator_designation' AND event_id = $designation_event LIMIT 2;
    IF array::len($designations) != 1 OR !fn::wp012_model_lane_role_record_identity($designations[0], $owner) { RETURN false; };
    LET $designation = encoding::json::decode($designations[0].record_json).request;
    IF $designation.runner != $body.producer OR $designation.run != $body.run
        OR $designation.subject != $body.subject OR $designation.expected != $body.expected { RETURN false; };
    IF $row.id = $binding.id { RETURN $row.event_id = $selection.binding_event_id; };
    LET $targets = array::filter($body.targets, |$target| {
        $target.record_kind = $row.record_kind AND $target.record_id = <string>record::id($row.id)
        AND $target.event_id = $row.event_id AND $target.record_sha256 = crypto::sha256($row.record_json)
    });
    IF array::len($targets) != 1 OR $row.run_id != $body.run.run_id { RETURN false; };
    LET $target = $targets[0];
    IF $row.owner_account_id != $target.issuer_scope.owner_account_id
        OR $row.actor_principal_id != $target.issuer_scope.actor_principal_id
        OR $row.authenticated_session_id != $target.issuer_scope.authenticated_session_id
        OR $row.access_space_id != $target.issuer_scope.access_space_id
        OR $row.workspace_id != $target.issuer_scope.workspace_id
        OR $target.issuer_scope.owner_account_id != $owner.owner_account_id
        OR $target.issuer_scope.access_space_id != $owner.access_space_id
        OR $target.issuer_scope.workspace_id != $owner.workspace_id { RETURN false; };
    IF $row.record_kind IN ['role_evidence', 'validator_designation'] {
        IF !fn::wp012_model_lane_role_record_identity($row, $target.issuer_scope) { RETURN false; };
        IF $row.record_kind = 'role_evidence' {
            LET $receipt = encoding::json::decode($row.record_json).body;
            RETURN $row.event_id = $selection.evidence_event_id AND $receipt.run = $body.run
                AND $receipt.subject = $body.subject AND $receipt.expected = $body.expected AND $receipt.purpose = $body.purpose;
        };
        RETURN $row.event_id = $designation_event;
    };
    RETURN fn::wp012_model_lane_role_source_identity($row);
};

DEFINE FUNCTION OVERWRITE fn::wp012_model_lane_role_creation_read_snapshots($creation: object) {
    LET $child = $creation.expected_child_read;
    LET $owner = $creation.expected_owner_read;
    IF $child = NONE OR $owner = NONE { RETURN false; };
    LET $child_basis = { grant_id: <string>record::id($child.grant_id), grant_version: $child.grant_version,
        resource_id: <string>record::id($child.resource_id), session_id: <string>record::id($child.session_id),
        action: 'read', capability_id: 'fs.read' };
    LET $owner_basis = { grant_id: <string>record::id($owner.grant_id), grant_version: $owner.grant_version,
        resource_id: <string>record::id($owner.resource_id), session_id: <string>record::id($owner.session_id),
        action: 'read', capability_id: 'fs.read' };
    LET $owner_scope = { owner_account_id: <string>record::id($owner.account_id),
        actor_principal_id: <string>record::id($owner.principal_id), authenticated_session_id: <string>record::id($owner.session_id),
        access_space_id: <string>record::id($owner.access_space_id), workspace_id: $creation.issuer_scope.workspace_id };
    IF $child.resource_id != $owner.resource_id OR $child.session_id.parent_session_id != $owner.session_id
        OR !fn::wp012_model_lane_role_read_authority_snapshot($child, $child_basis, $creation.issuer_scope)
        OR !fn::wp012_model_lane_role_read_authority_snapshot($owner, $owner_basis, $owner_scope) { RETURN false; };
    RETURN array::len(array::filter($child.session_id.delegation_grant_edges, |$edge| {
        $edge.child_grant_id = $child.grant_id AND $edge.parent_grant_id = $owner.grant_id
    })) = 1;
};

DEFINE FUNCTION OVERWRITE fn::wp012_model_lane_role_create($row: object, $wp012_original_resource: any, $wp012_original_grant: any, $wp012_original_session: any, $wp012_original_workspace: any, $wp012_original_capability: any, $wp012_original_action: any, $wp012_role_evidence_create: any) {
    LET $creation = $wp012_role_evidence_create;
    -- A repeated operation looks for the role evidence that it stored before. It does not know the event yet and names
    -- none. The last condition of this function then shows a row of the same operation only.
    LET $lookup = $row.record_kind = 'role_evidence' AND $creation.event_id = '';
    IF $creation = NONE OR $row.record_kind NOT IN ['role_evidence', 'validator_designation', 'role_evidence_consumption']
        OR $creation.record_kind != $row.record_kind OR $creation.record_id != <string>record::id($row.id)
        OR (!$lookup AND ($creation.event_id != $row.event_id OR $creation.record_sha256 != crypto::sha256($row.record_json)))
        OR $creation.issuer_scope.owner_account_id != record::id($auth.account_id)
        OR $creation.issuer_scope.actor_principal_id != record::id($auth.principal_id)
        OR $creation.issuer_scope.authenticated_session_id != record::id($auth.id)
        OR $creation.issuer_scope.access_space_id != record::id($auth.access_space_id)
        OR $creation.issuer_scope.workspace_id != $row.workspace_id OR !fn::mt109_live_session()
        OR $wp012_original_workspace != $row.workspace_id OR $wp012_original_session != record::id($auth.id)
        OR $wp012_original_action != 'create' OR $wp012_original_capability != 'fs.write' { RETURN false; };
    LET $resource = type::record('protected_resources', $wp012_original_resource);
    LET $grant = type::record('resource_grants', $wp012_original_grant);
    IF fn::wp012_model_lane_resource_domain($resource, $row.workspace_id, 'workspace', $row.workspace_id) = NONE
        OR !fn::wp012_model_lane_original_grant($resource, $grant, 'fs.write', 'create') { RETURN false; };
    LET $record = encoding::json::decode($row.record_json);
    IF $row.record_kind = 'role_evidence_consumption' {
        RETURN $record.operation_id = $creation.operation_id
            AND fn::wp012_model_lane_role_consumption_identity($row)
            AND fn::wp012_model_lane_role_consumption_authority($record)
            AND fn::wp012_model_lane_role_read_authority_snapshot($creation.expected_child_read, $record.child_read, $record.exact_consumer_scope)
            AND fn::wp012_model_lane_role_read_authority_snapshot($creation.expected_owner_read, $record.owner_read, $record.issuer_scope);
    };
    IF $auth.authentication_strength = 'local_delegated_opaque'
        AND !fn::wp012_model_lane_role_creation_read_snapshots($creation) { RETURN false; };
    IF !fn::wp012_model_lane_role_record_identity($row, $creation.issuer_scope) { RETURN false; };
    RETURN IF $row.record_kind = 'validator_designation' { $record.request.operation_id = $creation.operation_id }
        ELSE { $row.event_ledger_event_id.payload.issuance_operation_id = $creation.operation_id };
};

DEFINE FUNCTION OVERWRITE fn::wp012_model_lane_role_ledger_create($row: object, $wp012_original_resource: any, $wp012_original_grant: any, $wp012_original_session: any, $wp012_original_workspace: any, $wp012_original_capability: any, $wp012_original_action: any, $wp012_role_evidence_create: any) {
    LET $creation = $wp012_role_evidence_create;
    IF $creation = NONE OR $row.aggregate_type NOT IN ['role_evidence', 'validator_designation', 'role_evidence_consumption']
        OR $creation.record_kind != $row.aggregate_type OR $creation.event_id != $row.event_id
        OR $creation.record_sha256 != crypto::sha256($row.payload.event_payload_json)
        OR $row.payload_hash != $creation.record_sha256
        OR $row.source_component != 'model_lane' OR $row.event_type != 'MODEL_LANE_AUTHORITY_RECORDED'
        OR $row.event_version != 'kernel_event_v1' OR $row.event_sequence <= 0
        OR record::id($row.id) != $row.event_id OR $row.idempotency_key != $row.event_id
        OR $row.payload.record_kind != $row.aggregate_type OR $row.payload.run_id != $row.kernel_task_run_id
        OR $row.payload.event_stream_version != 1 OR $row.actor_kind != 'principal'
        OR $row.actor_id != record::id($auth.principal_id)
        OR $row.owner_account_id != record::id($auth.account_id)
        OR $row.actor_principal_id != record::id($auth.principal_id)
        OR $row.authenticated_session_id != record::id($auth.id)
        OR $row.access_space_id != record::id($auth.access_space_id)
        OR $creation.issuer_scope.owner_account_id != $row.owner_account_id
        OR $creation.issuer_scope.actor_principal_id != $row.actor_principal_id
        OR $creation.issuer_scope.authenticated_session_id != $row.authenticated_session_id
        OR $creation.issuer_scope.access_space_id != $row.access_space_id
        OR $creation.issuer_scope.workspace_id != $row.workspace_id
        OR $row.wsids != [$row.workspace_id] OR $wp012_original_workspace != $row.workspace_id
        OR $wp012_original_session != record::id($auth.id) OR $row.authority_session_id != $auth.id
        OR $wp012_original_action != 'create' OR $wp012_original_capability != 'fs.write'
        OR $row.authority_action != 'create' OR $row.authority_capability_id != 'fs.write'
        OR $row.authority_resource_id != type::record('protected_resources', $wp012_original_resource)
        OR $row.authority_grant_id != type::record('resource_grants', $wp012_original_grant)
        OR fn::wp012_model_lane_resource_domain($row.authority_resource_id, $row.workspace_id, 'workspace', $row.workspace_id) = NONE
        OR !fn::wp012_model_lane_original_grant($row.authority_resource_id, $row.authority_grant_id, 'fs.write', 'create') { RETURN false; };
    LET $record = encoding::json::decode($row.payload.event_payload_json);
    LET $body = IF $row.aggregate_type = 'role_evidence' { $record.body }
        ELSE IF $row.aggregate_type = 'validator_designation' { $record.request } ELSE { $record };
    LET $scope = IF $row.aggregate_type = 'role_evidence_consumption' { $body.issuer_scope } ELSE { $body.scope };
    LET $identity = IF $row.aggregate_type = 'role_evidence' { $body.action.idempotency_key }
        ELSE IF $row.aggregate_type = 'validator_designation' { $body.action.action_id } ELSE { <string>$body.operation_id };
    IF $scope != $creation.issuer_scope OR !type::is_string($identity) OR string::trim($identity) = ''
        OR $row.kernel_task_run_id != $body.run.run_id
        OR $creation.record_id != crypto::sha256(array::join([
            'handshake.model-lane.authority.v1', $row.aggregate_type, $identity,
            $scope.owner_account_id, $scope.actor_principal_id, $scope.authenticated_session_id,
            $scope.access_space_id, $scope.workspace_id], '\u0000')) { RETURN false; };
    IF $row.aggregate_type = 'role_evidence_consumption' {
        RETURN $body.schema_id = 'handshake.role-evidence-consumption@1'
            AND $body.operation_id = $creation.operation_id AND $row.aggregate_id = <string>$body.operation_id
            AND $row.event_id = 'evt-' + $creation.record_id
            AND fn::wp012_model_lane_role_consumption_authority($body)
            AND fn::wp012_model_lane_role_read_authority_snapshot($creation.expected_child_read, $body.child_read, $body.exact_consumer_scope)
            AND fn::wp012_model_lane_role_read_authority_snapshot($creation.expected_owner_read, $body.owner_read, $body.issuer_scope);
    };
    IF $row.aggregate_id != $body.action.action_id { RETURN false; };
    IF $auth.authentication_strength = 'local_delegated_opaque'
        AND !fn::wp012_model_lane_role_creation_read_snapshots($creation) { RETURN false; };
    IF $row.aggregate_type = 'validator_designation' {
        RETURN $body.operation_id = $creation.operation_id AND $record.event_ledger_stream_id = $body.run.run_id
            AND $row.session_run_id = $body.run.run_id;
    };
    RETURN $row.payload.issuance_operation_id = $creation.operation_id
        AND $record.event.event_id = $row.event_id AND $record.event.event_seq = $row.event_sequence
        AND $record.event.transaction_seq = $row.event_sequence AND $record.event.stream_id = $row.session_run_id
        AND $row.session_run_id = 'role-authority:' + $body.run.run_id;
};

DEFINE FUNCTION OVERWRITE fn::wp012_model_lane_message_payload_pair($row: object) {
    LET $receipt = IF record::tb($row.id) = 'kernel_event_ledger' { $row } ELSE { LET $ledger = (SELECT * FROM ONLY $row.event_ledger_event_id); $ledger };
    IF $receipt = NONE OR $receipt.aggregate_type != 'context_artifact' OR $receipt.event_type != 'MODEL_LANE_AUTHORITY_RECORDED'
        OR !type::is_string($receipt.causation_id) OR string::trim($receipt.causation_id) = ''
        OR $receipt.authority_session_id != $auth.id { RETURN false; };
    LET $receipt_causation_id = $receipt.causation_id;
    LET $messages = SELECT * FROM model_lane_authority WHERE record_kind = 'message' AND event_id = $receipt_causation_id
        AND run_id = $row.run_id AND owner_account_id = $row.owner_account_id AND actor_principal_id = $row.actor_principal_id
        AND authenticated_session_id = $row.authenticated_session_id AND access_space_id = $row.access_space_id
        AND workspace_id = $row.workspace_id LIMIT 2;
    IF array::len($messages) != 1 OR $messages[0].event_seq >= $receipt.event_sequence
        OR $messages[0].event_ledger_event_id.authority_session_id != $auth.id { RETURN false; };
    LET $siblings = SELECT VALUE id FROM kernel_event_ledger WHERE aggregate_type = 'context_artifact'
        AND causation_id = $receipt.causation_id AND id != $receipt.id
        AND owner_account_id = $row.owner_account_id AND actor_principal_id = $row.actor_principal_id
        AND authenticated_session_id = $row.authenticated_session_id AND access_space_id = $row.access_space_id
        AND workspace_id = $row.workspace_id LIMIT 1;
    LET $message = encoding::json::decode($messages[0].record_json).inner;
    LET $binding = encoding::json::decode($row.record_json);
    RETURN array::len($siblings) = 0 AND $binding.artifact_binding_id = $row.aggregate_id
        AND $binding.run_id = $message.run_id AND $binding.trace_id = $message.trace_id
        AND $binding.artifact_ref = $message.payload_ref AND $binding.artifact_payload_ref = $message.payload_ref
        AND $binding.artifact_sha256 = $message.payload_sha256 AND $binding.content_hash = $message.payload_sha256
        AND $binding.event_ledger_stream_id = $message.event_ledger_stream_id
        AND $binding.owner_session = $message.owner_session;
};

DEFINE FUNCTION OVERWRITE fn::wp012_model_lane_source_access($row: object, $write: bool, $wp012_original_resource: any, $wp012_original_grant: any, $wp012_original_session: any, $wp012_original_workspace: any, $wp012_original_capability: any, $wp012_original_action: any, $wp012_original_purpose: any, $wp012_original_subject_kind: any, $wp012_original_subject_id: any, $wp012_fences: any, $wp012_routing_original: any, $wp012_routing_prior: any, $wp012_routing_ack: any, $wp012_promotion_original: any, $navigation_selection: any, $run_attachment: any, $execution: any, $attempt: any, $outbox: any, $extra_events: any, $expected_claim: any, $has_expected_claim: any, $expected_revision: any, $run_id: any) {
    IF $wp012_original_purpose IN ['final_promotion_read', 'final_promotion_record'] { RETURN fn::wp012_promotion_source_access($row, $write, $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id, $wp012_fences, $wp012_routing_original, $wp012_routing_prior, $wp012_routing_ack, $wp012_promotion_original, $navigation_selection, $run_attachment, $execution, $attempt, $outbox, $extra_events, $expected_claim, $has_expected_claim, $expected_revision, $run_id); };
    IF $wp012_original_purpose = 'run_attachment' { RETURN fn::wp012_run_attachment_authority($row, $write, $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id, $wp012_fences, $wp012_routing_original, $wp012_routing_prior, $run_attachment); };
    IF $row.record_kind = 'role_evidence' AND ($wp012_routing_prior != NONE OR $wp012_routing_ack != NONE) {
        RETURN !$write AND fn::wp012_routing_role_source_access($row, $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id, $wp012_fences, $wp012_routing_original, $wp012_routing_prior, $wp012_routing_ack, $execution, $attempt, $outbox, $extra_events, $expected_claim, $has_expected_claim, $expected_revision);
    };
    IF $wp012_original_purpose IN ['routing_create', 'routing_transition', 'routing_diagnostics_read']
        OR ($wp012_original_purpose = 'source_read' AND $wp012_routing_original.action = 'read'
            AND $wp012_routing_original.execution_id != '' AND fn::wp012_routing_original($row, $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id, $wp012_routing_original, $wp012_routing_prior)) {
        RETURN fn::wp012_routing_source_access($row, $write, $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id, $wp012_fences, $wp012_routing_original, $wp012_routing_prior, $wp012_routing_ack, $execution, $attempt, $outbox, $extra_events, $expected_claim, $has_expected_claim, $expected_revision);
    };
    IF $wp012_original_purpose = 'profile_session_write' {
        RETURN !$write AND $row.record_kind IN ['run', 'lane', 'launch_admission']
            AND $wp012_original_subject_kind = 'workspace' AND $wp012_original_action IN ['create', 'update']
            AND $wp012_original_capability = 'fs.write' AND fn::wp012_model_lane_original_operation($row, $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id);
    };
    IF $wp012_original_purpose IN ['profile_admission_create', 'profile_admission_transition', 'profile_admission_finalization'] {
        IF !fn::wp012_model_lane_original_operation($row, $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id) OR $wp012_original_action != 'create'
            OR $wp012_original_subject_kind != 'workspace' OR $wp012_original_capability != 'fs.write' { RETURN false; };
        IF $wp012_original_purpose = 'profile_admission_create' {
            RETURN $row.record_kind IN ['run', 'launch_admission', 'selection_audit']
                AND (!$write OR fn::wp012_profile_admission_origin_piece($row, $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id, $wp012_fences, $wp012_routing_original, $wp012_routing_prior, $wp012_routing_ack, $wp012_promotion_original, $navigation_selection, $run_attachment, $execution, $attempt, $outbox, $extra_events, $expected_claim, $has_expected_claim, $expected_revision, $run_id));
        };
        IF !$write { RETURN $row.record_kind IN ['run', 'launch_admission', 'selection_audit', 'launch_admission_transition', 'lane']; };
        IF $row.record_kind != 'launch_admission_transition' { RETURN false; };
        IF record::tb($row.id) = 'kernel_event_ledger' { RETURN fn::wp012_profile_admission_transition_record($row, true, $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id, $wp012_fences, $wp012_routing_original, $wp012_routing_prior, $wp012_routing_ack, $wp012_promotion_original, $navigation_selection, $run_attachment, $execution, $attempt, $outbox, $extra_events, $expected_claim, $has_expected_claim, $expected_revision, $run_id); };
        -- The authority row of a transition follows its receipt and the state that this receipt moved, in one transaction.
        IF record::tb($row.id) != 'model_lane_authority'
            OR !fn::wp012_profile_admission_transition_record($row, false, $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id, $wp012_fences, $wp012_routing_original, $wp012_routing_prior, $wp012_routing_ack, $wp012_promotion_original, $navigation_selection, $run_attachment, $execution, $attempt, $outbox, $extra_events, $expected_claim, $has_expected_claim, $expected_revision, $run_id) { RETURN false; };
        LET $transition = encoding::json::decode($row.record_json);
        LET $state_key = crypto::sha256(array::join(['handshake.model-lane.authority.v1', 'launch_admission', $transition.run_id,
            $row.owner_account_id, $row.actor_principal_id, $row.authenticated_session_id, $row.access_space_id, $row.workspace_id], '\u0000'));
        LET $states = SELECT * FROM type::record('model_lane_profile_admission_state', $state_key);
        RETURN array::len($states) = 1 AND $states[0].receipt_id = $row.event_ledger_event_id
            AND $states[0].generation = $transition.after.generation AND $states[0].status = $transition.after.status
            AND $row.idempotency_key = $row.aggregate_id AND array::len($row.search_terms) = 0;
    };
    IF $wp012_original_purpose = 'navigation_read' {
        IF $write OR $navigation_selection = NONE OR !fn::wp012_model_lane_original_operation($row, $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id) { RETURN false; };
        LET $row_event_id = $row.event_id;
        LET $sources = SELECT * FROM model_lane_authority
            WHERE event_id = $row_event_id AND record_kind = $row.record_kind AND aggregate_id = $row.aggregate_id
            AND run_id = $row.run_id AND owner_account_id = $row.owner_account_id
            AND actor_principal_id = $row.actor_principal_id AND authenticated_session_id = $row.authenticated_session_id
            AND access_space_id = $row.access_space_id AND workspace_id = $row.workspace_id;
        RETURN array::len($sources) = 1
            AND encoding::json::decode($sources[0].record_json) = encoding::json::decode($row.record_json)
            AND fn::wp012_model_lane_navigation_selector($sources[0], $navigation_selection, $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id, $wp012_fences, $wp012_routing_original, $wp012_routing_prior, $wp012_routing_ack, $wp012_promotion_original, $navigation_selection, $run_attachment, $execution, $attempt, $outbox, $extra_events, $expected_claim, $has_expected_claim, $expected_revision, $run_id);
    };
    IF $wp012_original_purpose = 'recovery_execute' {
        IF !fn::wp012_model_lane_original_operation($row, $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id)
            OR $wp012_original_subject_kind != 'workspace' OR $wp012_original_action != 'update'
            OR $wp012_original_capability != 'model_lane.recovery.execute'
            OR !fn::wp012_context_coordination_fence($row, 'run', $row.run_id, $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id, $wp012_fences) { RETURN false; };
        LET $record = encoding::json::decode($row.record_json);
        LET $body = IF $row.record_kind = 'message' { $record.inner } ELSE { $record };
        IF type::is_string($body.document_id)
            AND !fn::mt120_document_access($body.document_id, $row.workspace_id, 'read', 'fs.read') { RETURN false; };
        LET $binding = $record.crdt_authority_binding;
        IF $binding != NONE AND $binding != NULL
            AND ($binding.workspace_id != $row.workspace_id
                OR !fn::mt120_document_access($binding.document_id, $row.workspace_id, 'read', 'fs.read')) { RETURN false; };
        IF !$write AND $row.record_kind = 'recovery_checkpoint'
            AND !fn::wp012_profile_checkpoint_runtime($row, $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id, $wp012_fences, $wp012_routing_original, $wp012_routing_prior, $wp012_routing_ack, $wp012_promotion_original, $navigation_selection, $run_attachment, $execution, $attempt, $outbox, $extra_events, $expected_claim, $has_expected_claim, $expected_revision, $run_id) { RETURN false; };
        IF $write {
            RETURN $row.record_kind = 'recovery_event'
                AND ($body.lane_id = NONE OR $body.lane_id = NULL OR fn::wp012_context_coordination_fence($row, 'lane', $body.lane_id, $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id, $wp012_fences));
        };
        RETURN $row.record_kind IN ['run', 'lane', 'message', 'context_artifact',
            'recovery_checkpoint', 'recovery_event', 'lease', 'mt_runtime_status', 'launch_admission_transition'];
    };
    IF $wp012_original_purpose IN ['lane_lease_record', 'mt_runtime_status_record'] {
        IF $wp012_original_subject_kind != 'workspace' OR $wp012_original_subject_id != $row.workspace_id
            OR $wp012_original_action != 'create' OR $wp012_original_capability != 'fs.write'
            OR !fn::wp012_context_coordination_fence($row, 'run', $row.run_id, $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id, $wp012_fences) { RETURN false; };
        IF $row.record_kind = 'run' { RETURN !$write AND $row.aggregate_id = $row.run_id; };
        IF $row.record_kind = 'lane' {
            RETURN !$write AND $wp012_original_purpose = 'lane_lease_record' AND fn::wp012_context_coordination_fence($row, 'lane', $row.aggregate_id, $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id, $wp012_fences);
        };
        IF !fn::wp012_model_lane_recording_kind($row.record_kind, $wp012_original_purpose) { RETURN false; };
        LET $body = encoding::json::decode($row.record_json);
        IF $body.run_id != $row.run_id OR !type::is_string($body.idempotency_key)
            OR string::trim($body.idempotency_key) = '' { RETURN false; };
        LET $run_key = crypto::sha256(array::join(['handshake.model-lane.authority.v1', 'run', $row.run_id,
            $row.owner_account_id, $row.actor_principal_id, $row.authenticated_session_id,
            $row.access_space_id, $row.workspace_id], '\u0000'));
        LET $run = SELECT * FROM ONLY type::record('model_lane_authority', $run_key);
        IF $run = NONE OR $run.record_kind != 'run' OR $run.run_id != $row.run_id
            OR $run.aggregate_id != $row.run_id OR !fn::wp012_model_lane_canonical_record_identity($run, $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id, $wp012_fences, $wp012_routing_original, $wp012_routing_prior, $wp012_routing_ack, $wp012_promotion_original, $navigation_selection, $run_attachment, $execution, $attempt, $outbox, $extra_events, $expected_claim, $has_expected_claim, $expected_revision, $run_id)
            OR $body.event_ledger_stream_id != encoding::json::decode($run.record_json).event_ledger_stream_id { RETURN false; };
        IF $row.record_kind = 'lease' AND $body.scope NOT IN ['run', 'lane'] { RETURN false; };
        IF $body.lane_id = NONE OR $body.lane_id = NULL {
            RETURN $row.record_kind = 'mt_runtime_status' OR $body.scope = 'run';
        };
        RETURN $row.record_kind = 'lease' AND type::is_string($body.lane_id) AND fn::wp012_context_coordination_fence($row, 'lane', $body.lane_id, $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id, $wp012_fences)
            AND (!$write OR fn::wp012_model_lane_lane_runs($row, $body.lane_id, NONE, { purpose: $wp012_original_purpose, action: $wp012_original_action, capability: $wp012_original_capability, subject_kind: $wp012_original_subject_kind, subject_id: $wp012_original_subject_id, workspace_id: $wp012_original_workspace, session_id: $wp012_original_session, resource_id: $wp012_original_resource, grant_id: $wp012_original_grant, fences: $wp012_fences }));
    };
    IF $wp012_original_purpose IN ['diagnostic_record', 'recovery_checkpoint_record'] {
        -- Checkpoint write fence (MT-172.json#host_lead_decision_20261216_statement_context_fence,
        -- amendment checkpoint_fence_relocation): a recovery checkpoint is written only while the
        -- run coordination fence, and the lane fence when the checkpoint names a lane, are held.
        -- This is the permission-context home of the run fence that RECORD_RECOVERY_CHECKPOINT_QUERY
        -- and run_event_high_watermark used to check in statement context, where the masked
        -- model_lane_context_coordination.token_hash (select NONE) can never match.
        IF $write AND $row.record_kind = 'recovery_checkpoint' AND $wp012_original_purpose = 'recovery_checkpoint_record' {
            LET $fenced_checkpoint = encoding::json::decode($row.record_json);
            IF !fn::wp012_context_coordination_fence($row, 'run', $row.run_id, $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id, $wp012_fences)
                OR ($fenced_checkpoint.lane_id != NONE AND $fenced_checkpoint.lane_id != NULL
                    AND !fn::wp012_context_coordination_fence($row, 'lane', $fenced_checkpoint.lane_id, $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id, $wp012_fences)) { RETURN false; };
        };
        IF $write AND $row.record_kind = 'recovery_checkpoint'
            AND !fn::wp012_profile_checkpoint_runtime($row, $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id, $wp012_fences, $wp012_routing_original, $wp012_routing_prior, $wp012_routing_ack, $wp012_promotion_original, $navigation_selection, $run_attachment, $execution, $attempt, $outbox, $extra_events, $expected_claim, $has_expected_claim, $expected_revision, $run_id) { RETURN false; };
        IF !$write AND $row.record_kind = 'message' AND $wp012_original_purpose = 'recovery_checkpoint_record' {
            -- A checkpoint names the last message and the open payloads of the run whose fence it holds. As in
            -- recovery_execute, a message that belongs to a document needs the right to read that document.
            IF $wp012_original_subject_kind != 'workspace' OR $wp012_original_action != 'create'
                OR !fn::wp012_context_coordination_fence($row, 'run', $row.run_id, $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id, $wp012_fences) { RETURN false; };
            LET $message_record = encoding::json::decode($row.record_json);
            IF type::is_string($message_record.inner.document_id)
                AND !fn::mt120_document_access($message_record.inner.document_id, $row.workspace_id, 'read', 'fs.read') { RETURN false; };
            LET $message_binding = $message_record.crdt_authority_binding;
            RETURN $message_binding = NONE OR $message_binding = NULL
                OR ($message_binding.workspace_id = $row.workspace_id
                    AND fn::mt120_document_access($message_binding.document_id, $row.workspace_id, 'read', 'fs.read'));
        };
        RETURN fn::wp012_model_lane_original_operation($row, $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id)
            AND $wp012_original_subject_kind = 'workspace' AND $wp012_original_action = 'create'
            AND (fn::wp012_model_lane_recording_kind($row.record_kind, $wp012_original_purpose)
                OR (!$write AND ($row.record_kind = 'run'
                    OR ($wp012_original_purpose = 'recovery_checkpoint_record' AND $row.record_kind IN ['lane', 'launch_admission_transition']))));
    };
    IF $wp012_original_purpose = 'source_read' AND $row.record_kind IN ['recovery_checkpoint', 'recovery_event'] {
        -- The swarm dashboard lists what the runs of this login recorded for a recovery.
        RETURN !$write AND fn::wp012_model_lane_original_operation($row, $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id);
    };
    IF !fn::wp012_model_lane_original_operation($row, $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id)
        OR !fn::wp012_model_lane_source_kind($row.record_kind) { RETURN false; };
    IF $write AND $row.record_kind = 'message' AND !fn::wp012_model_lane_crdt_admission($row, $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id, $wp012_fences) { RETURN false; };
    IF $write AND $row.record_kind = 'message' {
        LET $message = encoding::json::decode($row.record_json).inner;
        LET $operation = { purpose: $wp012_original_purpose, action: $wp012_original_action, capability: $wp012_original_capability, subject_kind: $wp012_original_subject_kind, subject_id: $wp012_original_subject_id, workspace_id: $wp012_original_workspace, session_id: $wp012_original_session, resource_id: $wp012_original_resource, grant_id: $wp012_original_grant, fences: $wp012_fences };
        IF !fn::wp012_model_lane_lane_runs($row, $message.from_lane_id, NONE, $operation)
            OR ($message.to_lane.target_kind = 'lane'
                AND !fn::wp012_model_lane_lane_runs($row, $message.to_lane.target_id, NONE, $operation)) { RETURN false; };
    };
    IF $row.record_kind = 'context_artifact' AND $wp012_original_purpose = 'guarded_message' {
        IF $wp012_original_action != 'create' { RETURN false; };
        IF $write OR record::tb($row.id) != 'model_lane_authority' { RETURN fn::wp012_model_lane_message_payload_pair($row); };
        IF fn::wp012_model_lane_message_payload_pair($row) { RETURN true; };
        -- The artifact of an approved decision was recorded earlier, on its own. A promoted message must match it.
        LET $artifact = encoding::json::decode($row.record_json);
        LET $row_run_id = $row.run_id;
        LET $decisions = SELECT * FROM model_lane_authority WHERE record_kind = 'promotion_decision' AND run_id = $row_run_id
                AND owner_account_id = $row.owner_account_id
                AND actor_principal_id = $row.actor_principal_id AND authenticated_session_id = $row.authenticated_session_id
                AND access_space_id = $row.access_space_id AND workspace_id = $row.workspace_id
                AND encoding::json::decode(record_json).promoted_artifact_ref = $artifact.artifact_ref
                AND encoding::json::decode(record_json).promoted_artifact_sha256 = $artifact.artifact_sha256;
        FOR $decision IN $decisions {
            IF fn::wp012_promotion_public_record($decision, $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id, $wp012_fences, $wp012_routing_original, $wp012_routing_prior, $wp012_routing_ack, $wp012_promotion_original, $navigation_selection, $run_attachment, $execution, $attempt, $outbox, $extra_events, $expected_claim, $has_expected_claim, $expected_revision, $run_id)
                AND fn::wp012_promotion_identity($decision, $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id, $wp012_fences, $wp012_routing_original, $wp012_routing_prior, $wp012_routing_ack, $wp012_promotion_original, $navigation_selection, $run_attachment, $execution, $attempt, $outbox, $extra_events, $expected_claim, $has_expected_claim, $expected_revision, $run_id) { RETURN true; };
        };
        RETURN false;
    };
    IF $write AND $row.record_kind IN ['context_artifact', 'context_handoff'] {
        IF !fn::wp012_context_coordination_fence($row, 'run', $row.run_id, $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id, $wp012_fences) { RETURN false; };
        IF $row.record_kind = 'context_handoff' {
            LET $record = encoding::json::decode($row.record_json);
            IF !type::is_string($record.source_lane_id) OR !type::is_string($record.downstream_lane_id)
                OR !fn::wp012_context_coordination_fence($row, 'lane', $record.source_lane_id, $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id, $wp012_fences)
                OR !fn::wp012_context_coordination_fence($row, 'lane', $record.downstream_lane_id, $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id, $wp012_fences) { RETURN false; };
        };
    };
    IF !$write AND $wp012_original_action = 'read' { RETURN true; };
    IF !$write AND $wp012_original_action = 'update'
        AND $wp012_original_subject_kind = 'rich_document'
        AND $wp012_original_purpose IN ['crdt_update', 'crdt_snapshot', 'document_claim', 'lease_renew', 'lease_release', 'lease_expiry', 'proposal_record', 'proposal_decide', 'proposal_apply'] {
        RETURN $row.record_kind IN ['run', 'lane'];
    };
    IF $wp012_original_action = 'create' {
        IF $wp012_original_purpose = 'run_create' { RETURN $row.record_kind = 'run'; };
        IF $wp012_original_purpose = 'lane_create' { RETURN $row.record_kind = 'lane' OR (!$write AND $row.record_kind = 'run'); };
        IF !$write AND $wp012_original_purpose IN ['document_claim', 'workspace_claim', 'source_root_claim', 'index_run_claim'] { RETURN $row.record_kind IN ['run', 'lane']; };
        IF $wp012_original_purpose = 'guarded_message' { RETURN $row.record_kind = 'message' OR (!$write AND $row.record_kind IN ['run', 'lane']); };
        IF $wp012_original_purpose = 'artifact_binding' { RETURN $row.record_kind = 'context_artifact' OR (!$write AND $row.record_kind IN ['run', 'lane']); };
        IF $wp012_original_purpose = 'handoff' { RETURN $row.record_kind = 'context_handoff' OR (!$write AND $row.record_kind IN ['run', 'lane', 'message', 'context_artifact']); };
    };
    RETURN false;
};
DEFINE FUNCTION OVERWRITE fn::wp012_model_lane_source_identity($row: object, $wp012_original_resource: any, $wp012_original_grant: any, $wp012_original_session: any, $wp012_original_workspace: any, $wp012_original_capability: any, $wp012_original_action: any, $wp012_original_purpose: any, $wp012_original_subject_kind: any, $wp012_original_subject_id: any, $wp012_fences: any, $wp012_routing_original: any, $wp012_routing_prior: any, $wp012_routing_ack: any, $wp012_promotion_original: any, $navigation_selection: any, $run_attachment: any, $execution: any, $attempt: any, $outbox: any, $extra_events: any, $expected_claim: any, $has_expected_claim: any, $expected_revision: any, $run_id: any) {
    IF $row.record_kind = 'lane' AND $row.event_stream_version > 1
        AND $wp012_original_purpose NOT IN ['lane_create', 'cloud_consent_revocation'] {
        RETURN fn::wp012_model_lane_lane_create_projection($row, false, { purpose: $wp012_original_purpose, action: $wp012_original_action, capability: $wp012_original_capability, subject_kind: $wp012_original_subject_kind, subject_id: $wp012_original_subject_id, workspace_id: $wp012_original_workspace, session_id: $wp012_original_session, resource_id: $wp012_original_resource, grant_id: $wp012_original_grant, fences: $wp012_fences });
    };
    IF $row.record_kind = 'run' AND $row.event_ledger_event_id.event_type = 'MODEL_LANE_AUTHORITY_REPLACED' {
        RETURN fn::wp012_run_attachment_identity($row, $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id, $wp012_fences, $wp012_routing_original, $wp012_routing_prior, $wp012_routing_ack, $wp012_promotion_original, $navigation_selection, $run_attachment, $execution, $attempt, $outbox, $extra_events, $expected_claim, $has_expected_claim, $expected_revision, $run_id);
    };
    IF $row.record_kind = 'role_evidence' AND ($wp012_routing_prior != NONE OR $wp012_routing_ack != NONE) {
        RETURN fn::wp012_model_lane_role_record_identity($row, { owner_account_id: $row.owner_account_id, actor_principal_id: $row.actor_principal_id, authenticated_session_id: $row.authenticated_session_id, access_space_id: $row.access_space_id, workspace_id: $row.workspace_id });
    };
    IF $wp012_original_purpose IN ['routing_create', 'routing_transition', 'routing_diagnostics_read']
        OR ($wp012_original_purpose = 'source_read' AND $wp012_routing_original.action = 'read'
            AND $wp012_routing_original.execution_id != '' AND fn::wp012_routing_original($row, $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id, $wp012_routing_original, $wp012_routing_prior)) {
        RETURN fn::wp012_routing_source_identity($row, $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id, $wp012_fences, $wp012_routing_original, $wp012_routing_prior, $wp012_routing_ack, $wp012_promotion_original, $navigation_selection, $run_attachment, $execution, $attempt, $outbox, $extra_events, $expected_claim, $has_expected_claim, $expected_revision, $run_id);
    };
    IF $wp012_original_purpose = 'recovery_execute' {
        IF $row.record_kind = 'recovery_checkpoint' {
            IF $row.run_id != $run_id OR !fn::wp012_model_lane_source_access($row, false, $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id, $wp012_fences, $wp012_routing_original, $wp012_routing_prior, $wp012_routing_ack, $wp012_promotion_original, $navigation_selection, $run_attachment, $execution, $attempt, $outbox, $extra_events, $expected_claim, $has_expected_claim, $expected_revision, $run_id) { RETURN false; };
            LET $key = crypto::sha256(array::join(['handshake.model-lane.authority.v1', 'recovery_checkpoint',
                $row.aggregate_id, $row.owner_account_id, $row.actor_principal_id,
                $row.authenticated_session_id, $row.access_space_id, $row.workspace_id], '\u0000'));
            RETURN record::tb($row.id) = 'model_lane_authority' AND record::id($row.id) = $key
                AND type::is_string($row.aggregate_id) AND string::trim($row.aggregate_id) != ''
                AND type::is_string($row.idempotency_key) AND string::trim($row.idempotency_key) != ''
                AND type::is_string($row.event_id) AND string::trim($row.event_id) != '';
        };
        RETURN fn::wp012_model_lane_canonical_record_identity($row, $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id, $wp012_fences, $wp012_routing_original, $wp012_routing_prior, $wp012_routing_ack, $wp012_promotion_original, $navigation_selection, $run_attachment, $execution, $attempt, $outbox, $extra_events, $expected_claim, $has_expected_claim, $expected_revision, $run_id);
    };
    IF $wp012_original_purpose IN ['lane_lease_record', 'mt_runtime_status_record'] {
        IF !fn::wp012_model_lane_canonical_record_identity($row, $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id, $wp012_fences, $wp012_routing_original, $wp012_routing_prior, $wp012_routing_ack, $wp012_promotion_original, $navigation_selection, $run_attachment, $execution, $attempt, $outbox, $extra_events, $expected_claim, $has_expected_claim, $expected_revision, $run_id) { RETURN false; };
        IF $row.record_kind IN ['run', 'lane'] { RETURN true; };
        LET $record = encoding::json::decode($row.record_json);
        RETURN fn::wp012_model_lane_recording_kind($row.record_kind, $wp012_original_purpose)
            AND $record.idempotency_key = $row.idempotency_key
            AND $record.event_ledger_event_id = $row.event_id AND $record.event_ledger_seq = $row.event_seq
            AND $record.event_stream_version = 1 AND $record.transaction_seq = $row.transaction_seq;
    };
    IF $wp012_original_purpose IN ['diagnostic_record', 'recovery_checkpoint_record'] {
        RETURN (fn::wp012_model_lane_recording_kind($row.record_kind, $wp012_original_purpose) OR $row.record_kind IN ['run', 'lane', 'launch_admission_transition']
                OR ($row.record_kind = 'message' AND $wp012_original_purpose = 'recovery_checkpoint_record'))
            AND fn::wp012_model_lane_canonical_record_identity($row, $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id, $wp012_fences, $wp012_routing_original, $wp012_routing_prior, $wp012_routing_ack, $wp012_promotion_original, $navigation_selection, $run_attachment, $execution, $attempt, $outbox, $extra_events, $expected_claim, $has_expected_claim, $expected_revision, $run_id);
    };
    IF $wp012_original_purpose = 'source_read' AND $row.record_kind IN ['recovery_checkpoint', 'recovery_event'] {
        RETURN fn::wp012_model_lane_canonical_record_identity($row, $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id, $wp012_fences, $wp012_routing_original, $wp012_routing_prior, $wp012_routing_ack, $wp012_promotion_original, $navigation_selection, $run_attachment, $execution, $attempt, $outbox, $extra_events, $expected_claim, $has_expected_claim, $expected_revision, $run_id);
    };
    IF !fn::wp012_model_lane_source_kind($row.record_kind)
        OR !type::is_string($row.aggregate_id) OR string::trim($row.aggregate_id) = ''
        OR !type::is_string($row.run_id) OR string::trim($row.run_id) = ''
        OR !type::is_string($row.idempotency_key) OR string::trim($row.idempotency_key) = '' { RETURN false; };
    LET $key = crypto::sha256(array::join([
        'handshake.model-lane.authority.v1', $row.record_kind, $row.aggregate_id,
        $row.owner_account_id, $row.actor_principal_id, $row.authenticated_session_id,
        $row.access_space_id, $row.workspace_id], '\u0000'));
    IF record::id($row.id) != $key { RETURN false; };
    LET $ledger = $row.event_ledger_event_id;
    IF $ledger = NONE OR $row.event_id != record::id($ledger)
        OR $ledger.event_id != $row.event_id OR $row.event_seq != $ledger.event_sequence
        OR $row.transaction_seq != $row.event_seq OR $row.event_stream_version != 1
        OR $ledger.source_component != 'model_lane'
        OR !($ledger.event_type = 'MODEL_LANE_AUTHORITY_RECORDED' OR ($row.record_kind = 'message' AND $ledger.event_type = 'MODEL_LANE_MESSAGE_RECORDED'))
        OR $ledger.aggregate_type != $row.record_kind OR $ledger.aggregate_id != $row.aggregate_id
        OR $ledger.kernel_task_run_id != $row.run_id OR $ledger.payload.record_kind != $row.record_kind
        OR $ledger.payload.run_id != $row.run_id OR $ledger.payload.event_stream_version != 1
        OR $ledger.owner_account_id != $row.owner_account_id OR $ledger.actor_principal_id != $row.actor_principal_id
        OR $ledger.authenticated_session_id != $row.authenticated_session_id OR $ledger.access_space_id != $row.access_space_id
        OR $ledger.workspace_id != $row.workspace_id
        OR crypto::sha256($ledger.payload.event_payload_json) != $ledger.payload_hash { RETURN false; };
    LET $payload = encoding::json::decode($ledger.payload.event_payload_json);
    LET $record = encoding::json::decode($row.record_json);
    LET $body = IF $row.record_kind = 'message' { $record.inner } ELSE { $record };
    RETURN $payload.dexterity_kernel = 'Dexterity' AND $payload.owner_account_id = $row.owner_account_id
        AND $payload.actor_principal_id = $row.actor_principal_id
        AND $payload.authenticated_session_id = $row.authenticated_session_id
        AND $payload.access_space_id = $row.access_space_id AND $payload.workspace_id = $row.workspace_id
        AND $payload.record = $record AND $body.run_id = $row.run_id
        AND type::is_string($body.event_ledger_stream_id) AND string::trim($body.event_ledger_stream_id) != ''
        AND $ledger.session_run_id = $body.event_ledger_stream_id;
};
DEFINE TABLE OVERWRITE model_lane_recovery_order SCHEMAFULL
    PERMISSIONS FOR select, create, update WHERE fn::wp012_model_lane_original_operation($this, $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id)
        AND $wp012_original_purpose = 'recovery_execute' AND $wp012_original_action = 'update'
        AND $wp012_original_subject_kind = 'workspace'
        AND $wp012_original_capability = 'model_lane.recovery.execute'
        AND fn::wp012_context_coordination_fence($this, 'run', run_id, $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id, $wp012_fences)
    FOR delete NONE;
DEFINE EVENT OVERWRITE model_lane_recovery_order_fence ON TABLE model_lane_recovery_order
    WHEN $event IN ['CREATE', 'UPDATE'] THEN {
        IF !type::is_int($after.next_value) OR $after.next_value < 1
            OR ($event = 'CREATE' AND $after.next_value != 1)
            OR ($event = 'UPDATE' AND ($after.next_value != $before.next_value + 1
                OR $after.run_id != $before.run_id OR $after.owner_account_id != $before.owner_account_id
                OR $after.actor_principal_id != $before.actor_principal_id
                OR $after.authenticated_session_id != $before.authenticated_session_id
                OR $after.access_space_id != $before.access_space_id OR $after.workspace_id != $before.workspace_id)) {
            THROW 'HSK-403-PROTECTED-RESOURCE';
        };
    };

-- NEW Source027 candidate. Requires Account-owned private guard-scoped
-- wp012_validator_association binding, overwritten after ordinary bindings.
-- Required closed fields: operation_id, record_id, event_id, original_stream,
-- record_json, outer_json, original_scope, child_scope,
-- expected_child_create, expected_child_read.
-- No current product binding/admission or runtime proof is claimed.

DEFINE FUNCTION OVERWRITE fn::wp012_validator_association_snapshot($expected: object, $action: string, $capability: string) {
    IF $expected = NONE OR $expected.session_id != $auth.id
        OR $expected.account_id != $auth.account_id OR $expected.principal_id != $auth.principal_id
        OR $expected.access_space_id != $auth.access_space_id OR $expected.resource_kind != 'workspace'
        OR !fn::wp012_model_lane_original_grant($expected.resource_id, $expected.grant_id, $capability, $action) { RETURN false; };
    LET $grant = $expected.grant_id;
    LET $authority_session = $expected.session_id;
    LET $current = {
        grant_id: $grant, resource_id: $grant.resource_id, account_id: $grant.account_id,
        principal_id: $grant.principal_id, actor_kind: $grant.principal_id.actor_kind,
        actor_id: $grant.principal_id.actor_id, session_id: $authority_session, access_space_id: $grant.access_space_id,
        grant_version: $grant.grant_version,
        policy_versions: [$grant.policy_version, $grant.resource_id.policy_version, $grant.account_id.policy_version,
            $grant.principal_id.policy_version, $grant.access_space_id.policy_version, $authority_session.policy_version],
        revocation_epochs: [$grant.account_id.revocation_epoch, $grant.principal_id.revocation_epoch,
            $grant.access_space_id.revocation_epoch, $authority_session.account_revocation_epoch,
            $authority_session.principal_revocation_epoch, $authority_session.space_revocation_epoch],
        actions: $grant.actions, capability_ids: $grant.capability_ids, delegation_chain: $grant.delegation_chain,
        session_capabilities: $authority_session.delegated_capabilities,
        principal_capabilities: $grant.principal_id.delegated_capabilities,
        capability_profile_id: $grant.principal_id.capability_profile_id,
        statuses: [$grant.status, $grant.resource_id.lifecycle_state, $grant.account_id.status,
            $grant.principal_id.status, $grant.access_space_id.status],
        resource_kind: $grant.resource_id.resource_kind, grant_expires_at: $grant.expires_at,
        session_expires_at: $authority_session.expires_at,
        administration_lifetime: $grant.resource_id.account_administration_lifetime
    };
    RETURN $current = $expected;
};

DEFINE FUNCTION OVERWRITE fn::wp012_validator_association_authority($write: bool, $wp012_original_resource: any, $wp012_original_grant: any, $wp012_original_session: any, $wp012_original_workspace: any, $wp012_original_capability: any, $wp012_original_action: any, $wp012_validator_association: any) {
    LET $binding = $wp012_validator_association;
    IF $binding = NONE OR !type::is_object($binding)
        OR array::sort(object::keys($binding)) != ['child_scope', 'event_id', 'expected_child_create',
            'expected_child_read', 'operation_id', 'original_scope', 'original_stream', 'outer_json',
            'record_id', 'record_json']
        OR !type::is_string($binding.operation_id) OR !string::is_uuid($binding.operation_id)
        OR !type::is_string($binding.event_id) OR string::trim($binding.event_id) = ''
        OR !type::is_string($binding.original_stream) OR string::trim($binding.original_stream) = ''
        OR !fn::mt109_live_session() { RETURN false; };
    LET $child = $binding.child_scope;
    LET $original = $binding.original_scope;
    IF $child.owner_account_id != record::id($auth.account_id)
        OR $child.actor_principal_id != record::id($auth.principal_id)
        OR $child.authenticated_session_id != record::id($auth.id)
        OR $child.access_space_id != record::id($auth.access_space_id)
        OR $child.owner_account_id != $original.owner_account_id
        OR $child.access_space_id != $original.access_space_id
        OR $child.workspace_id != $original.workspace_id
        OR $auth.parent_session_id != type::record('authenticated_sessions', $original.authenticated_session_id)
        OR !($auth.ancestor_session_ids CONTAINS $auth.parent_session_id)
        OR $wp012_original_workspace != $child.workspace_id
        OR $wp012_original_session != $child.authenticated_session_id
        OR !fn::wp012_validator_association_snapshot($binding.expected_child_create, 'create', 'fs.write')
        OR !fn::wp012_validator_association_snapshot($binding.expected_child_read, 'read', 'fs.read')
        OR $binding.expected_child_create.resource_id != $binding.expected_child_read.resource_id
        OR $binding.expected_child_create.resource_id != type::record('protected_resources', $wp012_original_resource)
        OR fn::wp012_model_lane_resource_domain($binding.expected_child_create.resource_id,
            $child.workspace_id, 'workspace', $child.workspace_id) = NONE { RETURN false; };
    LET $current_create = $wp012_original_action = 'create' AND $wp012_original_capability = 'fs.write'
        AND type::record('resource_grants', $wp012_original_grant) = $binding.expected_child_create.grant_id;
    LET $current_read = $wp012_original_action = 'read' AND $wp012_original_capability = 'fs.read'
        AND type::record('resource_grants', $wp012_original_grant) = $binding.expected_child_read.grant_id;
    IF ($write AND !$current_create) OR (!$write AND !($current_create OR $current_read)) { RETURN false; };
    LET $record = encoding::json::decode($binding.record_json);
    LET $body = $record.association;
    LET $outer = encoding::json::decode($binding.outer_json);
    LET $payload = encoding::json::decode($outer.event_payload_json);
    LET $key = crypto::sha256(array::join(['handshake.model-lane.authority.v1', 'producer_association',
        $binding.operation_id, $original.owner_account_id, $original.actor_principal_id,
        $original.authenticated_session_id, $original.access_space_id, $original.workspace_id], '\u0000'));
    RETURN $binding.record_id = $key AND $body.format_version = 1
        AND <string>$body.original_operation_id = $binding.operation_id
        AND $body.original_issuer = $original AND $body.child_scope = $child
        AND $record.run_id = $body.run.run_id AND $record.event_ledger_stream_id = $binding.original_stream
        AND $body.cleanup.child_principal_id = $child.actor_principal_id
        AND $body.cleanup.child_session_id = $child.authenticated_session_id
        AND $body.cleanup.full_canonical_cleanup_inventory.original_association_event_id = $binding.event_id
        AND array::sort(object::keys($record)) = ['association', 'event_ledger_stream_id', 'run_id']
        AND array::sort(object::keys($outer)) = ['event_payload_json', 'event_stream_version',
            'issuance_operation_id', 'record_kind', 'run_id']
        AND $outer.record_kind = 'producer_association' AND $outer.event_stream_version = 1
        AND <string>$outer.issuance_operation_id = $binding.operation_id AND $outer.run_id = $record.run_id
        AND array::sort(object::keys($payload)) = ['access_space_id', 'actor_principal_id',
            'authenticated_session_id', 'causation_ref', 'dexterity_kernel', 'original_operation_id',
            'owner_account_id', 'record', 'request_id', 'trace_id', 'workspace_id']
        AND $payload.dexterity_kernel = 'Dexterity' AND $payload.record = $record
        AND <string>$payload.original_operation_id = $binding.operation_id
        AND $payload.request_id = $body.request_id AND $payload.causation_ref = $body.causation_ref
        AND $payload.trace_id = $body.run.trace_id
        AND $payload.owner_account_id = $original.owner_account_id
        AND $payload.actor_principal_id = $original.actor_principal_id
        AND $payload.authenticated_session_id = $original.authenticated_session_id
        AND $payload.access_space_id = $original.access_space_id AND $payload.workspace_id = $original.workspace_id;
};

DEFINE FUNCTION OVERWRITE fn::wp012_validator_association_ledger($row: object, $write: bool, $wp012_original_resource: any, $wp012_original_grant: any, $wp012_original_session: any, $wp012_original_workspace: any, $wp012_original_capability: any, $wp012_original_action: any, $wp012_validator_association: any) {
    IF !fn::wp012_validator_association_authority($write, $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_validator_association) { RETURN false; };
    LET $binding = $wp012_validator_association;
    LET $scope = $binding.original_scope;
    LET $record = encoding::json::decode($binding.record_json);
    LET $outer = encoding::json::decode($binding.outer_json);
    RETURN $row.aggregate_type = 'producer_association' AND $row.aggregate_id = $binding.operation_id
        AND $row.event_id = $binding.event_id AND record::id($row.id) = $binding.event_id
        AND $row.event_type = 'MODEL_LANE_AUTHORITY_RECORDED' AND $row.event_version = 'kernel_event_v1'
        AND $row.idempotency_key = $binding.event_id AND $row.source_component = 'model_lane'
        AND $row.kernel_task_run_id = $record.run_id AND $row.session_run_id = $binding.original_stream
        AND $row.event_sequence > 0 AND $row.actor_kind = 'principal'
        AND $row.actor_id = $scope.actor_principal_id AND $row.wsids = [$scope.workspace_id]
        AND $row.owner_account_id = $scope.owner_account_id AND $row.actor_principal_id = $scope.actor_principal_id
        AND $row.authenticated_session_id = $scope.authenticated_session_id
        AND $row.access_space_id = $scope.access_space_id AND $row.workspace_id = $scope.workspace_id
        AND $row.authority_session_id = $auth.id
        AND $row.authority_resource_id = $binding.expected_child_create.resource_id
        AND $row.authority_grant_id = $binding.expected_child_create.grant_id
        AND $row.authority_action = 'create' AND $row.authority_capability_id = 'fs.write'
        AND $row.payload = $outer AND $row.payload_hash = crypto::sha256($outer.event_payload_json);
};

DEFINE FUNCTION OVERWRITE fn::wp012_validator_association_record($row: object, $write: bool, $wp012_original_resource: any, $wp012_original_grant: any, $wp012_original_session: any, $wp012_original_workspace: any, $wp012_original_capability: any, $wp012_original_action: any, $wp012_validator_association: any) {
    IF !fn::wp012_validator_association_authority($write, $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_validator_association) { RETURN false; };
    LET $binding = $wp012_validator_association;
    LET $scope = $binding.original_scope;
    LET $record = encoding::json::decode($binding.record_json);
    LET $ledger = $row.event_ledger_event_id;
    LET $ledger_row = $ledger.*;
    RETURN $row.record_kind = 'producer_association' AND record::id($row.id) = $binding.record_id
        AND $row.aggregate_id = $binding.operation_id AND $row.idempotency_key = $record.association.idempotency_key
        AND $row.run_id = $record.run_id AND $row.record_json = $binding.record_json
        AND $row.owner_account_id = $scope.owner_account_id AND $row.actor_principal_id = $scope.actor_principal_id
        AND $row.authenticated_session_id = $scope.authenticated_session_id
        AND $row.access_space_id = $scope.access_space_id AND $row.workspace_id = $scope.workspace_id
        AND $row.event_id = $binding.event_id AND $ledger = type::record('kernel_event_ledger', $binding.event_id)
        AND $ledger_row != NONE AND fn::wp012_validator_association_ledger($ledger_row, false, $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_validator_association)
        AND $row.event_seq = $ledger.event_sequence AND $row.transaction_seq = $row.event_seq
        AND $row.event_stream_version = 1;
};

DEFINE FUNCTION OVERWRITE fn::wp012_cloud_revocation_cleanup_witness($scope: object, $run_id: string, $aggregate_id: string, $receipt: object, $event_seq: int, $wp012_original_resource: any, $wp012_original_grant: any, $wp012_original_session: any, $wp012_original_workspace: any, $wp012_original_capability: any, $wp012_original_action: any, $wp012_original_purpose: any, $wp012_original_subject_kind: any, $wp012_original_subject_id: any, $wp012_fences: any, $expected_last_event_seq: any) {
    IF $wp012_original_purpose != 'cloud_consent_revocation' OR $wp012_original_subject_kind != 'workspace'
        OR $wp012_original_action != 'update' OR $wp012_original_capability != 'fs.write'
        OR !fn::wp012_context_coordination_fence($scope, 'workspace', $scope.workspace_id, $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id, $wp012_fences) { RETURN false; };
    IF $receipt.schema_id != 'hsk.swarm_session_cleanup_receipt@1'
        OR array::len(array::filter(object::keys($receipt), |$key| $key NOT IN ['schema_id', 'instance_id', 'lane_id',
            'process_uuid', 'terminal_event_id', 'resource_evicted_event_id', 'status', 'terminal_state', 'reason', 'exit_code', 'last_error'])) != 0
        OR !type::is_string($receipt.instance_id) OR string::trim($receipt.instance_id) = ''
        OR !type::is_string($receipt.lane_id) OR string::trim($receipt.lane_id) = ''
        OR !type::is_string($receipt.reason) OR string::trim($receipt.reason) = ''
        OR $receipt.terminal_state != 'Cancelled' OR !type::is_int($receipt.exit_code) OR $receipt.exit_code != -1
        OR $receipt.status NOT IN ['cleanup_pending', 'teardown_succeeded', 'exact_process_reclaim_succeeded', 'completed'] { RETURN false; };
    LET $ids = [$receipt.process_uuid, $receipt.terminal_event_id, $receipt.resource_evicted_event_id];
    IF array::len(array::filter($ids, |$id| type::is_string($id)
            AND string::matches($id, '^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$'))) != 3
        OR array::len(array::distinct($ids)) != 3
        OR $aggregate_id != string::concat('session-cleanup:', $receipt.instance_id, ':', $receipt.process_uuid) { RETURN false; };
    LET $has_error = $receipt.last_error != NONE AND $receipt.last_error != NULL;
    IF ($has_error AND (!type::is_string($receipt.last_error) OR string::trim($receipt.last_error) = ''))
        OR ($receipt.status = 'completed' AND $has_error)
        OR ($receipt.status = 'exact_process_reclaim_succeeded' AND !$has_error) { RETURN false; };

    LET $lanes = SELECT * FROM model_lane_cloud_authority WHERE kind = 'cloud_lane' AND aggregate_id = $receipt.lane_id
        AND run_id = $run_id AND owner_account_id = $scope.owner_account_id AND actor_principal_id = $scope.actor_principal_id
        AND authenticated_session_id = $scope.authenticated_session_id AND access_space_id = $scope.access_space_id
        AND workspace_id = $scope.workspace_id LIMIT 2;
    IF array::len($lanes) != 1 OR !fn::wp012_cloud_authority_read($lanes[0], $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id, $wp012_fences, $expected_last_event_seq) { RETURN false; };
    LET $lane = encoding::json::decode($lanes[0].record_json);
    IF $lane.lane_id != $receipt.lane_id OR $lane.run_id != $run_id
        OR $lane.model_session_id != string::concat('swarm-session:', $receipt.instance_id)
        OR $lane.process_ownership_ref != string::concat('process-ledger://', $receipt.process_uuid)
        OR !type::is_string($lane.consent_receipt_ref) OR string::trim($lane.consent_receipt_ref) = ''
        OR !type::is_string($lane.projection_plan_ref) OR string::trim($lane.projection_plan_ref) = '' { RETURN false; };
    LET $consents = SELECT * FROM model_lane_cloud_authority WHERE kind IN ['consent_receipt', 'consent_revocation']
        AND aggregate_id = $lane.consent_receipt_ref AND consent_receipt_id = $lane.consent_receipt_ref
        AND projection_plan_id = $lane.projection_plan_ref AND run_id = $run_id
        AND owner_account_id = $scope.owner_account_id AND actor_principal_id = $scope.actor_principal_id
        AND authenticated_session_id = $scope.authenticated_session_id AND access_space_id = $scope.access_space_id
        AND workspace_id = $scope.workspace_id LIMIT 3;
    LET $originals = array::filter($consents, |$row| $row.kind = 'consent_receipt');
    LET $revocations = array::filter($consents, |$row| $row.kind = 'consent_revocation');
    IF array::len($originals) != 1 OR array::len($revocations) != 1
        OR !fn::wp012_cloud_authority_read($originals[0], $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id, $wp012_fences, $expected_last_event_seq) OR !fn::wp012_cloud_authority_read($revocations[0], $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id, $wp012_fences, $expected_last_event_seq) { RETURN false; };
    LET $base = encoding::json::decode($originals[0].record_json);
    LET $revoked = encoding::json::decode($revocations[0].record_json);
    LET $envelope = encoding::json::decode($revocations[0].event_payload_json);
    LET $reason = $revoked.diagnostic_payload.revocation_reason;
    LET $base_targets = IF $base.target_bindings = NONE { [] } ELSE { $base.target_bindings };
    LET $revoked_targets = IF $revoked.target_bindings = NONE { [] } ELSE { $revoked.target_bindings };
    RETURN $revocations[0].event_seq > $originals[0].event_seq AND $revocations[0].event_seq > $lanes[0].event_seq
        AND $event_seq > $revocations[0].event_seq
        AND $envelope.schema_id = 'hsk.model_lane_cloud_consent_receipt@2' AND $envelope.dexterity_kernel = 'Dexterity'
        AND $envelope.reason_code = 'CX-MM-007' AND $envelope.revocation_ref = $revoked.revocation_ref
        AND $revoked.status = 'revoked' AND $revoked.approved = false
        AND $revoked.event_ledger_stream_id = $base.event_ledger_stream_id
        AND $revoked.approver = $base.approver AND $revoked.scope_hash = $base.scope_hash
        AND $revoked.consent_scope = $base.consent_scope AND type::is_array($base_targets) AND $base_targets = $revoked_targets
        AND type::is_string($reason) AND string::trim($reason) != ''
        AND $receipt.reason = string::concat('CX-MM-007 cloud consent revoked: ', $reason);
};

DEFINE FUNCTION OVERWRITE fn::wp012_cloud_revocation_cleanup_event($event: object, $scope: object, $run_id: string, $aggregate_id: string, $wp012_original_resource: any, $wp012_original_grant: any) {
    IF $event.aggregate_type != 'session_cleanup_receipt' OR $event.aggregate_id != $aggregate_id
        OR $event.kernel_task_run_id != $run_id OR $event.session_run_id != $run_id OR $event.source_component != 'model_lane'
        OR $event.owner_account_id != $scope.owner_account_id OR $event.actor_principal_id != $scope.actor_principal_id
        OR $event.authenticated_session_id != $scope.authenticated_session_id
        OR $event.access_space_id != $scope.access_space_id OR $event.workspace_id != $scope.workspace_id
        OR $event.wsids != [$scope.workspace_id] OR $event.actor_kind != 'principal' OR $event.actor_id != $scope.actor_principal_id
        OR $event.authority_session_id != $auth.id
        OR $event.authority_resource_id != type::record('protected_resources', $wp012_original_resource)
        OR $event.authority_grant_id != type::record('resource_grants', $wp012_original_grant)
        OR $event.authority_action != 'update' OR $event.authority_capability_id != 'fs.write'
        OR $event.event_version != 'kernel_event_v1' OR $event.event_id != record::id($event.id)
        OR $event.idempotency_key != $event.event_id OR $event.event_sequence <= 0 OR $event.correlation_id != NONE
        OR !type::is_object($event.payload) OR !type::is_string($event.payload.event_payload_json)
        OR array::sort(object::keys($event.payload)) != ['event_payload_json', 'event_stream_version', 'record_kind', 'run_id']
        OR $event.payload.record_kind != 'session_cleanup_receipt' OR $event.payload.run_id != $run_id
        OR !type::is_int($event.payload.event_stream_version) OR $event.payload_hash != crypto::sha256($event.payload.event_payload_json) { RETURN false; };
    RETURN ($event.event_type = 'MODEL_LANE_AUTHORITY_RECORDED' AND $event.payload.event_stream_version = 1 AND $event.causation_id = NONE)
        OR ($event.event_type = 'MODEL_LANE_AUTHORITY_REPLACED' AND $event.payload.event_stream_version > 1
            AND type::is_string($event.causation_id) AND string::trim($event.causation_id) != '' AND $event.causation_id != $event.event_id);
};

DEFINE FUNCTION OVERWRITE fn::wp012_cloud_revocation_cleanup_transition($before: object, $after: object) {
    IF $before.status NOT IN ['cleanup_pending', 'teardown_succeeded', 'exact_process_reclaim_succeeded'] { RETURN false; };
    LET $previous = object::from_entries(array::filter(object::entries($before), |$entry| $entry[0] NOT IN ['status', 'last_error']));
    LET $next = object::from_entries(array::filter(object::entries($after), |$entry| $entry[0] NOT IN ['status', 'last_error']));
    RETURN $previous = $next AND ($after.status IN ['cleanup_pending', 'completed']
        OR ($after.status = 'teardown_succeeded' AND $before.status IN ['cleanup_pending', 'teardown_succeeded'])
        OR ($after.status = 'exact_process_reclaim_succeeded' AND $before.status = 'cleanup_pending'));
};

DEFINE FUNCTION OVERWRITE fn::wp012_cloud_revocation_cleanup_projection($row: object, $operation: string, $wp012_original_resource: any, $wp012_original_grant: any, $wp012_original_session: any, $wp012_original_workspace: any, $wp012_original_capability: any, $wp012_original_action: any, $wp012_original_purpose: any, $wp012_original_subject_kind: any, $wp012_original_subject_id: any, $wp012_fences: any, $record_kind: any, $aggregate_id: any, $record_json: any, $event_id: any, $expected_event_stream_version: any, $expected_last_event_seq: any) {
    IF $row.record_kind != 'session_cleanup_receipt' OR $record_kind != $row.record_kind
        OR $aggregate_id != $row.aggregate_id OR $row.idempotency_key != string::concat('session-cleanup:', $row.aggregate_id)
        OR record::id($row.id) != crypto::sha256(array::join(['handshake.model-lane.authority.v1', 'session_cleanup_receipt',
            $row.aggregate_id, $row.owner_account_id, $row.actor_principal_id, $row.authenticated_session_id, $row.access_space_id, $row.workspace_id], '\u0000')) { RETURN false; };
    LET $receipt = encoding::json::decode($row.record_json);
    IF !type::is_object($receipt) OR !fn::wp012_cloud_revocation_cleanup_witness($row, $row.run_id, $row.aggregate_id, $receipt, $row.event_seq, $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id, $wp012_fences, $expected_last_event_seq)
        OR $row.search_terms != [string::concat('instance_id=', $receipt.instance_id), string::concat('process_uuid=', $receipt.process_uuid),
            string::concat('status=', $receipt.status)] { RETURN false; };
    LET $event = SELECT * FROM ONLY $row.event_ledger_event_id;
    IF $event = NONE OR !fn::wp012_cloud_revocation_cleanup_event($event, $row, $row.run_id, $row.aggregate_id, $wp012_original_resource, $wp012_original_grant)
        OR $row.event_id != $event.event_id OR $row.event_ledger_event_id != type::record('kernel_event_ledger', $row.event_id)
        OR $row.event_seq != $event.event_sequence OR $row.transaction_seq != $row.event_seq
        OR $row.event_stream_version != $event.payload.event_stream_version OR $row.record_json != $event.payload.event_payload_json { RETURN false; };
    IF $operation = 'create' { RETURN $row.event_stream_version = 1 AND $receipt.status = 'cleanup_pending'; };
    IF $row.event_stream_version = 1 {
        IF $receipt.status != 'cleanup_pending' { RETURN false; };
    } ELSE {
        LET $prior = SELECT * FROM ONLY type::record('kernel_event_ledger', $event.causation_id);
        IF $prior = NONE OR !fn::wp012_cloud_revocation_cleanup_event($prior, $row, $row.run_id, $row.aggregate_id, $wp012_original_resource, $wp012_original_grant)
            OR $prior.payload.event_stream_version != $row.event_stream_version - 1 OR $prior.event_sequence >= $row.event_seq
            OR !fn::wp012_cloud_revocation_cleanup_transition(encoding::json::decode($prior.payload.event_payload_json), $receipt) { RETURN false; };
    };
    IF $operation != 'update' { RETURN $operation = 'read'; };
    IF !type::is_int($expected_event_stream_version) OR $expected_event_stream_version < 1 OR !type::is_string($event_id)
        OR !type::is_string($record_json) { RETURN false; };
    LET $next = SELECT * FROM ONLY type::record('kernel_event_ledger', $event_id);
    IF $next = NONE OR !fn::wp012_cloud_revocation_cleanup_event($next, $row, $row.run_id, $row.aggregate_id, $wp012_original_resource, $wp012_original_grant)
        OR $next.payload.event_stream_version != $expected_event_stream_version + 1 OR $next.payload.event_payload_json != $record_json { RETURN false; };
    IF $row.event_id = $next.event_id { RETURN $row.event_stream_version = $expected_event_stream_version + 1; };
    RETURN $row.event_stream_version = $expected_event_stream_version AND $next.causation_id = $row.event_id
        AND $next.event_sequence > $row.event_seq
        AND fn::wp012_cloud_revocation_cleanup_transition($receipt, encoding::json::decode($record_json));
};

DEFINE TABLE OVERWRITE wp012_runtime_instance_seen_dead SCHEMAFULL PERMISSIONS NONE;

DEFINE FIELD OVERWRITE runtime_instance_id ON wp012_runtime_instance_seen_dead TYPE uuid READONLY ASSERT <string>$value = record::id($this.id);

DEFINE FIELD OVERWRITE host_scope_sha256 ON wp012_runtime_instance_seen_dead TYPE string READONLY ASSERT string::len($value) = 64;

DEFINE FIELD OVERWRITE seen_dead_at ON wp012_runtime_instance_seen_dead TYPE datetime READONLY DEFAULT time::now();

DEFINE FIELD OVERWRITE proof ON wp012_runtime_instance_seen_dead TYPE 'loopback_lease_free_twice' READONLY;

DEFINE FUNCTION OVERWRITE fn::wp012_process_end_proven($row: object) {
    -- The twin of stop_proves_process_end in process_ledger.rs. A source test compares the words of both.
    IF !type::is_datetime($row.started_at) OR !type::is_datetime($row.stopped_at) OR $row.stopped_at < $row.started_at
        OR !type::is_string($row.stop_reason) OR string::trim($row.stop_reason) = ''
        OR string::starts_with($row.stop_reason, 'reclaim_')
        OR $row.stop_reason IN ['kill_succeeded_pending_stop', 'reserved-lifecycle-holder-dropped'] { RETURN false; };
    RETURN type::is_int($row.exit_code) OR string::starts_with($row.stop_reason, 'official_cli_bridge_')
        OR $row.stop_reason IN ['in_process_runtime_ended', 'status:ended', 'status:killed:kill', 'status:killed:term', 'status:killed:int', 'kill:kill', 'pidless-session-start-durability-timeout-aborted', 'genie_x_child_reaped', 'genie-x-session-closed', 'observed_ended'];
};

DEFINE FUNCTION OVERWRITE fn::wp012_cleanup_stop($stop: object) {
    -- The STOP of a process that did the work of a lane. A crash watcher does none.
    RETURN $stop.sandbox_adapter_id NOT IN ['palmistry-watcher', 'palmistry_watcher'] AND fn::wp012_process_end_proven($stop);
};

DEFINE FUNCTION OVERWRITE fn::wp012_cleanup_stop_word($reason: any) {
    -- A STOP can hold free text of a provider. Everybody who may read the lane reads the mark, so it holds only known words.
    RETURN IF type::is_string($reason) AND ($reason IN ['in_process_runtime_ended', 'status:ended', 'status:killed:kill', 'status:killed:term',
        'status:killed:int', 'kill:kill', 'pidless-session-start-durability-timeout-aborted', 'genie_x_child_reaped', 'genie-x-session-closed',
        'observed_ended', 'reclaim', 'completed'] OR string::matches($reason, '^official_cli_bridge_[a-z_]{1,64}$')) { $reason } ELSE { 'other' };
};

DEFINE FUNCTION OVERWRITE fn::wp012_cleanup_access($row: object, $operation: object) {
    -- The clean-up after a crash ends open lanes that an earlier login of the same person left behind, as the login that acts now.
    -- Here: the same person, the same workspace, another login. fn::wp012_model_lane_original_grant checks the live session.
    IF $auth = NONE OR $operation.purpose != 'lane_cleanup' OR $operation.action != 'create' OR $operation.capability != 'fs.write'
        OR ($operation.subject_kind ?? 'workspace') != 'workspace' OR ($operation.subject_id ?? $row.workspace_id) != $row.workspace_id
        OR $operation.workspace_id != $row.workspace_id OR $operation.session_id != record::id($auth.id)
        OR !type::is_string($operation.resource_id) OR !type::is_string($operation.grant_id)
        OR $auth.authentication_strength = 'local_delegated_opaque' OR $auth.parent_session_id != NONE
        OR $row.owner_account_id != record::id($auth.account_id) OR $row.actor_principal_id != record::id($auth.principal_id)
        OR $row.access_space_id != record::id($auth.access_space_id) OR !type::is_string($row.authenticated_session_id)
        OR $row.authenticated_session_id = record::id($auth.id) { RETURN false; };
    LET $resource = type::record('protected_resources', $operation.resource_id);
    LET $grant = type::record('resource_grants', $operation.grant_id);
    RETURN fn::wp012_model_lane_resource_domain($resource, $row.workspace_id, 'workspace', $row.workspace_id) != NONE
        AND fn::wp012_model_lane_original_grant($resource, $grant, 'fs.write', 'create')
        AND fn::mt109_has_workspace_access($row.workspace_id, 'create', 'fs.write');
};

DEFINE FUNCTION OVERWRITE fn::wp012_cleanup_owner($stop: object, $instance: any) {
    -- The program that owned the process was seen dead, and no other process of the same model session is open.
    -- wp012_runtime_instance_seen_dead has a row for each program of this host whose lease was free twice. No login can write it.
    IF $stop.owner_runtime_instance_id = NONE OR !type::is_string($stop.owner_host_scope_id)
        OR !type::is_string($instance) OR string::len($instance) = 0 { RETURN false; };
    LET $dead = (SELECT * FROM ONLY type::record('wp012_runtime_instance_seen_dead', <string>$stop.owner_runtime_instance_id));
    IF $dead = NONE OR $dead.host_scope_sha256 != crypto::sha256($stop.owner_host_scope_id) { RETURN false; };
    LET $owner = $stop.owner_runtime_instance_id;
    LET $host = $stop.owner_host_scope_id;
    LET $process = $stop.process_uuid;
    LET $siblings = SELECT * FROM kernel_process_lifecycle WHERE owner_runtime_instance_id = $owner AND owner_host_scope_id = $host
        AND process_uuid != $process AND sandbox_adapter_id NOT IN ['palmistry-watcher', 'palmistry_watcher']
        AND (metadata.instance_id = $instance OR metadata.session_id = $instance OR parent_process_id = $process);
    FOR $sibling IN $siblings {
        IF !fn::wp012_cleanup_stop($sibling) { RETURN false; };
    };
    RETURN true;
};

DEFINE FUNCTION OVERWRITE fn::wp012_cleanup_fenced($row: object, $lane: any) {
    -- Whether an operation of the earlier login still holds the run, the lane or the workspace. Each is one read by key.
    FOR $domain IN [['run', $row.run_id], ['lane', $lane], ['workspace', $row.workspace_id]] {
        IF type::is_string($domain[1]) {
            LET $held = (SELECT * FROM ONLY type::record('model_lane_context_coordination', fn::wp012_context_coordination_key({
                owner_account_id: $row.owner_account_id, actor_principal_id: $row.actor_principal_id,
                authenticated_session_id: $row.authenticated_session_id, access_space_id: $row.access_space_id,
                workspace_id: $row.workspace_id, domain_kind: $domain[0], domain_id: $domain[1] })));
            IF $held != NONE AND $held.state = 'held' AND $held.deadline > time::now() { RETURN true; };
        };
    };
    RETURN false;
};

DEFINE FUNCTION OVERWRITE fn::wp012_cleanup_receipt_key($row: object, $name: string) {
    -- The record key of the clean-up receipt $name with the five ids of $row, as stable_record_id in model_lane.rs builds it.
    RETURN crypto::sha256(array::join(['handshake.model-lane.authority.v1', 'session_cleanup_receipt', $name,
        $row.owner_account_id, $row.actor_principal_id, $row.authenticated_session_id, $row.access_space_id, $row.workspace_id], '\u0000'));
};

DEFINE FUNCTION OVERWRITE fn::wp012_cleanup_same_stop($mark: object, $stop: object) {
    -- The mark names exactly the stored STOP.
    RETURN type::is_string($mark.process_uuid) AND type::is_string($mark.stopped_at)
        AND type::uuid($mark.process_uuid) = $stop.process_uuid AND type::datetime($mark.stopped_at) = $stop.stopped_at
        AND $mark.stop_reason = fn::wp012_cleanup_stop_word($stop.stop_reason)
        AND ($mark.exit_code ?? NONE) = ($stop.exit_code ?? NONE);
};

DEFINE FUNCTION OVERWRITE fn::wp012_cleanup_proof($lane: object) {
    -- The end that the clean-up must write for this open lane, from stored facts alone. NONE when one of them is missing.
    -- A recorded end wins. Without one only the end of the process is known, so the lane failed.
    IF $lane.record_kind != 'lane' OR !type::is_string($lane.record_json) { RETURN NONE; };
    LET $body = encoding::json::decode($lane.record_json);
    IF !type::is_object($body) OR $body.status NOT IN ['planned', 'ready', 'running', 'waiting', 'reclaimable']
        OR !type::is_string($body.process_ownership_ref)
        OR !string::matches($body.process_ownership_ref, '^process-ledger://[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$')
        OR !type::is_string($body.model_session_id) OR !string::starts_with($body.model_session_id, 'swarm-session:')
        OR string::len($body.model_session_id) < 15 { RETURN NONE; };
    LET $process = string::slice($body.process_ownership_ref, 17);
    LET $instance = string::slice($body.model_session_id, 14);
    LET $stops = SELECT * FROM kernel_process_lifecycle WHERE process_uuid = type::uuid($process)
        AND owner_account_id = $lane.owner_account_id AND actor_principal_id = $lane.actor_principal_id
        AND authenticated_session_id = $lane.authenticated_session_id
        AND access_space_id = $lane.access_space_id AND workspace_id = $lane.workspace_id LIMIT 2;
    IF array::len($stops) != 1 { RETURN NONE; };
    LET $stop = $stops[0];
    IF !fn::wp012_cleanup_stop($stop) OR !fn::wp012_cleanup_owner($stop, $instance)
        OR fn::wp012_cleanup_fenced($lane, $lane.aggregate_id) { RETURN NONE; };
    LET $cloud = $body.runtime_binding = 'cloud';
    IF $cloud AND ($body.status != 'ready' OR $lane.event_stream_version != 1) { RETURN NONE; };
    -- An older form of the receipt has the instance as its name.
    LET $name = string::concat('session-cleanup:', $instance, ':', $process);
    LET $named = (SELECT * FROM ONLY type::record('model_lane_authority', fn::wp012_cleanup_receipt_key($lane, $name)));
    LET $older = (SELECT * FROM ONLY type::record('model_lane_authority', fn::wp012_cleanup_receipt_key($lane, $instance)));
    IF $named != NONE AND $older != NONE { RETURN NONE; };
    LET $receipt = $named ?? $older;
    -- The terminal payload of a cloud lane carries the word of its status as the reason.
    IF $receipt = NONE {
        RETURN { cause: 'end_not_recorded', status: 'failed', receipt_id: $name, stop: $stop,
            reason: IF $cloud { 'failed' } ELSE { 'process ended before the end of the session was stored' } };
    };
    LET $stored = encoding::json::decode($receipt.record_json);
    LET $event = (SELECT * FROM ONLY $receipt.event_ledger_event_id);
    IF !type::is_object($stored) OR $event = NONE OR $event.authority_session_id != NONE OR $event.authority_grant_id != NONE
        OR $event.authority_resource_id != NONE OR $event.authority_action != NONE OR $event.authority_capability_id != NONE
        OR ($stored.closed_by ?? NONE) != NONE OR $stored.process_uuid != $process OR $stored.instance_id != $instance
        OR ($stored.lane_id ?? $lane.aggregate_id) != $lane.aggregate_id
        OR $stored.terminal_state NOT IN ['Completed', 'Failed', 'Cancelled'] OR ($cloud AND $stored.terminal_state = 'Completed')
        OR !type::is_string($stored.reason) OR string::trim($stored.reason) = ''
        OR $stored.status NOT IN ['cleanup_pending', 'teardown_succeeded', 'exact_process_reclaim_succeeded'] { RETURN NONE; };
    LET $status = string::lowercase($stored.terminal_state);
    RETURN { cause: 'stored_end', status: $status, receipt_id: $receipt.aggregate_id, stop: $stop,
        reason: IF $cloud { $status } ELSE { $stored.reason } };
};

DEFINE FUNCTION OVERWRITE fn::wp012_model_lane_cleanup_end($row: object) {
    -- The event that ended a lane for the clean-up. It names no right, because the earlier login allowed nothing. Returns the
    -- event of the launch that it ends: the right of that launch decides who may read the end. NONE for every other event.
    -- It reads neither the process row nor the receipt: a later purge of them must not hide the lane.
    IF $row.source_component != 'model_lane' OR $row.event_type != 'MODEL_LANE_AUTHORITY_REPLACED' OR $row.aggregate_type != 'lane'
        OR $row.authority_session_id != NONE OR $row.authority_resource_id != NONE OR $row.authority_grant_id != NONE
        OR $row.authority_action != NONE OR $row.authority_capability_id != NONE
        OR !type::is_object($row.payload) OR !type::is_string($row.payload.event_payload_json)
        OR !type::is_string($row.authenticated_session_id) OR !type::is_string($row.causation_id) OR $row.causation_id = $row.event_id
        OR $row.event_id != record::id($row.id) OR !string::starts_with($row.event_id, 'evt-model-lane-')
        OR $row.idempotency_key != $row.event_id OR $row.event_version != 'kernel_event_v1'
        OR $row.actor_kind != 'principal' OR $row.actor_id != $row.actor_principal_id OR $row.wsids != [$row.workspace_id]
        OR $row.payload.record_kind != 'lane' OR $row.payload.run_id != $row.kernel_task_run_id
        OR crypto::sha256($row.payload.event_payload_json) != $row.payload_hash { RETURN NONE; };
    LET $payload = encoding::json::decode($row.payload.event_payload_json);
    LET $mark = $payload.closed_by;
    IF !type::is_object($mark) OR $mark.by != 'session_clean_up' OR $mark.cause NOT IN ['stored_end', 'end_not_recorded']
        OR array::sort(object::keys($mark)) != ['by', 'cause', 'cleanup_receipt_id', 'exit_code', 'grant_id', 'process_uuid',
            'resource_id', 'session_id', 'stop_reason', 'stopped_at']
        OR array::len(array::filter(object::entries($mark), |$entry| {
            $entry[0] != 'exit_code' AND (!type::is_string($entry[1]) OR $entry[1] = '') })) > 0 { RETURN NONE; };
    LET $launch = (SELECT * FROM ONLY type::record('kernel_event_ledger', $row.causation_id));
    IF $launch = NONE OR $launch.source_component != 'model_lane' OR $launch.aggregate_type != 'lane'
        OR $launch.event_type NOT IN ['MODEL_LANE_AUTHORITY_RECORDED', 'MODEL_LANE_AUTHORITY_REPLACED']
        OR $launch.event_version != 'kernel_event_v1' OR $launch.event_id != $row.causation_id OR $launch.idempotency_key != $launch.event_id
        OR $launch.authority_session_id != type::record('authenticated_sessions', $row.authenticated_session_id)
        OR $launch.authority_resource_id = NONE OR $launch.authority_grant_id = NONE
        OR $launch.authority_action != 'create' OR $launch.authority_capability_id != 'fs.write'
        OR $launch.event_sequence >= $row.event_sequence
        OR $launch.payload.event_stream_version + 1 != $row.payload.event_stream_version
        OR $launch.actor_kind != $row.actor_kind OR $launch.actor_id != $row.actor_id OR $launch.aggregate_id != $row.aggregate_id
        OR $launch.owner_account_id != $row.owner_account_id OR $launch.actor_principal_id != $row.actor_principal_id
        OR $launch.authenticated_session_id != $row.authenticated_session_id
        OR $launch.access_space_id != $row.access_space_id OR $launch.workspace_id != $row.workspace_id OR $launch.wsids != $row.wsids
        OR $launch.kernel_task_run_id != $row.kernel_task_run_id OR $launch.session_run_id != $row.session_run_id
        OR crypto::sha256($launch.payload.event_payload_json) != $launch.payload_hash { RETURN NONE; };
    LET $old = encoding::json::decode($launch.payload.event_payload_json);
    LET $previous = $old.record;
    LET $status = $payload.record.status;
    LET $lane = $row.aggregate_id;
    LET $lost = $mark.cause = 'end_not_recorded';
    LET $cloud = $previous.runtime_binding = 'cloud';
    IF $old.schema_id != 'hsk.model_lane@1' OR $previous.lane_id != $lane OR $previous.run_id != $row.kernel_task_run_id
        OR $previous.event_ledger_stream_id != $row.session_run_id OR $previous.status IN ['failed', 'completed', 'cancelled']
        OR $status NOT IN ['failed', 'completed', 'cancelled'] OR ($lost AND $status != 'failed')
        OR ($cloud AND ($status = 'completed' OR $previous.status != 'ready' OR $launch.payload.event_stream_version != 1))
        OR $previous.process_ownership_ref != 'process-ledger://' + $mark.process_uuid
        OR !type::is_string($payload.reason) OR string::trim($payload.reason) = '' OR ($cloud AND $payload.reason != $status)
        OR ($lost AND !$cloud AND $payload.reason != 'process ended before the end of the session was stored') { RETURN NONE; };
    LET $next = object::extend($previous, {
        status: $status, recovery_state: IF $status = 'failed' { 'reclaimable' } ELSE { 'terminal' },
        failstate_code: IF $lost { 'CX-MM-013' } ELSE IF $status = 'completed' { NULL } ELSE { $status },
        startup_failure_ref: IF $status = 'failed' AND $previous.startup_failure_ref = NULL {
            'terminal-failure://dexterity/' + $lane } ELSE { $previous.startup_failure_ref },
        reason_ref: 'terminal-reason://dexterity/' + $lane + '/' + (IF $lost { 'end_not_recorded' } ELSE { $status }),
        recovery_hint_ref: 'usermanual://model-lane-launch-adapters#recovery',
        last_runtime_status_ref: 'runtime-status://dexterity/' + $lane + '/' + $status,
        last_recovery_event_ref: $row.event_id });
    IF $payload != { schema_id: 'hsk.model_lane_terminal@1', dexterity_kernel: 'Dexterity',
        owner_account_id: $row.owner_account_id, actor_principal_id: $row.actor_principal_id,
        authenticated_session_id: $row.authenticated_session_id, access_space_id: $row.access_space_id, workspace_id: $row.workspace_id,
        record: $next, lane_id: $lane, run_id: $previous.run_id, status: $status, reason: $payload.reason,
        previous_event_ledger_event_id: $launch.event_id, previous_event_ledger_seq: $launch.event_sequence,
        closed_by: $mark } { RETURN NONE; };
    RETURN $launch;
};

DEFINE FUNCTION OVERWRITE fn::wp012_cleanup_events_stored($row: object, $receipt: object) {
    -- Both terminal events of the receipt stand in the ledger under the earlier login.
    LET $ended = IF $receipt.terminal_state = 'Completed' { 'FR-EVT-SWARM-SESSION-COMPLETED' }
        ELSE IF $receipt.terminal_state = 'Failed' { 'FR-EVT-SWARM-SESSION-FAILED' }
        ELSE IF $receipt.terminal_state = 'Cancelled' { 'FR-EVT-SWARM-SESSION-CANCELLED' } ELSE { NONE };
    IF $ended = NONE OR !type::is_string($receipt.terminal_event_id) OR !type::is_string($receipt.resource_evicted_event_id) { RETURN false; };
    FOR $wanted IN [[$receipt.terminal_event_id, $ended], [$receipt.resource_evicted_event_id, 'FR-EVT-SWARM-RESOURCE-EVICTED']] {
        LET $event = (SELECT * FROM ONLY type::record('kernel_event_ledger', string::concat('evt-swarm-terminal-',
            crypto::sha256(array::join([$row.owner_account_id, $row.actor_principal_id, $row.authenticated_session_id,
                $row.access_space_id, $row.workspace_id, $wanted[0]], '\u001F')))));
        IF $event = NONE OR $event.source_component != 'swarm_terminal_outbox' OR $event.aggregate_id != $wanted[0]
            OR !type::is_string($event.payload.event_json) { RETURN false; };
        LET $body = encoding::json::decode($event.payload.event_json).payload;
        IF $body.fr_event_id != $wanted[1] OR $body.instance_id != $receipt.instance_id { RETURN false; };
    };
    RETURN true;
};

DEFINE FUNCTION OVERWRITE fn::wp012_cleanup_events_only($stored: object, $receipt: object, $mark: object) {
    -- A receipt that ends no lane any more: the lane ended by itself, runs under a newer process, or was never stored. It may be
    -- completed when its process ended with its program and no lane of this process is open.
    LET $stops = SELECT * FROM kernel_process_lifecycle WHERE process_uuid = type::uuid($receipt.process_uuid)
        AND owner_account_id = $stored.owner_account_id AND actor_principal_id = $stored.actor_principal_id
        AND authenticated_session_id = $stored.authenticated_session_id
        AND access_space_id = $stored.access_space_id AND workspace_id = $stored.workspace_id LIMIT 2;
    IF array::len($stops) != 1 OR !fn::wp012_cleanup_stop($stops[0]) OR !fn::wp012_cleanup_same_stop($mark, $stops[0])
        OR !fn::wp012_cleanup_owner($stops[0], $receipt.instance_id) OR fn::wp012_cleanup_fenced($stored, $receipt.lane_id) { RETURN false; };
    LET $term = string::concat('model_session_id=swarm-session:', $receipt.instance_id);
    LET $lanes = SELECT VALUE record_json FROM model_lane_authority WHERE record_kind = 'lane' AND search_terms CONTAINS $term
        AND owner_account_id = $stored.owner_account_id AND actor_principal_id = $stored.actor_principal_id
        AND authenticated_session_id = $stored.authenticated_session_id
        AND access_space_id = $stored.access_space_id AND workspace_id = $stored.workspace_id;
    FOR $text IN $lanes {
        LET $lane = encoding::json::decode($text);
        IF $lane.status NOT IN ['failed', 'completed', 'cancelled']
            AND $lane.process_ownership_ref = string::concat('process-ledger://', $receipt.process_uuid) { RETURN false; };
    };
    RETURN true;
};

DEFINE FUNCTION OVERWRITE fn::wp012_cleanup_receipt_step($row: object, $body: object, $operation: object, $target: object) {
    -- The two steps of a receipt. cleanup_pending: it takes the mark of the end that this login just stored for its lane.
    -- completed: its terminal events are stored. Every other value stays what it was.
    LET $mark = $body.closed_by;
    LET $first = $row.event_type = 'MODEL_LANE_AUTHORITY_RECORDED';
    LET $key = fn::wp012_cleanup_receipt_key($row, $row.aggregate_id);
    LET $stored = (SELECT * FROM ONLY type::record('model_lane_authority', $key));
    IF $row.payload.event_payload_json != $target.record_json OR $row.session_run_id != $row.kernel_task_run_id
        OR $target.record_id != $key OR $first != ($stored = NONE) { RETURN false; };
    LET $before = IF $first { NONE } ELSE { encoding::json::decode($stored.record_json) };
    IF $first {
        IF $row.payload.event_stream_version != 1 OR $row.causation_id != NONE OR $body.status != 'cleanup_pending' { RETURN false; };
    } ELSE {
        LET $last = (SELECT * FROM ONLY $stored.event_ledger_event_id);
        IF $row.causation_id != $stored.event_id OR $stored.event_stream_version != $target.expected
            OR $row.payload.event_stream_version != $target.expected + 1 OR $row.kernel_task_run_id != $stored.run_id
            OR $last = NONE OR $last.authority_session_id != NONE OR !type::is_object($before)
            OR $before.status NOT IN ['cleanup_pending', 'teardown_succeeded', 'exact_process_reclaim_succeeded']
            OR $body != object::extend($before, { status: $body.status, last_error: NULL, closed_by: $mark }) { RETURN false; };
    };
    IF $body.status = 'completed' {
        IF !fn::wp012_cleanup_events_stored($stored, $body) { RETURN false; };
        IF type::is_object($before.closed_by) { RETURN $before.closed_by = $mark; };
        RETURN $mark.cause = 'events_only' AND $mark.session_id = $operation.session_id AND $mark.resource_id = $operation.resource_id
            AND $mark.grant_id = $operation.grant_id AND $mark.cleanup_receipt_id = $row.aggregate_id
            AND array::sort(object::keys($mark)) = ['by', 'cause', 'cleanup_receipt_id', 'exit_code', 'grant_id', 'process_uuid',
                'resource_id', 'session_id', 'stop_reason', 'stopped_at']
            AND fn::wp012_cleanup_events_only($stored, $before, $mark);
    };
    IF $body.status != 'cleanup_pending' OR !type::is_string($target.lane) OR ($before.closed_by ?? NONE) != NONE { RETURN false; };
    LET $lane = (SELECT * FROM ONLY type::record('model_lane_authority', $target.lane));
    IF $lane = NONE OR $lane.record_kind != 'lane' OR $lane.owner_account_id != $row.owner_account_id
        OR $lane.actor_principal_id != $row.actor_principal_id OR $lane.authenticated_session_id != $row.authenticated_session_id
        OR $lane.access_space_id != $row.access_space_id OR $lane.workspace_id != $row.workspace_id { RETURN false; };
    LET $ended = (SELECT * FROM ONLY $lane.event_ledger_event_id);
    IF $ended = NONE OR fn::wp012_model_lane_cleanup_end($ended) = NONE { RETURN false; };
    LET $end = encoding::json::decode($ended.payload.event_payload_json);
    IF $end.closed_by != $mark OR $mark.session_id != $operation.session_id OR $mark.cleanup_receipt_id != $row.aggregate_id
        OR ($mark.cause = 'end_not_recorded') != $first { RETURN false; };
    IF !$first { RETURN true; };
    RETURN $row.kernel_task_run_id = $lane.run_id AND type::is_string($body.terminal_event_id) AND string::is_uuid($body.terminal_event_id)
        AND type::is_string($body.resource_evicted_event_id) AND string::is_uuid($body.resource_evicted_event_id)
        AND $body.terminal_event_id != $body.resource_evicted_event_id
        AND $body = { schema_id: 'hsk.swarm_session_cleanup_receipt@1', instance_id: string::slice($end.record.model_session_id, 14),
            lane_id: $lane.aggregate_id, process_uuid: $mark.process_uuid, terminal_event_id: $body.terminal_event_id,
            resource_evicted_event_id: $body.resource_evicted_event_id, status: 'cleanup_pending', terminal_state: 'Failed',
            reason: 'process ended before the end of the session was stored', exit_code: ($mark.exit_code ?? -1),
            last_error: NULL, closed_by: $mark };
};

DEFINE FUNCTION OVERWRITE fn::wp012_cleanup_event($row: object, $write: bool, $operation: object, $target: object) {
    -- The ledger rows of the clean-up: the end of a lane with full proof, and the two steps of its receipt.
    IF $row.source_component != 'model_lane' OR $row.aggregate_type NOT IN ['lane', 'session_cleanup_receipt']
        OR $row.authority_session_id != NONE OR $row.authority_resource_id != NONE OR $row.authority_grant_id != NONE
        OR $row.authority_action != NONE OR $row.authority_capability_id != NONE
        OR !type::is_object($row.payload) OR !type::is_string($row.payload.event_payload_json)
        OR !fn::wp012_cleanup_access($row, $operation) { RETURN false; };
    LET $body = encoding::json::decode($row.payload.event_payload_json);
    IF !type::is_object($body) OR !type::is_object($body.closed_by) OR $body.closed_by.by != 'session_clean_up' { RETURN false; };
    LET $mark = $body.closed_by;
    IF !$write { RETURN $row.aggregate_type = 'session_cleanup_receipt' OR $mark.session_id = $operation.session_id; };
    IF $row.event_id != record::id($row.id) OR $row.event_id != $target.event_id OR $row.idempotency_key != $row.event_id
        OR $row.event_version != 'kernel_event_v1' OR $row.actor_kind != 'principal' OR $row.actor_id != $row.actor_principal_id
        OR $row.wsids != [$row.workspace_id] OR $row.correlation_id != NONE OR $row.event_sequence <= 0
        OR $row.event_type NOT IN ['MODEL_LANE_AUTHORITY_RECORDED', 'MODEL_LANE_AUTHORITY_REPLACED']
        OR array::sort(object::keys($row.payload)) != ['event_payload_json', 'event_stream_version', 'record_kind', 'run_id']
        OR $row.payload.record_kind != $row.aggregate_type OR $row.payload.run_id != $row.kernel_task_run_id
        OR crypto::sha256($row.payload.event_payload_json) != $row.payload_hash { RETURN false; };
    IF $row.aggregate_type = 'session_cleanup_receipt' { RETURN fn::wp012_cleanup_receipt_step($row, $body, $operation, $target); };
    LET $stored = (SELECT * FROM ONLY type::record('model_lane_authority', $target.record_id));
    IF $stored = NONE OR $stored.aggregate_id != $row.aggregate_id OR $stored.event_id != $row.causation_id
        OR $stored.event_stream_version != $target.expected OR $row.payload.event_stream_version != $target.expected + 1
        OR fn::wp012_model_lane_cleanup_end($row) = NONE OR $mark.session_id != $operation.session_id
        OR $mark.resource_id != $operation.resource_id OR $mark.grant_id != $operation.grant_id { RETURN false; };
    LET $proof = fn::wp012_cleanup_proof($stored);
    RETURN $proof != NONE AND $mark.cause = $proof.cause AND $mark.cleanup_receipt_id = $proof.receipt_id
        AND $body.status = $proof.status AND $body.reason = $proof.reason AND fn::wp012_cleanup_same_stop($mark, $proof.stop);
};

DEFINE FUNCTION OVERWRITE fn::wp012_cleanup_content($row: object) {
    -- An open lane without proof is named in the log, but its content stays closed. The row rule limits the receipts already.
    IF $row.record_kind != 'lane' OR fn::wp012_cleanup_proof($row) != NONE { RETURN true; };
    LET $event = (SELECT * FROM ONLY $row.event_ledger_event_id);
    RETURN $event != NONE AND fn::wp012_model_lane_cleanup_end($event) != NONE
        AND encoding::json::decode($event.payload.event_payload_json).closed_by.session_id = record::id($auth.id);
};

DEFINE FUNCTION OVERWRITE fn::wp012_cleanup_row($row: object, $mode: string, $operation: object, $target: object) {
    -- The lanes and receipts that the clean-up may read and change. An update is asked twice: for the stored row and for the written one.
    IF $row.record_kind NOT IN ['lane', 'session_cleanup_receipt'] OR !fn::wp012_cleanup_access($row, $operation) { RETURN false; };
    LET $lane = $row.record_kind = 'lane';
    LET $body = encoding::json::decode($row.record_json);
    LET $last = (SELECT * FROM ONLY $row.event_ledger_event_id);
    IF !type::is_object($body) OR $last = NONE { RETURN false; };
    IF $lane AND $mode = 'read' {
        RETURN $body.status IN ['planned', 'ready', 'running', 'waiting', 'reclaimable'] OR fn::wp012_cleanup_content($row);
    };
    -- A receipt that a consent revocation wrote carries its right and stays closed here.
    IF !$lane AND ($last.authority_session_id != NONE OR ($body.status = 'completed' AND !type::is_object($body.closed_by))) { RETURN false; };
    IF $mode = 'read' { RETURN true; };
    IF !type::is_string($target.event_id) OR record::id($row.id) != $target.record_id { RETURN false; };
    LET $written = (SELECT * FROM ONLY type::record('kernel_event_ledger', $target.event_id));
    IF $written = NONE { RETURN false; };
    IF $mode = 'update' AND $row.event_stream_version = $target.expected {
        RETURN $written.causation_id = $row.event_id AND (!$lane OR fn::wp012_cleanup_proof($row) != NONE);
    };
    IF ($lane AND $mode = 'create') OR $row.event_stream_version != (IF $mode = 'create' { 1 } ELSE { $target.expected + 1 })
        OR $row.event_id != $target.event_id OR $row.event_ledger_event_id != $written.id OR $row.record_json != $target.record_json
        OR $row.event_seq != $written.event_sequence OR $row.transaction_seq != $written.event_sequence
        OR $written.payload.event_stream_version != $row.event_stream_version OR $written.aggregate_type != $row.record_kind
        OR $written.aggregate_id != $row.aggregate_id OR $written.kernel_task_run_id != $row.run_id
        OR $written.owner_account_id != $row.owner_account_id OR $written.actor_principal_id != $row.actor_principal_id
        OR $written.authenticated_session_id != $row.authenticated_session_id
        OR $written.access_space_id != $row.access_space_id OR $written.workspace_id != $row.workspace_id
        OR !fn::wp012_cleanup_event($written, false, $operation, $target) { RETURN false; };
    IF $lane {
        RETURN fn::wp012_model_lane_cleanup_end($written) != NONE
            AND encoding::json::decode($written.payload.event_payload_json).record = $body;
    };
    RETURN $written.payload.event_payload_json = $row.record_json
        AND record::id($row.id) = fn::wp012_cleanup_receipt_key($row, $row.aggregate_id)
        AND $row.idempotency_key = string::concat('session-cleanup:', $row.aggregate_id)
        AND $row.search_terms = [string::concat('instance_id=', $body.instance_id), string::concat('process_uuid=', $body.process_uuid),
            string::concat('status=', $body.status)];
};

DEFINE TABLE OVERWRITE model_lane_run_summary SCHEMAFULL
    PERMISSIONS FOR select WHERE fn::wp012_cut_off_access($this, { purpose: $wp012_original_purpose, action: $wp012_original_action, capability: $wp012_original_capability, subject_kind: $wp012_original_subject_kind, subject_id: $wp012_original_subject_id, workspace_id: $wp012_original_workspace, session_id: $wp012_original_session, resource_id: $wp012_original_resource, grant_id: $wp012_original_grant }) OR fn::wp012_earlier_chat_summary($this, { purpose: $wp012_original_purpose, action: $wp012_original_action, capability: $wp012_original_capability, subject_kind: $wp012_original_subject_kind, subject_id: $wp012_original_subject_id, workspace_id: $wp012_original_workspace, session_id: $wp012_original_session, resource_id: $wp012_original_resource, grant_id: $wp012_original_grant }) FOR create, update, delete NONE;

DEFINE FIELD OVERWRITE record_kind ON model_lane_run_summary TYPE string;

DEFINE FIELD OVERWRITE aggregate_id ON model_lane_run_summary TYPE string;

DEFINE FIELD OVERWRITE owner_account_id ON model_lane_run_summary TYPE string;

DEFINE FIELD OVERWRITE actor_principal_id ON model_lane_run_summary TYPE string;

DEFINE FIELD OVERWRITE access_space_id ON model_lane_run_summary TYPE string;

DEFINE FIELD OVERWRITE workspace_id ON model_lane_run_summary TYPE string;

DEFINE FIELD OVERWRITE earlier_session_id ON model_lane_run_summary TYPE string PERMISSIONS FOR select NONE;

DEFINE FIELD OVERWRITE process_uuid ON model_lane_run_summary TYPE option<string> PERMISSIONS FOR select NONE;

DEFINE FIELD OVERWRITE run_key ON model_lane_run_summary TYPE string;

DEFINE FIELD OVERWRITE state ON model_lane_run_summary TYPE string;

DEFINE FIELD OVERWRITE event_seq ON model_lane_run_summary TYPE int;

DEFINE FIELD OVERWRITE created_at ON model_lane_run_summary TYPE datetime;

DEFINE FIELD OVERWRITE shown ON model_lane_run_summary TYPE object FLEXIBLE;

DEFINE INDEX OVERWRITE model_lane_run_summary_person ON model_lane_run_summary FIELDS owner_account_id, actor_principal_id, access_space_id, workspace_id, state, event_seq;

DEFINE INDEX OVERWRITE model_lane_run_summary_run ON model_lane_run_summary FIELDS run_key, state;

DEFINE FUNCTION OVERWRITE fn::wp012_run_summary($row: object, $updated: bool) {
    -- What the list of own cut-off runs may show of one row. It must never raise an error, because the event that calls it
    -- would take the write of the row with it. So it decodes only what the same write has decoded before it:
    -- navigation_source_input of a run or a lane holds an object only after its VALUE clause decoded this record_json.
    IF $row.record_kind NOT IN ['run', 'lane'] { RETURN { state: $row.record_kind, shown: {} }; };
    IF !type::is_object($row.navigation_source_input) { RETURN { state: 'damaged', shown: { damaged: true } }; };
    LET $body = encoding::json::decode($row.record_json);
    IF !type::is_object($body) { RETURN { state: 'damaged', shown: { damaged: true } }; };
    IF $row.record_kind = 'run' {
        RETURN { state: 'run', shown: { work_packet_id: $body.work_packet_id, micro_task_id: $body.micro_task_id } };
    };
    -- The lane of the person in a chat. It has no program and no model, so the list shows nothing of it.
    IF $body.kind = 'human_operator' { RETURN { state: 'person', shown: {} }; };
    -- The mark of the clean-up. Every UPDATE of a lane passes wp012_run_attachment_update, which decodes the same payload
    -- or refuses the write. A CREATE never ends a lane, so its payload is not decoded.
    LET $event = IF $updated { (SELECT * FROM ONLY $row.event_ledger_event_id) } ELSE { NONE };
    LET $mark = IF $event != NONE AND $event.event_type = 'MODEL_LANE_AUTHORITY_REPLACED' AND $event.authority_session_id = NONE
        AND $event.authority_resource_id = NONE AND $event.authority_grant_id = NONE AND $event.authority_action = NONE
        AND $event.authority_capability_id = NONE { encoding::json::decode($event.payload.event_payload_json).closed_by } ELSE { NONE };
    LET $state = IF $body.status IN ['planned', 'ready', 'running', 'waiting', 'reclaimable'] { 'open' }
        ELSE IF $body.status NOT IN ['failed', 'completed', 'cancelled'] { 'damaged' }
        ELSE IF type::is_object($mark) AND $mark.by = 'session_clean_up' { 'closed_by_clean_up' } ELSE { 'ended' };
    IF $state = 'damaged' { RETURN { state: 'damaged', shown: { damaged: true } }; };
    LET $reference = $body.process_ownership_ref;
    LET $process = IF type::is_string($reference) AND string::matches($reference, '^process-ledger://[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$') { string::slice($reference, 17) } ELSE { NONE };
    LET $closed = IF $state = 'closed_by_clean_up' { { at: $event.created_at, stopped_at: $mark.stopped_at, cause: $mark.cause,
        stop_reason: $mark.stop_reason, exit_code: $mark.exit_code } } ELSE { NONE };
    RETURN { state: $state, process_uuid: $process, shown: {
        kind: $body.kind, provider_kind: $body.provider_kind, model_id: $body.model_id, status: $body.status,
        recovery_state: $body.recovery_state, failstate_code: $body.failstate_code, reason_ref: $body.reason_ref,
        recovery_hint_ref: $body.recovery_hint_ref, closed: $closed } };
};

DEFINE FUNCTION OVERWRITE fn::wp012_own_earlier_row($row: object, $earlier: any, $operation: object, $purpose: string, $capability: string) {
    -- A row that another login of the same person wrote in the same workspace. For reading only, with the live right of today.
    IF !fn::mt109_live_session() OR $operation.purpose != $purpose OR $operation.action != 'read' OR $operation.capability != $capability
        OR ($operation.subject_kind ?? 'workspace') != 'workspace' OR ($operation.subject_id ?? $row.workspace_id) != $row.workspace_id
        OR $operation.workspace_id != $row.workspace_id OR $operation.session_id != record::id($auth.id)
        OR !type::is_string($operation.resource_id) OR !type::is_string($operation.grant_id)
        OR $auth.authentication_strength = 'local_delegated_opaque' OR $auth.parent_session_id != NONE
        OR $row.owner_account_id != record::id($auth.account_id) OR $row.actor_principal_id != record::id($auth.principal_id)
        OR $row.access_space_id != record::id($auth.access_space_id)
        OR !type::is_string($earlier) OR $earlier = record::id($auth.id) { RETURN false; };
    LET $resource = type::record('protected_resources', $operation.resource_id);
    LET $grant = type::record('resource_grants', $operation.grant_id);
    RETURN fn::wp012_model_lane_resource_domain($resource, $row.workspace_id, 'workspace', $row.workspace_id) != NONE
        AND fn::wp012_model_lane_original_grant($resource, $grant, $capability, 'read')
        AND fn::mt109_has_workspace_access($row.workspace_id, 'read', $capability);
};

DEFINE FUNCTION OVERWRITE fn::wp012_cut_off_access($row: object, $operation: object) {
    -- One row of the list of own cut-off runs: another login of the same person wrote it, and the run was cut off.
    RETURN fn::wp012_own_earlier_row($row, $row.earlier_session_id, $operation, 'navigation_read', 'model_lane.navigation.read')
        AND (fn::wp012_lane_cut_off($row) OR fn::wp012_run_cut_off($row.run_key));
};

DEFINE FUNCTION OVERWRITE fn::wp012_run_cut_off($run_key: string) {
    LET $lanes = SELECT * FROM model_lane_run_summary WHERE run_key = $run_key AND state IN ['open', 'closed_by_clean_up'];
    FOR $lane IN $lanes { IF fn::wp012_lane_cut_off($lane) { RETURN true; }; };
    RETURN false;
};

DEFINE FUNCTION OVERWRITE fn::wp012_lane_cut_off($lane: object) {
    -- Ended by the clean-up, or open while no running program owns it. An open lane without any recorded program
    -- counts only when its login is over.
    IF $lane.state = 'closed_by_clean_up' {
        LET $source = (SELECT * FROM ONLY type::record('model_lane_authority', record::id($lane.id)));
        IF $source = NONE { RETURN false; };
        LET $event = (SELECT * FROM ONLY $source.event_ledger_event_id);
        RETURN $event != NONE AND fn::wp012_model_lane_cleanup_end($event) != NONE;
    };
    IF $lane.state != 'open' { RETURN false; };
    LET $rows = IF $lane.process_uuid = NONE { [] } ELSE { LET $found = (SELECT * FROM kernel_process_lifecycle
        WHERE process_uuid = type::uuid($lane.process_uuid)
        AND owner_account_id = $lane.owner_account_id AND actor_principal_id = $lane.actor_principal_id
        AND authenticated_session_id = $lane.earlier_session_id
        AND access_space_id = $lane.access_space_id AND workspace_id = $lane.workspace_id LIMIT 1); $found };
    IF array::len($rows) = 1 AND $rows[0].owner_runtime_instance_id != NONE AND $rows[0].owner_host_scope_id != NONE {
        LET $dead = (SELECT * FROM ONLY type::record('wp012_runtime_instance_seen_dead', <string>$rows[0].owner_runtime_instance_id));
        RETURN $dead != NONE AND $dead.host_scope_sha256 = crypto::sha256($rows[0].owner_host_scope_id);
    };
    RETURN !fn::mt109_session_live(type::record('authenticated_sessions', $lane.earlier_session_id));
};

DEFINE FUNCTION OVERWRITE fn::wp012_earlier_chat_summary($row: object, $operation: object) {
    -- A row about a chat that the same person had under another login, for the list of these chats. The lane of the person shows
    -- that the run is a chat. While that login still lives, a chat that is not over stays hidden, as its text does.
    IF !fn::wp012_own_earlier_row($row, $row.earlier_session_id, $operation, 'earlier_chat_read', 'fs.read') { RETURN false; };
    LET $chat_key = $row.run_key;
    LET $chat_lanes = SELECT aggregate_id, state FROM model_lane_run_summary WHERE run_key = $chat_key AND record_kind = 'lane';
    IF array::len(array::filter($chat_lanes, |$lane| $lane.state = 'person'
        AND string::starts_with($lane.aggregate_id, 'dexterity-lane-human-operator-'))) = 0 { RETURN false; };
    IF !fn::mt109_session_live(type::record('authenticated_sessions', $row.earlier_session_id)) { RETURN true; };
    LET $chat_models = array::filter($chat_lanes, |$lane| $lane.state != 'person');
    RETURN array::len($chat_models) > 0
        AND array::len(array::filter($chat_models, |$lane| $lane.state NOT IN ['ended', 'closed_by_clean_up'])) = 0;
};

DEFINE FUNCTION OVERWRITE fn::wp012_earlier_chat_message($row: object, $operation: object) {
    -- A prompt or an answer of a chat that the same person had under another login, for reading only. While that login still lives,
    -- a chat that is not over stays hidden. The lane of the person has no process and never ends, so it does not count there.
    IF $row.record_kind != 'message'
        OR !fn::wp012_own_earlier_row($row, $row.authenticated_session_id, $operation, 'earlier_chat_read', 'fs.read') { RETURN false; };
    LET $record = encoding::json::decode($row.record_json);
    LET $said = $record.inner.diagnostic_payload;
    IF $said.surface != 'wp1_operator_chat_launch' OR $said.turn_role NOT IN ['operator', 'model']
        OR ($record.crdt_authority_binding != NONE AND $record.crdt_authority_binding != NULL) { RETURN false; };
    LET $earlier_login = $row.authenticated_session_id;
    IF !fn::mt109_session_live(type::record('authenticated_sessions', $earlier_login)) { RETURN true; };
    LET $chat_run = $row.run_id;
    LET $chat_account = $row.owner_account_id;
    LET $chat_principal = $row.actor_principal_id;
    LET $chat_space = $row.access_space_id;
    LET $chat_workspace = $row.workspace_id;
    LET $chat_records = SELECT VALUE record_json FROM model_lane_authority WHERE record_kind = 'lane' AND run_id = $chat_run
        AND owner_account_id = $chat_account AND actor_principal_id = $chat_principal AND authenticated_session_id = $earlier_login
        AND access_space_id = $chat_space AND workspace_id = $chat_workspace;
    LET $chat_lanes = array::filter(array::map($chat_records, |$text| encoding::json::decode($text)), |$lane| $lane.kind != 'human_operator');
    RETURN array::len($chat_lanes) > 0
        AND array::len(array::filter($chat_lanes, |$lane| $lane.status NOT IN ['failed', 'completed', 'cancelled'])) = 0;
};

DEFINE TABLE OVERWRITE model_lane_authority SCHEMAFULL
    PERMISSIONS FOR select WHERE IF $wp012_original_purpose = 'earlier_chat_read' {
        fn::wp012_earlier_chat_message($this, { purpose: $wp012_original_purpose, action: $wp012_original_action, capability: $wp012_original_capability, subject_kind: $wp012_original_subject_kind, subject_id: $wp012_original_subject_id, workspace_id: $wp012_original_workspace, session_id: $wp012_original_session, resource_id: $wp012_original_resource, grant_id: $wp012_original_grant })
    } ELSE IF $wp012_original_purpose = 'lane_cleanup' {
        fn::wp012_cleanup_row($this, 'read', { purpose: $wp012_original_purpose, action: $wp012_original_action, capability: $wp012_original_capability, subject_kind: $wp012_original_subject_kind, subject_id: $wp012_original_subject_id, workspace_id: $wp012_original_workspace, session_id: $wp012_original_session, resource_id: $wp012_original_resource, grant_id: $wp012_original_grant }, { record_id: $record_id, event_id: $event_id, record_json: $record_json, expected: $expected_event_stream_version, lane: $cleanup_lane })
    } ELSE IF $wp012_recovery_discovery_only = true AND $wp012_original_purpose IN ['routing_diagnostics_read', 'source_read'] {
        IF record_kind NOT IN (IF $wp012_original_purpose = 'source_read' { ['lane', 'message'] } ELSE { ['run', 'lane', 'message', 'lease', 'diagnostic_tier', 'mt_runtime_status'] })
            OR $wp012_original_subject_kind != 'workspace'
            OR $wp012_original_subject_id != workspace_id OR $wp012_original_action != 'read'
            OR $wp012_original_capability != (IF $wp012_original_purpose = 'source_read' { 'fs.read' } ELSE { 'diagnostics.read' }) OR $wp012_routing_original != NONE
            OR !fn::wp012_model_lane_original_operation($this, $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id) { false }
        ELSE {
            LET $record = encoding::json::decode($this.record_json);
            LET $body = IF $this.record_kind = 'message' { $record.inner } ELSE { $record };
            LET $binding = $record.crdt_authority_binding;
            (!type::is_string($body.document_id) OR fn::mt120_document_access($body.document_id, $this.workspace_id, 'read', 'fs.read'))
                AND ($binding = NONE OR $binding = NULL OR ($binding.workspace_id = $this.workspace_id
                    AND fn::mt120_document_access($binding.document_id, $this.workspace_id, 'read', 'fs.read')))
        }
    } ELSE IF $wp012_recovery_discovery_only = true {
        fn::wp012_recovery_discovery_access($this, $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id, $wp012_recovery_discovery_only)
    } ELSE IF record_kind = 'role_evidence' AND $wp012_original_purpose = 'source_read' AND $wp012_routing_original.action = 'read' AND $wp012_routing_original.execution_id != '' {
        fn::wp012_routing_ack_read_source($this, $execution_id, $stage_id, $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id, $wp012_routing_original, $wp012_routing_prior)
            AND fn::wp012_model_lane_role_record_identity($this, { owner_account_id: owner_account_id, actor_principal_id: actor_principal_id,
                authenticated_session_id: authenticated_session_id, access_space_id: access_space_id, workspace_id: workspace_id })
    } ELSE IF $wp012_original_purpose = 'promotion_decision_read' {
        fn::wp012_promotion_public_record($this, $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id, $wp012_fences, $wp012_routing_original, $wp012_routing_prior, $wp012_routing_ack, $wp012_promotion_original, $navigation_selection, $run_attachment, $execution, $attempt, $outbox, $extra_events, $expected_claim, $has_expected_claim, $expected_revision, $run_id) AND fn::wp012_promotion_identity($this, $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id, $wp012_fences, $wp012_routing_original, $wp012_routing_prior, $wp012_routing_ack, $wp012_promotion_original, $navigation_selection, $run_attachment, $execution, $attempt, $outbox, $extra_events, $expected_claim, $has_expected_claim, $expected_revision, $run_id)
    } ELSE IF $wp012_original_purpose IN ['final_promotion_read', 'final_promotion_record'] {
        fn::wp012_promotion_source_access($this, false, $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id, $wp012_fences, $wp012_routing_original, $wp012_routing_prior, $wp012_routing_ack, $wp012_promotion_original, $navigation_selection, $run_attachment, $execution, $attempt, $outbox, $extra_events, $expected_claim, $has_expected_claim, $expected_revision, $run_id) AND fn::wp012_promotion_identity($this, $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id, $wp012_fences, $wp012_routing_original, $wp012_routing_prior, $wp012_routing_ack, $wp012_promotion_original, $navigation_selection, $run_attachment, $execution, $attempt, $outbox, $extra_events, $expected_claim, $has_expected_claim, $expected_revision, $run_id)
    } ELSE IF record_kind = 'producer_association' {
        fn::wp012_validator_association_record($this, false, $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_validator_association)
    } ELSE IF record_kind = 'session_cleanup_receipt' AND $wp012_original_purpose = 'cloud_consent_revocation' {
        fn::wp012_cloud_revocation_cleanup_projection($this, 'read', $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id, $wp012_fences, $record_kind, $aggregate_id, $record_json, $event_id, $expected_event_stream_version, $expected_last_event_seq)
    } ELSE IF $wp012_role_evidence_capture != NONE {
        fn::wp012_model_lane_role_target_capture($this, $wp012_role_evidence_capture)
    } ELSE IF $wp012_role_evidence_consume != NONE {
        fn::wp012_model_lane_role_consume($this, $wp012_role_evidence_consume)
    } ELSE IF $wp012_role_evidence_create != NONE AND record_kind IN ['role_evidence', 'validator_designation', 'role_evidence_consumption'] {
        fn::wp012_model_lane_role_create($this, $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_role_evidence_create)
    } ELSE IF record_kind = 'validator_designation' {
        $wp012_original_purpose = 'source_read' AND $wp012_original_action = 'read' AND $wp012_original_capability = 'fs.read'
            AND fn::wp012_model_lane_original_operation($this, $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id)
            AND fn::wp012_model_lane_role_record_identity($this, { owner_account_id: owner_account_id, actor_principal_id: actor_principal_id,
                authenticated_session_id: authenticated_session_id, access_space_id: access_space_id, workspace_id: workspace_id })
    } ELSE IF record_kind = 'run' AND $wp012_original_purpose = 'run_create' {
        fn::wp012_model_lane_run_create_projection($this, false, { purpose: $wp012_original_purpose, action: $wp012_original_action, capability: $wp012_original_capability, subject_kind: $wp012_original_subject_kind, subject_id: $wp012_original_subject_id, workspace_id: $wp012_original_workspace, session_id: $wp012_original_session, resource_id: $wp012_original_resource, grant_id: $wp012_original_grant }, $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id, $wp012_fences, $wp012_routing_original, $wp012_routing_prior, $wp012_routing_ack, $wp012_promotion_original, $navigation_selection, $run_attachment, $execution, $attempt, $outbox, $extra_events, $expected_claim, $has_expected_claim, $expected_revision, $run_id)
    } ELSE IF record_kind = 'lane' AND $wp012_original_purpose = 'lane_create' {
        fn::wp012_model_lane_lane_create_projection($this, false, { purpose: $wp012_original_purpose, action: $wp012_original_action, capability: $wp012_original_capability, subject_kind: $wp012_original_subject_kind, subject_id: $wp012_original_subject_id, workspace_id: $wp012_original_workspace, session_id: $wp012_original_session, resource_id: $wp012_original_resource, grant_id: $wp012_original_grant })
    } ELSE IF record_kind = 'promotion_decision' AND $wp012_original_purpose IN ['guarded_message', 'handoff', 'source_read', 'consume', 'routing_diagnostics_read', 'recovery_execute'] {
        (fn::wp012_promotion_public_record($this, $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id, $wp012_fences, $wp012_routing_original, $wp012_routing_prior, $wp012_routing_ack, $wp012_promotion_original, $navigation_selection, $run_attachment, $execution, $attempt, $outbox, $extra_events, $expected_claim, $has_expected_claim, $expected_revision, $run_id) AND fn::wp012_promotion_identity($this, $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id, $wp012_fences, $wp012_routing_original, $wp012_routing_prior, $wp012_routing_ack, $wp012_promotion_original, $navigation_selection, $run_attachment, $execution, $attempt, $outbox, $extra_events, $expected_claim, $has_expected_claim, $expected_revision, $run_id))
            OR (fn::wp012_model_lane_source_access($this, false, $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id, $wp012_fences, $wp012_routing_original, $wp012_routing_prior, $wp012_routing_ack, $wp012_promotion_original, $navigation_selection, $run_attachment, $execution, $attempt, $outbox, $extra_events, $expected_claim, $has_expected_claim, $expected_revision, $run_id) AND (IF $wp012_original_purpose = 'navigation_read' { fn::wp012_model_lane_navigation_identity($this, $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id, $wp012_fences, $wp012_routing_original, $wp012_routing_prior, $wp012_routing_ack, $wp012_promotion_original, $navigation_selection, $run_attachment, $execution, $attempt, $outbox, $extra_events, $expected_claim, $has_expected_claim, $expected_revision, $run_id) } ELSE { fn::wp012_model_lane_source_identity($this, $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id, $wp012_fences, $wp012_routing_original, $wp012_routing_prior, $wp012_routing_ack, $wp012_promotion_original, $navigation_selection, $run_attachment, $execution, $attempt, $outbox, $extra_events, $expected_claim, $has_expected_claim, $expected_revision, $run_id) }))
    } ELSE {
        fn::wp012_model_lane_source_access($this, false, $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id, $wp012_fences, $wp012_routing_original, $wp012_routing_prior, $wp012_routing_ack, $wp012_promotion_original, $navigation_selection, $run_attachment, $execution, $attempt, $outbox, $extra_events, $expected_claim, $has_expected_claim, $expected_revision, $run_id) AND (IF $wp012_original_purpose = 'navigation_read' { fn::wp012_model_lane_navigation_identity($this, $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id, $wp012_fences, $wp012_routing_original, $wp012_routing_prior, $wp012_routing_ack, $wp012_promotion_original, $navigation_selection, $run_attachment, $execution, $attempt, $outbox, $extra_events, $expected_claim, $has_expected_claim, $expected_revision, $run_id) } ELSE { fn::wp012_model_lane_source_identity($this, $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id, $wp012_fences, $wp012_routing_original, $wp012_routing_prior, $wp012_routing_ack, $wp012_promotion_original, $navigation_selection, $run_attachment, $execution, $attempt, $outbox, $extra_events, $expected_claim, $has_expected_claim, $expected_revision, $run_id) })
    }
    FOR create WHERE IF $wp012_original_purpose = 'lane_cleanup' {
        fn::wp012_cleanup_row($this, 'create', { purpose: $wp012_original_purpose, action: $wp012_original_action, capability: $wp012_original_capability, subject_kind: $wp012_original_subject_kind, subject_id: $wp012_original_subject_id, workspace_id: $wp012_original_workspace, session_id: $wp012_original_session, resource_id: $wp012_original_resource, grant_id: $wp012_original_grant }, { record_id: $record_id, event_id: $event_id, record_json: $record_json, expected: $expected_event_stream_version, lane: $cleanup_lane })
    } ELSE IF $wp012_original_purpose = 'final_promotion_record' {
        fn::wp012_promotion_source_access($this, true, $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id, $wp012_fences, $wp012_routing_original, $wp012_routing_prior, $wp012_routing_ack, $wp012_promotion_original, $navigation_selection, $run_attachment, $execution, $attempt, $outbox, $extra_events, $expected_claim, $has_expected_claim, $expected_revision, $run_id) AND fn::wp012_promotion_identity($this, $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id, $wp012_fences, $wp012_routing_original, $wp012_routing_prior, $wp012_routing_ack, $wp012_promotion_original, $navigation_selection, $run_attachment, $execution, $attempt, $outbox, $extra_events, $expected_claim, $has_expected_claim, $expected_revision, $run_id)
    } ELSE IF record_kind = 'run' AND $wp012_original_purpose = 'run_create' {
        fn::wp012_model_lane_run_create_projection($this, true, { purpose: $wp012_original_purpose, action: $wp012_original_action, capability: $wp012_original_capability, subject_kind: $wp012_original_subject_kind, subject_id: $wp012_original_subject_id, workspace_id: $wp012_original_workspace, session_id: $wp012_original_session, resource_id: $wp012_original_resource, grant_id: $wp012_original_grant }, $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id, $wp012_fences, $wp012_routing_original, $wp012_routing_prior, $wp012_routing_ack, $wp012_promotion_original, $navigation_selection, $run_attachment, $execution, $attempt, $outbox, $extra_events, $expected_claim, $has_expected_claim, $expected_revision, $run_id)
    } ELSE IF record_kind = 'lane' AND $wp012_original_purpose = 'lane_create' {
        fn::wp012_model_lane_lane_create_projection($this, true, { purpose: $wp012_original_purpose, action: $wp012_original_action, capability: $wp012_original_capability, subject_kind: $wp012_original_subject_kind, subject_id: $wp012_original_subject_id, workspace_id: $wp012_original_workspace, session_id: $wp012_original_session, resource_id: $wp012_original_resource, grant_id: $wp012_original_grant })
    } ELSE IF record_kind = 'producer_association' {
        fn::wp012_validator_association_record($this, true, $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_validator_association)
    } ELSE IF record_kind = 'session_cleanup_receipt' AND $wp012_original_purpose = 'cloud_consent_revocation' {
        fn::wp012_cloud_revocation_cleanup_projection($this, 'create', $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id, $wp012_fences, $record_kind, $aggregate_id, $record_json, $event_id, $expected_event_stream_version, $expected_last_event_seq)
    } ELSE IF record_kind IN ['role_evidence', 'validator_designation', 'role_evidence_consumption'] {
        fn::wp012_model_lane_role_create($this, $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_role_evidence_create)
    } ELSE {
        ($wp012_original_action = 'create'
            OR ($wp012_original_purpose = 'recovery_execute' AND $wp012_original_action = 'update')
            OR ($wp012_original_purpose = 'routing_transition' AND $wp012_original_action = 'update' AND record_kind IN ['message', 'context_artifact']))
        AND fn::wp012_model_lane_source_access($this, true, $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id, $wp012_fences, $wp012_routing_original, $wp012_routing_prior, $wp012_routing_ack, $wp012_promotion_original, $navigation_selection, $run_attachment, $execution, $attempt, $outbox, $extra_events, $expected_claim, $has_expected_claim, $expected_revision, $run_id) AND fn::wp012_model_lane_source_identity($this, $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id, $wp012_fences, $wp012_routing_original, $wp012_routing_prior, $wp012_routing_ack, $wp012_promotion_original, $navigation_selection, $run_attachment, $execution, $attempt, $outbox, $extra_events, $expected_claim, $has_expected_claim, $expected_revision, $run_id)
    }
    FOR update WHERE IF $wp012_original_purpose = 'lane_cleanup' {
        fn::wp012_cleanup_row($this, 'update', { purpose: $wp012_original_purpose, action: $wp012_original_action, capability: $wp012_original_capability, subject_kind: $wp012_original_subject_kind, subject_id: $wp012_original_subject_id, workspace_id: $wp012_original_workspace, session_id: $wp012_original_session, resource_id: $wp012_original_resource, grant_id: $wp012_original_grant }, { record_id: $record_id, event_id: $event_id, record_json: $record_json, expected: $expected_event_stream_version, lane: $cleanup_lane })
    } ELSE {
        record_kind = 'run' AND fn::wp012_run_attachment_authority($this, true, $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id, $wp012_fences, $wp012_routing_original, $wp012_routing_prior, $run_attachment)
        OR (record_kind = 'lane' AND $wp012_original_purpose = 'lane_create'
            AND $wp012_original_subject_kind = 'workspace' AND $wp012_original_subject_id = workspace_id
            AND $wp012_original_action = 'create' AND $wp012_original_capability = 'fs.write'
            AND $record_kind = 'lane' AND aggregate_id = $aggregate_id AND record::id(id) = $record_id
            AND fn::wp012_model_lane_lane_create_projection($this, false, { purpose: $wp012_original_purpose, action: $wp012_original_action, capability: $wp012_original_capability, subject_kind: $wp012_original_subject_kind, subject_id: $wp012_original_subject_id, workspace_id: $wp012_original_workspace, session_id: $wp012_original_session, resource_id: $wp012_original_resource, grant_id: $wp012_original_grant, publication: true, fences: $wp012_fences })
            AND fn::wp012_context_coordination_fence($this, 'run', run_id, $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id, $wp012_fences)
            AND fn::wp012_context_coordination_fence($this, 'lane', aggregate_id, $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id, $wp012_fences))
        OR (record_kind = 'session_cleanup_receipt' AND $wp012_original_purpose = 'cloud_consent_revocation'
            AND fn::wp012_cloud_revocation_cleanup_projection($this, 'update', $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id, $wp012_fences, $record_kind, $aggregate_id, $record_json, $event_id, $expected_event_stream_version, $expected_last_event_seq))
    }
    FOR delete NONE;

-- This producer branch preserves the original Document Update grant; it is not general content Read.
DEFINE FUNCTION OVERWRITE fn::wp012_model_lane_crdt_dependency_access($row: object, $wp012_original_resource: any, $wp012_original_grant: any, $wp012_original_session: any, $wp012_original_workspace: any, $wp012_original_capability: any, $wp012_original_action: any, $wp012_original_purpose: any, $wp012_original_subject_kind: any, $wp012_original_subject_id: any, $wp012_fences: any, $wp012_routing_original: any, $wp012_routing_prior: any, $wp012_routing_ack: any, $wp012_promotion_original: any, $navigation_selection: any, $run_attachment: any, $execution: any, $attempt: any, $outbox: any, $extra_events: any, $expected_claim: any, $has_expected_claim: any, $expected_revision: any, $run_id: any) {
    IF $wp012_original_purpose = 'final_promotion_read' {
        IF !fn::wp012_promotion_frame($row.workspace_id, false, $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id, $wp012_promotion_original)
            OR !fn::mt120_document_access($row.document_id, $row.workspace_id, 'read', 'fs.read') { RETURN false; };
        LET $input = encoding::json::decode($wp012_promotion_original.input_json);
        LET $input_run_id = $input.run_id;
        LET $sources = SELECT * FROM model_lane_authority WHERE record_kind = 'message' AND run_id = $input_run_id
            AND ('model-lane-message://' + aggregate_id) IN $input.input_refs AND owner_account_id = $row.owner_account_id
            AND actor_principal_id = $row.actor_principal_id AND authenticated_session_id = $row.authenticated_session_id
            AND access_space_id = $row.access_space_id AND workspace_id = $row.workspace_id LIMIT 4097;
        IF array::len($sources) > 4096 { RETURN false; };
        FOR $source IN $sources {
            LET $binding = encoding::json::decode($source.record_json).crdt_authority_binding;
            IF $binding != NONE AND $binding != NULL AND $binding.document_id = $row.document_id
                AND $binding.crdt_document_id = $row.crdt_document_id
                AND fn::wp012_promotion_source_access($source, false, $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id, $wp012_fences, $wp012_routing_original, $wp012_routing_prior, $wp012_routing_ack, $wp012_promotion_original, $navigation_selection, $run_attachment, $execution, $attempt, $outbox, $extra_events, $expected_claim, $has_expected_claim, $expected_revision, $run_id) AND fn::wp012_promotion_identity($source, $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id, $wp012_fences, $wp012_routing_original, $wp012_routing_prior, $wp012_routing_ack, $wp012_promotion_original, $navigation_selection, $run_attachment, $execution, $attempt, $outbox, $extra_events, $expected_claim, $has_expected_claim, $expected_revision, $run_id) { RETURN true; };
        };
        RETURN false;
    };
    IF $wp012_original_purpose IN ['routing_create', 'routing_transition', 'routing_diagnostics_read'] {
        LET $origin = $wp012_routing_original;
        IF $origin.run_id = '' OR !fn::wp012_routing_original(object::extend($row, {
                run_id: $origin.run_id, execution_id: $origin.execution_id }), $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id, $wp012_routing_original, $wp012_routing_prior)
            OR !fn::mt120_document_access($row.document_id, $row.workspace_id, 'read', 'fs.read') { RETURN false; };
        LET $origin_run_id = $origin.run_id;
        LET $sources = SELECT * FROM model_lane_authority WHERE record_kind = 'message' AND run_id = $origin_run_id
            AND owner_account_id = $row.owner_account_id AND actor_principal_id = $row.actor_principal_id
            AND authenticated_session_id = $row.authenticated_session_id AND access_space_id = $row.access_space_id
            AND workspace_id = $row.workspace_id LIMIT 4097;
        IF array::len($sources) > 4096 { RETURN false; };
        FOR $source IN $sources {
            LET $binding = encoding::json::decode($source.record_json).crdt_authority_binding;
            IF $binding != NONE AND $binding != NULL AND $binding.document_id = $row.document_id
                AND $binding.crdt_document_id = $row.crdt_document_id
                AND fn::wp012_routing_source_access($source, false, $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id, $wp012_fences, $wp012_routing_original, $wp012_routing_prior, $wp012_routing_ack, $execution, $attempt, $outbox, $extra_events, $expected_claim, $has_expected_claim, $expected_revision)
                AND fn::wp012_routing_source_identity($source, $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id, $wp012_fences, $wp012_routing_original, $wp012_routing_prior, $wp012_routing_ack, $wp012_promotion_original, $navigation_selection, $run_attachment, $execution, $attempt, $outbox, $extra_events, $expected_claim, $has_expected_claim, $expected_revision, $run_id) { RETURN true; };
        };
        RETURN false;
    };
    IF !fn::wp012_model_lane_original_operation($row, $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id) OR $wp012_original_subject_kind != 'workspace'
        OR !($wp012_original_purpose IN ['handoff', 'consume', 'guarded_message', 'source_read', 'recovery_execute']) { RETURN false; };
    IF $wp012_original_purpose = 'guarded_message' {
        RETURN fn::wp012_context_coordination_fence($row, 'workspace', $row.workspace_id, $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id, $wp012_fences)
            AND fn::wp012_model_lane_resource_domain($row.event_ledger_event_id.authority_resource_id,
                $row.workspace_id, 'rich_document', $row.document_id)
                = type::record('protected_resources', $wp012_original_resource);
    };
    LET $source_record_kind = IF $wp012_original_purpose = 'consume' { 'context_handoff' } ELSE { 'message' };
    LET $sources = SELECT * FROM model_lane_authority WHERE record_kind = $source_record_kind
        AND owner_account_id = $row.owner_account_id AND actor_principal_id = $row.actor_principal_id
        AND authenticated_session_id = $row.authenticated_session_id AND access_space_id = $row.access_space_id
        AND workspace_id = $row.workspace_id;
    FOR $source IN $sources {
        LET $record = encoding::json::decode($source.record_json);
        LET $binding = IF $wp012_original_purpose = 'consume' { $record.crdt_payload } ELSE { $record.crdt_authority_binding };
        IF $binding != NONE AND $binding.document_id = $row.document_id
            AND ($wp012_original_purpose = 'consume' OR $binding.crdt_document_id = $row.crdt_document_id)
            AND fn::wp012_model_lane_source_identity($source, $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id, $wp012_fences, $wp012_routing_original, $wp012_routing_prior, $wp012_routing_ack, $wp012_promotion_original, $navigation_selection, $run_attachment, $execution, $attempt, $outbox, $extra_events, $expected_claim, $has_expected_claim, $expected_revision, $run_id)
            AND ($wp012_original_purpose != 'recovery_execute'
                OR fn::mt120_document_access($binding.document_id, $row.workspace_id, 'read', 'fs.read'))
            AND (($wp012_original_purpose = 'source_read' AND $wp012_original_action = 'read')
                OR (fn::wp012_context_coordination_fence($source, 'run', $source.run_id, $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id, $wp012_fences)
                    AND fn::wp012_context_coordination_fence($source, 'lane', IF $wp012_original_purpose = 'consume' { $record.downstream_lane_id } ELSE { $record.inner.from_lane_id }, $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id, $wp012_fences))) { RETURN true; };
    };
    RETURN false;
};
DEFINE FUNCTION OVERWRITE fn::wp012_model_lane_crdt_document_key($row: object, $kind: string, $identity: string) {
    RETURN crypto::sha256(array::join(['handshake.model-lane.authority.v1', $kind, $identity,
        $row.owner_account_id, $row.actor_principal_id, $row.authenticated_session_id,
        $row.access_space_id, $row.workspace_id], '\u0000'));
};

DEFINE FUNCTION OVERWRITE fn::wp012_model_lane_crdt_document_operation($row: object, $operation: object) {
    IF !fn::mt109_live_session() OR $operation.purpose NOT IN ['crdt_update', 'crdt_snapshot']
        OR $operation.subject_kind != 'rich_document' OR $operation.action != 'update'
        OR !type::is_string($operation.subject_id) OR string::trim($operation.subject_id) = ''
        OR !type::is_string($operation.capability) OR string::trim($operation.capability) = ''
        OR $operation.workspace_id != $row.workspace_id OR $operation.session_id != record::id($auth.id)
        OR $row.owner_account_id != record::id($auth.account_id) OR $row.actor_principal_id != record::id($auth.principal_id)
        OR $row.authenticated_session_id != record::id($auth.id) OR $row.access_space_id != record::id($auth.access_space_id)
        OR !type::is_string($operation.resource_id) OR !type::is_string($operation.grant_id) { RETURN false; };
    LET $resource = type::record('protected_resources', $operation.resource_id);
    LET $grant = type::record('resource_grants', $operation.grant_id);
    RETURN fn::wp012_model_lane_resource_domain($resource, $row.workspace_id, 'rich_document', $operation.subject_id) != NONE
        AND fn::wp012_model_lane_original_grant($resource, $grant, $operation.capability, $operation.action);
};

DEFINE FUNCTION OVERWRITE fn::wp012_model_lane_crdt_document_receipt($row: object, $write: bool, $operation: object) {
    IF !fn::wp012_model_lane_crdt_document_operation($row, $operation)
        OR $row.source_component != 'model_lane_crdt' OR $row.aggregate_type != 'knowledge_crdt_document'
        OR $row.event_type NOT IN ['KNOWLEDGE_CRDT_UPDATE_RECORDED', 'KNOWLEDGE_CRDT_SNAPSHOT_RECORDED']
        OR $row.payload.document_id != $operation.subject_id
        OR !type::is_string($row.payload.crdt_document_id) OR string::trim($row.payload.crdt_document_id) = ''
        OR $row.aggregate_id != $row.payload.crdt_document_id
        OR $row.authority_session_id != $auth.id OR $row.wsids != [$row.workspace_id]
        OR $row.event_version != 'kernel_event_v1' OR $row.event_id != record::id($row.id)
        OR !type::is_string($row.idempotency_key) OR string::trim($row.idempotency_key) = ''
        OR !type::is_string($row.kernel_task_run_id) OR string::trim($row.kernel_task_run_id) = ''
        OR !type::is_string($row.session_run_id) OR string::trim($row.session_run_id) = ''
        OR !type::is_string($row.actor_id) OR string::trim($row.actor_id) = ''
        OR $row.actor_kind NOT IN ['operator', 'model_adapter', 'validation_runner', 'system']
        OR crypto::sha256(encoding::json::encode($row.payload)) != $row.payload_hash { RETURN false; };
    LET $digest = crypto::sha256(array::join(['crdt-event', $row.owner_account_id, $row.actor_principal_id,
        $row.authenticated_session_id, $row.access_space_id, $row.workspace_id, $row.event_type, $row.idempotency_key], '\n'));
    IF $row.event_id != 'crdt_evt_' + $digest { RETURN false; };
    LET $snapshot = $row.event_type = 'KNOWLEDGE_CRDT_SNAPSHOT_RECORDED';
    IF !$snapshot AND $row.payload.actor_id != $row.actor_id { RETURN false; };
    LET $kind = IF $snapshot { 'crdt_snapshot' } ELSE { 'crdt_update' };
    LET $identity = IF $snapshot { $row.payload.snapshot_id } ELSE { $row.payload.update_id };
    IF !type::is_string($identity) OR string::trim($identity) = '' { RETURN false; };
    LET $pending = $row.event_id = $operation.pending_event_id AND $operation.purpose = $kind
        AND $row.authority_resource_id = type::record('protected_resources', $operation.resource_id)
        AND $row.authority_grant_id = type::record('resource_grants', $operation.grant_id)
        AND $row.authority_action = $operation.action AND $row.authority_capability_id = $operation.capability;
    IF $write OR $pending { RETURN $pending; };
    LET $key = fn::wp012_model_lane_crdt_document_key($row, $kind, $identity);
    LET $table = IF $snapshot { 'kernel_crdt_snapshots' } ELSE { 'kernel_crdt_updates' };
    LET $source = (SELECT * FROM ONLY type::record($table, $key));
    RETURN $source != NONE AND $source.event_ledger_event_id = $row.id
        AND fn::wp012_model_lane_crdt_document_identity($source, $snapshot);
};

-- Pure canonical row/receipt identity; operation authorization remains in the access gate.
DEFINE FUNCTION OVERWRITE fn::wp012_model_lane_crdt_document_identity($row: object, $snapshot: bool) {
    IF $row.storage_authority != 'embedded_surrealdb'
        OR !type::is_string($row.crdt_document_id) OR string::trim($row.crdt_document_id) = '' { RETURN false; };
    LET $kind = IF $snapshot { 'crdt_snapshot' } ELSE { 'crdt_update' };
    LET $identity = IF $snapshot { $row.snapshot_id } ELSE { $row.update_id };
    IF !type::is_string($identity) OR string::trim($identity) = ''
        OR $row.actor_kind NOT IN ['operator', 'local_model', 'cloud_model', 'validator', 'system']
        OR !string::starts_with($row.actor_id, $row.actor_kind + ':') { RETURN false; };
    LET $key = fn::wp012_model_lane_crdt_document_key($row, $kind, $identity);
    IF record::id($row.id) != $key { RETURN false; };
    LET $ledger = $row.event_ledger_event_id;
    RETURN $ledger != NONE AND $ledger.source_component = 'model_lane_crdt'
        AND $ledger.aggregate_type = 'knowledge_crdt_document' AND $ledger.aggregate_id = $row.crdt_document_id
        AND $ledger.event_type = IF $snapshot { 'KNOWLEDGE_CRDT_SNAPSHOT_RECORDED' } ELSE { 'KNOWLEDGE_CRDT_UPDATE_RECORDED' }
        AND $ledger.owner_account_id = $row.owner_account_id AND $ledger.actor_principal_id = $row.actor_principal_id
        AND $ledger.authenticated_session_id = $row.authenticated_session_id
        AND $ledger.access_space_id = $row.access_space_id AND $ledger.workspace_id = $row.workspace_id
        AND $ledger.payload.document_id = $row.document_id AND $ledger.actor_id = $row.actor_id
        AND $ledger.actor_kind = fn::wp012_kernel_actor_kind($row.actor_kind)
        AND $ledger.payload.crdt_document_id = $row.crdt_document_id
        AND $row.event_ledger_stream_id = string::concat('knowledge-crdt:', $row.crdt_document_id)
        AND (($snapshot AND $ledger.payload.snapshot_id = $row.snapshot_id
                AND $ledger.payload.snapshot_sha256 = $row.snapshot_sha256
                AND $ledger.payload.covered_update_seq = $row.covered_update_seq
                AND $ledger.payload.state_vector = $row.state_vector)
            OR (!$snapshot AND $ledger.payload.update_id = $row.update_id
                AND $ledger.payload.update_sha256 = $row.update_sha256 AND $ledger.payload.update_seq = $row.update_seq
                AND $ledger.payload.actor_id = $row.actor_id
                AND $ledger.payload.state_vector_before = $row.state_vector_before
                AND $ledger.payload.state_vector_after = $row.state_vector_after));
};
DEFINE FUNCTION OVERWRITE fn::wp012_model_lane_crdt_document_projection($row: object, $write: bool, $snapshot: bool, $operation: object) {
    LET $schema = IF $snapshot { 'hsk.kernel.crdt_snapshot_record@1' } ELSE { 'hsk.kernel.crdt_update_record@1' };
    IF $row.schema_id != $schema OR $row.document_id != $operation.subject_id
        OR !fn::wp012_model_lane_crdt_document_operation($row, $operation)
        OR !fn::wp012_model_lane_crdt_document_identity($row, $snapshot) { RETURN false; };
    IF !$write { RETURN true; };
    LET $kind = IF $snapshot { 'crdt_snapshot' } ELSE { 'crdt_update' };
    IF $operation.purpose != $kind OR record::id($row.event_ledger_event_id) != $operation.pending_event_id { RETURN false; };
    LET $ledger = (SELECT * FROM ONLY $row.event_ledger_event_id);
    RETURN $ledger != NONE AND fn::wp012_model_lane_crdt_document_receipt($ledger, true, $operation);
};

DEFINE FUNCTION OVERWRITE fn::wp012_model_lane_crdt_document_access($row: object, $write: bool, $snapshot: bool, $wp012_original_resource: any, $wp012_original_grant: any, $wp012_original_session: any, $wp012_original_workspace: any, $wp012_original_capability: any, $wp012_original_action: any, $wp012_original_purpose: any, $wp012_original_subject_kind: any, $wp012_original_subject_id: any, $wp012_fences: any, $wp012_routing_original: any, $wp012_routing_prior: any, $wp012_routing_ack: any, $wp012_promotion_original: any, $navigation_selection: any, $run_attachment: any, $execution: any, $attempt: any, $outbox: any, $extra_events: any, $expected_claim: any, $has_expected_claim: any, $expected_revision: any, $run_id: any) {
    IF !$write AND $wp012_original_purpose = 'navigation_read' {
        RETURN fn::wp012_model_lane_navigation_crdt_dependency($row, IF $snapshot { 'snapshot' } ELSE { 'update' }, $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id, $wp012_fences, $wp012_routing_original, $wp012_routing_prior, $wp012_routing_ack, $wp012_promotion_original, $navigation_selection, $run_attachment, $execution, $attempt, $outbox, $extra_events, $expected_claim, $has_expected_claim, $expected_revision, $run_id);
    };
    LET $dependency = !$write AND fn::wp012_model_lane_crdt_dependency_access($row, $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id, $wp012_fences, $wp012_routing_original, $wp012_routing_prior, $wp012_routing_ack, $wp012_promotion_original, $navigation_selection, $run_attachment, $execution, $attempt, $outbox, $extra_events, $expected_claim, $has_expected_claim, $expected_revision, $run_id);
    IF !fn::wp012_model_lane_original_operation($row, $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id)
        OR (!$dependency AND ($wp012_original_subject_kind != 'rich_document'
            OR $wp012_original_subject_id != $row.document_id OR $wp012_original_action != 'update')) { RETURN false; };
    IF $write {
        IF ($snapshot AND $wp012_original_purpose != 'crdt_snapshot')
            OR (!$snapshot AND $wp012_original_purpose != 'crdt_update') { RETURN false; };
    } ELSE IF !$dependency AND !($wp012_original_purpose IN ['crdt_update', 'crdt_snapshot', 'document_claim', 'lease_renew', 'lease_release', 'lease_expiry', 'proposal_record', 'proposal_decide', 'proposal_apply']) { RETURN false; };
    RETURN fn::wp012_model_lane_crdt_document_identity($row, $snapshot);
};
DEFINE TABLE OVERWRITE kernel_crdt_updates SCHEMAFULL
    PERMISSIONS FOR select WHERE IF $wp012_original_purpose IN ['crdt_update', 'crdt_snapshot'] {
        fn::wp012_model_lane_crdt_document_projection($this, false, false, { purpose: $wp012_original_purpose, action: $wp012_original_action, capability: $wp012_original_capability, subject_kind: $wp012_original_subject_kind, subject_id: $wp012_original_subject_id, workspace_id: $wp012_original_workspace, session_id: $wp012_original_session, resource_id: $wp012_original_resource, grant_id: $wp012_original_grant, pending_event_id: $event.event_id })
    } ELSE { fn::mt120_document_access(document_id, workspace_id, 'read', 'fs.read') OR fn::wp012_model_lane_crdt_document_access($this, false, false, $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id, $wp012_fences, $wp012_routing_original, $wp012_routing_prior, $wp012_routing_ack, $wp012_promotion_original, $navigation_selection, $run_attachment, $execution, $attempt, $outbox, $extra_events, $expected_claim, $has_expected_claim, $expected_revision, $run_id) }
    FOR create WHERE IF $wp012_original_purpose IN ['crdt_update', 'crdt_snapshot'] {
        fn::wp012_model_lane_crdt_document_projection($this, true, false, { purpose: $wp012_original_purpose, action: $wp012_original_action, capability: $wp012_original_capability, subject_kind: $wp012_original_subject_kind, subject_id: $wp012_original_subject_id, workspace_id: $wp012_original_workspace, session_id: $wp012_original_session, resource_id: $wp012_original_resource, grant_id: $wp012_original_grant, pending_event_id: $event.event_id })
    } ELSE { (fn::mt120_document_access(document_id, workspace_id, 'update', 'fs.write') AND event_ledger_event_id.authority_session_id = $auth.id AND event_ledger_event_id.wsids = [workspace_id]) OR fn::wp012_model_lane_crdt_document_access($this, true, false, $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id, $wp012_fences, $wp012_routing_original, $wp012_routing_prior, $wp012_routing_ack, $wp012_promotion_original, $navigation_selection, $run_attachment, $execution, $attempt, $outbox, $extra_events, $expected_claim, $has_expected_claim, $expected_revision, $run_id) }
    FOR update NONE FOR delete WHERE fn::mt109_has_workspace_access(workspace_id, 'delete', 'fs.write') AND owner_account_id = NONE;
DEFINE TABLE OVERWRITE kernel_crdt_snapshots SCHEMAFULL
    PERMISSIONS FOR select WHERE IF $wp012_original_purpose IN ['crdt_update', 'crdt_snapshot'] {
        fn::wp012_model_lane_crdt_document_projection($this, false, true, { purpose: $wp012_original_purpose, action: $wp012_original_action, capability: $wp012_original_capability, subject_kind: $wp012_original_subject_kind, subject_id: $wp012_original_subject_id, workspace_id: $wp012_original_workspace, session_id: $wp012_original_session, resource_id: $wp012_original_resource, grant_id: $wp012_original_grant, pending_event_id: $event.event_id })
    } ELSE { fn::wp012_model_lane_crdt_document_access($this, false, true, $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id, $wp012_fences, $wp012_routing_original, $wp012_routing_prior, $wp012_routing_ack, $wp012_promotion_original, $navigation_selection, $run_attachment, $execution, $attempt, $outbox, $extra_events, $expected_claim, $has_expected_claim, $expected_revision, $run_id) }
    FOR create WHERE IF $wp012_original_purpose IN ['crdt_update', 'crdt_snapshot'] {
        fn::wp012_model_lane_crdt_document_projection($this, true, true, { purpose: $wp012_original_purpose, action: $wp012_original_action, capability: $wp012_original_capability, subject_kind: $wp012_original_subject_kind, subject_id: $wp012_original_subject_id, workspace_id: $wp012_original_workspace, session_id: $wp012_original_session, resource_id: $wp012_original_resource, grant_id: $wp012_original_grant, pending_event_id: $event.event_id })
    } ELSE { fn::wp012_model_lane_crdt_document_access($this, true, true, $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id, $wp012_fences, $wp012_routing_original, $wp012_routing_prior, $wp012_routing_ack, $wp012_promotion_original, $navigation_selection, $run_attachment, $execution, $attempt, $outbox, $extra_events, $expected_claim, $has_expected_claim, $expected_revision, $run_id) }
    FOR update, delete NONE;

DEFINE FUNCTION OVERWRITE fn::wp012_model_lane_crdt_lease_subject($row: object, $wp012_original_subject_kind: any, $wp012_original_subject_id: any) {
    RETURN ($row.scope_kind = 'document' AND $wp012_original_subject_kind = 'rich_document'
            AND $row.document_id = $wp012_original_subject_id AND $row.scope_id = $row.crdt_document_id)
        OR ($row.scope_kind IN ['workspace', 'index_run'] AND $wp012_original_subject_kind = 'workspace'
            AND $wp012_original_subject_id = $row.workspace_id
            AND ($row.scope_kind != 'workspace' OR $row.scope_id = $row.workspace_id));
};
DEFINE FUNCTION OVERWRITE fn::wp012_model_lane_crdt_lease_identity($row: object) {
    LET $key = crypto::sha256(array::join(['handshake.model-lane.authority.v1', 'crdt_lease', $row.lease_id,
        $row.owner_account_id, $row.actor_principal_id, $row.authenticated_session_id,
        $row.access_space_id, $row.workspace_id], '\u0000'));
    LET $first = $row.recorded_event_id;
    LET $last = $row.last_transition_event_id;
    RETURN record::id($row.id) = $key AND $first != NONE AND $last != NONE
        AND $first.source_component = 'model_lane_crdt' AND $last.source_component = 'model_lane_crdt'
        AND $first.aggregate_type = 'knowledge_crdt_lease' AND $last.aggregate_type = 'knowledge_crdt_lease'
        AND $first.aggregate_id = $row.lease_id AND $last.aggregate_id = $row.lease_id
        AND $first.event_type = 'KNOWLEDGE_CRDT_LEASE_CLAIMED'
        AND $last.event_type IN ['KNOWLEDGE_CRDT_LEASE_CLAIMED', 'KNOWLEDGE_CRDT_LEASE_RENEWED', 'KNOWLEDGE_CRDT_LEASE_RELEASED', 'KNOWLEDGE_CRDT_LEASE_EXPIRED']
        AND $first.owner_account_id = $row.owner_account_id AND $last.owner_account_id = $row.owner_account_id
        AND $first.actor_principal_id = $row.actor_principal_id AND $last.actor_principal_id = $row.actor_principal_id
        AND $first.authenticated_session_id = $row.authenticated_session_id AND $last.authenticated_session_id = $row.authenticated_session_id
        AND $first.access_space_id = $row.access_space_id AND $last.access_space_id = $row.access_space_id
        AND $first.workspace_id = $row.workspace_id AND $last.workspace_id = $row.workspace_id
        AND $first.actor_id = $row.actor_id AND $last.actor_id = $row.actor_id
        AND $first.actor_kind = fn::wp012_kernel_actor_kind($row.actor_kind) AND $last.actor_kind = fn::wp012_kernel_actor_kind($row.actor_kind)
        AND $first.correlation_id = $row.correlation_id AND $last.correlation_id = $row.correlation_id
        AND $first.payload.lease_id = $row.lease_id AND $last.payload.lease_id = $row.lease_id
        AND $first.payload.lane_id = $row.lane_id AND $first.payload.actor_id = $row.actor_id
        AND $first.payload.session_id = $row.session_id
        AND $first.payload.scope_kind = $row.scope_kind AND $first.payload.scope_id = $row.scope_id
        AND ($row.scope_kind != 'document' OR ($first.payload.document_id = $row.document_id
            AND $first.payload.crdt_document_id = $row.crdt_document_id))
        AND $first.authority_resource_id = $row.authority_resource_id
        AND $first.authority_grant_id = $row.authority_grant_id
        AND $first.authority_action = $row.authority_action
        AND $first.authority_capability_id = $row.authority_capability_id
        AND $first.authority_session_id = type::record('authenticated_sessions', $row.authenticated_session_id)
        AND $row.authority_grant_id.resource_id = $row.authority_resource_id
        AND $row.authority_grant_id.account_id = type::record('local_accounts', $row.owner_account_id)
        AND $row.authority_grant_id.principal_id = type::record('principals', $row.actor_principal_id)
        AND $row.authority_grant_id.access_space_id = type::record('access_spaces', $row.access_space_id);
};
DEFINE FUNCTION OVERWRITE fn::wp012_model_lane_crdt_lease_access($row: object, $write: bool, $wp012_original_resource: any, $wp012_original_grant: any, $wp012_original_session: any, $wp012_original_workspace: any, $wp012_original_capability: any, $wp012_original_action: any, $wp012_original_purpose: any, $wp012_original_subject_kind: any, $wp012_original_subject_id: any, $wp012_fences: any, $wp012_routing_original: any, $wp012_routing_prior: any, $wp012_routing_ack: any, $wp012_promotion_original: any, $navigation_selection: any, $run_attachment: any, $execution: any, $attempt: any, $outbox: any, $extra_events: any, $expected_claim: any, $has_expected_claim: any, $expected_revision: any, $run_id: any) {
    IF !$write AND $wp012_original_purpose = 'navigation_read' { RETURN fn::wp012_model_lane_navigation_crdt_dependency($row, 'lease', $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id, $wp012_fences, $wp012_routing_original, $wp012_routing_prior, $wp012_routing_ack, $wp012_promotion_original, $navigation_selection, $run_attachment, $execution, $attempt, $outbox, $extra_events, $expected_claim, $has_expected_claim, $expected_revision, $run_id); };
    IF !fn::wp012_model_lane_original_operation($row, $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id) { RETURN false; };
    IF !$write AND $wp012_original_purpose IN ['recovery_execute', 'source_read', 'routing_diagnostics_read', 'final_promotion_read'] {
        IF $wp012_original_purpose IN ['routing_diagnostics_read', 'final_promotion_read'] AND $row.document_id = NONE { RETURN false; };
        RETURN fn::wp012_model_lane_crdt_dependency_access($row, $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id, $wp012_fences, $wp012_routing_original, $wp012_routing_prior, $wp012_routing_ack, $wp012_promotion_original, $navigation_selection, $run_attachment, $execution, $attempt, $outbox, $extra_events, $expected_claim, $has_expected_claim, $expected_revision, $run_id);
    };
    IF !$write AND $wp012_original_purpose IN ['consume', 'handoff', 'guarded_message', 'document_claim', 'workspace_claim', 'index_run_claim', 'crdt_update', 'crdt_snapshot', 'proposal_record', 'proposal_decide', 'proposal_apply'] {
        RETURN ($row.scope_kind = 'workspace' AND $row.scope_id = $row.workspace_id)
            OR ($row.scope_kind = 'document' AND $row.document_id != NONE AND $row.crdt_document_id = $row.scope_id
                AND ($wp012_original_subject_kind = 'workspace' OR $row.document_id = $wp012_original_subject_id))
            OR ($row.scope_kind = 'index_run' AND $wp012_original_purpose = 'index_run_claim');
    };
    RETURN fn::wp012_model_lane_crdt_lease_subject($row, $wp012_original_subject_kind, $wp012_original_subject_id)
        AND fn::wp012_context_coordination_fence($row, 'workspace', $row.workspace_id, $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id, $wp012_fences)
        AND (($row.scope_kind = 'document' AND $wp012_original_purpose = 'document_claim')
            OR ($row.scope_kind = 'workspace' AND $wp012_original_purpose = 'workspace_claim')
            OR ($row.scope_kind = 'index_run' AND $wp012_original_purpose = 'index_run_claim')
            OR ($wp012_original_purpose IN ['lease_renew', 'lease_release', 'lease_expiry'] AND $wp012_original_action = 'update'))
        -- Only a running lane claims or renews. Giving up a lease stays possible after its lane has ended.
        AND (!$write OR $wp012_original_purpose IN ['lease_release', 'lease_expiry'] OR fn::wp012_model_lane_lane_runs($row, $row.lane_id, $row.session_id, { purpose: $wp012_original_purpose, action: $wp012_original_action, capability: $wp012_original_capability, subject_kind: $wp012_original_subject_kind, subject_id: $wp012_original_subject_id, workspace_id: $wp012_original_workspace, session_id: $wp012_original_session, resource_id: $wp012_original_resource, grant_id: $wp012_original_grant, fences: $wp012_fences }));
};
DEFINE TABLE OVERWRITE knowledge_crdt_agent_lane_leases SCHEMAFULL
    PERMISSIONS FOR select WHERE fn::wp012_model_lane_crdt_lease_access($this, false, $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id, $wp012_fences, $wp012_routing_original, $wp012_routing_prior, $wp012_routing_ack, $wp012_promotion_original, $navigation_selection, $run_attachment, $execution, $attempt, $outbox, $extra_events, $expected_claim, $has_expected_claim, $expected_revision, $run_id) AND fn::wp012_model_lane_crdt_lease_identity($this)
    FOR create WHERE fn::wp012_model_lane_crdt_lease_access($this, true, $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id, $wp012_fences, $wp012_routing_original, $wp012_routing_prior, $wp012_routing_ack, $wp012_promotion_original, $navigation_selection, $run_attachment, $execution, $attempt, $outbox, $extra_events, $expected_claim, $has_expected_claim, $expected_revision, $run_id) AND fn::wp012_model_lane_crdt_lease_identity($this)
        AND transition_revision = 1 AND renewal_count = 0 AND released_at_utc = NONE AND expired_at_utc = NONE
        AND authority_resource_id = type::record('protected_resources', $wp012_original_resource)
        AND authority_grant_id = type::record('resource_grants', $wp012_original_grant)
        AND authority_action = $wp012_original_action AND authority_capability_id = $wp012_original_capability
        AND authority_subject_kind = $wp012_original_subject_kind AND authority_subject_id = $wp012_original_subject_id
    FOR update WHERE fn::wp012_model_lane_crdt_lease_access($this, true, $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id, $wp012_fences, $wp012_routing_original, $wp012_routing_prior, $wp012_routing_ack, $wp012_promotion_original, $navigation_selection, $run_attachment, $execution, $attempt, $outbox, $extra_events, $expected_claim, $has_expected_claim, $expected_revision, $run_id) AND fn::wp012_model_lane_crdt_lease_identity($this)
    FOR delete NONE;
DEFINE FIELD OVERWRITE lease_id ON knowledge_crdt_agent_lane_leases TYPE string ASSERT IF $this.owner_account_id = NONE AND $this.actor_principal_id = NONE AND $this.authenticated_session_id = NONE AND $this.access_space_id = NONE AND $this.workspace_id = NONE { (record::id($this.id) = $value) } ELSE { $this.owner_account_id != NONE AND $this.actor_principal_id != NONE AND $this.authenticated_session_id != NONE AND $this.access_space_id != NONE AND $this.workspace_id != NONE AND $this.recorded_event_id != NONE AND $this.last_transition_event_id != NONE AND record::id($this.id) = crypto::sha256(array::join(['handshake.model-lane.authority.v1', 'crdt_lease', $value, $this.owner_account_id, $this.actor_principal_id, $this.authenticated_session_id, $this.access_space_id, $this.workspace_id], '\u0000')) };
DEFINE FIELD OVERWRITE authority_resource_id ON knowledge_crdt_agent_lane_leases TYPE option<record<protected_resources>>;
DEFINE FIELD OVERWRITE authority_grant_id ON knowledge_crdt_agent_lane_leases TYPE option<record<resource_grants>>;
DEFINE FIELD OVERWRITE authority_capability_id ON knowledge_crdt_agent_lane_leases TYPE option<string>;
DEFINE FIELD OVERWRITE authority_action ON knowledge_crdt_agent_lane_leases TYPE option<'create' | 'update'>;
DEFINE FIELD OVERWRITE authority_subject_kind ON knowledge_crdt_agent_lane_leases TYPE option<'workspace' | 'rich_document'>;
DEFINE FIELD OVERWRITE authority_subject_id ON knowledge_crdt_agent_lane_leases TYPE option<string>;
DEFINE FIELD OVERWRITE transition_revision ON knowledge_crdt_agent_lane_leases TYPE option<int> ASSERT $value = NONE OR $value > 0;

DEFINE EVENT OVERWRITE wp012_model_lane_crdt_lease_transition ON knowledge_crdt_agent_lane_leases
WHEN $event = 'UPDATE'
THEN {
    IF $before.owner_account_id = NONE AND $before.actor_principal_id = NONE AND $before.authenticated_session_id = NONE AND $before.access_space_id = NONE AND $before.workspace_id = NONE AND $after.owner_account_id = NONE AND $after.actor_principal_id = NONE AND $after.authenticated_session_id = NONE AND $after.access_space_id = NONE AND $after.workspace_id = NONE AND $before.authority_resource_id = NONE AND $after.authority_resource_id = NONE AND $before.authority_grant_id = NONE AND $after.authority_grant_id = NONE AND $before.transition_revision = NONE AND $after.transition_revision = NONE { RETURN NONE; };
    IF !fn::wp012_model_lane_crdt_lease_access($before, true, $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id, $wp012_fences, $wp012_routing_original, $wp012_routing_prior, $wp012_routing_ack, $wp012_promotion_original, $navigation_selection, $run_attachment, $execution, $attempt, $outbox, $extra_events, $expected_claim, $has_expected_claim, $expected_revision, $run_id)
        OR !fn::wp012_model_lane_crdt_lease_access($after, true, $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id, $wp012_fences, $wp012_routing_original, $wp012_routing_prior, $wp012_routing_ack, $wp012_promotion_original, $navigation_selection, $run_attachment, $execution, $attempt, $outbox, $extra_events, $expected_claim, $has_expected_claim, $expected_revision, $run_id)
        OR !fn::wp012_model_lane_crdt_lease_identity($before)
        OR !fn::wp012_model_lane_crdt_lease_identity($after)
        OR $before.released_at_utc != NONE OR $before.expired_at_utc != NONE
        OR $after.transition_revision != $before.transition_revision + 1
        OR $before.last_transition_event_id = $after.last_transition_event_id
        OR $before.id != $after.id OR $before.lease_id != $after.lease_id
        OR $before.owner_account_id != $after.owner_account_id OR $before.actor_principal_id != $after.actor_principal_id
        OR $before.authenticated_session_id != $after.authenticated_session_id OR $before.access_space_id != $after.access_space_id
        OR $before.workspace_id != $after.workspace_id OR $before.document_id != $after.document_id
        OR $before.crdt_document_id != $after.crdt_document_id OR $before.lane_id != $after.lane_id
        OR $before.actor_id != $after.actor_id OR $before.actor_kind != $after.actor_kind
        OR $before.session_id != $after.session_id OR $before.correlation_id != $after.correlation_id
        OR $before.scope_kind != $after.scope_kind OR $before.scope_id != $after.scope_id
        OR $before.claimed_at_utc != $after.claimed_at_utc OR $before.takeover_of != $after.takeover_of
        OR $before.recorded_event_id != $after.recorded_event_id
        OR $before.authority_resource_id != $after.authority_resource_id
        OR $before.authority_grant_id != $after.authority_grant_id
        OR $before.authority_capability_id != $after.authority_capability_id
        OR $before.authority_action != $after.authority_action
        OR $before.authority_subject_kind != $after.authority_subject_kind
        OR $before.authority_subject_id != $after.authority_subject_id
        OR $before.authority_resource_id != type::record('protected_resources', $wp012_original_resource)
        OR $before.authority_grant_id != type::record('resource_grants', $wp012_original_grant)
        OR $before.authority_subject_kind != $wp012_original_subject_kind
        OR $before.authority_subject_id != $wp012_original_subject_id
        OR !fn::wp012_model_lane_original_grant($before.authority_resource_id, $before.authority_grant_id, $before.authority_capability_id, $before.authority_action) {
        THROW 'HSK-403-MODEL-LANE-CRDT-LEASE-TRANSITION';
    };
    LET $receipt = $after.last_transition_event_id;
    IF $receipt.authority_resource_id != type::record('protected_resources', $wp012_original_resource)
        OR $receipt.authority_session_id != $auth.id OR $receipt.authority_action != $wp012_original_action
        OR $receipt.authority_capability_id != $wp012_original_capability {
        THROW 'HSK-403-MODEL-LANE-CRDT-LEASE-TRANSITION';
    };
    IF $wp012_original_purpose = 'lease_renew' {
        IF $receipt.event_type != 'KNOWLEDGE_CRDT_LEASE_RENEWED' OR $before.expires_at_utc <= time::now()
            OR $after.renewal_count != $before.renewal_count + 1 OR $after.expires_at_utc <= time::now()
            OR $after.expires_at_utc != $transition_at + duration::from_secs($ttl_seconds)
            OR $after.released_at_utc != NONE OR $after.expired_at_utc != NONE {
            THROW 'HSK-403-MODEL-LANE-CRDT-LEASE-TRANSITION';
        };
    } ELSE IF $wp012_original_purpose = 'lease_release' {
        IF $receipt.event_type != 'KNOWLEDGE_CRDT_LEASE_RELEASED' OR $after.released_at_utc = NONE
            OR $after.released_at_utc != $transition_at OR $after.released_at_utc > time::now() OR $after.expired_at_utc != NONE
            OR $after.expires_at_utc != $before.expires_at_utc OR $after.renewal_count != $before.renewal_count {
            THROW 'HSK-403-MODEL-LANE-CRDT-LEASE-TRANSITION';
        };
    } ELSE IF $wp012_original_purpose = 'lease_expiry' {
        IF $receipt.event_type != 'KNOWLEDGE_CRDT_LEASE_EXPIRED' OR $before.expires_at_utc > time::now()
            OR $after.expired_at_utc = NONE OR $after.expired_at_utc != $transition_at OR $after.expired_at_utc > time::now() OR $after.released_at_utc != NONE
            OR $after.expires_at_utc != $before.expires_at_utc OR $after.renewal_count != $before.renewal_count {
            THROW 'HSK-403-MODEL-LANE-CRDT-LEASE-TRANSITION';
        };
    } ELSE { THROW 'HSK-403-MODEL-LANE-CRDT-LEASE-TRANSITION'; };
};

DEFINE FIELD OVERWRITE active_scope_key ON knowledge_crdt_agent_lane_leases TYPE string
    VALUE IF $this.owner_account_id = NONE AND $this.actor_principal_id = NONE AND $this.authenticated_session_id = NONE AND $this.access_space_id = NONE AND $this.workspace_id = NONE {
        IF $this.released_at_utc = NONE { 'active:' + type::string($this.scope_kind) + ':' + $this.scope_id } ELSE { 'released:' + $this.lease_id }
    } ELSE IF $this.released_at_utc = NONE AND $this.expired_at_utc = NONE {
        crypto::sha256(array::join(['handshake.model-lane.crdt-lease.active.v1', $this.owner_account_id,
            $this.actor_principal_id, $this.authenticated_session_id, $this.access_space_id, $this.workspace_id,
            $this.scope_kind, $this.scope_id], '\u0000'))
    } ELSE {
        crypto::sha256(array::join(['handshake.model-lane.crdt-lease.closed.v1', $this.owner_account_id,
            $this.actor_principal_id, $this.authenticated_session_id, $this.access_space_id, $this.workspace_id,
            $this.lease_id], '\u0000'))
    };
DEFINE INDEX OVERWRITE pk_knowledge_crdt_agent_lane_leases ON knowledge_crdt_agent_lane_leases
    FIELDS owner_account_id, actor_principal_id, authenticated_session_id, access_space_id, workspace_id, lease_id UNIQUE;

-- Proposal editing retains the original document Update operation and immutable model provenance.
DEFINE FUNCTION OVERWRITE fn::wp012_model_lane_proposal_access($row: object, $write: bool, $wp012_original_resource: any, $wp012_original_grant: any, $wp012_original_session: any, $wp012_original_workspace: any, $wp012_original_capability: any, $wp012_original_action: any, $wp012_original_purpose: any, $wp012_original_subject_kind: any, $wp012_original_subject_id: any, $wp012_fences: any, $wp012_routing_original: any, $wp012_routing_prior: any, $wp012_routing_ack: any, $wp012_promotion_original: any, $navigation_selection: any, $run_attachment: any, $execution: any, $attempt: any, $outbox: any, $extra_events: any, $expected_claim: any, $has_expected_claim: any, $expected_revision: any, $run_id: any) {
    IF !$write AND $wp012_original_purpose = 'navigation_read' { RETURN fn::wp012_model_lane_navigation_crdt_dependency($row, 'proposal', $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id, $wp012_fences, $wp012_routing_original, $wp012_routing_prior, $wp012_routing_ack, $wp012_promotion_original, $navigation_selection, $run_attachment, $execution, $attempt, $outbox, $extra_events, $expected_claim, $has_expected_claim, $expected_revision, $run_id); };
    IF !fn::wp012_model_lane_original_operation($row, $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id) { RETURN false; };
    IF $wp012_original_subject_kind = 'rich_document' AND $wp012_original_subject_id = $row.document_id
        AND $wp012_original_action = 'update' AND $wp012_original_capability = 'fs.write'
        AND $wp012_original_purpose IN ['proposal_record', 'proposal_decide', 'proposal_apply'] {
        RETURN !$write OR fn::wp012_context_coordination_fence($row, 'workspace', $row.workspace_id, $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id, $wp012_fences);
    };
    RETURN !$write AND fn::wp012_model_lane_crdt_dependency_access(object::extend($row, {
        event_ledger_event_id: $row.recorded_event_id
    }), $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id, $wp012_fences, $wp012_routing_original, $wp012_routing_prior, $wp012_routing_ack, $wp012_promotion_original, $navigation_selection, $run_attachment, $execution, $attempt, $outbox, $extra_events, $expected_claim, $has_expected_claim, $expected_revision, $run_id);
};
DEFINE FUNCTION OVERWRITE fn::wp012_model_lane_promotion_identity($row: object) {
    LET $requested_ref = $row.promotion_requested_event_id;
    LET $accepted_ref = $row.promotion_accepted_event_id;
    IF $requested_ref = NONE OR $accepted_ref = NONE OR $requested_ref = $accepted_ref
        OR $row.applied_event_id = NONE OR $row.applied_update_id = NONE
        OR $row.last_transition_event_id != $accepted_ref { RETURN false; };
    -- A closure in a select permission reads record links as the signed-in user, without the operation
    -- parameters that the receipt permission needs. Resolve both receipts here, never in the closure.
    LET $requested = $requested_ref.*;
    LET $accepted = $accepted_ref.*;
    IF $requested = NONE OR $accepted = NONE OR $requested.causation_id != NONE
        OR $accepted.causation_id != record::id($requested_ref)
        OR $requested.event_type != 'PROMOTION_REQUESTED' OR $accepted.event_type != 'PROMOTION_ACCEPTED'
        OR $requested.event_sequence <= $row.applied_event_id.event_sequence
        OR $accepted.event_sequence <= $requested.event_sequence
        OR $accepted.actor_id != $requested.actor_id OR $accepted.session_run_id != $requested.session_run_id
        OR $accepted.kernel_task_run_id != $requested.kernel_task_run_id
        OR $accepted.payload.review_state != 'promoted'
        OR $accepted.payload.applied_update_id != $row.applied_update_id
        OR $accepted.payload.applied_update_sha256 != $row.diff_sha256 { RETURN false; };
    RETURN array::len(array::filter([$requested, $accepted], |$receipt|
        $receipt.source_component != 'knowledge_crdt_ai_edit_proposal'
        OR $receipt.aggregate_type != 'knowledge_ai_edit_promotion' OR $receipt.aggregate_id != $row.proposal_id
        OR $receipt.event_version != 'kernel_event_v1' OR $receipt.event_id != record::id($receipt.id)
        OR $receipt.owner_account_id != $row.owner_account_id OR $receipt.actor_principal_id != $row.actor_principal_id
        OR $receipt.authenticated_session_id != $row.authenticated_session_id OR $receipt.access_space_id != $row.access_space_id
        OR $receipt.workspace_id != $row.workspace_id OR $receipt.wsids != [$row.workspace_id]
        OR $receipt.actor_kind != 'operator' OR $receipt.session_run_id != $receipt.authenticated_session_id
        OR $receipt.correlation_id != $row.correlation_id
        OR $receipt.payload.proposal_id != $row.proposal_id OR $receipt.payload.document_id != $row.document_id
        OR $receipt.payload.crdt_document_id != $row.crdt_document_id OR $receipt.payload.diff_sha256 != $row.diff_sha256
        OR $receipt.payload.recorded_event_id != record::id($row.recorded_event_id)
        OR $receipt.payload.decided_event_id != record::id($row.decided_event_id)
        OR $receipt.payload.applied_event_id != record::id($row.applied_event_id)
        OR $receipt.payload.application_update_id != $row.applied_update_id
        OR $receipt.payload.decided_by != $receipt.actor_id
        OR $receipt.payload.reviewer_principal_id != $receipt.actor_principal_id
        OR $receipt.payload.reviewer_authenticated_session_id != $receipt.authenticated_session_id
        OR $receipt.payload.reviewer_resource_id != record::id($receipt.authority_resource_id)
        OR $receipt.payload.reviewer_grant_id != record::id($receipt.authority_grant_id)
        OR $receipt.payload.reviewer_action != 'update' OR $receipt.authority_action != 'update'
        OR $receipt.payload.reviewer_capability_id != 'fs.write' OR $receipt.authority_capability_id != 'fs.write'
        OR $receipt.authority_session_id != type::record('authenticated_sessions', $receipt.authenticated_session_id)
        OR crypto::sha256(encoding::json::encode($receipt.payload)) != $receipt.payload_hash
    )) = 0 AND $requested.payload.base_update_seq = $row.base_update_seq
        AND $requested.payload.base_state_vector = $row.base_state_vector;
};
DEFINE FUNCTION OVERWRITE fn::wp012_model_lane_proposal_identity($row: object) {
    LET $key = crypto::sha256(array::join(['handshake.model-lane.authority.v1', 'crdt_proposal', $row.proposal_id,
        $row.owner_account_id, $row.actor_principal_id, $row.authenticated_session_id,
        $row.access_space_id, $row.workspace_id], '\u0000'));
    LET $first = $row.recorded_event_id;
    IF record::id($row.id) != $key OR $first = NONE
        OR $first.source_component != 'model_lane_crdt' OR $first.aggregate_type != 'knowledge_crdt_ai_edit_proposal'
        OR $first.aggregate_id != $row.proposal_id OR $first.event_type != 'AI_EDIT_PROPOSAL_RECORDED'
        OR $first.owner_account_id != $row.owner_account_id OR $first.actor_principal_id != $row.actor_principal_id
        OR $first.authenticated_session_id != $row.authenticated_session_id OR $first.access_space_id != $row.access_space_id
        OR $first.workspace_id != $row.workspace_id OR $first.actor_id != $row.actor_id OR $first.actor_kind != fn::wp012_kernel_actor_kind($row.actor_kind)
        OR $first.session_run_id != $row.session_id OR $first.correlation_id != $row.correlation_id
        OR $first.payload.proposal_id != $row.proposal_id OR $first.payload.document_id != $row.document_id
        OR $first.payload.crdt_document_id != $row.crdt_document_id OR $first.payload.base_update_seq != $row.base_update_seq
        OR $first.payload.base_state_vector != $row.base_state_vector OR $first.payload.proposed_diff != $row.proposed_diff
        OR $first.payload.diff_sha256 != $row.diff_sha256 OR $first.payload.source_span_citations != $row.source_span_citations
        OR $first.payload.lease_id != $row.lease_id.lease_id
        OR crypto::sha256(encoding::json::encode($first.payload)) != $first.payload_hash
        OR $row.lease_id = NONE OR !fn::wp012_model_lane_crdt_lease_identity((SELECT * FROM ONLY $row.lease_id)) { RETURN false; };
    IF $row.review_state = 'proposed' {
        RETURN $row.decided_event_id = NONE AND $row.applied_event_id = NONE
            AND $row.promotion_requested_event_id = NONE AND $row.promotion_accepted_event_id = NONE
            AND $row.last_transition_event_id = $first.id AND $row.decided_by = NONE;
    };
    LET $decision = $row.decided_event_id;
    IF $row.review_state NOT IN ['approved', 'rejected', 'promoted'] OR $decision = NONE
        OR $decision.source_component != 'model_lane_crdt' OR $decision.aggregate_type != 'knowledge_crdt_ai_edit_proposal'
        OR $decision.aggregate_id != $row.proposal_id OR $decision.event_type != 'AI_EDIT_PROPOSAL_DECIDED'
        OR $decision.actor_kind != 'operator' OR $decision.actor_id != $row.decided_by
        OR $decision.payload.review_state != IF $row.review_state = 'promoted' { 'approved' } ELSE { $row.review_state } OR $decision.payload.recorded_event_id != record::id($first)
        OR $decision.payload.diff_sha256 != $row.diff_sha256
        OR $decision.payload.reviewer_principal_id != $decision.actor_principal_id
        OR $decision.payload.reviewer_authenticated_session_id != $decision.authenticated_session_id
        OR $decision.payload.reviewer_resource_id != record::id($decision.authority_resource_id)
        OR $decision.payload.reviewer_grant_id != record::id($decision.authority_grant_id)
        OR $decision.payload.reviewer_action != $decision.authority_action
        OR $decision.payload.reviewer_capability_id != $decision.authority_capability_id
        OR $decision.owner_account_id != $row.owner_account_id OR $decision.actor_principal_id != $row.actor_principal_id
        OR $decision.authenticated_session_id != $row.authenticated_session_id OR $decision.access_space_id != $row.access_space_id
        OR $decision.workspace_id != $row.workspace_id OR $decision.session_run_id != $decision.authenticated_session_id
        OR crypto::sha256(encoding::json::encode($decision.payload)) != $decision.payload_hash { RETURN false; };
    IF $row.applied_event_id = NONE {
        RETURN $row.review_state != 'promoted' AND $row.promotion_requested_event_id = NONE AND $row.promotion_accepted_event_id = NONE
            AND $row.applied_update_id = NONE AND $row.applied_update_sha256 = NONE
            AND $row.last_transition_event_id = $decision;
    };
    LET $apply = $row.applied_event_id;
    RETURN $row.review_state IN ['approved', 'promoted'] AND $row.applied_update_sha256 = $row.diff_sha256
        AND $apply.source_component = 'model_lane_crdt' AND $apply.aggregate_type = 'knowledge_crdt_ai_edit_proposal'
        AND $apply.aggregate_id = $row.proposal_id AND $apply.event_type = 'AI_EDIT_PROPOSAL_DECIDED'
        AND $apply.actor_id = $row.actor_id AND $apply.actor_kind = fn::wp012_kernel_actor_kind($row.actor_kind)
        AND $apply.owner_account_id = $row.owner_account_id AND $apply.actor_principal_id = $row.actor_principal_id
        AND $apply.authenticated_session_id = $row.authenticated_session_id AND $apply.access_space_id = $row.access_space_id
        AND $apply.workspace_id = $row.workspace_id AND $apply.session_run_id = $row.session_id
        AND $apply.payload.applied_update_id = $row.applied_update_id
        AND $apply.payload.applied_update_sha256 = $row.diff_sha256 AND $apply.payload.approved_diff_sha256 = $row.diff_sha256
        AND $apply.payload.recorded_event_id = record::id($first)
        AND $apply.payload.decided_event_id = record::id($decision)
        AND $apply.payload.base_update_seq = $row.base_update_seq
        AND $apply.payload.base_state_vector = $row.base_state_vector
        AND (($row.review_state = 'approved' AND $row.last_transition_event_id = $apply
                AND $row.promotion_requested_event_id = NONE AND $row.promotion_accepted_event_id = NONE)
            OR ($row.review_state = 'promoted' AND fn::wp012_model_lane_promotion_identity($row)))
        AND crypto::sha256(encoding::json::encode($apply.payload)) = $apply.payload_hash;
};
DEFINE TABLE OVERWRITE knowledge_crdt_ai_edit_proposals SCHEMAFULL
    PERMISSIONS FOR select WHERE fn::wp012_model_lane_proposal_access($this, false, $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id, $wp012_fences, $wp012_routing_original, $wp012_routing_prior, $wp012_routing_ack, $wp012_promotion_original, $navigation_selection, $run_attachment, $execution, $attempt, $outbox, $extra_events, $expected_claim, $has_expected_claim, $expected_revision, $run_id) AND fn::wp012_model_lane_proposal_identity($this)
    FOR create WHERE $wp012_original_purpose = 'proposal_record'
        AND fn::wp012_model_lane_proposal_access($this, true, $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id, $wp012_fences, $wp012_routing_original, $wp012_routing_prior, $wp012_routing_ack, $wp012_promotion_original, $navigation_selection, $run_attachment, $execution, $attempt, $outbox, $extra_events, $expected_claim, $has_expected_claim, $expected_revision, $run_id) AND fn::wp012_model_lane_proposal_identity($this)
        AND review_state = 'proposed' AND decided_event_id = NONE AND applied_event_id = NONE
    FOR update WHERE $wp012_original_purpose IN ['proposal_decide', 'proposal_apply']
        AND fn::wp012_model_lane_proposal_access($this, true, $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id, $wp012_fences, $wp012_routing_original, $wp012_routing_prior, $wp012_routing_ack, $wp012_promotion_original, $navigation_selection, $run_attachment, $execution, $attempt, $outbox, $extra_events, $expected_claim, $has_expected_claim, $expected_revision, $run_id) AND fn::wp012_model_lane_proposal_identity($this)
    FOR delete NONE;
DEFINE FUNCTION OVERWRITE fn::wp012_model_lane_application_evidence($proposal: object, $update: object, $receipt: object) {
    LET $proof = $receipt.payload.application_evidence;
    LET $proposal_workspace_id = $proposal.workspace_id;
    LET $proposal_document_id = $proposal.document_id;
    LET $proposal_crdt_document_id = $proposal.crdt_document_id;
    LET $proof_base_update_id = $proof.base_update_id;
    LET $proof_base_snapshot_id = $proof.base_snapshot_id;
    LET $bases = SELECT * FROM kernel_crdt_updates WHERE update_id = $proof_base_update_id
        AND owner_account_id = $proposal.owner_account_id AND actor_principal_id = $proposal.actor_principal_id
        AND authenticated_session_id = $proposal.authenticated_session_id AND access_space_id = $proposal.access_space_id
        AND workspace_id = $proposal_workspace_id AND document_id = $proposal_document_id
        AND crdt_document_id = $proposal_crdt_document_id AND update_seq = $proposal.base_update_seq;
    LET $snapshots = SELECT * FROM kernel_crdt_snapshots WHERE snapshot_id = $proof_base_snapshot_id
        AND owner_account_id = $proposal.owner_account_id AND actor_principal_id = $proposal.actor_principal_id
        AND authenticated_session_id = $proposal.authenticated_session_id AND access_space_id = $proposal.access_space_id
        AND workspace_id = $proposal_workspace_id AND document_id = $proposal_document_id
        AND crdt_document_id = $proposal_crdt_document_id AND covered_update_seq = $proposal.base_update_seq;
    // Empty strings stand for a part that does not exist: the update at base 0, and the snapshot at a base without one.
    RETURN (($proposal.base_update_seq = 0 AND $proposal.base_state_vector = 'hsk-sv1:'
                AND $proof.base_update_id = '' AND $proof.base_update_event_id = '')
            OR (array::len($bases) = 1 AND $bases[0].state_vector_after = $proposal.base_state_vector
                AND $proof.base_update_event_id = record::id($bases[0].event_ledger_event_id)
                AND $bases[0].event_ledger_event_id.owner_account_id = $proposal.owner_account_id
                AND $bases[0].event_ledger_event_id.actor_principal_id = $proposal.actor_principal_id
                AND $bases[0].event_ledger_event_id.authenticated_session_id = $proposal.authenticated_session_id
                AND $bases[0].event_ledger_event_id.access_space_id = $proposal.access_space_id
                AND $bases[0].event_ledger_event_id.workspace_id = $proposal.workspace_id))
        AND (($proof.base_snapshot_id = '' AND $proof.base_snapshot_event_id = '')
            OR (array::len($snapshots) = 1 AND $snapshots[0].state_vector = $proposal.base_state_vector
                AND $proof.base_snapshot_event_id = record::id($snapshots[0].event_ledger_event_id)
                AND $snapshots[0].event_ledger_event_id.owner_account_id = $proposal.owner_account_id
                AND $snapshots[0].event_ledger_event_id.actor_principal_id = $proposal.actor_principal_id
                AND $snapshots[0].event_ledger_event_id.authenticated_session_id = $proposal.authenticated_session_id
                AND $snapshots[0].event_ledger_event_id.access_space_id = $proposal.access_space_id
                AND $snapshots[0].event_ledger_event_id.workspace_id = $proposal.workspace_id))
        AND type::is_object($proof) AND $proof.schema_id = 'hsk.model_lane_proposal_application@1'
        AND $proof.operation = 'append_text' AND $proposal.proposed_diff.op = 'append_text'
        AND array::len($proposal.proposed_diff.path) = 1 AND $proof.path = $proposal.proposed_diff.path
        AND type::is_string($proof.path[0]) AND string::trim($proof.path[0]) != ''
        AND $proof.proposal_id = $proposal.proposal_id AND $proof.document_id = $proposal.document_id
        AND $proof.crdt_document_id = $proposal.crdt_document_id AND $proof.base_update_seq = $proposal.base_update_seq
        AND $proof.recorded_event_id = record::id($proposal.recorded_event_id)
        AND $proof.approval_event_id = record::id($proposal.decided_event_id)
        AND $proof.update_id = $update.update_id AND $proof.update_seq = $update.update_seq
        AND $proof.update_event_id = record::id($update.event_ledger_event_id)
        AND $proof.approved_diff_sha256 = $proposal.diff_sha256 AND $proof.yjs_update_sha256 = $update.update_sha256
        AND $proof.approval_event_sequence = $proposal.decided_event_id.event_sequence
        AND $proof.update_event_sequence = $update.event_ledger_event_id.event_sequence
        AND $proof.approval_event_sequence < $proof.update_event_sequence
        AND $receipt.event_sequence > $proof.update_event_sequence
        AND type::is_string($proof.canonical_base_materialization_sha256)
        AND string::matches($proof.canonical_base_materialization_sha256, '^[0-9a-f]{64}$')
        AND type::is_string($proof.canonical_post_materialization_sha256)
        AND string::matches($proof.canonical_post_materialization_sha256, '^[0-9a-f]{64}$')
        AND type::is_string($proof.base_update_id) AND type::is_string($proof.base_snapshot_id)
        AND type::is_string($proof.base_update_event_id) AND type::is_string($proof.base_snapshot_event_id);
};

DEFINE EVENT OVERWRITE wp012_model_lane_proposal_transition ON knowledge_crdt_ai_edit_proposals WHEN $event = 'UPDATE' THEN {
    IF $auth != NONE
        OR $after.owner_account_id != NONE OR $after.applied_event_id != NONE OR $after.last_transition_event_id != NONE
        OR $before.owner_account_id != NONE OR $before.applied_event_id != NONE OR $before.last_transition_event_id != NONE {
        IF !fn::wp012_model_lane_proposal_access($before, true, $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id, $wp012_fences, $wp012_routing_original, $wp012_routing_prior, $wp012_routing_ack, $wp012_promotion_original, $navigation_selection, $run_attachment, $execution, $attempt, $outbox, $extra_events, $expected_claim, $has_expected_claim, $expected_revision, $run_id) OR !fn::wp012_model_lane_proposal_access($after, true, $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id, $wp012_fences, $wp012_routing_original, $wp012_routing_prior, $wp012_routing_ack, $wp012_promotion_original, $navigation_selection, $run_attachment, $execution, $attempt, $outbox, $extra_events, $expected_claim, $has_expected_claim, $expected_revision, $run_id)
            OR !fn::wp012_model_lane_proposal_identity($before) OR !fn::wp012_model_lane_proposal_identity($after) {
            THROW 'HSK-403-MODEL-LANE-PROPOSAL';
        };
        LET $promotion = $wp012_original_purpose = 'proposal_decide' AND $before.review_state = 'approved' AND $after.review_state = 'promoted';
        LET $mutable = IF $promotion {
            ['review_state', 'promotion_requested_event_id', 'promotion_accepted_event_id', 'last_transition_event_id']
        } ELSE IF $wp012_original_purpose = 'proposal_decide' {
            ['review_state', 'decided_by', 'decided_at_utc', 'decision_reason', 'decided_event_id', 'last_transition_event_id']
        } ELSE { ['applied_update_id', 'applied_update_sha256', 'applied_event_id', 'last_transition_event_id'] };
        LET $original = object::from_entries(array::filter(object::entries($before), |$entry| $entry[0] NOT IN $mutable));
        LET $next = object::from_entries(array::filter(object::entries($after), |$entry| $entry[0] NOT IN $mutable));
        IF $original != $next { THROW 'HSK-403-MODEL-LANE-PROPOSAL-IMMUTABLE'; };
        IF $promotion {
            LET $head = SELECT * FROM kernel_crdt_updates WHERE document_id = $before.document_id
                AND crdt_document_id = $before.crdt_document_id AND owner_account_id = $before.owner_account_id
                AND actor_principal_id = $before.actor_principal_id AND authenticated_session_id = $before.authenticated_session_id
                AND access_space_id = $before.access_space_id AND workspace_id = $before.workspace_id ORDER BY update_seq DESC LIMIT 1;
            IF $before.applied_event_id = NONE OR $before.promotion_requested_event_id != NONE OR $before.promotion_accepted_event_id != NONE
                OR $auth.principal_id.principal_kind NOT IN ['human_account', 'break_glass_operator']
                OR $auth.principal_id.status != 'enabled' OR $auth.principal_id.actor_kind != 'operator'
                OR $after.promotion_requested_event_id.actor_id != $auth.principal_id.actor_id
                OR $after.promotion_accepted_event_id.authority_session_id != $auth.id
                OR $after.promotion_accepted_event_id.authority_resource_id != type::record('protected_resources', $wp012_original_resource)
                OR $after.promotion_accepted_event_id.authority_grant_id != type::record('resource_grants', $wp012_original_grant)
                OR array::len($head) != 1 OR $head[0].update_id != $before.applied_update_id
                OR $head[0].update_seq != $before.base_update_seq + 1
                OR !fn::wp012_model_lane_application_evidence($before, $head[0], (SELECT * FROM ONLY $before.applied_event_id)) {
                THROW 'HSK-403-MODEL-LANE-PROPOSAL-PROMOTION';
            };
        } ELSE IF $wp012_original_purpose = 'proposal_decide' {
            IF $before.review_state != 'proposed' OR $after.review_state NOT IN ['approved', 'rejected']
                OR $before.decided_event_id != NONE OR $after.decided_event_id = NONE
                OR $auth.principal_id.principal_kind NOT IN ['human_account', 'break_glass_operator']
                OR $auth.principal_id.actor_kind != 'operator' OR $after.decided_by != $auth.principal_id.actor_id
                OR $after.decided_event_id.authority_session_id != $auth.id
                OR $after.decided_event_id.authority_resource_id != type::record('protected_resources', $wp012_original_resource)
                OR $after.decided_event_id.authority_grant_id != type::record('resource_grants', $wp012_original_grant)
                OR $after.decided_at_utc = NONE OR $after.decided_at_utc > time::now() {
                THROW 'HSK-403-MODEL-LANE-PROPOSAL-REVIEW';
            };
        } ELSE {
            IF $wp012_original_purpose != 'proposal_apply' OR $before.review_state != 'approved'
                OR $before.applied_update_id != NONE OR $after.applied_update_id = NONE
                OR $after.applied_update_sha256 != $before.diff_sha256 { THROW 'HSK-403-MODEL-LANE-PROPOSAL-APPLY'; };
            LET $updates = SELECT * FROM kernel_crdt_updates WHERE update_id = $after.applied_update_id
                AND owner_account_id = $before.owner_account_id AND actor_principal_id = $before.actor_principal_id
                AND authenticated_session_id = $before.authenticated_session_id AND access_space_id = $before.access_space_id
                AND workspace_id = $before.workspace_id AND document_id = $before.document_id AND crdt_document_id = $before.crdt_document_id;
            IF array::len($updates) != 1 OR !fn::wp012_model_lane_crdt_document_access($updates[0], false, false, $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id, $wp012_fences, $wp012_routing_original, $wp012_routing_prior, $wp012_routing_ack, $wp012_promotion_original, $navigation_selection, $run_attachment, $execution, $attempt, $outbox, $extra_events, $expected_claim, $has_expected_claim, $expected_revision, $run_id)
                OR $updates[0].actor_id != $before.actor_id OR $updates[0].actor_kind != $before.actor_kind
                OR $updates[0].session_id != $before.session_id OR $updates[0].trace_id != $before.correlation_id
                OR $updates[0].update_seq != $before.base_update_seq + 1 OR $updates[0].state_vector_before != $before.base_state_vector
                OR $after.applied_event_id.payload.yjs_update_sha256 != $updates[0].update_sha256
                OR $after.applied_event_id.payload.update_seq != $updates[0].update_seq
                OR $after.applied_event_id.payload.update_state_vector_before != $updates[0].state_vector_before
                OR $after.applied_event_id.payload.update_event_ledger_event_id != record::id($updates[0].event_ledger_event_id)
                OR $after.applied_event_id.payload.update_ledger_payload_hash != $updates[0].event_ledger_event_id.payload_hash
                OR !fn::wp012_model_lane_application_evidence($before, $updates[0], (SELECT * FROM ONLY $after.applied_event_id)) {
                THROW 'HSK-403-MODEL-LANE-PROPOSAL-APPLICATION';
            };
        };
    };
};

-- A pre-runtime admission is not a normal lane and never grants process ownership.
DEFINE FUNCTION OVERWRITE fn::wp012_profile_admission_origin_piece($row: object, $wp012_original_resource: any, $wp012_original_grant: any, $wp012_original_session: any, $wp012_original_workspace: any, $wp012_original_capability: any, $wp012_original_action: any, $wp012_original_purpose: any, $wp012_original_subject_kind: any, $wp012_original_subject_id: any, $wp012_fences: any, $wp012_routing_original: any, $wp012_routing_prior: any, $wp012_routing_ack: any, $wp012_promotion_original: any, $navigation_selection: any, $run_attachment: any, $execution: any, $attempt: any, $outbox: any, $extra_events: any, $expected_claim: any, $has_expected_claim: any, $expected_revision: any, $run_id: any) {
    LET $record = encoding::json::decode($row.record_json);
    IF $row.record_kind = 'run' {
        RETURN fn::wp012_engine_profile_snapshot($record.engine_profile)
            AND $record.selected_model_id = $record.engine_profile.profile.model.id
            AND array::len($record.lane_ids) = 1 AND $record.locus_binding != NONE
            AND $record.locus_binding.work_packet_id = $record.work_packet_id
            AND $record.locus_binding.micro_task_id = $record.micro_task_id
            AND $record.locus_binding.task_board_id = $record.task_board_id
            AND $record.locus_binding.owner_session = $record.owner_session;
    };
    LET $run_key = crypto::sha256(array::join(['handshake.model-lane.authority.v1', 'run', $row.run_id,
        $row.owner_account_id, $row.actor_principal_id, $row.authenticated_session_id, $row.access_space_id, $row.workspace_id], '\u0000'));
    LET $run_rows = SELECT * FROM type::record('model_lane_authority', $run_key);
    IF array::len($run_rows) != 1 OR !fn::wp012_model_lane_source_identity($run_rows[0], $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id, $wp012_fences, $wp012_routing_original, $wp012_routing_prior, $wp012_routing_ack, $wp012_promotion_original, $navigation_selection, $run_attachment, $execution, $attempt, $outbox, $extra_events, $expected_claim, $has_expected_claim, $expected_revision, $run_id) { RETURN false; };
    LET $run = encoding::json::decode($run_rows[0].record_json);
    IF $row.record_kind = 'launch_admission' {
        RETURN $record.schema_id = 'hsk.operator_chat_launch_admission@1'
            AND $record.run = $run AND $record.run_id = $run.run_id
            AND $record.event_ledger_stream_id = $run.event_ledger_stream_id
            AND $record.planned_lane_id IN $run.lane_ids
            AND $record.model_session_id = $run.locus_binding.model_session_id
            AND $record.scope.owner_account_id = $row.owner_account_id
            AND $record.scope.actor_principal_id = $row.actor_principal_id
            AND $record.scope.authenticated_session_id = $row.authenticated_session_id
            AND $record.scope.access_space_id = $row.access_space_id AND $record.scope.workspace_id = $row.workspace_id
            AND $record.engine_profile = $run.engine_profile AND fn::wp012_engine_profile_snapshot($record.engine_profile)
            AND $record.original_request.dexterity_launch.engine_profile = $record.engine_profile
            AND $record.original_request.dexterity_launch.engine_profile_session = $record.session_declaration
            AND $record.original_selection.engine_profile_session = $record.session_declaration
            AND $record.session_declaration.execution_mode = 'SINGLE_MODEL_MULTI_ROLE'
            AND $record.session_declaration.memory_policy = 'EPHEMERAL'
            AND $record.session_declaration.parameter_class = 'PUnknown'
            AND $record.session_declaration.spawn_depth >= 0
            AND $record.original_request.dexterity_launch.run_id = $run.run_id
            AND $record.original_request.dexterity_launch.lane_id = $record.planned_lane_id
            AND $record.original_request.owner_role = $run.owner_session
            AND $record.original_request.parent_session_id = $run.coordinator_session_id
            AND $record.original_request.model_artifact_sha256 = $record.engine_profile.profile.model.content_sha256
            AND crypto::sha256(encoding::json::encode($record.original_request)) = $record.original_request_sha256
            AND crypto::sha256(encoding::json::encode($record.original_selection)) = $record.original_selection_sha256
            AND $record.original_selection.model_id = $record.engine_profile.profile.model.id
            AND string::trim($record.original_selection.prompt) != ''
            AND $record.original_selection.working_dir = $record.original_request.working_dir
            AND type::datetime($record.expires_at_utc) > time::now();
    };
    IF $row.record_kind != 'selection_audit' { RETURN false; };
    LET $admission_key = crypto::sha256(array::join(['handshake.model-lane.authority.v1', 'launch_admission', $row.run_id,
        $row.owner_account_id, $row.actor_principal_id, $row.authenticated_session_id, $row.access_space_id, $row.workspace_id], '\u0000'));
    LET $admissions = SELECT record_json FROM type::record('model_lane_authority', $admission_key);
    IF array::len($admissions) != 1 { RETURN false; };
    LET $admission = encoding::json::decode($admissions[0].record_json);
    RETURN $record.run_id = $run.run_id AND $record.event_ledger_stream_id = $run.event_ledger_stream_id
        AND $record.selected_model_id = $admission.engine_profile.profile.model.id
        AND $record.selection_context.engine_profile = $admission.engine_profile
        AND $record.selection_context.session_declaration = $admission.session_declaration
        AND $record.selection_context.original_request_sha256 = $admission.original_request_sha256
        AND $record.selection_context.original_selection_sha256 = $admission.original_selection_sha256
        AND $record.work_packet_id = $run.work_packet_id AND $record.micro_task_id = $run.micro_task_id
        AND $record.task_board_id = $run.task_board_id AND $record.owner_session = $run.owner_session
        AND $record.actor_ref = string::concat('principal://', $row.actor_principal_id);
};

DEFINE FUNCTION OVERWRITE fn::wp012_profile_admission_current_head($origin: object) {
    LET $registries = SELECT data FROM engine_profile_registry
        WHERE owner_account_id = $origin.scope.owner_account_id AND actor_principal_id = $origin.scope.actor_principal_id
        AND access_space_id = $origin.scope.access_space_id AND workspace_id = type::record('workspaces', $origin.scope.workspace_id);
    IF array::len($registries) != 1 { RETURN false; };
    LET $definitions = array::filter($registries[0].data.profiles, |$profile| $profile.profile_id = $origin.engine_profile.profile.id);
    RETURN array::len($definitions) = 1 AND !$definitions[0].tombstoned
        AND array::last($definitions[0].revisions) = $origin.engine_profile;
};

DEFINE FUNCTION OVERWRITE fn::wp012_profile_admission_transition_record($row: object, $write: bool, $wp012_original_resource: any, $wp012_original_grant: any, $wp012_original_session: any, $wp012_original_workspace: any, $wp012_original_capability: any, $wp012_original_action: any, $wp012_original_purpose: any, $wp012_original_subject_kind: any, $wp012_original_subject_id: any, $wp012_fences: any, $wp012_routing_original: any, $wp012_routing_prior: any, $wp012_routing_ack: any, $wp012_promotion_original: any, $navigation_selection: any, $run_attachment: any, $execution: any, $attempt: any, $outbox: any, $extra_events: any, $expected_claim: any, $has_expected_claim: any, $expected_revision: any, $run_id: any) {
    LET $record = encoding::json::decode($row.record_json);
    LET $origin_key = crypto::sha256(array::join(['handshake.model-lane.authority.v1', 'launch_admission', $record.run_id,
        $row.owner_account_id, $row.actor_principal_id, $row.authenticated_session_id, $row.access_space_id, $row.workspace_id], '\u0000'));
    LET $origins = SELECT * FROM type::record('model_lane_authority', $origin_key);
    IF array::len($origins) != 1 OR !fn::wp012_model_lane_source_identity($origins[0], $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id, $wp012_fences, $wp012_routing_original, $wp012_routing_prior, $wp012_routing_ack, $wp012_promotion_original, $navigation_selection, $run_attachment, $execution, $attempt, $outbox, $extra_events, $expected_claim, $has_expected_claim, $expected_revision, $run_id) { RETURN false; };
    LET $origin = encoding::json::decode($origins[0].record_json);
    IF $record.operation_id != $origin.operation_id OR $record.admission_id != $origin.run_id OR $record.run_id != $origin.run_id
        OR $record.event_ledger_stream_id != $origin.event_ledger_stream_id
        OR $record.original_request_sha256 != $origin.original_request_sha256
        OR $record.original_selection_sha256 != $origin.original_selection_sha256
        OR $record.engine_profile != $origin.engine_profile
        OR $record.after.generation != $record.before.generation + 1
        OR $record.transition_id != string::concat($origin.run_id, ':', <string>$record.after.generation) { RETURN false; };
    IF !$write { RETURN true; };
    IF $wp012_original_purpose = 'profile_admission_finalization'
        AND ($record.after.status NOT IN ['expired', 'cancelled', 'failed'] OR ($record.attached_lane_event_id != NONE AND $record.attached_lane_event_id != NULL)) { RETURN false; };
    LET $states = SELECT * FROM type::record('model_lane_profile_admission_state', $origin_key);
    IF array::len($states) != 1 OR $states[0].generation != $record.before.generation
        OR $states[0].status != $record.before.status { RETURN false; };
    LET $allowed = ($record.before.status = 'staged' AND $record.after.status IN ['consumed', 'abandoned', 'failed', 'cancelled', 'expired'])
        OR ($record.before.status = 'consumed' AND $record.after.status IN ['runtime_attached', 'failed', 'cancelled', 'expired']);
    IF !$allowed { RETURN false; };
    IF $record.after.status = 'expired' { RETURN type::datetime($origin.expires_at_utc) <= time::now(); };
    IF $record.after.status = 'consumed' {
        IF type::datetime($origin.expires_at_utc) <= time::now() OR !fn::wp012_profile_admission_current_head($origin) { RETURN false; };
        LET $audit_key = crypto::sha256(array::join(['handshake.model-lane.authority.v1', 'selection_audit',
            string::concat('profile-selection:', $origin.run_id), $row.owner_account_id, $row.actor_principal_id,
            $row.authenticated_session_id, $row.access_space_id, $row.workspace_id], '\u0000'));
        LET $audits = SELECT * FROM type::record('model_lane_authority', $audit_key);
        RETURN array::len($audits) = 1 AND fn::wp012_model_lane_source_identity($audits[0], $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id, $wp012_fences, $wp012_routing_original, $wp012_routing_prior, $wp012_routing_ack, $wp012_promotion_original, $navigation_selection, $run_attachment, $execution, $attempt, $outbox, $extra_events, $expected_claim, $has_expected_claim, $expected_revision, $run_id)
            AND fn::wp012_profile_admission_origin_piece($audits[0], $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id, $wp012_fences, $wp012_routing_original, $wp012_routing_prior, $wp012_routing_ack, $wp012_promotion_original, $navigation_selection, $run_attachment, $execution, $attempt, $outbox, $extra_events, $expected_claim, $has_expected_claim, $expected_revision, $run_id);
    };
    IF $record.after.status = 'runtime_attached' {
        LET $lane_key = crypto::sha256(array::join(['handshake.model-lane.authority.v1', 'lane', $origin.planned_lane_id,
            $row.owner_account_id, $row.actor_principal_id, $row.authenticated_session_id, $row.access_space_id, $row.workspace_id], '\u0000'));
        LET $lanes = SELECT * FROM type::record('model_lane_authority', $lane_key);
        IF array::len($lanes) != 1 OR !fn::wp012_model_lane_source_identity($lanes[0], $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id, $wp012_fences, $wp012_routing_original, $wp012_routing_prior, $wp012_routing_ack, $wp012_promotion_original, $navigation_selection, $run_attachment, $execution, $attempt, $outbox, $extra_events, $expected_claim, $has_expected_claim, $expected_revision, $run_id) { RETURN false; };
        LET $lane = encoding::json::decode($lanes[0].record_json);
        RETURN $lane.run_id = $origin.run_id AND $lane.model_session_id = $origin.model_session_id
            AND $lane.engine_profile = $origin.engine_profile
            AND $lane.process_ownership_ref != NONE AND $lane.process_ownership_ref != NULL
            AND ($lane.no_os_process_reason_ref = NONE OR $lane.no_os_process_reason_ref = NULL)
            AND $record.attached_lane_event_id = $lanes[0].event_id;
    };
    RETURN true;
};

DEFINE FUNCTION OVERWRITE fn::wp012_profile_admission_state_access($row: object, $write: bool, $wp012_original_resource: any, $wp012_original_grant: any, $wp012_original_session: any, $wp012_original_workspace: any, $wp012_original_capability: any, $wp012_original_action: any, $wp012_original_purpose: any, $wp012_original_subject_kind: any, $wp012_original_subject_id: any, $wp012_fences: any, $wp012_routing_original: any, $wp012_routing_prior: any, $wp012_routing_ack: any, $wp012_promotion_original: any, $navigation_selection: any, $run_attachment: any, $execution: any, $attempt: any, $outbox: any, $extra_events: any, $expected_claim: any, $has_expected_claim: any, $expected_revision: any, $run_id: any) {
    LET $origin = $row.origin_id.*;
    IF $origin = NONE OR $origin.record_kind != 'launch_admission'
        OR record::id($row.id) != record::id($origin.id)
        OR !fn::wp012_model_lane_original_operation($origin, $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id)
        OR !fn::wp012_model_lane_source_identity($origin, $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id, $wp012_fences, $wp012_routing_original, $wp012_routing_prior, $wp012_routing_ack, $wp012_promotion_original, $navigation_selection, $run_attachment, $execution, $attempt, $outbox, $extra_events, $expected_claim, $has_expected_claim, $expected_revision, $run_id) { RETURN false; };
    IF $write { RETURN $wp012_original_action = 'create'
        AND $wp012_original_purpose IN ['profile_admission_create', 'profile_admission_transition', 'profile_admission_finalization']; };
    -- Recovery passes over a launch whose admission never reached runtime_attached. It sees a state only with its proof: the
    -- receipt of the admission, or the row of the transition that led to it. Without that proof the run stays an error.
    IF $wp012_original_purpose = 'recovery_execute' {
        IF $wp012_original_action != 'update' OR $wp012_original_capability != 'model_lane.recovery.execute'
            OR !fn::wp012_context_coordination_fence($origin, 'run', $origin.run_id, $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id, $wp012_fences) { RETURN false; };
        LET $origin_run_id = $origin.run_id;
        LET $rows = SELECT * FROM model_lane_authority WHERE record_kind = 'launch_admission_transition' AND run_id = $origin_run_id
            AND owner_account_id = $origin.owner_account_id AND actor_principal_id = $origin.actor_principal_id
            AND authenticated_session_id = $origin.authenticated_session_id
            AND access_space_id = $origin.access_space_id AND workspace_id = $origin.workspace_id;
        IF array::len($rows) != $row.generation - 1 { RETURN false; };
        IF $row.generation = 1 { RETURN $row.status = 'staged' AND $row.receipt_id = $origin.event_ledger_event_id; };
        LET $last = $rows[WHERE event_ledger_event_id = $row.receipt_id];
        RETURN array::len($last) = 1 AND fn::wp012_model_lane_canonical_record_identity($last[0], $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id, $wp012_fences, $wp012_routing_original, $wp012_routing_prior, $wp012_routing_ack, $wp012_promotion_original, $navigation_selection, $run_attachment, $execution, $attempt, $outbox, $extra_events, $expected_claim, $has_expected_claim, $expected_revision, $run_id)
            AND $last[0].aggregate_id = string::concat($origin.run_id, ':', <string>$row.generation)
            AND encoding::json::decode($last[0].record_json).after = { generation: $row.generation, status: $row.status };
    };
    RETURN $wp012_original_purpose IN ['source_read', 'profile_admission_create', 'profile_admission_transition', 'profile_admission_finalization'];
};
DEFINE TABLE OVERWRITE model_lane_profile_admission_state SCHEMAFULL
    PERMISSIONS FOR select WHERE fn::wp012_profile_admission_state_access($this, false, $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id, $wp012_fences, $wp012_routing_original, $wp012_routing_prior, $wp012_routing_ack, $wp012_promotion_original, $navigation_selection, $run_attachment, $execution, $attempt, $outbox, $extra_events, $expected_claim, $has_expected_claim, $expected_revision, $run_id)
    FOR create, update WHERE fn::wp012_profile_admission_state_access($this, true, $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id, $wp012_fences, $wp012_routing_original, $wp012_routing_prior, $wp012_routing_ack, $wp012_promotion_original, $navigation_selection, $run_attachment, $execution, $attempt, $outbox, $extra_events, $expected_claim, $has_expected_claim, $expected_revision, $run_id)
    FOR delete NONE;
DEFINE FIELD OVERWRITE origin_id ON TABLE model_lane_profile_admission_state TYPE record<model_lane_authority>;
DEFINE FIELD OVERWRITE generation ON TABLE model_lane_profile_admission_state TYPE int ASSERT $value > 0;
DEFINE FIELD OVERWRITE status ON TABLE model_lane_profile_admission_state TYPE 'staged' | 'consumed' | 'runtime_attached' | 'abandoned' | 'failed' | 'cancelled' | 'expired';
DEFINE FIELD OVERWRITE receipt_id ON TABLE model_lane_profile_admission_state TYPE record<kernel_event_ledger>;
DEFINE EVENT OVERWRITE profile_admission_state_preimage_guard ON TABLE model_lane_profile_admission_state
    WHEN $event IN ['CREATE', 'UPDATE'] THEN {
        IF $event = 'CREATE' {
            IF $wp012_original_purpose != 'profile_admission_create' OR $after.generation != 1 OR $after.status != 'staged'
                OR $after.receipt_id != $after.origin_id.event_ledger_event_id { THROW 'PROFILE_ADMISSION_INITIAL_STATE_INVALID'; };
        } ELSE {
            LET $receipt = $after.receipt_id.*;
            LET $record = encoding::json::decode($receipt.payload.event_payload_json).record;
            IF $wp012_original_purpose NOT IN ['profile_admission_transition', 'profile_admission_finalization'] OR $before.origin_id != $after.origin_id
                OR $before.generation >= 9223372036854775807 OR $after.generation != $before.generation + 1
                OR $before.receipt_id = $after.receipt_id OR $receipt.aggregate_type != 'launch_admission_transition'
                OR !fn::wp012_model_lane_receipt($receipt, false, $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id, $wp012_fences, $wp012_recovery_discovery_only, $wp012_routing_original, $wp012_routing_prior, $wp012_routing_ack, $wp012_promotion_original, $navigation_selection, $run_attachment, $execution, $attempt, $outbox, $extra_events, $expected_claim, $has_expected_claim, $expected_revision, $run_id, $execution_id, $stage_id, $record_kind, $aggregate_id, $record_id, $record_json, $event_id, $event_payload_json, $event_ledger_stream_id, $expected_event_stream_version, $expected_last_event_seq, false)
                OR $record.before != {generation: $before.generation, status: $before.status}
                OR $record.after != {generation: $after.generation, status: $after.status}
                OR $record.run_id != $after.origin_id.run_id { THROW 'PROFILE_ADMISSION_TRANSITION_PREIMAGE_MISMATCH'; };
        };
    };

DEFINE FUNCTION OVERWRITE fn::wp012_profile_checkpoint_runtime($row: object, $wp012_original_resource: any, $wp012_original_grant: any, $wp012_original_session: any, $wp012_original_workspace: any, $wp012_original_capability: any, $wp012_original_action: any, $wp012_original_purpose: any, $wp012_original_subject_kind: any, $wp012_original_subject_id: any, $wp012_fences: any, $wp012_routing_original: any, $wp012_routing_prior: any, $wp012_routing_ack: any, $wp012_promotion_original: any, $navigation_selection: any, $run_attachment: any, $execution: any, $attempt: any, $outbox: any, $extra_events: any, $expected_claim: any, $has_expected_claim: any, $expected_revision: any, $run_id: any) {
    LET $run_key = crypto::sha256(array::join(['handshake.model-lane.authority.v1', 'run', $row.run_id,
        $row.owner_account_id, $row.actor_principal_id, $row.authenticated_session_id, $row.access_space_id, $row.workspace_id], '\u0000'));
    LET $runs = SELECT * FROM type::record('model_lane_authority', $run_key);
    IF array::len($runs) != 1 OR !fn::wp012_model_lane_canonical_record_identity($runs[0], $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id, $wp012_fences, $wp012_routing_original, $wp012_routing_prior, $wp012_routing_ack, $wp012_promotion_original, $navigation_selection, $run_attachment, $execution, $attempt, $outbox, $extra_events, $expected_claim, $has_expected_claim, $expected_revision, $run_id) { RETURN false; };
    LET $run = encoding::json::decode($runs[0].record_json);
    IF $run.engine_profile = NONE OR $run.engine_profile = NULL { RETURN true; };
    IF array::len($run.lane_ids) != 1 OR !fn::wp012_engine_profile_snapshot($run.engine_profile) { RETURN false; };
    LET $transition_key = crypto::sha256(array::join(['handshake.model-lane.authority.v1', 'launch_admission_transition',
        string::concat($row.run_id, ':3'), $row.owner_account_id, $row.actor_principal_id,
        $row.authenticated_session_id, $row.access_space_id, $row.workspace_id], '\u0000'));
    LET $transitions = SELECT * FROM type::record('model_lane_authority', $transition_key);
    IF array::len($transitions) != 1 OR !fn::wp012_model_lane_canonical_record_identity($transitions[0], $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id, $wp012_fences, $wp012_routing_original, $wp012_routing_prior, $wp012_routing_ack, $wp012_promotion_original, $navigation_selection, $run_attachment, $execution, $attempt, $outbox, $extra_events, $expected_claim, $has_expected_claim, $expected_revision, $run_id) { RETURN false; };
    LET $transition = encoding::json::decode($transitions[0].record_json);
    IF $transition.run_id != $run.run_id OR $transition.engine_profile != $run.engine_profile
        OR $transition.before != {generation: 2, status: 'consumed'}
        OR $transition.after != {generation: 3, status: 'runtime_attached'} { RETURN false; };
    LET $lane_key = crypto::sha256(array::join(['handshake.model-lane.authority.v1', 'lane', $run.lane_ids[0],
        $row.owner_account_id, $row.actor_principal_id, $row.authenticated_session_id, $row.access_space_id, $row.workspace_id], '\u0000'));
    LET $lanes = SELECT * FROM type::record('model_lane_authority', $lane_key);
    IF array::len($lanes) != 1 { RETURN false; };
    -- A lane that has ended keeps its checkpoints, and its end may still be recorded in one.
    LET $launch_event = fn::wp012_model_lane_launch_event($lanes[0]);
    IF $launch_event = NONE OR ($lanes[0].event_stream_version = 1
        AND !fn::wp012_model_lane_canonical_record_identity($lanes[0], $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id, $wp012_fences, $wp012_routing_original, $wp012_routing_prior, $wp012_routing_ack, $wp012_promotion_original, $navigation_selection, $run_attachment, $execution, $attempt, $outbox, $extra_events, $expected_claim, $has_expected_claim, $expected_revision, $run_id)) { RETURN false; };
    LET $lane = encoding::json::decode($lanes[0].record_json);
    RETURN $lane.run_id = $run.run_id AND $lane.lane_id = $run.lane_ids[0] AND $lane.engine_profile = $run.engine_profile
        AND $lane.process_ownership_ref != NONE AND $lane.process_ownership_ref != NULL
        AND string::trim($lane.process_ownership_ref) != ''
        AND ($lane.no_os_process_reason_ref = NONE OR $lane.no_os_process_reason_ref = NULL)
        AND $transition.attached_lane_event_id = $launch_event
        AND $lane.locus_binding.model_session_id = $run.locus_binding.model_session_id;
};

-- A captured routing operation remains bound to the live canonical grant/session.
DEFINE FUNCTION OVERWRITE fn::wp012_routing_authority_snapshot($expected: object, $scope: object, $action: string, $capability: string) {
    IF $expected.session_id != $auth.id OR $expected.account_id != $auth.account_id
        OR $expected.principal_id != $auth.principal_id OR $expected.access_space_id != $auth.access_space_id
        OR $scope.owner_account_id != record::id($auth.account_id)
        OR $scope.actor_principal_id != record::id($auth.principal_id)
        OR $scope.authenticated_session_id != record::id($auth.id)
        OR $scope.access_space_id != record::id($auth.access_space_id)
        OR fn::wp012_model_lane_resource_domain($expected.resource_id, $scope.workspace_id, 'workspace', $scope.workspace_id) = NONE
        OR !fn::wp012_model_lane_original_grant($expected.resource_id, $expected.grant_id, $capability, $action) { RETURN false; };
    LET $grant = $expected.grant_id;
    LET $authority_session = $expected.session_id;
    LET $current = {
        grant_id: $grant, resource_id: $grant.resource_id, account_id: $grant.account_id,
        principal_id: $grant.principal_id, actor_kind: $grant.principal_id.actor_kind,
        actor_id: $grant.principal_id.actor_id, session_id: $authority_session, access_space_id: $grant.access_space_id,
        grant_version: $grant.grant_version,
        policy_versions: [$grant.policy_version, $grant.resource_id.policy_version, $grant.account_id.policy_version,
            $grant.principal_id.policy_version, $grant.access_space_id.policy_version, $authority_session.policy_version],
        revocation_epochs: [$grant.account_id.revocation_epoch, $grant.principal_id.revocation_epoch,
            $grant.access_space_id.revocation_epoch, $authority_session.account_revocation_epoch,
            $authority_session.principal_revocation_epoch, $authority_session.space_revocation_epoch],
        actions: $grant.actions, capability_ids: $grant.capability_ids, delegation_chain: $grant.delegation_chain,
        session_capabilities: $authority_session.delegated_capabilities,
        principal_capabilities: $grant.principal_id.delegated_capabilities,
        capability_profile_id: $grant.principal_id.capability_profile_id,
        statuses: [$grant.status, $grant.resource_id.lifecycle_state, $grant.account_id.status,
            $grant.principal_id.status, $grant.access_space_id.status],
        resource_kind: $grant.resource_id.resource_kind, grant_expires_at: $grant.expires_at,
        session_expires_at: $authority_session.expires_at,
        administration_lifetime: $grant.resource_id.account_administration_lifetime
    };
    RETURN $current = $expected;
};
DEFINE FUNCTION OVERWRITE fn::wp012_routing_original($row: object, $wp012_original_resource: any, $wp012_original_grant: any, $wp012_original_session: any, $wp012_original_workspace: any, $wp012_original_capability: any, $wp012_original_action: any, $wp012_original_purpose: any, $wp012_original_subject_kind: any, $wp012_original_subject_id: any, $wp012_routing_original: any, $wp012_routing_prior: any) {
    LET $binding = $wp012_routing_original;
    IF !type::is_object($binding) OR !type::is_object($binding.original)
        OR !type::is_string($binding.operation_id) OR string::trim($binding.operation_id) = '' { RETURN false; };
    LET $prior = $wp012_routing_prior;
    LET $prior_read = $wp012_original_purpose = 'source_read' AND type::is_object($prior)
        AND $prior.operation_id = $binding.operation_id AND $prior.execution_id = $binding.execution_id
        AND $prior.run_id = $binding.run_id AND $binding.action = 'update' AND $binding.capability_id = 'fs.write';
    LET $effective = IF $prior_read { $binding.source_read } ELSE { $binding.original };
    IF !type::is_object($effective)
        OR $effective.grant_id != type::record('resource_grants', $wp012_original_grant)
        OR $effective.resource_id != type::record('protected_resources', $wp012_original_resource)
        OR !fn::wp012_model_lane_original_operation($row, $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id) { RETURN false; };
    IF $prior_read {
        RETURN $wp012_original_action = 'read' AND $wp012_original_capability = 'fs.read'
            AND fn::wp012_routing_authority_snapshot($binding.source_read, $row, 'read', 'fs.read')
            AND fn::wp012_routing_authority_snapshot($binding.original, $row, 'update', 'fs.write');
    };
    IF $binding.action != $wp012_original_action OR $binding.capability_id != $wp012_original_capability
        OR !fn::wp012_routing_authority_snapshot($binding.original, $row, $binding.action, $binding.capability_id) { RETURN false; };
    RETURN ($wp012_original_purpose IN ['routing_create', 'run_attachment'] AND $binding.action = 'create' AND $binding.capability_id = 'fs.write')
        OR ($wp012_original_purpose = 'routing_transition' AND $binding.action = 'update' AND $binding.capability_id = 'fs.write')
        OR ($wp012_original_purpose = 'routing_diagnostics_read' AND $binding.action = 'read' AND $binding.capability_id = 'diagnostics.read')
        OR ($wp012_original_purpose IN ['source_read', 'promotion_decision_read'] AND $binding.action = 'read' AND $binding.capability_id = 'fs.read');
};
DEFINE FUNCTION OVERWRITE fn::wp012_routing_selected($row: object, $wp012_original_resource: any, $wp012_original_grant: any, $wp012_original_session: any, $wp012_original_workspace: any, $wp012_original_capability: any, $wp012_original_action: any, $wp012_original_purpose: any, $wp012_original_subject_kind: any, $wp012_original_subject_id: any, $wp012_routing_original: any, $wp012_routing_prior: any) {
    LET $binding = $wp012_routing_original;
    IF !fn::wp012_routing_original($row, $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id, $wp012_routing_original, $wp012_routing_prior) { RETURN false; };
    IF !type::is_string($binding.run_id) OR !type::is_string($binding.execution_id)
        OR ($binding.run_id = '' AND $binding.execution_id = '') { RETURN false; };
    RETURN ($binding.run_id = '' OR $binding.run_id = $row.run_id)
        AND ($binding.execution_id = '' OR $binding.execution_id = $row.execution_id);
};
DEFINE FUNCTION OVERWRITE fn::wp012_routing_write_fence($row: object, $wp012_original_resource: any, $wp012_original_grant: any, $wp012_original_session: any, $wp012_original_workspace: any, $wp012_original_capability: any, $wp012_original_action: any, $wp012_original_purpose: any, $wp012_original_subject_kind: any, $wp012_original_subject_id: any, $wp012_fences: any, $wp012_routing_original: any, $wp012_routing_prior: any, $wp012_routing_ack: any, $execution: any, $attempt: any, $outbox: any, $extra_events: any, $expected_claim: any, $has_expected_claim: any, $expected_revision: any) {
    RETURN fn::wp012_routing_selected($row, $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id, $wp012_routing_original, $wp012_routing_prior)
        AND $wp012_routing_original.run_id = $row.run_id
        AND $wp012_routing_original.execution_id = $row.execution_id
        AND $wp012_original_purpose IN ['routing_create', 'routing_transition']
        AND (fn::wp012_context_coordination_fence($row, 'run', $row.run_id, $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id, $wp012_fences) OR fn::wp012_routing_ack_fence($row, $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id, $wp012_fences, $wp012_routing_original, $wp012_routing_prior, $wp012_routing_ack, $execution, $attempt, $outbox, $extra_events, $expected_claim, $has_expected_claim, $expected_revision));
};
DEFINE FUNCTION OVERWRITE fn::wp012_routing_receipt($row: object, $write: bool, $wp012_original_resource: any, $wp012_original_grant: any, $wp012_original_session: any, $wp012_original_workspace: any, $wp012_original_capability: any, $wp012_original_action: any, $wp012_original_purpose: any, $wp012_original_subject_kind: any, $wp012_original_subject_id: any, $wp012_fences: any, $wp012_routing_original: any, $wp012_routing_prior: any, $wp012_routing_ack: any, $execution: any, $attempt: any, $outbox: any, $extra_events: any, $expected_claim: any, $has_expected_claim: any, $expected_revision: any) {
    IF $row.aggregate_type NOT IN ['model_lane_routing_execution', 'model_lane_routing_stage_attempt', 'model_lane_routing_outbox'] {
        RETURN fn::wp012_routing_extra_receipt($row, $write, $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id, $wp012_fences, $wp012_routing_original, $wp012_routing_prior, $wp012_routing_ack, $execution, $attempt, $outbox, $extra_events, $expected_claim, $has_expected_claim, $expected_revision);
    };
    LET $scope = object::extend($row, { run_id: $row.kernel_task_run_id, execution_id: $row.session_run_id });
    -- For a write fn::wp012_routing_write_fence below checks the selection.
    IF !$write AND !fn::wp012_routing_selected($scope, $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id, $wp012_routing_original, $wp012_routing_prior) { RETURN false; };
    IF $row.source_component != 'model_lane_routing_executor'
        OR $row.aggregate_type NOT IN ['model_lane_routing_execution', 'model_lane_routing_stage_attempt', 'model_lane_routing_outbox']
        OR $row.event_id != record::id($row.id) OR $row.event_version != 'kernel_event_v1'
        OR $row.event_type NOT IN ['MODEL_ADAPTER_INVOKED', 'MODEL_RESPONSE_RECORDED', 'SESSION_FAILED']
        OR !string::starts_with($row.event_id, 'routing-event-')
        OR !string::starts_with($row.idempotency_key, 'routing-idempotency-')
        OR $row.authority_session_id != $auth.id OR $row.wsids != [$row.workspace_id]
        OR !type::is_string($row.actor_kind) OR string::trim($row.actor_kind) = ''
        OR !type::is_string($row.actor_id) OR string::trim($row.actor_id) = ''
        OR crypto::sha256(encoding::json::encode($row.payload)) != $row.payload_hash { RETURN false; };
    LET $schema = IF $row.aggregate_type = 'model_lane_routing_execution' { 'hsk.model_lane_routing_execution@5' }
        ELSE IF $row.aggregate_type = 'model_lane_routing_stage_attempt' { 'hsk.model_lane_routing_stage_attempt@4' }
        ELSE { 'hsk.model_lane_routing_outbox@4' };
    IF $row.payload.schema_id != $schema { RETURN false; };
    IF !$write { RETURN true; };
    IF !fn::wp012_routing_write_fence($scope, $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id, $wp012_fences, $wp012_routing_original, $wp012_routing_prior, $wp012_routing_ack, $execution, $attempt, $outbox, $extra_events, $expected_claim, $has_expected_claim, $expected_revision) { RETURN false; };
    IF $row.authority_resource_id != type::record('protected_resources', $wp012_original_resource)
        OR $row.authority_grant_id != type::record('resource_grants', $wp012_original_grant)
        OR $row.authority_action != $wp012_original_action OR $row.authority_capability_id != $wp012_original_capability
        OR $execution.execution_id != $scope.execution_id OR $execution.run_id != $scope.run_id
        OR $execution.record_json.execution_id != $scope.execution_id OR $execution.record_json.run_id != $scope.run_id
        OR ($wp012_original_purpose = 'routing_create' AND $execution.revision != 1) { RETURN false; };
    RETURN IF $row.aggregate_type = 'model_lane_routing_execution' {
        $row.aggregate_id = $execution.execution_id AND fn::wp012_routing_execution_projection($row.payload.record) = $execution.record_json
    } ELSE IF $row.aggregate_type = 'model_lane_routing_stage_attempt' {
        $row.aggregate_id = $attempt.attempt_id AND object::extend($row.payload.record, { event_ledger_event_id: '', event_ledger_seq: 0 }) = $attempt.record_json
            AND $attempt.execution_id = $scope.execution_id AND $attempt.run_id = $scope.run_id
    } ELSE {
        $row.aggregate_id = $outbox.command_id AND $row.payload.status = $outbox.status
            AND $outbox.execution_id = $scope.execution_id AND $outbox.run_id = $scope.run_id
    };
};
DEFINE FUNCTION OVERWRITE fn::wp012_routing_record_access($row: object, $write: bool, $aggregate: string, $wp012_original_resource: any, $wp012_original_grant: any, $wp012_original_session: any, $wp012_original_workspace: any, $wp012_original_capability: any, $wp012_original_action: any, $wp012_original_purpose: any, $wp012_original_subject_kind: any, $wp012_original_subject_id: any, $wp012_fences: any, $wp012_routing_original: any, $wp012_routing_prior: any, $wp012_routing_ack: any, $execution: any, $attempt: any, $outbox: any, $extra_events: any, $expected_claim: any, $has_expected_claim: any, $expected_revision: any) {
    -- For a write fn::wp012_routing_write_fence below checks the selection.
    IF !$write AND !fn::wp012_routing_selected($row, $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id, $wp012_routing_original, $wp012_routing_prior) { RETURN false; };
    LET $ledger = (SELECT * FROM ONLY $row.event_ledger_event_id);
    IF $ledger = NONE OR $ledger.event_sequence != $row.event_ledger_seq
        OR $ledger.aggregate_type != $aggregate OR $ledger.kernel_task_run_id != $row.run_id
        OR $ledger.session_run_id != $row.execution_id
        OR $ledger.owner_account_id != $row.owner_account_id OR $ledger.actor_principal_id != $row.actor_principal_id
        OR $ledger.authenticated_session_id != $row.authenticated_session_id
        OR $ledger.access_space_id != $row.access_space_id OR $ledger.workspace_id != $row.workspace_id { RETURN false; };
    IF $write AND !fn::wp012_routing_write_fence($row, $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id, $wp012_fences, $wp012_routing_original, $wp012_routing_prior, $wp012_routing_ack, $execution, $attempt, $outbox, $extra_events, $expected_claim, $has_expected_claim, $expected_revision) { RETURN false; };
    -- Only $execution.record_json is compared with the receipt, so $execution.revision must be the revision inside it.
    IF $write AND $execution.record_json.revision != $execution.revision { RETURN false; };
    -- UPDATE checks the stored row and then the edited row. A row equal to the stored one may keep its earlier
    -- receipt. A changed row needs a receipt of the bound mutation that is newer than the stored one. Nothing
    -- binds an outbox status to the execution.
    LET $stored = IF $write { LET $current = (SELECT * FROM ONLY $row.id); $current } ELSE { NONE };
    LET $replaced = $write AND $stored != NONE AND $row = $stored;
    IF !fn::wp012_routing_receipt($ledger, $write AND !$replaced, $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id, $wp012_fences, $wp012_routing_original, $wp012_routing_prior, $wp012_routing_ack, $execution, $attempt, $outbox, $extra_events, $expected_claim, $has_expected_claim, $expected_revision) { RETURN false; };
    IF $replaced {
        IF $wp012_original_purpose != 'routing_transition' OR !type::is_int($expected_revision)
            OR $execution.execution_id != $row.execution_id OR $execution.run_id != $row.run_id
            OR $execution.revision != $expected_revision + 1 { RETURN false; };
        IF $aggregate = 'model_lane_routing_execution' {
            IF $row.revision != $expected_revision { RETURN false; };
        } ELSE {
            LET $row_execution_id = $row.execution_id;
            LET $head = (SELECT VALUE record_json FROM model_lane_routing_execution
                WHERE execution_id = $row_execution_id AND run_id = $row.run_id
                AND owner_account_id = $row.owner_account_id AND actor_principal_id = $row.actor_principal_id
                AND authenticated_session_id = $row.authenticated_session_id AND access_space_id = $row.access_space_id
                AND workspace_id = $row.workspace_id LIMIT 2);
            IF array::len($head) != 1 OR $head[0] != $execution.record_json { RETURN false; };
            IF $aggregate = 'model_lane_routing_stage_attempt' {
                IF $row.attempt_id != $attempt.attempt_id OR $row.stage_id != $attempt.stage_id
                    OR $row.attempt != $attempt.attempt { RETURN false; };
            } ELSE IF $row.command_id != $outbox.command_id OR $row.stage_id != $outbox.stage_id
                OR $row.attempt != $outbox.attempt { RETURN false; };
        };
    } ELSE IF $write AND $stored != NONE AND $ledger.event_sequence <= $stored.event_ledger_seq { RETURN false; };
    -- An execution changes only as the product changes it: its own fields in $mutable, and of the stage map only the
    -- stage that this write names. An operator or validator stage succeeds only by its acknowledgement.
    -- Not compared: the hashes of graph and plan, run_span_id, locus_ref, initial_input_sha256, and whether the
    -- dependencies of a claimed stage have ended.
    IF $write AND !$replaced AND $aggregate = 'model_lane_routing_execution' {
        LET $record = $row.record_json;
        LET $earlier = IF $stored = NONE { NONE } ELSE { $stored.record_json };
        LET $changed_id = $attempt.stage_id;
        LET $changed = array::filter(object::entries($record.stages), |$entry| { $entry[0] = $changed_id });
        LET $nodes = array::filter($record.canonical_graph.stages, |$node| { $node.stage_id = $changed_id });
        IF array::len($changed) != 1 OR array::len($nodes) != 1 { RETURN false; };
        LET $stage = $changed[0][1];
        LET $target = $nodes[0].target;
        LET $deciding = array::filter($record.canonical_graph.stages, |$node| { $node.target IN ['operator', 'validator'] });
        LET $decides = $target IN ['operator', 'validator'] OR $stage.dispatch_target IN ['operator', 'validator'];
        LET $former = IF $earlier = NONE { [] } ELSE { array::filter(object::entries($earlier.stages), |$entry| { $entry[0] = $changed_id }) };
        IF $earlier = NONE {
            -- A new execution is that of its selecting decision, with one scheduled stage and no end.
            IF $record.revision != 1 OR $record.status != 'running' OR $record.failure_reason != NULL OR $record.cancel_reason != NULL
                OR array::len(object::entries($record.stages)) != 1 { RETURN false; };
            LET $decision_id = $record.selecting_decision_id;
            LET $decisions = SELECT record_json, event_id, event_seq FROM model_lane_authority
                WHERE record_kind = 'promotion_decision' AND aggregate_id = $decision_id AND run_id = $row.run_id
                AND owner_account_id = $row.owner_account_id AND actor_principal_id = $row.actor_principal_id
                AND authenticated_session_id = $row.authenticated_session_id AND access_space_id = $row.access_space_id
                AND workspace_id = $row.workspace_id LIMIT 2;
            IF array::len($decisions) != 1 { RETURN false; };
            LET $decision = encoding::json::decode($decisions[0].record_json);
            LET $consent = $decision.diagnostic_payload.cloud_consent_receipt_ref;
            IF $decision.decision_id != $decision_id OR $decision.outcome != 'approved'
                OR $decisions[0].event_id != $record.selecting_decision_event_id
                OR $decisions[0].event_seq != $record.selecting_decision_event_seq
                OR $decision.run_id != $record.run_id OR $decision.trace_id != $record.trace_id
                OR $decision.coordinator_session_id != $record.coordinator_session_id
                OR $decision.owner_session != $record.owner_session OR $decision.work_packet_id != $record.work_packet_id
                OR $decision.micro_task_id != $record.micro_task_id OR $decision.task_board_id != $record.task_board_id
                OR $decision.routing_policy != $record.canonical_graph.policy
                OR $decision.diagnostic_payload.routing_graph != $record.canonical_graph
                OR $decision.routing_launch_plan != $record.canonical_launch_plan
                OR !type::is_string($record.initial_input_ref) OR $record.initial_input_ref NOT IN $decision.selected_input_refs
                OR $record.authority != { cloud_consent_receipt_ref: IF type::is_string($consent) { $consent } ELSE { NULL },
                    validator_authority_ref: $decision.validator_authority_ref, operator_authority_ref: $decision.operator_authority_ref }
                { RETURN false; };
            -- The policy says who decides, also when the graph in the decision names another target.
            LET $deciders = array::map($deciding, |$node| { $node.target });
            IF $deciders != (IF $decision.routing_policy = 'operator_lane' { ['operator'] }
                ELSE IF $decision.routing_policy = 'validator_lane' { ['validator'] } ELSE { [] }) { RETURN false; };
        } ELSE {
            LET $mutable = ['status', 'failure_reason', 'cancel_reason', 'revision', 'stages', 'event_ledger_event_id', 'event_ledger_seq'];
            IF object::from_entries(array::filter(object::entries($earlier), |$entry| { $entry[0] NOT IN $mutable }))
                != object::from_entries(array::filter(object::entries($record), |$entry| { $entry[0] NOT IN $mutable }))
                OR object::from_entries(array::filter(object::entries($earlier.stages), |$entry| { $entry[0] != $changed_id }))
                != object::from_entries(array::filter(object::entries($record.stages), |$entry| { $entry[0] != $changed_id }))
                OR ($earlier.status = 'succeeded' AND [$record.status, $record.failure_reason, $record.cancel_reason]
                    != ['succeeded', $earlier.failure_reason, $earlier.cancel_reason]) { RETURN false; };
        };
        IF array::len($former) = 0 {
            -- A stage enters the map scheduled with the execution, or later by its first claim, as the plan names it.
            LET $plans = array::filter($record.canonical_launch_plan, |$plan| { $plan.stage_id = $changed_id });
            IF array::len($plans) != 1 OR $plans[0].dispatch_target != $target { RETURN false; };
            LET $reference = IF $target = 'operator' { $record.authority.operator_authority_ref }
                ELSE IF $target = 'validator' { $record.authority.validator_authority_ref }
                ELSE IF $target = 'cloud_model' { $record.authority.cloud_consent_receipt_ref } ELSE { NULL };
            IF $stage.stage_id != $changed_id OR $stage.attempt != 1 OR $stage.dispatch_target != $target
                OR $stage.state != (IF $earlier = NONE { 'scheduled' } ELSE { 'claimed' })
                OR $stage.expected_run_id != $record.run_id OR $stage.expected_lane_id != ($plans[0].lane_id ?? '')
                OR $stage.expected_model_id != ($plans[0].model_id ?? '') OR $stage.expected_provider != $plans[0].provider
                OR $stage.authority_ref != $reference OR $record.initial_input_ref NOT IN $stage.input_refs
                OR [$stage.authority_request_message_ref, $stage.output_ref, $stage.output_message_ref, $stage.output_sha256,
                    $stage.output_payload] != [NULL, NULL, NULL, NULL, NULL] { RETURN false; };
        } ELSE {
            LET $old_stage = $former[0][1];
            LET $waits = $old_stage.state = 'awaiting_authority' AND $stage.state = 'awaiting_authority';
            LET $fixed = ['stage_id', 'dispatch_target', 'expected_run_id', 'expected_lane_id', 'expected_model_id', 'expected_provider', 'authority_ref'];
            LET $held = array::filter(object::entries($old_stage), |$entry| { $entry[0] IN $fixed OR ($decides AND $entry[0] = 'input_refs')
                OR ($waits AND $entry[0] IN ['lane_id', 'authority_request_message_ref']) });
            IF array::len(array::filter(object::entries($stage), |$entry| { $entry IN $held })) != array::len($held)
                OR $stage.attempt != (IF $old_stage.state = 'compensated' AND $stage.state = 'scheduled' { $old_stage.attempt + 1 } ELSE { $old_stage.attempt })
                { RETURN false; };
            -- An ended stage stays as it is. A compensated one is scheduled as the next attempt, or fails.
            IF $stage != $old_stage AND ($old_stage.state IN ['succeeded', 'joined', 'failed', 'cancelled']
                OR ($old_stage.state = 'compensated' AND $stage.state NOT IN ['scheduled', 'failed'])
                OR ($old_stage.state = 'awaiting_authority'
                    AND $stage.state NOT IN ['awaiting_authority', 'succeeded', 'failed', 'cancelled', 'compensated'])) { RETURN false; };
        };
        IF $decides AND $stage.state IN ['succeeded', 'joined'] AND (array::len($former) = 0 OR $former[0][1] != $stage)
            AND !fn::wp012_routing_ack_fence($row, $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id, $wp012_fences, $wp012_routing_original, $wp012_routing_prior, $wp012_routing_ack, $execution, $attempt, $outbox, $extra_events, $expected_claim, $has_expected_claim, $expected_revision) { RETURN false; };
        -- An execution with a deciding stage succeeds only with it, also while that stage is not in the map yet.
        LET $deciding_ids = array::map($deciding, |$node| { $node.stage_id });
        IF $record.status = 'succeeded' AND array::len(array::filter(object::entries($record.stages), |$entry| { $entry[0] IN $deciding_ids AND $entry[1].state = 'succeeded' }))
            != array::len($deciding_ids) { RETURN false; };
    };
    -- A new attempt or outbox row stands beside the stored execution that this write binds. An attempt begins open.
    IF $write AND $stored = NONE AND $aggregate != 'model_lane_routing_execution' {
        LET $beside_id = $row.execution_id;
        LET $beside = SELECT VALUE record_json FROM model_lane_routing_execution
            WHERE execution_id = $beside_id AND run_id = $row.run_id
            AND owner_account_id = $row.owner_account_id AND actor_principal_id = $row.actor_principal_id
            AND authenticated_session_id = $row.authenticated_session_id AND access_space_id = $row.access_space_id
            AND workspace_id = $row.workspace_id LIMIT 2;
        IF array::len($beside) != 1 OR $beside[0] != $execution.record_json
            OR ($aggregate = 'model_lane_routing_stage_attempt' AND $row.state NOT IN ['scheduled', 'claimed']) { RETURN false; };
    };
    IF $write AND $aggregate = 'model_lane_routing_stage_attempt' {
        LET $bound = array::filter(object::entries($execution.record_json.stages), |$entry| { $entry[0] = $attempt.stage_id });
        IF array::len($bound) != 1 OR $bound[0][1] != $attempt.record_json { RETURN false; };
    };
    RETURN IF $aggregate = 'model_lane_routing_execution' {
        $ledger.aggregate_id = $row.execution_id AND $row.record_json = fn::wp012_routing_execution_projection($ledger.payload.record)
            AND $row.revision = $row.record_json.revision AND (IF $write { $row.context_hash = $execution.context_hash } ELSE { string::len($row.context_hash) = 64 })
    } ELSE IF $aggregate = 'model_lane_routing_stage_attempt' {
        $ledger.aggregate_id = $row.attempt_id AND $row.record_json = object::extend($ledger.payload.record, { event_ledger_event_id: '', event_ledger_seq: 0 })
            AND $row.stage_id = $row.record_json.stage_id AND $row.attempt = $row.record_json.attempt
            AND $row.state = $row.record_json.state AND ($row.lease_owner = $row.record_json.lease_owner OR ($row.lease_owner = NONE AND $row.record_json.lease_owner = NULL))
            AND ($row.fencing_token = $row.record_json.fencing_token OR ($row.fencing_token = NONE AND $row.record_json.fencing_token = NULL))
            AND ($row.lease_expires_at_unix_ms = $row.record_json.lease_expires_at_unix_ms OR ($row.lease_expires_at_unix_ms = NONE AND $row.record_json.lease_expires_at_unix_ms = NULL))
    } ELSE {
        $ledger.aggregate_id = $row.command_id AND $row.status = $ledger.payload.status
            AND (IF $write AND !$replaced {
                $row.stage_id = $outbox.stage_id AND $row.attempt = $outbox.attempt
                    AND $row.lease_owner = $outbox.lease_owner AND $row.fencing_token = $outbox.fencing_token
                    AND $row.lease_expires_at_unix_ms = $outbox.lease_expires_at_unix_ms
            } ELSE { true })
    };
};
DEFINE TABLE OVERWRITE model_lane_routing_execution SCHEMAFULL
    PERMISSIONS FOR select WHERE fn::wp012_routing_record_access($this, false, 'model_lane_routing_execution', $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id, $wp012_fences, $wp012_routing_original, $wp012_routing_prior, $wp012_routing_ack, $execution, $attempt, $outbox, $extra_events, $expected_claim, $has_expected_claim, $expected_revision)
    FOR create WHERE fn::wp012_routing_record_access($this, true, 'model_lane_routing_execution', $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id, $wp012_fences, $wp012_routing_original, $wp012_routing_prior, $wp012_routing_ack, $execution, $attempt, $outbox, $extra_events, $expected_claim, $has_expected_claim, $expected_revision) AND $wp012_original_purpose = 'routing_create'
    FOR update WHERE fn::wp012_routing_record_access($this, true, 'model_lane_routing_execution', $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id, $wp012_fences, $wp012_routing_original, $wp012_routing_prior, $wp012_routing_ack, $execution, $attempt, $outbox, $extra_events, $expected_claim, $has_expected_claim, $expected_revision) AND $wp012_original_purpose = 'routing_transition'
    FOR delete NONE;
DEFINE TABLE OVERWRITE model_lane_routing_stage_attempt SCHEMAFULL
    PERMISSIONS FOR select WHERE fn::wp012_routing_record_access($this, false, 'model_lane_routing_stage_attempt', $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id, $wp012_fences, $wp012_routing_original, $wp012_routing_prior, $wp012_routing_ack, $execution, $attempt, $outbox, $extra_events, $expected_claim, $has_expected_claim, $expected_revision)
    FOR create WHERE fn::wp012_routing_record_access($this, true, 'model_lane_routing_stage_attempt', $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id, $wp012_fences, $wp012_routing_original, $wp012_routing_prior, $wp012_routing_ack, $execution, $attempt, $outbox, $extra_events, $expected_claim, $has_expected_claim, $expected_revision)
    FOR update WHERE fn::wp012_routing_record_access($this, true, 'model_lane_routing_stage_attempt', $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id, $wp012_fences, $wp012_routing_original, $wp012_routing_prior, $wp012_routing_ack, $execution, $attempt, $outbox, $extra_events, $expected_claim, $has_expected_claim, $expected_revision) AND $wp012_original_purpose = 'routing_transition'
    FOR delete NONE;
DEFINE TABLE OVERWRITE model_lane_routing_outbox SCHEMAFULL
    PERMISSIONS FOR select WHERE fn::wp012_routing_record_access($this, false, 'model_lane_routing_outbox', $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id, $wp012_fences, $wp012_routing_original, $wp012_routing_prior, $wp012_routing_ack, $execution, $attempt, $outbox, $extra_events, $expected_claim, $has_expected_claim, $expected_revision)
    FOR create WHERE fn::wp012_routing_record_access($this, true, 'model_lane_routing_outbox', $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id, $wp012_fences, $wp012_routing_original, $wp012_routing_prior, $wp012_routing_ack, $execution, $attempt, $outbox, $extra_events, $expected_claim, $has_expected_claim, $expected_revision)
    FOR update WHERE fn::wp012_routing_record_access($this, true, 'model_lane_routing_outbox', $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id, $wp012_fences, $wp012_routing_original, $wp012_routing_prior, $wp012_routing_ack, $execution, $attempt, $outbox, $extra_events, $expected_claim, $has_expected_claim, $expected_revision) AND $wp012_original_purpose = 'routing_transition'
    FOR delete NONE;
DEFINE FUNCTION OVERWRITE fn::wp012_routing_source_access($row: object, $write: bool, $wp012_original_resource: any, $wp012_original_grant: any, $wp012_original_session: any, $wp012_original_workspace: any, $wp012_original_capability: any, $wp012_original_action: any, $wp012_original_purpose: any, $wp012_original_subject_kind: any, $wp012_original_subject_id: any, $wp012_fences: any, $wp012_routing_original: any, $wp012_routing_prior: any, $wp012_routing_ack: any, $execution: any, $attempt: any, $outbox: any, $extra_events: any, $expected_claim: any, $has_expected_claim: any, $expected_revision: any) {
    LET $origin = $wp012_routing_original;
    LET $scope = object::extend($row, { execution_id: $origin.execution_id });
    IF !fn::wp012_routing_original($scope, $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id, $wp012_routing_original, $wp012_routing_prior) OR $origin.run_id = '' OR $origin.run_id != $row.run_id { RETURN false; };
    LET $record = encoding::json::decode($row.record_json);
    LET $body = IF $row.record_kind = 'message' { $record.inner } ELSE { $record };
    IF type::is_string($body.document_id)
        AND !fn::mt120_document_access($body.document_id, $row.workspace_id, 'read', 'fs.read') { RETURN false; };
    LET $crdt = $record.crdt_authority_binding;
    IF $crdt != NONE AND $crdt != NULL
        AND ($crdt.workspace_id != $row.workspace_id
            OR !fn::mt120_document_access($crdt.document_id, $row.workspace_id, 'read', 'fs.read')) { RETURN false; };
    IF !$write AND $wp012_original_purpose = 'routing_diagnostics_read' {
        IF $row.record_kind = 'promotion_decision' {
            IF !type::is_string($origin.selecting_decision_id) OR $origin.selecting_decision_id != $row.aggregate_id
                OR $record.decision_id != $row.aggregate_id OR $record.run_id != $origin.run_id { RETURN false; };
            LET $seq = $row.event_seq ?? $row.event_sequence;
            LET $origin_run_id = $origin.run_id;
            LET $matches = SELECT * FROM model_lane_routing_execution
                WHERE owner_account_id = $row.owner_account_id AND actor_principal_id = $row.actor_principal_id
                AND authenticated_session_id = $row.authenticated_session_id AND access_space_id = $row.access_space_id
                AND workspace_id = $row.workspace_id AND run_id = $origin_run_id
                AND execution_id = record_json.execution_id AND run_id = record_json.run_id
                AND record_json.selecting_decision_id = $origin.selecting_decision_id
                AND record_json.selecting_decision_event_id = $row.event_id
                AND record_json.selecting_decision_event_seq = $seq LIMIT 2;
            RETURN array::len($matches) = 1 AND fn::wp012_routing_record_access($matches[0], false, 'model_lane_routing_execution', $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id, $wp012_fences, $wp012_routing_original, $wp012_routing_prior, $wp012_routing_ack, $execution, $attempt, $outbox, $extra_events, $expected_claim, $has_expected_claim, $expected_revision);
        };
        RETURN $row.record_kind IN ['run', 'lane', 'message', 'context_artifact', 'context_handoff',
            'recovery_checkpoint', 'recovery_event', 'lease', 'diagnostic_tier', 'mt_runtime_status',
            'launch_admission', 'launch_admission_transition'];
    };
    IF $wp012_original_purpose NOT IN ['routing_create', 'routing_transition', 'source_read'] { RETURN false; };
    IF !$write AND $row.record_kind IN ['run', 'lane'] { RETURN true; };
    IF !$write AND $row.record_kind = 'promotion_decision' {
        RETURN $origin.selecting_decision_id != NONE AND $row.aggregate_id = $origin.selecting_decision_id;
    };
    IF $write {
        IF $row.record_kind = 'message' AND $crdt != NONE AND $crdt != NULL { RETURN false; };
        IF $wp012_original_purpose != 'routing_transition' OR $row.record_kind NOT IN ['message', 'context_artifact']
            OR !type::is_object($origin.source_create)
            OR !fn::wp012_routing_authority_snapshot($origin.source_create, $row, 'create', 'fs.write')
            OR !fn::wp012_routing_write_fence($scope, $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id, $wp012_fences, $wp012_routing_original, $wp012_routing_prior, $wp012_routing_ack, $execution, $attempt, $outbox, $extra_events, $expected_claim, $has_expected_claim, $expected_revision)
            OR $execution.execution_id != $origin.execution_id OR $execution.run_id != $origin.run_id
            OR $attempt.execution_id != $origin.execution_id OR $attempt.run_id != $origin.run_id { RETURN false; };
        LET $stages = array::filter(object::entries($execution.record_json.stages), |$entry| { $entry[0] = $attempt.stage_id });
        IF array::len($stages) != 1 OR $stages[0][1] != $attempt.record_json { RETURN false; };
        LET $stage = $stages[0][1];
        RETURN IF $row.record_kind = 'message' {
            $body.message_id = $row.aggregate_id AND $body.run_id = $row.run_id
                AND ($body.message_id = $stage.output_message_ref OR $body.message_id = $stage.authority_request_message_ref)
                AND ($body.message_id != $stage.output_message_ref
                    OR ($body.payload_ref = $stage.output_ref AND $body.payload_sha256 = $stage.output_sha256))
        } ELSE {
            $body.artifact_binding_id = $row.aggregate_id AND $body.run_id = $row.run_id
                AND $body.artifact_ref = $stage.output_ref AND $body.artifact_sha256 = $stage.output_sha256
                AND $body.content_hash = $stage.output_sha256
        };
    };
    IF $row.record_kind = 'message' AND $origin.input_ref = 'model-lane-message://' + $row.aggregate_id { RETURN true; };
    LET $origin_execution_id = $origin.execution_id;
    LET $executions = SELECT record_json FROM model_lane_routing_execution
        WHERE execution_id = $origin_execution_id AND run_id = $row.run_id
        AND owner_account_id = $row.owner_account_id AND actor_principal_id = $row.actor_principal_id
        AND authenticated_session_id = $row.authenticated_session_id AND access_space_id = $row.access_space_id
        AND workspace_id = $row.workspace_id LIMIT 2;
    IF array::len($executions) > 1 { RETURN false; };
    LET $stages = IF array::len($executions) = 1 { array::map(object::entries($executions[0].record_json.stages), |$entry| { $entry[1] }) } ELSE { [] };
    IF $row.record_kind = 'message' {
        RETURN array::len(array::filter($stages, |$stage| {
            $row.aggregate_id = $stage.output_message_ref OR $row.aggregate_id = $stage.authority_request_message_ref
                OR (array::len($executions) = 1 AND fn::wp012_routing_response_message($body, $stage, $executions[0].record_json))
        })) > 0;
    };
    IF $row.record_kind != 'context_artifact' { RETURN false; };
    IF array::len(array::filter($stages, |$stage| {
        $body.artifact_ref = $stage.output_ref AND $body.artifact_sha256 = $stage.output_sha256
    })) > 0 { RETURN true; };
    LET $row_run_id = $row.run_id;
    LET $inputs = SELECT record_json FROM model_lane_authority
        WHERE record_kind = 'message' AND run_id = $row_run_id
        AND encoding::json::decode(record_json).inner.payload_ref = $body.artifact_ref
        AND encoding::json::decode(record_json).inner.payload_sha256 = $body.artifact_sha256
        AND fn::wp012_routing_artifact_message(encoding::json::decode(record_json).inner, $origin.input_ref,
            $stages, IF array::len($executions) = 1 { $executions[0].record_json } ELSE { {} }) AND owner_account_id = $row.owner_account_id AND actor_principal_id = $row.actor_principal_id
        AND authenticated_session_id = $row.authenticated_session_id AND access_space_id = $row.access_space_id
        AND workspace_id = $row.workspace_id LIMIT 2;
    RETURN array::len(array::filter($inputs, |$input| {
        LET $message = encoding::json::decode($input.record_json).inner;
        RETURN $message.payload_ref = $body.artifact_ref AND $message.payload_sha256 = $body.artifact_sha256
            AND ($origin.input_ref = 'model-lane-message://' + $message.message_id
                OR (array::len($executions) = 1 AND array::len(array::filter($stages, |$stage| {
                    fn::wp012_routing_response_message($message, $stage, $executions[0].record_json)
                })) > 0));
    })) > 0;
};
DEFINE FUNCTION OVERWRITE fn::wp012_routing_execution_projection($record: object) {
    RETURN object::extend($record, { event_ledger_event_id: '', event_ledger_seq: 0,
        stages: object::from_entries(array::map(object::entries($record.stages), |$entry| {
            [$entry[0], object::extend($entry[1], { event_ledger_event_id: '', event_ledger_seq: 0 })]
        })) });
};
DEFINE FUNCTION OVERWRITE fn::wp012_routing_extra_link_access($row: object, $write: bool, $wp012_original_resource: any, $wp012_original_grant: any, $wp012_original_session: any, $wp012_original_workspace: any, $wp012_original_capability: any, $wp012_original_action: any, $wp012_original_purpose: any, $wp012_original_subject_kind: any, $wp012_original_subject_id: any, $wp012_fences: any, $wp012_routing_original: any, $wp012_routing_prior: any, $wp012_routing_ack: any, $execution: any, $attempt: any, $outbox: any, $extra_events: any, $expected_claim: any, $has_expected_claim: any, $expected_revision: any) {
    IF !fn::wp012_routing_selected($row, $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id, $wp012_routing_original, $wp012_routing_prior) { RETURN false; };
    LET $event = (SELECT * FROM ONLY $row.event_ledger_event_id);
    IF $event = NONE OR $row.event_ledger_seq != $event.event_sequence
        OR $row.idempotency_key != $event.idempotency_key OR $event.event_id != record::id($event.id)
        OR $event.event_version != 'kernel_event_v1' OR $event.kernel_task_run_id != $row.run_id
        OR $event.session_run_id != $row.execution_id OR $event.owner_account_id != $row.owner_account_id
        OR $event.actor_principal_id != $row.actor_principal_id
        OR $event.authenticated_session_id != $row.authenticated_session_id
        OR $event.access_space_id != $row.access_space_id OR $event.workspace_id != $row.workspace_id
        OR $event.authority_session_id != $auth.id OR !fn::wp012_routing_extra_receipt($event, false, $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id, $wp012_fences, $wp012_routing_original, $wp012_routing_prior, $wp012_routing_ack, $execution, $attempt, $outbox, $extra_events, $expected_claim, $has_expected_claim, $expected_revision) { RETURN false; };
    IF !$write { RETURN true; };
    RETURN fn::wp012_routing_write_fence($row, $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id, $wp012_fences, $wp012_routing_original, $wp012_routing_prior, $wp012_routing_ack, $execution, $attempt, $outbox, $extra_events, $expected_claim, $has_expected_claim, $expected_revision) AND fn::wp012_routing_extra_receipt($event, true, $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id, $wp012_fences, $wp012_routing_original, $wp012_routing_prior, $wp012_routing_ack, $execution, $attempt, $outbox, $extra_events, $expected_claim, $has_expected_claim, $expected_revision)
        AND $row.execution_id = $execution.execution_id AND $row.run_id = $execution.run_id
        AND $row.revision = $execution.revision;
};
DEFINE TABLE OVERWRITE model_lane_routing_extra_event_link SCHEMAFULL
    PERMISSIONS FOR select WHERE fn::wp012_routing_extra_link_access($this, false, $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id, $wp012_fences, $wp012_routing_original, $wp012_routing_prior, $wp012_routing_ack, $execution, $attempt, $outbox, $extra_events, $expected_claim, $has_expected_claim, $expected_revision)
    FOR create WHERE fn::wp012_routing_extra_link_access($this, true, $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id, $wp012_fences, $wp012_routing_original, $wp012_routing_prior, $wp012_routing_ack, $execution, $attempt, $outbox, $extra_events, $expected_claim, $has_expected_claim, $expected_revision)
    FOR update, delete NONE;
DEFINE FUNCTION OVERWRITE fn::wp012_routing_model_lane_receipt($row: object, $write: bool, $wp012_original_resource: any, $wp012_original_grant: any, $wp012_original_session: any, $wp012_original_workspace: any, $wp012_original_capability: any, $wp012_original_action: any, $wp012_original_purpose: any, $wp012_original_subject_kind: any, $wp012_original_subject_id: any, $wp012_fences: any, $wp012_routing_original: any, $wp012_routing_prior: any, $wp012_routing_ack: any, $execution: any, $attempt: any, $outbox: any, $extra_events: any, $expected_claim: any, $has_expected_claim: any, $expected_revision: any) {
    IF $row.source_component != 'model_lane' OR $row.event_id != record::id($row.id)
        OR $row.event_version != 'kernel_event_v1' OR $row.idempotency_key != $row.event_id
        OR $row.actor_kind != 'principal' OR $row.actor_id != $row.actor_principal_id
        OR $row.authority_session_id != $auth.id OR $row.wsids != [$row.workspace_id]
        OR $row.payload.record_kind != $row.aggregate_type OR $row.payload.run_id != $row.kernel_task_run_id
        OR $row.payload.event_stream_version != 1
        OR crypto::sha256($row.payload.event_payload_json) != $row.payload_hash { RETURN false; };
    LET $payload = encoding::json::decode($row.payload.event_payload_json);
    LET $record = $payload.record;
    LET $body = IF $row.aggregate_type = 'message' { $record.inner } ELSE { $record };
    LET $candidate = object::extend($row, { record_kind: $row.aggregate_type, run_id: $row.kernel_task_run_id,
        execution_id: $wp012_routing_original.execution_id, record_json: encoding::json::encode($record) });
    IF $payload.dexterity_kernel != 'Dexterity' OR $payload.owner_account_id != $row.owner_account_id
        OR $payload.actor_principal_id != $row.actor_principal_id OR $payload.authenticated_session_id != $row.authenticated_session_id
        OR $payload.access_space_id != $row.access_space_id OR $payload.workspace_id != $row.workspace_id
        OR $body.run_id != $row.kernel_task_run_id OR $row.session_run_id != $body.event_ledger_stream_id
        OR !fn::wp012_routing_source_access($candidate, $write, $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id, $wp012_fences, $wp012_routing_original, $wp012_routing_prior, $wp012_routing_ack, $execution, $attempt, $outbox, $extra_events, $expected_claim, $has_expected_claim, $expected_revision) { RETURN false; };
    IF $write {
        LET $create = $wp012_routing_original.source_create;
        RETURN $row.aggregate_type IN ['message', 'context_artifact']
            AND $row.authority_action = 'create' AND $row.authority_capability_id = 'fs.write'
            AND $row.authority_resource_id = $create.resource_id AND $row.authority_grant_id = $create.grant_id
            AND fn::wp012_routing_authority_snapshot($create, $candidate, 'create', 'fs.write')
            AND $payload.schema_id = (IF $row.aggregate_type = 'message' { 'hsk.model_lane_message@1' } ELSE { 'hsk.model_lane_context_bundle_artifact@1' })
            AND $row.event_type = (IF $row.aggregate_type = 'message' { 'MODEL_LANE_MESSAGE_RECORDED' } ELSE { 'MODEL_LANE_AUTHORITY_RECORDED' });
    };
    RETURN $row.event_type IN ['MODEL_LANE_AUTHORITY_RECORDED', 'MODEL_LANE_MESSAGE_RECORDED',
        'MODEL_LANE_RECOVERY_CHECKPOINT_RECORDED', 'MODEL_LANE_RECOVERY_EVENT_RECORDED'];
};
DEFINE FUNCTION OVERWRITE fn::wp012_routing_source_identity($row: object, $wp012_original_resource: any, $wp012_original_grant: any, $wp012_original_session: any, $wp012_original_workspace: any, $wp012_original_capability: any, $wp012_original_action: any, $wp012_original_purpose: any, $wp012_original_subject_kind: any, $wp012_original_subject_id: any, $wp012_fences: any, $wp012_routing_original: any, $wp012_routing_prior: any, $wp012_routing_ack: any, $wp012_promotion_original: any, $navigation_selection: any, $run_attachment: any, $execution: any, $attempt: any, $outbox: any, $extra_events: any, $expected_claim: any, $has_expected_claim: any, $expected_revision: any, $run_id: any) {
    IF $row.record_kind != 'promotion_decision' { RETURN fn::wp012_model_lane_canonical_record_identity($row, $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id, $wp012_fences, $wp012_routing_original, $wp012_routing_prior, $wp012_routing_ack, $wp012_promotion_original, $navigation_selection, $run_attachment, $execution, $attempt, $outbox, $extra_events, $expected_claim, $has_expected_claim, $expected_revision, $run_id); };
    LET $event = (SELECT * FROM ONLY $row.event_ledger_event_id);
    LET $record = encoding::json::decode($row.record_json);
    RETURN record::id($row.id) = crypto::sha256(array::join([
        'handshake.model-lane.authority.v1', $row.record_kind, $row.aggregate_id,
        $row.owner_account_id, $row.actor_principal_id, $row.authenticated_session_id,
        $row.access_space_id, $row.workspace_id], '\u0000'))
        AND $row.aggregate_id = $record.decision_id AND $row.run_id = $record.run_id
        AND $row.event_id = record::id($event.id) AND $event.event_id = $row.event_id
        AND $row.event_seq = $event.event_sequence AND $row.transaction_seq = $row.event_seq
        AND $row.event_stream_version = 1 AND $event.aggregate_type = 'promotion_decision'
        AND $event.aggregate_id = $row.aggregate_id AND $event.kernel_task_run_id = $row.run_id
        AND $event.owner_account_id = $row.owner_account_id AND $event.actor_principal_id = $row.actor_principal_id
        AND $event.authenticated_session_id = $row.authenticated_session_id
        AND $event.access_space_id = $row.access_space_id AND $event.workspace_id = $row.workspace_id
        AND encoding::json::decode($event.payload.event_payload_json).schema_id = 'hsk.model_lane_promotion_decision@1'
        AND encoding::json::decode($event.payload.event_payload_json).record = $record
        AND fn::wp012_routing_model_lane_receipt($event, false, $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id, $wp012_fences, $wp012_routing_original, $wp012_routing_prior, $wp012_routing_ack, $execution, $attempt, $outbox, $extra_events, $expected_claim, $has_expected_claim, $expected_revision);
};
DEFINE FUNCTION OVERWRITE fn::wp012_routing_role_source_access($row: object, $wp012_original_resource: any, $wp012_original_grant: any, $wp012_original_session: any, $wp012_original_workspace: any, $wp012_original_capability: any, $wp012_original_action: any, $wp012_original_purpose: any, $wp012_original_subject_kind: any, $wp012_original_subject_id: any, $wp012_fences: any, $wp012_routing_original: any, $wp012_routing_prior: any, $wp012_routing_ack: any, $execution: any, $attempt: any, $outbox: any, $extra_events: any, $expected_claim: any, $has_expected_claim: any, $expected_revision: any) {
    LET $origin = $wp012_routing_original;
    IF $row.record_kind != 'role_evidence' { RETURN false; };
    IF !fn::wp012_routing_original($row, $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id, $wp012_routing_original, $wp012_routing_prior) { RETURN false; };
    IF $origin.action != 'update' OR $origin.capability_id != 'fs.write'
        OR $origin.run_id != $row.run_id OR $origin.execution_id = ''
        OR !type::is_object($origin.source_read) { RETURN false; };
    IF !fn::wp012_routing_authority_snapshot($origin.source_read, $row, 'read', 'fs.read') { RETURN false; };
    LET $prior = $wp012_routing_prior;
    LET $ack = $wp012_routing_ack;
    LET $ack_mode = $wp012_original_purpose = 'routing_transition' AND type::is_object($ack)
        AND $ack.operation_id = $origin.operation_id AND $ack.execution_id = $origin.execution_id;
    IF !$ack_mode AND !($wp012_original_purpose = 'source_read' AND type::is_object($prior)
        AND $prior.operation_id = $origin.operation_id AND $prior.run_id = $origin.run_id
        AND $prior.execution_id = $origin.execution_id AND $row.event_id = $prior.event_id) { RETURN false; };
    LET $execution = IF $ack_mode {
        LET $events = SELECT * FROM ONLY type::record('kernel_event_ledger', $ack.observed_execution_event_id);
        IF $events = NONE OR $events.aggregate_type != 'model_lane_routing_execution'
            OR !fn::wp012_routing_receipt($events, false, $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id, $wp012_fences, $wp012_routing_original, $wp012_routing_prior, $wp012_routing_ack, $execution, $attempt, $outbox, $extra_events, $expected_claim, $has_expected_claim, $expected_revision) { NONE } ELSE { $events.payload.record }
    } ELSE {
        LET $origin_execution_id = $origin.execution_id;
        LET $rows = SELECT record_json FROM model_lane_routing_execution
            WHERE execution_id = $origin_execution_id AND run_id = $row.run_id
            AND owner_account_id = $row.owner_account_id AND actor_principal_id = $row.actor_principal_id
            AND authenticated_session_id = $row.authenticated_session_id AND access_space_id = $row.access_space_id
            AND workspace_id = $row.workspace_id LIMIT 2;
        IF array::len($rows) != 1 { NONE } ELSE { $rows[0].record_json }
    };
    IF !type::is_object($execution) { RETURN false; };
    LET $stage_id = IF $ack_mode { $ack.stage_id } ELSE { $prior.stage_id };
    LET $stages = array::filter(object::entries($execution.stages), |$entry| { $entry[0] = $stage_id });
    IF array::len($stages) != 1 OR $execution.execution_id != $origin.execution_id OR $execution.run_id != $row.run_id { RETURN false; };
    LET $stage = $stages[0][1];
    LET $prior_event = IF $ack_mode { $ack.prior_event_id } ELSE { $prior.event_id };
    IF $stage.authority_ref != 'eventledger://role-authority/' + $prior_event { RETURN false; };
    LET $record = encoding::json::decode($row.record_json);
    LET $body = $record.body;
    LET $scope = { owner_account_id: $row.owner_account_id, actor_principal_id: $row.actor_principal_id,
        authenticated_session_id: $row.authenticated_session_id, access_space_id: $row.access_space_id, workspace_id: $row.workspace_id };
    IF $body.scope != $scope OR $body.run.run_id != $execution.run_id
        OR $body.run.trace_id != $execution.trace_id OR $body.run.coordinator_session_id != $execution.coordinator_session_id
        OR $body.run.owner_session != $execution.owner_session OR $body.run.work_packet_id != $execution.work_packet_id
        OR $body.run.micro_task_id != $execution.micro_task_id OR $body.run.task_board_id != $execution.task_board_id
        OR $body.run.locus_binding_ref != $execution.locus_ref { RETURN false; };
    IF $row.event_id = $prior_event { RETURN true; };
    IF !$ack_mode OR $row.event_id != $ack.acknowledgement_event_id { RETURN false; };
    LET $priors = SELECT * FROM model_lane_authority WHERE record_kind = 'role_evidence' AND event_id = $prior_event
        AND run_id = $row.run_id AND owner_account_id = $row.owner_account_id
        AND actor_principal_id = $row.actor_principal_id AND authenticated_session_id = $row.authenticated_session_id
        AND access_space_id = $row.access_space_id AND workspace_id = $row.workspace_id LIMIT 2;
    IF array::len($priors) != 1 OR !fn::wp012_model_lane_role_record_identity($priors[0], $scope) { RETURN false; };
    LET $prior_body = encoding::json::decode($priors[0].record_json).body;
    IF $prior_body.purpose != 'prior_selection' OR $body.role != $prior_body.role
        OR $body.issuer != $prior_body.issuer OR $body.subject != $prior_body.subject OR $body.run != $prior_body.run
        OR $body.designation != $prior_body.designation OR $body.validator_execution != $prior_body.validator_execution
        OR $body.expected.aggregate_id != $prior_body.expected.aggregate_id
        OR $body.expected.base_ref != $prior_body.expected.base_ref
        OR $body.expected.base_vector_ref != $prior_body.expected.base_vector_ref
        OR $body.expected.schema_id != $prior_body.expected.schema_id { RETURN false; };
    LET $key = $body.purpose.stage_acknowledgement;
    RETURN type::is_object($key) AND $key.execution_id = $origin.execution_id AND $key.stage_id = $stage_id
        AND $key.prior_receipt_ref = 'eventledger://role-authority/' + $prior_event
        AND $key.authority_request_message_ref = $stage.authority_request_message_ref
        AND $key.lane_id = $stage.expected_lane_id AND $key.selecting_decision_id = $execution.selecting_decision_id;
};
DEFINE FUNCTION OVERWRITE fn::wp012_routing_role_receipt($row: object, $write: bool, $wp012_original_resource: any, $wp012_original_grant: any, $wp012_original_session: any, $wp012_original_workspace: any, $wp012_original_capability: any, $wp012_original_action: any, $wp012_original_purpose: any, $wp012_original_subject_kind: any, $wp012_original_subject_id: any, $wp012_fences: any, $wp012_routing_original: any, $wp012_routing_prior: any, $wp012_routing_ack: any, $execution: any, $attempt: any, $outbox: any, $extra_events: any, $expected_claim: any, $has_expected_claim: any, $expected_revision: any) {
    IF $write OR $row.source_component != 'model_lane' OR $row.aggregate_type != 'role_evidence'
        OR $row.event_type != 'MODEL_LANE_AUTHORITY_RECORDED' OR $row.event_version != 'kernel_event_v1'
        OR $row.event_id != record::id($row.id) OR $row.idempotency_key != $row.event_id
        OR $row.actor_kind != 'principal' OR $row.actor_id != $row.actor_principal_id
        OR $row.authority_session_id != $auth.id OR $row.wsids != [$row.workspace_id]
        OR $row.payload.record_kind != 'role_evidence' OR $row.payload.run_id != $row.kernel_task_run_id
        OR $row.payload.event_stream_version != 1 OR crypto::sha256($row.payload.event_payload_json) != $row.payload_hash { RETURN false; };
    LET $record = encoding::json::decode($row.payload.event_payload_json);
    LET $body = $record.body;
    LET $candidate = object::extend($row, { record_kind: 'role_evidence', run_id: $row.kernel_task_run_id,
        record_json: encoding::json::encode($record) });
    IF !fn::wp012_routing_role_source_access($candidate, $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id, $wp012_fences, $wp012_routing_original, $wp012_routing_prior, $wp012_routing_ack, $execution, $attempt, $outbox, $extra_events, $expected_claim, $has_expected_claim, $expected_revision) { RETURN false; };
    IF $row.aggregate_id != $body.action.action_id
        OR $record.event.event_id != $row.event_id OR $record.event.event_seq != $row.event_sequence
        OR $record.event.transaction_seq != $row.event_sequence OR $record.event.stream_id != $row.session_run_id
        OR $row.session_run_id != 'role-authority:' + $body.run.run_id { RETURN false; };
    LET $ack = $wp012_routing_ack;
    IF type::is_object($ack) AND $row.event_id = $ack.acknowledgement_event_id {
        LET $create = $wp012_routing_original.source_create;
        RETURN $row.payload.issuance_operation_id = $ack.operation_id
            AND $ack.operation_id = $wp012_routing_original.operation_id
            AND type::is_object($create) AND fn::wp012_routing_authority_snapshot($create, $candidate, 'create', 'fs.write')
            AND $row.authority_resource_id = $create.resource_id AND $row.authority_grant_id = $create.grant_id
            AND $row.authority_action = 'create' AND $row.authority_capability_id = 'fs.write';
    };
    RETURN true;
};
DEFINE FUNCTION OVERWRITE fn::wp012_routing_response_message($message: object, $stage: object, $execution: object) {
    RETURN $message.run_id = $execution.run_id AND $message.trace_id = $execution.trace_id
        AND $message.coordinator_session_id = $execution.coordinator_session_id
        AND $message.work_packet_id = $execution.work_packet_id AND $message.micro_task_id = $execution.micro_task_id
        AND $message.task_board_id = $execution.task_board_id AND $message.owner_session = $execution.owner_session
        AND $message.from_lane_id = $stage.lane_id AND $message.from_lane_id = $stage.expected_lane_id
        AND $message.routing.ack_for = $stage.authority_request_message_ref
        AND type::is_string($stage.authority_request_message_ref) AND string::trim($stage.authority_request_message_ref) != ''
        AND $message.diagnostic_payload.execution_id = $execution.execution_id
        AND $message.diagnostic_payload.stage_id = $stage.stage_id
        AND (($stage.dispatch_target = 'operator' AND $message.authority = 'operator_decision'
                AND $message.operator_decision_ref = $stage.authority_ref)
            OR ($stage.dispatch_target = 'validator' AND $message.authority = 'validator_verdict'
                AND $message.validator_verdict_ref = $stage.authority_ref));
};
DEFINE FUNCTION OVERWRITE fn::wp012_routing_ack_fence($row: object, $wp012_original_resource: any, $wp012_original_grant: any, $wp012_original_session: any, $wp012_original_workspace: any, $wp012_original_capability: any, $wp012_original_action: any, $wp012_original_purpose: any, $wp012_original_subject_kind: any, $wp012_original_subject_id: any, $wp012_fences: any, $wp012_routing_original: any, $wp012_routing_prior: any, $wp012_routing_ack: any, $execution: any, $attempt: any, $outbox: any, $extra_events: any, $expected_claim: any, $has_expected_claim: any, $expected_revision: any) {
    LET $ack = $wp012_routing_ack;
    LET $origin = $wp012_routing_original;
    IF !fn::wp012_routing_selected($row, $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id, $wp012_routing_original, $wp012_routing_prior) { RETURN false; };
    IF $wp012_original_purpose != 'routing_transition'
        OR !type::is_object($ack) OR $ack.operation_id != $origin.operation_id
        OR $ack.execution_id != $row.execution_id OR $origin.run_id != $row.run_id
        OR !type::is_object($origin.source_read) OR !type::is_object($origin.source_create) { RETURN false; };
    IF !fn::wp012_routing_authority_snapshot($origin.source_read, $row, 'read', 'fs.read') { RETURN false; };
    IF !fn::wp012_routing_authority_snapshot($origin.source_create, $row, 'create', 'fs.write') { RETURN false; };
    IF $expected_revision != $ack.observed_revision OR !$has_expected_claim
        OR $expected_claim.stage_id != $ack.stage_id OR $expected_claim.attempt != $ack.attempt
        OR $expected_claim.lease_owner != $ack.lease_owner OR $expected_claim.fencing_token != $ack.fencing_token
        OR $expected_claim.observed_at_unix_ms >= $ack.lease_expires_at_unix_ms
        OR $execution.execution_id != $row.execution_id OR $execution.run_id != $row.run_id
        OR $execution.revision != $ack.observed_revision + 1 OR $attempt.stage_id != $ack.stage_id
        OR $attempt.attempt != $ack.attempt OR $outbox.status != 'acked' { RETURN false; };
    LET $old_event = SELECT * FROM ONLY type::record('kernel_event_ledger', $ack.observed_execution_event_id);
    LET $attempt_event = SELECT * FROM ONLY type::record('kernel_event_ledger', $ack.observed_attempt_event_id);
    IF $old_event = NONE OR $attempt_event = NONE { RETURN false; };
    IF !fn::wp012_routing_receipt($old_event, false, $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id, $wp012_fences, $wp012_routing_original, $wp012_routing_prior, $wp012_routing_ack, $execution, $attempt, $outbox, $extra_events, $expected_claim, $has_expected_claim, $expected_revision) { RETURN false; };
    IF !fn::wp012_routing_receipt($attempt_event, false, $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id, $wp012_fences, $wp012_routing_original, $wp012_routing_prior, $wp012_routing_ack, $execution, $attempt, $outbox, $extra_events, $expected_claim, $has_expected_claim, $expected_revision) { RETURN false; };
    IF $old_event.aggregate_type != 'model_lane_routing_execution' OR $old_event.aggregate_id != $row.execution_id
        OR $attempt_event.aggregate_type != 'model_lane_routing_stage_attempt'
        OR $attempt_event.aggregate_id != $row.execution_id + ':' + $ack.stage_id + ':' + <string>$ack.attempt { RETURN false; };
    LET $old = $old_event.payload.record;
    LET $stage = $attempt_event.payload.record;
    IF $old.revision != $ack.observed_revision OR $old.run_id != $row.run_id
        OR $stage.stage_id != $ack.stage_id OR $stage.state != 'awaiting_authority' OR $stage.attempt != $ack.attempt
        OR $stage.lease_owner != $ack.lease_owner OR $stage.fencing_token != $ack.fencing_token
        OR $stage.lease_expires_at_unix_ms != $ack.lease_expires_at_unix_ms { RETURN false; };
    -- The caller names the receipt of the waiting stage. It counts only if the observed execution holds the same stage.
    LET $observed = array::filter(object::entries(fn::wp012_routing_execution_projection($old).stages), |$entry| { $entry[0] = $ack.stage_id });
    IF array::len($observed) != 1
        OR $observed[0][1] != object::extend($stage, { event_ledger_event_id: '', event_ledger_seq: 0 }) { RETURN false; };
    -- The stored target of the stage chooses who decides. An operator acknowledgement writes one end, a success. For a
    -- validator the stored report chooses the end, further below.
    IF $stage.dispatch_target NOT IN ['operator', 'validator'] OR $execution.record_json.cancel_reason != $old.cancel_reason
        OR ($stage.dispatch_target = 'operator' AND ($execution.record_json.status != 'succeeded'
            OR $execution.record_json.failure_reason != $old.failure_reason)) { RETURN false; };
    LET $mutable = ['status', 'failure_reason', 'cancel_reason', 'revision', 'stages', 'event_ledger_event_id', 'event_ledger_seq'];
    IF object::from_entries(array::filter(object::entries($old), |$entry| { $entry[0] NOT IN $mutable }))
        != object::from_entries(array::filter(object::entries($execution.record_json), |$entry| { $entry[0] NOT IN $mutable }))
        OR object::from_entries(array::filter(object::entries(fn::wp012_routing_execution_projection($old).stages), |$entry| { $entry[0] != $ack.stage_id }))
        != object::from_entries(array::filter(object::entries($execution.record_json.stages), |$entry| { $entry[0] != $ack.stage_id })) { RETURN false; };
    LET $row_execution_id = $row.execution_id;
    LET $current = SELECT record_json FROM model_lane_routing_execution
        WHERE execution_id = $row_execution_id AND run_id = $row.run_id
        AND owner_account_id = $row.owner_account_id AND actor_principal_id = $row.actor_principal_id
        AND authenticated_session_id = $row.authenticated_session_id AND access_space_id = $row.access_space_id
        AND workspace_id = $row.workspace_id LIMIT 2;
    IF array::len($current) != 1 OR !($current[0].record_json = fn::wp012_routing_execution_projection($old)
        OR $current[0].record_json = $execution.record_json) { RETURN false; };
    LET $ack_message_id = $ack.message_id;
    LET $messages = SELECT record_json FROM model_lane_authority WHERE record_kind = 'message'
        AND aggregate_id = $ack_message_id AND run_id = $row.run_id
        AND owner_account_id = $row.owner_account_id AND actor_principal_id = $row.actor_principal_id
        AND authenticated_session_id = $row.authenticated_session_id AND access_space_id = $row.access_space_id
        AND workspace_id = $row.workspace_id LIMIT 2;
    IF array::len($messages) != 1 { RETURN false; };
    LET $message = encoding::json::decode($messages[0].record_json).inner;
    IF !fn::wp012_routing_response_message($message, $stage, $old) { RETURN false; };
    LET $row_run_id = $row.run_id;
    LET $artifacts = SELECT record_json FROM model_lane_authority WHERE record_kind = 'context_artifact'
        AND run_id = $row_run_id AND encoding::json::decode(record_json).artifact_ref = $message.payload_ref
        AND owner_account_id = $row.owner_account_id AND actor_principal_id = $row.actor_principal_id
        AND authenticated_session_id = $row.authenticated_session_id AND access_space_id = $row.access_space_id
        AND workspace_id = $row.workspace_id LIMIT 2;
    IF array::len($artifacts) != 1 { RETURN false; };
    LET $artifact = encoding::json::decode($artifacts[0].record_json);
    LET $hash = crypto::sha256(encoding::json::encode($artifact.payload_json));
    IF $stage.dispatch_target = 'validator' {
        -- Two scopes. The login owns the execution, the decision, the messages, the answer and the protected record.
        -- The three receipts belong to its delegated runner, whose scope only the protected record names.
        LET $login = { owner_account_id: $row.owner_account_id, actor_principal_id: $row.actor_principal_id,
            authenticated_session_id: $row.authenticated_session_id, access_space_id: $row.access_space_id, workspace_id: $row.workspace_id };
        LET $protected_event_id = $ack.protected_event_id;
        LET $records = SELECT * FROM model_lane_authority WHERE record_kind = 'role_evidence_consumption'
            AND event_id = $protected_event_id LIMIT 2;
        IF array::len($records) != 1 OR !fn::wp012_model_lane_role_consumption_identity($records[0]) { RETURN false; };
        LET $protected = encoding::json::decode($records[0].record_json);
        LET $runner = $protected.exact_consumer_scope;
        LET $issuance = <string>$protected.consumer_operation_id;
        -- fn::wp012_model_lane_role_consumption_authority: the session of the runner is a live child of the login, both
        -- read grants are current, and the designation names this runner, run, subject and expected base.
        IF $protected.issuer_scope != $login OR $runner.actor_principal_id = $login.actor_principal_id
            OR !fn::wp012_model_lane_role_consumption_authority($protected)
            OR [$protected.run.run_id, $protected.run.trace_id, $protected.run.coordinator_session_id, $protected.run.owner_session,
                $protected.run.work_packet_id, $protected.run.micro_task_id, $protected.run.task_board_id, $protected.run.locus_binding_ref]
                != [$old.run_id, $old.trace_id, $old.coordinator_session_id, $old.owner_session,
                $old.work_packet_id, $old.micro_task_id, $old.task_board_id, $old.locus_ref] { RETURN false; };
        -- Every target of the protected record is the stored row, by event and hash.
        LET $target_ids = array::map($protected.targets, |$target| { type::record('model_lane_authority', $target.record_id) });
        LET $targets = SELECT * FROM $target_ids;
        LET $proven = array::filter($targets, |$target| {
            LET $entry = { record_kind: $target.record_kind, record_id: <string>record::id($target.id), event_id: $target.event_id,
                record_sha256: crypto::sha256($target.record_json), issuer_scope: { owner_account_id: $target.owner_account_id,
                    actor_principal_id: $target.actor_principal_id, authenticated_session_id: $target.authenticated_session_id,
                    access_space_id: $target.access_space_id, workspace_id: $target.workspace_id } };
            RETURN $entry IN $protected.targets AND $target.run_id = $old.run_id;
        });
        IF array::len($proven) != array::len($protected.targets) { RETURN false; };
        LET $own = array::filter($proven, |$target| { fn::wp012_promotion_scope_matches($target, $login) });
        -- The prior is the receipt that the selecting decision names, not only the one that the stage names.
        LET $priors = array::filter($proven, |$target| { $target.record_kind = 'role_evidence' AND $target.event_id = $ack.prior_event_id });
        LET $deciding_id = $old.selecting_decision_id;
        LET $decisions = SELECT record_json, event_id FROM model_lane_authority WHERE record_kind = 'promotion_decision'
            AND aggregate_id = $deciding_id AND run_id = $row.run_id
            AND owner_account_id = $row.owner_account_id AND actor_principal_id = $row.actor_principal_id
            AND authenticated_session_id = $row.authenticated_session_id AND access_space_id = $row.access_space_id
            AND workspace_id = $row.workspace_id LIMIT 2;
        LET $verdict_event_id = $ack.verdict_event_id;
        LET $verdicts = SELECT * FROM model_lane_authority WHERE record_kind = 'role_evidence' AND event_id = $verdict_event_id LIMIT 2;
        LET $closing_event_id = $ack.acknowledgement_event_id;
        LET $closings = SELECT * FROM model_lane_authority WHERE record_kind = 'role_evidence' AND event_id = $closing_event_id LIMIT 2;
        IF array::len($priors) != 1 OR array::len($decisions) != 1 OR array::len($verdicts) != 1 OR array::len($closings) != 1
            OR !fn::wp012_model_lane_role_record_identity($priors[0], $runner)
            OR !fn::wp012_model_lane_role_record_identity($verdicts[0], $runner)
            OR !fn::wp012_model_lane_role_record_identity($closings[0], $runner)
            OR $verdicts[0].event_ledger_event_id.payload.issuance_operation_id != $issuance
            OR $closings[0].event_ledger_event_id.payload.issuance_operation_id != $issuance { RETURN false; };
        LET $decision = encoding::json::decode($decisions[0].record_json);
        LET $prior_ref = 'eventledger://role-authority/' + $priors[0].event_id;
        IF $decision.outcome != 'approved' OR $decisions[0].event_id != $old.selecting_decision_event_id
            OR $decision.validator_authority_ref != $prior_ref OR $stage.authority_ref != $prior_ref { RETURN false; };
        LET $prior = encoding::json::decode($priors[0].record_json).body;
        LET $given = encoding::json::decode($verdicts[0].record_json).body;
        LET $closing = encoding::json::decode($closings[0].record_json).body;
        LET $purpose = { stage_acknowledgement: { execution_id: $old.execution_id, stage_id: $stage.stage_id, lane_id: $stage.expected_lane_id,
            authority_request_message_ref: $stage.authority_request_message_ref, prior_receipt_ref: $prior_ref,
            selecting_decision_id: $deciding_id } };
        LET $common = ['validator', $purpose, $protected.designation_ref, $protected.run, object::extend($protected.expected, { aggregate_version: 0 })];
        -- Two different receipts: the verdict judges the candidate with this review, the acknowledgement repeats
        -- subject and review of the prior.
        IF [$prior.role, $prior.purpose, $prior.designation, $prior.run, $prior.expected, $prior.subject]
                != ['validator', 'prior_selection', $protected.designation_ref, $protected.run, $protected.expected, $protected.subject]
            OR [$given.role, $given.purpose, $given.designation, $given.run, object::extend($given.expected, { aggregate_version: 0 })] != $common
            OR [$closing.role, $closing.purpose, $closing.designation, $closing.run, object::extend($closing.expected, { aggregate_version: 0 })] != $common
            OR [$given.action.action_id, $given.action.idempotency_key]
                != ['validator-stage-verdict:' + $issuance, 'validator-stage-verdict:' + $issuance]
            OR [$closing.action.action_id, $closing.action.idempotency_key]
                != ['validator-stage-acknowledgement:' + $issuance, 'validator-stage-acknowledgement:' + $issuance]
            OR $closing.subject != $prior.subject OR $closing.validator_execution != $prior.validator_execution { RETURN false; };
        LET $performed = $given.validator_execution;
        LET $requests = array::filter($own, |$target| { $target.record_kind = 'message' AND $target.aggregate_id = $stage.authority_request_message_ref });
        LET $reviews = array::filter($own, |$target| { $target.record_kind = 'message' AND $target.aggregate_id = $performed.request_message_ref });
        LET $answers = array::filter($own, |$target| { $target.record_kind = 'context_artifact' AND $target.event_id = $performed.execution_event.event_id });
        LET $candidates = array::filter($own, |$target| { $target.record_kind = 'context_artifact'
            AND encoding::json::decode($target.record_json).artifact_ref = $given.subject.artifact_ref });
        IF [array::len($requests), array::len($reviews), array::len($answers), array::len($candidates)] != [1, 1, 1, 1]
            OR $performed.request_message_ref IN [$stage.authority_request_message_ref, $prior.validator_execution.request_message_ref]
            OR $performed.runner_principal != $runner.actor_principal_id
            OR $performed.runner_lane_id != $prior.validator_execution.runner_lane_id
            OR $performed.invocation_ref = $prior.validator_execution.invocation_ref { RETURN false; };
        LET $request = encoding::json::decode($requests[0].record_json).inner;
        LET $candidate = encoding::json::decode($candidates[0].record_json);
        IF $given.subject != { artifact_ref: $request.payload_ref, manifest_ref: $candidate.artifact_manifest_ref,
                version: <string>$candidates[0].event_stream_version, sha256: $request.payload_sha256 }
            OR $candidate.artifact_sha256 != $request.payload_sha256
            OR $performed.verdict_artifact != { artifact_ref: $artifact.artifact_ref, manifest_ref: $artifact.artifact_manifest_ref,
                version: <string>$answers[0].event_stream_version, sha256: $hash }
            OR $performed.execution_event != { event_id: $answers[0].event_id, stream_id: $artifact.event_ledger_stream_id,
                event_seq: $answers[0].event_seq, transaction_seq: $answers[0].transaction_seq }
            OR encoding::json::decode($answers[0].record_json) != $artifact OR $artifact.artifact_kind != 'validator_review_output'
            OR $artifact.artifact_sha256 != $hash OR $artifact.content_hash != $hash OR $message.payload_sha256 != $hash
            OR !type::is_string($artifact.payload_json) { RETURN false; };
        -- The report that the runner signed chooses the end. Its task and its other fields are checked by the product.
        LET $report = encoding::json::decode($artifact.payload_json);
        LET $accepts = $report.recommendation = 'recommend_accept';
        IF $report.schema_id != 'hsk.validator_routing_proposal_review_report@1'
            OR $report.recommendation NOT IN ['recommend_accept', 'recommend_changes']
            OR [$report.subject_ref, $report.subject_sha256, $report.artifact_version]
                != [$given.subject.artifact_ref, $given.subject.sha256, $given.subject.version]
            OR $execution.record_json.status != (IF $accepts { 'succeeded' } ELSE { 'failed' })
            OR ($accepts AND $execution.record_json.failure_reason != $old.failure_reason)
            OR (!$accepts AND (!type::is_string($execution.record_json.failure_reason) OR string::trim($execution.record_json.failure_reason) = ''
                OR !type::is_string($attempt.record_json.detail) OR string::trim($attempt.record_json.detail) = '')) { RETURN false; };
        LET $ends = array::filter(object::entries($execution.record_json.stages), |$entry| { $entry[0] = $ack.stage_id });
        RETURN array::len($ends) = 1 AND $ends[0][1] = $attempt.record_json
            AND $attempt.record_json = object::extend($stage, { state: IF $accepts { 'succeeded' } ELSE { 'failed' }, output_ref: $message.payload_ref,
                output_message_ref: $message.message_id, output_sha256: $hash,
                output_payload: { schema_id: 'hsk.model_lane_routing_output_pointer@1', artifact_ref: $message.payload_ref,
                    message_ref: $message.message_id, artifact_sha256: $hash,
                    typed_output: { schema_id: 'hsk.model_lane_routing_authority_response_metadata@1', verdict: $report.recommendation } },
                lease_owner: NULL, fencing_token: NULL, lease_expires_at_unix_ms: NULL,
                detail: IF $accepts { NULL } ELSE { $attempt.record_json.detail },
                event_ledger_event_id: '', event_ledger_seq: 0, updated_at_unix_ms: $attempt.record_json.updated_at_unix_ms });
    };
    LET $ack_event = SELECT * FROM ONLY type::record('kernel_event_ledger', $ack.acknowledgement_event_id);
    LET $prior_event = SELECT * FROM ONLY type::record('kernel_event_ledger', $ack.prior_event_id);
    IF $ack_event = NONE OR $prior_event = NONE { RETURN false; };
    IF !fn::wp012_routing_role_receipt($prior_event, false, $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id, $wp012_fences, $wp012_routing_original, $wp012_routing_prior, $wp012_routing_ack, $execution, $attempt, $outbox, $extra_events, $expected_claim, $has_expected_claim, $expected_revision) { RETURN false; };
    IF !fn::wp012_routing_role_receipt($ack_event, false, $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id, $wp012_fences, $wp012_routing_original, $wp012_routing_prior, $wp012_routing_ack, $execution, $attempt, $outbox, $extra_events, $expected_claim, $has_expected_claim, $expected_revision) { RETURN false; };
    IF $artifact.artifact_sha256 != $hash OR $artifact.content_hash != $hash OR $message.payload_sha256 != $hash { RETURN false; };
    LET $body = encoding::json::decode($ack_event.payload.event_payload_json).body;
    IF $body.role != $stage.dispatch_target
        OR encoding::json::decode($prior_event.payload.event_payload_json).body.role != $stage.dispatch_target { RETURN false; };
    IF $body.subject.artifact_ref != $artifact.artifact_ref OR $body.subject.manifest_ref != $artifact.artifact_manifest_ref
        OR $body.subject.sha256 != $hash OR $body.subject.version != $artifact.payload_json.artifact_version
        { RETURN false; };
    LET $next_stages = array::filter(object::entries($execution.record_json.stages), |$entry| { $entry[0] = $ack.stage_id });
    IF array::len($next_stages) != 1 OR $next_stages[0][1] != $attempt.record_json { RETURN false; };
    LET $next = $next_stages[0][1];
    LET $verdict = IF $artifact.payload_json.diagnostic_payload.verdict != NONE { $artifact.payload_json.diagnostic_payload.verdict }
        ELSE IF $artifact.payload_json.verdict != NONE { $artifact.payload_json.verdict } ELSE { NULL };
    RETURN $next = object::extend($stage, { state: 'succeeded', output_ref: $message.payload_ref,
        output_message_ref: $message.message_id, output_sha256: $hash,
        output_payload: { schema_id: 'hsk.model_lane_routing_output_pointer@1', artifact_ref: $message.payload_ref,
            message_ref: $message.message_id, artifact_sha256: $hash,
            typed_output: { schema_id: 'hsk.model_lane_routing_authority_response_metadata@1', verdict: $verdict } },
        lease_owner: NULL, fencing_token: NULL, lease_expires_at_unix_ms: NULL, detail: NULL,
        event_ledger_event_id: '', event_ledger_seq: 0, updated_at_unix_ms: $next.updated_at_unix_ms });
};
DEFINE FUNCTION OVERWRITE fn::wp012_run_attachment_merge($before: object, $input: object, $lane: object, $after: object) {
    LET $stable = ['run_id', 'trace_id', 'run_span_id', 'coordinator_session_id', 'routing_policy', 'context_bundle_id',
        'event_ledger_stream_id', 'artifact_namespace', 'work_packet_id', 'micro_task_id', 'task_board_id', 'owner_session',
        'memory_pack_ref', 'memory_pack_hash', 'determinism_mode', 'budget_summary_ref'];
    IF $lane.run_id != $before.run_id OR !type::is_string($lane.lane_id) OR string::trim($lane.lane_id) = ''
        OR $before.lane_ids CONTAINS $lane.lane_id
        OR object::from_entries(array::filter(object::entries($before), |$entry| { $entry[0] IN $stable }))
            != object::from_entries(array::filter(object::entries($input), |$entry| { $entry[0] IN $stable })) { RETURN false; };
    IF (($before.projection_plan_ref != NONE AND $before.projection_plan_ref != NULL)
            AND ($input.projection_plan_ref != NONE AND $input.projection_plan_ref != NULL)
            AND $before.projection_plan_ref != $input.projection_plan_ref)
        OR (($before.consent_receipt_ref != NONE AND $before.consent_receipt_ref != NULL)
            AND ($input.consent_receipt_ref != NONE AND $input.consent_receipt_ref != NULL)
            AND $before.consent_receipt_ref != $input.consent_receipt_ref) { RETURN false; };
    LET $models = array::concat(array::concat($before.candidate_model_ids, $input.candidate_model_ids), array::concat(
        IF $input.selected_model_id = NONE OR $input.selected_model_id = NULL { [] } ELSE { [$input.selected_model_id] },
        IF $lane.model_id = NONE OR $lane.model_id = NULL { [] } ELSE { [$lane.model_id] }));
    RETURN $after = object::extend($before, {
        lane_ids: array::sort(array::distinct(array::concat(array::concat($before.lane_ids, $input.lane_ids), [$lane.lane_id]))),
        candidate_model_ids: array::sort(array::distinct($models)),
        projection_plan_ref: IF $before.projection_plan_ref != NONE AND $before.projection_plan_ref != NULL { $before.projection_plan_ref }
            ELSE IF $input.projection_plan_ref != NONE { $input.projection_plan_ref } ELSE { NULL },
        consent_receipt_ref: IF $before.consent_receipt_ref != NONE AND $before.consent_receipt_ref != NULL { $before.consent_receipt_ref }
            ELSE IF $input.consent_receipt_ref != NONE { $input.consent_receipt_ref } ELSE { NULL }
    });
};
DEFINE FUNCTION OVERWRITE fn::wp012_run_attachment_authority($row: object, $write: bool, $wp012_original_resource: any, $wp012_original_grant: any, $wp012_original_session: any, $wp012_original_workspace: any, $wp012_original_capability: any, $wp012_original_action: any, $wp012_original_purpose: any, $wp012_original_subject_kind: any, $wp012_original_subject_id: any, $wp012_fences: any, $wp012_routing_original: any, $wp012_routing_prior: any, $run_attachment: any) {
    LET $origin = $wp012_routing_original;
    IF $wp012_original_purpose != 'run_attachment' OR $wp012_original_action != 'create'
        OR $wp012_original_capability != 'fs.write' OR !fn::wp012_routing_original($row, $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id, $wp012_routing_original, $wp012_routing_prior)
        OR $origin.run_id != $row.run_id OR $row.record_kind NOT IN ['run', 'lane'] { RETURN false; };
    IF !$write { RETURN true; };
    LET $selection = $run_attachment;
    RETURN $row.record_kind = 'run' AND type::is_object($selection)
        AND $selection.run_id = $row.run_id AND $selection.run_id = $origin.run_id
        AND type::is_object($origin.source_update)
        AND fn::wp012_routing_authority_snapshot($origin.source_update, $row, 'update', 'fs.write')
        AND fn::wp012_context_coordination_fence($row, 'run', $row.run_id, $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id, $wp012_fences);
};
DEFINE FUNCTION OVERWRITE fn::wp012_run_attachment_receipt($row: object, $write: bool, $wp012_original_resource: any, $wp012_original_grant: any, $wp012_original_session: any, $wp012_original_workspace: any, $wp012_original_capability: any, $wp012_original_action: any, $wp012_original_purpose: any, $wp012_original_subject_kind: any, $wp012_original_subject_id: any, $wp012_fences: any, $wp012_routing_original: any, $wp012_routing_prior: any, $wp012_routing_ack: any, $wp012_promotion_original: any, $navigation_selection: any, $run_attachment: any, $execution: any, $attempt: any, $outbox: any, $extra_events: any, $expected_claim: any, $has_expected_claim: any, $expected_revision: any, $run_id: any, $wp012_run_attachment_identity_only: any) {
    IF $row.source_component != 'model_lane' OR $row.aggregate_type != 'run'
        OR $row.event_type NOT IN ['MODEL_LANE_AUTHORITY_RECORDED', 'MODEL_LANE_AUTHORITY_REPLACED']
        OR $row.event_id != record::id($row.id) OR $row.event_version != 'kernel_event_v1'
        OR $row.idempotency_key != $row.event_id OR $row.actor_kind != 'principal'
        OR $row.actor_id != $row.actor_principal_id OR $row.authority_session_id != $auth.id
        OR $row.wsids != [$row.workspace_id] OR $row.payload.record_kind != 'run'
        OR $row.payload.run_id != $row.kernel_task_run_id
        OR crypto::sha256($row.payload.event_payload_json) != $row.payload_hash { RETURN false; };
    LET $payload = encoding::json::decode($row.payload.event_payload_json);
    LET $candidate = object::extend($row, { record_kind: 'run', run_id: $row.kernel_task_run_id,
        record_json: encoding::json::encode($payload.record) });
    IF $payload.dexterity_kernel != 'Dexterity' OR $payload.owner_account_id != $row.owner_account_id
        OR $payload.actor_principal_id != $row.actor_principal_id OR $payload.authenticated_session_id != $row.authenticated_session_id
        OR $payload.access_space_id != $row.access_space_id OR $payload.workspace_id != $row.workspace_id
        OR $payload.record.run_id != $row.kernel_task_run_id OR $payload.record.event_ledger_stream_id != $row.session_run_id
        OR !(IF !$write AND $wp012_original_purpose = 'navigation_read' AND $wp012_run_attachment_identity_only = true {
            -- The row and its ledger read have passed the selector. It would call this function again for the same run.
            fn::wp012_model_lane_original_operation($candidate, $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id)
        } ELSE { fn::wp012_model_lane_source_access($candidate, false, $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id, $wp012_fences, $wp012_routing_original, $wp012_routing_prior, $wp012_routing_ack, $wp012_promotion_original, $navigation_selection, $run_attachment, $execution, $attempt, $outbox, $extra_events, $expected_claim, $has_expected_claim, $expected_revision, $run_id) }) { RETURN false; };
    IF $row.event_type = 'MODEL_LANE_AUTHORITY_RECORDED' {
        RETURN !$write AND $row.payload.event_stream_version = 1
            AND $payload.schema_id IN ['hsk.model_lane_run@1', 'hsk.model_lane_run_extension@1'];
    };
    IF $payload.schema_id != 'hsk.model_lane_run_extension@1' OR $row.payload.event_stream_version <= 1
        OR $row.authority_action != 'update' OR $row.authority_capability_id != 'fs.write'
        OR $payload.predecessor_event_stream_version != $row.payload.event_stream_version - 1
        OR !type::is_string($row.causation_id) OR string::trim($row.causation_id) = '' OR $row.causation_id = $row.event_id
        OR !type::is_object($payload.run_attachment_run) OR !type::is_object($payload.run_attachment_lane)
        OR $payload.run_attachment_run.run_id != $row.kernel_task_run_id
        OR $payload.run_attachment_lane.run_id != $row.kernel_task_run_id { RETURN false; };
    IF !$write { RETURN true; };
    LET $selection = $run_attachment;
    LET $update = $wp012_routing_original.source_update;
    IF !fn::wp012_run_attachment_authority($candidate, true, $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id, $wp012_fences, $wp012_routing_original, $wp012_routing_prior, $run_attachment)
        OR $row.authority_action != 'update' OR $row.authority_capability_id != 'fs.write'
        OR $row.authority_resource_id != $update.resource_id OR $row.authority_grant_id != $update.grant_id
        OR $payload.record != encoding::json::decode($selection.next_record_json)
        OR $payload.run_attachment_run != encoding::json::decode($selection.input_run_record_json)
        OR $payload.run_attachment_lane != encoding::json::decode($selection.lane_record_json)
        OR $payload.run_attachment_lane.lane_id != $selection.lane_id { RETURN false; };
    LET $row_kernel_task_run_id = $row.kernel_task_run_id;
    LET $current = SELECT * FROM model_lane_authority WHERE record_kind = 'run' AND aggregate_id = $row_kernel_task_run_id
        AND run_id = $row.kernel_task_run_id AND owner_account_id = $row.owner_account_id AND actor_principal_id = $row.actor_principal_id
        AND authenticated_session_id = $row.authenticated_session_id AND access_space_id = $row.access_space_id
        AND workspace_id = $row.workspace_id LIMIT 2;
    RETURN array::len($current) = 1 AND $current[0].record_json = $selection.expected_record_json
        AND $current[0].event_stream_version = $selection.expected_event_stream_version
        AND $current[0].event_stream_version = $payload.predecessor_event_stream_version
        AND $current[0].event_id = $row.causation_id
        AND fn::wp012_run_attachment_merge(encoding::json::decode($current[0].record_json),
            $payload.run_attachment_run, $payload.run_attachment_lane, $payload.record);
};
DEFINE FUNCTION OVERWRITE fn::wp012_run_attachment_identity($row: object, $wp012_original_resource: any, $wp012_original_grant: any, $wp012_original_session: any, $wp012_original_workspace: any, $wp012_original_capability: any, $wp012_original_action: any, $wp012_original_purpose: any, $wp012_original_subject_kind: any, $wp012_original_subject_id: any, $wp012_fences: any, $wp012_routing_original: any, $wp012_routing_prior: any, $wp012_routing_ack: any, $wp012_promotion_original: any, $navigation_selection: any, $run_attachment: any, $execution: any, $attempt: any, $outbox: any, $extra_events: any, $expected_claim: any, $has_expected_claim: any, $expected_revision: any, $run_id: any) {
    LET $event = SELECT * FROM ONLY $row.event_ledger_event_id;
    IF $row.record_kind != 'run' OR $event = NONE OR $event.event_type != 'MODEL_LANE_AUTHORITY_REPLACED' { RETURN false; };
    IF !fn::wp012_run_attachment_receipt($event, false, $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id, $wp012_fences, $wp012_routing_original, $wp012_routing_prior, $wp012_routing_ack, $wp012_promotion_original, $navigation_selection, $run_attachment, $execution, $attempt, $outbox, $extra_events, $expected_claim, $has_expected_claim, $expected_revision, $run_id, true) { RETURN false; };
    IF $row.event_id != $event.event_id
        OR $row.event_seq != $event.event_sequence OR $row.transaction_seq != $row.event_seq
        OR $row.event_stream_version != $event.payload.event_stream_version
        OR $row.aggregate_id != $row.run_id OR $event.aggregate_id != $row.aggregate_id
        OR $event.owner_account_id != $row.owner_account_id OR $event.actor_principal_id != $row.actor_principal_id
        OR $event.authenticated_session_id != $row.authenticated_session_id
        OR $event.access_space_id != $row.access_space_id OR $event.workspace_id != $row.workspace_id
        OR record::id($row.id) != crypto::sha256(array::join(['handshake.model-lane.authority.v1', 'run', $row.aggregate_id,
            $row.owner_account_id, $row.actor_principal_id, $row.authenticated_session_id, $row.access_space_id, $row.workspace_id], '\u0000')) { RETURN false; };
    LET $payload = encoding::json::decode($event.payload.event_payload_json);
    LET $previous = SELECT * FROM ONLY type::record('kernel_event_ledger', $event.causation_id);
    IF $previous = NONE { RETURN false; };
    IF !fn::wp012_run_attachment_receipt($previous, false, $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id, $wp012_fences, $wp012_routing_original, $wp012_routing_prior, $wp012_routing_ack, $wp012_promotion_original, $navigation_selection, $run_attachment, $execution, $attempt, $outbox, $extra_events, $expected_claim, $has_expected_claim, $expected_revision, $run_id, true) { RETURN false; };
    IF $previous.event_id != $event.causation_id OR $previous.aggregate_id != $row.aggregate_id
        OR $previous.kernel_task_run_id != $row.run_id OR $previous.session_run_id != $event.session_run_id
        OR $previous.owner_account_id != $row.owner_account_id OR $previous.actor_principal_id != $row.actor_principal_id
        OR $previous.authenticated_session_id != $row.authenticated_session_id
        OR $previous.access_space_id != $row.access_space_id OR $previous.workspace_id != $row.workspace_id
        OR $previous.payload.event_stream_version != $payload.predecessor_event_stream_version { RETURN false; };
    LET $before = encoding::json::decode($previous.payload.event_payload_json).record;
    LET $after = encoding::json::decode($row.record_json);
    RETURN $payload.record = $after AND $row.idempotency_key = $before.idempotency_key
        AND fn::wp012_run_attachment_merge($before, $payload.run_attachment_run, $payload.run_attachment_lane, $after);
};
DEFINE EVENT OVERWRITE wp012_run_summary_follow ON TABLE model_lane_authority
    WHEN ($after.record_kind ?? $before.record_kind) IN ['run', 'lane', 'recovery_checkpoint'] THEN {
        IF $event = 'DELETE' {
            DELETE type::record('model_lane_run_summary', record::id($before.id));
        } ELSE {
            LET $made = fn::wp012_run_summary($after, $event = 'UPDATE');
            UPSERT type::record('model_lane_run_summary', record::id($after.id)) CONTENT {
                record_kind: $after.record_kind, aggregate_id: $after.aggregate_id,
                owner_account_id: $after.owner_account_id, actor_principal_id: $after.actor_principal_id,
                access_space_id: $after.access_space_id, workspace_id: $after.workspace_id,
                earlier_session_id: $after.authenticated_session_id, process_uuid: $made.process_uuid,
                run_key: crypto::sha256(array::join([$after.owner_account_id, $after.actor_principal_id, $after.authenticated_session_id,
                    $after.access_space_id, $after.workspace_id, $after.run_id], '\u001F')),
                state: $made.state, event_seq: $after.event_seq, created_at: $after.created_at, shown: $made.shown
            };
        };
    };

DEFINE EVENT OVERWRITE wp012_run_attachment_update ON TABLE model_lane_authority
    WHEN $event = 'UPDATE' AND ($before.record_kind IN ['run', 'lane'] OR $after.record_kind IN ['run', 'lane']
        OR ($auth != NONE AND $wp012_original_purpose = 'lane_cleanup')) THEN {
        LET $mutable = ['record_json', 'search_terms', 'event_id', 'event_ledger_event_id', 'event_seq', 'event_stream_version', 'transaction_seq', 'navigation_source_input'];
        IF $auth != NONE AND $wp012_original_purpose = 'lane_cleanup' {
            -- The clean-up ends a lane of an earlier login, or moves its receipt one step. The event that it wrote is checked by the rule
            -- of the ledger; here nothing but that event may enter the row.
            LET $operation = { purpose: $wp012_original_purpose, action: $wp012_original_action, capability: $wp012_original_capability, subject_kind: $wp012_original_subject_kind, subject_id: $wp012_original_subject_id, workspace_id: $wp012_original_workspace, session_id: $wp012_original_session, resource_id: $wp012_original_resource, grant_id: $wp012_original_grant };
            LET $written = (SELECT * FROM ONLY $after.event_ledger_event_id);
            IF $before.record_kind NOT IN ['lane', 'session_cleanup_receipt'] OR !fn::wp012_cleanup_access($before, $operation)
                OR $before.event_stream_version != $expected_event_stream_version
                OR $after.event_stream_version != $before.event_stream_version + 1
                OR $after.event_id != $event_id OR $after.record_json != $record_json
                OR $after.navigation_source_input != fn::wp012_model_lane_navigation_source_input($after, false)
                OR $written = NONE OR $written.event_id != $event_id OR $written.causation_id != $before.event_id
                OR $written.aggregate_type != $before.record_kind OR $written.aggregate_id != $before.aggregate_id
                OR $after.event_seq != $written.event_sequence OR $after.transaction_seq != $written.event_sequence
                OR object::from_entries(array::filter(object::entries($before), |$entry| { $entry[0] NOT IN $mutable }))
                    != object::from_entries(array::filter(object::entries($after), |$entry| { $entry[0] NOT IN $mutable }))
                OR ($before.record_kind = 'lane' AND ($after.search_terms != $before.search_terms
                    OR fn::wp012_cleanup_proof($before) = NONE OR fn::wp012_model_lane_cleanup_end($written) = NONE
                    OR encoding::json::decode($written.payload.event_payload_json).record != encoding::json::decode($after.record_json)))
                OR ($before.record_kind != 'lane' AND $written.payload.event_payload_json != $after.record_json) {
                THROW 'HSK-403-LANE-TRANSITION';
            };
        } ELSE IF $before.record_kind = 'lane' OR $after.record_kind = 'lane' {
            LET $operation = { purpose: $wp012_original_purpose, action: $wp012_original_action, capability: $wp012_original_capability, subject_kind: $wp012_original_subject_kind, subject_id: $wp012_original_subject_id, workspace_id: $wp012_original_workspace, session_id: $wp012_original_session, resource_id: $wp012_original_resource, grant_id: $wp012_original_grant };
            IF $operation.purpose != 'lane_create' OR $operation.action != 'create' OR $operation.capability != 'fs.write'
                OR $before.event_stream_version != $expected_event_stream_version
                OR $after.event_stream_version != $before.event_stream_version + 1
                OR $after.event_id != $event_id OR $after.record_json != $record_json
                OR $after.navigation_source_input != fn::wp012_model_lane_navigation_source_input($after, false)
                OR $after.event_ledger_event_id.causation_id != $before.event_id
                OR $after.event_ledger_event_id.payload.event_payload_json != $event_payload_json
                OR $after.search_terms != (IF encoding::json::decode($event_payload_json).schema_id = 'hsk.model_lane@1' {
                    LET $launched = encoding::json::decode($record_json);
                    ['lane_id=' + $launched.lane_id, 'run_id=' + $launched.run_id, 'trace_id=' + $launched.trace_id,
                        'session_id=' + $launched.session_id, 'model_session_id=' + $launched.model_session_id]
                } ELSE { $before.search_terms })
                OR object::from_entries(array::filter(object::entries($before), |$entry| { $entry[0] NOT IN $mutable }))
                    != object::from_entries(array::filter(object::entries($after), |$entry| { $entry[0] NOT IN $mutable }))
                OR !fn::wp012_model_lane_lane_create_projection($before, false, $operation)
                OR !fn::wp012_model_lane_lane_create_projection($after, false, $operation) {
                THROW 'HSK-403-LANE-TRANSITION';
            };
        } ELSE IF object::from_entries(array::filter(object::entries($before), |$entry| { $entry[0] != 'navigation_source_input' }))
                = object::from_entries(array::filter(object::entries($after), |$entry| { $entry[0] != 'navigation_source_input' }))
            AND $after.navigation_source_input = fn::wp012_model_lane_navigation_source_input($after, false) {
            -- Every other field is the same and the input is the one derived from them, as when an upgrade derives
            -- the input of a retained run again.
            NONE
        } ELSE IF !fn::wp012_run_attachment_authority($before, true, $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id, $wp012_fences, $wp012_routing_original, $wp012_routing_prior, $run_attachment)
            OR $before.record_json != $run_attachment.expected_record_json
            OR $before.event_stream_version != $run_attachment.expected_event_stream_version
            OR $after.record_json != $run_attachment.next_record_json OR $after.search_terms != $search_terms
            OR $after.navigation_source_input != fn::wp012_model_lane_navigation_source_input($after, false)
            OR $after.event_stream_version != $before.event_stream_version + 1
            OR object::from_entries(array::filter(object::entries($before), |$entry| { $entry[0] NOT IN $mutable }))
                != object::from_entries(array::filter(object::entries($after), |$entry| { $entry[0] NOT IN $mutable }))
            OR !fn::wp012_run_attachment_identity($after, $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id, $wp012_fences, $wp012_routing_original, $wp012_routing_prior, $wp012_routing_ack, $wp012_promotion_original, $navigation_selection, $run_attachment, $execution, $attempt, $outbox, $extra_events, $expected_claim, $has_expected_claim, $expected_revision, $run_id) {
            THROW 'HSK-403-RUN-ATTACHMENT';
        };
    };
DEFINE FUNCTION OVERWRITE fn::wp012_routing_artifact_message($message: object, $input_ref: option<string>, $stages: array<object>, $execution: object) {
    RETURN $input_ref = 'model-lane-message://' + $message.message_id
        OR (type::is_string($execution.execution_id) AND array::len(array::filter($stages, |$stage| {
            fn::wp012_routing_response_message($message, $stage, $execution)
        })) > 0);
};
DEFINE FUNCTION OVERWRITE fn::wp012_routing_extra_receipt($row: object, $write: bool, $wp012_original_resource: any, $wp012_original_grant: any, $wp012_original_session: any, $wp012_original_workspace: any, $wp012_original_capability: any, $wp012_original_action: any, $wp012_original_purpose: any, $wp012_original_subject_kind: any, $wp012_original_subject_id: any, $wp012_fences: any, $wp012_routing_original: any, $wp012_routing_prior: any, $wp012_routing_ack: any, $execution: any, $attempt: any, $outbox: any, $extra_events: any, $expected_claim: any, $has_expected_claim: any, $expected_revision: any) {
    LET $scope = object::extend($row, { run_id: $row.kernel_task_run_id, execution_id: $row.session_run_id });
    -- For a write fn::wp012_routing_write_fence below checks the selection.
    IF !$write AND !fn::wp012_routing_selected($scope, $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id, $wp012_routing_original, $wp012_routing_prior) { RETURN false; };
    IF $row.source_component != 'model_lane_routing_executor'
        OR $row.aggregate_type IN ['model_lane_routing_execution', 'model_lane_routing_stage_attempt', 'model_lane_routing_outbox']
        OR !type::is_string($row.aggregate_type) OR string::trim($row.aggregate_type) = ''
        OR !type::is_string($row.aggregate_id) OR string::trim($row.aggregate_id) = ''
        OR $row.event_id != record::id($row.id) OR $row.event_version != 'kernel_event_v1'
        OR !string::starts_with($row.event_id, 'routing-event-') OR !string::starts_with($row.idempotency_key, 'routing-idempotency-')
        OR $row.actor_kind != 'model_adapter' OR $row.actor_id != 'DexterityRoutingExecutor'
        OR $row.event_type NOT IN ['MODEL_ADAPTER_INVOKED', 'MODEL_RESPONSE_RECORDED', 'SESSION_FAILED']
        OR $row.authority_session_id != $auth.id OR $row.wsids != [$row.workspace_id]
        OR crypto::sha256(encoding::json::encode($row.payload)) != $row.payload_hash { RETURN false; };
    IF !$write { RETURN true; };
    IF !fn::wp012_routing_write_fence($scope, $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id, $wp012_fences, $wp012_routing_original, $wp012_routing_prior, $wp012_routing_ack, $execution, $attempt, $outbox, $extra_events, $expected_claim, $has_expected_claim, $expected_revision) { RETURN false; };
    IF !type::is_array($extra_events) OR array::len($extra_events) > 4093
        OR $row.authority_resource_id != type::record('protected_resources', $wp012_original_resource)
        OR $row.authority_grant_id != type::record('resource_grants', $wp012_original_grant)
        OR $row.authority_action != $wp012_original_action OR $row.authority_capability_id != $wp012_original_capability { RETURN false; };
    RETURN array::len(array::filter($extra_events, |$expected| {
        $expected.event_id = $row.event_id AND $expected.event_version = $row.event_version
            AND $expected.kernel_task_run_id = $row.kernel_task_run_id AND $expected.session_run_id = $row.session_run_id
            AND $expected.aggregate_type = $row.aggregate_type AND $expected.aggregate_id = $row.aggregate_id
            AND $expected.idempotency_key = $row.idempotency_key AND $expected.event_type = $row.event_type
            AND $expected.actor_kind = $row.actor_kind AND $expected.actor_id = $row.actor_id
            AND $expected.causation_id = $row.causation_id AND $expected.correlation_id = $row.correlation_id
            AND $expected.source_component = $row.source_component AND $expected.payload_hash = $row.payload_hash
            AND $expected.payload = $row.payload
    })) = 1;
};

-- Final promotion keeps native Owner Read, delegated child Read and Creator separate.
DEFINE FUNCTION OVERWRITE fn::wp012_promotion_scope($snapshot: object, $workspace: string) {
    RETURN { owner_account_id: <string>record::id($snapshot.account_id),
        actor_principal_id: <string>record::id($snapshot.principal_id),
        authenticated_session_id: <string>record::id($snapshot.session_id),
        access_space_id: <string>record::id($snapshot.access_space_id), workspace_id: $workspace };
};
DEFINE FUNCTION OVERWRITE fn::wp012_promotion_scope_matches($row: object, $scope: object) {
    RETURN $row.owner_account_id = $scope.owner_account_id AND $row.actor_principal_id = $scope.actor_principal_id
        AND $row.authenticated_session_id = $scope.authenticated_session_id
        AND $row.access_space_id = $scope.access_space_id AND $row.workspace_id = $scope.workspace_id;
};
DEFINE FUNCTION OVERWRITE fn::wp012_promotion_read_basis($snapshot: object) {
    RETURN { grant_id: <string>record::id($snapshot.grant_id), grant_version: $snapshot.grant_version,
        resource_id: <string>record::id($snapshot.resource_id), session_id: <string>record::id($snapshot.session_id),
        capability_id: 'fs.read', action: 'read' };
};
DEFINE FUNCTION OVERWRITE fn::wp012_promotion_frame($workspace: string, $write: bool, $wp012_original_resource: any, $wp012_original_grant: any, $wp012_original_session: any, $wp012_original_workspace: any, $wp012_original_capability: any, $wp012_original_action: any, $wp012_original_purpose: any, $wp012_original_subject_kind: any, $wp012_original_subject_id: any, $wp012_promotion_original: any) {
    LET $frame = $wp012_promotion_original;
    IF !type::is_object($frame) OR !type::is_string($frame.operation_id) OR !string::is_uuid($frame.operation_id)
        OR $frame.operation_id = '00000000-0000-0000-0000-000000000000'
        OR $frame.operation_id = $frame.initial_consumer_operation_id
        OR $wp012_original_subject_kind != 'workspace'
        OR $wp012_original_purpose NOT IN ['final_promotion_read', 'final_promotion_record'] { RETURN false; };
    LET $input = encoding::json::decode($frame.input_json);
    LET $scope = fn::wp012_promotion_scope($frame.creator, $workspace);
    IF $input.run_id != $frame.run_id OR $input.decision_id != $frame.decision_id
        OR !fn::wp012_model_lane_original_operation($scope, $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id)
        OR !fn::wp012_routing_authority_snapshot($frame.creator, $scope, 'create', 'fs.write')
        OR !fn::wp012_model_lane_role_creation_read_snapshots({
            issuer_scope: fn::wp012_promotion_scope($frame.child_read, $workspace),
            expected_owner_read: $frame.owner_read, expected_child_read: $frame.child_read })
        OR fn::wp012_promotion_scope($frame.owner_read, $workspace) != $scope
        OR $frame.creator.resource_id != $frame.owner_read.resource_id { RETURN false; };
    LET $active = IF $wp012_original_purpose = 'final_promotion_record' { $frame.creator } ELSE { $frame.owner_read };
    RETURN (!$write OR $wp012_original_purpose = 'final_promotion_record')
        AND $active.grant_id = type::record('resource_grants', $wp012_original_grant)
        AND $active.resource_id = type::record('protected_resources', $wp012_original_resource)
        AND $wp012_original_action = (IF $wp012_original_purpose = 'final_promotion_record' { 'create' } ELSE { 'read' })
        AND $wp012_original_capability = (IF $wp012_original_purpose = 'final_promotion_record' { 'fs.write' } ELSE { 'fs.read' });
};
DEFINE FUNCTION OVERWRITE fn::wp012_promotion_role_selection($row: object, $selection: object) {
    LET $receipt = encoding::json::decode($row.record_json);
    LET $body = $receipt.body;
    LET $expected = $selection.expectation;
    RETURN $row.record_kind = 'role_evidence'
        AND $selection.evidence_ref = 'eventledger://role-authority/' + $row.event_id
        AND fn::wp012_promotion_scope_matches($row, $expected.receipt_scope)
        AND $body.scope = $expected.receipt_scope AND $body.role = $expected.role
        AND $body.run = $expected.run AND $body.subject = $expected.subject
        AND $body.expected = $expected.expected AND $body.purpose = $expected.purpose
        AND $body.designation = $selection.designation_ref;
};
DEFINE FUNCTION OVERWRITE fn::wp012_promotion_source_access($row: object, $write: bool, $wp012_original_resource: any, $wp012_original_grant: any, $wp012_original_session: any, $wp012_original_workspace: any, $wp012_original_capability: any, $wp012_original_action: any, $wp012_original_purpose: any, $wp012_original_subject_kind: any, $wp012_original_subject_id: any, $wp012_fences: any, $wp012_routing_original: any, $wp012_routing_prior: any, $wp012_routing_ack: any, $wp012_promotion_original: any, $navigation_selection: any, $run_attachment: any, $execution: any, $attempt: any, $outbox: any, $extra_events: any, $expected_claim: any, $has_expected_claim: any, $expected_revision: any, $run_id: any) {
    LET $frame = $wp012_promotion_original;
    IF !fn::wp012_promotion_frame($row.workspace_id, $write, $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id, $wp012_promotion_original) { RETURN false; };
    LET $input = encoding::json::decode($frame.input_json);
    LET $selectors = encoding::json::decode($frame.selectors_json);
    LET $owner = fn::wp012_promotion_scope($frame.creator, $row.workspace_id);
    LET $record = encoding::json::decode($row.record_json);
    IF $row.record_kind = 'role_evidence_consumption' {
        IF $row.event_id = $frame.protected_binding_event_id {
            RETURN !$write AND fn::wp012_promotion_scope_matches($row, $owner)
                AND $record.schema_id = 'handshake.role-evidence-consumption@1'
                AND $record.consumer_operation_id = $frame.initial_consumer_operation_id
                AND $record.issuer_scope = $owner
                AND $record.exact_consumer_scope = fn::wp012_promotion_scope($frame.child_read, $row.workspace_id);
        };
        RETURN $row.event_id = $frame.current_consumption_event_id
            AND fn::wp012_promotion_scope_matches($row, $owner)
            AND $row.record_json = $frame.current_consumption_body_json
            AND $record.schema_id = 'handshake.role-promotion-consumption@1'
            AND <string>$record.operation_id = $frame.operation_id AND $row.aggregate_id = $frame.operation_id
            AND fn::wp012_promotion_current_body($record, $write, $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id, $wp012_promotion_original);
    };
    IF $write AND $row.record_kind != 'promotion_decision' { RETURN false; };
    IF $row.record_kind = 'validator_designation' {
        RETURN !$write AND fn::wp012_promotion_scope_matches($row, $owner)
            AND $selectors.validator.designation_ref = 'eventledger://validator-designation/' + $row.event_id;
    };
    IF $row.record_kind = 'role_evidence' {
        IF $write { RETURN false; };
        LET $lineage = fn::wp012_promotion_lineage($row.workspace_id, $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id, $wp012_promotion_original);
        IF $lineage = NONE { RETURN false; };
        RETURN (fn::wp012_promotion_role_selection($row, $selectors.operator)
                AND array::len(array::filter($lineage.targets, |$target| {
                    $target.record_kind = 'role_evidence' AND $target.record_id = <string>record::id($row.id)
                    AND $target.event_id = $row.event_id AND $target.record_sha256 = crypto::sha256($row.record_json)
                    AND $target.issuer_scope = $selectors.operator.expectation.receipt_scope })) = 1)
            OR (fn::wp012_promotion_role_selection($row, $selectors.validator)
                AND $row.event_id = $frame.initial_validator_event_id
                AND $record = encoding::json::decode($frame.initial_validator_receipt_json));
    };
    IF !fn::wp012_promotion_scope_matches($row, $owner) { RETURN false; };
    IF $row.record_kind = 'promotion_decision' {
        IF !$write { RETURN $row.aggregate_id = $frame.decision_id OR $row.idempotency_key = $input.idempotency_key; };
        IF $row.aggregate_id != $frame.decision_id OR $row.run_id != $frame.run_id
            OR $row.idempotency_key != $input.idempotency_key OR !type::is_string($frame.prepared_record_json)
            OR !fn::wp012_promotion_current($row.workspace_id, $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id, $wp012_fences, $wp012_routing_original, $wp012_routing_prior, $wp012_routing_ack, $wp012_promotion_original, $navigation_selection, $run_attachment, $execution, $attempt, $outbox, $extra_events, $expected_claim, $has_expected_claim, $expected_revision, $run_id) { RETURN false; };
        IF $record.outcome = 'approved' {
            -- The first review must have ended with an accepting report on exactly the approved artifact. The runner
            -- signed the hash of that report. fn::wp012_promotion_current has compared the receipt with its stored row.
            LET $review = encoding::json::decode($frame.initial_validator_receipt_json).body;
            LET $review_answer = $review.validator_execution.verdict_artifact;
            LET $answer_event_id = $review.validator_execution.execution_event.event_id;
            LET $answers = SELECT * FROM model_lane_authority WHERE record_kind = 'context_artifact' AND event_id = $answer_event_id
                AND run_id = $row.run_id AND owner_account_id = $owner.owner_account_id
                AND actor_principal_id = $owner.actor_principal_id AND authenticated_session_id = $owner.authenticated_session_id
                AND access_space_id = $owner.access_space_id AND workspace_id = $owner.workspace_id LIMIT 2;
            IF array::len($answers) != 1 { RETURN false; };
            LET $answer = encoding::json::decode($answers[0].record_json);
            IF !type::is_string($answer.payload_json) OR $answer.artifact_ref != $review_answer.artifact_ref
                OR $review_answer.sha256 != crypto::sha256(encoding::json::encode($answer.payload_json)) { RETURN false; };
            LET $report = encoding::json::decode($answer.payload_json);
            LET $approved = [$record.promoted_artifact_ref, $record.promoted_artifact_sha256, $record.promoted_artifact_version];
            IF $report.schema_id != 'hsk.validator_routing_proposal_review_report@1' OR $report.recommendation != 'recommend_accept'
                OR [$report.subject_ref, $report.subject_sha256, $report.artifact_version] != $approved
                OR [$review.subject.artifact_ref, $review.subject.sha256, $review.subject.version] != $approved { RETURN false; };
        };
        LET $prepared = encoding::json::decode($frame.prepared_record_json);
        RETURN $record = object::extend($prepared, { event_ledger_event_id: '', event_ledger_seq: 0,
            event_stream_version: 0, transaction_seq: 0 })
            AND ($record.outcome != 'approved' OR ($record.operator_authority_ref = $selectors.operator.evidence_ref
                AND $record.validator_authority_ref = $selectors.validator.evidence_ref));
    };
    IF $write OR $row.run_id != $frame.run_id { RETURN false; };
    IF $row.record_kind IN ['run', 'lane'] { RETURN true; };
    IF $row.record_kind = 'message' {
        RETURN $input.input_refs CONTAINS ('model-lane-message://' + $row.aggregate_id)
            AND ($record.crdt_authority_binding = NONE OR $record.crdt_authority_binding = NULL
                OR ($record.crdt_authority_binding.workspace_id = $row.workspace_id
                    AND fn::mt120_document_access($record.crdt_authority_binding.document_id, $row.workspace_id, 'read', 'fs.read')));
    };
    IF $row.record_kind = 'context_artifact' {
        RETURN $record.artifact_ref = $input.promoted_artifact_ref
            OR $record.artifact_ref = $selectors.operator.expectation.subject.artifact_ref
            OR $row.event_id = encoding::json::decode($frame.initial_validator_receipt_json).body.validator_execution.execution_event.event_id;
    };
    RETURN false;
};
DEFINE FUNCTION OVERWRITE fn::wp012_promotion_lineage($workspace: string, $wp012_original_resource: any, $wp012_original_grant: any, $wp012_original_session: any, $wp012_original_workspace: any, $wp012_original_capability: any, $wp012_original_action: any, $wp012_original_purpose: any, $wp012_original_subject_kind: any, $wp012_original_subject_id: any, $wp012_promotion_original: any) {
    LET $frame = $wp012_promotion_original;
    IF !fn::wp012_promotion_frame($workspace, false, $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id, $wp012_promotion_original) { RETURN NONE; };
    LET $owner = fn::wp012_promotion_scope($frame.owner_read, $workspace);
    LET $protected_lineage_event_id = $frame.protected_binding_event_id;
    LET $rows = SELECT * FROM model_lane_authority WHERE record_kind = 'role_evidence_consumption'
        AND event_id = $protected_lineage_event_id
        AND owner_account_id = $owner.owner_account_id AND actor_principal_id = $owner.actor_principal_id
        AND authenticated_session_id = $owner.authenticated_session_id AND access_space_id = $owner.access_space_id
        AND workspace_id = $workspace LIMIT 2;
    IF array::len($rows) != 1 OR !fn::wp012_model_lane_role_consumption_identity($rows[0]) { RETURN NONE; };
    LET $body = encoding::json::decode($rows[0].record_json);
    LET $selectors = encoding::json::decode($frame.selectors_json);
    IF $body.consumer_operation_id != $frame.initial_consumer_operation_id
        OR $body.issuer_scope != $owner OR $body.run != $selectors.operator.expectation.run
        OR $body.subject != $selectors.operator.expectation.subject
        OR $body.exact_consumer_scope != fn::wp012_promotion_scope($frame.child_read, $workspace)
        OR !fn::wp012_model_lane_role_consumption_authority($body)
        OR !fn::wp012_model_lane_role_read_authority_snapshot($frame.owner_read, $body.owner_read, $owner)
        OR !fn::wp012_model_lane_role_read_authority_snapshot($frame.child_read, $body.child_read, $body.exact_consumer_scope)
        OR $body.designation_ref != $selectors.validator.designation_ref
        OR $body.producer != $selectors.validator.producer { RETURN NONE; };
    RETURN $body;
};
DEFINE FUNCTION OVERWRITE fn::wp012_promotion_current_body($body: object, $write: bool, $wp012_original_resource: any, $wp012_original_grant: any, $wp012_original_session: any, $wp012_original_workspace: any, $wp012_original_capability: any, $wp012_original_action: any, $wp012_original_purpose: any, $wp012_original_subject_kind: any, $wp012_original_subject_id: any, $wp012_promotion_original: any) {
    LET $frame = $wp012_promotion_original;
    LET $workspace = $body.exact_consumer_scope.workspace_id;
    -- A statement of its own on purpose: as the first term of the condition below it uses up the depth of the engine.
    IF !fn::wp012_promotion_frame($workspace, $write, $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id, $wp012_promotion_original) { RETURN false; };
    IF $body.schema_id != 'handshake.role-promotion-consumption@1'
        OR <string>$body.operation_id != $frame.operation_id OR $body.decision_id != $frame.decision_id
        OR $body.input_json != $frame.input_json OR $body.selectors_json != $frame.selectors_json
        OR $body.exact_consumer_scope != fn::wp012_promotion_scope($frame.creator, $workspace)
        OR $body.owner_read_scope != fn::wp012_promotion_scope($frame.owner_read, $workspace)
        OR $body.child_read_scope != fn::wp012_promotion_scope($frame.child_read, $workspace)
        OR $body.lineage_binding_event_id != $frame.protected_binding_event_id
        OR <string>$body.initial_consumer_operation_id != $frame.initial_consumer_operation_id
        OR $body.creator != { grant_id: <string>record::id($frame.creator.grant_id), grant_version: $frame.creator.grant_version,
            resource_id: <string>record::id($frame.creator.resource_id), session_id: <string>record::id($frame.creator.session_id),
            capability_id: 'fs.write', action: 'create' }
        OR $body.owner_read != fn::wp012_promotion_read_basis($frame.owner_read)
        OR $body.child_read != fn::wp012_promotion_read_basis($frame.child_read)
        OR array::len($body.targets) != 2 { RETURN false; };
    LET $lineage = fn::wp012_promotion_lineage($workspace, $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id, $wp012_promotion_original);
    LET $input = encoding::json::decode($frame.input_json);
    LET $selectors = encoding::json::decode($frame.selectors_json);
    IF $lineage = NONE OR $body.producer != $lineage.producer OR $body.designation_ref != $lineage.designation_ref
        OR $body.run != $lineage.run OR $body.subject != $lineage.subject
        OR $input.trace_id != $body.run.trace_id OR $input.coordinator_session_id != $body.run.coordinator_session_id
        OR $input.owner_session != $body.run.owner_session OR $input.work_packet_id != $body.run.work_packet_id
        OR $input.micro_task_id != $body.run.micro_task_id OR $input.task_board_id != $body.run.task_board_id { RETURN false; };
    LET $operator_evidence_event_id = string::replace($selectors.operator.evidence_ref, 'eventledger://role-authority/', '');
    LET $operator = SELECT * FROM model_lane_authority WHERE record_kind = 'role_evidence'
        AND event_id = $operator_evidence_event_id LIMIT 2;
    LET $validator_event_id = $frame.initial_validator_event_id;
    LET $validator = SELECT * FROM model_lane_authority WHERE record_kind = 'role_evidence'
        AND event_id = $validator_event_id LIMIT 2;
    IF array::len($operator) != 1 OR array::len($validator) != 1
        OR !fn::wp012_promotion_role_selection($operator[0], $selectors.operator)
        OR !fn::wp012_promotion_role_selection($validator[0], $selectors.validator)
        OR !fn::wp012_model_lane_role_record_identity($operator[0], $selectors.operator.expectation.receipt_scope)
        OR !fn::wp012_model_lane_role_record_identity($validator[0], $selectors.validator.expectation.receipt_scope)
        OR encoding::json::decode($validator[0].record_json) != encoding::json::decode($frame.initial_validator_receipt_json) { RETURN false; };
    LET $expected_targets = array::map([$operator[0], $validator[0]], |$target| {
        { record_kind: 'role_evidence', record_id: <string>record::id($target.id), event_id: $target.event_id,
            record_sha256: crypto::sha256($target.record_json), issuer_scope: {
                owner_account_id: $target.owner_account_id, actor_principal_id: $target.actor_principal_id,
                authenticated_session_id: $target.authenticated_session_id, access_space_id: $target.access_space_id,
                workspace_id: $target.workspace_id } }
    });
    IF $body.targets != $expected_targets OR array::len(array::filter($lineage.targets, |$target| {
        ($target = $expected_targets[0]) })) != 1 { RETURN false; };
    IF $write AND (!type::is_string($frame.operator_receipt_json) OR !type::is_string($frame.validator_receipt_json)) { RETURN false; };
    RETURN !$write OR (encoding::json::decode($frame.operator_receipt_json) = encoding::json::decode($operator[0].record_json)
        AND encoding::json::decode($frame.validator_receipt_json) = encoding::json::decode($validator[0].record_json));
};
DEFINE FUNCTION OVERWRITE fn::wp012_promotion_current($workspace: string, $wp012_original_resource: any, $wp012_original_grant: any, $wp012_original_session: any, $wp012_original_workspace: any, $wp012_original_capability: any, $wp012_original_action: any, $wp012_original_purpose: any, $wp012_original_subject_kind: any, $wp012_original_subject_id: any, $wp012_fences: any, $wp012_routing_original: any, $wp012_routing_prior: any, $wp012_routing_ack: any, $wp012_promotion_original: any, $navigation_selection: any, $run_attachment: any, $execution: any, $attempt: any, $outbox: any, $extra_events: any, $expected_claim: any, $has_expected_claim: any, $expected_revision: any, $run_id: any) {
    LET $frame = $wp012_promotion_original;
    IF !type::is_string($frame.current_consumption_event_id) OR !type::is_string($frame.current_consumption_body_json) { RETURN false; };
    LET $scope = fn::wp012_promotion_scope($frame.creator, $workspace);
    LET $standing_consumption_event_id = $frame.current_consumption_event_id;
    LET $rows = SELECT * FROM model_lane_authority WHERE record_kind = 'role_evidence_consumption'
        AND event_id = $standing_consumption_event_id AND aggregate_id = $frame.operation_id
        AND owner_account_id = $scope.owner_account_id AND actor_principal_id = $scope.actor_principal_id
        AND authenticated_session_id = $scope.authenticated_session_id AND access_space_id = $scope.access_space_id
        AND workspace_id = $workspace LIMIT 2;
    RETURN array::len($rows) = 1 AND $rows[0].record_json = $frame.current_consumption_body_json
        AND fn::wp012_promotion_identity($rows[0], $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id, $wp012_fences, $wp012_routing_original, $wp012_routing_prior, $wp012_routing_ack, $wp012_promotion_original, $navigation_selection, $run_attachment, $execution, $attempt, $outbox, $extra_events, $expected_claim, $has_expected_claim, $expected_revision, $run_id)
        AND fn::wp012_promotion_current_body(encoding::json::decode($rows[0].record_json), false, $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id, $wp012_promotion_original);
};
DEFINE FUNCTION OVERWRITE fn::wp012_promotion_identity($row: object, $wp012_original_resource: any, $wp012_original_grant: any, $wp012_original_session: any, $wp012_original_workspace: any, $wp012_original_capability: any, $wp012_original_action: any, $wp012_original_purpose: any, $wp012_original_subject_kind: any, $wp012_original_subject_id: any, $wp012_fences: any, $wp012_routing_original: any, $wp012_routing_prior: any, $wp012_routing_ack: any, $wp012_promotion_original: any, $navigation_selection: any, $run_attachment: any, $execution: any, $attempt: any, $outbox: any, $extra_events: any, $expected_claim: any, $has_expected_claim: any, $expected_revision: any, $run_id: any) {
    LET $scope = { owner_account_id: $row.owner_account_id, actor_principal_id: $row.actor_principal_id,
        authenticated_session_id: $row.authenticated_session_id, access_space_id: $row.access_space_id, workspace_id: $row.workspace_id };
    IF $row.record_kind IN ['role_evidence', 'validator_designation'] { RETURN fn::wp012_model_lane_role_record_identity($row, $scope); };
    LET $record = encoding::json::decode($row.record_json);
    IF $row.record_kind = 'role_evidence_consumption' AND $record.schema_id = 'handshake.role-evidence-consumption@1' {
        RETURN fn::wp012_model_lane_role_consumption_identity($row);
    };
    -- An ended or restarted lane proves its own ending instead of the first version.
    IF $row.record_kind = 'lane' AND $row.event_stream_version > 1 AND $wp012_original_purpose = 'final_promotion_read' {
        RETURN fn::wp012_model_lane_lane_create_projection($row, false, { purpose: $wp012_original_purpose, action: $wp012_original_action, capability: $wp012_original_capability, subject_kind: $wp012_original_subject_kind, subject_id: $wp012_original_subject_id, workspace_id: $wp012_original_workspace, session_id: $wp012_original_session, resource_id: $wp012_original_resource, grant_id: $wp012_original_grant });
    };
    IF $row.record_kind NOT IN ['role_evidence_consumption', 'promotion_decision'] { RETURN fn::wp012_model_lane_canonical_record_identity($row, $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id, $wp012_fences, $wp012_routing_original, $wp012_routing_prior, $wp012_routing_ack, $wp012_promotion_original, $navigation_selection, $run_attachment, $execution, $attempt, $outbox, $extra_events, $expected_claim, $has_expected_claim, $expected_revision, $run_id); };
    LET $event = SELECT * FROM ONLY $row.event_ledger_event_id;
    LET $key = crypto::sha256(array::join(['handshake.model-lane.authority.v1', $row.record_kind, $row.aggregate_id,
        $row.owner_account_id, $row.actor_principal_id, $row.authenticated_session_id, $row.access_space_id, $row.workspace_id], '\u0000'));
    IF record::id($row.id) != $key OR $row.event_id != record::id($event.id) OR $row.event_seq != $event.event_sequence
        OR $row.event_stream_version != 1 OR $row.transaction_seq != $row.event_seq
        OR $event.aggregate_type != $row.record_kind OR $event.aggregate_id != $row.aggregate_id
        OR $event.kernel_task_run_id != $row.run_id OR !fn::wp012_promotion_ledger_identity($event)
        OR !fn::wp012_promotion_scope_matches($event, $scope) { RETURN false; };
    RETURN IF $row.record_kind = 'role_evidence_consumption' {
        $row.event_id = 'evt-' + $key AND $row.aggregate_id = <string>$record.operation_id
            AND $row.idempotency_key = $row.aggregate_id AND $record.exact_consumer_scope = $scope
            AND $event.payload.event_payload_json = $row.record_json AND $record.run.run_id = $row.run_id
            AND $event.session_run_id = $record.run.run_id
            AND $event.authority_resource_id = type::record('protected_resources', $record.creator.resource_id)
            AND $event.authority_grant_id = type::record('resource_grants', $record.creator.grant_id)
    } ELSE {
        $row.aggregate_id = $record.decision_id AND $row.idempotency_key = $record.idempotency_key
            AND $record.run_id = $row.run_id AND $event.session_run_id = $record.event_ledger_stream_id
            AND encoding::json::decode($event.payload.event_payload_json).schema_id = 'hsk.model_lane_promotion_decision@1'
            AND encoding::json::decode($event.payload.event_payload_json).record = $record
            AND encoding::json::decode($event.payload.event_payload_json).dexterity_kernel = 'Dexterity'
            AND fn::wp012_promotion_scope_matches(encoding::json::decode($event.payload.event_payload_json), $scope)
    };
};
DEFINE FUNCTION OVERWRITE fn::wp012_promotion_ledger_identity($row: object) {
    RETURN $row.source_component = 'model_lane' AND ($row.event_type = 'MODEL_LANE_AUTHORITY_RECORDED' OR ($row.aggregate_type = 'message' AND $row.event_type = 'MODEL_LANE_MESSAGE_RECORDED'))
        AND $row.event_version = 'kernel_event_v1' AND $row.event_id = record::id($row.id)
        AND $row.idempotency_key = $row.event_id AND $row.event_sequence > 0
        AND $row.actor_kind = 'principal' AND $row.actor_id = $row.actor_principal_id
        AND $row.authority_session_id = type::record('authenticated_sessions', $row.authenticated_session_id)
        AND $row.authority_action = 'create' AND $row.authority_capability_id = 'fs.write'
        AND $row.wsids = [$row.workspace_id] AND $row.payload.record_kind = $row.aggregate_type
        AND $row.payload.run_id = $row.kernel_task_run_id AND $row.payload.event_stream_version = 1
        AND crypto::sha256($row.payload.event_payload_json) = $row.payload_hash;
};
DEFINE FUNCTION OVERWRITE fn::wp012_promotion_receipt($row: object, $write: bool, $wp012_original_resource: any, $wp012_original_grant: any, $wp012_original_session: any, $wp012_original_workspace: any, $wp012_original_capability: any, $wp012_original_action: any, $wp012_original_purpose: any, $wp012_original_subject_kind: any, $wp012_original_subject_id: any, $wp012_fences: any, $wp012_routing_original: any, $wp012_routing_prior: any, $wp012_routing_ack: any, $wp012_promotion_original: any, $navigation_selection: any, $run_attachment: any, $execution: any, $attempt: any, $outbox: any, $extra_events: any, $expected_claim: any, $has_expected_claim: any, $expected_revision: any, $run_id: any) {
    IF !$write AND $row.aggregate_type = 'run' AND $row.event_type = 'MODEL_LANE_AUTHORITY_REPLACED' { RETURN fn::wp012_run_attachment_receipt($row, false, $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id, $wp012_fences, $wp012_routing_original, $wp012_routing_prior, $wp012_routing_ack, $wp012_promotion_original, $navigation_selection, $run_attachment, $execution, $attempt, $outbox, $extra_events, $expected_claim, $has_expected_claim, $expected_revision, $run_id); };
    IF !fn::wp012_promotion_ledger_identity($row) { RETURN false; };
    LET $decoded = encoding::json::decode($row.payload.event_payload_json);
    LET $raw = IF $row.aggregate_type IN ['role_evidence', 'validator_designation', 'role_evidence_consumption'] {
        $row.payload.event_payload_json } ELSE { encoding::json::encode($decoded.record) };
    IF $row.aggregate_type NOT IN ['role_evidence', 'validator_designation', 'role_evidence_consumption']
        AND ($decoded.dexterity_kernel != 'Dexterity' OR $decoded.owner_account_id != $row.owner_account_id
            OR $decoded.actor_principal_id != $row.actor_principal_id
            OR $decoded.authenticated_session_id != $row.authenticated_session_id
            OR $decoded.access_space_id != $row.access_space_id OR $decoded.workspace_id != $row.workspace_id) { RETURN false; };
    -- The rule below compares the key of the stored evidence row. A ledger row has its own key, so the key is computed here
    -- as fn::wp012_model_lane_role_record_identity does.
    LET $source_id = IF $row.aggregate_type = 'role_evidence' {
        type::record('model_lane_authority', crypto::sha256(array::join(['handshake.model-lane.authority.v1', 'role_evidence',
            $decoded.body.action.idempotency_key, $row.owner_account_id, $row.actor_principal_id, $row.authenticated_session_id,
            $row.access_space_id, $row.workspace_id], '\u0000')))
    } ELSE { $row.id };
    LET $candidate = object::extend($row, { id: $source_id, record_kind: $row.aggregate_type, aggregate_id: $row.aggregate_id,
        run_id: $row.kernel_task_run_id, record_json: $raw, event_id: $row.event_id,
        idempotency_key: IF $row.aggregate_type = 'promotion_decision' { $decoded.record.idempotency_key } ELSE IF $row.aggregate_type = 'role_evidence_consumption' { <string>$decoded.operation_id } ELSE { $row.idempotency_key } });
    IF !fn::wp012_promotion_source_access($candidate, $write, $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id, $wp012_fences, $wp012_routing_original, $wp012_routing_prior, $wp012_routing_ack, $wp012_promotion_original, $navigation_selection, $run_attachment, $execution, $attempt, $outbox, $extra_events, $expected_claim, $has_expected_claim, $expected_revision, $run_id) { RETURN false; };
    IF !$write { RETURN true; };
    RETURN $row.authority_resource_id = $wp012_promotion_original.creator.resource_id
        AND $row.authority_grant_id = $wp012_promotion_original.creator.grant_id
        AND $row.authority_session_id = $wp012_promotion_original.creator.session_id
        AND IF $row.aggregate_type = 'role_evidence_consumption' {
            $row.event_id = $wp012_promotion_original.current_consumption_event_id
                AND $row.payload.event_payload_json = $wp012_promotion_original.current_consumption_body_json
                AND $row.aggregate_id = $wp012_promotion_original.operation_id
                AND $row.session_run_id = $decoded.run.run_id AND $row.kernel_task_run_id = $decoded.run.run_id
                AND $decoded.run.run_id = $wp012_promotion_original.run_id
        } ELSE { $row.aggregate_type = 'promotion_decision'
            AND $decoded.promotion_consumption_event_id = $wp012_promotion_original.current_consumption_event_id
            AND $decoded.promotion_consumption_operation_id = $wp012_promotion_original.operation_id };
};
DEFINE FUNCTION OVERWRITE fn::wp012_promotion_durable_body($row: object) {
    LET $body = encoding::json::decode($row.record_json);
    LET $input = encoding::json::decode($body.input_json);
    LET $selectors = encoding::json::decode($body.selectors_json);
    RETURN $row.record_kind = 'role_evidence_consumption'
        AND $body.schema_id = 'handshake.role-promotion-consumption@1'
        AND type::is_string($body.operation_id) AND string::is_uuid($body.operation_id)
        AND $body.operation_id != '00000000-0000-0000-0000-000000000000'
        AND $body.operation_id != $body.initial_consumer_operation_id
        AND $row.aggregate_id = <string>$body.operation_id AND $row.idempotency_key = $row.aggregate_id
        AND fn::wp012_promotion_scope_matches($row, $body.exact_consumer_scope)
        AND $body.owner_read_scope = $body.exact_consumer_scope
        AND $body.creator.session_id = $row.authenticated_session_id AND $body.creator.action = 'create' AND $body.creator.capability_id = 'fs.write'
        AND $body.owner_read.session_id = $row.authenticated_session_id AND $body.owner_read.action = 'read' AND $body.owner_read.capability_id = 'fs.read'
        AND $body.child_read.session_id = $body.child_read_scope.authenticated_session_id
        AND $body.child_read.action = 'read' AND $body.child_read.capability_id = 'fs.read'
        AND $body.creator.resource_id = $body.owner_read.resource_id AND $body.child_read.resource_id = $body.owner_read.resource_id
        AND $body.child_read_scope.owner_account_id = $row.owner_account_id
        AND $body.child_read_scope.access_space_id = $row.access_space_id AND $body.child_read_scope.workspace_id = $row.workspace_id
        AND $body.run.run_id = $row.run_id AND $input.run_id = $row.run_id AND $input.decision_id = $body.decision_id
        AND $input.trace_id = $body.run.trace_id AND $input.coordinator_session_id = $body.run.coordinator_session_id
        AND $input.owner_session = $body.run.owner_session AND $input.work_packet_id = $body.run.work_packet_id
        AND $input.micro_task_id = $body.run.micro_task_id AND $input.task_board_id = $body.run.task_board_id
        AND $selectors.operator.expectation.run = $body.run AND $selectors.validator.expectation.run = $body.run
        AND $selectors.operator.expectation.subject = $body.subject AND $selectors.validator.expectation.subject = $body.subject
        AND array::len($body.targets) = 2 AND $body.targets[0].record_kind = 'role_evidence'
        AND $body.targets[1].record_kind = 'role_evidence'
        AND $selectors.operator.evidence_ref = 'eventledger://role-authority/' + $body.targets[0].event_id
        AND $selectors.validator.evidence_ref = 'eventledger://role-authority/' + $body.targets[1].event_id
        AND $body.targets[0].issuer_scope = $selectors.operator.expectation.receipt_scope
        AND $body.targets[1].issuer_scope = $selectors.validator.expectation.receipt_scope
        AND string::len($body.targets[0].record_sha256) = 64 AND string::len($body.targets[1].record_sha256) = 64;
};
DEFINE FUNCTION OVERWRITE fn::wp012_promotion_selected_read($row: object, $wp012_original_resource: any, $wp012_original_grant: any, $wp012_original_session: any, $wp012_original_workspace: any, $wp012_original_capability: any, $wp012_original_action: any, $wp012_original_purpose: any, $wp012_original_subject_kind: any, $wp012_original_subject_id: any, $wp012_routing_original: any, $wp012_routing_prior: any) {
    LET $origin = $wp012_routing_original;
    RETURN $wp012_original_purpose = 'promotion_decision_read' AND $wp012_original_action = 'read'
        AND $wp012_original_capability = 'fs.read' AND $origin.action = 'read' AND $origin.capability_id = 'fs.read'
        AND $origin.execution_id = '' AND $origin.run_id != '' AND $origin.run_id = $row.run_id
        AND fn::wp012_routing_original($row, $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id, $wp012_routing_original, $wp012_routing_prior);
};
DEFINE FUNCTION OVERWRITE fn::wp012_promotion_durable_decision($row: object, $payload: object, $decision_event: object, $wp012_original_resource: any, $wp012_original_grant: any, $wp012_original_session: any, $wp012_original_workspace: any, $wp012_original_capability: any, $wp012_original_action: any, $wp012_original_purpose: any, $wp012_original_subject_kind: any, $wp012_original_subject_id: any, $wp012_fences: any, $wp012_routing_original: any, $wp012_routing_prior: any, $wp012_routing_ack: any, $wp012_promotion_original: any, $navigation_selection: any, $run_attachment: any, $execution: any, $attempt: any, $outbox: any, $extra_events: any, $expected_claim: any, $has_expected_claim: any, $expected_revision: any, $run_id: any) {
    LET $record = encoding::json::decode($row.record_json);
    LET $operation = $payload.promotion_consumption_operation_id;
    LET $event = $payload.promotion_consumption_event_id;
    IF !type::is_string($operation) OR !string::is_uuid($operation) OR !type::is_string($event) { RETURN false; };
    LET $key = crypto::sha256(array::join(['handshake.model-lane.authority.v1', 'role_evidence_consumption', $operation,
        $row.owner_account_id, $row.actor_principal_id, $row.authenticated_session_id, $row.access_space_id, $row.workspace_id], '\u0000'));
    IF $event != 'evt-' + $key { RETURN false; };
    LET $rows = SELECT * FROM type::record('model_lane_authority', $key);
    IF array::len($rows) != 1 OR $rows[0].event_id != $event
        OR !fn::wp012_promotion_durable_body($rows[0]) OR !fn::wp012_promotion_identity($rows[0], $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id, $wp012_fences, $wp012_routing_original, $wp012_routing_prior, $wp012_routing_ack, $wp012_promotion_original, $navigation_selection, $run_attachment, $execution, $attempt, $outbox, $extra_events, $expected_claim, $has_expected_claim, $expected_revision, $run_id) { RETURN false; };
    LET $body = encoding::json::decode($rows[0].record_json);
    LET $input = encoding::json::decode($body.input_json);
    RETURN $rows[0].run_id = $row.run_id AND $body.decision_id = $row.aggregate_id
        AND $rows[0].event_seq < $decision_event.event_sequence
        AND $decision_event.authority_resource_id = type::record('protected_resources', $body.creator.resource_id)
        AND $decision_event.authority_grant_id = type::record('resource_grants', $body.creator.grant_id)
        AND fn::wp012_promotion_scope_matches($row, $body.exact_consumer_scope)
        AND $input.idempotency_key = $row.idempotency_key AND $record.run_id = $body.run.run_id
        AND $record.operator_authority_ref = $input.operator_authority_ref
        AND $record.validator_authority_ref = $input.validator_authority_ref; 
};
DEFINE FUNCTION OVERWRITE fn::wp012_promotion_public_record($row: object, $wp012_original_resource: any, $wp012_original_grant: any, $wp012_original_session: any, $wp012_original_workspace: any, $wp012_original_capability: any, $wp012_original_action: any, $wp012_original_purpose: any, $wp012_original_subject_kind: any, $wp012_original_subject_id: any, $wp012_fences: any, $wp012_routing_original: any, $wp012_routing_prior: any, $wp012_routing_ack: any, $wp012_promotion_original: any, $navigation_selection: any, $run_attachment: any, $execution: any, $attempt: any, $outbox: any, $extra_events: any, $expected_claim: any, $has_expected_claim: any, $expected_revision: any, $run_id: any) {
    IF $wp012_original_purpose != 'promotion_decision_read' {
        -- A promoted message is checked against its decision when it is written and each time it is read back.
        -- Before the write any approved decision of the exact scope qualifies, afterwards only one that a message names.
        IF record::tb($row.id) != 'model_lane_authority' OR $row.record_kind != 'promotion_decision'
            OR !(($wp012_original_purpose IN ['guarded_message', 'handoff'] AND $wp012_original_action = 'create')
                OR ($wp012_original_purpose IN ['source_read', 'consume', 'routing_diagnostics_read'] AND $wp012_original_action = 'read')
                OR ($wp012_original_purpose = 'recovery_execute' AND $wp012_original_action = 'update'))
            OR !fn::wp012_model_lane_original_operation($row, $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id) { RETURN false; };
        LET $decision = encoding::json::decode($row.record_json);
        IF $decision.outcome != 'approved' OR $decision.final_state != 'executed' { RETURN false; };
        IF $wp012_original_purpose != 'guarded_message' {
            LET $row_run_id = $row.run_id;
            LET $named = SELECT VALUE id FROM model_lane_authority WHERE record_kind = 'message' AND run_id = $row_run_id
                AND owner_account_id = $row.owner_account_id
                AND actor_principal_id = $row.actor_principal_id AND authenticated_session_id = $row.authenticated_session_id
                AND access_space_id = $row.access_space_id AND workspace_id = $row.workspace_id
                AND encoding::json::decode(record_json).inner.authority = 'promoted'
                AND encoding::json::decode(record_json).inner.promotion_decision_id = $row.aggregate_id LIMIT 1;
            IF array::len($named) = 0 { RETURN false; };
        };
    } ELSE IF !fn::wp012_promotion_selected_read($row, $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id, $wp012_routing_original, $wp012_routing_prior) { RETURN false; };
    IF $row.record_kind = 'role_evidence_consumption' {
        -- A run also holds plain role consumptions. They have no input_json, and decoding NONE would fail the whole read.
        IF encoding::json::decode($row.record_json).schema_id != 'handshake.role-promotion-consumption@1' { RETURN false; };
        RETURN fn::wp012_promotion_durable_body($row);
    };
    IF $row.record_kind != 'promotion_decision' { RETURN false; };
    LET $event = SELECT * FROM ONLY $row.event_ledger_event_id;
    RETURN fn::wp012_promotion_durable_decision($row, encoding::json::decode($event.payload.event_payload_json), $event, $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id, $wp012_fences, $wp012_routing_original, $wp012_routing_prior, $wp012_routing_ack, $wp012_promotion_original, $navigation_selection, $run_attachment, $execution, $attempt, $outbox, $extra_events, $expected_claim, $has_expected_claim, $expected_revision, $run_id);
};
DEFINE FUNCTION OVERWRITE fn::wp012_promotion_public_receipt($row: object, $wp012_original_resource: any, $wp012_original_grant: any, $wp012_original_session: any, $wp012_original_workspace: any, $wp012_original_capability: any, $wp012_original_action: any, $wp012_original_purpose: any, $wp012_original_subject_kind: any, $wp012_original_subject_id: any, $wp012_fences: any, $wp012_routing_original: any, $wp012_routing_prior: any, $wp012_routing_ack: any, $wp012_promotion_original: any, $navigation_selection: any, $run_attachment: any, $execution: any, $attempt: any, $outbox: any, $extra_events: any, $expected_claim: any, $has_expected_claim: any, $expected_revision: any, $run_id: any) {
    IF $row.aggregate_type NOT IN ['role_evidence_consumption', 'promotion_decision']
        OR !fn::wp012_promotion_ledger_identity($row) { RETURN false; };
    LET $payload = encoding::json::decode($row.payload.event_payload_json);
    -- Same reason as in fn::wp012_promotion_public_record.
    IF $row.aggregate_type = 'role_evidence_consumption'
        AND $payload.schema_id != 'handshake.role-promotion-consumption@1' { RETURN false; };
    LET $body = IF $row.aggregate_type = 'role_evidence_consumption' { $payload } ELSE { $payload.record };
    LET $candidate = object::extend($row, { record_kind: $row.aggregate_type, run_id: $row.kernel_task_run_id,
        record_json: encoding::json::encode($body), idempotency_key: IF $row.aggregate_type = 'role_evidence_consumption' {
            <string>$body.operation_id } ELSE { $body.idempotency_key } });
    IF !fn::wp012_promotion_selected_read($candidate, $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id, $wp012_routing_original, $wp012_routing_prior) { RETURN false; };
    RETURN IF $row.aggregate_type = 'role_evidence_consumption' {
        fn::wp012_promotion_durable_body($candidate)
    } ELSE { $row.aggregate_type = 'promotion_decision' AND fn::wp012_promotion_durable_decision($candidate, $payload, $row, $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id, $wp012_fences, $wp012_routing_original, $wp012_routing_prior, $wp012_routing_ack, $wp012_promotion_original, $navigation_selection, $run_attachment, $execution, $attempt, $outbox, $extra_events, $expected_claim, $has_expected_claim, $expected_revision, $run_id) };
};
-- Read only the canonical selected Operator ACK and its prior dependency.
DEFINE FUNCTION OVERWRITE fn::wp012_routing_ack_read_source($row: object, $selected_execution: string, $selected_stage: string, $wp012_original_resource: any, $wp012_original_grant: any, $wp012_original_session: any, $wp012_original_workspace: any, $wp012_original_capability: any, $wp012_original_action: any, $wp012_original_purpose: any, $wp012_original_subject_kind: any, $wp012_original_subject_id: any, $wp012_routing_original: any, $wp012_routing_prior: any) {
    LET $origin = $wp012_routing_original;
    IF $wp012_original_purpose != 'source_read' OR $wp012_original_action != 'read'
        OR $wp012_original_capability != 'fs.read' OR $origin.action != 'read' OR $origin.capability_id != 'fs.read'
        OR $origin.execution_id = '' OR $origin.execution_id != $selected_execution
        OR !fn::wp012_routing_original($row, $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id, $wp012_routing_original, $wp012_routing_prior) OR $row.record_kind != 'role_evidence' { RETURN false; };
    LET $rows = SELECT record_json FROM model_lane_routing_execution WHERE execution_id = $selected_execution
        AND run_id = $row.run_id AND owner_account_id = $row.owner_account_id AND actor_principal_id = $row.actor_principal_id
        AND authenticated_session_id = $row.authenticated_session_id AND access_space_id = $row.access_space_id
        AND workspace_id = $row.workspace_id LIMIT 2;
    IF array::len($rows) != 1 { RETURN false; };
    LET $execution = $rows[0].record_json;
    LET $stages = array::filter(object::entries($execution.stages), |$entry| { $entry[0] = $selected_stage });
    IF array::len($stages) != 1 { RETURN false; };
    LET $stage = $stages[0][1];
    LET $body = encoding::json::decode($row.record_json).body;
    LET $scope = { owner_account_id: $row.owner_account_id, actor_principal_id: $row.actor_principal_id,
        authenticated_session_id: $row.authenticated_session_id, access_space_id: $row.access_space_id, workspace_id: $row.workspace_id };
    IF $stage.state != 'succeeded' OR $stage.dispatch_target != 'operator'
        OR $body.role != 'operator' OR $body.scope != $scope OR $body.issuer != $row.actor_principal_id
        OR $body.run.run_id != $execution.run_id OR $body.run.trace_id != $execution.trace_id
        OR $body.run.coordinator_session_id != $execution.coordinator_session_id
        OR $body.run.work_packet_id != $execution.work_packet_id OR $body.run.micro_task_id != $execution.micro_task_id
        OR $body.run.task_board_id != $execution.task_board_id OR $body.run.owner_session != $execution.owner_session
        OR $body.run.locus_binding_ref != $execution.locus_ref { RETURN false; };
    IF $body.purpose = 'prior_selection' {
        RETURN $stage.authority_ref = 'eventledger://role-authority/' + $row.event_id;
    };
    LET $key = $body.purpose.stage_acknowledgement;
    IF !type::is_object($key) OR $key.execution_id != $selected_execution OR $key.stage_id != $selected_stage
        OR $key.prior_receipt_ref != $stage.authority_ref OR $key.lane_id != $stage.expected_lane_id
        OR $key.authority_request_message_ref != $stage.authority_request_message_ref
        OR $key.selecting_decision_id != $execution.selecting_decision_id { RETURN false; };
    LET $stage_output_message_ref = $stage.output_message_ref;
    LET $messages = SELECT record_json FROM model_lane_authority WHERE record_kind = 'message'
        AND aggregate_id = $stage_output_message_ref AND run_id = $row.run_id
        AND owner_account_id = $row.owner_account_id AND actor_principal_id = $row.actor_principal_id
        AND authenticated_session_id = $row.authenticated_session_id AND access_space_id = $row.access_space_id
        AND workspace_id = $row.workspace_id LIMIT 2;
    IF array::len($messages) != 1 { RETURN false; };
    LET $message = encoding::json::decode($messages[0].record_json).inner;
    IF !fn::wp012_routing_response_message($message, $stage, $execution)
        OR $message.payload_ref != $stage.output_ref OR $message.payload_sha256 != $stage.output_sha256 { RETURN false; };
    LET $row_run_id = $row.run_id;
    LET $artifacts = SELECT record_json FROM model_lane_authority WHERE record_kind = 'context_artifact' AND run_id = $row_run_id
        AND encoding::json::decode(record_json).artifact_ref = $message.payload_ref
        AND owner_account_id = $row.owner_account_id AND actor_principal_id = $row.actor_principal_id
        AND authenticated_session_id = $row.authenticated_session_id AND access_space_id = $row.access_space_id
        AND workspace_id = $row.workspace_id LIMIT 2;
    IF array::len($artifacts) != 1 { RETURN false; };
    LET $artifact = encoding::json::decode($artifacts[0].record_json);
    LET $hash = crypto::sha256(encoding::json::encode($artifact.payload_json));
    RETURN $artifact.artifact_sha256 = $hash AND $artifact.content_hash = $hash AND $message.payload_sha256 = $hash
        AND $body.subject.artifact_ref = $artifact.artifact_ref AND $body.subject.manifest_ref = $artifact.artifact_manifest_ref
        AND $body.subject.sha256 = $hash AND $body.subject.version = $artifact.payload_json.artifact_version;
};
DEFINE FUNCTION OVERWRITE fn::wp012_routing_ack_receipt_read($row: object, $selected_execution: string, $selected_stage: string, $wp012_original_resource: any, $wp012_original_grant: any, $wp012_original_session: any, $wp012_original_workspace: any, $wp012_original_capability: any, $wp012_original_action: any, $wp012_original_purpose: any, $wp012_original_subject_kind: any, $wp012_original_subject_id: any, $wp012_routing_original: any, $wp012_routing_prior: any) {
    IF !fn::wp012_routing_ack_read_source($row, $selected_execution, $selected_stage, $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id, $wp012_routing_original, $wp012_routing_prior) { RETURN false; };
    LET $body = encoding::json::decode($row.record_json).body;
    LET $key = $body.purpose.stage_acknowledgement;
    IF !type::is_object($key) { RETURN false; };
    LET $prior_event = string::replace($key.prior_receipt_ref, 'eventledger://role-authority/', '');
    LET $priors = SELECT * FROM model_lane_authority WHERE record_kind = 'role_evidence' AND event_id = $prior_event
        AND run_id = $row.run_id AND owner_account_id = $row.owner_account_id AND actor_principal_id = $row.actor_principal_id
        AND authenticated_session_id = $row.authenticated_session_id AND access_space_id = $row.access_space_id
        AND workspace_id = $row.workspace_id LIMIT 2;
    IF array::len($priors) != 1 { RETURN false; };
    LET $prior = encoding::json::decode($priors[0].record_json).body;
    RETURN $prior.purpose = 'prior_selection' AND $body.role = $prior.role AND $body.issuer = $prior.issuer
        AND $body.run = $prior.run AND $body.subject = $prior.subject AND $body.designation = $prior.designation
        AND $body.validator_execution = $prior.validator_execution
        AND $body.expected.aggregate_id = $prior.expected.aggregate_id AND $body.expected.base_ref = $prior.expected.base_ref
        AND $body.expected.base_vector_ref = $prior.expected.base_vector_ref AND $body.expected.schema_id = $prior.expected.schema_id;
};
DEFINE FUNCTION OVERWRITE fn::wp012_routing_ack_read_receipt($row: object, $wp012_original_resource: any, $wp012_original_grant: any, $wp012_original_session: any, $wp012_original_workspace: any, $wp012_original_capability: any, $wp012_original_action: any, $wp012_original_purpose: any, $wp012_original_subject_kind: any, $wp012_original_subject_id: any, $wp012_routing_original: any, $wp012_routing_prior: any, $execution_id: any, $stage_id: any) {
    IF $row.source_component != 'model_lane' OR $row.aggregate_type != 'role_evidence'
        OR $row.event_type != 'MODEL_LANE_AUTHORITY_RECORDED' OR $row.event_version != 'kernel_event_v1'
        OR $row.event_id != record::id($row.id) OR $row.idempotency_key != $row.event_id
        OR $row.event_sequence <= 0 OR $row.actor_kind != 'principal' OR $row.actor_id != $row.actor_principal_id
        OR $row.authority_session_id != $auth.id OR $row.wsids != [$row.workspace_id]
        OR $row.payload.record_kind != 'role_evidence' OR $row.payload.run_id != $row.kernel_task_run_id
        OR $row.payload.event_stream_version != 1 OR crypto::sha256($row.payload.event_payload_json) != $row.payload_hash
        OR !type::is_string($row.payload.issuance_operation_id) OR !string::is_uuid($row.payload.issuance_operation_id) { RETURN false; };
    LET $record = encoding::json::decode($row.payload.event_payload_json);
    LET $candidate = object::extend($row, { record_kind: 'role_evidence', run_id: $row.kernel_task_run_id,
        record_json: $row.payload.event_payload_json });
    RETURN fn::wp012_routing_ack_read_source($candidate, $execution_id, $stage_id, $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id, $wp012_routing_original, $wp012_routing_prior)
        AND $row.aggregate_id = $record.body.action.action_id AND $record.event.event_id = $row.event_id
        AND $record.event.event_seq = $row.event_sequence AND $record.event.transaction_seq = $row.event_sequence
        AND $record.event.stream_id = $row.session_run_id AND $row.session_run_id = 'role-authority:' + $record.body.run.run_id;
};
