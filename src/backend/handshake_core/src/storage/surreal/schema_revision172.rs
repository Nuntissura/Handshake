use super::*;

pub(super) const REVISION: i64 = 172;
const BASE_GENERATED: &str = "5c647c4ab548cea004d3004c1f270f23e7129e5d7a07dd7a2d17ca8e0d3ee176";
const PRODUCTION_GENERATED: &str = "ba1925d1a3bc8bf43d5b5943de2b53e477b8f5c5396eedfc133a1d6f53c6ce54";
const PRODUCTION_SOURCE: &str = "b60b63a0232018e8f4a69f7a9cec76a1c90d08f9027dbd134b74bb8364f17fa3";
const BASE_CATALOG: (&str, usize, usize, usize) =
    ("15145f740bae38e2aaf9ed479f2f6b40446c22c2d7050b197c9b45b4be2b0242", 316, 4049, 863);
const PRODUCTION_CATALOG: (&str, usize, usize, usize) =
    ("45ade0987cf96eeaf9ac88e2e8a6d09ca90ec9bba5d6a0e8f63c4d217e8c437d", 346, 4650, 943);

type Change = (&'static str, &'static [(&'static str, &'static str)]);

/// The declarations that revision 173 changes and that revision 172 had changed before: each new fragment with the text
/// that revision 172 had there.
const CHANGED: &[Change] = &[
    ("DEFINE FUNCTION OVERWRITE fn::wp012_member_parent_metadata(", &[MEMBER_PARENT_CHANGE]),
    ("DEFINE FUNCTION OVERWRITE fn::mt120_document_delete(", &[DOCUMENT_DELETE_CHANGE]),
    ("DEFINE FUNCTION OVERWRITE fn::mt154_workspace_event(", &[WORKSPACE_EVENT_CHANGE]),
    (
        "DEFINE TABLE OVERWRITE kernel_event_ledger ",
        &[
            ("} ELSE IF aggregate_type = 'parallel_swarm_claim' AND event_type = 'SESSION_CLAIMED' { fn::mt154_claim_receipt($this, false) ", ""),
            (r#"'parallel_swarm_claim' AND event_type = 'SESSION_CLAIMED' {
                    fn::mt154_claim_receipt($this, true)
                } ELSE IF aggregate_type = "#, ""),
        ],
    ),
    (
        "DEFINE FUNCTION OVERWRITE fn::mt109_session_row_live(",
        &[
            (r#"    LET $account = $session.account_id.*;
    LET $principal = $session.principal_id.*;
    LET $space = $session.access_space_id.*;"#, r#"    LET $account = $row.account_id.*;
    LET $principal = $row.principal_id.*;
    LET $space = $row.access_space_id.*;"#),
        ],
    ),
    (
        "DEFINE FUNCTION OVERWRITE fn::mt109_session_lineage_live(",
        &[
            (r#"    LET $row = $session.*;
    LET $path = $row.ancestor_session_ids ?? [];
    IF $row.authentication_strength != 'local_delegated_opaque' {
        RETURN $row.parent_session_id = NONE AND array::len($path) = 0
            AND array::len($row.delegation_grant_edges ?? []) = 0;"#, r#"    LET $path = $session.ancestor_session_ids ?? [];
    IF $session.authentication_strength != 'local_delegated_opaque' {
        RETURN $session.parent_session_id = NONE AND array::len($path) = 0
            AND array::len($session.delegation_grant_edges ?? []) = 0;"#),
        ],
    ),
    (
        "DEFINE FUNCTION OVERWRITE fn::mt120_workspace_delete(",
        &[
            (r#"        } ELSE IF !fn::mt167_module_node($entity.entity_kind, $entity.entity_key, $entity.primary_source_id)
            AND ($entity.primary_source_id = NONE OR $entity.primary_source_id.workspace_id != $workspace OR !fn::mt109_has_grant('knowledge_source', record::id($entity.primary_source_id), 'delete', 'fs.write')) { RETURN false; };"#, "        } ELSE IF $entity.primary_source_id = NONE OR $entity.primary_source_id.workspace_id != $workspace OR !fn::mt109_has_grant('knowledge_source', record::id($entity.primary_source_id), 'delete', 'fs.write') { RETURN false; };"),
        ],
    ),
];
/// Revision 172 had added a branch for diagnostics to these two.
const CHANGED_GRANT_FUNCTIONS: [&str; 2] = [
    "DEFINE FUNCTION OVERWRITE fn::mt109_has_grant(",
    "DEFINE FUNCTION OVERWRITE fn::mt109_has_workspace_access(",
];
/// The declarations that revision 173 is the first to change: revision 172 had the text of revision 171.
const FIRST_CHANGED: &[&str] = &[
    "DEFINE INDEX OVERWRITE uq_atelier_media_asset_1 ON TABLE atelier_media_asset ",
    "DEFINE INDEX OVERWRITE uq_atelier_sourcing_spec_1 ON TABLE atelier_sourcing_spec ",
    "DEFINE INDEX OVERWRITE uq_atelier_media_probe_report_1 ON TABLE atelier_media_probe_report ",
    "DEFINE INDEX OVERWRITE uq_atelier_transcript_artifact_1 ON TABLE atelier_transcript_artifact ",
    "DEFINE INDEX OVERWRITE uq_atelier_caption_artifact_1 ON TABLE atelier_caption_artifact ",
    "DEFINE FIELD OVERWRITE source_kind ON TABLE atelier_image_import_request ",
    "DEFINE FIELD OVERWRITE capability_grant_ref ON TABLE atelier_image_import_request ",
    "DEFINE INDEX OVERWRITE uq_atelier_image_import_request_1 ON TABLE atelier_image_import_request ",
    "DEFINE INDEX OVERWRITE uq_atelier_comfy_workflow_spec_kind_version ON TABLE atelier_comfy_workflow_spec ",
    "DEFINE INDEX OVERWRITE uq_atelier_comfy_workflow_spec_hash ON TABLE atelier_comfy_workflow_spec ",
    "DEFINE TABLE OVERWRITE knowledge_entities ",
    "DEFINE TABLE OVERWRITE knowledge_rich_document_versions ",
    "DEFINE TABLE OVERWRITE knowledge_agent_worktree_claims ",
    "DEFINE TABLE OVERWRITE knowledge_workbench_layout_states ",
    "DEFINE FIELD OVERWRITE workspace_id ON TABLE knowledge_workbench_layout_states ",
    "DEFINE FIELD OVERWRITE layout_state ON TABLE knowledge_workbench_layout_states ",
    "DEFINE INDEX OVERWRITE pk_knowledge_workbench_layout_states ON TABLE knowledge_workbench_layout_states ",
    "DEFINE TABLE OVERWRITE fems_memory_proposals ",
    "DEFINE FUNCTION OVERWRITE fn::mt109_source_read(",
    "DEFINE FUNCTION OVERWRITE fn::mt120_document_access(",
    "DEFINE FUNCTION OVERWRITE fn::mt120_loom_block_access(",
    "DEFINE FUNCTION OVERWRITE fn::mt120_entity_read(",
    "DEFINE FUNCTION OVERWRITE fn::mt120_edge_read(",
    "DEFINE FUNCTION OVERWRITE fn::mt120_entity_write(",
    "DEFINE FUNCTION OVERWRITE fn::mt120_edge_write(",
];
/// The same for the module of the model lanes.
const CHANGED_MODEL_LANE: &[Change] = &[
    (
        "DEFINE FUNCTION OVERWRITE fn::wp012_model_lane_source_access(",
        &[
            (r#"    };
    IF $wp012_original_purpose = 'source_read' AND $row.record_kind IN ['recovery_checkpoint', 'recovery_event'] {
        -- The swarm dashboard lists what the runs of this login recorded for a recovery.
        RETURN !$write AND fn::wp012_model_lane_original_operation($row, $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id);
    };"#, "    };"),
        ],
    ),
    (
        "DEFINE FUNCTION OVERWRITE fn::wp012_model_lane_source_identity(",
        &[
            (r#"    };
    IF $wp012_original_purpose = 'source_read' AND $row.record_kind IN ['recovery_checkpoint', 'recovery_event'] {
        RETURN fn::wp012_model_lane_canonical_record_identity($row, $wp012_original_resource, $wp012_original_grant, $wp012_original_session, $wp012_original_workspace, $wp012_original_capability, $wp012_original_action, $wp012_original_purpose, $wp012_original_subject_kind, $wp012_original_subject_id, $wp012_fences, $wp012_routing_original, $wp012_routing_prior, $wp012_routing_ack, $wp012_promotion_original, $navigation_selection, $run_attachment, $execution, $attempt, $outbox, $extra_events, $expected_claim, $has_expected_claim, $expected_revision, $run_id);
    };"#, "    };"),
        ],
    ),
];
pub(super) const MEMBER_PARENT_FUNCTION: &str = "wp012_member_parent_metadata";
pub(super) const DOCUMENT_DELETE_FUNCTION: &str = "mt120_document_delete";
/// Revision 172 showed the workspace row to every login of the account and space as soon as it had an administration
/// row, whether or not that login held a right on it.
pub(super) const MEMBER_PARENT_CHANGE: (&str, &str) = (
    r#"    -- Table permissions do not hold inside this function, so it asks for the right on the administration row itself: the
    -- two grants that issue invitations, or the one that revokes them. A login without these capabilities has none.
    IF !($auth.delegated_capabilities CONTAINSANY ['*', 'account.identity.enroll', 'account.identity.enrollment.revoke']) { RETURN false; };
    FOR $child IN (SELECT * FROM protected_resources WITH INDEX protected_resources_external_unique
        WHERE resource_kind = 'account_administration' AND parent_resource_id = $r.id
        AND owner_account_id = $auth.account_id AND access_space_id = $auth.access_space_id
        AND lifecycle_state = 'active') {
        IF fn::wp012_member_admin_metadata($child)
            OR fn::mt109_has_grant('account_administration', $child.external_resource_id, 'update', 'account.identity.enrollment.revoke') { RETURN true; };
    };
    RETURN false;
"#,
    r#"    LET $children = SELECT VALUE id FROM protected_resources
        WHERE resource_kind = 'account_administration' AND parent_resource_id = $r.id
        AND owner_account_id = $auth.account_id AND access_space_id = $auth.access_space_id
        AND lifecycle_state = 'active' LIMIT 1;
    -- Child visibility requires the independent dual-grant metadata predicate.
    RETURN array::len($children) = 1;
"#,
);
/// An index holds a list once for each of its entries, and the engine does not compare again what the index has compared.
/// `type::is_string` keeps a source with a list out, as before.
const DOCUMENT_DELETE_CHANGE: (&str, &str) = (
    " WITH INDEX idx_knowledge_sources_rich_document WHERE workspace_id = $ws AND source_kind = 'rich_document' AND provenance.rich_document_id = $document AND type::is_string(provenance.rich_document_id)",
    " WHERE workspace_id = $ws AND source_kind = 'rich_document' AND provenance.rich_document_id = $document",
);
/// MT-208: the receipts of the attempts of a micro-task job.
pub(super) const WORKSPACE_EVENT_CHANGE: (&str, &str) = (
    "        OR fn::mt154_workflow_event($event, $source, $aggregate, $aggregate_id, $payload, $capability, $action)\n",
    "",
);
/// MT-207: `DEFAULT` holds for a new row only, so the jobs that exist get their first claim number here.
pub(super) const CLAIM_GENERATION_BACKFILL: &str =
    "UPDATE kernel_micro_task_job SET claim_generation = 0 WHERE claim_generation = NONE;\n";
/// The declarations that revision 173 adds.
const ADDED: &[&str] = &[
    "DEFINE INDEX OVERWRITE idx_knowledge_sources_rich_document ON TABLE knowledge_sources ",
    "DEFINE FIELD OVERWRITE atelier_refs ON TABLE loom_canvas_placements ",
    "DEFINE FUNCTION OVERWRITE fn::mt154_workflow_event(",
    "DEFINE FIELD OVERWRITE claim_generation ON TABLE kernel_micro_task_job ",
    "DEFINE FIELD OVERWRITE owner_account_id ON TABLE kernel_micro_task_job ",
    "DEFINE FIELD OVERWRITE actor_principal_id ON TABLE kernel_micro_task_job ",
    "DEFINE FIELD OVERWRITE access_space_id ON TABLE kernel_micro_task_job ",
    "DEFINE FIELD OVERWRITE workspace_id ON TABLE kernel_micro_task_job ",
    // MT-168: the delete of a workspace asks which artifacts hold a grant of anybody.
    "DEFINE INDEX OVERWRITE resource_grants_resource_idx ON TABLE resource_grants ",
    // MT-064: a person reads back an own proposal.
    "DEFINE FUNCTION OVERWRITE fn::mt064_own_proposal_read(",
    // MT-167: the node of an imported module.
    "DEFINE FUNCTION OVERWRITE fn::mt167_module_node(",
    // MT-154: who made a workspace claim.
    "DEFINE FIELD OVERWRITE owner_account_id ON TABLE knowledge_agent_worktree_claims ",
    "DEFINE FIELD OVERWRITE actor_principal_id ON TABLE knowledge_agent_worktree_claims ",
    "DEFINE FIELD OVERWRITE authenticated_session_id ON TABLE knowledge_agent_worktree_claims ",
    "DEFINE FIELD OVERWRITE access_space_id ON TABLE knowledge_agent_worktree_claims ",
    "DEFINE FIELD OVERWRITE authority_resource_id ON TABLE knowledge_agent_worktree_claims ",
    "DEFINE FIELD OVERWRITE authority_grant_id ON TABLE knowledge_agent_worktree_claims ",
    "DEFINE FIELD OVERWRITE authority_session_id ON TABLE knowledge_agent_worktree_claims ",
    "DEFINE FIELD OVERWRITE authority_action ON TABLE knowledge_agent_worktree_claims ",
    "DEFINE FIELD OVERWRITE authority_capability_id ON TABLE knowledge_agent_worktree_claims ",
    "DEFINE FUNCTION OVERWRITE fn::mt154_claim_origin(",
    "DEFINE FUNCTION OVERWRITE fn::mt154_claim_receipt(",
    "DEFINE FUNCTION OVERWRITE fn::mt154_workspace_claim(",
    // Whose layout this is: the record id is [workspace, person]. A row without a person is of an older app and has the
    // workspace as its id; everybody who reads the workspace reads it.
    "DEFINE FIELD OVERWRITE principal_id ON TABLE knowledge_workbench_layout_states ",
    // Only on a version that the app saved by itself: when the automatic saves it stands for began, and the login that
    // made them.
    "DEFINE FIELD OVERWRITE automatic_since ON TABLE knowledge_rich_document_versions ",
    "DEFINE FIELD OVERWRITE automatic_in_session_id ON TABLE knowledge_rich_document_versions ",
    // MT-225: the store of the Flight Recorder. Only its own two logins write and delete here. A person reads an event with
    // the read right on the recorder of one of its workspaces.
    "DEFINE TABLE OVERWRITE flight_recorder_events ",
    "DEFINE FIELD OVERWRITE event_id ON TABLE flight_recorder_events ",
    "DEFINE FIELD OVERWRITE trace_id ON TABLE flight_recorder_events ",
    "DEFINE FIELD OVERWRITE timestamp ON TABLE flight_recorder_events ",
    "DEFINE FIELD OVERWRITE ingest_sequence ON TABLE flight_recorder_events ",
    "DEFINE FIELD OVERWRITE actor ON TABLE flight_recorder_events ",
    "DEFINE FIELD OVERWRITE actor_id ON TABLE flight_recorder_events ",
    "DEFINE FIELD OVERWRITE event_type ON TABLE flight_recorder_events ",
    "DEFINE FIELD OVERWRITE job_id ON TABLE flight_recorder_events ",
    "DEFINE FIELD OVERWRITE workflow_id ON TABLE flight_recorder_events ",
    "DEFINE FIELD OVERWRITE model_id ON TABLE flight_recorder_events ",
    "DEFINE FIELD OVERWRITE model_session_id ON TABLE flight_recorder_events ",
    "DEFINE FIELD OVERWRITE activity_span_id ON TABLE flight_recorder_events ",
    "DEFINE FIELD OVERWRITE session_span_id ON TABLE flight_recorder_events ",
    "DEFINE FIELD OVERWRITE capability_id ON TABLE flight_recorder_events ",
    "DEFINE FIELD OVERWRITE policy_decision_id ON TABLE flight_recorder_events ",
    "DEFINE FIELD OVERWRITE wsids ON TABLE flight_recorder_events ",
    "DEFINE FIELD OVERWRITE payload ON TABLE flight_recorder_events ",
    "DEFINE FIELD OVERWRITE content_sha256 ON TABLE flight_recorder_events ",
    "DEFINE FIELD OVERWRITE owner_account_id ON TABLE flight_recorder_events ",
    "DEFINE FIELD OVERWRITE actor_principal_id ON TABLE flight_recorder_events ",
    "DEFINE FIELD OVERWRITE access_space_id ON TABLE flight_recorder_events ",
    "DEFINE FIELD OVERWRITE scope_workspace_id ON TABLE flight_recorder_events ",
    "DEFINE FIELD OVERWRITE instance_id ON TABLE flight_recorder_events ",
    "DEFINE FIELD OVERWRITE editor_surface ON TABLE flight_recorder_events ",
    "DEFINE FIELD OVERWRITE event_family ON TABLE flight_recorder_events ",
    "DEFINE FIELD OVERWRITE diagnostic_id ON TABLE flight_recorder_events ",
    "DEFINE FIELD OVERWRITE owner_session_id ON TABLE flight_recorder_events ",
    "DEFINE FIELD OVERWRITE owner_workspace_id ON TABLE flight_recorder_events ",
    "DEFINE FIELD OVERWRITE memory_receipt_key ON TABLE flight_recorder_events ",
    "DEFINE INDEX OVERWRITE idx_flight_recorder_events_timestamp ON TABLE flight_recorder_events ",
    "DEFINE INDEX OVERWRITE idx_flight_recorder_events_trace_id ON TABLE flight_recorder_events ",
    "DEFINE INDEX OVERWRITE idx_flight_recorder_events_job_id ON TABLE flight_recorder_events ",
    "DEFINE INDEX OVERWRITE idx_flight_recorder_events_workflow_id ON TABLE flight_recorder_events ",
    "DEFINE INDEX OVERWRITE idx_flight_recorder_events_model_session_id ON TABLE flight_recorder_events ",
    "DEFINE INDEX OVERWRITE idx_flight_recorder_events_session_span_id ON TABLE flight_recorder_events ",
    "DEFINE INDEX OVERWRITE idx_flight_recorder_events_event_type ON TABLE flight_recorder_events ",
    "DEFINE INDEX OVERWRITE idx_flight_recorder_events_actor ON TABLE flight_recorder_events ",
    "DEFINE INDEX OVERWRITE idx_flight_recorder_events_actor_id ON TABLE flight_recorder_events ",
    "DEFINE INDEX OVERWRITE idx_flight_recorder_events_wsids ON TABLE flight_recorder_events ",
    "DEFINE INDEX OVERWRITE idx_flight_recorder_events_owner_account_id ON TABLE flight_recorder_events ",
    "DEFINE INDEX OVERWRITE idx_flight_recorder_events_owner_session_id ON TABLE flight_recorder_events ",
    "DEFINE INDEX OVERWRITE idx_flight_recorder_events_instance_id ON TABLE flight_recorder_events ",
    "DEFINE INDEX OVERWRITE idx_flight_recorder_events_editor_surface ON TABLE flight_recorder_events ",
    // A person reads the diagnostics of an own login.
    "DEFINE TABLE OVERWRITE flight_recorder_diagnostics ",
    "DEFINE FIELD OVERWRITE diagnostic_id ON TABLE flight_recorder_diagnostics ",
    "DEFINE FIELD OVERWRITE fingerprint ON TABLE flight_recorder_diagnostics ",
    "DEFINE FIELD OVERWRITE title ON TABLE flight_recorder_diagnostics ",
    "DEFINE FIELD OVERWRITE message ON TABLE flight_recorder_diagnostics ",
    "DEFINE FIELD OVERWRITE severity ON TABLE flight_recorder_diagnostics ",
    "DEFINE FIELD OVERWRITE source ON TABLE flight_recorder_diagnostics ",
    "DEFINE FIELD OVERWRITE surface ON TABLE flight_recorder_diagnostics ",
    "DEFINE FIELD OVERWRITE tool ON TABLE flight_recorder_diagnostics ",
    "DEFINE FIELD OVERWRITE code ON TABLE flight_recorder_diagnostics ",
    "DEFINE FIELD OVERWRITE wsid ON TABLE flight_recorder_diagnostics ",
    "DEFINE FIELD OVERWRITE job_id ON TABLE flight_recorder_diagnostics ",
    "DEFINE FIELD OVERWRITE link_confidence ON TABLE flight_recorder_diagnostics ",
    "DEFINE FIELD OVERWRITE timestamp ON TABLE flight_recorder_diagnostics ",
    "DEFINE FIELD OVERWRITE metadata ON TABLE flight_recorder_diagnostics ",
    "DEFINE FIELD OVERWRITE owner_session_id ON TABLE flight_recorder_diagnostics ",
    "DEFINE FIELD OVERWRITE owner_workspace_id ON TABLE flight_recorder_diagnostics ",
    "DEFINE INDEX OVERWRITE idx_flight_recorder_diagnostics_timestamp ON TABLE flight_recorder_diagnostics ",
    "DEFINE INDEX OVERWRITE idx_flight_recorder_diagnostics_fingerprint ON TABLE flight_recorder_diagnostics ",
    "DEFINE INDEX OVERWRITE idx_flight_recorder_diagnostics_job_id ON TABLE flight_recorder_diagnostics ",
    "DEFINE INDEX OVERWRITE idx_flight_recorder_diagnostics_wsid ON TABLE flight_recorder_diagnostics ",
    "DEFINE INDEX OVERWRITE idx_flight_recorder_diagnostics_severity ON TABLE flight_recorder_diagnostics ",
    "DEFINE INDEX OVERWRITE idx_flight_recorder_diagnostics_source ON TABLE flight_recorder_diagnostics ",
    "DEFINE INDEX OVERWRITE idx_flight_recorder_diagnostics_surface ON TABLE flight_recorder_diagnostics ",
    "DEFINE INDEX OVERWRITE idx_flight_recorder_diagnostics_owner_session_id ON TABLE flight_recorder_diagnostics ",
    // No person reads the three tables below.
    "DEFINE TABLE OVERWRITE flight_recorder_fr_events ",
    "DEFINE FIELD OVERWRITE event_id ON TABLE flight_recorder_fr_events ",
    "DEFINE FIELD OVERWRITE ts_utc ON TABLE flight_recorder_fr_events ",
    "DEFINE FIELD OVERWRITE session_id ON TABLE flight_recorder_fr_events ",
    "DEFINE FIELD OVERWRITE task_id ON TABLE flight_recorder_fr_events ",
    "DEFINE FIELD OVERWRITE job_id ON TABLE flight_recorder_fr_events ",
    "DEFINE FIELD OVERWRITE workflow_run_id ON TABLE flight_recorder_fr_events ",
    "DEFINE FIELD OVERWRITE event_kind ON TABLE flight_recorder_fr_events ",
    "DEFINE FIELD OVERWRITE source ON TABLE flight_recorder_fr_events ",
    "DEFINE FIELD OVERWRITE level ON TABLE flight_recorder_fr_events ",
    "DEFINE FIELD OVERWRITE message ON TABLE flight_recorder_fr_events ",
    "DEFINE FIELD OVERWRITE payload ON TABLE flight_recorder_fr_events ",
    "DEFINE INDEX OVERWRITE idx_flight_recorder_fr_events_ts_utc ON TABLE flight_recorder_fr_events ",
    "DEFINE INDEX OVERWRITE idx_flight_recorder_fr_events_job_id ON TABLE flight_recorder_fr_events ",
    "DEFINE INDEX OVERWRITE idx_flight_recorder_fr_events_event_kind ON TABLE flight_recorder_fr_events ",
    "DEFINE INDEX OVERWRITE idx_flight_recorder_fr_events_message ON TABLE flight_recorder_fr_events ",
    "DEFINE TABLE OVERWRITE flight_recorder_terminal_output ",
    "DEFINE FIELD OVERWRITE event_id ON TABLE flight_recorder_terminal_output ",
    "DEFINE FIELD OVERWRITE ts_utc ON TABLE flight_recorder_terminal_output ",
    "DEFINE FIELD OVERWRITE stdout_redacted ON TABLE flight_recorder_terminal_output ",
    "DEFINE FIELD OVERWRITE stderr_redacted ON TABLE flight_recorder_terminal_output ",
    "DEFINE INDEX OVERWRITE idx_flight_recorder_terminal_output_ts_utc ON TABLE flight_recorder_terminal_output ",
    "DEFINE TABLE OVERWRITE flight_recorder_tool_payloads ",
    "DEFINE FIELD OVERWRITE tool_call_id ON TABLE flight_recorder_tool_payloads ",
    "DEFINE FIELD OVERWRITE payload_kind ON TABLE flight_recorder_tool_payloads ",
    "DEFINE FIELD OVERWRITE ts_utc ON TABLE flight_recorder_tool_payloads ",
    "DEFINE FIELD OVERWRITE artifact_path ON TABLE flight_recorder_tool_payloads ",
    "DEFINE FIELD OVERWRITE payload ON TABLE flight_recorder_tool_payloads ",
    "DEFINE FIELD OVERWRITE payload_sha256 ON TABLE flight_recorder_tool_payloads ",
    "DEFINE INDEX OVERWRITE idx_flight_recorder_tool_payloads_ts_utc ON TABLE flight_recorder_tool_payloads ",
    "DEFINE INDEX OVERWRITE uq_flight_recorder_tool_payloads_call ON TABLE flight_recorder_tool_payloads ",
    // The proof of the secret with which the app signs its two recorder logins in, made new at each start.
    "DEFINE TABLE OVERWRITE flight_recorder_access_config ",
    "DEFINE FIELD OVERWRITE key_version ON TABLE flight_recorder_access_config ",
    "DEFINE FIELD OVERWRITE verifier ON TABLE flight_recorder_access_config ",
    "DEFINE FIELD OVERWRITE not_after ON TABLE flight_recorder_access_config ",
    // The role mailbox and the log of the spec sessions, kept by the app itself (MT-225).
    "DEFINE TABLE OVERWRITE role_mailbox_body_artifacts ",
    "DEFINE FIELD OVERWRITE body_sha256 ON TABLE role_mailbox_body_artifacts ",
    "DEFINE FIELD OVERWRITE artifact_id ON TABLE role_mailbox_body_artifacts ",
    "DEFINE FIELD OVERWRITE path ON TABLE role_mailbox_body_artifacts ",
    "DEFINE TABLE OVERWRITE role_mailbox_threads ",
    "DEFINE FIELD OVERWRITE thread_id ON TABLE role_mailbox_threads ",
    "DEFINE FIELD OVERWRITE created_at ON TABLE role_mailbox_threads ",
    "DEFINE FIELD OVERWRITE closed_at ON TABLE role_mailbox_threads ",
    "DEFINE FIELD OVERWRITE participants ON TABLE role_mailbox_threads ",
    "DEFINE FIELD OVERWRITE context_spec_id ON TABLE role_mailbox_threads ",
    "DEFINE FIELD OVERWRITE context_work_packet_id ON TABLE role_mailbox_threads ",
    "DEFINE FIELD OVERWRITE context_task_board_id ON TABLE role_mailbox_threads ",
    "DEFINE FIELD OVERWRITE context_project_id ON TABLE role_mailbox_threads ",
    "DEFINE FIELD OVERWRITE context_governance_mode ON TABLE role_mailbox_threads ",
    "DEFINE FIELD OVERWRITE subject_redacted ON TABLE role_mailbox_threads ",
    "DEFINE FIELD OVERWRITE subject_sha256 ON TABLE role_mailbox_threads ",
    "DEFINE TABLE OVERWRITE role_mailbox_messages ",
    "DEFINE FIELD OVERWRITE message_id ON TABLE role_mailbox_messages ",
    "DEFINE FIELD OVERWRITE thread_id ON TABLE role_mailbox_messages ",
    "DEFINE FIELD OVERWRITE created_at ON TABLE role_mailbox_messages ",
    "DEFINE FIELD OVERWRITE from_role ON TABLE role_mailbox_messages ",
    "DEFINE FIELD OVERWRITE to_roles ON TABLE role_mailbox_messages ",
    "DEFINE FIELD OVERWRITE message_type ON TABLE role_mailbox_messages ",
    "DEFINE FIELD OVERWRITE body_ref ON TABLE role_mailbox_messages ",
    "DEFINE FIELD OVERWRITE body_sha256 ON TABLE role_mailbox_messages ",
    "DEFINE FIELD OVERWRITE attachments ON TABLE role_mailbox_messages ",
    "DEFINE FIELD OVERWRITE relates_to_message_id ON TABLE role_mailbox_messages ",
    "DEFINE FIELD OVERWRITE transcription_links ON TABLE role_mailbox_messages ",
    "DEFINE FIELD OVERWRITE idempotency_key ON TABLE role_mailbox_messages ",
    "DEFINE FIELD OVERWRITE context_spec_id ON TABLE role_mailbox_messages ",
    "DEFINE FIELD OVERWRITE context_work_packet_id ON TABLE role_mailbox_messages ",
    "DEFINE FIELD OVERWRITE context_task_board_id ON TABLE role_mailbox_messages ",
    "DEFINE FIELD OVERWRITE context_project_id ON TABLE role_mailbox_messages ",
    "DEFINE FIELD OVERWRITE context_governance_mode ON TABLE role_mailbox_messages ",
    "DEFINE INDEX OVERWRITE uq_role_mailbox_messages_idempotency_key ON TABLE role_mailbox_messages ",
    "DEFINE INDEX OVERWRITE idx_role_mailbox_messages_thread ON TABLE role_mailbox_messages ",
    "DEFINE INDEX OVERWRITE idx_role_mailbox_messages_created_at ON TABLE role_mailbox_messages ",
    "DEFINE TABLE OVERWRITE spec_session_log_entries ",
    "DEFINE FIELD OVERWRITE entry_id ON TABLE spec_session_log_entries ",
    "DEFINE FIELD OVERWRITE spec_id ON TABLE spec_session_log_entries ",
    "DEFINE FIELD OVERWRITE task_board_id ON TABLE spec_session_log_entries ",
    "DEFINE FIELD OVERWRITE work_packet_id ON TABLE spec_session_log_entries ",
    "DEFINE FIELD OVERWRITE event_type ON TABLE spec_session_log_entries ",
    "DEFINE FIELD OVERWRITE governance_mode ON TABLE spec_session_log_entries ",
    "DEFINE FIELD OVERWRITE actor ON TABLE spec_session_log_entries ",
    "DEFINE FIELD OVERWRITE timestamp ON TABLE spec_session_log_entries ",
    "DEFINE FIELD OVERWRITE summary ON TABLE spec_session_log_entries ",
    "DEFINE FIELD OVERWRITE linked_artifacts ON TABLE spec_session_log_entries ",
    "DEFINE INDEX OVERWRITE idx_spec_session_log_entries_spec ON TABLE spec_session_log_entries ",
    // The login that adds rows to the recorder and the one that removes old rows.
    "DEFINE ACCESS OVERWRITE flight_recorder_writer ",
    "DEFINE ACCESS OVERWRITE flight_recorder_purge ",
];

fn declaration(source: &'static str, header: &'static str) -> &'static str {
    let spans = canonical_upgrade_spans(source, &[header]);
    let (&start, &end) = spans.first_key_value().expect("a declaration of revision 173");
    &source[start..end]
}

fn model_lane_source() -> &'static str {
    include_str!("model_lane_schema.surql")
}

/// What revision 173 changes: what is new first, then the declarations that change, then the rows.
pub(super) fn upgrade_statements(production: bool) -> String {
    let changed = CHANGED.iter().map(|(header, _)| *header)
        .chain(CHANGED_GRANT_FUNCTIONS)
        .chain(FIRST_CHANGED.iter().copied());
    let model_lane = CHANGED_MODEL_LANE.iter().filter(|_| production)
        .map(|(header, _)| declaration(model_lane_source(), *header));
    ADDED.iter().copied()
        .chain(changed)
        .map(|header| declaration(SCHEMA, header))
        .chain(model_lane)
        .map(|statement| format!("{statement}\n"))
        .chain([CLAIM_GENERATION_BACKFILL.to_owned()])
        .collect()
}

pub(super) fn receipt_pins(production: bool) -> (&'static str, &'static str, &'static str) {
    if production {
        (PRODUCTION_SOURCE, PRODUCTION_GENERATED, PRODUCTION_CATALOG.0)
    } else {
        (SCHEMA_LINEAGE_SHA256, BASE_GENERATED, BASE_CATALOG.0)
    }
}

pub(super) fn recognizes(state: &SchemaState, production: bool, config: &SurrealStorageConfig) -> bool {
    let (source, generated, info) = receipt_pins(production);
    state.version == SCHEMA_VERSION
        && state.revision == REVISION
        && state.target_revision == REVISION
        && state.namespace == config.namespace()
        && state.database == config.database()
        && state.source_manifest_sha256 == source
        && state.generated_surql_sha256 == generated
        && match state.apply_state.as_str() {
            "complete" => state.info_fingerprint_sha256 == info,
            "schema_applied" => state.info_fingerprint_sha256 == PENDING_SCHEMA_INFO_SHA256,
            _ => false,
        }
}

pub(super) fn matches_observed_catalog(observed: &ObservedSchema, production: bool) -> bool {
    let (info, tables, fields, indexes) = if production { PRODUCTION_CATALOG } else { BASE_CATALOG };
    observed.info_fingerprint_sha256 == info
        && observed.tables_defined == tables
        && observed.fields_defined == fields
        && observed.indexes_defined == indexes
}

#[cfg(test)]
fn restore(source: &'static str, (header, fragments): &Change) -> (&'static str, String) {
    let current = declaration(source, *header);
    let previous = fragments.iter().fold(current.to_owned(), |text, (new, old)| {
        assert_eq!(text.matches(new).count(), 1, "the text of revision 173 is there once: {header}");
        text.replacen(new, old, 1)
    });
    (current, previous)
}

/// Each declaration that revision 173 changes: its text now and its text in revision 172.
#[cfg(test)]
fn changes() -> impl Iterator<Item = (&'static str, String)> {
    let former = |header: &'static str| revision171::previous_declaration(header).expect("the text of revision 171");
    CHANGED.iter().map(|change| restore(SCHEMA, change))
        .chain(CHANGED_GRANT_FUNCTIONS.into_iter().map(move |header| {
            const END: &str = "    RETURN array::len($grants) > 0;\n";
            let previous = former(header);
            assert_eq!(previous.matches(END).count(), 1, "the place of the diagnostics branch: {header}");
            let guarded = format!("{}{END}", revision171::DIAGNOSTICS_ACCESS_GUARD);
            (declaration(SCHEMA, header), previous.replacen(END, &guarded, 1))
        }))
        .chain(FIRST_CHANGED.iter().map(move |header| (declaration(SCHEMA, *header), former(*header))))
}

#[cfg(test)]
pub(super) fn previous_function(name: &str) -> String {
    let current = schema_function_definition(name);
    changes().find(|(text, _)| *text == current).expect("a function that revision 173 changes").1
}

#[cfg(test)]
pub(super) fn restore_shared_schema(source: String) -> String {
    let source = ADDED.iter().fold(source, |source, header| {
        source.replacen(&format!("{}\n\n", declaration(SCHEMA, *header)), "", 1)
    });
    changes().fold(source, |source, (current, previous)| source.replacen(current, &previous, 1))
}

#[cfg(test)]
pub(super) fn restore_production_sources(sources: &mut [(&str, String)]) {
    let (_, source) = sources.iter_mut().find(|(name, _)| *name == "model_lane").expect("the model lane module");
    for change in CHANGED_MODEL_LANE {
        let (current, previous) = restore(model_lane_source(), change);
        *source = source.replacen(current, &previous, 1);
    }
}
