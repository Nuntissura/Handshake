use super::*;

pub(super) const REVISION: i64 = 171;
const BASE_GENERATED: &str = "ec2a2552e0abd613ef53f814b07e65673b167f58afb0f04ade1f50cb0885d651";
const PRODUCTION_GENERATED: &str = "a1af8b9349d6942e3d8b027382a7815fa166effb192f88fd37b6fe9708b68e5e";
const PRODUCTION_SOURCE: &str = "f8f592f0a32d63cad7732a3e2b6b6fb1af8bfc554d7a38de453bb1e8ba546458";
const BASE_CATALOG: (&str, usize, usize, usize) =
    ("bc7689225f3aa12a34032293dcd0811bfa92230d71b4f2cebd06f5c075bf7118", 311, 3987, 859);
const PRODUCTION_CATALOG: (&str, usize, usize, usize) =
    ("ad68e0eb25d5a8e3c4b97c9cc48c100823239d73881d29cf702616c18862e41f", 339, 4570, 936);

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

const SHARED_BLOCK_BEGIN: &str = "-- WP012_REVISION_172_BEGIN\n";
const SHARED_BLOCK_END: &str = "-- WP012_REVISION_172_END\n\n";
const MODEL_LANE_RECEIPT_HEADER: &str = "DEFINE FUNCTION OVERWRITE fn::wp012_model_lane_receipt(";
const KERNEL_LEDGER_TABLE_HEADER: &str = "DEFINE TABLE OVERWRITE kernel_event_ledger ";
const MODEL_LANE_SOURCE: &str = "model_lane";
const KNOWLEDGE_ENTITY_IDENTITY_INDEX: &str =
    "DEFINE INDEX OVERWRITE uq_knowledge_entities_identity ON TABLE knowledge_entities ";
const KNOWLEDGE_ENTITY_DUPLICATE_PREFLIGHT: &str = "\
LET $dups = (SELECT workspace_id, entity_kind, entity_key, count() AS c FROM knowledge_entities GROUP BY workspace_id, entity_kind, entity_key);\n\
IF array::len(array::filter($dups, |$d| $d.c > 1)) > 0 { THROW 'HSK-SCHEMA-172-KNOWLEDGE-ENTITY-DUPLICATE'; };\n";

enum Inverse {
    Previous(&'static str),
    Fragments(&'static [(&'static str, &'static str)]),
    Added,
}

const PRODUCTION_DECLARATIONS: &[(&str, &str, &[(&str, Inverse)])] = &[
    (MODEL_REGISTRY_SOURCE, include_str!("model_registry_schema.surql"), MODEL_REGISTRY_DECLARATIONS),
    ("loom_search", include_str!("loom_search_schema.surql"), LOOM_SEARCH_DECLARATIONS),
    ("user_manual_knowledge", include_str!("user_manual_knowledge_schema.surql"), USER_MANUAL_DECLARATIONS),
    (MODEL_LANE_SOURCE, include_str!("model_lane_schema.surql"), MODEL_LANE_DECLARATIONS),
    ("cloud_model_lane_state", super::super::cloud_model_lane::SCHEMA_STATE, CLOUD_MODEL_LANE_STATE_DECLARATIONS),
    (CLOUD_MODEL_LANE_SOURCE, include_str!("cloud_model_lane_schema.surql"), CLOUD_MODEL_LANE_DECLARATIONS),
    (PALMISTRY_NAME, include_str!("palmistry_schema.surql"), PALMISTRY_DECLARATIONS),
    ("workspace_settings", include_str!("workspace_settings_schema.surql"), WORKSPACE_SETTINGS_DECLARATIONS),
];

const PALMISTRY_NAME: &str = "palmistry";
/// MT-172: the registration of a running crash watcher.
const PALMISTRY_DECLARATIONS: &[(&str, Inverse)] = &[
    (
        "DEFINE TABLE OVERWRITE palmistry_watcher_custodian ",
        Inverse::Fragments(&[(
            "FOR create WHERE fn::wp012_palmistry_registration_custodian($this) FOR update, delete NONE;",
            "FOR create, update, delete NONE;",
        ), (" OR fn::wp012_palmistry_earlier_custodian($this)", "")]),
    ),
    // MT-172: the person reads the watcher of an earlier login after its proven end, and can retire its verifier once.
    (
        "DEFINE TABLE OVERWRITE palmistry_durable_verifier ",
        Inverse::Fragments(&[
            (" OR fn::wp012_palmistry_earlier_verifier($this)", ""),
            ("FOR update WHERE fn::wp012_palmistry_verifier_retirement($this) FOR delete NONE;", "FOR update, delete NONE;"),
        ]),
    ),
    (
        "DEFINE FIELD OVERWRITE retired_at ON TABLE palmistry_durable_verifier ",
        Inverse::Previous("DEFINE FIELD OVERWRITE retired_at ON TABLE palmistry_durable_verifier TYPE option<datetime>;"),
    ),
    (
        "DEFINE FIELD OVERWRITE created_at ON TABLE palmistry_durable_verifier ",
        Inverse::Previous("DEFINE FIELD OVERWRITE created_at ON TABLE palmistry_durable_verifier TYPE datetime DEFAULT time::now();"),
    ),
    ("DEFINE INDEX OVERWRITE palmistry_watcher_adoption_process_unique ON TABLE palmistry_watcher_adoption ", Inverse::Added),
    ("DEFINE FUNCTION OVERWRITE fn::wp012_palmistry_registration_signin_scope(", Inverse::Added),
    ("DEFINE ACCESS OVERWRITE palmistry_watcher_admission ", Inverse::Fragments(PALMISTRY_SIGNIN)),
    ("DEFINE ACCESS OVERWRITE palmistry_watcher_permit_installer ", Inverse::Fragments(PALMISTRY_SIGNIN)),
    (
        "DEFINE FUNCTION OVERWRITE fn::wp012_palmistry_admission_permit_current(",
        Inverse::Fragments(&[(
            r#"        OR ($permit.purpose = 'adopt' AND $permit.grant_version != $permit.authority_grant_id.grant_version)
        OR ($permit.purpose = 'register' AND $permit.grant_version != 1) OR $permit.purpose NOT IN ['adopt', 'register'] { RETURN false; };"#,
            "        OR $permit.grant_version != $permit.authority_grant_id.grant_version { RETURN false; };",
        ), (
            "(IF $permit.purpose = 'register' { fn::wp012_palmistry_registration_scope($permit) } ELSE { fn::wp012_palmistry_watcher_record($permit) });",
            "fn::wp012_palmistry_watcher_record($permit);",
        )]),
    ),
    (
        "DEFINE FUNCTION OVERWRITE fn::wp012_palmistry_admission_install(",
        Inverse::Fragments(&[("$permit.purpose IN ['adopt', 'register']", "$permit.purpose = 'adopt'")]),
    ),
    (
        "DEFINE TABLE OVERWRITE palmistry_watcher_operation_permit ",
        Inverse::Fragments(&[("\n        OR (purpose = 'register' AND fn::wp012_palmistry_registration_scope($this))", "")]),
    ),
];
const PALMISTRY_SIGNIN: &[(&str, &str)] = &[(
    "(IF $purpose = 'register' { fn::wp012_palmistry_registration_signin_scope(id, $scope, $parent, $grant) } ELSE { fn::wp012_palmistry_admission_signin_scope(id, $scope, $resource, $parent, $grant) })",
    "fn::wp012_palmistry_admission_signin_scope(id, $scope, $resource, $parent, $grant)",
)];

// DX-172-WS-SETTINGS-AUTHORITY-02 (WP012-P2-AUTH-R2-007): upgraded stores receive the record-user
// tuple permissions and READONLY tuple/workspace fields of workspace_settings_authority.
const WORKSPACE_SETTINGS_DECLARATIONS: &[(&str, Inverse)] = &[
    (
        "DEFINE TABLE OVERWRITE workspace_settings_authority ",
        Inverse::Previous("DEFINE TABLE OVERWRITE workspace_settings_authority SCHEMAFULL PERMISSIONS NONE;"),
    ),
    (
        "DEFINE FIELD OVERWRITE owner_account_id ON TABLE workspace_settings_authority ",
        Inverse::Previous("DEFINE FIELD OVERWRITE owner_account_id ON TABLE workspace_settings_authority TYPE string ASSERT string::len($value) > 0;"),
    ),
    (
        "DEFINE FIELD OVERWRITE actor_principal_id ON TABLE workspace_settings_authority ",
        Inverse::Previous("DEFINE FIELD OVERWRITE actor_principal_id ON TABLE workspace_settings_authority TYPE string ASSERT string::len($value) > 0;"),
    ),
    (
        "DEFINE FIELD OVERWRITE authenticated_session_id ON TABLE workspace_settings_authority ",
        Inverse::Previous("DEFINE FIELD OVERWRITE authenticated_session_id ON TABLE workspace_settings_authority TYPE string ASSERT string::len($value) > 0;"),
    ),
    (
        "DEFINE FIELD OVERWRITE access_space_id ON TABLE workspace_settings_authority ",
        Inverse::Previous("DEFINE FIELD OVERWRITE access_space_id ON TABLE workspace_settings_authority TYPE string ASSERT string::len($value) > 0;"),
    ),
    (
        "DEFINE FIELD OVERWRITE workspace_id ON TABLE workspace_settings_authority ",
        Inverse::Previous("DEFINE FIELD OVERWRITE workspace_id ON TABLE workspace_settings_authority TYPE string ASSERT string::len(string::trim($value)) > 0;"),
    ),
];

// DX-172-FN-ISOLATED-VARS-01: older cohorts already replay some current declarations.
// The revision 166 cohort (pre-routing and pre-Argus paths) re-emits the current model registry
// and its four cloud declarations; the pre-Argus cohort re-emits the shared PRE_ARGUS and
// revision 166 declarations. These shared receipts are in neither cohort.
const MODEL_REGISTRY_SOURCE: &str = "model_registry";
const CLOUD_MODEL_LANE_SOURCE: &str = "cloud_model_lane";
const MEMBER_PRIOR_SHARED_HEADERS: &[&str] = &[
    // MT-172: the read of the rows of an account, in neither of the two cohorts.
    "DEFINE FUNCTION OVERWRITE fn::mt154_account_row(",
    "DEFINE FUNCTION OVERWRITE fn::mt154_account_catalog_read(",
    "DEFINE FUNCTION OVERWRITE fn::mt154_account_receipt(",
    "DEFINE FUNCTION OVERWRITE fn::mt109_has_grant(",
    "DEFINE FUNCTION OVERWRITE fn::mt109_has_workspace_access(",
    "DEFINE FUNCTION OVERWRITE fn::mt109_ledger_access(",
    "DEFINE FUNCTION OVERWRITE fn::wp012_model_lane_crdt_lease_receipt(",
    "DEFINE FUNCTION OVERWRITE fn::wp012_model_lane_proposal_receipt(",
    "DEFINE FUNCTION OVERWRITE fn::wp012_model_lane_crdt_receipt(",
    // DX-172-STRING-JOIN-01: neither the pre-Argus nor the pre-member cohort replays these.
    "DEFINE FIELD OVERWRITE proposal_id ON TABLE knowledge_crdt_ai_edit_proposals ",
    "DEFINE FIELD OVERWRITE proposal_identity_key ON TABLE knowledge_crdt_ai_edit_proposals ",
    // DX-172 dbg-13: account-scoped proposal links no longer use a record-user record::exists().
    "DEFINE FIELD OVERWRITE recorded_event_id ON TABLE knowledge_crdt_ai_edit_proposals ",
    "DEFINE FIELD OVERWRITE decided_event_id ON TABLE knowledge_crdt_ai_edit_proposals ",
    "DEFINE FIELD OVERWRITE promotion_requested_event_id ON TABLE knowledge_crdt_ai_edit_proposals ",
    "DEFINE FIELD OVERWRITE promotion_accepted_event_id ON TABLE knowledge_crdt_ai_edit_proposals ",
    // MT-172: the workspace delete and the document delete, neither in the pre-Argus nor in the pre-member cohort.
    "DEFINE FUNCTION OVERWRITE fn::mt120_workspace_delete(",
    "DEFINE FUNCTION OVERWRITE fn::mt120_document_delete(",
    // Revision 173: the pictures of a canvas card, the index that the document delete names, the receipts of MT-208 and the claim number and the owner of MT-207; in neither of the two cohorts.
    "DEFINE FIELD OVERWRITE atelier_refs ON TABLE loom_canvas_placements ",
    "DEFINE INDEX OVERWRITE idx_knowledge_sources_rich_document ON TABLE knowledge_sources ",
    "DEFINE FUNCTION OVERWRITE fn::mt154_workflow_event(",
    "DEFINE FUNCTION OVERWRITE fn::mt154_workspace_event(",
    "DEFINE FIELD OVERWRITE claim_generation ON TABLE kernel_micro_task_job ",
    "DEFINE FIELD OVERWRITE owner_account_id ON TABLE kernel_micro_task_job ",
    "DEFINE FIELD OVERWRITE actor_principal_id ON TABLE kernel_micro_task_job ",
    "DEFINE FIELD OVERWRITE access_space_id ON TABLE kernel_micro_task_job ",
    "DEFINE FIELD OVERWRITE workspace_id ON TABLE kernel_micro_task_job ",
    // MT-172: the two receipt links of a repair entry, in neither of the two cohorts.
    "DEFINE FIELD OVERWRITE receipt_id ON TABLE knowledge_ingestion_repair_queue ",
    "DEFINE FIELD OVERWRITE resolved_receipt_id ON TABLE knowledge_ingestion_repair_queue ",
    // MT-172: the two delete rules with the ordinary right first, in neither of the two cohorts.
    "DEFINE TABLE OVERWRITE loom_canvas_placements ",
    "DEFINE TABLE OVERWRITE stage_capture_artifacts ",
    // MT-154: no older cohort replays the table of the claims.
    "DEFINE TABLE OVERWRITE knowledge_agent_worktree_claims ",
    // MT-064: no older cohort replays the table of the proposals.
    "DEFINE TABLE OVERWRITE fems_memory_proposals ",
    // No older cohort replays the versions of a note.
    "DEFINE TABLE OVERWRITE knowledge_rich_document_versions ",
    // MT-168: no older cohort replays these (the pre-Argus cohort replays the two session functions).
    "DEFINE INDEX OVERWRITE resource_grants_resource_idx ON TABLE resource_grants ",
    "DEFINE FUNCTION OVERWRITE fn::mt109_source_read(",
    "DEFINE FUNCTION OVERWRITE fn::mt120_document_access(",
    "DEFINE FUNCTION OVERWRITE fn::mt120_loom_block_access(",
    "DEFINE TABLE OVERWRITE knowledge_entities ",
    "DEFINE FUNCTION OVERWRITE fn::mt120_entity_read(",
    "DEFINE FUNCTION OVERWRITE fn::mt120_edge_read(",
    "DEFINE FUNCTION OVERWRITE fn::mt120_entity_write(",
    "DEFINE FUNCTION OVERWRITE fn::mt120_edge_write(",
    // MT-171: no older cohort replays the per-owner indexes and the two fields of the import source.
    "DEFINE INDEX OVERWRITE uq_atelier_media_asset_1 ON TABLE atelier_media_asset ",
    "DEFINE INDEX OVERWRITE uq_atelier_transcript_artifact_1 ON TABLE atelier_transcript_artifact ",
    "DEFINE INDEX OVERWRITE uq_atelier_caption_artifact_1 ON TABLE atelier_caption_artifact ",
    "DEFINE INDEX OVERWRITE uq_atelier_sourcing_spec_1 ON TABLE atelier_sourcing_spec ",
    "DEFINE INDEX OVERWRITE uq_atelier_media_probe_report_1 ON TABLE atelier_media_probe_report ",
    "DEFINE INDEX OVERWRITE uq_atelier_image_import_request_1 ON TABLE atelier_image_import_request ",
    "DEFINE INDEX OVERWRITE uq_atelier_comfy_workflow_spec_kind_version ON TABLE atelier_comfy_workflow_spec ",
    "DEFINE INDEX OVERWRITE uq_atelier_comfy_workflow_spec_hash ON TABLE atelier_comfy_workflow_spec ",
    "DEFINE FIELD OVERWRITE source_kind ON TABLE atelier_image_import_request ",
    "DEFINE FIELD OVERWRITE capability_grant_ref ON TABLE atelier_image_import_request ",
    // No older cohort replays the layouts.
    "DEFINE TABLE OVERWRITE knowledge_workbench_layout_states ",
    "DEFINE FIELD OVERWRITE workspace_id ON TABLE knowledge_workbench_layout_states ",
    "DEFINE FIELD OVERWRITE layout_state ON TABLE knowledge_workbench_layout_states ",
    "DEFINE INDEX OVERWRITE pk_knowledge_workbench_layout_states ON TABLE knowledge_workbench_layout_states ",
];
// Pre-member (revision 165) stores replay neither the PRE_ARGUS shared cohort nor the revision
// 166 registry cohort, so these changed declarations are re-emitted explicitly on that path.
const PRE_MEMBER_SHARED_HEADERS: &[&str] = &[
    "DEFINE TABLE OVERWRITE documents ",
    "DEFINE FIELD OVERWRITE workspace_id ON TABLE documents ",
    "DEFINE TABLE OVERWRITE blocks ",
    "DEFINE FIELD OVERWRITE document_id ON TABLE blocks ",
    "DEFINE FIELD OVERWRITE created_at ON TABLE blocks ",
    "DEFINE FIELD OVERWRITE updated_at ON TABLE blocks ",
    "DEFINE FUNCTION OVERWRITE fn::wp012_engine_profile_session(",
    "DEFINE TABLE OVERWRITE model_sessions ",
    "DEFINE EVENT OVERWRITE engine_profile_session_origin_guard ON TABLE model_sessions\n",
    "DEFINE FUNCTION OVERWRITE fn::wp012_navigation_receipt_semantics(",
    "DEFINE FIELD OVERWRITE navigation_semantic_input ON TABLE kernel_event_ledger ",
    "DEFINE TABLE OVERWRITE kernel_process_lifecycle ",
    "DEFINE TABLE OVERWRITE fems_memory_packs ",
    "DEFINE FIELD OVERWRITE pack ON TABLE fems_memory_packs ",
    "DEFINE FIELD OVERWRITE pack.* ON TABLE fems_memory_packs ",
    "DEFINE FIELD OVERWRITE navigation_memory_pack_id ON TABLE fems_memory_packs ",
    "DEFINE FIELD OVERWRITE navigation_memory_pack_hash ON TABLE fems_memory_packs ",
    "DEFINE FIELD OVERWRITE navigation_memory_source_membership ON TABLE fems_memory_packs ",
    "DEFINE FIELD OVERWRITE navigation_memory_source_membership.*.* ON TABLE fems_memory_packs ",
    "DEFINE FUNCTION OVERWRITE fn::wp012_api_receipt(",
    "DEFINE FUNCTION OVERWRITE fn::wp012_search_contributors(",
    "DEFINE FUNCTION OVERWRITE fn::wp012_search_evidence(",
    "DEFINE FUNCTION OVERWRITE fn::wp012_model_lane_role_ledger_read(",
    "DEFINE FUNCTION OVERWRITE fn::wp012_artifact_workspace_create(",
    "DEFINE FUNCTION OVERWRITE fn::wp012_artifact_publication_full_read(",
    "DEFINE FUNCTION OVERWRITE fn::mt109_session_row_live(",
    "DEFINE FUNCTION OVERWRITE fn::mt109_session_lineage_live(",
    "DEFINE FUNCTION OVERWRITE fn::wp012_artifact_resource_read(",
    "DEFINE FUNCTION OVERWRITE fn::wp012_artifact_publication_association(",
    "DEFINE FUNCTION OVERWRITE fn::wp012_artifact_publication_create(",
    "DEFINE FUNCTION OVERWRITE fn::wp012_artifact_publication_read(",
    "DEFINE TABLE OVERWRITE artifact_publication ",
    "DEFINE FIELD OVERWRITE manifest_json ON TABLE artifact_publication ",
];

/// Current text of the DX-172-FN-ISOLATED-VARS-01 declarations that the pre-member path
/// (revision 165) does not otherwise replay: shared declarations and the model registry.
pub(super) fn pre_member_reemission(production: bool) -> String {
    let mut statements = String::new();
    for (start, end) in canonical_upgrade_spans(SCHEMA, PRE_MEMBER_SHARED_HEADERS) {
        statements.push_str(&SCHEMA[start..end]);
        statements.push('\n');
    }
    if production {
        let registry = include_str!("model_registry_schema.surql");
        for (start, end) in declaration_spans(registry, MODEL_REGISTRY_DECLARATIONS) {
            statements.push_str(&registry[start..end]);
            statements.push('\n');
        }
    }
    statements
}

pub(super) fn shared_block_span() -> (usize, usize) {
    let start = unique_offset(SCHEMA, SHARED_BLOCK_BEGIN).expect("revision 172 shared block begins");
    let end = unique_offset(SCHEMA, SHARED_BLOCK_END).expect("revision 172 shared block ends")
        + SHARED_BLOCK_END.len();
    (start, end)
}

pub(super) enum PriorUpgrade<'a> {
    /// The statements that the same upgrade has sent before.
    Sent(&'a str),
    ModelLane,
    MemberEnrollmentAndModelLane,
    /// As `MemberEnrollmentAndModelLane`, after the pre-Argus list, which has the crash watcher module too.
    PreArgus,
}

pub(super) fn upgrade_statements(production: bool, sent: &str) -> String {
    upgrade_statements_after(production, PriorUpgrade::Sent(sent))
}

pub(super) fn upgrade_statements_after(production: bool, prior: PriorUpgrade<'_>) -> String {
    let shared_headers: Vec<_> = SHARED_DECLARATIONS
        .iter()
        .filter_map(|(header, _)| match prior {
            PriorUpgrade::Sent(_) => Some(*header),
            PriorUpgrade::ModelLane if *header != MODEL_LANE_RECEIPT_HEADER && *header != KERNEL_LEDGER_TABLE_HEADER => Some(*header),
            PriorUpgrade::MemberEnrollmentAndModelLane | PriorUpgrade::PreArgus if MEMBER_PRIOR_SHARED_HEADERS.contains(header) => Some(*header),
            _ => None,
        })
        .collect();
    let mut shared_spans = canonical_upgrade_spans(SCHEMA, &shared_headers);
    let (block_start, block_end) = shared_block_span();
    assert!(
        shared_spans.range(block_start..block_end).next().is_none(),
        "revision 172 shared declaration is already in the marked block",
    );
    assert!(shared_spans.insert(block_start, block_end).is_none());

    // DX-172-FN-ISOLATED-VARS-01: the pre-routing cohort already replays revision 166's current
    // shared declarations; skip those statements instead of emitting them twice.
    let prior_shared = match prior {
        PriorUpgrade::ModelLane => super::revision166::upgrade_statements(production),
        PriorUpgrade::Sent(sent) => sent.to_owned(),
        _ => String::new(),
    };
    let prior_palmistry = if matches!(prior, PriorUpgrade::PreArgus) {
        super::pre_argus_current_upgrade_statements(production)
    } else {
        String::new()
    };
    let mut statements = String::new();
    for (start, end) in shared_spans {
        let statement = &SCHEMA[start..end];
        if prior_shared.contains(statement) {
            continue;
        }
        statements.push_str(statement);
        statements.push('\n');
    }
    if production {
        // Older cohorts replay revision 166's current cloud declarations and model registry.
        let prior_cloud = if matches!(prior, PriorUpgrade::Sent(_)) {
            String::new()
        } else {
            super::revision166::cloud_upgrade_statements(production)
        };
        for &(name, source, declarations) in PRODUCTION_DECLARATIONS {
            if (name == MODEL_LANE_SOURCE || name == MODEL_REGISTRY_SOURCE) && !matches!(prior, PriorUpgrade::Sent(_)) {
                continue;
            }
            for (start, end) in declaration_spans(source, declarations) {
                let statement = &source[start..end];
                if (name == CLOUD_MODEL_LANE_SOURCE && prior_cloud.contains(statement))
                    || (name == PALMISTRY_NAME && prior_palmistry.contains(statement))
                {
                    continue;
                }
                if statement.starts_with(KNOWLEDGE_ENTITY_IDENTITY_INDEX) {
                    statements.push_str(KNOWLEDGE_ENTITY_DUPLICATE_PREFLIGHT);
                }
                statements.push_str(statement);
                statements.push('\n');
            }
        }
    }
    statements.push_str(revision172::CLAIM_GENERATION_BACKFILL);
    statements
}

/// The text that revision 171 had for a shared declaration.
#[cfg(test)]
pub(super) fn previous_declaration(header: &str) -> Option<String> {
    let (_, inverse) = SHARED_DECLARATIONS.iter().find(|(candidate, _)| *candidate == header)?;
    match inverse {
        Inverse::Previous(previous) => Some((*previous).to_owned()),
        Inverse::Fragments(fragments) => {
            let (start, end) = canonical_upgrade_spans(SCHEMA, &[header]).into_iter().next()?;
            Some(fragments.iter().fold(SCHEMA[start..end].to_owned(), |mut text, &(from, to)| {
                assert!(unique_offset(&text, from).is_some(), "a fragment of revision 172: {header}");
                replace_once(&mut text, from, to);
                text
            }))
        }
        Inverse::Added => None,
    }
}

fn declaration_spans(source: &str, declarations: &[(&str, Inverse)]) -> BTreeMap<usize, usize> {
    let headers: Vec<_> = declarations.iter().map(|(header, _)| *header).collect();
    canonical_upgrade_spans(source, &headers)
}

pub(super) fn restore_shared_schema(mut source: String) -> String {
    let (start, end) = shared_block_span();
    replace_once(&mut source, &SCHEMA[start..end], "");
    let permit_fields_start = unique_offset(
        SCHEMA,
        "DEFINE FIELD OVERWRITE original ON TABLE member_enrollment_redemption_permits ",
    ).expect("revision 172 permit fields begin");
    let permit_fields_end = unique_offset(
        SCHEMA,
        "DEFINE FUNCTION OVERWRITE fn::wp012_member_revoke_read(",
    ).expect("revision 172 permit fields end");
    let permit_fields = &SCHEMA[permit_fields_start..permit_fields_end];
    if let Some(offset) = unique_offset(&source, permit_fields) {
        source.replace_range(offset..offset + permit_fields.len(), "");
        let previous_offset = unique_offset(
            &source,
            "DEFINE FIELD OVERWRITE phc ON TABLE member_enrollment_redemption_permits ",
        ).expect("revision 171 permit field position");
        source.insert_str(previous_offset, permit_fields);
    }
    restore_declarations(&mut source, SCHEMA, SHARED_DECLARATIONS);
    source
}

pub(super) fn restore_production_sources(sources: &mut [(&str, String)]) {
    for &(name, canonical, declarations) in PRODUCTION_DECLARATIONS {
        let mut matching = sources.iter_mut().filter(|(module, _)| *module == name);
        let (_, source) = matching.next().expect("revision 171 production source is present");
        assert!(matching.next().is_none(), "revision 171 production source duplicated: {name}");
        restore_declarations(source, canonical, declarations);
    }
}

fn restore_declarations(source: &mut String, canonical: &str, declarations: &[(&str, Inverse)]) {
    for (header, inverse) in declarations {
        let spans = canonical_upgrade_spans(canonical, &[*header]);
        let (&start, &end) = spans.first_key_value().expect("revision 172 declaration is present");
        let revised = &canonical[start..end];
        match inverse {
            Inverse::Previous(previous) => replace_once(source, revised, previous),
            Inverse::Fragments(fragments) => {
                let mut previous = revised.to_owned();
                for &(from, to) in *fragments {
                    assert!(unique_offset(&previous, from).is_some(),
                        "revision 172 fragment missing from declaration: {header}");
                    replace_once(&mut previous, from, to);
                }
                replace_once(source, revised, &previous);
            }
            Inverse::Added => {
                assert!(canonical[end..].starts_with("\n\n"),
                    "revision 172 inserted declaration delimiter changed: {header}");
                replace_once(source, &canonical[start..end + 2], "");
            }
        }
    }
}

fn replace_once(source: &mut String, current: &str, previous: &str) {
    if let Some(offset) = unique_offset(source, current) {
        source.replace_range(offset..offset + current.len(), previous);
    }
}

fn unique_offset(source: &str, fragment: &str) -> Option<usize> {
    let mut matches = source.match_indices(fragment);
    let offset = matches.next().map(|(offset, _)| offset);
    assert!(matches.next().is_none(), "revision 172 source span duplicated: {fragment}");
    offset
}

pub(super) const DIAGNOSTICS_ACCESS_GUARD: &str = r#"    IF $capability = 'diagnostics.read' AND $auth.principal_id.capability_profile_id = 'Operator' {
        RETURN fn::mt172_diagnostics_access($grants, $action);
    };
"#;

const SHARED_DECLARATIONS: &[(&str, Inverse)] = &[
    // Revision 173 adds these eight, and one line to the function after them.
    ("DEFINE FIELD OVERWRITE atelier_refs ON TABLE loom_canvas_placements ", Inverse::Added),
    ("DEFINE INDEX OVERWRITE idx_knowledge_sources_rich_document ON TABLE knowledge_sources ", Inverse::Added),
    ("DEFINE FUNCTION OVERWRITE fn::mt154_workflow_event(", Inverse::Added),
    ("DEFINE FIELD OVERWRITE claim_generation ON TABLE kernel_micro_task_job ", Inverse::Added),
    ("DEFINE FIELD OVERWRITE owner_account_id ON TABLE kernel_micro_task_job ", Inverse::Added),
    ("DEFINE FIELD OVERWRITE actor_principal_id ON TABLE kernel_micro_task_job ", Inverse::Added),
    ("DEFINE FIELD OVERWRITE access_space_id ON TABLE kernel_micro_task_job ", Inverse::Added),
    ("DEFINE FIELD OVERWRITE workspace_id ON TABLE kernel_micro_task_job ", Inverse::Added),
    ("DEFINE FUNCTION OVERWRITE fn::mt154_workspace_event(", Inverse::Fragments(&[revision172::WORKSPACE_EVENT_CHANGE])),
    // MT-172: a delegated login does not read the rows of an account, which ask for no grant; in neither of the two cohorts.
    (
        "DEFINE FUNCTION OVERWRITE fn::mt154_account_row(",
        Inverse::Previous(r#"DEFINE FUNCTION OVERWRITE fn::mt154_account_row($owner: option<record<local_accounts>>, $capability: string) {
    RETURN fn::mt109_live_session() AND $owner != NONE AND $owner = $auth.account_id
        AND (($auth.delegated_capabilities CONTAINS '*') OR ($auth.delegated_capabilities CONTAINS $capability))
        AND (($auth.principal_id.delegated_capabilities CONTAINS '*') OR ($auth.principal_id.delegated_capabilities CONTAINS $capability));
};"#),
    ),
    (
        "DEFINE FUNCTION OVERWRITE fn::mt154_account_catalog_read(",
        Inverse::Previous(r#"DEFINE FUNCTION OVERWRITE fn::mt154_account_catalog_read($owner: option<record<local_accounts>>) {
    RETURN fn::mt154_account_row($owner, 'fs.read')
        OR ($owner = NONE AND fn::mt109_live_session()
            AND (($auth.delegated_capabilities CONTAINS '*') OR ($auth.delegated_capabilities CONTAINS 'fs.read'))
            AND (($auth.principal_id.delegated_capabilities CONTAINS '*') OR ($auth.principal_id.delegated_capabilities CONTAINS 'fs.read')));
};"#),
    ),
    (
        "DEFINE FUNCTION OVERWRITE fn::mt154_account_receipt(",
        Inverse::Previous(r#"DEFINE FUNCTION OVERWRITE fn::mt154_account_receipt($resource: option<record<protected_resources>>, $session: option<record<authenticated_sessions>>, $capability: option<string>, $action: option<string>, $wsids: array<string>, $event: string, $source: string, $aggregate: string, $aggregate_id: string, $payload: object, $actor_kind: string, $actor_id: string, $write: bool) {
    IF !fn::mt109_live_session() OR $resource = NONE OR $session = NONE OR $capability = NONE OR $action = NONE
        OR array::len($wsids) != 0
        OR $session.account_id != $auth.account_id OR record::id($resource) != record::id($session.account_id)
        OR $actor_kind != $session.principal_id.actor_kind OR $actor_id != $session.principal_id.actor_id
        OR !fn::mt154_account_event($event, $source, $aggregate, $aggregate_id, $payload, $capability, $action) { RETURN false; };
    RETURN ($write AND $session = $auth.id
            AND (($auth.delegated_capabilities CONTAINS '*') OR ($auth.delegated_capabilities CONTAINS $capability))
            AND (($auth.principal_id.delegated_capabilities CONTAINS '*') OR ($auth.principal_id.delegated_capabilities CONTAINS $capability)))
        OR (!$write
            AND (($auth.delegated_capabilities CONTAINS '*') OR ($auth.delegated_capabilities CONTAINS 'fs.read'))
            AND (($auth.principal_id.delegated_capabilities CONTAINS '*') OR ($auth.principal_id.delegated_capabilities CONTAINS 'fs.read')));
};"#),
    ),
    // MT-172: the ordinary right first. The rule of the workspace delete reads the spans and the repair queue of the whole
    // store, and the removal of one card or one capture asked it first. OR gives the same answer in both orders.
    (
        "DEFINE TABLE OVERWRITE loom_canvas_placements ",
        Inverse::Fragments(&[(
            r#"FOR delete WHERE (fn::mt120_loom_block_access(record::id(canvas_block_id), record::id(workspace_id), 'update', 'fs.write') AND (fn::mt120_loom_block_access(record::id(placed_block_id), record::id(workspace_id), 'read', 'fs.read') OR (placed_block_id.source_rich_document_id != NONE AND record::id(placed_block_id.source_rich_document_id) = record::id(placed_block_id) AND fn::mt120_document_access(record::id(placed_block_id), record::id(workspace_id), 'read', 'fs.read'))) AND fn::mt154_stage_placement_delete(placement_id, record::id(placed_block_id), record::id(workspace_id), stage_provenance_key)) OR fn::mt120_workspace_delete(record::id(workspace_id));"#,
            r#"FOR delete WHERE fn::mt120_workspace_delete(record::id(workspace_id)) OR (fn::mt120_loom_block_access(record::id(canvas_block_id), record::id(workspace_id), 'update', 'fs.write') AND (fn::mt120_loom_block_access(record::id(placed_block_id), record::id(workspace_id), 'read', 'fs.read') OR (placed_block_id.source_rich_document_id != NONE AND record::id(placed_block_id.source_rich_document_id) = record::id(placed_block_id) AND fn::mt120_document_access(record::id(placed_block_id), record::id(workspace_id), 'read', 'fs.read'))) AND fn::mt154_stage_placement_delete(placement_id, record::id(placed_block_id), record::id(workspace_id), stage_provenance_key));"#,
        )]),
    ),
    (
        "DEFINE TABLE OVERWRITE stage_capture_artifacts ",
        Inverse::Fragments(&[(
            r#"FOR delete WHERE fn::mt109_has_workspace_access(record::id(workspace_id), 'delete', 'fs.write') OR fn::mt120_workspace_delete(record::id(workspace_id));"#,
            r#"FOR delete WHERE fn::mt120_workspace_delete(record::id(workspace_id)) OR fn::mt109_has_workspace_access(record::id(workspace_id), 'delete', 'fs.write');"#,
        )]),
    ),
    // MT-172: a repair entry goes with its receipt. UNSET updated the entry inside the cascade of a workspace, whose row was
    // already gone, and the whole delete failed. A receipt goes only with its source or workspace, and the entry with it.
    (
        "DEFINE FIELD OVERWRITE receipt_id ON TABLE knowledge_ingestion_repair_queue ",
        Inverse::Fragments(&[("ON DELETE CASCADE", "ON DELETE UNSET")]),
    ),
    (
        "DEFINE FIELD OVERWRITE resolved_receipt_id ON TABLE knowledge_ingestion_repair_queue ",
        Inverse::Fragments(&[("ON DELETE CASCADE", "ON DELETE UNSET")]),
    ),
    (
        "DEFINE TABLE OVERWRITE resource_grants ",
        Inverse::Fragments(&[(
            " OR fn::mt172_diagnostics_grant_create($this) OR fn::wp012_palmistry_registration_grant($this)",
            "",
        )]),
    ),
    (
        "DEFINE FUNCTION OVERWRITE fn::mt109_ledger_access(",
        Inverse::Fragments(&[(DIAGNOSTICS_ACCESS_GUARD, "")]),
    ),
    // MT-172: the right to reconcile an own watcher is enough to look at its admission, and the START of an adopted watcher
    // has one spelling of the adapter and complete scope and owner columns.
    (
        "DEFINE FUNCTION OVERWRITE fn::wp012_palmistry_watcher_read_grant(",
        Inverse::Fragments(&[("actions CONTAINS 'reconcile'", "actions CONTAINS 'read'")]),
    ),
    (
        "DEFINE FUNCTION OVERWRITE fn::wp012_palmistry_watcher_start(",
        Inverse::Fragments(&[("'palmistry_watcher'", "'palmistry-watcher'"), (r#"SELECT * FROM palmistry_watcher_custodian"#, r#"SELECT VALUE id FROM palmistry_watcher_custodian"#), (r#"AND (IF $write { fn::wp012_palmistry_watcher_record($row.metadata.palmistry_adoption_authority) AND fn::wp012_palmistry_admission_row($row, 'start') } ELSE { fn::wp012_palmistry_watcher_custodian($custodians[0]) OR fn::wp012_palmistry_earlier_custodian($custodians[0]) });"#, r#"AND (!$write OR (fn::wp012_palmistry_watcher_record($row.metadata.palmistry_adoption_authority) AND fn::wp012_palmistry_admission_row($row, 'start')));"#)]),
    ),
    // MT-172: only the login that registered a watcher reads and writes it, and the registration has its own narrow rules.
    (
        "DEFINE FUNCTION OVERWRITE fn::wp012_palmistry_watcher_custodian(",
        Inverse::Fragments(&[(r#" OR $row.authenticated_session_id != <string>record::id($auth.id)"#, "")]),
    ),
    (
        "DEFINE FUNCTION OVERWRITE fn::wp012_palmistry_watcher_read_custodian(",
        Inverse::Fragments(&[(r#" OR $row.authenticated_session_id != <string>record::id($auth.id)"#, "")]),
    ),
    (
        "DEFINE FUNCTION OVERWRITE fn::wp012_palmistry_watcher_read_verifier(",
        Inverse::Fragments(&[(r#"
        OR $row.authenticated_session_id != <string>record::id($auth.id)"#, "")]),
    ),
    (
        "DEFINE FUNCTION OVERWRITE fn::wp012_palmistry_watcher_verifier(",
        Inverse::Fragments(&[(r#"SELECT * FROM"#, r#"SELECT VALUE id FROM"#), (r#" AND fn::wp012_palmistry_watcher_custodian($custodians[0])"#, "")]),
    ),
    // MT-172: other receipts name a custodian without the process id that the next line converts.
    (
        "DEFINE FUNCTION OVERWRITE fn::wp012_palmistry_watcher_receipt(",
        Inverse::Fragments(&[("    IF $row.event_type != 'PALMISTRY_WATCHER_ADOPTED' { RETURN false; };\n", "")]),
    ),
    (
        "DEFINE TABLE OVERWRITE protected_resources ",
        Inverse::Fragments(&[(r#" OR fn::wp012_palmistry_registration_resource($this)"#, "")]),
    ),
    (
        "DEFINE FIELD OVERWRITE storage_locator_hash ON TABLE protected_resources ",
        Inverse::Fragments(&[(r#" OR fn::wp012_palmistry_registration_resource($this)"#, "")]),
    ),
    (
        "DEFINE FUNCTION OVERWRITE fn::wp012_palmistry_admission_row(",
        Inverse::Fragments(&[(
            r#"
            AND $row.owner_account_id = $permit.owner_account_id AND $row.actor_principal_id = $permit.actor_principal_id
            AND $row.authenticated_session_id = $permit.authenticated_session_id
            AND $row.access_space_id = $permit.access_space_id AND $row.workspace_id = $permit.workspace_id
            AND $row.owner_runtime_instance_id != NONE AND $row.owner_host_scope_id != NONE AND $row.owner_lease_schema_id != NONE
            AND $row.owner_lease_protocol != NONE AND $row.owner_lease_address != NONE AND $row.owner_lease_port != NONE
            AND $row.owner_runtime_instance_id = type::uuid($manifest.original_start.runtime_owner.runtime_instance_id)
            AND $row.owner_host_scope_id = $manifest.original_start.runtime_owner.host_scope_id
            AND $row.owner_lease_schema_id = $manifest.original_start.runtime_owner.lease_schema_id
            AND $row.owner_lease_protocol = $manifest.original_start.runtime_owner.lease_protocol
            AND $row.owner_lease_address = $manifest.original_start.runtime_owner.lease_address
            AND $row.owner_lease_port = $manifest.original_start.runtime_owner.lease_port"#,
            "",
        )]),
    ),
    // MT-154: the login that made a workspace claim reads it.
    (
        "DEFINE TABLE OVERWRITE knowledge_agent_worktree_claims ",
        Inverse::Previous("DEFINE TABLE OVERWRITE knowledge_agent_worktree_claims SCHEMAFULL PERMISSIONS NONE;"),
    ),
    // MT-064: a person reads back an own proposal.
    (
        "DEFINE TABLE OVERWRITE fems_memory_proposals ",
        Inverse::Fragments(&[(" OR fn::mt064_own_proposal_read(record::id(workspace_id), document_id, proposal.actor_id)", "")]),
    ),
    // Automatic saves of a note: the next one of the same login takes the place of the previous one.
    (
        "DEFINE TABLE OVERWRITE knowledge_rich_document_versions ",
        Inverse::Fragments(&[(
            "FOR delete WHERE automatic_since != NONE AND automatic_in_session_id = $auth.id AND doc_version > 1 AND doc_version < rich_document_id.doc_version AND rich_document_id.deleted_at = NONE AND fn::mt120_document_access(record::id(rich_document_id), record::id(rich_document_id.workspace_id), 'update', 'fs.write');",
            "FOR delete NONE;",
        )]),
    ),
    // The layout of the native app, one per person and workspace.
    (
        "DEFINE TABLE OVERWRITE knowledge_workbench_layout_states ",
        Inverse::Fragments(&[
            ("(principal_id = NONE OR principal_id = $auth.principal_id) AND ", ""),
            ("FOR create WHERE principal_id = $auth.principal_id AND ", "FOR create WHERE "),
            ("FOR update WHERE principal_id = $auth.principal_id AND ", "FOR update WHERE "),
        ]),
    ),
    (
        "DEFINE FIELD OVERWRITE workspace_id ON TABLE knowledge_workbench_layout_states ",
        Inverse::Fragments(&[(
            "(IF $this.principal_id = NONE { record::id($value) = record::id($this.id) } ELSE { [record::id($value), record::id($this.principal_id)] = record::id($this.id) })",
            "(record::id($value) = record::id($this.id))",
        )]),
    ),
    (
        "DEFINE FIELD OVERWRITE layout_state ON TABLE knowledge_workbench_layout_states ",
        Inverse::Fragments(&[(
            "ASSERT $value.schema_id IN ['hsk.native_worksurface_layout@1', 'hsk.workbench_layout_state@1'];",
            "ASSERT $value.schema_id = 'hsk.workbench_layout_state@1';",
        )]),
    ),
    (
        "DEFINE INDEX OVERWRITE pk_knowledge_workbench_layout_states ON TABLE knowledge_workbench_layout_states ",
        Inverse::Fragments(&[("FIELDS workspace_id;", "FIELDS workspace_id UNIQUE;")]),
    ),
    // MT-168: the delete of a workspace asks which artifacts hold a grant of anybody.
    ("DEFINE INDEX OVERWRITE resource_grants_resource_idx ON TABLE resource_grants ", Inverse::Added),
    // MT-171: a picture is unique per owner. Stored rows were unique by the hash alone, so none can collide.
    (
        "DEFINE INDEX OVERWRITE uq_atelier_media_asset_1 ON TABLE atelier_media_asset ",
        Inverse::Previous("DEFINE INDEX OVERWRITE uq_atelier_media_asset_1 ON TABLE atelier_media_asset FIELDS content_hash UNIQUE;"),
    ),
    // MT-171: these are unique per owner as well. Stored rows were unique without the owner, so none can collide.
    (
        "DEFINE INDEX OVERWRITE uq_atelier_transcript_artifact_1 ON TABLE atelier_transcript_artifact ",
        Inverse::Previous("DEFINE INDEX OVERWRITE uq_atelier_transcript_artifact_1 ON TABLE atelier_transcript_artifact FIELDS artifact_ref UNIQUE;"),
    ),
    (
        "DEFINE INDEX OVERWRITE uq_atelier_caption_artifact_1 ON TABLE atelier_caption_artifact ",
        Inverse::Previous("DEFINE INDEX OVERWRITE uq_atelier_caption_artifact_1 ON TABLE atelier_caption_artifact FIELDS artifact_ref UNIQUE;"),
    ),
    (
        "DEFINE INDEX OVERWRITE uq_atelier_sourcing_spec_1 ON TABLE atelier_sourcing_spec ",
        Inverse::Previous("DEFINE INDEX OVERWRITE uq_atelier_sourcing_spec_1 ON TABLE atelier_sourcing_spec FIELDS spec_hash UNIQUE;"),
    ),
    (
        "DEFINE INDEX OVERWRITE uq_atelier_media_probe_report_1 ON TABLE atelier_media_probe_report ",
        Inverse::Previous("DEFINE INDEX OVERWRITE uq_atelier_media_probe_report_1 ON TABLE atelier_media_probe_report FIELDS source_media_hash UNIQUE;"),
    ),
    (
        "DEFINE INDEX OVERWRITE uq_atelier_image_import_request_1 ON TABLE atelier_image_import_request ",
        Inverse::Previous("DEFINE INDEX OVERWRITE uq_atelier_image_import_request_1 ON TABLE atelier_image_import_request FIELDS idempotency_key UNIQUE;"),
    ),
    (
        "DEFINE INDEX OVERWRITE uq_atelier_comfy_workflow_spec_kind_version ON TABLE atelier_comfy_workflow_spec ",
        Inverse::Previous("DEFINE INDEX OVERWRITE uq_atelier_comfy_workflow_spec_kind_version ON TABLE atelier_comfy_workflow_spec FIELDS workflow_kind, spec_version UNIQUE;"),
    ),
    (
        "DEFINE INDEX OVERWRITE uq_atelier_comfy_workflow_spec_hash ON TABLE atelier_comfy_workflow_spec ",
        Inverse::Previous("DEFINE INDEX OVERWRITE uq_atelier_comfy_workflow_spec_hash ON TABLE atelier_comfy_workflow_spec FIELDS spec_hash UNIQUE;"),
    ),
    // MT-171: a picture can also come from a folder.
    (
        "DEFINE FIELD OVERWRITE source_kind ON TABLE atelier_image_import_request ",
        Inverse::Fragments(&[(" | 'folder'", "")]),
    ),
    (
        "DEFINE FIELD OVERWRITE capability_grant_ref ON TABLE atelier_image_import_request ",
        Inverse::Fragments(&[("IN ['clipboard', 'folder']", "= 'clipboard'")]),
    ),
    // MT-168: the record-user check functions fetch each record once and check each distinct evidence source once.
    (
        "DEFINE FUNCTION OVERWRITE fn::mt109_has_grant(",
        Inverse::Previous(r#"DEFINE FUNCTION OVERWRITE fn::mt109_has_grant($kind: string, $external: string, $action: string, $capability: string) {
    LET $live = fn::mt109_live_session();
    IF !$live { RETURN false; };
    IF !(($auth.delegated_capabilities CONTAINS '*') OR ($auth.delegated_capabilities CONTAINS $capability)) { RETURN false; };
    IF !(($auth.principal_id.delegated_capabilities CONTAINS '*') OR ($auth.principal_id.delegated_capabilities CONTAINS $capability)) { RETURN false; };
    LET $resource = (SELECT VALUE id FROM protected_resources
        WHERE resource_kind = $kind AND external_resource_id = $external LIMIT 1)[0];
    IF !($resource != NONE) { RETURN false; };
    IF !($resource.resource_kind = $kind) { RETURN false; };
    IF !($resource.external_resource_id = $external) { RETURN false; };
    IF !($resource.lifecycle_state = 'active') { RETURN false; };
    IF !($resource.created_by_principal_id.status = 'enabled') { RETURN false; };
    IF !($resource.owner_account_id = $auth.account_id) { RETURN false; };
    IF !($resource.access_space_id = $auth.access_space_id) { RETURN false; };
    LET $acct = $auth.account_id;
    LET $prin = $auth.principal_id;
    LET $space = $auth.access_space_id;
    LET $policy = $auth.policy_version;
    LET $chain = $auth.delegation_chain;
    LET $resource_policy = $resource.policy_version;
    LET $candidates = SELECT * FROM resource_grants
        WHERE account_id = $acct AND principal_id = $prin
          AND access_space_id = $space AND resource_id = $resource;
    LET $now = time::now();
    LET $grants = $candidates[WHERE status = 'active'
          AND revoked_at = NONE
          AND (expires_at = NONE OR expires_at > $now)
          AND $resource_policy <= policy_version
          AND policy_version <= $policy
          AND ($kind != 'reconciliation_queue' OR (principal_id.principal_kind = 'service_identity' AND principal_id.capability_profile_id = 'MT109Reconciler'))
          AND (actions CONTAINS $action)
          AND (capability_ids CONTAINS $capability)
          AND delegation_chain = $chain];
    RETURN array::len($grants) > 0;
};"#),
    ),
    (
        "DEFINE FUNCTION OVERWRITE fn::mt109_has_workspace_access(",
        Inverse::Previous(r#"DEFINE FUNCTION OVERWRITE fn::mt109_has_workspace_access($external: string, $action: string, $capability: string) {
    LET $live = fn::mt109_live_session();
    IF !$live { RETURN false; };
    IF !(($auth.delegated_capabilities CONTAINS '*') OR ($auth.delegated_capabilities CONTAINS $capability)) { RETURN false; };
    IF !(($auth.principal_id.delegated_capabilities CONTAINS '*') OR ($auth.principal_id.delegated_capabilities CONTAINS $capability)) { RETURN false; };
    LET $resource = (SELECT VALUE id FROM protected_resources
        WHERE resource_kind = 'workspace' AND external_resource_id = $external LIMIT 1)[0];
    IF !($resource != NONE) { RETURN false; };
    IF !($resource.resource_kind = 'workspace') { RETURN false; };
    IF !($resource.external_resource_id = $external) { RETURN false; };
    IF !($resource.lifecycle_state = 'active') { RETURN false; };
    IF !($resource.created_by_principal_id.status = 'enabled') { RETURN false; };
    IF !($resource.owner_account_id = $auth.account_id) { RETURN false; };
    IF !($resource.access_space_id = $auth.access_space_id) { RETURN false; };
    LET $acct = $auth.account_id;
    LET $prin = $auth.principal_id;
    LET $space = $auth.access_space_id;
    LET $policy = $auth.policy_version;
    LET $chain = $auth.delegation_chain;
    LET $resource_policy = $resource.policy_version;
    LET $candidates = SELECT * FROM resource_grants
        WHERE account_id = $acct AND principal_id = $prin
          AND access_space_id = $space AND resource_id = $resource;
    LET $now = time::now();
    LET $grants = $candidates[WHERE status = 'active'
          AND revoked_at = NONE
          AND (expires_at = NONE OR expires_at > $now)
          AND $resource_policy <= policy_version
          AND policy_version <= $policy
          AND (actions CONTAINS $action)
          AND (capability_ids CONTAINS $capability)
          AND delegation_chain = $chain];
    RETURN array::len($grants) > 0;
};"#),
    ),
    (
        "DEFINE FUNCTION OVERWRITE fn::mt109_source_read(",
        Inverse::Previous(r#"DEFINE FUNCTION OVERWRITE fn::mt109_source_read($kind: string, $external: string, $workspace: string, $parent_kind: string, $parent_external: string) {
    LET $source_grant = fn::mt109_has_grant($kind, $external, 'read', 'memory.propose')
        OR fn::mt109_has_grant($kind, $external, 'read', 'memory.read');
    IF !$source_grant { RETURN false; };
    LET $workspace_grant = fn::mt109_has_workspace_access($workspace, 'read', 'memory.read');
    IF !$workspace_grant { RETURN false; };
    LET $resource = (SELECT VALUE id FROM protected_resources
        WHERE resource_kind = $kind AND external_resource_id = $external LIMIT 1)[0];
    IF !($resource != NONE) { RETURN false; };
    IF !($resource.resource_kind = $kind) { RETURN false; };
    IF !($resource.external_resource_id = $external) { RETURN false; };
    IF !($resource.lifecycle_state = 'active') { RETURN false; };
    IF !($resource.owner_account_id = $auth.account_id) { RETURN false; };
    IF !($resource.access_space_id = $auth.access_space_id) { RETURN false; };
    IF !($resource.created_by_principal_id.status = 'enabled') { RETURN false; };
    LET $parent_resource = $resource.parent_resource_id;
    IF !($parent_resource.resource_kind = $parent_kind) { RETURN false; };
    IF !($parent_resource.external_resource_id = $parent_external) { RETURN false; };
    IF !($parent_resource.lifecycle_state = 'active') { RETURN false; };
    IF !($parent_resource.owner_account_id = $auth.account_id) { RETURN false; };
    IF !($parent_resource.access_space_id = $auth.access_space_id) { RETURN false; };
    IF !($parent_resource.created_by_principal_id.status = 'enabled') { RETURN false; };
    IF $parent_kind = 'workspace' {
        IF !($parent_external = $workspace) { RETURN false; };
    } ELSE {
        IF !($parent_kind IN ['knowledge_source', 'rich_document']) { RETURN false; };
        LET $grandparent_resource = $parent_resource.parent_resource_id;
        IF !($grandparent_resource.resource_kind = 'workspace') { RETURN false; };
        IF !($grandparent_resource.external_resource_id = $workspace) { RETURN false; };
        IF !($grandparent_resource.lifecycle_state = 'active') { RETURN false; };
        IF !($grandparent_resource.owner_account_id = $auth.account_id) { RETURN false; };
        IF !($grandparent_resource.access_space_id = $auth.access_space_id) { RETURN false; };
        IF !($grandparent_resource.created_by_principal_id.status = 'enabled') { RETURN false; };
    };
    LET $acct = $auth.account_id;
    LET $prin = $auth.principal_id;
    LET $space = $auth.access_space_id;
    LET $delegated = $auth.delegated_capabilities;
    LET $chain = $auth.delegation_chain;
    LET $candidates = SELECT * FROM resource_grants
        WHERE account_id = $acct AND principal_id = $prin
          AND access_space_id = $space AND resource_id = $resource;
    LET $now = time::now();
    LET $grants = $candidates[WHERE status = 'active'
          AND revoked_at = NONE
          AND (expires_at = NONE OR expires_at > $now)
          AND actions CONTAINS 'read'
          AND (capability_ids CONTAINS 'memory.propose' OR capability_ids CONTAINS 'memory.read')
          AND (($delegated CONTAINS '*') OR ($delegated CONTAINS 'memory.propose' AND capability_ids CONTAINS 'memory.propose') OR ($delegated CONTAINS 'memory.read' AND capability_ids CONTAINS 'memory.read'))
          AND delegation_chain = $chain];
    RETURN array::len($grants) > 0;
};"#),
    ),
    (
        "DEFINE FUNCTION OVERWRITE fn::mt120_document_access(",
        Inverse::Previous(r#"DEFINE FUNCTION OVERWRITE fn::mt120_document_access($document: string, $workspace: string, $action: string, $capability: string) {
    LET $live = fn::mt109_live_session();
    IF !$live { RETURN false; };
    IF !(($auth.delegated_capabilities CONTAINS '*') OR ($auth.delegated_capabilities CONTAINS $capability)) { RETURN false; };
    IF !(($auth.principal_id.delegated_capabilities CONTAINS '*') OR ($auth.principal_id.delegated_capabilities CONTAINS $capability)) { RETURN false; };
    LET $workspace_grant = fn::mt109_has_workspace_access($workspace, 'read', 'fs.read');
    IF !$workspace_grant { RETURN false; };
    LET $resource = (SELECT VALUE id FROM protected_resources
        WHERE resource_kind = 'rich_document' AND external_resource_id = $document LIMIT 1)[0];
    IF !($resource != NONE) { RETURN false; };
    IF !($resource.resource_kind = 'rich_document') { RETURN false; };
    IF !($resource.external_resource_id = $document) { RETURN false; };
    IF !($resource.lifecycle_state = 'active') { RETURN false; };
    IF !($resource.owner_account_id = $auth.account_id) { RETURN false; };
    IF !($resource.access_space_id = $auth.access_space_id) { RETURN false; };
    IF !($resource.created_by_principal_id.status = 'enabled') { RETURN false; };
    LET $parent_resource = $resource.parent_resource_id;
    IF !($parent_resource.resource_kind = 'workspace') { RETURN false; };
    IF !($parent_resource.external_resource_id = $workspace) { RETURN false; };
    IF !($parent_resource.lifecycle_state = 'active') { RETURN false; };
    IF !($parent_resource.owner_account_id = $auth.account_id) { RETURN false; };
    IF !($parent_resource.access_space_id = $auth.access_space_id) { RETURN false; };
    IF !($parent_resource.created_by_principal_id.status = 'enabled') { RETURN false; };
    LET $acct = $auth.account_id;
    LET $prin = $auth.principal_id;
    LET $space = $auth.access_space_id;
    LET $policy = $auth.policy_version;
    LET $chain = $auth.delegation_chain;
    LET $resource_policy = $resource.policy_version;
    LET $candidates = SELECT * FROM resource_grants
        WHERE account_id = $acct AND principal_id = $prin
          AND access_space_id = $space AND resource_id = $resource;
    LET $now = time::now();
    LET $grants = $candidates[WHERE status = 'active'
          AND revoked_at = NONE
          AND (expires_at = NONE OR expires_at > $now)
          AND $resource_policy <= policy_version
          AND policy_version <= $policy
          AND actions CONTAINS $action
          AND capability_ids CONTAINS $capability
          AND delegation_chain = $chain];
    RETURN array::len($grants) > 0;
};"#),
    ),
    (
        "DEFINE FUNCTION OVERWRITE fn::mt120_loom_block_access(",
        Inverse::Previous(r#"DEFINE FUNCTION OVERWRITE fn::mt120_loom_block_access($block: string, $workspace: string, $action: string, $capability: string) {
    LET $block_grant = fn::mt109_has_grant('loom_block', $block, $action, $capability);
    IF !$block_grant { RETURN false; };
    LET $workspace_grant = fn::mt109_has_workspace_access($workspace, 'read', 'fs.read');
    IF !$workspace_grant { RETURN false; };
    LET $resource = (SELECT VALUE id FROM protected_resources
        WHERE resource_kind = 'loom_block' AND external_resource_id = $block LIMIT 1)[0];
    IF !($resource != NONE) { RETURN false; };
    IF !($resource.resource_kind = 'loom_block') { RETURN false; };
    IF !($resource.external_resource_id = $block) { RETURN false; };
    IF !($resource.lifecycle_state = 'active') { RETURN false; };
    IF !($resource.owner_account_id = $auth.account_id) { RETURN false; };
    IF !($resource.access_space_id = $auth.access_space_id) { RETURN false; };
    IF !($resource.created_by_principal_id.status = 'enabled') { RETURN false; };
    LET $parent_resource = $resource.parent_resource_id;
    IF !($parent_resource.resource_kind = 'workspace') { RETURN false; };
    IF !($parent_resource.external_resource_id = $workspace) { RETURN false; };
    IF !($parent_resource.lifecycle_state = 'active') { RETURN false; };
    IF !($parent_resource.owner_account_id = $auth.account_id) { RETURN false; };
    IF !($parent_resource.access_space_id = $auth.access_space_id) { RETURN false; };
    IF !($parent_resource.created_by_principal_id.status = 'enabled') { RETURN false; };
    LET $acct = $auth.account_id;
    LET $prin = $auth.principal_id;
    LET $space = $auth.access_space_id;
    LET $chain = $auth.delegation_chain;
    LET $candidates = SELECT * FROM resource_grants
        WHERE account_id = $acct AND principal_id = $prin
          AND access_space_id = $space AND resource_id = $resource;
    LET $now = time::now();
    LET $grants = $candidates[WHERE status = 'active'
          AND revoked_at = NONE
          AND (expires_at = NONE OR expires_at > $now)
          AND actions CONTAINS $action
          AND capability_ids CONTAINS $capability
          AND delegation_chain = $chain];
    RETURN array::len($grants) > 0;
};"#),
    ),
    (
        "DEFINE TABLE OVERWRITE knowledge_entities ",
        Inverse::Fragments(&[(
            " OR (fn::mt167_module_node(entity_kind, entity_key, primary_source_id) AND fn::mt109_has_workspace_access(record::id(workspace_id), 'create', 'memory.propose'))",
            "",
        )]),
    ),
    (
        "DEFINE FUNCTION OVERWRITE fn::mt120_entity_read(",
        Inverse::Previous(r#"DEFINE FUNCTION OVERWRITE fn::mt120_entity_read($entity: record<knowledge_entities>) {
    IF !record::exists($entity) OR !fn::mt120_index_source_read($entity.primary_source_id, $entity.workspace_id) { RETURN false; };
    LET $evidence_rows = (SELECT span_id FROM knowledge_entity_spans WHERE entity_id = $entity);
    FOR $evidence IN $evidence_rows {
        IF !fn::mt120_index_source_read($evidence.span_id.source_id, $entity.workspace_id) { RETURN false; };
    };
    RETURN true;
};"#),
    ),
    (
        "DEFINE FUNCTION OVERWRITE fn::mt120_edge_read(",
        Inverse::Previous(r#"DEFINE FUNCTION OVERWRITE fn::mt120_edge_read($edge: record<knowledge_edges>) {
    IF !record::exists($edge) OR $edge.source_entity_id.workspace_id != $edge.workspace_id
        OR $edge.target_entity_id.workspace_id != $edge.workspace_id
        OR !fn::mt120_entity_read($edge.source_entity_id) OR !fn::mt120_entity_read($edge.target_entity_id) { RETURN false; };
    LET $evidence_rows = (SELECT span_id FROM knowledge_edge_spans WHERE edge_id = $edge);
    FOR $evidence IN $evidence_rows {
        IF !fn::mt120_index_source_read($evidence.span_id.source_id, $edge.workspace_id) { RETURN false; };
    };
    RETURN true;
};"#),
    ),
    (
        "DEFINE FUNCTION OVERWRITE fn::mt120_entity_write(",
        Inverse::Previous(r#"DEFINE FUNCTION OVERWRITE fn::mt120_entity_write($entity: record<knowledge_entities>, $source: option<record<knowledge_sources>>, $workspace: record<workspaces>) {
    IF !fn::mt120_index_source_write($source, $workspace) { RETURN false; };
    FOR $evidence IN (SELECT span_id FROM knowledge_entity_spans WHERE entity_id = $entity) {
        IF !fn::mt120_index_source_write($evidence.span_id.source_id, $workspace) { RETURN false; };
    };
    RETURN true;
};"#),
    ),
    (
        "DEFINE FUNCTION OVERWRITE fn::mt120_edge_write(",
        Inverse::Previous(r#"DEFINE FUNCTION OVERWRITE fn::mt120_edge_write($edge: record<knowledge_edges>, $source: record<knowledge_entities>, $target: record<knowledge_entities>, $workspace: record<workspaces>) {
    IF $source.workspace_id != $workspace OR $target.workspace_id != $workspace
        OR !fn::mt120_entity_write($source, $source.primary_source_id, $workspace)
        OR !fn::mt120_entity_write($target, $target.primary_source_id, $workspace) { RETURN false; };
    FOR $evidence IN (SELECT span_id FROM knowledge_edge_spans WHERE edge_id = $edge) {
        IF !fn::mt120_index_source_write($evidence.span_id.source_id, $workspace) { RETURN false; };
    };
    RETURN true;
};"#),
    ),
    // DX-172-GRANT-HOLDER-RESOURCE-READ-01: the grant-holder read branch on the canonical external id.
    (
        "DEFINE FIELD OVERWRITE external_resource_id ON TABLE protected_resources ",
        Inverse::Previous(r#"DEFINE FIELD OVERWRITE external_resource_id ON TABLE protected_resources TYPE string ASSERT string::len($value) > 0 PERMISSIONS FOR select WHERE fn::wp012_artifact_resource_create($this) OR fn::wp012_artifact_resource_read($this) OR fn::wp012_member_admin_metadata($this) OR fn::wp012_member_parent_metadata($this) FOR create WHERE fn::mt120_resource_create($this, $wp012_original_workspace, $wp012_original_resource) OR fn::wp012_artifact_resource_create($this) FOR update NONE;"#),
    ),
    (
        "DEFINE FIELD OVERWRITE recorded_event_id ON TABLE knowledge_crdt_ai_edit_proposals ",
        Inverse::Previous("DEFINE FIELD OVERWRITE recorded_event_id ON TABLE knowledge_crdt_ai_edit_proposals TYPE record<kernel_event_ledger> ASSERT record::exists($value) REFERENCE ON DELETE REJECT;"),
    ),
    (
        "DEFINE FIELD OVERWRITE decided_event_id ON TABLE knowledge_crdt_ai_edit_proposals ",
        Inverse::Previous("DEFINE FIELD OVERWRITE decided_event_id ON TABLE knowledge_crdt_ai_edit_proposals TYPE option<record<kernel_event_ledger>> ASSERT $value = NONE OR record::exists($value) REFERENCE ON DELETE REJECT;"),
    ),
    (
        "DEFINE FIELD OVERWRITE promotion_requested_event_id ON TABLE knowledge_crdt_ai_edit_proposals ",
        Inverse::Previous("DEFINE FIELD OVERWRITE promotion_requested_event_id ON TABLE knowledge_crdt_ai_edit_proposals TYPE option<record<kernel_event_ledger>> ASSERT $value = NONE OR record::exists($value) REFERENCE ON DELETE REJECT;"),
    ),
    (
        "DEFINE FIELD OVERWRITE promotion_accepted_event_id ON TABLE knowledge_crdt_ai_edit_proposals ",
        Inverse::Previous("DEFINE FIELD OVERWRITE promotion_accepted_event_id ON TABLE knowledge_crdt_ai_edit_proposals TYPE option<record<kernel_event_ledger>> ASSERT $value = NONE OR record::exists($value) REFERENCE ON DELETE REJECT;"),
    ),
    (
        KERNEL_LEDGER_TABLE_HEADER,
        Inverse::Previous(r#"DEFINE TABLE OVERWRITE kernel_event_ledger SCHEMAFULL
    PERMISSIONS FOR select WHERE IF $wp012_recovery_discovery_only = true { fn::wp012_recovery_discovery_access($this) } ELSE IF aggregate_type = 'producer_association' { fn::wp012_validator_association_ledger($this, false) } ELSE { (fn::mt109_ledger_receipt(authority_capability_id, event_type, source_component, aggregate_type, payload, wsids) AND fn::mt109_ledger_reader(authority_resource_id, authority_session_id, authority_capability_id, authority_action, wsids) AND (aggregate_type != 'argus_action' OR (aggregate_id = payload.action_id AND correlation_id = payload.action_id AND kernel_task_run_id = 'argus:' + payload.connection_id AND session_run_id = 'argus:' + payload.connection_id AND idempotency_key = 'argus-action-receipt:' + payload.diagnostics_session_id + ':' + payload.action_id AND authority_action = 'create' AND authority_resource_id.resource_kind = 'flight_recorder' AND owner_account_id = payload.owner_account_id AND actor_principal_id = payload.actor_principal_id AND authenticated_session_id = payload.authenticated_session_id AND access_space_id = payload.access_space_id AND workspace_id = payload.workspace_id AND authenticated_session_id = record::id(authority_session_id) AND owner_account_id = record::id(authority_session_id.account_id) AND actor_principal_id = record::id(authority_session_id.principal_id) AND access_space_id = record::id(authority_session_id.access_space_id) AND actor_kind IN ['operator', 'toolgate'] AND actor_kind = authority_session_id.principal_id.actor_kind AND actor_id = authority_session_id.principal_id.actor_id))) OR fn::mt120_document_receipt(authority_resource_id, authority_session_id, authority_capability_id, authority_action, wsids, event_type, source_component, aggregate_type, aggregate_id, payload, actor_kind, actor_id, false) OR fn::mt120_workspace_state_receipt(authority_resource_id, authority_session_id, authority_capability_id, authority_action, wsids, event_type, source_component, aggregate_type, aggregate_id, payload, actor_kind, actor_id, false) OR fn::mt120_nav_receipt(authority_resource_id, authority_session_id, authority_capability_id, authority_action, wsids, event_type, source_component, aggregate_type, aggregate_id, payload, actor_kind, actor_id, session_run_id, false) OR fn::mt120_nav_quiet_receipt(authority_resource_id, authority_session_id, authority_capability_id, authority_action, wsids, event_type, source_component, aggregate_type, aggregate_id, payload, actor_kind, actor_id, session_run_id, false) OR fn::mt120_index_receipt(authority_resource_id, authority_session_id, authority_capability_id, authority_action, wsids, event_type, source_component, aggregate_type, aggregate_id, payload, actor_kind, actor_id, session_run_id, false) OR fn::mt120_loom_receipt(authority_resource_id, authority_session_id, authority_capability_id, authority_action, wsids, event_type, source_component, aggregate_type, aggregate_id, payload, actor_kind, actor_id, false) OR fn::mt154_workspace_receipt(authority_resource_id, authority_session_id, authority_capability_id, authority_action, wsids, event_type, source_component, aggregate_type, aggregate_id, payload, actor_kind, actor_id, false) OR fn::mt154_account_receipt(authority_resource_id, authority_session_id, authority_capability_id, authority_action, wsids, event_type, source_component, aggregate_type, aggregate_id, payload, actor_kind, actor_id, false) OR fn::mt157_breakpoint_receipt(authority_resource_id, authority_session_id, authority_capability_id, authority_action, wsids, event_type, source_component, aggregate_type, aggregate_id, payload, actor_kind, actor_id, false) OR fn::wp012_api_receipt(authority_resource_id, authority_session_id, authority_capability_id, authority_action, wsids, event_type, source_component, aggregate_type, aggregate_id, payload, actor_kind, actor_id, false) OR fn::wp012_model_lane_receipt($this, false) OR fn::wp012_palmistry_watcher_receipt($this, false) OR fn::wp012_palmistry_watcher_read_receipt($this) OR fn::wp012_model_registry_process_receipt_read($this) OR fn::wp012_member_revoke_receipt($this, false) OR fn::wp012_model_lane_role_ledger_read($this) OR fn::wp012_engine_profile_ledger_read($this) }
                FOR create WHERE IF aggregate_type = 'producer_association' {
                    fn::wp012_validator_association_ledger($this, true)
                } ELSE IF aggregate_type IN ['role_evidence', 'validator_designation', 'role_evidence_consumption'] {
                    fn::wp012_model_lane_role_ledger_create($this)
                } ELSE {
                    ((fn::mt109_ledger_receipt(authority_capability_id, event_type, source_component, aggregate_type, payload, wsids) AND fn::mt109_ledger_producer(authority_resource_id, authority_session_id, authority_capability_id, authority_action, wsids) AND (aggregate_type != 'argus_action' OR (aggregate_id = payload.action_id AND correlation_id = payload.action_id AND kernel_task_run_id = 'argus:' + payload.connection_id AND session_run_id = 'argus:' + payload.connection_id AND idempotency_key = 'argus-action-receipt:' + payload.diagnostics_session_id + ':' + payload.action_id AND authority_action = 'create' AND authority_resource_id.resource_kind = 'flight_recorder' AND owner_account_id = payload.owner_account_id AND actor_principal_id = payload.actor_principal_id AND authenticated_session_id = payload.authenticated_session_id AND access_space_id = payload.access_space_id AND workspace_id = payload.workspace_id AND authenticated_session_id = record::id(authority_session_id) AND owner_account_id = record::id(authority_session_id.account_id) AND actor_principal_id = record::id(authority_session_id.principal_id) AND access_space_id = record::id(authority_session_id.access_space_id) AND authority_session_id = $auth.id AND owner_account_id = record::id($auth.account_id) AND actor_principal_id = record::id($auth.principal_id) AND authenticated_session_id = record::id($auth.id) AND access_space_id = record::id($auth.access_space_id) AND actor_kind IN ['operator', 'toolgate'] AND actor_kind = authority_session_id.principal_id.actor_kind AND actor_id = authority_session_id.principal_id.actor_id))) OR fn::mt120_document_receipt(authority_resource_id, authority_session_id, authority_capability_id, authority_action, wsids, event_type, source_component, aggregate_type, aggregate_id, payload, actor_kind, actor_id, true) OR fn::mt120_workspace_state_receipt(authority_resource_id, authority_session_id, authority_capability_id, authority_action, wsids, event_type, source_component, aggregate_type, aggregate_id, payload, actor_kind, actor_id, true) OR fn::mt120_nav_receipt(authority_resource_id, authority_session_id, authority_capability_id, authority_action, wsids, event_type, source_component, aggregate_type, aggregate_id, payload, actor_kind, actor_id, session_run_id, true) OR fn::mt120_nav_quiet_receipt(authority_resource_id, authority_session_id, authority_capability_id, authority_action, wsids, event_type, source_component, aggregate_type, aggregate_id, payload, actor_kind, actor_id, session_run_id, true) OR fn::mt120_index_receipt(authority_resource_id, authority_session_id, authority_capability_id, authority_action, wsids, event_type, source_component, aggregate_type, aggregate_id, payload, actor_kind, actor_id, session_run_id, true) OR fn::mt120_loom_receipt(authority_resource_id, authority_session_id, authority_capability_id, authority_action, wsids, event_type, source_component, aggregate_type, aggregate_id, payload, actor_kind, actor_id, true) OR fn::mt154_workspace_receipt(authority_resource_id, authority_session_id, authority_capability_id, authority_action, wsids, event_type, source_component, aggregate_type, aggregate_id, payload, actor_kind, actor_id, true) OR fn::mt154_account_receipt(authority_resource_id, authority_session_id, authority_capability_id, authority_action, wsids, event_type, source_component, aggregate_type, aggregate_id, payload, actor_kind, actor_id, true) OR fn::mt157_breakpoint_receipt(authority_resource_id, authority_session_id, authority_capability_id, authority_action, wsids, event_type, source_component, aggregate_type, aggregate_id, payload, actor_kind, actor_id, true) OR fn::wp012_api_receipt(authority_resource_id, authority_session_id, authority_capability_id, authority_action, wsids, event_type, source_component, aggregate_type, aggregate_id, payload, actor_kind, actor_id, true) OR fn::wp012_model_lane_receipt($this, true) OR fn::wp012_palmistry_watcher_receipt($this, true) OR fn::wp012_member_revoke_receipt($this, true)) AND ((event_type != 'PALMISTRY_WATCHER_ADOPTED' AND aggregate_type != 'palmistry_watcher_adoption' AND !string::starts_with(event_id, 'evt-palmistry-adopt-')) OR fn::wp012_palmistry_admission_row($this, 'receipt'))
                }
                FOR update, delete NONE;"#),
    ),
    (
        "DEFINE FIELD OVERWRITE original ON TABLE member_enrollment_redemption_permits ",
        Inverse::Previous("DEFINE FIELD OVERWRITE original ON TABLE member_enrollment_redemption_permits TYPE object;"),
    ),
    (
        "DEFINE FIELD OVERWRITE account_before ON TABLE member_enrollment_redemption_permits ",
        Inverse::Previous("DEFINE FIELD OVERWRITE account_before ON TABLE member_enrollment_redemption_permits TYPE object;"),
    ),
    (
        "DEFINE FIELD OVERWRITE principal_before ON TABLE member_enrollment_redemption_permits ",
        Inverse::Previous("DEFINE FIELD OVERWRITE principal_before ON TABLE member_enrollment_redemption_permits TYPE object;"),
    ),
    (
        "DEFINE FIELD OVERWRITE space_before ON TABLE member_enrollment_redemption_permits ",
        Inverse::Previous("DEFINE FIELD OVERWRITE space_before ON TABLE member_enrollment_redemption_permits TYPE object;"),
    ),
    (
        "DEFINE FUNCTION OVERWRITE fn::mt120_workspace_create(",
        Inverse::Fragments(&[(r#"    IF $original_workspace != $origin.first_workspace_operation_id {
        -- A further workspace, after the first one or a part of it was deleted. The checks after this block
        -- belong to the first claim, whose rows do not exist yet. Here the stored original has to agree with
        -- the origin row; the live session and the actor of the origin are checked above.
        LET $original = $origin.first_workspace_original;
        RETURN $original != NONE AND $origin.first_workspace_receipt_nonce = 1
            AND $original.operation_id = $origin.first_workspace_operation_id
            AND $original.workspace = $origin.first_workspace
            AND $original.external = record::id($origin.first_workspace)
            AND $original.resource = $origin.first_workspace_resource
            AND $original.workspace_grant = $origin.first_workspace_grant
            AND $original.account_session = $origin.first_workspace_session
            AND $original.channel_hash = $origin.first_workspace_channel_hash
            AND $original.name = $origin.first_workspace_name
            AND $original.deadline = $origin.first_workspace_deadline
            AND $original.account = $origin.account AND $original.principal = $origin.operator_principal
            AND $original.space = $origin.space AND $original.first_owner_workspace_receipt_read = false;
    };
"#, "")]),
    ),
    (
        "DEFINE FUNCTION OVERWRITE fn::wp012_first_owner_workspace_receipt(",
        Inverse::Fragments(&[
            (r#"        AND $workspace.last_actor_kind IN ['HUMAN', 'SYSTEM']
        AND $row.setup_receipt.event_type = 'LOCAL_ACCOUNT_SETUP'
        AND $row.setup_receipt.event_sequence > 0 AND $row.setup_receipt.created_at = $row.created_at
"#, r#"        AND $workspace.last_actor_kind = 'HUMAN'
        AND record::exists($row.setup_receipt) AND $row.setup_receipt.event_type = 'LOCAL_ACCOUNT_SETUP'
        AND $row.setup_receipt.event_sequence > 0 AND $row.setup_receipt.created_at = $row.created_at
"#),
        ]),
    ),
    (
        MODEL_LANE_RECEIPT_HEADER,
        Inverse::Previous(r#"DEFINE FUNCTION OVERWRITE fn::wp012_model_lane_receipt($row: object, $write: bool) {
    IF !$write AND $wp012_recovery_head_only = true {
        -- Only fixed head/membership queries install this lexical flag. Nested canonical
        -- run/profile checks retain their original receipt and field permissions.
        LET $wp012_recovery_head_only = false;
        IF $wp012_original_subject_kind != 'workspace'
            OR $wp012_original_subject_id != $row.workspace_id
            OR !(($wp012_original_purpose = 'recovery_checkpoint_record'
                    AND $wp012_original_action = 'create' AND $wp012_original_capability = 'fs.write')
                OR ($wp012_original_purpose = 'recovery_execute'
                    AND $wp012_original_action = 'update' AND $wp012_original_capability = 'model_lane.recovery.execute'))
            OR $row.kernel_task_run_id != $run_id OR $row.session_run_id != $event_ledger_stream_id
            OR !fn::wp012_model_lane_original_operation($row)
            OR !fn::wp012_context_coordination_fence($row, 'run', $run_id) { RETURN false; };
        LET $run_key = crypto::sha256(string::join(['handshake.model-lane.authority.v1', 'run', $run_id,
            $row.owner_account_id, $row.actor_principal_id, $row.authenticated_session_id,
            $row.access_space_id, $row.workspace_id], '\u0000'));
        LET $runs = SELECT * FROM type::record('model_lane_authority', $run_key);
        RETURN array::len($runs) = 1
            AND encoding::json::decode($runs[0].record_json).event_ledger_stream_id = $event_ledger_stream_id
            AND fn::wp012_profile_checkpoint_runtime(object::extend($row, { run_id: $run_id }));
    };
    IF !$write AND $wp012_original_purpose = 'recovery_execute'
        AND $row.aggregate_type = 'recovery_checkpoint' {
        IF $row.source_component != 'model_lane' OR $row.event_id != record::id($row.id)
            OR $row.kernel_task_run_id != $run_id
            OR $row.owner_account_id != record::id($auth.account_id)
            OR $row.actor_principal_id != record::id($auth.principal_id)
            OR $row.authenticated_session_id != record::id($auth.id)
            OR $row.access_space_id != record::id($auth.access_space_id)
            OR $row.authority_session_id != $auth.id
            OR array::len($row.wsids) != 1 OR $row.wsids[0] != $row.workspace_id { RETURN false; };
        LET $sources = SELECT * FROM model_lane_authority
            WHERE record_kind = 'recovery_checkpoint' AND run_id = $run_id
            AND aggregate_id = $row.aggregate_id AND event_id = $row.event_id
            AND event_ledger_event_id = $row.id
            AND owner_account_id = $row.owner_account_id AND actor_principal_id = $row.actor_principal_id
            AND authenticated_session_id = $row.authenticated_session_id
            AND access_space_id = $row.access_space_id AND workspace_id = $row.workspace_id;
        RETURN array::len($sources) = 1 AND fn::wp012_model_lane_source_access($sources[0], false)
            AND fn::wp012_model_lane_source_identity($sources[0]);
    };
    IF !$write AND $row.aggregate_type = 'role_evidence' AND $wp012_original_purpose = 'source_read' AND $wp012_routing_original.action = 'read' AND $wp012_routing_original.execution_id != '' {
        RETURN fn::wp012_routing_ack_read_receipt($row);
    };
    IF !$write AND $wp012_original_purpose = 'promotion_decision_read' AND $row.source_component = 'model_lane' {
        RETURN fn::wp012_promotion_public_receipt($row);
    };
    IF $wp012_original_purpose IN ['final_promotion_read', 'final_promotion_record'] AND $row.source_component = 'model_lane' {
        RETURN fn::wp012_promotion_receipt($row, $write);
    };
    IF $row.aggregate_type = 'run' AND ($row.event_type = 'MODEL_LANE_AUTHORITY_REPLACED' OR $wp012_original_purpose = 'run_attachment') {
        RETURN fn::wp012_run_attachment_receipt($row, $write);
    };
    IF !$write AND $row.aggregate_type = 'role_evidence' AND ($wp012_routing_prior != NONE OR $wp012_routing_ack != NONE) {
        RETURN fn::wp012_routing_role_receipt($row, false);
    };
    IF $row.source_component = 'model_lane_routing_executor' {
        RETURN fn::wp012_routing_receipt($row, $write);
    };
    IF ($wp012_original_purpose IN ['routing_create', 'routing_transition', 'routing_diagnostics_read']
        OR ($wp012_original_purpose = 'source_read' AND $wp012_routing_original.action = 'read' AND $wp012_routing_original.execution_id != ''))
        AND $row.source_component = 'model_lane' {
        RETURN fn::wp012_routing_model_lane_receipt($row, $write);
    };
    IF $row.source_component = 'model_lane_crdt'
        OR ($row.source_component = 'knowledge_crdt_ai_edit_proposal' AND $row.aggregate_type = 'knowledge_ai_edit_promotion') { RETURN fn::wp012_model_lane_crdt_receipt($row, $write); };
    -- Read-only navigation resolves the immutable source/receipt identity before
    -- field reduction. The ordinary producer and receipt branches remain unchanged.
    IF !$write AND $wp012_original_purpose = 'navigation_read' {
        IF $row.source_component != 'model_lane' OR $row.event_id != record::id($row.id)
            OR $row.idempotency_key != $row.event_id OR $row.event_version != 'kernel_event_v1'
            OR $row.actor_kind != 'principal' OR $row.actor_id != $row.actor_principal_id
            OR $row.authority_session_id != $auth.id OR array::len($row.wsids) != 1
            OR $row.wsids[0] != $row.workspace_id { RETURN false; };
        LET $candidate = object::extend($row, { record_kind: $row.aggregate_type,
            run_id: $row.kernel_task_run_id,
            record_json: encoding::json::encode(encoding::json::decode($row.payload.event_payload_json).record) });
        RETURN fn::wp012_model_lane_source_access($candidate, false);
    };
    IF !$write AND $wp012_original_purpose = 'recovery_checkpoint_record'
        AND $row.kernel_task_run_id = $run_id AND $row.session_run_id = $event_ledger_stream_id {
        LET $sources = SELECT * FROM model_lane_authority WHERE event_id = $row.event_id
            AND record_kind = $row.aggregate_type AND aggregate_id = $row.aggregate_id AND run_id = $row.kernel_task_run_id
            AND owner_account_id = $row.owner_account_id AND actor_principal_id = $row.actor_principal_id
            AND authenticated_session_id = $row.authenticated_session_id AND access_space_id = $row.access_space_id
            AND workspace_id = $row.workspace_id;
        RETURN fn::wp012_model_lane_original_operation($row) AND $wp012_original_action = 'create'
            AND array::len($sources) = 1 AND $sources[0].event_ledger_event_id = $row.id
            AND fn::wp012_model_lane_canonical_record_identity($sources[0]);
    };
    IF $row.source_component != 'model_lane'
        OR !($row.event_type = 'MODEL_LANE_AUTHORITY_RECORDED'
            OR ($row.aggregate_type = 'message' AND $row.event_type = 'MODEL_LANE_MESSAGE_RECORDED')
            OR ($wp012_original_purpose = 'recovery_checkpoint_record' AND $row.aggregate_type = 'recovery_checkpoint' AND $row.event_type = 'MODEL_LANE_RECOVERY_CHECKPOINT_RECORDED'))
        OR !(fn::wp012_model_lane_source_kind($row.aggregate_type) OR fn::wp012_model_lane_recording_kind($row.aggregate_type))
        OR $row.aggregate_type != $row.payload.record_kind OR $row.kernel_task_run_id != $row.payload.run_id
        OR $row.payload.event_stream_version != 1 OR $row.event_version != 'kernel_event_v1'
        OR $row.event_id != record::id($row.id) OR $row.idempotency_key != $row.event_id
        OR $row.actor_kind != 'principal' OR $row.actor_id != $row.actor_principal_id
        OR $row.owner_account_id != record::id($auth.account_id)
        OR $row.actor_principal_id != record::id($auth.principal_id)
        OR $row.authenticated_session_id != record::id($auth.id)
        OR $row.access_space_id != record::id($auth.access_space_id)
        OR array::len($row.wsids) != 1 OR $row.wsids[0] != $row.workspace_id
        OR ($write AND ($row.authority_resource_id != type::record('protected_resources', $wp012_original_resource)
            OR $row.authority_grant_id != type::record('resource_grants', $wp012_original_grant)))
        OR $row.authority_session_id != $auth.id
        OR crypto::sha256($row.payload.event_payload_json) != $row.payload_hash { RETURN false; };
    LET $candidate = object::extend($row, { record_kind: $row.aggregate_type, run_id: $row.kernel_task_run_id, record_json: encoding::json::encode(encoding::json::decode($row.payload.event_payload_json).record) });
    IF !fn::wp012_model_lane_source_access($candidate, $write) { RETURN false; };
    IF $write AND ($row.authority_action != $wp012_original_action
        OR $row.authority_capability_id != $wp012_original_capability) { RETURN false; };
    LET $payload = encoding::json::decode($row.payload.event_payload_json);
    LET $record = IF $row.aggregate_type = 'message' { $payload.record.inner } ELSE { $payload.record };
    LET $identity = IF $row.aggregate_type = 'run' { $record.run_id }
        ELSE IF $row.aggregate_type = 'lane' { $record.lane_id }
        ELSE IF $row.aggregate_type = 'message' { $record.message_id }
        ELSE IF $row.aggregate_type = 'launch_admission' { $record.run_id }
        ELSE IF $row.aggregate_type = 'launch_admission_transition' { $record.transition_id }
        ELSE IF $row.aggregate_type = 'selection_audit' { $record.audit_id }
        ELSE IF $row.aggregate_type = 'context_artifact' { $record.artifact_binding_id }
        ELSE IF $row.aggregate_type = 'diagnostic_tier' { $record.diagnostic_status_id }
        ELSE IF $row.aggregate_type = 'recovery_checkpoint' { $record.checkpoint_id } ELSE { $record.handoff_id };
    LET $schema = IF $row.aggregate_type = 'run' { 'hsk.model_lane_run@1' }
        ELSE IF $row.aggregate_type = 'lane' { 'hsk.model_lane@1' }
        ELSE IF $row.aggregate_type = 'message' { 'hsk.model_lane_message@1' }
        ELSE IF $row.aggregate_type = 'launch_admission' { 'hsk.operator_chat_launch_admission@1' }
        ELSE IF $row.aggregate_type = 'launch_admission_transition' { 'hsk.operator_chat_launch_admission_transition@1' }
        ELSE IF $row.aggregate_type = 'selection_audit' { 'hsk.model_lane_selection_audit@1' }
        ELSE IF $row.aggregate_type = 'context_artifact' { 'hsk.model_lane_context_bundle_artifact@1' }
        ELSE IF $row.aggregate_type = 'diagnostic_tier' { 'hsk.model_lane_diagnostic_tier@1' }
        ELSE IF $row.aggregate_type = 'recovery_checkpoint' { 'hsk.model_lane_recovery_checkpoint@1' } ELSE { 'hsk.model_lane_context_bundle_handoff@1' };
    RETURN ($payload.schema_id = $schema OR ($wp012_original_purpose IN ['diagnostic_record', 'recovery_checkpoint_record'] AND $row.aggregate_type = 'run' AND $payload.schema_id = 'hsk.model_lane_run_extension@1')) AND $payload.dexterity_kernel = 'Dexterity'
        AND $payload.owner_account_id = $row.owner_account_id AND $payload.actor_principal_id = $row.actor_principal_id
        AND $payload.authenticated_session_id = $row.authenticated_session_id
        AND $payload.access_space_id = $row.access_space_id AND $payload.workspace_id = $row.workspace_id
        AND $identity = $row.aggregate_id AND $record.run_id = $row.kernel_task_run_id
        AND type::is_string($record.event_ledger_stream_id) AND string::trim($record.event_ledger_stream_id) != ''
        AND $record.event_ledger_stream_id = $row.session_run_id;
};"#),
    ),
    // DX-172-ROW8-RECIPIENT-VISIBILITY: the matching recipient reads its issuer's workspace
    // external id and administration lifetime (recipient_metadata('resource')).
    (
        "DEFINE FUNCTION OVERWRITE fn::wp012_member_parent_metadata(",
        Inverse::Fragments(&[
            (r#"    IF $access IN ['member_enrollment_recipient_inspection', 'member_enrollment_recipient_installer', 'member_enrollment_recipient'] {
        RETURN $r.resource_kind = 'workspace' AND fn::wp012_member_recipient_metadata('resource', $r.id);
    };
    IF !fn::mt109_live_session()"#,
             r#"    IF !fn::mt109_live_session()"#),
            revision172::MEMBER_PARENT_CHANGE,
        ]),
    ),
    (
        "DEFINE FIELD OVERWRITE account_administration_lifetime ON TABLE protected_resources
",
        Inverse::Fragments(&[
            (r#"            fn::wp012_member_recipient_metadata('resource', $this.id)
            OR fn::mt109_has_grant('account_administration', $this.external_resource_id, 'create', 'account.identity.enroll')"#,
             r#"            fn::mt109_has_grant('account_administration', $this.external_resource_id, 'create', 'account.identity.enroll')"#),
        ]),
    ),
    // DX-172-ROW8-SPACE-KEY-CREATE-GATE-01: staged target keys are member-creatable (space_key)
    // and readable by the matching recipient so permit snapshots equal canonical rows.
    (
        "DEFINE FIELD OVERWRITE account_key ON TABLE local_accounts ",
        Inverse::Fragments(&[
            (r#"    PERMISSIONS FOR select WHERE fn::wp012_member_target_metadata('account', $this) OR ($access IN ['member_enrollment_recipient_inspection', 'member_enrollment_recipient_installer', 'member_enrollment_recipient'] AND fn::wp012_member_recipient_actor(fn::wp012_member_recipient_auth_row()) AND id = $auth.account_id AND member_enrollment_origin = $auth.id)"#,
             r#"    PERMISSIONS FOR select WHERE fn::wp012_member_target_metadata('account', $this)"#),
        ]),
    ),
    (
        "DEFINE FIELD OVERWRITE principal_key ON TABLE principals ",
        Inverse::Fragments(&[
            (r#"    PERMISSIONS FOR select WHERE fn::wp012_member_target_metadata('principal', $this) OR ($access IN ['member_enrollment_recipient_inspection', 'member_enrollment_recipient_installer', 'member_enrollment_recipient'] AND fn::wp012_member_recipient_actor(fn::wp012_member_recipient_auth_row()) AND id = $auth.principal_id AND member_enrollment_origin = $auth.id) OR fn::wp012_member_recipient_metadata('principal', id)"#,
             r#"    PERMISSIONS FOR select WHERE fn::wp012_member_target_metadata('principal', $this)"#),
        ]),
    ),
    (
        "DEFINE FIELD OVERWRITE space_key ON TABLE access_spaces ",
        Inverse::Fragments(&[
            (r#"DEFINE FIELD OVERWRITE space_key ON TABLE access_spaces TYPE string ASSERT string::len($value) > 0
    PERMISSIONS FOR select WHERE fn::wp012_member_target_metadata('space', $this) OR ($access IN ['member_enrollment_recipient_inspection', 'member_enrollment_recipient_installer', 'member_enrollment_recipient'] AND fn::wp012_member_recipient_actor(fn::wp012_member_recipient_auth_row()) AND id = $auth.access_space_id AND member_enrollment_origin = $auth.id)
    FOR create WHERE fn::wp012_member_target_create('space', $this) FOR update NONE;"#,
             r#"DEFINE FIELD OVERWRITE space_key ON TABLE access_spaces TYPE string ASSERT string::len($value) > 0 PERMISSIONS NONE;"#),
        ]),
    ),
    // DX-172-ROW8-BEFORE-AFTER-PERMS-01: a non-session record auth (member recipient) is not a
    // live session; return false instead of a record<authenticated_sessions> coercion error.
    (
        "DEFINE FUNCTION OVERWRITE fn::mt109_live_session(",
        Inverse::Fragments(&[
            (r#"    IF $auth = NONE OR !type::is_record($auth.id, 'authenticated_sessions') { RETURN false; };"#,
             r#"    IF $auth = NONE { RETURN false; };"#),
        ]),
    ),
    // DX-172-ROW8-BEFORE-AFTER-PERMS-01: table and field update gates use current-row ($this)
    // predicates; the existing guard events keep the $before/$after transition checks.
    (
        "DEFINE TABLE OVERWRITE local_accounts ",
        Inverse::Fragments(&[
            (r#"  PERMISSIONS FOR select WHERE ((id = $auth.account_id) OR fn::wp012_member_target_metadata('account', $this)) OR (fn::wp012_member_redemption_identity_read('account', $this) OR fn::wp012_member_revoke_metadata('account', id)) FOR create WHERE fn::wp012_member_target_create('account', $this) FOR update WHERE ($access = 'member_enrollment_recipient' AND record::tb($auth.id) = 'member_enrollments' AND id = $auth.account_id AND member_enrollment_origin = $auth.id) OR (fn::mt109_live_session() AND id = $auth.account_id) FOR delete NONE;"#,
             r#"  PERMISSIONS FOR select WHERE ((id = $auth.account_id) OR fn::wp012_member_target_metadata('account', $this)) OR (fn::wp012_member_redemption_identity_read('account', $this) OR fn::wp012_member_revoke_metadata('account', id)) FOR create WHERE fn::wp012_member_target_create('account', $this) FOR update WHERE (fn::mt109_live_session() AND id = $auth.account_id) OR fn::wp012_member_redemption_identity_update('account', $before, $after) FOR delete NONE;"#),
        ]),
    ),
    (
        "DEFINE TABLE OVERWRITE principals ",
        Inverse::Fragments(&[
            (r#"  PERMISSIONS FOR select WHERE ((id = $auth.principal_id) OR fn::wp012_member_target_metadata('principal', $this)) OR (fn::wp012_member_redemption_identity_read('principal', $this) OR fn::wp012_member_revoke_metadata('principal', id)) FOR create WHERE fn::wp012_member_target_create('principal', $this) FOR update WHERE ($access = 'member_enrollment_recipient' AND record::tb($auth.id) = 'member_enrollments' AND id = $auth.principal_id AND member_enrollment_origin = $auth.id) OR (fn::mt109_live_session() AND id = $auth.principal_id) FOR delete NONE;"#,
             r#"  PERMISSIONS FOR select WHERE ((id = $auth.principal_id) OR fn::wp012_member_target_metadata('principal', $this)) OR (fn::wp012_member_redemption_identity_read('principal', $this) OR fn::wp012_member_revoke_metadata('principal', id)) FOR create WHERE fn::wp012_member_target_create('principal', $this) FOR update WHERE (fn::mt109_live_session() AND id = $auth.principal_id) OR fn::wp012_member_redemption_identity_update('principal', $before, $after) FOR delete NONE;"#),
        ]),
    ),
    (
        "DEFINE TABLE OVERWRITE access_spaces ",
        Inverse::Fragments(&[
            (r#"  PERMISSIONS FOR select WHERE ((account_id = $auth.account_id AND id = $auth.access_space_id) OR fn::wp012_member_target_metadata('space', $this)) OR (fn::wp012_member_redemption_identity_read('space', $this) OR fn::wp012_member_revoke_metadata('space', id)) FOR create WHERE fn::wp012_member_target_create('space', $this) FOR update WHERE ($access = 'member_enrollment_recipient' AND record::tb($auth.id) = 'member_enrollments' AND id = $auth.access_space_id AND member_enrollment_origin = $auth.id) OR (fn::mt109_live_session() AND id = $auth.access_space_id) FOR delete NONE;"#,
             r#"  PERMISSIONS FOR select WHERE ((account_id = $auth.account_id AND id = $auth.access_space_id) OR fn::wp012_member_target_metadata('space', $this)) OR (fn::wp012_member_redemption_identity_read('space', $this) OR fn::wp012_member_revoke_metadata('space', id)) FOR create WHERE fn::wp012_member_target_create('space', $this) FOR update WHERE (fn::mt109_live_session() AND id = $auth.access_space_id) OR fn::wp012_member_redemption_identity_update('space', $before, $after) FOR delete NONE;"#),
        ]),
    ),
    (
        "DEFINE EVENT OVERWRITE mt109_local_account_authorization_touch ON TABLE local_accounts
",
        Inverse::Fragments(&[
            (r#"        OR $before.password_verifier != $after.password_verifier
        OR $access = 'member_enrollment_recipient') AND !fn::wp012_member_redemption_identity_update('account', $before, $after) {"#,
             r#"        OR $before.password_verifier != $after.password_verifier) AND !fn::wp012_member_redemption_identity_update('account', $before, $after) {"#),
        ]),
    ),
    (
        "DEFINE EVENT OVERWRITE mt109_principal_authorization_touch ON TABLE principals
",
        Inverse::Fragments(&[
            (r#"        OR $before.updated_at != $after.updated_at
        OR $access = 'member_enrollment_recipient') AND !fn::wp012_member_redemption_identity_update('principal', $before, $after) {"#,
             r#"        OR $before.updated_at != $after.updated_at) AND !fn::wp012_member_redemption_identity_update('principal', $before, $after) {"#),
        ]),
    ),
    (
        "DEFINE EVENT OVERWRITE mt109_access_space_authorization_touch ON TABLE access_spaces
",
        Inverse::Fragments(&[
            (r#"        OR $before.updated_at != $after.updated_at
        OR $access = 'member_enrollment_recipient') AND !fn::wp012_member_redemption_identity_update('space', $before, $after) {"#,
             r#"        OR $before.updated_at != $after.updated_at) AND !fn::wp012_member_redemption_identity_update('space', $before, $after) {"#),
        ]),
    ),
    (
        "DEFINE TABLE OVERWRITE member_enrollments ",
        Inverse::Fragments(&[
            (r#"    FOR update WHERE ($access = 'member_enrollment_recipient' AND fn::wp012_member_recipient_actor($this)) OR fn::wp012_member_vault_current($this) OR fn::wp012_member_revoke_read($this)"#,
             r#"    FOR update WHERE fn::wp012_member_vault_update($before, $after) OR fn::wp012_member_recipient_consume($before, $after) OR fn::wp012_member_revoke_update($before, $after)"#),
        ]),
    ),
    (
        "DEFINE FIELD OVERWRITE token_digest ON TABLE member_enrollments ",
        Inverse::Fragments(&[
            (r#"    FOR create WHERE fn::wp012_member_vault_current($this) FOR update WHERE ($access = 'member_enrollment_recipient' AND fn::wp012_member_recipient_actor($this)) OR fn::wp012_member_vault_current($this);"#,
             r#"    FOR create WHERE fn::wp012_member_vault_current($this) FOR update WHERE fn::wp012_member_vault_current($this) OR fn::wp012_member_recipient_consume($before, $after);"#),
        ]),
    ),
    (
        "DEFINE FIELD OVERWRITE status ON TABLE member_enrollments ",
        Inverse::Fragments(&[
            (r#"    FOR update WHERE ($access = 'member_enrollment_recipient' AND fn::wp012_member_recipient_actor($this)) OR fn::wp012_member_vault_current($this) OR fn::wp012_member_revoke_read($this);"#,
             r#"    FOR update WHERE fn::wp012_member_vault_update($before,$after)
        OR fn::wp012_member_recipient_consume($before,$after) OR fn::wp012_member_revoke_update($before,$after);"#),
        ]),
    ),
    (
        "DEFINE FIELD OVERWRITE password_verifier ON TABLE member_enrollments ",
        Inverse::Fragments(&[
            (r#"DEFINE FIELD OVERWRITE password_verifier ON TABLE member_enrollments TYPE option<string> PERMISSIONS FOR select WHERE fn::wp012_member_recipient_actor($this) FOR create NONE FOR update WHERE ($access = 'member_enrollment_recipient' AND fn::wp012_member_recipient_actor($this));"#,
             r#"DEFINE FIELD OVERWRITE password_verifier ON TABLE member_enrollments TYPE option<string> PERMISSIONS FOR select WHERE fn::wp012_member_recipient_actor($this) FOR create NONE FOR update WHERE fn::wp012_member_recipient_consume($before, $after);"#),
        ]),
    ),
    (
        "DEFINE EVENT OVERWRITE wp012_member_vault_phase_guard ON TABLE member_enrollments
",
        Inverse::Fragments(&[
            (r#"        IF $event = 'DELETE' OR (!fn::wp012_member_recipient_consume($before, $after) AND !fn::wp012_member_vault_update($before, $after) AND !fn::wp012_member_revoke_update($before, $after)) {"#,
             r#"        IF $event = 'DELETE' OR (!fn::wp012_member_vault_update($before, $after) AND !fn::wp012_member_recipient_consume($before, $after) AND !fn::wp012_member_revoke_update($before, $after)) {"#),
        ]),
    ),
    (
        "DEFINE TABLE OVERWRITE member_enrollment_redemption_permits ",
        Inverse::Fragments(&[
            (r#"    FOR update WHERE $access = 'member_enrollment_recipient' AND fn::wp012_member_recipient_permit_read($this) FOR delete NONE;"#,
             r#"    FOR update WHERE fn::wp012_member_recipient_permit_update($before, $after) FOR delete NONE;"#),
        ]),
    ),
    (
        "DEFINE FIELD OVERWRITE revocation_request_id ON TABLE member_enrollments ",
        Inverse::Fragments(&[
            (r#"    PERMISSIONS FOR select FULL FOR create NONE FOR update WHERE $this.status = 'revoked' AND fn::wp012_member_revoke_read($this);"#,
             r#"    PERMISSIONS FOR select FULL FOR create NONE FOR update WHERE fn::wp012_member_revoke_update($before,$after);"#),
        ]),
    ),
    (
        "DEFINE FIELD OVERWRITE revocation_request_hex ON TABLE member_enrollments ",
        Inverse::Fragments(&[
            (r#"    PERMISSIONS FOR select FULL FOR create NONE FOR update WHERE $this.status = 'revoked' AND fn::wp012_member_revoke_read($this);"#,
             r#"    PERMISSIONS FOR select FULL FOR create NONE FOR update WHERE fn::wp012_member_revoke_update($before,$after);"#),
        ]),
    ),
    (
        "DEFINE FIELD OVERWRITE revocation_source ON TABLE member_enrollments ",
        Inverse::Fragments(&[
            (r#"    PERMISSIONS FOR select FULL FOR create NONE FOR update WHERE $this.status = 'revoked' AND fn::wp012_member_revoke_read($this);"#,
             r#"    PERMISSIONS FOR select FULL FOR create NONE FOR update WHERE fn::wp012_member_revoke_update($before,$after);"#),
        ]),
    ),
    (
        "DEFINE FIELD OVERWRITE revoker_credential_revision ON TABLE member_enrollments ",
        Inverse::Fragments(&[
            (r#"    PERMISSIONS FOR select FULL FOR create NONE FOR update WHERE $this.status = 'revoked' AND fn::wp012_member_revoke_read($this);"#,
             r#"    PERMISSIONS FOR select FULL FOR create NONE FOR update WHERE fn::wp012_member_revoke_update($before,$after);"#),
        ]),
    ),
    (
        "DEFINE FIELD OVERWRITE revoked_at ON TABLE member_enrollments ",
        Inverse::Fragments(&[
            (r#"    PERMISSIONS FOR select FULL FOR create NONE FOR update WHERE $this.status = 'revoked' AND fn::wp012_member_revoke_read($this);"#,
             r#"    PERMISSIONS FOR select FULL FOR create NONE FOR update WHERE fn::wp012_member_revoke_update($before,$after);"#),
        ]),
    ),
    // DX-172-FN-ISOLATED-VARS-01: SurrealDB 3.2.0 isolates custom-function bodies on the compute
    // path, so these declarations pass formerly ambient query bindings as explicit
    // trailing `any` parameters. Each inverse is the unchanged revision 171 text.
    (
        "DEFINE TABLE OVERWRITE documents ",
        Inverse::Previous(r#"DEFINE TABLE OVERWRITE documents SCHEMAFULL PERMISSIONS FOR select WHERE fn::wp012_model_lane_navigation_memory_document_metadata_access($this) FOR create, update, delete NONE;"#),
    ),
    (
        "DEFINE FIELD OVERWRITE workspace_id ON TABLE documents ",
        Inverse::Previous(r#"DEFINE FIELD OVERWRITE workspace_id ON TABLE documents TYPE record<workspaces> ASSERT record::exists($value) REFERENCE ON DELETE CASCADE PERMISSIONS FOR select WHERE fn::wp012_model_lane_navigation_memory_document_metadata_access($this);"#),
    ),
    (
        "DEFINE TABLE OVERWRITE blocks ",
        Inverse::Previous(r#"DEFINE TABLE OVERWRITE blocks SCHEMAFULL PERMISSIONS FOR select WHERE fn::wp012_model_lane_navigation_memory_block_metadata_access($this) FOR create, update, delete NONE;"#),
    ),
    (
        "DEFINE FIELD OVERWRITE document_id ON TABLE blocks ",
        Inverse::Previous(r#"DEFINE FIELD OVERWRITE document_id ON TABLE blocks TYPE record<documents> ASSERT record::exists($value) REFERENCE ON DELETE CASCADE PERMISSIONS FOR select WHERE fn::wp012_model_lane_navigation_memory_block_metadata_access($this);"#),
    ),
    (
        "DEFINE FIELD OVERWRITE created_at ON TABLE blocks ",
        Inverse::Previous(r#"DEFINE FIELD OVERWRITE created_at ON TABLE blocks TYPE datetime DEFAULT time::now() PERMISSIONS FOR select WHERE fn::wp012_model_lane_navigation_memory_block_metadata_access($this);"#),
    ),
    (
        "DEFINE FIELD OVERWRITE updated_at ON TABLE blocks ",
        Inverse::Previous(r#"DEFINE FIELD OVERWRITE updated_at ON TABLE blocks TYPE datetime DEFAULT time::now() PERMISSIONS FOR select WHERE fn::wp012_model_lane_navigation_memory_block_metadata_access($this);"#),
    ),
    (
        "DEFINE FUNCTION OVERWRITE fn::wp012_engine_profile_session(",
        Inverse::Previous(r#"DEFINE FUNCTION OVERWRITE fn::wp012_engine_profile_session($row: object, $write: bool) {
    IF $row.job_id != NONE OR $row.engine_profile_binding = NONE { RETURN false; };
    LET $binding = $row.engine_profile_binding;
    LET $scope = $binding.scope;
    IF $scope.owner_account_id != record::id($auth.account_id) OR $scope.actor_principal_id != record::id($auth.principal_id)
        OR $scope.authenticated_session_id != record::id($auth.id) OR $scope.access_space_id != record::id($auth.access_space_id)
        OR !fn::mt109_has_workspace_access($scope.workspace_id, IF $write { 'update' } ELSE { 'read' }, IF $write { 'fs.write' } ELSE { 'fs.read' })
        OR !fn::wp012_engine_profile_snapshot($binding.snapshot) { RETURN false; };
    IF $write AND ($wp012_original_purpose != 'profile_session_write'
        OR $wp012_original_action NOT IN ['create', 'update'] OR $wp012_original_capability != 'fs.write') { RETURN false; };
    IF !$write AND $wp012_original_purpose NOT IN ['source_read', 'profile_session_write'] { RETURN false; };
    LET $run_key = crypto::sha256(string::join(['handshake.model-lane.authority.v1', 'run', $binding.run_id,
        $scope.owner_account_id, $scope.actor_principal_id, $scope.authenticated_session_id,
        $scope.access_space_id, $scope.workspace_id], '\u0000'));
    LET $lane_key = crypto::sha256(string::join(['handshake.model-lane.authority.v1', 'lane', $binding.lane_id,
        $scope.owner_account_id, $scope.actor_principal_id, $scope.authenticated_session_id,
        $scope.access_space_id, $scope.workspace_id], '\u0000'));
    LET $run_rows = SELECT * FROM type::record('model_lane_authority', $run_key);
    LET $lane_rows = SELECT * FROM type::record('model_lane_authority', $lane_key);
    IF array::len($run_rows) != 1 OR array::len($lane_rows) != 1 { RETURN false; };
    LET $run_row = $run_rows[0]; LET $lane_row = $lane_rows[0];
    IF !fn::wp012_model_lane_source_identity($run_row) OR !fn::wp012_model_lane_source_identity($lane_row)
        OR !fn::wp012_model_lane_original_operation($run_row) OR !fn::wp012_model_lane_original_operation($lane_row)
        OR $run_row.event_id != $binding.run_event_id OR $lane_row.event_id != $binding.lane_event_id { RETURN false; };
    LET $run = encoding::json::decode($run_row.record_json);
    LET $lane = encoding::json::decode($lane_row.record_json);
    LET $admission_key = crypto::sha256(string::join(['handshake.model-lane.authority.v1', 'launch_admission', $binding.run_id,
        $scope.owner_account_id, $scope.actor_principal_id, $scope.authenticated_session_id,
        $scope.access_space_id, $scope.workspace_id], '\u0000'));
    LET $origins = SELECT * FROM type::record('model_lane_authority', $admission_key);
    IF array::len($origins) != 1 OR !fn::wp012_model_lane_source_identity($origins[0]) { RETURN false; };
    LET $origin = encoding::json::decode($origins[0].record_json);
    IF $origin.session_declaration != $binding.declaration
        OR $origin.original_request.dexterity_launch.engine_profile_session != $binding.declaration
        OR $row.spawn_depth != $binding.declaration.spawn_depth
        OR $row.parameter_class != $binding.declaration.parameter_class
        OR $row.execution_mode != 'SINGLE_MODEL_MULTI_ROLE' OR $row.memory_policy != 'EPHEMERAL'
        OR $binding.declaration.execution_mode != $row.execution_mode OR $binding.declaration.memory_policy != $row.memory_policy
        OR record::id($row.parent_session_id) != $origin.original_request.parent_session_id { RETURN false; };
    RETURN $run.run_id = $binding.run_id AND $lane.run_id = $run.run_id AND $lane.lane_id = $binding.lane_id
        AND $lane.lane_id IN $run.lane_ids AND $lane.model_session_id = record::id($row.id)
        AND $run.engine_profile = $binding.snapshot AND $lane.engine_profile = $binding.snapshot
        AND $row.model_id = $binding.snapshot.profile.model.id AND $row.backend = $lane.backend
        AND $row.wp_id = $run.work_packet_id AND $row.mt_id = $run.micro_task_id
        AND $lane.locus_binding.model_session_id = record::id($row.id)
        AND $lane.locus_binding.work_packet_id = $run.work_packet_id
        AND $lane.locus_binding.micro_task_id = $run.micro_task_id
        AND $lane.locus_binding.task_board_id = $run.task_board_id
        AND $lane.locus_binding.owner_session = $run.owner_session
        AND $lane.process_ownership_ref != NONE AND $lane.no_os_process_reason_ref = NONE;
};"#),
    ),
    (
        "DEFINE TABLE OVERWRITE model_sessions ",
        Inverse::Previous(r#"DEFINE TABLE OVERWRITE model_sessions SCHEMAFULL PERMISSIONS FOR select WHERE fn::mt154_job_access(job_id.entity_refs, job_id.job_inputs, 'read', 'fs.read') OR fn::mt154_job_access(job_id.entity_refs, job_id.job_inputs, 'read', 'fr.read') OR fn::wp012_engine_profile_session($this, false) FOR create, update WHERE fn::mt154_job_access(job_id.entity_refs, job_id.job_inputs, 'update', 'fs.write') OR fn::wp012_engine_profile_session($this, true) FOR delete NONE;"#),
    ),
    (
        "DEFINE EVENT OVERWRITE engine_profile_session_origin_guard ON TABLE model_sessions\n",
        Inverse::Previous(r#"DEFINE EVENT OVERWRITE engine_profile_session_origin_guard ON TABLE model_sessions
    WHEN $event IN ['CREATE', 'UPDATE'] AND ($after.engine_profile_binding != NONE OR $before.engine_profile_binding != NONE) THEN {
        IF ($event = 'CREATE' AND $after.state != 'CREATED')
            OR $after.job_id != NONE OR !fn::wp012_engine_profile_session($after, true)
            OR ($event = 'UPDATE' AND ($before.engine_profile_binding != $after.engine_profile_binding
                OR $before.model_id != $after.model_id OR $before.backend != $after.backend
                OR $before.wp_id != $after.wp_id OR $before.mt_id != $after.mt_id
                OR $before.parent_session_id != $after.parent_session_id)) {
            THROW 'ENGINE_PROFILE_SESSION_ORIGIN_MISMATCH';
        };
        IF $event = 'UPDATE' AND $before.state != $after.state
            AND !(($before.state = 'CREATED' AND $after.state IN ['ACTIVE', 'FAILED', 'CANCELLED'])
                OR ($before.state = 'ACTIVE' AND $after.state IN ['COMPLETED', 'FAILED', 'CANCELLED'])) {
            THROW 'ENGINE_PROFILE_SESSION_TRANSITION_INVALID';
        };
        IF $event = 'UPDATE' AND $before.state IN ['COMPLETED', 'FAILED', 'CANCELLED']
            AND $before != $after { THROW 'ENGINE_PROFILE_SESSION_ALREADY_TERMINAL'; };
        IF $after.state IN ['COMPLETED', 'FAILED', 'CANCELLED']
            AND ($after.closed_at = NONE OR $after.close_reason = NONE OR string::trim($after.close_reason) = ''
                OR $after.closed_by_actor != string::concat('principal://', record::id($auth.principal_id))) {
            THROW 'ENGINE_PROFILE_SESSION_TERMINAL_ATTRIBUTION_REQUIRED';
        };
    };"#),
    ),
    (
        "DEFINE FUNCTION OVERWRITE fn::wp012_navigation_receipt_semantics(",
        Inverse::Previous(r#"DEFINE FUNCTION OVERWRITE fn::wp012_navigation_receipt_semantics($row: object) {
    IF $wp012_recovery_discovery_only = true { RETURN NONE; };
    IF $row.aggregate_type NOT IN ['knowledge_crdt_ai_edit_proposal', 'knowledge_ai_edit_promotion']
        OR $row.event_type NOT IN ['AI_EDIT_PROPOSAL_RECORDED', 'AI_EDIT_PROPOSAL_DECIDED', 'PROMOTION_REQUESTED', 'PROMOTION_ACCEPTED']
        OR ($row.aggregate_type = 'knowledge_crdt_ai_edit_proposal' AND ($row.source_component != 'model_lane_crdt' OR $row.event_type NOT IN ['AI_EDIT_PROPOSAL_RECORDED', 'AI_EDIT_PROPOSAL_DECIDED']))
        OR ($row.aggregate_type = 'knowledge_ai_edit_promotion' AND ($row.source_component != 'knowledge_crdt_ai_edit_proposal' OR $row.event_type NOT IN ['PROMOTION_REQUESTED', 'PROMOTION_ACCEPTED'])) { RETURN NONE; };
    LET $keys = IF $row.event_type = 'AI_EDIT_PROPOSAL_RECORDED' {
        ['schema_id', 'proposal_id', 'diff_sha256']
    } ELSE IF $row.event_type = 'PROMOTION_REQUESTED' {
        ['schema_id', 'proposal_id', 'diff_sha256', 'base_update_seq', 'base_state_vector', 'decided_by']
    } ELSE IF $row.event_type = 'PROMOTION_ACCEPTED' {
        ['schema_id', 'proposal_id', 'review_state', 'decided_by', 'diff_sha256', 'applied_update_id', 'applied_update_sha256']
    } ELSE IF $row.payload.application_evidence != NONE AND $row.payload.application_evidence != NULL {
        ['schema_id', 'proposal_id', 'applied_update_id', 'applied_update_sha256', 'approved_diff_sha256', 'application_evidence']
    } ELSE {
        ['schema_id', 'document_id', 'crdt_document_id', 'recorded_event_id', 'reviewer_principal_id',
        'reviewer_authenticated_session_id', 'reviewer_action', 'reviewer_capability_id', 'reviewer_resource_id',
        'reviewer_grant_id', 'proposal_id', 'review_state']
    };
    LET $input = {
        schema_id: 'hsk.model_lane_navigation_receipt_input@1',
        proposal_id: $row.payload.proposal_id,
        diff_sha256: $row.payload.diff_sha256,
        document_id: $row.payload.document_id,
        crdt_document_id: $row.payload.crdt_document_id,
        recorded_event_id: $row.payload.recorded_event_id,
        reviewer_principal_id: $row.payload.reviewer_principal_id,
        reviewer_authenticated_session_id: $row.payload.reviewer_authenticated_session_id,
        reviewer_action: $row.payload.reviewer_action,
        reviewer_capability_id: $row.payload.reviewer_capability_id,
        reviewer_resource_id: $row.payload.reviewer_resource_id,
        reviewer_grant_id: $row.payload.reviewer_grant_id,
        review_state: $row.payload.review_state,
        applied_update_id: $row.payload.applied_update_id,
        applied_update_sha256: $row.payload.applied_update_sha256,
        approved_diff_sha256: $row.payload.approved_diff_sha256,
        base_state_vector: $row.payload.base_state_vector,
        decided_by: $row.payload.decided_by,
        base_update_seq: $row.payload.base_update_seq,
        application_evidence: IF $row.payload.application_evidence = NONE { NONE } ELSE { {
            schema_id: $row.payload.application_evidence.schema_id,
            operation: $row.payload.application_evidence.operation,
            proposal_id: $row.payload.application_evidence.proposal_id,
            document_id: $row.payload.application_evidence.document_id,
            crdt_document_id: $row.payload.application_evidence.crdt_document_id,
            recorded_event_id: $row.payload.application_evidence.recorded_event_id,
            approval_event_id: $row.payload.application_evidence.approval_event_id,
            base_update_id: $row.payload.application_evidence.base_update_id,
            base_snapshot_id: $row.payload.application_evidence.base_snapshot_id,
            base_snapshot_event_id: $row.payload.application_evidence.base_snapshot_event_id,
            base_update_event_id: $row.payload.application_evidence.base_update_event_id,
            update_id: $row.payload.application_evidence.update_id,
            update_event_id: $row.payload.application_evidence.update_event_id,
            approved_diff_sha256: $row.payload.application_evidence.approved_diff_sha256,
            yjs_update_sha256: $row.payload.application_evidence.yjs_update_sha256,
            canonical_base_materialization_sha256: $row.payload.application_evidence.canonical_base_materialization_sha256,
            canonical_post_materialization_sha256: $row.payload.application_evidence.canonical_post_materialization_sha256,
            base_update_seq: $row.payload.application_evidence.base_update_seq,
            update_seq: $row.payload.application_evidence.update_seq,
            approval_event_sequence: $row.payload.application_evidence.approval_event_sequence,
            update_event_sequence: $row.payload.application_evidence.update_event_sequence,
            path: $row.payload.application_evidence.path
        } }
    };
    RETURN object::from_entries(array::filter(object::entries($input), |$entry| { $entry[0] IN $keys AND $entry[1] != NONE AND $entry[1] != NULL }));
};"#),
    ),
    (
        "DEFINE FIELD OVERWRITE navigation_semantic_input ON TABLE kernel_event_ledger ",
        Inverse::Previous(r#"DEFINE FIELD OVERWRITE navigation_semantic_input ON TABLE kernel_event_ledger TYPE option<object>
    VALUE fn::wp012_navigation_receipt_semantics($this)
    ASSERT $value = fn::wp012_navigation_receipt_semantics($this)
    PERMISSIONS FOR select WHERE $wp012_recovery_discovery_only != true AND ($wp012_original_purpose = 'navigation_read'
        AND fn::wp012_model_lane_navigation_receipt_input_access($this));"#),
    ),
    (
        "DEFINE TABLE OVERWRITE kernel_process_lifecycle ",
        Inverse::Previous(r#"DEFINE TABLE OVERWRITE kernel_process_lifecycle SCHEMAFULL PERMISSIONS FOR select WHERE (fn::wp012_palmistry_watcher_start($this, false) OR fn::wp012_model_registry_process_read($this)) FOR create WHERE fn::wp012_palmistry_watcher_start($this, true) FOR update, delete NONE;"#),
    ),
    (
        "DEFINE TABLE OVERWRITE fems_memory_packs ",
        Inverse::Previous(r#"DEFINE TABLE OVERWRITE fems_memory_packs SCHEMAFULL
    PERMISSIONS FOR select WHERE fn::mt109_has_grant('memory_pack', record::id(workspace_id), 'read', 'memory.read')
                    OR fn::wp012_model_lane_navigation_memory_metadata_access($this)
                FOR create, update WHERE fn::mt109_has_grant('memory_pack', record::id(workspace_id), 'create', 'memory.commit')
                FOR delete NONE;"#),
    ),
    (
        "DEFINE FIELD OVERWRITE pack ON TABLE fems_memory_packs ",
        Inverse::Previous(r#"DEFINE FIELD OVERWRITE pack ON TABLE fems_memory_packs TYPE object FLEXIBLE
    PERMISSIONS FOR select WHERE $wp012_original_purpose != 'navigation_read' OR fn::wp012_model_lane_navigation_memory_raw_access($this, { owner_account_id: record::id($auth.account_id), actor_principal_id: record::id($auth.principal_id), authenticated_session_id: record::id($auth.id), access_space_id: record::id($auth.access_space_id), workspace_id: $wp012_original_workspace }, $navigation_selection);"#),
    ),
    (
        "DEFINE FIELD OVERWRITE pack.* ON TABLE fems_memory_packs ",
        Inverse::Previous(r#"DEFINE FIELD OVERWRITE pack.* ON TABLE fems_memory_packs TYPE any
    PERMISSIONS FOR select WHERE $wp012_original_purpose != 'navigation_read' OR fn::wp012_model_lane_navigation_memory_raw_access($this, { owner_account_id: record::id($auth.account_id), actor_principal_id: record::id($auth.principal_id), authenticated_session_id: record::id($auth.id), access_space_id: record::id($auth.access_space_id), workspace_id: $wp012_original_workspace }, $navigation_selection);"#),
    ),
    (
        "DEFINE FIELD OVERWRITE navigation_memory_pack_id ON TABLE fems_memory_packs ",
        Inverse::Previous(r#"DEFINE FIELD OVERWRITE navigation_memory_pack_id ON TABLE fems_memory_packs TYPE string
    VALUE $this.pack.pack_id ASSERT $value = $this.pack_id AND $value = record::id($this.id)
    PERMISSIONS FOR select WHERE fn::wp012_model_lane_navigation_memory_metadata_access($this);"#),
    ),
    (
        "DEFINE FIELD OVERWRITE navigation_memory_pack_hash ON TABLE fems_memory_packs ",
        Inverse::Previous(r#"DEFINE FIELD OVERWRITE navigation_memory_pack_hash ON TABLE fems_memory_packs TYPE string
    VALUE $this.pack.memory_pack_hash ASSERT string::len($value) = 64 AND $value = $this.pack.memory_pack_hash
    PERMISSIONS FOR select WHERE fn::wp012_model_lane_navigation_memory_metadata_access($this);"#),
    ),
    (
        "DEFINE FIELD OVERWRITE navigation_memory_source_membership ON TABLE fems_memory_packs ",
        Inverse::Previous(r#"DEFINE FIELD OVERWRITE navigation_memory_source_membership ON TABLE fems_memory_packs TYPE array<object> FLEXIBLE
    VALUE fn::wp012_model_lane_navigation_memory_membership($this.pack)
    ASSERT $value = fn::wp012_model_lane_navigation_memory_membership($this.pack)
    PERMISSIONS FOR select WHERE fn::wp012_model_lane_navigation_memory_metadata_access($this);"#),
    ),
    (
        "DEFINE FUNCTION OVERWRITE fn::mt120_workspace_delete(",
        Inverse::Fragments(&[(r#"        } ELSE IF !fn::mt167_module_node($entity.entity_kind, $entity.entity_key, $entity.primary_source_id)
            AND ($entity.primary_source_id = NONE OR $entity.primary_source_id.workspace_id != $workspace OR !fn::mt109_has_grant('knowledge_source', record::id($entity.primary_source_id), 'delete', 'fs.write')) { RETURN false; };
"#, r#"        } ELSE IF $entity.primary_source_id = NONE OR $entity.primary_source_id.workspace_id != $workspace OR !fn::mt109_has_grant('knowledge_source', record::id($entity.primary_source_id), 'delete', 'fs.write') { RETURN false; };
"#), (r#"    (SELECT * FROM protected_resources WHERE parent_resource_id IN $child_resource_ids));
LET $mt121_resource_ids = $resources.id;
    -- MT-172: a job stores its artifact directly under the workspace and makes no grant on it, so nobody could delete
    -- the workspace afterwards. For such an artifact the delete right on the workspace is enough. As soon as anybody
    -- holds or held a grant on it, it needs a delete grant like every other kind. All other checks hold for it too.
LET $job_artifacts = $child_resources[WHERE resource_kind = 'artifact' AND creator_grant_id = NONE].id;
LET $granted_artifacts = IF array::len($job_artifacts) = 0 { [] } ELSE { LET $granted = (SELECT VALUE resource_id FROM resource_grants WHERE resource_id IN $job_artifacts); $granted };
LET $ungranted_artifacts = array::complement($job_artifacts, $granted_artifacts);
FOR $owned IN $resources {
"#, r#"    (SELECT * FROM protected_resources WHERE parent_resource_id IN $child_resource_ids));
LET $mt121_resource_ids = $resources.id;
FOR $owned IN $resources {
"#), (r#"    -- MT-172: a watcher of the workspace has no delete grant and does not stop the delete, whoever registered it.
    IF $owned.resource_kind != 'flight_recorder' AND $owned_id NOT IN $ungranted_artifacts
        AND !($owned.resource_kind = 'palmistry_watcher' AND $owned.parent_resource_id = $resource) {
        LET $child_grant_candidates"#, r#"    IF $owned.resource_kind != 'flight_recorder' {
        LET $child_grant_candidates"#), (r#"        IF array::len($child_grants) = 0 { RETURN false; };
    } ELSE IF $owned.resource_kind = 'flight_recorder' {
"#, r#"        IF array::len($child_grants) = 0 { RETURN false; };
    } ELSE {
"#), (r#"-- MT-172: a link of an Atelier item to a block of the workspace does not refuse the delete. The delete removes the link
-- itself, whoever made it, before the blocks; the table lets the holder of the delete right do that. The item stays.
"#, r#"IF array::len(SELECT id FROM atelier_intake_item_loom_projection WHERE workspace_id = $workspace) > 0 { RETURN false; };
"#), (r#"    -- MT-172: every search stores a trace with its result set and results. They belong to the workspace and go with it.
    -- A trace of any other writer, account or access space still refuses. The receipts in the ledger stay.
IF array::len(SELECT id FROM knowledge_retrieval_traces WHERE workspace_id = $workspace AND (trace_receipt_event_id.source_component = 'loom_search::surreal_search' AND trace_receipt_event_id.workspace_id = $external AND owner_account_id = record::id($account) AND access_space_id = record::id($space)) != true) > 0 { RETURN false; };
"#, r#"IF array::len(SELECT id FROM knowledge_retrieval_traces WHERE workspace_id = $workspace) > 0 { RETURN false; };
"#), (r#"IF array::len(SELECT id FROM knowledge_ingestion_repair_queue WHERE receipt_id IN (SELECT VALUE id FROM knowledge_ingestion_receipts WHERE workspace_id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };
IF array::len(SELECT id FROM knowledge_ingestion_repair_queue WHERE resolved_receipt_id IN (SELECT VALUE id FROM knowledge_ingestion_receipts WHERE workspace_id = $workspace) AND (workspace_id = $workspace) != true) > 0 { RETURN false; };
"#, "")]),
    ),
    (
        "DEFINE FUNCTION OVERWRITE fn::mt120_document_delete(",
        Inverse::Fragments(&[(r#"    -- MT-172: the folder memberships and the origin (bridge) of the own block of the document go with it by cascade.
    -- Only such a row of another workspace refuses the delete.
    IF array::len(SELECT id FROM knowledge_sources WHERE loom_block_id = $block) > 0
        OR array::len(SELECT id FROM loom_block_knowledge_bridge WHERE block_id = $block AND (workspace_id = $ws) != true) > 0
        OR array::len(SELECT id FROM loom_folder_members WHERE block_id = $block AND (workspace_id = $ws AND folder_id.workspace_id = $ws) != true) > 0
"#, r#"    IF array::len(SELECT id FROM knowledge_sources WHERE loom_block_id = $block) > 0
        OR array::len(SELECT id FROM loom_block_knowledge_bridge WHERE block_id = $block) > 0
        OR array::len(SELECT id FROM loom_folder_members WHERE block_id = $block) > 0
"#), (r#"    -- MT-172: an end without a document needs the write right on that block, an end with one the right on the document.
    FOR $edge IN (SELECT * FROM loom_edges WHERE source_block_id = $block OR target_block_id = $block) {
"#, r#"    FOR $edge IN (SELECT * FROM loom_edges WHERE source_block_id = $block OR target_block_id = $block) {
"#), (r#"            OR !fn::mt120_loom_endpoint_access($edge.source_block_id, $workspace, 'update', 'fs.write')
            OR !fn::mt120_loom_endpoint_access($edge.target_block_id, $workspace, 'update', 'fs.write') { RETURN false; };
"#, r#"            OR $edge.source_block_id.source_rich_document_id = NONE OR $edge.target_block_id.source_rich_document_id = NONE
            OR !fn::mt120_document_access(record::id($edge.source_block_id.source_rich_document_id), $workspace, 'update', 'fs.write')
            OR !fn::mt120_document_access(record::id($edge.target_block_id.source_rich_document_id), $workspace, 'update', 'fs.write') { RETURN false; };
"#), (r#"    -- MT-172: the delete only marks the index source as stale; that needs the right that its table asks for an update.
    FOR $source IN (SELECT * FROM knowledge_sources WITH INDEX idx_knowledge_sources_rich_document WHERE workspace_id = $ws AND source_kind = 'rich_document' AND provenance.rich_document_id = $document AND type::is_string(provenance.rich_document_id)) {
        IF !fn::mt109_has_grant('knowledge_source', record::id($source.id), 'update', 'memory.propose') { RETURN false; };
"#, r#"    FOR $source IN (SELECT * FROM knowledge_sources WHERE workspace_id = $ws AND source_kind = 'rich_document' AND provenance.rich_document_id = $document) {
        IF !fn::mt109_has_grant('knowledge_source', record::id($source.id), 'update', 'fs.write') { RETURN false; };
"#)]),
    ),
    (
        "DEFINE FIELD OVERWRITE navigation_memory_source_membership.*.* ON TABLE fems_memory_packs ",
        Inverse::Previous(r#"DEFINE FIELD OVERWRITE navigation_memory_source_membership.*.* ON TABLE fems_memory_packs TYPE any PERMISSIONS FOR select WHERE fn::wp012_model_lane_navigation_memory_metadata_access($this);"#),
    ),
    (
        "DEFINE FUNCTION OVERWRITE fn::wp012_search_contributors(",
        Inverse::Previous(r#"DEFINE FUNCTION OVERWRITE fn::wp012_search_contributors($manifest: array<object>, $workspace: string) {
    LET $keys = array::map($manifest, |$item| IF $item.kind = 'index' { 'index:' + $item.block_id } ELSE { 'edge:' + $item.edge_id });
    IF array::len(array::distinct($keys)) != array::len($manifest) { RETURN false; };
    FOR $item IN $manifest {
        IF $item.kind = 'index' {
            IF array::sort(object::keys($item)) != ['block_id', 'index_event_id', 'index_fingerprint', 'kind'] OR !type::is_string($item.block_id) OR string::trim($item.block_id) = '' OR !type::is_string($item.index_event_id) OR string::trim($item.index_event_id) = '' OR string::len($item.index_fingerprint) != 64 { RETURN false; };
            LET $source = (SELECT block_id, mutation_fingerprint, index_event_id, lifecycle_state FROM loom_block_search_index WHERE id = type::record('loom_block_search_index', $item.block_id) AND workspace_id = type::record('workspaces', $workspace));
            IF array::len($source) != 1 OR $source[0].lifecycle_state != 'active'
                OR $source[0].mutation_fingerprint != $item.index_fingerprint
                OR record::id($source[0].index_event_id) != $item.index_event_id
                OR !fn::mt120_loom_endpoint_access($source[0].block_id, $workspace, 'read', 'fs.read') { RETURN false; };
        } ELSE IF $item.kind = 'edge' {
            IF array::sort(object::keys($item)) != ['edge_id', 'edge_type', 'kind', 'receipt_event_id', 'source_block_id', 'target_block_id'] OR !type::is_string($item.edge_id) OR string::trim($item.edge_id) = '' OR !type::is_string($item.receipt_event_id) OR string::trim($item.receipt_event_id) = '' { RETURN false; };
            LET $source = (SELECT source_block_id, target_block_id, edge_type, event_ledger_event_id FROM loom_edges WHERE id = type::record('loom_edges', $item.edge_id) AND workspace_id = type::record('workspaces', $workspace));
            IF array::len($source) != 1 OR record::id($source[0].source_block_id) != $item.source_block_id
                OR record::id($source[0].target_block_id) != $item.target_block_id OR $source[0].edge_type != $item.edge_type
                OR record::id($source[0].event_ledger_event_id) != $item.receipt_event_id
                OR !fn::mt120_loom_endpoint_access($source[0].source_block_id, $workspace, 'read', 'fs.read')
                OR !fn::mt120_loom_endpoint_access($source[0].target_block_id, $workspace, 'read', 'fs.read') { RETURN false; };
        } ELSE { RETURN false; };
    };
    RETURN fn::mt109_has_workspace_access($workspace, 'read', 'fs.read');
};"#),
    ),
    (
        "DEFINE FUNCTION OVERWRITE fn::wp012_search_evidence(",
        Inverse::Fragments(&[(
            "        -- fn::wp012_api_receipt below asks the rights to all contributors, for the same manifest and the same workspace.\n",
            "        OR !fn::wp012_search_contributors($row.contributor_manifest, record::id($row.workspace_id))\n",
        )]),
    ),
    (
        "DEFINE FUNCTION OVERWRITE fn::wp012_api_receipt(",
        Inverse::Previous(r#"DEFINE FUNCTION OVERWRITE fn::wp012_api_receipt($resource: option<record<protected_resources>>, $session: option<record<authenticated_sessions>>, $capability: option<string>, $action: option<string>, $wsids: array<string>, $event: string, $source: string, $aggregate: string, $aggregate_id: string, $payload: object, $actor_kind: string, $actor_id: string, $write: bool) {
    IF array::len($wsids) != 1 OR $payload.workspace_id != $wsids[0]
        OR !fn::wp012_exact_loom_scope($payload.owner_account_id, $payload.actor_principal_id, $payload.authenticated_session_id, $payload.access_space_id, $wsids[0])
        OR $session != $auth.id OR $actor_kind != $auth.principal_id.actor_kind OR $actor_id != $auth.principal_id.actor_id
        OR $resource = NONE OR $resource.resource_kind != 'workspace' OR $resource.external_resource_id != $wsids[0]
        OR $resource.owner_account_id != $auth.account_id OR $resource.access_space_id != $auth.access_space_id { RETURN false; };
    IF $event = 'FLIGHT_RECORDER_MIRROR_RECORDED' AND $source = 'capability_registry_workflow' AND $aggregate = 'capability_registry_publication' {
        IF array::sort(object::keys($payload)) != ['access_space_id', 'actor_principal_id', 'authenticated_session_id', 'binding', 'envelope', 'envelope_sha256', 'fr_event_id', 'operation_id', 'owner_account_id', 'receipt_kind', 'schema', 'workspace_id']
            OR array::sort(object::keys($payload.binding)) != ['approval_sha256', 'baseline_sha256', 'configuration_sha256', 'diff_sha256', 'draft_sha256', 'job_id', 'normative_sha256', 'path_sha256', 'trace_id', 'workflow_id']
            OR array::sort(object::keys($payload.envelope)) != ['access_space_id', 'action', 'actions', 'actor_id', 'actor_kind', 'actor_principal_id', 'authenticated_session_id', 'capability_id', 'capability_ids', 'capability_profile_id', 'delegation_chain', 'grant_expires_at', 'grant_id', 'grant_version', 'owner_account_id', 'policy_versions', 'principal_capabilities', 'resource_id', 'revocation_epochs', 'session_capabilities', 'session_expires_at', 'workspace_id']
            OR $payload.schema != 'capability_registry_publication@1'
            OR $payload.receipt_kind != 'capability_registry_publication_committed'
            OR $aggregate_id != $payload.operation_id OR !type::is_string($payload.operation_id) OR string::len($payload.operation_id) != 36
            OR !type::is_string($payload.fr_event_id) OR string::len($payload.fr_event_id) != 36
            OR $capability != 'fs.write' OR $action NOT IN ['create', 'update']
            OR $auth.principal_id.capability_profile_id != 'Operator'
            OR $payload.envelope.capability_profile_id != 'Operator'
            OR $payload.envelope.resource_id != record::id($resource)
            OR $payload.envelope.capability_id != $capability OR $payload.envelope.action != $action
            OR $payload.envelope.owner_account_id != $payload.owner_account_id
            OR $payload.envelope.actor_principal_id != $payload.actor_principal_id
            OR $payload.envelope.actor_kind != $actor_kind OR $payload.envelope.actor_id != $actor_id
            OR $payload.envelope.authenticated_session_id != $payload.authenticated_session_id
            OR $payload.envelope.access_space_id != $payload.access_space_id
            OR $payload.envelope.workspace_id != $payload.workspace_id
            OR crypto::sha256(encoding::json::encode($payload.envelope)) != $payload.envelope_sha256 { RETURN false; };
        FOR $key IN ['approval_sha256', 'baseline_sha256', 'configuration_sha256', 'diff_sha256', 'draft_sha256', 'normative_sha256', 'path_sha256'] {
            IF !type::is_string($payload.binding[$key]) OR string::len($payload.binding[$key]) != 64 { RETURN false; };
        };
        IF !type::is_string($payload.binding.job_id) OR string::len($payload.binding.job_id) != 36
            OR !type::is_string($payload.binding.trace_id) OR string::len($payload.binding.trace_id) != 36
            OR !type::is_string($payload.binding.workflow_id) OR string::len($payload.binding.workflow_id) != 36
            OR !type::is_string($payload.envelope.grant_id) OR string::trim($payload.envelope.grant_id) = '' { RETURN false; };
        LET $grants = SELECT * FROM resource_grants WHERE id = type::record('resource_grants', $payload.envelope.grant_id);
        IF array::len($grants) != 1 { RETURN false; };
        LET $grant = $grants[0];
        RETURN $grant.account_id = $auth.account_id AND $grant.principal_id = $auth.principal_id
            AND $grant.access_space_id = $auth.access_space_id AND $grant.resource_id = $resource
            AND $resource.created_by_principal_id.status = 'enabled'
            AND ($auth.principal_id.delegated_capabilities CONTAINS '*' OR $auth.principal_id.delegated_capabilities CONTAINS $capability)
            AND $grant.status = 'active' AND $grant.revoked_at = NONE AND ($grant.expires_at = NONE OR $grant.expires_at > time::now())
            AND $grant.grant_version = $payload.envelope.grant_version
            AND $grant.actions = $payload.envelope.actions AND $grant.capability_ids = $payload.envelope.capability_ids
            AND $grant.actions CONTAINS $action AND $grant.capability_ids CONTAINS $capability
            AND $grant.delegation_chain = $payload.envelope.delegation_chain AND $grant.delegation_chain = $auth.delegation_chain
            AND $auth.id.delegated_capabilities = $payload.envelope.session_capabilities
            AND $auth.principal_id.delegated_capabilities = $payload.envelope.principal_capabilities
            AND $payload.envelope.policy_versions = [$grant.policy_version, $resource.policy_version, $auth.account_id.policy_version, $auth.principal_id.policy_version, $auth.access_space_id.policy_version, $auth.id.policy_version]
            AND $payload.envelope.revocation_epochs = [$auth.account_id.revocation_epoch, $auth.principal_id.revocation_epoch, $auth.access_space_id.revocation_epoch, $auth.id.account_revocation_epoch, $auth.id.principal_revocation_epoch, $auth.id.space_revocation_epoch]
            AND $resource.policy_version <= $grant.policy_version AND $grant.policy_version <= $auth.policy_version
            AND ($grant.expires_at = NONE AND $payload.envelope.grant_expires_at = NULL OR $grant.expires_at != NONE AND $grant.expires_at = type::datetime($payload.envelope.grant_expires_at))
            AND $auth.id.expires_at = type::datetime($payload.envelope.session_expires_at)
            AND fn::mt109_ledger_access($resource, $session, $capability, $action);
    };
    IF $event = 'ENGINE_PROFILE_MUTATION_RECORDED' AND $source = 'engine_profiles'
        AND $aggregate = 'engine_profile_registry' {
        IF $capability != 'fs.write' OR $action != 'update'
            OR !fn::wp012_engine_profile_transition($payload) { RETURN false; };
        LET $scope = { owner_account_id: $payload.owner_account_id,
            actor_principal_id: $payload.actor_principal_id,
            access_space_id: $payload.access_space_id, workspace_id: $payload.workspace_id };
        IF crypto::sha256(encoding::json::encode($scope)) != $aggregate_id { RETURN false; };
        IF !$write { RETURN fn::mt109_has_workspace_access($wsids[0], 'read', 'fs.read'); };
        LET $rows = SELECT data FROM engine_profile_registry
            WHERE id = type::record('engine_profile_registry', $aggregate_id);
        IF ($payload.before = NULL AND array::len($rows) != 0)
            OR ($payload.before != NULL AND (array::len($rows) != 1 OR $rows[0].data != $payload.before)) {
            RETURN false;
        };
        RETURN fn::mt109_ledger_access($resource, $session, $capability, $action)
            AND fn::mt109_has_workspace_access($wsids[0], 'update', 'fs.write');
    };
    IF $source = 'model_runtime_registry' AND $aggregate = 'model_runtime_active_selection'
        AND $event IN ['MODEL_RUNTIME_SELECTION_RECORDED', 'MODEL_RUNTIME_SELECTION_REBOUND'] {
        RETURN $aggregate_id = $payload.purpose AND $capability = 'fs.write' AND $action IN ['create', 'update']
            AND fn::wp012_model_registry_request($payload, $write)
            AND fn::wp012_model_registry_active_payload($payload, $event, $write)
            AND ($event != 'MODEL_RUNTIME_SELECTION_REBOUND' OR ($action = 'update' AND $actor_kind = 'operator'))
            AND (!$write OR ($wp012_original_resource = record::id($resource)
                AND $wp012_original_action = $action AND $wp012_original_capability = $capability));
    };
    IF $source = 'model_runtime_registry' AND $aggregate = 'model_runtime_registry'
        AND $event = 'MODEL_RUNTIME_SELECTION_REBOUND' {
        RETURN $capability = 'fs.write' AND $action = 'update' AND $actor_kind = 'operator'
            AND fn::wp012_model_registry_rebind_payload($payload)
            AND fn::wp012_model_registry_request($payload, $write)
            AND (!$write OR ($wp012_original_resource = record::id($resource)
                AND $wp012_original_action = 'update' AND $wp012_original_capability = 'fs.write'
                AND $auth.principal_id.actor_kind = 'operator'));
    };
    IF $event = 'MODEL_RUNTIME_SELECTION_RECORDED' AND $source = 'model_runtime_registry' AND $aggregate = 'model_runtime_registry'
        AND $aggregate_id = $payload.registry_row_id AND $payload.selection_revision = 1
        AND $payload.action = 'model_runtime_selection_recorded' AND string::len($payload.artifact_sha256) = 64
        AND string::len($payload.mutation_fingerprint) = 64 {
        RETURN $capability = 'fs.write' AND $action = 'create'
            AND IF $write { fn::mt109_ledger_access($resource, $session, $capability, $action) AND fn::mt109_has_workspace_access($wsids[0], 'create', 'fs.write') }
                ELSE { fn::mt109_has_workspace_access($wsids[0], 'read', 'fs.read') OR ($wp012_original_action IN ['create', 'update'] AND $wp012_original_capability = 'fs.write' AND fn::wp012_model_registry_request($payload, true)) };
    };
    RETURN $event = 'KNOWLEDGE_RETRIEVAL_TRACE_RECORDED' AND $source = 'loom_search::surreal_search' AND $aggregate = 'loom_search_result_set'
        AND $payload.action = 'loom_search_result_set_recorded' AND $payload.result_set_id = $aggregate_id
        AND string::len($payload.query_fingerprint) = 64 AND string::len($payload.result_set_fingerprint) = 64
        AND $capability = 'fs.read' AND $action = 'read'
        AND fn::mt109_ledger_access($resource, $session, $capability, $action)
        AND type::is_array($payload.contributor_manifest) AND fn::wp012_search_contributors($payload.contributor_manifest, $wsids[0])
        AND type::is_array($payload.ordered_hits) AND $payload.total = array::len($payload.ordered_hits)
        AND array::len(array::distinct(array::map($payload.ordered_hits, |$hit| $hit.result_id))) = $payload.total
        AND array::len(array::distinct(array::map($payload.ordered_hits, |$hit| $hit.block_id))) = $payload.total
        AND array::all(array::map($payload.ordered_hits, |$hit| $hit.ordinal >= 0 AND $hit.ordinal < $payload.total
            AND $payload.ordered_hits[$hit.ordinal] = $hit
            AND array::len(array::filter($payload.contributor_manifest, |$item| $item.kind = 'index' AND $item.block_id = $hit.block_id AND $item.index_event_id = $hit.source_index_event_id AND $item.index_fingerprint = $hit.source_index_fingerprint)) = 1));
};"#),
    ),
    (
        "DEFINE FUNCTION OVERWRITE fn::wp012_model_lane_crdt_lease_receipt(",
        Inverse::Previous(r#"DEFINE FUNCTION OVERWRITE fn::wp012_model_lane_crdt_lease_receipt($row: object, $write: bool) {
    IF $row.source_component != 'model_lane_crdt' OR $row.aggregate_type != 'knowledge_crdt_lease'
        OR !($row.event_type IN ['KNOWLEDGE_CRDT_LEASE_CLAIMED', 'KNOWLEDGE_CRDT_LEASE_RENEWED', 'KNOWLEDGE_CRDT_LEASE_RELEASED', 'KNOWLEDGE_CRDT_LEASE_EXPIRED'])
        OR !fn::wp012_model_lane_original_operation($row)
        OR $row.aggregate_id != $row.payload.lease_id OR $row.actor_id != $row.payload.actor_id
        OR $row.event_version != 'kernel_event_v1' OR $row.event_id != record::id($row.id)
        OR $row.authority_session_id != $auth.id OR $row.wsids != [$row.workspace_id]
        OR crypto::sha256(encoding::json::encode($row.payload)) != $row.payload_hash { RETURN false; };
    IF $write {
        IF $row.authority_resource_id != type::record('protected_resources', $wp012_original_resource)
            OR $row.authority_grant_id != type::record('resource_grants', $wp012_original_grant)
            OR $row.authority_action != $wp012_original_action
            OR $row.authority_capability_id != $wp012_original_capability
            OR !fn::wp012_context_coordination_fence($row, 'workspace', $row.workspace_id) { RETURN false; };
        RETURN ($row.event_type = 'KNOWLEDGE_CRDT_LEASE_CLAIMED'
                AND (($wp012_original_purpose = 'document_claim' AND $row.payload.scope_kind = 'document'
                        AND $row.payload.document_id = $wp012_original_subject_id AND $row.payload.scope_id = $row.payload.crdt_document_id)
                    OR ($wp012_original_purpose = 'workspace_claim' AND $row.payload.scope_kind = 'workspace' AND $row.payload.scope_id = $row.workspace_id)
                    OR ($wp012_original_purpose = 'index_run_claim' AND $row.payload.scope_kind = 'index_run')))
            OR ($row.event_type = 'KNOWLEDGE_CRDT_LEASE_RENEWED' AND $wp012_original_purpose = 'lease_renew')
            OR ($row.event_type = 'KNOWLEDGE_CRDT_LEASE_RELEASED' AND $wp012_original_purpose = 'lease_release')
            OR ($row.event_type = 'KNOWLEDGE_CRDT_LEASE_EXPIRED' AND $wp012_original_purpose = 'lease_expiry');
    };
    LET $key = crypto::sha256(string::join(['handshake.model-lane.authority.v1', 'crdt_lease', $row.payload.lease_id,
        $row.owner_account_id, $row.actor_principal_id, $row.authenticated_session_id,
        $row.access_space_id, $row.workspace_id], '\u0000'));
    LET $lease = (SELECT * FROM ONLY type::record('knowledge_crdt_agent_lane_leases', $key));
    RETURN $row.event_sequence >= $lease.recorded_event_id.event_sequence
        AND $row.event_sequence <= $lease.last_transition_event_id.event_sequence
        AND $row.actor_id = $lease.actor_id AND $row.actor_kind = $lease.actor_kind
        AND $row.correlation_id = $lease.correlation_id
        AND fn::wp012_model_lane_crdt_lease_access($lease, false)
        AND fn::wp012_model_lane_crdt_lease_identity($lease);
};"#),
    ),
    (
        "DEFINE FUNCTION OVERWRITE fn::wp012_model_lane_proposal_receipt(",
        Inverse::Previous(r#"DEFINE FUNCTION OVERWRITE fn::wp012_model_lane_proposal_receipt($row: object, $write: bool) {
    LET $promotion = $row.source_component = 'knowledge_crdt_ai_edit_proposal'
        AND $row.aggregate_type = 'knowledge_ai_edit_promotion' AND $row.event_type IN ['PROMOTION_REQUESTED', 'PROMOTION_ACCEPTED'];
    IF (!$promotion AND ($row.source_component != 'model_lane_crdt' OR $row.aggregate_type != 'knowledge_crdt_ai_edit_proposal'
        OR $row.event_type NOT IN ['AI_EDIT_PROPOSAL_RECORDED', 'AI_EDIT_PROPOSAL_DECIDED']))
        OR !fn::wp012_model_lane_original_operation($row)
        OR $row.aggregate_id != $row.payload.proposal_id OR $row.event_id != record::id($row.id)
        OR $row.event_version != 'kernel_event_v1' OR $row.wsids != [$row.workspace_id]
        OR !type::is_string($row.kernel_task_run_id) OR string::trim($row.kernel_task_run_id) = ''
        OR !type::is_string($row.session_run_id) OR string::trim($row.session_run_id) = ''
        OR crypto::sha256(encoding::json::encode($row.payload)) != $row.payload_hash { RETURN false; };
    LET $key = crypto::sha256(string::join(['handshake.model-lane.authority.v1', 'crdt_proposal', $row.aggregate_id,
        $row.owner_account_id, $row.actor_principal_id, $row.authenticated_session_id,
        $row.access_space_id, $row.workspace_id], '\u0000'));
    IF !$write AND !$promotion {
        LET $source = SELECT * FROM ONLY type::record('knowledge_crdt_ai_edit_proposals', $key);
        RETURN fn::wp012_model_lane_proposal_access($source, false)
            AND fn::wp012_model_lane_proposal_identity($source)
            AND $row.id IN [$source.recorded_event_id, $source.decided_event_id, $source.applied_event_id];
    };
    IF !$write AND $promotion {
        LET $source = SELECT * FROM ONLY type::record('knowledge_crdt_ai_edit_proposals', $key);
        IF $source.review_state = 'promoted' {
            RETURN fn::wp012_model_lane_proposal_access($source, false)
                AND fn::wp012_model_lane_proposal_identity($source)
                AND $row.id IN [$source.promotion_requested_event_id, $source.promotion_accepted_event_id];
        };
        -- A staged receipt is visible only to its original fenced promotion transaction.
        IF $source.review_state != 'approved' { RETURN false; };
    };
    IF $wp012_original_subject_kind != 'rich_document' OR $wp012_original_action != 'update'
        OR $wp012_original_capability != 'fs.write' OR $row.payload.document_id != $wp012_original_subject_id
        OR $row.authority_resource_id != type::record('protected_resources', $wp012_original_resource)
        OR $row.authority_grant_id != type::record('resource_grants', $wp012_original_grant)
        OR $row.authority_session_id != $auth.id OR $row.authority_action != $wp012_original_action
        OR $row.authority_capability_id != $wp012_original_capability
        OR !fn::wp012_context_coordination_fence($row, 'workspace', $row.workspace_id) { RETURN false; };
    IF $row.event_type = 'AI_EDIT_PROPOSAL_RECORDED' {
        IF $wp012_original_purpose != 'proposal_record' OR $row.actor_kind NOT IN ['local_model', 'cloud_model']
            OR $row.actor_kind != $row.payload.actor_kind OR $row.actor_id != $row.payload.actor_id
            OR $row.session_run_id != $row.payload.session_id OR !type::is_object($row.payload.proposed_diff)
            OR array::len($row.payload.source_span_citations) = 0 { RETURN false; };
        LET $covering = SELECT * FROM knowledge_crdt_agent_lane_leases WHERE owner_account_id = $row.owner_account_id
            AND actor_principal_id = $row.actor_principal_id AND authenticated_session_id = $row.authenticated_session_id
            AND access_space_id = $row.access_space_id AND workspace_id = $row.workspace_id
            AND claimed_at_utc <= time::now() AND expires_at_utc > time::now() AND released_at_utc = NONE AND expired_at_utc = NONE
            AND ((scope_kind = 'workspace' AND scope_id = $row.workspace_id) OR (scope_kind = 'document'
                AND document_id = $row.payload.document_id AND crdt_document_id = $row.payload.crdt_document_id
                AND scope_id = $row.payload.crdt_document_id));
        IF array::len($covering) != 1 { RETURN false; };
        LET $lane_key = crypto::sha256(string::join(['handshake.model-lane.authority.v1', 'lane', $covering[0].lane_id,
            $row.owner_account_id, $row.actor_principal_id, $row.authenticated_session_id,
            $row.access_space_id, $row.workspace_id], '\u0000'));
        LET $lane = SELECT * FROM ONLY type::record('model_lane_authority', $lane_key);
        LET $body = encoding::json::decode($lane.record_json);
        LET $bases = SELECT * FROM kernel_crdt_snapshots WHERE document_id = $row.payload.document_id
            AND crdt_document_id = $row.payload.crdt_document_id AND covered_update_seq = $row.payload.base_update_seq
            AND state_vector = $row.payload.base_state_vector AND owner_account_id = $row.owner_account_id
            AND actor_principal_id = $row.actor_principal_id AND authenticated_session_id = $row.authenticated_session_id
            AND access_space_id = $row.access_space_id AND workspace_id = $row.workspace_id;
        RETURN fn::wp012_model_lane_source_identity($lane) AND $lane.run_id = $row.kernel_task_run_id
            AND $body.session_id = $row.session_run_id AND $body.kind = $row.actor_kind
            AND $body.locus_binding != NONE AND $body.locus_binding.session_id = $body.session_id
            AND $body.locus_binding.model_session_id = $body.model_session_id AND $body.locus_binding.owner_session = $body.owner_session
            AND array::len($bases) = 1 AND fn::wp012_model_lane_crdt_document_access($bases[0], false, true)
            AND crypto::sha256(encoding::json::encode($row.payload.proposed_diff)) = $row.payload.diff_sha256
            AND array::len(array::filter($row.payload.source_span_citations, |$citation| !type::is_string($citation) OR string::trim($citation) = '')) = 0
            AND fn::wp012_model_lane_crdt_lease_identity($covering[0])
            AND $covering[0].lease_id = $row.payload.lease_id AND $covering[0].actor_id = $row.actor_id
            AND $covering[0].actor_kind = $row.actor_kind AND $covering[0].session_id = $row.session_run_id
            AND $covering[0].correlation_id = $row.correlation_id;
    };
    LET $source = SELECT * FROM ONLY type::record('knowledge_crdt_ai_edit_proposals', $key);
    IF !fn::wp012_model_lane_proposal_access($source, true) OR !fn::wp012_model_lane_proposal_identity($source)
        OR $source.document_id != $row.payload.document_id OR $source.crdt_document_id != $row.payload.crdt_document_id
        OR record::id($source.recorded_event_id) != $row.payload.recorded_event_id { RETURN false; };
    IF $promotion {
        IF $wp012_original_purpose != 'proposal_decide' OR $source.review_state != 'approved'
            OR $source.applied_event_id = NONE OR $source.applied_update_id = NONE
            OR $source.applied_update_sha256 != $source.diff_sha256
            OR $auth.principal_id.principal_kind NOT IN ['human_account', 'break_glass_operator']
            OR $auth.principal_id.status != 'enabled' OR $auth.principal_id.actor_kind != 'operator'
            OR $row.actor_kind != 'operator' OR $row.actor_id != $auth.principal_id.actor_id
            OR $row.session_run_id != record::id($auth.id) OR $row.correlation_id != $source.correlation_id
            OR $row.payload.decided_by != $row.actor_id OR $row.payload.diff_sha256 != $source.diff_sha256
            OR $row.payload.reviewer_principal_id != record::id($auth.principal_id)
            OR $row.payload.reviewer_authenticated_session_id != record::id($auth.id)
            OR $row.payload.reviewer_resource_id != $wp012_original_resource
            OR $row.payload.reviewer_grant_id != $wp012_original_grant
            OR $row.payload.reviewer_action != $wp012_original_action
            OR $row.payload.reviewer_capability_id != $wp012_original_capability
            OR $row.payload.decided_event_id != record::id($source.decided_event_id)
            OR $row.payload.applied_event_id != record::id($source.applied_event_id)
            OR $row.payload.application_update_id != $source.applied_update_id { RETURN false; };
        LET $head = SELECT * FROM kernel_crdt_updates WHERE document_id = $source.document_id
            AND crdt_document_id = $source.crdt_document_id AND owner_account_id = $source.owner_account_id
            AND actor_principal_id = $source.actor_principal_id AND authenticated_session_id = $source.authenticated_session_id
            AND access_space_id = $source.access_space_id AND workspace_id = $source.workspace_id ORDER BY update_seq DESC LIMIT 1;
        IF array::len($head) != 1 OR $head[0].update_id != $source.applied_update_id
            OR $head[0].update_seq != $source.base_update_seq + 1 { RETURN false; };
        IF $row.event_type = 'PROMOTION_REQUESTED' {
            RETURN $row.causation_id = NONE AND $row.payload.base_update_seq = $source.base_update_seq
                AND $row.payload.base_state_vector = $source.base_state_vector;
        };
        LET $requested = SELECT * FROM ONLY type::record('kernel_event_ledger', $row.causation_id);
        RETURN $requested.event_type = 'PROMOTION_REQUESTED' AND $requested.source_component = $row.source_component
            AND $requested.aggregate_type = $row.aggregate_type AND $requested.aggregate_id = $row.aggregate_id
            AND $requested.actor_id = $row.actor_id AND $requested.session_run_id = $row.session_run_id
            AND $requested.kernel_task_run_id = $row.kernel_task_run_id AND $requested.correlation_id = $row.correlation_id
            AND $requested.payload.document_id = $source.document_id AND $requested.payload.diff_sha256 = $source.diff_sha256
            AND $requested.payload.applied_event_id = $row.payload.applied_event_id
            AND $requested.authority_resource_id = $row.authority_resource_id AND $requested.authority_grant_id = $row.authority_grant_id
            AND $requested.authority_session_id = $row.authority_session_id AND $requested.id != $row.id
            AND $requested.event_sequence > $source.applied_event_id.event_sequence
            AND $row.event_sequence > $requested.event_sequence
            AND $row.payload.review_state = 'promoted' AND $row.payload.applied_update_id = $source.applied_update_id
            AND $row.payload.applied_update_sha256 = $source.diff_sha256;
    };
    IF $wp012_original_purpose = 'proposal_decide' {
        RETURN $source.review_state = 'proposed' AND $source.decided_event_id = NONE
            AND $row.payload.review_state IN ['approved', 'rejected']
            AND $auth.principal_id.principal_kind IN ['human_account', 'break_glass_operator']
            AND $auth.principal_id.status = 'enabled' AND $auth.principal_id.actor_kind = 'operator'
            AND $row.actor_kind = 'operator' AND $row.actor_id = $auth.principal_id.actor_id
            AND $row.payload.decided_by = $row.actor_id AND $row.session_run_id = record::id($auth.id)
            AND $row.payload.reviewer_principal_id = record::id($auth.principal_id)
            AND $row.payload.reviewer_authenticated_session_id = record::id($auth.id)
            AND $row.payload.reviewer_resource_id = $wp012_original_resource
            AND $row.payload.reviewer_grant_id = $wp012_original_grant
            AND $row.payload.reviewer_action = $wp012_original_action
            AND $row.payload.reviewer_capability_id = $wp012_original_capability
            AND $row.payload.diff_sha256 = $source.diff_sha256;
    };
    LET $updates = SELECT * FROM kernel_crdt_updates WHERE update_id = $row.payload.update_id
        AND owner_account_id = $source.owner_account_id AND actor_principal_id = $source.actor_principal_id
        AND authenticated_session_id = $source.authenticated_session_id AND access_space_id = $source.access_space_id
        AND workspace_id = $source.workspace_id AND document_id = $source.document_id
        AND crdt_document_id = $source.crdt_document_id;
    RETURN array::len($updates) = 1 AND fn::wp012_model_lane_application_evidence($source, $updates[0], $row)
        AND $wp012_original_purpose = 'proposal_apply' AND $source.review_state = 'approved'
        AND $source.applied_update_id = NONE AND $row.actor_id = $source.actor_id AND $row.actor_kind = $source.actor_kind
        AND $row.session_run_id = $source.session_id AND $row.correlation_id = $source.correlation_id
        AND $row.payload.approved_diff_sha256 = $source.diff_sha256
        AND $row.payload.applied_update_sha256 = $source.diff_sha256
        AND $row.payload.decided_event_id = record::id($source.decided_event_id)
        AND $row.payload.base_update_seq = $source.base_update_seq
        AND $row.payload.base_state_vector = $source.base_state_vector;
};"#),
    ),
    (
        "DEFINE FUNCTION OVERWRITE fn::wp012_model_lane_crdt_receipt(",
        Inverse::Previous(r#"DEFINE FUNCTION OVERWRITE fn::wp012_model_lane_crdt_receipt($row: object, $write: bool) {
    IF !$write AND $wp012_original_purpose = 'navigation_read' { RETURN fn::wp012_model_lane_navigation_crdt_receipt($row); };
    IF $row.aggregate_type IN ['knowledge_crdt_ai_edit_proposal', 'knowledge_ai_edit_promotion'] { RETURN fn::wp012_model_lane_proposal_receipt($row, $write); };
    IF $row.aggregate_type = 'knowledge_crdt_lease' { RETURN fn::wp012_model_lane_crdt_lease_receipt($row, $write); };
    IF $row.source_component != 'model_lane_crdt' OR $row.aggregate_type != 'knowledge_crdt_document'
        OR !($row.event_type IN ['KNOWLEDGE_CRDT_UPDATE_RECORDED', 'KNOWLEDGE_CRDT_SNAPSHOT_RECORDED'])
        OR !fn::wp012_model_lane_original_operation($row)
        OR $row.aggregate_id != $row.payload.crdt_document_id
        OR $row.event_version != 'kernel_event_v1' OR $row.event_id != record::id($row.id)
        OR !type::is_string($row.kernel_task_run_id) OR string::trim($row.kernel_task_run_id) = ''
        OR !type::is_string($row.session_run_id) OR string::trim($row.session_run_id) = ''
        OR $row.authority_session_id != $auth.id OR $row.wsids != [$row.workspace_id]
        OR crypto::sha256(encoding::json::encode($row.payload)) != $row.payload_hash { RETURN false; };
    LET $snapshot = $row.event_type = 'KNOWLEDGE_CRDT_SNAPSHOT_RECORDED';
    IF $write {
        RETURN $wp012_original_subject_kind = 'rich_document' AND $wp012_original_action = 'update'
            AND $row.payload.document_id = $wp012_original_subject_id
            AND $row.authority_resource_id = type::record('protected_resources', $wp012_original_resource)
            AND $row.authority_grant_id = type::record('resource_grants', $wp012_original_grant)
            AND $row.authority_action = $wp012_original_action
            AND $row.authority_capability_id = $wp012_original_capability
            AND (($snapshot AND $wp012_original_purpose = 'crdt_snapshot')
                OR (!$snapshot AND $wp012_original_purpose = 'crdt_update'));
    };
    LET $kind = IF $snapshot { 'crdt_snapshot' } ELSE { 'crdt_update' };
    LET $identity = IF $snapshot { $row.payload.snapshot_id } ELSE { $row.payload.update_id };
    LET $key = crypto::sha256(string::join(['handshake.model-lane.authority.v1', $kind, $identity,
        $row.owner_account_id, $row.actor_principal_id, $row.authenticated_session_id,
        $row.access_space_id, $row.workspace_id], '\u0000'));
    LET $source = (SELECT * FROM ONLY type::record(IF $snapshot { 'kernel_crdt_snapshots' } ELSE { 'kernel_crdt_updates' }, $key));
    RETURN $source.event_ledger_event_id = $row.id
        AND fn::wp012_model_lane_crdt_document_access($source, false, $snapshot);
};"#),
    ),
    (
        "DEFINE FUNCTION OVERWRITE fn::wp012_model_lane_role_ledger_read(",
        Inverse::Previous(r#"DEFINE FUNCTION OVERWRITE fn::wp012_model_lane_role_ledger_read($row: object) {
    IF $row.source_component != 'model_lane' OR $row.event_type NOT IN ['MODEL_LANE_AUTHORITY_RECORDED', 'MODEL_LANE_MESSAGE_RECORDED']
        OR ($wp012_role_evidence_consume = NONE AND $wp012_role_evidence_create = NONE AND $wp012_role_evidence_capture = NONE) { RETURN false; };
    LET $sources = SELECT * FROM model_lane_authority
        WHERE event_ledger_event_id = $row.id AND event_id = $row.event_id LIMIT 2;
    IF array::len($sources) != 1 { RETURN false; };
    LET $source = $sources[0];
    IF $source.event_seq != $row.event_sequence OR $source.transaction_seq != $row.event_sequence
        OR $source.event_stream_version != $row.payload.event_stream_version
        OR $source.run_id != $row.kernel_task_run_id OR $source.run_id != $row.payload.run_id
        OR $source.record_kind != $row.aggregate_type OR $source.record_kind != $row.payload.record_kind
        OR $source.aggregate_id != $row.aggregate_id OR $source.owner_account_id != $row.owner_account_id
        OR $source.actor_principal_id != $row.actor_principal_id
        OR $source.authenticated_session_id != $row.authenticated_session_id
        OR $source.access_space_id != $row.access_space_id OR $source.workspace_id != $row.workspace_id
        OR $row.payload_hash != crypto::sha256($row.payload.event_payload_json) { RETURN false; };
    RETURN IF $wp012_role_evidence_capture != NONE {
        fn::wp012_model_lane_role_target_capture($source)
    } ELSE IF $wp012_role_evidence_consume != NONE {
        fn::wp012_model_lane_role_consume($source)
    } ELSE {
        fn::wp012_model_lane_role_create($source)
    };
};"#),
    ),
    (
        "DEFINE FUNCTION OVERWRITE fn::wp012_artifact_workspace_create(",
        Inverse::Previous(r#"DEFINE FUNCTION OVERWRITE fn::wp012_artifact_workspace_create($parent: record<protected_resources>) {
    LET $wp012_navigation_memory_metadata_only = true;
    IF !fn::mt109_live_session() OR $parent.resource_kind != 'workspace' OR $parent.lifecycle_state != 'active'
        OR $parent.owner_account_id != $auth.account_id OR $parent.access_space_id != $auth.access_space_id
        OR $parent.created_by_principal_id.status != 'enabled'
        OR !($auth.delegated_capabilities CONTAINS '*' OR $auth.delegated_capabilities CONTAINS 'fs.write')
        OR !($auth.principal_id.delegated_capabilities CONTAINS '*' OR $auth.principal_id.delegated_capabilities CONTAINS 'fs.write') { RETURN false; };
    LET $grants = SELECT VALUE id FROM resource_grants WHERE resource_id = $parent
        AND account_id = $auth.account_id AND principal_id = $auth.principal_id AND access_space_id = $auth.access_space_id
        AND status = 'active' AND revoked_at = NONE AND (expires_at = NONE OR expires_at > time::now())
        AND delegation_chain = $auth.delegation_chain AND actions CONTAINS 'create' AND capability_ids CONTAINS 'fs.write'
        AND policy_version >= $parent.policy_version AND policy_version <= $auth.policy_version;
    RETURN array::len($grants) > 0;
};"#),
    ),
    // MT-172: the check of one session in short statements; a long condition uses up the depth of the engine.
    (
        "DEFINE FUNCTION OVERWRITE fn::mt109_session_row_live(",
        Inverse::Previous(r#"DEFINE FUNCTION OVERWRITE fn::mt109_session_row_live($session: record<authenticated_sessions>) {
    RETURN $session != NONE AND record::exists($session)
        AND $session.revoked_at = NONE
        AND $session.expires_at > time::now()
        AND $session.account_id.status = 'enabled'
        AND $session.principal_id.status = 'enabled'
        AND $session.access_space_id.status = 'active'
        AND $session.principal_id.account_id = $session.account_id
        AND $session.access_space_id.account_id = $session.account_id
        AND $session.account_id.revocation_epoch = $session.account_revocation_epoch
        AND $session.principal_id.revocation_epoch = $session.principal_revocation_epoch
        AND $session.access_space_id.revocation_epoch = $session.space_revocation_epoch
        AND $session.account_id.policy_version <= $session.policy_version
        AND $session.principal_id.policy_version <= $session.policy_version
        AND $session.access_space_id.policy_version <= $session.policy_version;
};"#),
    ),
    // MT-172 round 52: the values of a read stand in a LET of their own, so that its index serves. MT-172: the check of
    // a delegation edge in short statements.
    (
        "DEFINE FUNCTION OVERWRITE fn::mt109_session_lineage_live(",
        Inverse::Fragments(&[
            (
                r#"    LET $row = $session.*;
    LET $path = $row.ancestor_session_ids ?? [];
    IF $row.authentication_strength != 'local_delegated_opaque' {
        RETURN $row.parent_session_id = NONE AND array::len($path) = 0
            AND array::len($row.delegation_grant_edges ?? []) = 0;"#,
                r#"    LET $path = $session.ancestor_session_ids ?? [];
    IF $session.authentication_strength != 'local_delegated_opaque' {
        RETURN $session.parent_session_id = NONE AND array::len($path) = 0
            AND array::len($session.delegation_grant_edges ?? []) = 0;"#,
            ),
            (
                r#"        IF !fn::mt109_session_row_live($node) { RETURN false; };
        IF $node.account_id != $session.account_id OR $node.access_space_id != $session.access_space_id { RETURN false; };"#,
                r#"        IF !fn::mt109_session_row_live($node) OR $node.account_id != $session.account_id
            OR $node.access_space_id != $session.access_space_id { RETURN false; };"#,
            ),
            (
                r#"                LET $child = $child_grant.*;
                LET $giver = $parent_grant.*;
                IF !type::is_object($child) OR !type::is_object($giver) { RETURN false; };
                LET $target = $child.resource_id.*;
                IF $child.account_id != $node.account_id OR $child.principal_id != $node.principal_id
                    OR $child.access_space_id != $node.access_space_id OR $child.delegation_chain != $node.delegation_chain { RETURN false; };
                IF $giver.account_id != $parent.account_id OR $giver.principal_id != $parent.principal_id
                    OR $giver.access_space_id != $parent.access_space_id OR $giver.delegation_chain != $parent.delegation_chain { RETURN false; };
                IF $child.resource_id != $giver.resource_id OR $target.lifecycle_state != 'active'
                    OR $target.owner_account_id != $node.account_id OR $target.access_space_id != $node.access_space_id
                    OR $target.created_by_principal_id.status != 'enabled' { RETURN false; };
                IF $child.status != 'active' OR $giver.status != 'active'
                    OR $child.revoked_at != NONE OR $giver.revoked_at != NONE { RETURN false; };
                IF ($child.expires_at != NONE AND $child.expires_at <= time::now())
                    OR ($giver.expires_at != NONE AND $giver.expires_at <= time::now())
                    OR ($giver.expires_at != NONE AND ($child.expires_at = NONE OR $child.expires_at > $giver.expires_at)) { RETURN false; };
                IF $child.policy_version < $target.policy_version OR $child.policy_version > $node.policy_version
                    OR $giver.policy_version < $target.policy_version OR $giver.policy_version > $parent.policy_version { RETURN false; };
                IF !array::all(array::map($child.actions, |$action| $giver.actions CONTAINS $action)) { RETURN false; };
                IF !array::all(array::map($child.capability_ids, |$cap| {
                    ($giver.capability_ids CONTAINS '*' OR $giver.capability_ids CONTAINS $cap)
                    AND ($node_login_caps CONTAINS '*' OR $node_login_caps CONTAINS $cap)
                })) { RETURN false; };"#,
                r#"                IF !record::exists($child_grant) OR !record::exists($parent_grant)
                    OR $child_grant.account_id != $node.account_id OR $child_grant.principal_id != $node.principal_id
                    OR $child_grant.access_space_id != $node.access_space_id OR $child_grant.delegation_chain != $node.delegation_chain
                    OR $parent_grant.account_id != $parent.account_id OR $parent_grant.principal_id != $parent.principal_id
                    OR $parent_grant.access_space_id != $parent.access_space_id OR $parent_grant.delegation_chain != $parent.delegation_chain
                    OR $child_grant.resource_id != $parent_grant.resource_id
                    OR $child_grant.resource_id.lifecycle_state != 'active'
                    OR $child_grant.resource_id.owner_account_id != $node.account_id
                    OR $child_grant.resource_id.access_space_id != $node.access_space_id
                    OR $child_grant.resource_id.created_by_principal_id.status != 'enabled'
                    OR $child_grant.status != 'active' OR $parent_grant.status != 'active'
                    OR $child_grant.revoked_at != NONE OR $parent_grant.revoked_at != NONE
                    OR ($child_grant.expires_at != NONE AND $child_grant.expires_at <= time::now())
                    OR ($parent_grant.expires_at != NONE AND $parent_grant.expires_at <= time::now())
                    OR ($parent_grant.expires_at != NONE AND ($child_grant.expires_at = NONE OR $child_grant.expires_at > $parent_grant.expires_at))
                    OR $child_grant.policy_version < $child_grant.resource_id.policy_version
                    OR $child_grant.policy_version > $node.policy_version
                    OR $parent_grant.policy_version < $parent_grant.resource_id.policy_version
                    OR $parent_grant.policy_version > $parent.policy_version
                    OR !array::all(array::map($child_grant.actions, |$action| $parent_grant.actions CONTAINS $action))
                    OR !array::all(array::map($child_grant.capability_ids, |$cap| {
                        ($parent_grant.capability_ids CONTAINS '*' OR $parent_grant.capability_ids CONTAINS $cap)
                        AND ($node.delegated_capabilities CONTAINS '*' OR $node.delegated_capabilities CONTAINS $cap)
                    })) { RETURN false; };"#,
            ),
            (
                r#"            LET $node_account_id = $node.account_id;
            LET $node_principal_id = $node.principal_id;
            LET $node_access_space_id = $node.access_space_id;
            LET $grants = SELECT VALUE id FROM resource_grants
                WHERE account_id = $node_account_id AND principal_id = $node_principal_id
                  AND access_space_id = $node_access_space_id AND delegation_chain = $node.delegation_chain
"#,
                r#"            LET $grants = SELECT VALUE id FROM resource_grants
                WHERE account_id = $node.account_id AND principal_id = $node.principal_id
                  AND access_space_id = $node.access_space_id AND delegation_chain = $node.delegation_chain
"#,
            ),
            (
                r#"            -- Inside a select permission a closure and record::exists ask with the rights of the reader. The login, the
            -- principal and the grants of the parent are hidden from a delegated login, so they are read before the closures.
            LET $parent_login_caps = $parent.delegated_capabilities;
            LET $parent_caps = $parent.principal_id.delegated_capabilities;
            LET $node_login_caps = $node.delegated_capabilities;
            LET $node_caps = $node.principal_id.delegated_capabilities;
            IF $node.authentication_strength != 'local_delegated_opaque' OR $node.parent_session_id != $parent
                OR $node.delegation_chain != array::append($parent.delegation_chain, $node.principal_id.principal_key)
                OR $node.expires_at > $parent.expires_at OR $node.issued_at < $parent.issued_at
                OR !array::all(array::map($node_login_caps, |$cap| {
                    ($parent_login_caps CONTAINS '*' OR $parent_login_caps CONTAINS $cap)
                    AND ($parent_caps CONTAINS '*' OR $parent_caps CONTAINS $cap)
                    AND ($node_caps CONTAINS '*' OR $node_caps CONTAINS $cap)
"#,
                r#"            IF $node.authentication_strength != 'local_delegated_opaque' OR $node.parent_session_id != $parent
                OR $node.delegation_chain != array::append($parent.delegation_chain, $node.principal_id.principal_key)
                OR $node.expires_at > $parent.expires_at OR $node.issued_at < $parent.issued_at
                OR !array::all(array::map($node.delegated_capabilities, |$cap| {
                    ($parent.delegated_capabilities CONTAINS '*' OR $parent.delegated_capabilities CONTAINS $cap)
                    AND ($parent.principal_id.delegated_capabilities CONTAINS '*' OR $parent.principal_id.delegated_capabilities CONTAINS $cap)
                    AND ($node.principal_id.delegated_capabilities CONTAINS '*' OR $node.principal_id.delegated_capabilities CONTAINS $cap)
"#,
            ),
        ]),
    ),
    (
        "DEFINE FUNCTION OVERWRITE fn::wp012_artifact_resource_read(",
        Inverse::Fragments(&[
            (
                r#"    LET $holder_account_id = $auth.account_id;
    LET $holder_principal_id = $auth.principal_id;
    LET $holder_access_space_id = $auth.access_space_id;
    LET $granted_resource_id = $row.id;
    LET $grants = SELECT VALUE id FROM resource_grants WHERE resource_id = $granted_resource_id
        AND account_id = $holder_account_id AND principal_id = $holder_principal_id AND access_space_id = $holder_access_space_id
"#,
                r#"    LET $grants = SELECT VALUE id FROM resource_grants WHERE resource_id = $row.id
        AND account_id = $auth.account_id AND principal_id = $auth.principal_id AND access_space_id = $auth.access_space_id
"#,
            ),
        ]),
    ),
    (
        "DEFINE FUNCTION OVERWRITE fn::wp012_artifact_publication_association(",
        Inverse::Fragments(&[
            (
                r#"    LET $row_workspace_external_id = $row.workspace_external_id;
    LET $parents = SELECT VALUE id FROM protected_resources
        WHERE id = type::record('protected_resources', $row.workspace_resource_id) AND resource_kind = 'workspace'
        AND external_resource_id = $row_workspace_external_id AND lifecycle_state = 'active'
        AND owner_account_id = $auth.account_id AND access_space_id = $auth.access_space_id
        AND created_by_principal_id.status = 'enabled' LIMIT 2;
    IF array::len($parents) != 1 { RETURN false; };
    LET $row_artifact_id = $row.artifact_id;
    LET $artifacts = SELECT VALUE id FROM protected_resources
        WHERE id = type::record('protected_resources', $row.artifact_resource_id) AND resource_kind = 'artifact'
        AND external_resource_id = $row_artifact_id AND parent_resource_id = $parents[0] AND lifecycle_state = 'active'
"#,
                r#"    LET $parents = SELECT VALUE id FROM protected_resources
        WHERE id = type::record('protected_resources', $row.workspace_resource_id) AND resource_kind = 'workspace'
        AND external_resource_id = $row.workspace_external_id AND lifecycle_state = 'active'
        AND owner_account_id = $auth.account_id AND access_space_id = $auth.access_space_id
        AND created_by_principal_id.status = 'enabled' LIMIT 2;
    IF array::len($parents) != 1 { RETURN false; };
    LET $artifacts = SELECT VALUE id FROM protected_resources
        WHERE id = type::record('protected_resources', $row.artifact_resource_id) AND resource_kind = 'artifact'
        AND external_resource_id = $row.artifact_id AND parent_resource_id = $parents[0] AND lifecycle_state = 'active'
"#,
            ),
        ]),
    ),
    (
        "DEFINE FUNCTION OVERWRITE fn::wp012_artifact_publication_create(",
        Inverse::Fragments(&[
            (
                r#"    LET $published_resource = type::record('protected_resources', $row.artifact_resource_id);
    LET $resources = SELECT * FROM protected_resources WHERE id = $published_resource LIMIT 2;
"#,
                r#"    LET $resources = SELECT * FROM protected_resources WHERE id = type::record('protected_resources', $row.artifact_resource_id) LIMIT 2;
"#,
            ),
        ]),
    ),
    (
        "DEFINE FUNCTION OVERWRITE fn::wp012_artifact_publication_read(",
        Inverse::Fragments(&[
            (
                r#"    LET $published_resource = type::record('protected_resources', $row.artifact_resource_id);
    LET $resources = SELECT * FROM protected_resources WHERE id = $published_resource LIMIT 2;
"#,
                r#"    LET $resources = SELECT * FROM protected_resources WHERE id = type::record('protected_resources', $row.artifact_resource_id) LIMIT 2;
"#,
            ),
        ]),
    ),
    (
        "DEFINE FUNCTION OVERWRITE fn::wp012_artifact_publication_full_read(",
        Inverse::Previous(r#"DEFINE FUNCTION OVERWRITE fn::wp012_artifact_publication_full_read($row: object) {
    LET $wp012_navigation_memory_metadata_only = true;
    IF $wp012_original_purpose = 'navigation_read' {
        RETURN fn::wp012_model_lane_navigation_memory_artifact_metadata_access($row)
            AND fn::mt109_has_grant('memory_pack', $row.workspace_external_id, 'read', 'memory.read')
            AND fn::wp012_artifact_publication_read($row);
    };
    RETURN fn::wp012_artifact_publication_create($row) OR fn::wp012_artifact_publication_read($row);
};"#),
    ),
    (
        "DEFINE TABLE OVERWRITE artifact_publication ",
        Inverse::Previous(r#"DEFINE TABLE OVERWRITE artifact_publication SCHEMAFULL
    PERMISSIONS FOR select WHERE IF $wp012_original_purpose = 'navigation_read' {
        fn::wp012_model_lane_navigation_memory_artifact_metadata_access($this)
    } ELSE { fn::wp012_artifact_publication_create($this) OR fn::wp012_artifact_publication_read($this) }
    FOR create WHERE fn::wp012_artifact_publication_create($this) FOR update, delete NONE;"#),
    ),
    (
        "DEFINE FIELD OVERWRITE manifest_json ON TABLE artifact_publication ",
        Inverse::Previous(r#"DEFINE FIELD OVERWRITE manifest_json ON TABLE artifact_publication TYPE string
    ASSERT encoding::json::decode($value).artifact_id = $this.artifact_id
        AND encoding::json::decode($value).classification = type::record('protected_resources', $this.artifact_resource_id).classification
    PERMISSIONS FOR select WHERE fn::wp012_artifact_publication_full_read($this);"#),
    ),
    // DX-172-STRING-JOIN-01: array-first string::join returned only the separator in
    // SurrealDB 3.2.0; these declarations now use array::join.
    (
        "DEFINE FIELD OVERWRITE proposal_id ON TABLE knowledge_crdt_ai_edit_proposals ",
        Inverse::Previous(r#"DEFINE FIELD OVERWRITE proposal_id ON TABLE knowledge_crdt_ai_edit_proposals TYPE string ASSERT IF $this.owner_account_id = NONE AND $this.actor_principal_id = NONE AND $this.authenticated_session_id = NONE AND $this.access_space_id = NONE { (record::id($this.id) = $value) } ELSE { $this.owner_account_id != NONE AND $this.actor_principal_id != NONE AND $this.authenticated_session_id != NONE AND $this.access_space_id != NONE AND string::trim($this.workspace_id) != '' AND record::id($this.id) = crypto::sha256(string::join(['handshake.model-lane.authority.v1', 'crdt_proposal', $value, $this.owner_account_id, $this.actor_principal_id, $this.authenticated_session_id, $this.access_space_id, $this.workspace_id], '\u0000')) };"#),
    ),
    (
        "DEFINE FIELD OVERWRITE proposal_identity_key ON TABLE knowledge_crdt_ai_edit_proposals ",
        Inverse::Previous(r#"DEFINE FIELD OVERWRITE proposal_identity_key ON TABLE knowledge_crdt_ai_edit_proposals TYPE string VALUE IF $this.owner_account_id = NONE AND $this.actor_principal_id = NONE AND $this.authenticated_session_id = NONE AND $this.access_space_id = NONE { $this.proposal_id } ELSE { crypto::sha256(string::join(['handshake.model-lane.authority.v1', 'crdt_proposal', $this.proposal_id, $this.owner_account_id, $this.actor_principal_id, $this.authenticated_session_id, $this.access_space_id, $this.workspace_id], '\u0000')) };"#),
    ),
];

const LOOM_SEARCH_DECLARATIONS: &[(&str, Inverse)] = &[
    ("DEFINE FUNCTION OVERWRITE fn::wp012_search_hits_stored(", Inverse::Added),
    ("DEFINE EVENT OVERWRITE wp012_search_result_set_hits ON TABLE loom_search_result_sets ", Inverse::Added),
    ("DEFINE FUNCTION OVERWRITE fn::wp012_search_hit(", Inverse::Added),
    (
        "DEFINE TABLE OVERWRITE loom_search_result_sets ",
        Inverse::Previous(r#"DEFINE TABLE OVERWRITE loom_search_result_sets SCHEMAFULL PERMISSIONS FOR select WHERE fn::wp012_search_evidence($this) AND receipt_event_id.payload.contributor_manifest = contributor_manifest AND trace_id.contributor_manifest = contributor_manifest AND trace_id.trace_receipt_event_id = receipt_event_id AND trace_id.owner_account_id = owner_account_id AND trace_id.actor_principal_id = actor_principal_id AND trace_id.authenticated_session_id = authenticated_session_id AND trace_id.access_space_id = access_space_id AND trace_id.workspace_id = workspace_id AND trace_id.query_fingerprint = query_fingerprint AND trace_id.result_set_fingerprint = result_set_fingerprint AND receipt_event_id.payload.result_set_id = result_set_id AND receipt_event_id.payload.result_set_fingerprint = result_set_fingerprint FOR create WHERE fn::wp012_search_evidence($this) AND receipt_event_id.payload.contributor_manifest = contributor_manifest AND trace_id.contributor_manifest = contributor_manifest AND trace_id.trace_receipt_event_id = receipt_event_id AND trace_id.owner_account_id = owner_account_id AND trace_id.actor_principal_id = actor_principal_id AND trace_id.authenticated_session_id = authenticated_session_id AND trace_id.access_space_id = access_space_id AND trace_id.workspace_id = workspace_id AND trace_id.query_fingerprint = query_fingerprint AND trace_id.result_set_fingerprint = result_set_fingerprint AND receipt_event_id.payload.result_set_id = result_set_id AND receipt_event_id.payload.result_set_fingerprint = result_set_fingerprint FOR update, delete NONE;"#),
    ),
    (
        "DEFINE TABLE OVERWRITE loom_search_results ",
        Inverse::Previous(r#"DEFINE TABLE OVERWRITE loom_search_results SCHEMAFULL PERMISSIONS FOR select WHERE fn::wp012_search_evidence({ result_set_id: result_set_id.result_set_id, trace_id: result_set_id.trace_id, receipt_event_id: result_set_id.receipt_event_id, owner_account_id: result_set_id.owner_account_id, actor_principal_id: result_set_id.actor_principal_id, authenticated_session_id: result_set_id.authenticated_session_id, access_space_id: result_set_id.access_space_id, workspace_id: result_set_id.workspace_id, query_fingerprint: result_set_id.query_fingerprint, result_set_fingerprint: result_set_id.result_set_fingerprint, contributor_manifest: result_set_id.contributor_manifest, total: result_set_id.total, semantic_available: result_set_id.semantic_available, embedding_model: result_set_id.embedding_model }) AND result_set_id.workspace_id = workspace_id AND result_set_id.result_set_fingerprint = result_set_fingerprint AND result_set_id.owner_account_id = owner_account_id AND result_set_id.actor_principal_id = actor_principal_id AND result_set_id.authenticated_session_id = authenticated_session_id AND result_set_id.access_space_id = access_space_id AND block_id.workspace_id = workspace_id AND fn::mt120_loom_endpoint_access(block_id, record::id(workspace_id), 'read', 'fs.read') AND ordinal >= 0 AND ordinal < result_set_id.total AND result_set_id.receipt_event_id.payload.ordered_hits[ordinal].result_id = result_id AND result_set_id.receipt_event_id.payload.ordered_hits[ordinal].block_id = record::id(block_id) AND result_set_id.receipt_event_id.payload.ordered_hits[ordinal].ordinal = ordinal AND result_set_id.receipt_event_id.payload.ordered_hits[ordinal].source_index_event_id = record::id(source_index_event_id) AND result_set_id.receipt_event_id.payload.ordered_hits[ordinal].source_index_fingerprint = type::record('loom_block_search_index', record::id(block_id)).mutation_fingerprint AND result_set_id.receipt_event_id.payload.ordered_hits[ordinal].score = score AND result_set_id.receipt_event_id.payload.ordered_hits[ordinal].fts_rank = fts_rank AND result_set_id.receipt_event_id.payload.ordered_hits[ordinal].trgm_sim = trgm_sim AND result_set_id.receipt_event_id.payload.ordered_hits[ordinal].vector_sim = vector_sim AND result_set_id.receipt_event_id.payload.ordered_hits[ordinal].edge_degree = edge_degree AND result_set_id.receipt_event_id.payload.ordered_hits[ordinal].highlight = highlight AND source_index_event_id = type::record('loom_block_search_index', record::id(block_id)).index_event_id FOR create WHERE fn::wp012_search_evidence({ result_set_id: result_set_id.result_set_id, trace_id: result_set_id.trace_id, receipt_event_id: result_set_id.receipt_event_id, owner_account_id: result_set_id.owner_account_id, actor_principal_id: result_set_id.actor_principal_id, authenticated_session_id: result_set_id.authenticated_session_id, access_space_id: result_set_id.access_space_id, workspace_id: result_set_id.workspace_id, query_fingerprint: result_set_id.query_fingerprint, result_set_fingerprint: result_set_id.result_set_fingerprint, contributor_manifest: result_set_id.contributor_manifest, total: result_set_id.total, semantic_available: result_set_id.semantic_available, embedding_model: result_set_id.embedding_model }) AND result_set_id.workspace_id = workspace_id AND result_set_id.result_set_fingerprint = result_set_fingerprint AND result_set_id.owner_account_id = owner_account_id AND result_set_id.actor_principal_id = actor_principal_id AND result_set_id.authenticated_session_id = authenticated_session_id AND result_set_id.access_space_id = access_space_id AND block_id.workspace_id = workspace_id AND fn::mt120_loom_endpoint_access(block_id, record::id(workspace_id), 'read', 'fs.read') AND ordinal >= 0 AND ordinal < result_set_id.total AND result_set_id.receipt_event_id.payload.ordered_hits[ordinal].result_id = result_id AND result_set_id.receipt_event_id.payload.ordered_hits[ordinal].block_id = record::id(block_id) AND result_set_id.receipt_event_id.payload.ordered_hits[ordinal].ordinal = ordinal AND result_set_id.receipt_event_id.payload.ordered_hits[ordinal].source_index_event_id = record::id(source_index_event_id) AND result_set_id.receipt_event_id.payload.ordered_hits[ordinal].source_index_fingerprint = type::record('loom_block_search_index', record::id(block_id)).mutation_fingerprint AND result_set_id.receipt_event_id.payload.ordered_hits[ordinal].score = score AND result_set_id.receipt_event_id.payload.ordered_hits[ordinal].fts_rank = fts_rank AND result_set_id.receipt_event_id.payload.ordered_hits[ordinal].trgm_sim = trgm_sim AND result_set_id.receipt_event_id.payload.ordered_hits[ordinal].vector_sim = vector_sim AND result_set_id.receipt_event_id.payload.ordered_hits[ordinal].edge_degree = edge_degree AND result_set_id.receipt_event_id.payload.ordered_hits[ordinal].highlight = highlight AND source_index_event_id = type::record('loom_block_search_index', record::id(block_id)).index_event_id FOR update, delete NONE;"#),
    ),
    (
        "DEFINE FIELD OVERWRITE owner_account_id ON TABLE loom_block_search_index ",
        Inverse::Previous("DEFINE FIELD OVERWRITE owner_account_id ON TABLE loom_block_search_index TYPE string ASSERT string::trim($value) != '';"),
    ),
    (
        "DEFINE FIELD OVERWRITE actor_principal_id ON TABLE loom_block_search_index ",
        Inverse::Previous("DEFINE FIELD OVERWRITE actor_principal_id ON TABLE loom_block_search_index TYPE string ASSERT string::trim($value) != '';"),
    ),
    (
        "DEFINE FIELD OVERWRITE authenticated_session_id ON TABLE loom_block_search_index ",
        Inverse::Previous("DEFINE FIELD OVERWRITE authenticated_session_id ON TABLE loom_block_search_index TYPE string ASSERT string::trim($value) != '';"),
    ),
    (
        "DEFINE FIELD OVERWRITE access_space_id ON TABLE loom_block_search_index ",
        Inverse::Previous("DEFINE FIELD OVERWRITE access_space_id ON TABLE loom_block_search_index TYPE string ASSERT string::trim($value) != '';"),
    ),
    (
        "DEFINE FIELD OVERWRITE source_content_hash ON TABLE loom_block_search_index ",
        Inverse::Previous("DEFINE FIELD OVERWRITE source_content_hash ON TABLE loom_block_search_index TYPE string ASSERT string::len($value) = 64;"),
    ),
    (
        "DEFINE FIELD OVERWRITE mutation_fingerprint ON TABLE loom_block_search_index ",
        Inverse::Previous("DEFINE FIELD OVERWRITE mutation_fingerprint ON TABLE loom_block_search_index TYPE string ASSERT string::len($value) = 64;"),
    ),
    (
        "DEFINE FIELD OVERWRITE index_event_id ON TABLE loom_block_search_index ",
        Inverse::Previous("DEFINE FIELD OVERWRITE index_event_id ON TABLE loom_block_search_index TYPE record<kernel_event_ledger> ASSERT record::exists($value) REFERENCE ON DELETE REJECT;"),
    ),
];

const USER_MANUAL_DECLARATIONS: &[(&str, Inverse)] = &[
    (
        "DEFINE FIELD OVERWRITE owner_account_id ON TABLE knowledge_entities ",
        Inverse::Previous("DEFINE FIELD OVERWRITE owner_account_id ON TABLE knowledge_entities TYPE string ASSERT string::trim($value) != '';"),
    ),
    (
        "DEFINE FIELD OVERWRITE actor_principal_id ON TABLE knowledge_entities ",
        Inverse::Previous("DEFINE FIELD OVERWRITE actor_principal_id ON TABLE knowledge_entities TYPE string ASSERT string::trim($value) != '';"),
    ),
    (
        "DEFINE FIELD OVERWRITE authenticated_session_id ON TABLE knowledge_entities ",
        Inverse::Previous("DEFINE FIELD OVERWRITE authenticated_session_id ON TABLE knowledge_entities TYPE string ASSERT string::trim($value) != '';"),
    ),
    (
        "DEFINE FIELD OVERWRITE access_space_id ON TABLE knowledge_entities ",
        Inverse::Previous("DEFINE FIELD OVERWRITE access_space_id ON TABLE knowledge_entities TYPE string ASSERT string::trim($value) != '';"),
    ),
    (
        "DEFINE FIELD OVERWRITE recorded_event_id ON TABLE knowledge_entities ",
        Inverse::Previous("DEFINE FIELD OVERWRITE recorded_event_id ON TABLE knowledge_entities TYPE record<kernel_event_ledger> ASSERT record::exists($value) REFERENCE ON DELETE REJECT;"),
    ),
    (
        "DEFINE FIELD OVERWRITE mutation_fingerprint ON TABLE knowledge_entities ",
        Inverse::Previous("DEFINE FIELD OVERWRITE mutation_fingerprint ON TABLE knowledge_entities TYPE string ASSERT string::len($value) = 64;"),
    ),
    (
        KNOWLEDGE_ENTITY_IDENTITY_INDEX,
        Inverse::Previous("DEFINE INDEX OVERWRITE uq_knowledge_entities_identity ON TABLE knowledge_entities FIELDS owner_account_id, actor_principal_id, authenticated_session_id, access_space_id, workspace_id, entity_kind, entity_key UNIQUE;"),
    ),
];

const MODEL_LANE_DECLARATIONS: &[(&str, Inverse)] = &[
    // Revision 171 defined record_json, search_terms and idempotency_key a second time, right before payload_hash.
    // DX-172-NAV-PAYLOAD-HASH-01: payload_hash selectable under navigation_read for an own-tuple model_lane_crdt row.
    (
        "DEFINE FIELD OVERWRITE payload_hash ON kernel_event_ledger ",
        Inverse::Previous(r#"DEFINE FIELD OVERWRITE record_json ON model_lane_authority TYPE string
    PERMISSIONS FOR select WHERE $wp012_recovery_discovery_only != true AND ($wp012_original_purpose != 'navigation_read');
DEFINE FIELD OVERWRITE search_terms ON model_lane_authority TYPE array<string> DEFAULT []
    PERMISSIONS FOR select WHERE $wp012_recovery_discovery_only != true AND ($wp012_original_purpose != 'navigation_read');
DEFINE FIELD OVERWRITE idempotency_key ON model_lane_authority TYPE string
    PERMISSIONS FOR select WHERE $wp012_recovery_discovery_only != true AND ($wp012_original_purpose != 'navigation_read');
DEFINE FIELD OVERWRITE payload_hash ON kernel_event_ledger TYPE string
    PERMISSIONS FOR select WHERE $wp012_recovery_discovery_only != true AND ($wp012_recovery_head_only != true AND ($wp012_original_purpose != 'navigation_read' AND ($wp012_original_purpose != 'recovery_checkpoint_record' OR $this.aggregate_type IN ['run', 'lane', 'recovery_checkpoint'])));"#),
    ),
    // MT-172 round 52: the checkpoint of a profile run reads the receipt that attached its lane.
    (
        "DEFINE FIELD OVERWRITE payload ON kernel_event_ledger ",
        Inverse::Previous(r#"DEFINE FIELD OVERWRITE payload ON kernel_event_ledger TYPE object FLEXIBLE
    PERMISSIONS FOR select WHERE $wp012_recovery_discovery_only != true AND ($wp012_recovery_head_only != true AND ($wp012_original_purpose != 'navigation_read' AND ($wp012_original_purpose != 'recovery_checkpoint_record' OR $this.aggregate_type IN ['run', 'lane', 'recovery_checkpoint'])));"#),
    ),
    (
        "DEFINE FIELD OVERWRITE payload.* ON kernel_event_ledger ",
        Inverse::Previous(r#"DEFINE FIELD OVERWRITE payload.* ON kernel_event_ledger TYPE any
    PERMISSIONS FOR select WHERE $wp012_recovery_discovery_only != true AND ($wp012_recovery_head_only != true AND ($wp012_original_purpose != 'navigation_read' AND ($wp012_original_purpose != 'recovery_checkpoint_record' OR $this.aggregate_type IN ['run', 'lane', 'recovery_checkpoint'])));"#),
    ),
    (
        "DEFINE FIELD OVERWRITE applied_event_id ON knowledge_crdt_ai_edit_proposals ",
        Inverse::Previous("DEFINE FIELD IF NOT EXISTS applied_event_id ON knowledge_crdt_ai_edit_proposals TYPE option<record<kernel_event_ledger>> ASSERT $value = NONE OR record::exists($value) REFERENCE ON DELETE REJECT;"),
    ),
    // DX-172-PAYLOAD-BINDING-PAIR-01 (SR2-01).
    ("DEFINE FUNCTION OVERWRITE fn::wp012_model_lane_message_payload_pair(", Inverse::Added),
    ("DEFINE FUNCTION OVERWRITE fn::wp012_model_lane_crdt_document_key(", Inverse::Added),
    ("DEFINE FUNCTION OVERWRITE fn::wp012_model_lane_crdt_document_operation(", Inverse::Added),
    ("DEFINE FUNCTION OVERWRITE fn::wp012_model_lane_crdt_document_receipt(", Inverse::Added),
    ("DEFINE FUNCTION OVERWRITE fn::wp012_model_lane_crdt_document_projection(", Inverse::Added),
    (
        "DEFINE FUNCTION OVERWRITE fn::wp012_model_lane_crdt_document_identity(",
        Inverse::Previous(r#"DEFINE FUNCTION OVERWRITE fn::wp012_model_lane_crdt_document_identity($row: object, $snapshot: bool) {
    IF $row.storage_authority != 'embedded_surrealdb'
        OR !type::is_string($row.crdt_document_id) OR string::trim($row.crdt_document_id) = '' { RETURN false; };
    LET $kind = IF $snapshot { 'crdt_snapshot' } ELSE { 'crdt_update' };
    LET $identity = IF $snapshot { $row.snapshot_id } ELSE { $row.update_id };
    LET $key = crypto::sha256(string::join(['handshake.model-lane.authority.v1', $kind, $identity,
        $row.owner_account_id, $row.actor_principal_id, $row.authenticated_session_id,
        $row.access_space_id, $row.workspace_id], '\u0000'));
    IF record::id($row.id) != $key { RETURN false; };
    LET $ledger = $row.event_ledger_event_id;
    RETURN $ledger != NONE AND $ledger.source_component = 'model_lane_crdt'
        AND $ledger.aggregate_type = 'knowledge_crdt_document' AND $ledger.aggregate_id = $row.crdt_document_id
        AND $ledger.event_type = IF $snapshot { 'KNOWLEDGE_CRDT_SNAPSHOT_RECORDED' } ELSE { 'KNOWLEDGE_CRDT_UPDATE_RECORDED' }
        AND $ledger.owner_account_id = $row.owner_account_id AND $ledger.actor_principal_id = $row.actor_principal_id
        AND $ledger.authenticated_session_id = $row.authenticated_session_id
        AND $ledger.access_space_id = $row.access_space_id AND $ledger.workspace_id = $row.workspace_id
        AND $ledger.payload.document_id = $row.document_id AND $ledger.actor_id = $row.actor_id
        AND $ledger.actor_kind = $row.actor_kind
        AND $ledger.payload.crdt_document_id = $row.crdt_document_id
        AND $row.event_ledger_stream_id = string::concat('knowledge-crdt:', $row.crdt_document_id)
        AND (($snapshot AND $ledger.payload.snapshot_id = $row.snapshot_id
                AND $ledger.payload.snapshot_sha256 = $row.snapshot_sha256
                AND $ledger.payload.covered_update_seq = $row.covered_update_seq)
            OR (!$snapshot AND $ledger.payload.update_id = $row.update_id
                AND $ledger.payload.update_sha256 = $row.update_sha256 AND $ledger.payload.update_seq = $row.update_seq));
};"#),
    ),
    (
        "DEFINE TABLE OVERWRITE kernel_crdt_updates ",
        Inverse::Previous(r#"DEFINE TABLE OVERWRITE kernel_crdt_updates SCHEMAFULL
    PERMISSIONS FOR select WHERE fn::mt120_document_access(document_id, workspace_id, 'read', 'fs.read') OR fn::wp012_model_lane_crdt_document_access($this, false, false)
    FOR create WHERE (fn::mt120_document_access(document_id, workspace_id, 'update', 'fs.write') AND event_ledger_event_id.authority_session_id = $auth.id AND event_ledger_event_id.wsids = [workspace_id]) OR fn::wp012_model_lane_crdt_document_access($this, true, false)
    FOR update NONE FOR delete WHERE fn::mt109_has_workspace_access(workspace_id, 'delete', 'fs.write') AND owner_account_id = NONE;"#),
    ),
    (
        "DEFINE TABLE OVERWRITE kernel_crdt_snapshots ",
        Inverse::Previous(r#"DEFINE TABLE OVERWRITE kernel_crdt_snapshots SCHEMAFULL
    PERMISSIONS FOR select WHERE fn::wp012_model_lane_crdt_document_access($this, false, true)
    FOR create WHERE fn::wp012_model_lane_crdt_document_access($this, true, true)
    FOR update, delete NONE;"#),
    ),
    ("DEFINE FUNCTION OVERWRITE fn::wp012_model_lane_lane_create_access(", Inverse::Added),
    ("DEFINE FUNCTION OVERWRITE fn::wp012_model_lane_lane_create_receipt(", Inverse::Added),
    ("DEFINE FUNCTION OVERWRITE fn::wp012_model_lane_lane_create_projection(", Inverse::Added),
    ("DEFINE FUNCTION OVERWRITE fn::wp012_model_lane_lane_runs(", Inverse::Added),
    ("DEFINE FUNCTION OVERWRITE fn::wp012_model_lane_launch_event(", Inverse::Added),
    ("DEFINE FUNCTION OVERWRITE fn::wp012_model_lane_run_create_access(", Inverse::Added),
    ("DEFINE FUNCTION OVERWRITE fn::wp012_model_lane_run_create_receipt(", Inverse::Added),
    ("DEFINE FUNCTION OVERWRITE fn::wp012_model_lane_run_create_projection(", Inverse::Added),
    // MT-172 part A1: the clean-up after a crash.
    ("DEFINE TABLE OVERWRITE wp012_runtime_instance_seen_dead ", Inverse::Added),
    ("DEFINE FIELD OVERWRITE runtime_instance_id ON wp012_runtime_instance_seen_dead ", Inverse::Added),
    ("DEFINE FIELD OVERWRITE host_scope_sha256 ON wp012_runtime_instance_seen_dead ", Inverse::Added),
    ("DEFINE FIELD OVERWRITE seen_dead_at ON wp012_runtime_instance_seen_dead ", Inverse::Added),
    ("DEFINE FIELD OVERWRITE proof ON wp012_runtime_instance_seen_dead ", Inverse::Added),
    ("DEFINE FUNCTION OVERWRITE fn::wp012_process_end_proven(", Inverse::Added),
    ("DEFINE FUNCTION OVERWRITE fn::wp012_cleanup_stop(", Inverse::Added),
    ("DEFINE FUNCTION OVERWRITE fn::wp012_cleanup_stop_word(", Inverse::Added),
    ("DEFINE FUNCTION OVERWRITE fn::wp012_cleanup_access(", Inverse::Added),
    ("DEFINE FUNCTION OVERWRITE fn::wp012_cleanup_owner(", Inverse::Added),
    ("DEFINE FUNCTION OVERWRITE fn::wp012_cleanup_fenced(", Inverse::Added),
    ("DEFINE FUNCTION OVERWRITE fn::wp012_cleanup_receipt_key(", Inverse::Added),
    ("DEFINE FUNCTION OVERWRITE fn::wp012_cleanup_same_stop(", Inverse::Added),
    ("DEFINE FUNCTION OVERWRITE fn::wp012_cleanup_proof(", Inverse::Added),
    ("DEFINE FUNCTION OVERWRITE fn::wp012_model_lane_cleanup_end(", Inverse::Added),
    ("DEFINE FUNCTION OVERWRITE fn::wp012_cleanup_events_stored(", Inverse::Added),
    ("DEFINE FUNCTION OVERWRITE fn::wp012_cleanup_events_only(", Inverse::Added),
    ("DEFINE FUNCTION OVERWRITE fn::wp012_cleanup_receipt_step(", Inverse::Added),
    ("DEFINE FUNCTION OVERWRITE fn::wp012_cleanup_event(", Inverse::Added),
    ("DEFINE FUNCTION OVERWRITE fn::wp012_cleanup_content(", Inverse::Added),
    ("DEFINE FUNCTION OVERWRITE fn::wp012_cleanup_row(", Inverse::Added),
    (
        "DEFINE FIELD OVERWRITE record_json ON model_lane_authority TYPE string\n",
        Inverse::Previous(r#"DEFINE FIELD OVERWRITE record_json ON model_lane_authority TYPE string PERMISSIONS FOR select WHERE $wp012_recovery_discovery_only != true FOR create, update FULL;"#),
    ),
    (
        "DEFINE FIELD OVERWRITE search_terms ON model_lane_authority TYPE array<string> DEFAULT []\n",
        Inverse::Previous(r#"DEFINE FIELD OVERWRITE search_terms ON model_lane_authority TYPE array<string> DEFAULT [] PERMISSIONS FOR select WHERE $wp012_recovery_discovery_only != true FOR create, update FULL;"#),
    ),
    (
        "DEFINE FIELD OVERWRITE idempotency_key ON model_lane_authority TYPE string\n",
        Inverse::Previous(r#"DEFINE FIELD OVERWRITE idempotency_key ON model_lane_authority TYPE string PERMISSIONS FOR select WHERE $wp012_recovery_discovery_only != true FOR create, update FULL;"#),
    ),
    // MT-172 part B0: the list of earlier runs of a person.
    ("DEFINE TABLE OVERWRITE model_lane_run_summary ", Inverse::Added),
    ("DEFINE FIELD OVERWRITE record_kind ON model_lane_run_summary ", Inverse::Added),
    ("DEFINE FIELD OVERWRITE aggregate_id ON model_lane_run_summary ", Inverse::Added),
    ("DEFINE FIELD OVERWRITE owner_account_id ON model_lane_run_summary ", Inverse::Added),
    ("DEFINE FIELD OVERWRITE actor_principal_id ON model_lane_run_summary ", Inverse::Added),
    ("DEFINE FIELD OVERWRITE access_space_id ON model_lane_run_summary ", Inverse::Added),
    ("DEFINE FIELD OVERWRITE workspace_id ON model_lane_run_summary ", Inverse::Added),
    ("DEFINE FIELD OVERWRITE earlier_session_id ON model_lane_run_summary ", Inverse::Added),
    ("DEFINE FIELD OVERWRITE process_uuid ON model_lane_run_summary ", Inverse::Added),
    ("DEFINE FIELD OVERWRITE run_key ON model_lane_run_summary ", Inverse::Added),
    ("DEFINE FIELD OVERWRITE state ON model_lane_run_summary ", Inverse::Added),
    ("DEFINE FIELD OVERWRITE event_seq ON model_lane_run_summary ", Inverse::Added),
    ("DEFINE FIELD OVERWRITE created_at ON model_lane_run_summary ", Inverse::Added),
    ("DEFINE FIELD OVERWRITE shown ON model_lane_run_summary ", Inverse::Added),
    ("DEFINE INDEX OVERWRITE model_lane_run_summary_person ON model_lane_run_summary ", Inverse::Added),
    ("DEFINE INDEX OVERWRITE model_lane_run_summary_run ON model_lane_run_summary ", Inverse::Added),
    ("DEFINE FUNCTION OVERWRITE fn::wp012_run_summary(", Inverse::Added),
    ("DEFINE FUNCTION OVERWRITE fn::wp012_own_earlier_row(", Inverse::Added),
    ("DEFINE FUNCTION OVERWRITE fn::wp012_cut_off_access(", Inverse::Added),
    ("DEFINE FUNCTION OVERWRITE fn::wp012_run_cut_off(", Inverse::Added),
    ("DEFINE FUNCTION OVERWRITE fn::wp012_lane_cut_off(", Inverse::Added),
    ("DEFINE FUNCTION OVERWRITE fn::wp012_earlier_chat_summary(", Inverse::Added),
    ("DEFINE FUNCTION OVERWRITE fn::wp012_earlier_chat_message(", Inverse::Added),
    (
        "DEFINE TABLE OVERWRITE model_lane_authority ",
        Inverse::Previous(r#"DEFINE TABLE OVERWRITE model_lane_authority SCHEMAFULL
    PERMISSIONS FOR select WHERE IF $wp012_recovery_discovery_only = true {
        fn::wp012_recovery_discovery_access($this)
    } ELSE IF record_kind = 'role_evidence' AND $wp012_original_purpose = 'source_read' AND $wp012_routing_original.action = 'read' AND $wp012_routing_original.execution_id != '' {
        fn::wp012_routing_ack_read_source($this, $execution_id, $stage_id)
            AND fn::wp012_model_lane_role_record_identity($this, { owner_account_id: owner_account_id, actor_principal_id: actor_principal_id,
                authenticated_session_id: authenticated_session_id, access_space_id: access_space_id, workspace_id: workspace_id })
    } ELSE IF $wp012_original_purpose = 'promotion_decision_read' {
        fn::wp012_promotion_public_record($this) AND fn::wp012_promotion_identity($this)
    } ELSE IF $wp012_original_purpose IN ['final_promotion_read', 'final_promotion_record'] {
        fn::wp012_promotion_source_access($this, false) AND fn::wp012_promotion_identity($this)
    } ELSE IF record_kind = 'producer_association' {
        fn::wp012_validator_association_record($this, false)
    } ELSE IF $wp012_role_evidence_capture != NONE {
        fn::wp012_model_lane_role_target_capture($this)
    } ELSE IF $wp012_role_evidence_consume != NONE {
        fn::wp012_model_lane_role_consume($this)
    } ELSE IF $wp012_role_evidence_create != NONE AND record_kind IN ['role_evidence', 'validator_designation', 'role_evidence_consumption'] {
        fn::wp012_model_lane_role_create($this)
    } ELSE {
        fn::wp012_model_lane_source_access($this, false) AND (IF $wp012_original_purpose = 'navigation_read' { fn::wp012_model_lane_navigation_identity($this) } ELSE { fn::wp012_model_lane_source_identity($this) })
    }
    FOR create WHERE IF $wp012_original_purpose = 'final_promotion_record' {
        fn::wp012_promotion_source_access($this, true) AND fn::wp012_promotion_identity($this)
    } ELSE IF record_kind = 'producer_association' {
        fn::wp012_validator_association_record($this, true)
    } ELSE IF record_kind IN ['role_evidence', 'validator_designation', 'role_evidence_consumption'] {
        fn::wp012_model_lane_role_create($this)
    } ELSE {
        ($wp012_original_action = 'create'
            OR ($wp012_original_purpose = 'recovery_execute' AND $wp012_original_action = 'update')
            OR ($wp012_original_purpose = 'routing_transition' AND $wp012_original_action = 'update' AND record_kind IN ['message', 'context_artifact']))
        AND fn::wp012_model_lane_source_access($this, true) AND fn::wp012_model_lane_source_identity($this)
    }
    FOR update WHERE record_kind = 'run' AND fn::wp012_run_attachment_authority($this, true)
    FOR delete NONE;"#),
    ),
    (
        "DEFINE FIELD OVERWRITE last_transition_event_id ON knowledge_crdt_ai_edit_proposals ",
        Inverse::Previous("DEFINE FIELD IF NOT EXISTS last_transition_event_id ON knowledge_crdt_ai_edit_proposals TYPE record<kernel_event_ledger>;"),
    ),
    (
        "DEFINE FIELD OVERWRITE owner_account_id ON kernel_crdt_updates ",
        Inverse::Previous("DEFINE FIELD IF NOT EXISTS owner_account_id ON kernel_crdt_updates TYPE string;"),
    ),
    (
        "DEFINE FIELD OVERWRITE actor_principal_id ON kernel_crdt_updates ",
        Inverse::Previous("DEFINE FIELD IF NOT EXISTS actor_principal_id ON kernel_crdt_updates TYPE string;"),
    ),
    (
        "DEFINE FIELD OVERWRITE authenticated_session_id ON kernel_crdt_updates ",
        Inverse::Previous("DEFINE FIELD IF NOT EXISTS authenticated_session_id ON kernel_crdt_updates TYPE string;"),
    ),
    (
        "DEFINE FIELD OVERWRITE access_space_id ON kernel_crdt_updates ",
        Inverse::Previous("DEFINE FIELD IF NOT EXISTS access_space_id ON kernel_crdt_updates TYPE string;"),
    ),
    (
        "DEFINE FIELD OVERWRITE owner_account_id ON kernel_crdt_snapshots ",
        Inverse::Previous("DEFINE FIELD IF NOT EXISTS owner_account_id ON kernel_crdt_snapshots TYPE string;"),
    ),
    (
        "DEFINE FIELD OVERWRITE actor_principal_id ON kernel_crdt_snapshots ",
        Inverse::Previous("DEFINE FIELD IF NOT EXISTS actor_principal_id ON kernel_crdt_snapshots TYPE string;"),
    ),
    (
        "DEFINE FIELD OVERWRITE authenticated_session_id ON kernel_crdt_snapshots ",
        Inverse::Previous("DEFINE FIELD IF NOT EXISTS authenticated_session_id ON kernel_crdt_snapshots TYPE string;"),
    ),
    (
        "DEFINE FIELD OVERWRITE access_space_id ON kernel_crdt_snapshots ",
        Inverse::Previous("DEFINE FIELD IF NOT EXISTS access_space_id ON kernel_crdt_snapshots TYPE string;"),
    ),
    (
        "DEFINE FIELD OVERWRITE owner_account_id ON knowledge_crdt_agent_lane_leases ",
        Inverse::Previous("DEFINE FIELD IF NOT EXISTS owner_account_id ON knowledge_crdt_agent_lane_leases TYPE string;"),
    ),
    (
        "DEFINE FIELD OVERWRITE actor_principal_id ON knowledge_crdt_agent_lane_leases ",
        Inverse::Previous("DEFINE FIELD IF NOT EXISTS actor_principal_id ON knowledge_crdt_agent_lane_leases TYPE string;"),
    ),
    (
        "DEFINE FIELD OVERWRITE authenticated_session_id ON knowledge_crdt_agent_lane_leases ",
        Inverse::Previous("DEFINE FIELD IF NOT EXISTS authenticated_session_id ON knowledge_crdt_agent_lane_leases TYPE string;"),
    ),
    (
        "DEFINE FIELD OVERWRITE access_space_id ON knowledge_crdt_agent_lane_leases ",
        Inverse::Previous("DEFINE FIELD IF NOT EXISTS access_space_id ON knowledge_crdt_agent_lane_leases TYPE string;"),
    ),
    (
        "DEFINE FIELD OVERWRITE workspace_id ON knowledge_crdt_agent_lane_leases ",
        Inverse::Previous("DEFINE FIELD IF NOT EXISTS workspace_id ON knowledge_crdt_agent_lane_leases TYPE string;"),
    ),
    (
        "DEFINE FIELD OVERWRITE recorded_event_id ON knowledge_crdt_agent_lane_leases ",
        Inverse::Previous("DEFINE FIELD IF NOT EXISTS recorded_event_id ON knowledge_crdt_agent_lane_leases TYPE record<kernel_event_ledger>;"),
    ),
    (
        "DEFINE FIELD OVERWRITE last_transition_event_id ON knowledge_crdt_agent_lane_leases ",
        Inverse::Previous("DEFINE FIELD IF NOT EXISTS last_transition_event_id ON knowledge_crdt_agent_lane_leases TYPE record<kernel_event_ledger>;"),
    ),
    (
        "DEFINE FIELD OVERWRITE owner_account_id ON knowledge_crdt_ai_edit_proposals ",
        Inverse::Previous("DEFINE FIELD IF NOT EXISTS owner_account_id ON knowledge_crdt_ai_edit_proposals TYPE string;"),
    ),
    (
        "DEFINE FIELD OVERWRITE actor_principal_id ON knowledge_crdt_ai_edit_proposals ",
        Inverse::Previous("DEFINE FIELD IF NOT EXISTS actor_principal_id ON knowledge_crdt_ai_edit_proposals TYPE string;"),
    ),
    (
        "DEFINE FIELD OVERWRITE authenticated_session_id ON knowledge_crdt_ai_edit_proposals ",
        Inverse::Previous("DEFINE FIELD IF NOT EXISTS authenticated_session_id ON knowledge_crdt_ai_edit_proposals TYPE string;"),
    ),
    (
        "DEFINE FIELD OVERWRITE access_space_id ON knowledge_crdt_ai_edit_proposals ",
        Inverse::Previous("DEFINE FIELD IF NOT EXISTS access_space_id ON knowledge_crdt_ai_edit_proposals TYPE string;"),
    ),
    (
        "DEFINE FUNCTION OVERWRITE fn::wp012_model_lane_operation_matrix(",
        Inverse::Previous(r#"DEFINE FUNCTION OVERWRITE fn::wp012_model_lane_operation_matrix($kind: string, $purpose: string, $action: string) {
    RETURN ($kind = 'workspace' AND $purpose IN ['consume', 'source_read', 'navigation_read', 'final_promotion_read', 'promotion_decision_read'] AND $action = 'read')
        OR ($kind = 'workspace' AND $purpose IN ['artifact_binding', 'handoff', 'guarded_message', 'run_create', 'lane_create', 'profile_admission_create', 'profile_admission_transition', 'profile_admission_finalization', 'workspace_claim', 'index_run_claim', 'cloud_projection_plan', 'cloud_consent_receipt', 'cloud_run', 'cloud_lane', 'cloud_consent_denial', 'diagnostic_record', 'recovery_checkpoint_record'] AND $action = 'create')
        OR ($kind = 'workspace' AND $purpose = 'profile_session_write' AND $action IN ['create', 'update'])
        OR ($kind = 'workspace' AND $purpose = 'recovery_execute' AND $action = 'update')
        OR ($kind = 'workspace' AND $purpose IN ['routing_create', 'run_attachment'] AND $action = 'create')
        OR ($kind = 'workspace' AND $purpose = 'routing_transition' AND $action = 'update')
        OR ($kind = 'workspace' AND $purpose = 'routing_diagnostics_read' AND $action = 'read')
        OR ($kind = 'workspace' AND $purpose = 'final_promotion_record' AND $action = 'create')
        OR ($kind = 'rich_document' AND $purpose IN ['crdt_update', 'crdt_snapshot', 'document_claim', 'proposal_record', 'proposal_decide', 'proposal_apply'] AND $action = 'update')
        OR ($kind IN ['workspace', 'rich_document'] AND $purpose IN ['lease_renew', 'lease_release', 'lease_expiry'] AND $action = 'update');
};"#),
    ),
    (
        "DEFINE FUNCTION OVERWRITE fn::wp012_model_lane_resource_domain(",
        Inverse::Previous(r#"DEFINE FUNCTION OVERWRITE fn::wp012_model_lane_resource_domain($resource: record<protected_resources>, $workspace: string, $kind: string, $subject: string) {
    IF $resource.resource_kind != $kind OR $resource.external_resource_id != $subject
        OR $resource.owner_account_id != $auth.account_id OR $resource.access_space_id != $auth.access_space_id
        OR $resource.lifecycle_state != 'active' OR $resource.created_by_principal_id.status != 'enabled' { RETURN NONE; };
    IF $kind = 'workspace' { RETURN IF $subject = $workspace { $resource } ELSE { NONE }; };
    LET $parent = $resource.parent_resource_id;
    RETURN IF $kind = 'rich_document' AND $parent != NONE AND $parent.resource_kind = 'workspace'
        AND $parent.external_resource_id = $workspace AND $parent.owner_account_id = $auth.account_id
        AND $parent.access_space_id = $auth.access_space_id AND $parent.lifecycle_state = 'active'
        AND $parent.created_by_principal_id.status = 'enabled' { $parent } ELSE { NONE };
};"#),
    ),
    (
        "DEFINE FUNCTION OVERWRITE fn::wp012_model_lane_original_grant(",
        Inverse::Previous(r#"DEFINE FUNCTION OVERWRITE fn::wp012_model_lane_original_grant($resource: record<protected_resources>, $grant: record<resource_grants>, $capability: string, $action: string) {
    RETURN fn::mt109_live_session() AND $grant.resource_id = $resource
        AND $grant.account_id = $auth.account_id AND $grant.principal_id = $auth.principal_id
        AND $grant.access_space_id = $auth.access_space_id AND $grant.status = 'active'
        AND $grant.revoked_at = NONE AND ($grant.expires_at = NONE OR $grant.expires_at > time::now())
        AND $grant.delegation_chain = $auth.delegation_chain AND $grant.actions CONTAINS $action
        AND $grant.capability_ids CONTAINS $capability AND $resource.policy_version <= $grant.policy_version
        AND $grant.policy_version <= $auth.policy_version
        AND fn::mt109_ledger_access($resource, $auth.id, $capability, $action);
};"#),
    ),
    (
        "DEFINE FUNCTION OVERWRITE fn::wp012_context_coordination_domain(",
        Inverse::Previous(r#"DEFINE FUNCTION OVERWRITE fn::wp012_context_coordination_domain($row: object) {
    IF !fn::mt109_live_session() OR $row.owner_account_id != record::id($auth.account_id)
        OR $row.actor_principal_id != record::id($auth.principal_id)
        OR $row.authenticated_session_id != record::id($auth.id)
        OR $row.access_space_id != record::id($auth.access_space_id)
        OR $row.authority_session_id != $auth.id
        OR $row.domain_key != fn::wp012_context_coordination_key($row) { RETURN false; };
    LET $resource = $row.canonical_workspace;
    IF $resource.resource_kind != 'workspace' OR $resource.external_resource_id != $row.workspace_id
        OR $resource.owner_account_id != $auth.account_id OR $resource.access_space_id != $auth.access_space_id
        OR $resource.lifecycle_state != 'active' OR $resource.created_by_principal_id.status != 'enabled' { RETURN false; };
    IF $row.domain_kind = 'workspace' {
        RETURN $row.domain_id = $row.workspace_id AND $row.canonical_run = NONE AND $row.canonical_lane = NONE;
    };
    LET $run = $row.canonical_run;
    IF $run = NONE OR $run.record_kind != 'run' OR $run.aggregate_id != $row.run_id
        OR $run.owner_account_id != $row.owner_account_id OR $run.actor_principal_id != $row.actor_principal_id
        OR $run.authenticated_session_id != $row.authenticated_session_id OR $run.access_space_id != $row.access_space_id
        OR $run.workspace_id != $row.workspace_id OR $run.event_id != record::id($run.event_ledger_event_id)
        OR $run.event_seq != $run.event_ledger_event_id.event_sequence
        OR $run.event_ledger_event_id.owner_account_id != $row.owner_account_id
        OR $run.event_ledger_event_id.actor_principal_id != $row.actor_principal_id
        OR $run.event_ledger_event_id.authenticated_session_id != $row.authenticated_session_id
        OR $run.event_ledger_event_id.access_space_id != $row.access_space_id
        OR $run.event_ledger_event_id.workspace_id != $row.workspace_id { RETURN false; };
    IF $row.domain_kind = 'run' { RETURN $row.domain_id = $row.run_id AND $row.canonical_lane = NONE; };
    LET $lane = $row.canonical_lane;
    RETURN $row.domain_kind = 'lane' AND $lane != NONE AND $lane.record_kind = 'lane'
        AND $lane.aggregate_id = $row.domain_id AND $lane.run_id = $row.run_id
        AND $lane.owner_account_id = $row.owner_account_id AND $lane.actor_principal_id = $row.actor_principal_id
        AND $lane.authenticated_session_id = $row.authenticated_session_id AND $lane.access_space_id = $row.access_space_id
        AND $lane.workspace_id = $row.workspace_id AND $lane.event_id = record::id($lane.event_ledger_event_id)
        AND $lane.event_seq = $lane.event_ledger_event_id.event_sequence
        AND $lane.event_ledger_event_id.owner_account_id = $row.owner_account_id
        AND $lane.event_ledger_event_id.actor_principal_id = $row.actor_principal_id
        AND $lane.event_ledger_event_id.authenticated_session_id = $row.authenticated_session_id
        AND $lane.event_ledger_event_id.access_space_id = $row.access_space_id
        AND $lane.event_ledger_event_id.workspace_id = $row.workspace_id;
};"#),
    ),
    (
        "DEFINE FUNCTION OVERWRITE fn::wp012_context_coordination_candidate(",
        Inverse::Previous(r#"DEFINE FUNCTION OVERWRITE fn::wp012_context_coordination_candidate($row: object, $resource: record<protected_resources>, $grant: record<resource_grants>, $capability: string, $action: string, $purpose: string) {
    RETURN fn::wp012_context_coordination_envelope($row, $resource, $grant, $capability, $action, $purpose, $subject_kind, $subject_id);
};"#),
    ),
    (
        "DEFINE FUNCTION OVERWRITE fn::wp012_context_coordination_candidate_is_holder(",
        Inverse::Previous(r#"DEFINE FUNCTION OVERWRITE fn::wp012_context_coordination_candidate_is_holder($row: object, $grant: record<resource_grants>, $capability: string, $action: string, $purpose: string) {
    RETURN $grant = $row.authority_grant_id AND $grant.resource_id = $row.authority_resource_id
        AND $row.authority_subject_kind = $subject_kind AND $row.authority_subject_id = $subject_id
        AND $capability = $row.authority_capability_id
        AND $action = $row.authority_action AND $purpose = $row.authority_purpose
        AND fn::wp012_context_coordination_holder($row);
};"#),
    ),
    (
        "DEFINE TABLE OVERWRITE model_lane_context_coordination ",
        Inverse::Previous(r#"DEFINE TABLE OVERWRITE model_lane_context_coordination SCHEMAFULL
    PERMISSIONS FOR select WHERE fn::wp012_context_coordination_candidate($this, type::record('protected_resources', $resource_id), type::record('resource_grants', $grant_id), $capability_id, $coordination_action, $coordination_purpose)
    FOR create WHERE fn::wp012_context_coordination_candidate($this, type::record('protected_resources', $resource_id), type::record('resource_grants', $grant_id), $capability_id, $coordination_action, $coordination_purpose) AND fn::wp012_context_coordination_candidate_is_holder($this, type::record('resource_grants', $grant_id), $capability_id, $coordination_action, $coordination_purpose) AND state = 'held'
        AND generation = 1 AND revision = 1 AND admitted_at <= time::now()
        AND deadline > admitted_at AND deadline <= admitted_at + 5m AND released_at = NONE
        AND token_proof = NONE AND validated_admission_at = NONE
    FOR update WHERE fn::wp012_context_coordination_candidate($this, type::record('protected_resources', $resource_id), type::record('resource_grants', $grant_id), $capability_id, $coordination_action, $coordination_purpose)
    FOR delete NONE;"#),
    ),
    (
        "DEFINE EVENT OVERWRITE wp012_context_coordination_transition ",
        Inverse::Previous(r#"DEFINE EVENT OVERWRITE wp012_context_coordination_transition ON model_lane_context_coordination
WHEN $event = 'UPDATE'
THEN {
    IF !fn::wp012_context_coordination_domain($before) OR !fn::wp012_context_coordination_candidate($after, type::record('protected_resources', $resource_id), type::record('resource_grants', $grant_id), $capability_id, $coordination_action, $coordination_purpose) OR !fn::wp012_context_coordination_candidate_is_holder($after, type::record('resource_grants', $grant_id), $capability_id, $coordination_action, $coordination_purpose)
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
            OR $after.admitted_at > time::now() OR $after.deadline <= time::now()
            OR $after.deadline > time::now() + 5m OR $after.released_at != NONE {
            THROW 'HSK-403-CONTEXT-COORDINATION';
        };
    };
};"#),
    ),
    (
        "DEFINE FIELD OVERWRITE authority_purpose ON model_lane_context_coordination ",
        Inverse::Previous("DEFINE FIELD OVERWRITE authority_purpose ON model_lane_context_coordination TYPE 'consume' | 'recovery_execute' | 'artifact_binding' | 'handoff' | 'guarded_message' | 'document_claim' | 'workspace_claim' | 'index_run_claim' | 'lease_renew' | 'lease_release' | 'lease_expiry' | 'crdt_update' | 'crdt_snapshot' | 'proposal_record' | 'proposal_decide' | 'proposal_apply' | 'cloud_projection_plan' | 'cloud_consent_receipt' | 'cloud_run' | 'cloud_lane' | 'cloud_consent_denial' | 'recovery_checkpoint_record';"),
    ),
    (
        "DEFINE FIELD OVERWRITE admitted_at ON model_lane_context_coordination ",
        Inverse::Previous("DEFINE FIELD OVERWRITE admitted_at ON model_lane_context_coordination TYPE datetime\n    VALUE IF $before = NONE OR (($before.state = 'released' OR $before.deadline <= time::now()) AND $this.state = 'held') {\n        time::now()\n    } ELSE { $before.admitted_at };"),
    ),
    (
        "DEFINE FIELD OVERWRITE validated_admission_at ON model_lane_context_coordination ",
        Inverse::Previous("DEFINE FIELD OVERWRITE validated_admission_at ON model_lane_context_coordination TYPE option<datetime>\n    VALUE IF $before = NONE OR $this.generation != $before.generation { NONE }\n        ELSE IF $before.validated_admission_at = NONE AND $value != NONE { time::now() }\n        ELSE { $before.validated_admission_at };"),
    ),
    ("DEFINE FUNCTION OVERWRITE fn::wp012_cloud_revocation_cleanup_witness(", Inverse::Added),
    ("DEFINE FUNCTION OVERWRITE fn::wp012_cloud_revocation_cleanup_event(", Inverse::Added),
    ("DEFINE FUNCTION OVERWRITE fn::wp012_cloud_revocation_cleanup_transition(", Inverse::Added),
    ("DEFINE FUNCTION OVERWRITE fn::wp012_cloud_revocation_cleanup_projection(", Inverse::Added),
    (
        "DEFINE FIELD OVERWRITE lease_id ON knowledge_crdt_agent_lane_leases ",
        Inverse::Previous("DEFINE FIELD OVERWRITE lease_id ON knowledge_crdt_agent_lane_leases TYPE string ASSERT IF $this.owner_account_id = NONE AND $this.actor_principal_id = NONE AND $this.authenticated_session_id = NONE AND $this.access_space_id = NONE AND $this.workspace_id = NONE { (record::id($this.id) = $value) } ELSE { $this.owner_account_id != NONE AND $this.actor_principal_id != NONE AND $this.authenticated_session_id != NONE AND $this.access_space_id != NONE AND $this.workspace_id != NONE AND record::id($this.id) = crypto::sha256(string::join(['handshake.model-lane.authority.v1', 'crdt_lease', $value, $this.owner_account_id, $this.actor_principal_id, $this.authenticated_session_id, $this.access_space_id, $this.workspace_id], '\\u0000')) };"),
    ),
    (
        "DEFINE FUNCTION OVERWRITE fn::wp012_model_lane_application_evidence(",
        Inverse::Fragments(&[
            (
                r#"    LET $proposal_workspace_id = $proposal.workspace_id;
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
"#,
                r#"    LET $bases = SELECT * FROM kernel_crdt_updates WHERE update_id = $proof.base_update_id
        AND owner_account_id = $proposal.owner_account_id AND actor_principal_id = $proposal.actor_principal_id
        AND authenticated_session_id = $proposal.authenticated_session_id AND access_space_id = $proposal.access_space_id
        AND workspace_id = $proposal.workspace_id AND document_id = $proposal.document_id
        AND crdt_document_id = $proposal.crdt_document_id AND update_seq = $proposal.base_update_seq;
    LET $snapshots = SELECT * FROM kernel_crdt_snapshots WHERE snapshot_id = $proof.base_snapshot_id
        AND owner_account_id = $proposal.owner_account_id AND actor_principal_id = $proposal.actor_principal_id
        AND authenticated_session_id = $proposal.authenticated_session_id AND access_space_id = $proposal.access_space_id
        AND workspace_id = $proposal.workspace_id AND document_id = $proposal.document_id
        AND crdt_document_id = $proposal.crdt_document_id AND covered_update_seq = $proposal.base_update_seq;
"#,
            ),
            (
            r#"    // Empty strings stand for a part that does not exist: the update at base 0, and the snapshot at a base without one.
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
"#,
            r#"    RETURN array::len($bases) = 1 AND array::len($snapshots) = 1
        AND $bases[0].state_vector_after = $proposal.base_state_vector
        AND $snapshots[0].state_vector = $proposal.base_state_vector
        AND $proof.base_update_event_id = record::id($bases[0].event_ledger_event_id)
        AND $proof.base_snapshot_event_id = record::id($snapshots[0].event_ledger_event_id)
        AND $bases[0].event_ledger_event_id.owner_account_id = $proposal.owner_account_id
        AND $bases[0].event_ledger_event_id.actor_principal_id = $proposal.actor_principal_id
        AND $bases[0].event_ledger_event_id.authenticated_session_id = $proposal.authenticated_session_id
        AND $bases[0].event_ledger_event_id.access_space_id = $proposal.access_space_id
        AND $bases[0].event_ledger_event_id.workspace_id = $proposal.workspace_id
        AND $snapshots[0].event_ledger_event_id.owner_account_id = $proposal.owner_account_id
        AND $snapshots[0].event_ledger_event_id.actor_principal_id = $proposal.actor_principal_id
        AND $snapshots[0].event_ledger_event_id.authenticated_session_id = $proposal.authenticated_session_id
        AND $snapshots[0].event_ledger_event_id.access_space_id = $proposal.access_space_id
        AND $snapshots[0].event_ledger_event_id.workspace_id = $proposal.workspace_id
"#,
        )]),
    ),
    (
        "DEFINE EVENT OVERWRITE wp012_model_lane_proposal_transition ON knowledge_crdt_ai_edit_proposals ",
        Inverse::Previous(r#"DEFINE EVENT OVERWRITE wp012_model_lane_proposal_transition ON knowledge_crdt_ai_edit_proposals WHEN $event = 'UPDATE' THEN {
    IF !fn::wp012_model_lane_proposal_access($before, true) OR !fn::wp012_model_lane_proposal_access($after, true)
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
        IF array::len($updates) != 1 OR !fn::wp012_model_lane_crdt_document_access($updates[0], false, false)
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
};"#),
    ),
    // DX-172-FN-ISOLATED-VARS-01: SurrealDB 3.2.0 isolates custom-function bodies on the compute
    // path, so these declarations pass formerly ambient query bindings as explicit
    // trailing `any` parameters. Each inverse is the unchanged revision 171 text.
    (
        "DEFINE TABLE OVERWRITE model_lane_recovery_order ",
        Inverse::Previous(r#"DEFINE TABLE OVERWRITE model_lane_recovery_order SCHEMAFULL
    PERMISSIONS FOR select, create, update WHERE fn::wp012_model_lane_original_operation($this)
        AND $wp012_original_purpose = 'recovery_execute' AND $wp012_original_action = 'update'
        AND $wp012_original_subject_kind = 'workspace'
        AND $wp012_original_capability = 'model_lane.recovery.execute'
        AND fn::wp012_context_coordination_fence($this, 'run', run_id)
    FOR delete NONE;"#),
    ),
    (
        "DEFINE TABLE OVERWRITE model_lane_schema_registry ",
        Inverse::Previous(r#"DEFINE TABLE OVERWRITE model_lane_schema_registry SCHEMAFULL
    PERMISSIONS FOR select WHERE fn::wp012_model_lane_catalog_read($this)
    FOR create, update, delete NONE;"#),
    ),
    (
        "DEFINE TABLE OVERWRITE model_lane_routing_execution ",
        Inverse::Previous(r#"DEFINE TABLE OVERWRITE model_lane_routing_execution SCHEMAFULL
    PERMISSIONS FOR select WHERE fn::wp012_routing_record_access($this, false, 'model_lane_routing_execution')
    FOR create WHERE fn::wp012_routing_record_access($this, true, 'model_lane_routing_execution') AND $wp012_original_purpose = 'routing_create'
    FOR update WHERE fn::wp012_routing_record_access($this, true, 'model_lane_routing_execution') AND $wp012_original_purpose = 'routing_transition'
    FOR delete NONE;"#),
    ),
    (
        "DEFINE TABLE OVERWRITE model_lane_routing_stage_attempt ",
        Inverse::Previous(r#"DEFINE TABLE OVERWRITE model_lane_routing_stage_attempt SCHEMAFULL
    PERMISSIONS FOR select WHERE fn::wp012_routing_record_access($this, false, 'model_lane_routing_stage_attempt')
    FOR create WHERE fn::wp012_routing_record_access($this, true, 'model_lane_routing_stage_attempt')
    FOR update WHERE fn::wp012_routing_record_access($this, true, 'model_lane_routing_stage_attempt') AND $wp012_original_purpose = 'routing_transition'
    FOR delete NONE;"#),
    ),
    (
        "DEFINE TABLE OVERWRITE model_lane_routing_outbox ",
        Inverse::Previous(r#"DEFINE TABLE OVERWRITE model_lane_routing_outbox SCHEMAFULL
    PERMISSIONS FOR select WHERE fn::wp012_routing_record_access($this, false, 'model_lane_routing_outbox')
    FOR create WHERE fn::wp012_routing_record_access($this, true, 'model_lane_routing_outbox')
    FOR update WHERE fn::wp012_routing_record_access($this, true, 'model_lane_routing_outbox') AND $wp012_original_purpose = 'routing_transition'
    FOR delete NONE;"#),
    ),
    (
        "DEFINE TABLE OVERWRITE model_lane_routing_extra_event_link ",
        Inverse::Previous(r#"DEFINE TABLE OVERWRITE model_lane_routing_extra_event_link SCHEMAFULL
    PERMISSIONS FOR select WHERE fn::wp012_routing_extra_link_access($this, false)
    FOR create WHERE fn::wp012_routing_extra_link_access($this, true)
    FOR update, delete NONE;"#),
    ),
    (
        "DEFINE FUNCTION OVERWRITE fn::wp012_context_coordination_fence(",
        Inverse::Previous(r#"DEFINE FUNCTION OVERWRITE fn::wp012_context_coordination_fence($row: object, $kind: string, $identity: string) {
    IF !fn::wp012_model_lane_original_operation($row) OR !type::is_array($wp012_fences) { RETURN false; };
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
};"#),
    ),
    (
        "DEFINE FUNCTION OVERWRITE fn::wp012_model_lane_original_operation(",
        Inverse::Previous(r#"DEFINE FUNCTION OVERWRITE fn::wp012_model_lane_original_operation($row: object) {
    IF !fn::mt109_live_session() OR $wp012_original_grant = NONE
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
    RETURN fn::wp012_model_lane_resource_domain($resource, $row.workspace_id, $kind, $subject) != NONE
        AND fn::wp012_model_lane_original_grant($resource, $grant, $wp012_original_capability, $wp012_original_action)
        AND fn::wp012_model_lane_operation_matrix($kind, $wp012_original_purpose, $wp012_original_action)
        AND ($wp012_original_purpose != 'navigation_read' OR $wp012_original_capability = 'model_lane.navigation.read')
        AND ($wp012_original_purpose != 'recovery_execute' OR $wp012_original_capability = 'model_lane.recovery.execute')
        AND ($wp012_original_purpose NOT IN ['routing_create', 'routing_transition', 'run_attachment', 'recovery_checkpoint_record'] OR $wp012_original_capability = 'fs.write')
        AND ($wp012_original_purpose != 'routing_diagnostics_read' OR $wp012_original_capability = 'diagnostics.read')
        AND ($wp012_original_purpose NOT IN ['final_promotion_read', 'promotion_decision_read'] OR $wp012_original_capability = 'fs.read')
        AND ($wp012_original_purpose != 'final_promotion_record' OR $wp012_original_capability = 'fs.write')
        AND ($wp012_original_purpose NOT IN ['proposal_record', 'proposal_decide', 'proposal_apply'] OR $wp012_original_capability = 'fs.write')
        AND ($kind != 'workspace' OR fn::mt109_has_workspace_access($row.workspace_id, $wp012_original_action, $wp012_original_capability));
};"#),
    ),
    (
        "DEFINE FUNCTION OVERWRITE fn::wp012_recovery_discovery_access(",
        Inverse::Previous(r#"DEFINE FUNCTION OVERWRITE fn::wp012_recovery_discovery_access($row: object) {
    RETURN $wp012_recovery_discovery_only = true AND $wp012_original_purpose = 'recovery_execute'
        AND $wp012_original_subject_kind = 'workspace' AND $wp012_original_subject_id = $row.workspace_id
        AND $wp012_original_action = 'update' AND $wp012_original_capability = 'model_lane.recovery.execute'
        AND fn::wp012_model_lane_original_operation($row);
};"#),
    ),
    (
        "DEFINE FUNCTION OVERWRITE fn::wp012_model_lane_catalog_read(",
        Inverse::Previous(r#"DEFINE FUNCTION OVERWRITE fn::wp012_model_lane_catalog_read($row: object) {
    IF !fn::wp012_model_lane_original_operation($row)
        OR $row.record_kind != 'model_lane' OR $row.table_name != 'model_lane_authority'
        OR $row.source_component != 'swarm_orchestration::model_lane' { RETURN false; };
    RETURN $wp012_original_action = 'read'
        OR fn::wp012_context_coordination_purpose($wp012_original_purpose, $wp012_original_action);
};"#),
    ),
    (
        "DEFINE FUNCTION OVERWRITE fn::wp012_model_lane_crdt_admission(",
        Inverse::Previous(r#"DEFINE FUNCTION OVERWRITE fn::wp012_model_lane_crdt_admission($row: object) {
    LET $record = encoding::json::decode($row.record_json);
    LET $binding = $record.crdt_authority_binding;
    IF $binding = NONE OR $binding = NULL { RETURN true; };
    IF !type::is_object($binding) OR $wp012_original_purpose != 'guarded_message'
        OR !fn::wp012_context_coordination_fence($row, 'workspace', $row.workspace_id)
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
        LET $proposal_key = crypto::sha256(string::join(['handshake.model-lane.authority.v1', 'crdt_proposal', $binding.crdt_proposal_ref,
            $row.owner_account_id, $row.actor_principal_id, $row.authenticated_session_id,
            $row.access_space_id, $row.workspace_id], '\u0000'));
        LET $proposal = SELECT * FROM ONLY type::record('knowledge_crdt_ai_edit_proposals', $proposal_key);
        IF !fn::wp012_model_lane_proposal_identity($proposal) OR $proposal.review_state != 'approved'
            OR $proposal.document_id != $binding.document_id OR $proposal.crdt_document_id != $binding.crdt_document_id
            OR $proposal.actor_id != $binding.actor_id OR $proposal.actor_kind != $binding.actor_kind
            OR $proposal.session_id != $binding.crdt_session_id OR $proposal.correlation_id != $binding.crdt_trace_id
            OR $proposal.lease_id != $lease.id OR $proposal.applied_update_id != $binding.update_id
            OR $proposal.applied_update_sha256 != $proposal.diff_sha256
            OR $proposal.applied_event_id.payload.update_event_ledger_event_id != $binding.update_event_ledger_event_id
            OR !fn::wp012_model_lane_application_evidence($proposal,
                (SELECT * FROM ONLY type::record('kernel_crdt_updates', crypto::sha256(string::join([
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
};"#),
    ),
    (
        "DEFINE FUNCTION OVERWRITE fn::wp012_model_lane_canonical_record_identity(",
        Inverse::Previous(r#"DEFINE FUNCTION OVERWRITE fn::wp012_model_lane_canonical_record_identity($row: object) {
    IF $row.record_kind = 'run' AND $row.event_ledger_event_id.event_type = 'MODEL_LANE_AUTHORITY_REPLACED' {
        RETURN fn::wp012_run_attachment_identity($row);
    };
    IF $row.record_kind NOT IN ['run', 'lane', 'message', 'context_artifact', 'context_handoff',
            'recovery_checkpoint', 'recovery_event', 'lease', 'diagnostic_tier', 'mt_runtime_status',
            'launch_admission', 'launch_admission_transition']
        OR !type::is_string($row.aggregate_id) OR string::trim($row.aggregate_id) = ''
        OR !type::is_string($row.run_id) OR string::trim($row.run_id) = ''
        OR !type::is_string($row.idempotency_key) OR string::trim($row.idempotency_key) = '' { RETURN false; };
    LET $key = crypto::sha256(string::join(['handshake.model-lane.authority.v1',
        $row.record_kind, $row.aggregate_id, $row.owner_account_id, $row.actor_principal_id,
        $row.authenticated_session_id, $row.access_space_id, $row.workspace_id], '\u0000'));
    LET $ledger = $row.event_ledger_event_id;
    IF record::id($row.id) != $key OR $ledger = NONE OR $row.event_id != record::id($ledger)
        OR $ledger.event_id != $row.event_id OR $ledger.source_component != 'model_lane'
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
};"#),
    ),
    (
        "DEFINE FUNCTION OVERWRITE fn::wp012_model_lane_navigation_identity(",
        Inverse::Previous(r#"DEFINE FUNCTION OVERWRITE fn::wp012_model_lane_navigation_identity($row: object) {
    RETURN fn::wp012_model_lane_original_operation($row) AND $wp012_original_purpose = 'navigation_read'
        AND fn::wp012_model_lane_canonical_record_identity($row);
};"#),
    ),
    (
        "DEFINE FUNCTION OVERWRITE fn::wp012_model_lane_recording_kind(",
        Inverse::Previous(r#"DEFINE FUNCTION OVERWRITE fn::wp012_model_lane_recording_kind($kind: string) {
    RETURN ($wp012_original_purpose = 'diagnostic_record' AND $kind = 'diagnostic_tier')
        OR ($wp012_original_purpose = 'recovery_checkpoint_record' AND $kind = 'recovery_checkpoint');
};"#),
    ),
    ("DEFINE FUNCTION OVERWRITE fn::wp012_model_lane_navigation_naming_rows(", Inverse::Added),
    // Above: the rows of a run that name a bundle or an artifact, hidden ones included (MT-172.json, host_lead_20261222_patch_23_go).
    (
        "DEFINE FUNCTION OVERWRITE fn::wp012_model_lane_navigation_context_sources(",
        Inverse::Previous(r#"DEFINE FUNCTION OVERWRITE fn::wp012_model_lane_navigation_context_sources($scope: object) {
    LET $handoffs = SELECT * FROM model_lane_authority WHERE record_kind = 'context_handoff'
        AND owner_account_id = $scope.owner_account_id AND actor_principal_id = $scope.actor_principal_id
        AND authenticated_session_id = $scope.authenticated_session_id AND access_space_id = $scope.access_space_id
        AND workspace_id = $scope.workspace_id AND run_id = $scope.run_id
        AND fn::wp012_model_lane_navigation_identity($this);
    RETURN array::filter($handoffs, |$handoff| {
        LET $context = encoding::json::decode($handoff.record_json);
        LET $messages = SELECT * FROM model_lane_authority WHERE record_kind = 'message'
            AND aggregate_id = $context.source_message_id AND run_id = $handoff.run_id
            AND owner_account_id = $handoff.owner_account_id AND actor_principal_id = $handoff.actor_principal_id
            AND authenticated_session_id = $handoff.authenticated_session_id AND access_space_id = $handoff.access_space_id
            AND workspace_id = $handoff.workspace_id AND fn::wp012_model_lane_navigation_identity($this);
        IF array::len($messages) != 1 { RETURN false; };
        LET $source = encoding::json::decode($messages[0].record_json);
        LET $binding = $source.crdt_authority_binding;
        LET $crdt = $context.crdt_payload;
        IF $binding = NONE OR $binding = NULL OR $crdt = NONE OR $crdt = NULL
            OR $binding.workspace_id != $scope.workspace_id OR $crdt.workspace_id != $scope.workspace_id
            OR $crdt.schema_id != 'hsk.model_lane_crdt_payload@1'
            OR !fn::wp012_model_lane_navigation_document_read($scope, $binding.document_id)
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
        LET $updates = SELECT * FROM kernel_crdt_updates WHERE update_id = $binding.update_id
            AND document_id = $binding.document_id AND crdt_document_id = $binding.crdt_document_id
            AND owner_account_id = $scope.owner_account_id AND actor_principal_id = $scope.actor_principal_id
            AND authenticated_session_id = $scope.authenticated_session_id AND access_space_id = $scope.access_space_id
            AND workspace_id = $scope.workspace_id;
        IF array::len($updates) != 1 OR !fn::wp012_model_lane_crdt_document_identity($updates[0], false)
            OR $updates[0].update_sha256 != $crdt.update_sha256
            OR $updates[0].update_seq != $crdt.update_seq
            OR record::id($updates[0].event_ledger_event_id) != $binding.update_event_ledger_event_id { RETURN false; };
        LET $artifacts = SELECT * FROM model_lane_authority WHERE record_kind = 'context_artifact'
            AND run_id = $handoff.run_id AND owner_account_id = $handoff.owner_account_id
            AND actor_principal_id = $handoff.actor_principal_id AND authenticated_session_id = $handoff.authenticated_session_id
            AND access_space_id = $handoff.access_space_id AND workspace_id = $handoff.workspace_id
            AND fn::wp012_model_lane_navigation_identity($this);
        RETURN array::len(array::filter($artifacts, |$artifact| {
            LET $body = encoding::json::decode($artifact.record_json);
            RETURN $body.artifact_ref = $context.artifact_ref AND $body.artifact_sha256 = $context.artifact_sha256
                AND $body.content_hash = $context.content_hash;
        })) = 1;
    });
};"#),
    ),
    (
        "DEFINE FUNCTION OVERWRITE fn::wp012_model_lane_navigation_artifact_alias(",
        Inverse::Previous(r#"DEFINE FUNCTION OVERWRITE fn::wp012_model_lane_navigation_artifact_alias($row: object, $context: object, $value: string) {
    LET $artifacts = SELECT * FROM model_lane_authority WHERE record_kind = 'context_artifact'
        AND run_id = $row.run_id AND owner_account_id = $row.owner_account_id
        AND actor_principal_id = $row.actor_principal_id AND authenticated_session_id = $row.authenticated_session_id
        AND access_space_id = $row.access_space_id AND workspace_id = $row.workspace_id
        AND fn::wp012_model_lane_navigation_identity($this);
    LET $canonical = array::filter($artifacts, |$artifact| {
        LET $body = encoding::json::decode($artifact.record_json);
        RETURN $body.artifact_ref = $context.artifact_ref AND $body.artifact_sha256 = $context.artifact_sha256
            AND $body.content_hash = $context.content_hash;
    });
    IF array::len($canonical) != 1 { RETURN false; };
    LET $artifact = encoding::json::decode($canonical[0].record_json);
    RETURN $value IN [$artifact.artifact_ref, $artifact.artifact_binding_id, $artifact.artifact_manifest_ref,
        $artifact.artifact_payload_ref, $artifact.artifact_sha256, $artifact.content_hash];
};"#),
    ),
    (
        "DEFINE FUNCTION OVERWRITE fn::wp012_model_lane_navigation_child_match(",
        Inverse::Previous(r#"DEFINE FUNCTION OVERWRITE fn::wp012_model_lane_navigation_child_match($row: object, $selection: object) {
    IF $selection.lookup_kind = 'document_id' AND $row.record_kind NOT IN ['context_artifact', 'context_handoff'] {
        LET $messages = SELECT * FROM model_lane_authority WHERE record_kind = 'message'
            AND run_id = $row.run_id AND owner_account_id = $row.owner_account_id
            AND actor_principal_id = $row.actor_principal_id AND authenticated_session_id = $row.authenticated_session_id
            AND access_space_id = $row.access_space_id AND workspace_id = $row.workspace_id
            AND fn::wp012_model_lane_navigation_identity($this);
        RETURN array::len(array::filter($messages, |$message| {
            LET $source = encoding::json::decode($message.record_json);
            LET $binding = $source.crdt_authority_binding;
            RETURN $binding != NONE AND $binding != NULL AND $binding.workspace_id = $row.workspace_id
                AND $binding.document_id = $selection.lookup_ref
                AND fn::wp012_model_lane_navigation_document_read($row, $binding.document_id)
                AND ($row.record_kind != 'message' OR $row.id = $message.id)
                AND ($row.record_kind != 'lane' OR $row.aggregate_id = $source.inner.from_lane_id);
        })) > 0;
    };
    LET $contexts = fn::wp012_model_lane_navigation_context_sources($row);
    RETURN array::len(array::filter($contexts, |$context_row| {
        LET $context = encoding::json::decode($context_row.record_json);
        LET $body = encoding::json::decode($row.record_json);
        IF ($row.record_kind = 'context_handoff' AND $row.id != $context_row.id)
            OR ($row.record_kind = 'context_artifact' AND ($body.artifact_ref != $context.artifact_ref
                OR $body.artifact_sha256 != $context.artifact_sha256 OR $body.content_hash != $context.content_hash))
            OR ($row.record_kind = 'message' AND $body.inner.message_id != $context.source_message_id)
            OR ($row.record_kind = 'lane' AND $body.lane_id NOT IN [$context.source_lane_id, $context.downstream_lane_id]) { RETURN false; };
        IF ($selection.artifact_ref != NONE AND !fn::wp012_model_lane_navigation_artifact_alias($row, $context, $selection.artifact_ref))
            OR ($selection.context_bundle_id != NONE AND $context.context_bundle_id != $selection.context_bundle_id) { RETURN false; };
        IF $selection.lookup_kind = 'context_bundle_id' { RETURN $context.context_bundle_id = $selection.lookup_ref; };
        IF $selection.lookup_kind = 'artifact_ref' { RETURN fn::wp012_model_lane_navigation_artifact_alias($row, $context, $selection.lookup_ref); };
        RETURN $selection.lookup_kind = 'document_id' AND $context.crdt_payload.document_id = $selection.lookup_ref;
    })) > 0;
};"#),
    ),
    (
        "DEFINE FUNCTION OVERWRITE fn::wp012_model_lane_navigation_match(",
        Inverse::Previous(r#"DEFINE FUNCTION OVERWRITE fn::wp012_model_lane_navigation_match($row: object, $selection: object) {
    IF !fn::wp012_model_lane_navigation_identity($row)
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
            OR ($row.record_kind = 'recovery_event' AND $body.error_code = $value);
    };
    IF $kind IN ['context_bundle_id', 'artifact_ref', 'document_id'] {
        RETURN fn::wp012_model_lane_navigation_child_match($row, $selection);
    };
    -- Loom version/provenance and opaque memory/FEMS references remain unresolved.
    RETURN false;
};"#),
    ),
    // MT-172 round 52: the values of a read stand in a LET of their own, so that its index serves.
    (
        "DEFINE FUNCTION OVERWRITE fn::wp012_model_lane_navigation_sender_lane(",
        Inverse::Fragments(&[
            (
                r#"    LET $message_from_lane_id = $message.inner.from_lane_id;
    LET $lanes = SELECT * FROM model_lane_authority WHERE record_kind = 'lane'
        AND aggregate_id = $message_from_lane_id AND run_id = $row.run_id
"#,
                r#"    LET $lanes = SELECT * FROM model_lane_authority WHERE record_kind = 'lane'
        AND aggregate_id = $message.inner.from_lane_id AND run_id = $row.run_id
"#,
            ),
        ]),
    ),
    (
        "DEFINE FUNCTION OVERWRITE fn::wp012_model_lane_navigation_context_candidates(",
        Inverse::Fragments(&[
            (
                r#"    LET $row_run_id = $row.run_id;
    LET $handoffs = SELECT * FROM model_lane_authority WHERE record_kind = 'context_handoff'
        AND run_id = $row_run_id AND owner_account_id = $row.owner_account_id
"#,
                r#"    LET $handoffs = SELECT * FROM model_lane_authority WHERE record_kind = 'context_handoff'
        AND run_id = $row.run_id AND owner_account_id = $row.owner_account_id
"#,
            ),
        ]),
    ),
    (
        "DEFINE FUNCTION OVERWRITE fn::wp012_model_lane_navigation_context_message(",
        Inverse::Fragments(&[
            (
                r#"    LET $body_source_message_id = $body.source_message_id;
    LET $messages = SELECT * FROM model_lane_authority WHERE record_kind = 'message'
        AND aggregate_id = $body_source_message_id AND run_id = $row.run_id
"#,
                r#"    LET $messages = SELECT * FROM model_lane_authority WHERE record_kind = 'message'
        AND aggregate_id = $body.source_message_id AND run_id = $row.run_id
"#,
            ),
        ]),
    ),
    (
        "DEFINE FUNCTION OVERWRITE fn::wp012_model_lane_navigation_selector(",
        Inverse::Previous(r#"DEFINE FUNCTION OVERWRITE fn::wp012_model_lane_navigation_selector($row: object, $selection: object) {
    IF !fn::wp012_model_lane_navigation_identity($row) { RETURN false; };
    IF $row.record_kind IN ['context_artifact', 'context_handoff'] {
        LET $contexts = fn::wp012_model_lane_navigation_context_sources($row);
        LET $body = encoding::json::decode($row.record_json);
        IF array::len(array::filter($contexts, |$context| {
            LET $linked = encoding::json::decode($context.record_json);
            RETURN IF $row.record_kind = 'context_handoff' { $context.id = $row.id } ELSE {
                $linked.artifact_ref = $body.artifact_ref AND $linked.artifact_sha256 = $body.artifact_sha256
                    AND $linked.content_hash = $body.content_hash
            };
        })) = 0 { RETURN false; };
    };
    LET $runs = SELECT VALUE run_id FROM model_lane_authority
        WHERE owner_account_id = $row.owner_account_id AND actor_principal_id = $row.actor_principal_id
        AND authenticated_session_id = $row.authenticated_session_id AND access_space_id = $row.access_space_id
        AND workspace_id = $row.workspace_id AND fn::wp012_model_lane_navigation_match($this, $selection);
    IF $row.run_id NOT IN $runs { RETURN false; };
    IF $selection.lookup_kind IN ['artifact_ref', 'context_bundle_id', 'document_id']
        AND !fn::wp012_model_lane_navigation_child_match($row, $selection) { RETURN false; };
    LET $record = encoding::json::decode($row.record_json);
    LET $body = IF $row.record_kind = 'message' { $record.inner } ELSE { $record };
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
            LET $messages = SELECT VALUE record_json FROM model_lane_authority
                WHERE record_kind = 'message' AND aggregate_id = $selection.lookup_ref
                AND owner_account_id = $row.owner_account_id AND actor_principal_id = $row.actor_principal_id
                AND authenticated_session_id = $row.authenticated_session_id AND access_space_id = $row.access_space_id
                AND workspace_id = $row.workspace_id AND fn::wp012_model_lane_navigation_identity($this);
            IF array::len($messages) != 1 { RETURN false; };
            LET $message = encoding::json::decode($messages[0]).inner;
            RETURN $row.aggregate_id = $message.from_lane_id
                OR ($message.to_lane.target_kind = 'lane' AND $row.aggregate_id = $message.to_lane.target_id);
        };
        IF $row.record_kind = 'message' { RETURN $row.aggregate_id = $selection.lookup_ref; };
        IF $row.record_kind = 'context_handoff' { RETURN $body.source_message_id = $selection.lookup_ref; };
        IF $row.record_kind = 'context_artifact' {
            LET $messages = SELECT * FROM model_lane_authority WHERE record_kind = 'message'
                AND aggregate_id = $selection.lookup_ref AND run_id = $row.run_id
                AND owner_account_id = $row.owner_account_id AND actor_principal_id = $row.actor_principal_id
                AND authenticated_session_id = $row.authenticated_session_id AND access_space_id = $row.access_space_id
                AND workspace_id = $row.workspace_id AND fn::wp012_model_lane_navigation_identity($this);
            IF array::len($messages) != 1 { RETURN false; };
            LET $message = encoding::json::decode($messages[0].record_json).inner;
            RETURN $body.artifact_ref = $message.payload_ref OR $body.artifact_payload_ref = $message.payload_ref
                OR $body.artifact_sha256 = $message.payload_sha256 OR $body.content_hash = $message.payload_sha256;
        };
    };
    RETURN true;
};"#),
    ),
    // DX-172-G02-D1: stored navigation inputs carry no sender lane.
    ("DEFINE FUNCTION OVERWRITE fn::wp012_model_lane_navigation_without_sender(", Inverse::Added),
    (
        "DEFINE FUNCTION OVERWRITE fn::wp012_model_lane_navigation_source_input(",
        Inverse::Previous(r#"DEFINE FUNCTION OVERWRITE fn::wp012_model_lane_navigation_source_input($row: object) {
    IF $wp012_recovery_discovery_only = true { RETURN NONE; };
    IF $row.record_kind = 'run' {
        LET $body = encoding::json::decode($row.record_json);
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
    IF $row.record_kind IN ['message', 'lane'] { RETURN fn::wp012_model_lane_navigation_message_lane_input($row); };
    IF $row.record_kind = 'recovery_event' {
        LET $body = encoding::json::decode($row.record_json);
        RETURN { source_kind: 'recovery_event', run_id: $row.run_id,
            kind: $row.record_kind, error_code: $body.error_code };
    };
    IF $row.record_kind NOT IN ['context_handoff', 'context_artifact'] { RETURN NONE; };
    LET $contexts = fn::wp012_model_lane_navigation_context_candidates($row);
    LET $body = encoding::json::decode($row.record_json);
    LET $artifact = IF $row.record_kind = 'context_artifact' {
        { source_kind: 'context_artifact', run_id: $body.run_id, artifact_binding_id: $body.artifact_binding_id,
          source_event_id: $row.event_id, source_event_seq: $row.event_seq,
          artifact_ref: $body.artifact_ref, artifact_manifest_ref: $body.artifact_manifest_ref,
          artifact_payload_ref: $body.artifact_payload_ref, artifact_sha256: $body.artifact_sha256,
          content_hash: $body.content_hash, payload_json: encoding::json::encode($body.payload_json) }
    } ELSE { NONE };
    RETURN { source_kind: 'context_sources', run_id: $row.run_id, kind: $row.record_kind, artifact: $artifact,
        inputs: array::map($contexts, |$context| {
            LET $message = fn::wp012_model_lane_navigation_context_message($row, $context);
            RETURN { context_event_id: $context.event_id, context_event_seq: $context.event_seq,
                input: IF $message = NONE { NONE } ELSE { fn::wp012_model_lane_navigation_message_lane_input($message) } };
        }) };
};"#),
    ),
    (
        "DEFINE FUNCTION OVERWRITE fn::wp012_model_lane_navigation_source_input_access(",
        Inverse::Previous(r#"DEFINE FUNCTION OVERWRITE fn::wp012_model_lane_navigation_source_input_access($row: object) {
    IF $row.navigation_source_input != fn::wp012_model_lane_navigation_source_input($row)
        OR !fn::wp012_model_lane_navigation_selector($row, $navigation_selection) { RETURN false; };
    IF $row.record_kind = 'run' { RETURN fn::wp012_model_lane_navigation_identity($row); };
    IF $row.record_kind = 'mt_runtime_status' { RETURN fn::wp012_model_lane_navigation_identity($row); };
    IF $row.record_kind IN ['lane', 'recovery_event'] { RETURN true; };
    IF $row.record_kind IN ['context_handoff', 'context_artifact'] {
        LET $candidates = fn::wp012_model_lane_navigation_context_candidates($row);
        LET $authorized = fn::wp012_model_lane_navigation_context_sources($row);
        RETURN array::len($candidates) > 0 AND array::len(array::filter($candidates, |$context| {
            LET $message = fn::wp012_model_lane_navigation_context_message($row, $context);
            IF $message = NONE OR !fn::wp012_model_lane_navigation_identity($message) { RETURN false; };
            LET $sender = fn::wp012_model_lane_navigation_sender_lane($message);
            RETURN array::len(array::filter($authorized, |$item| { $item.id = $context.id; })) = 1
                AND $sender != NONE AND fn::wp012_model_lane_navigation_identity($sender);
        })) = array::len($candidates);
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
            AND $sender != NONE AND fn::wp012_model_lane_navigation_identity($sender)
            AND fn::wp012_model_lane_navigation_document_read($row, $binding.document_id);
    };
};"#),
    ),
    ("DEFINE FIELD OVERWRITE navigation_source_input.context ON model_lane_authority ", Inverse::Added),
    // Above: the own content of a context handoff, added in MT-172 round 52 (MT-172.json, host_lead_20261222_context_input_decision).
    (
        "DEFINE FIELD OVERWRITE navigation_source_input ON model_lane_authority ",
        Inverse::Previous(r#"DEFINE FIELD OVERWRITE navigation_source_input ON model_lane_authority TYPE option<object>
    VALUE fn::wp012_model_lane_navigation_source_input($this)
    ASSERT $value = fn::wp012_model_lane_navigation_source_input($this)
    PERMISSIONS FOR select WHERE $wp012_recovery_discovery_only != true AND ($wp012_original_purpose = 'navigation_read'
        AND fn::wp012_model_lane_navigation_source_input_access($this));"#),
    ),
    (
        "DEFINE FUNCTION OVERWRITE fn::wp012_model_lane_navigation_dependency_sources(",
        Inverse::Previous(r#"DEFINE FUNCTION OVERWRITE fn::wp012_model_lane_navigation_dependency_sources($scope: object) {
    IF !fn::wp012_model_lane_original_operation($scope) OR $wp012_original_purpose != 'navigation_read'
        OR $navigation_selection = NONE { RETURN []; };
    LET $selected = SELECT * FROM model_lane_authority WHERE record_kind IN ['message', 'context_handoff', 'context_artifact']
        AND owner_account_id = $scope.owner_account_id AND actor_principal_id = $scope.actor_principal_id
        AND authenticated_session_id = $scope.authenticated_session_id AND access_space_id = $scope.access_space_id
        AND workspace_id = $scope.workspace_id AND fn::wp012_model_lane_navigation_selector($this, $navigation_selection)
        ORDER BY event_id ASC;
    RETURN array::flatten(array::map($selected, |$row| {
        IF $row.record_kind = 'message' { RETURN [$row]; };
        LET $contexts = fn::wp012_model_lane_navigation_context_sources($row);
        LET $candidates = fn::wp012_model_lane_navigation_context_candidates($row);
        RETURN array::filter(array::map($candidates, |$context| {
            IF array::len(array::filter($contexts, |$authorized| { $authorized.id = $context.id; })) != 1 { RETURN NONE; };
            LET $message = fn::wp012_model_lane_navigation_context_message($row, $context);
            RETURN IF $message != NONE AND fn::wp012_model_lane_navigation_identity($message) { $message } ELSE { NONE };
        }), |$message| { $message != NONE; });
    }));
};"#),
    ),
    (
        "DEFINE FUNCTION OVERWRITE fn::wp012_model_lane_navigation_document_read(",
        Inverse::Previous(r#"DEFINE FUNCTION OVERWRITE fn::wp012_model_lane_navigation_document_read($scope: object, $document: string) {
    LET $canonical = type::record('knowledge_rich_documents', $document);
    RETURN fn::wp012_model_lane_original_operation($scope) AND $wp012_original_purpose = 'navigation_read'
        AND record::exists($canonical) AND $canonical.workspace_id = $scope.workspace_id
        AND fn::mt120_document_access($document, $scope.workspace_id, 'read', 'fs.read');
};"#),
    ),
    (
        "DEFINE FUNCTION OVERWRITE fn::wp012_model_lane_navigation_memory_runs(",
        Inverse::Previous(r#"DEFINE FUNCTION OVERWRITE fn::wp012_model_lane_navigation_memory_runs($scope: object, $selection: object) {
    LET $wp012_navigation_memory_metadata_only = true;
    IF $wp012_original_purpose != 'navigation_read' OR $selection = NONE OR $selection != $navigation_selection
        OR !fn::wp012_model_lane_original_operation($scope) { RETURN []; };
    LET $runs = SELECT run_id, event_id, event_seq, navigation_source_input AS input FROM model_lane_authority
        WHERE record_kind = 'run' AND owner_account_id = $scope.owner_account_id
        AND actor_principal_id = $scope.actor_principal_id AND authenticated_session_id = $scope.authenticated_session_id
        AND access_space_id = $scope.access_space_id AND workspace_id = $scope.workspace_id
        AND fn::wp012_model_lane_navigation_selector($this, $selection)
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
};"#),
    ),
    (
        "DEFINE FUNCTION OVERWRITE fn::wp012_model_lane_navigation_memory_metadata_access(",
        Inverse::Previous(r#"DEFINE FUNCTION OVERWRITE fn::wp012_model_lane_navigation_memory_metadata_access($row: object) {
    LET $wp012_navigation_memory_metadata_only = true;
    LET $scope = { owner_account_id: record::id($auth.account_id), actor_principal_id: record::id($auth.principal_id),
        authenticated_session_id: record::id($auth.id), access_space_id: record::id($auth.access_space_id),
        workspace_id: $wp012_original_workspace };
    IF $wp012_original_purpose != 'navigation_read' OR $row.workspace_id != type::record('workspaces', $scope.workspace_id)
        OR $row.pack_id != record::id($row.id) OR $row.navigation_memory_pack_id != $row.pack_id { RETURN false; };
    LET $runs = fn::wp012_model_lane_navigation_memory_runs($scope, $navigation_selection);
    RETURN array::len(array::filter($runs, |$run| {
        $run.memory_pack_ref = record::id($row.id) AND $run.memory_pack_hash = $row.navigation_memory_pack_hash;
    })) > 0;
};"#),
    ),
    (
        "DEFINE FUNCTION OVERWRITE fn::wp012_model_lane_navigation_memory_metadata(",
        Inverse::Previous(r#"DEFINE FUNCTION OVERWRITE fn::wp012_model_lane_navigation_memory_metadata($scope: object, $selection: object) {
    LET $wp012_navigation_memory_metadata_only = true;
    LET $runs = fn::wp012_model_lane_navigation_memory_runs($scope, $selection);
    LET $metadata = array::map($runs, |$run| {
        LET $packs = SELECT id, pack_id, workspace_id, navigation_memory_pack_id,
            navigation_memory_pack_hash, navigation_memory_source_membership FROM fems_memory_packs
            WHERE id = type::record('fems_memory_packs', $run.memory_pack_ref)
            AND pack_id = $run.memory_pack_ref AND navigation_memory_pack_id = $run.memory_pack_ref
            AND navigation_memory_pack_hash = $run.memory_pack_hash
            AND workspace_id = type::record('workspaces', $scope.workspace_id) LIMIT 2;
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
};"#),
    ),
    (
        "DEFINE FUNCTION OVERWRITE fn::wp012_model_lane_navigation_memory_block_metadata_access(",
        Inverse::Previous(r#"DEFINE FUNCTION OVERWRITE fn::wp012_model_lane_navigation_memory_block_metadata_access($row: object) {
    LET $wp012_navigation_memory_metadata_only = true;
    LET $scope = { owner_account_id: record::id($auth.account_id), actor_principal_id: record::id($auth.principal_id),
        authenticated_session_id: record::id($auth.id), access_space_id: record::id($auth.access_space_id), workspace_id: $wp012_original_workspace };
    IF $wp012_original_purpose != 'navigation_read' OR $navigation_selection = NONE
        OR !fn::wp012_model_lane_original_operation($scope)
        OR !type::is_string(record::id($row.id)) OR $row.id != type::record('blocks', record::id($row.id))
        OR !type::is_string(record::id($row.document_id)) OR $row.document_id != type::record('documents', record::id($row.document_id)) { RETURN false; };
    LET $documents = SELECT VALUE id FROM documents WHERE id = $row.document_id
        AND workspace_id = type::record('workspaces', $scope.workspace_id) LIMIT 2;
    IF array::len($documents) != 1 OR !fn::mt120_document_access(record::id($row.document_id), $scope.workspace_id, 'read', 'fs.read') { RETURN false; };
    LET $packs = fn::wp012_model_lane_navigation_memory_metadata($scope, $navigation_selection);
    LET $sources = array::flatten(array::map($packs, |$pack| { $pack.source_membership; }));
    RETURN array::len(array::filter($sources, |$source| {
        $source.kind = 'doc_block' AND type::is_string($source.id) AND $source.id = record::id($row.id);
    })) > 0;
};"#),
    ),
    (
        "DEFINE FUNCTION OVERWRITE fn::wp012_model_lane_navigation_memory_document_metadata_access(",
        Inverse::Previous(r#"DEFINE FUNCTION OVERWRITE fn::wp012_model_lane_navigation_memory_document_metadata_access($row: object) {
    LET $wp012_navigation_memory_metadata_only = true;
    LET $scope = { owner_account_id: record::id($auth.account_id), actor_principal_id: record::id($auth.principal_id),
        authenticated_session_id: record::id($auth.id), access_space_id: record::id($auth.access_space_id), workspace_id: $wp012_original_workspace };
    IF $wp012_original_purpose != 'navigation_read' OR $navigation_selection = NONE
        OR !fn::wp012_model_lane_original_operation($scope)
        OR !type::is_string(record::id($row.id)) OR $row.id != type::record('documents', record::id($row.id))
        OR $row.workspace_id != type::record('workspaces', $scope.workspace_id) { RETURN false; };
    RETURN fn::mt120_document_access(record::id($row.id), $scope.workspace_id, 'read', 'fs.read');
};"#),
    ),
    (
        "DEFINE FUNCTION OVERWRITE fn::wp012_model_lane_navigation_memory_document_links(",
        Inverse::Previous(r#"DEFINE FUNCTION OVERWRITE fn::wp012_model_lane_navigation_memory_document_links($scope: object, $selection: object) {
    LET $wp012_navigation_memory_metadata_only = true;
    IF $selection = NONE OR $selection != $navigation_selection OR $wp012_original_purpose != 'navigation_read'
        OR !fn::wp012_model_lane_original_operation($scope) { RETURN []; };
    LET $packs = fn::wp012_model_lane_navigation_memory_metadata($scope, $selection);
    LET $sources = array::flatten(array::map($packs, |$pack| { $pack.source_membership; }));
    LET $doc_sources = array::filter($sources, |$source| { $source.kind = 'doc_block' AND type::is_string($source.id) AND string::trim($source.id) != ''; });
    LET $resolved = array::filter(array::map($doc_sources, |$source| {
        LET $blocks = SELECT id, document_id, created_at, updated_at FROM blocks
            WHERE id = type::record('blocks', $source.id) AND type::is_string(record::id(id))
            AND record::id(id) = $source.id AND type::is_string(record::id(document_id))
            AND document_id = type::record('documents', record::id(document_id)) LIMIT 2;
        IF array::len($blocks) != 1 OR $blocks[0].created_at = NONE OR $blocks[0].updated_at = NONE { RETURN NONE; };
        LET $documents = SELECT id, workspace_id FROM documents WHERE id = $blocks[0].document_id
            AND type::is_string(record::id(id)) AND id = type::record('documents', record::id(id))
            AND workspace_id = type::record('workspaces', $scope.workspace_id) LIMIT 2;
        IF array::len($documents) != 1 OR !fn::mt120_document_access(record::id($documents[0].id), $scope.workspace_id, 'read', 'fs.read') { RETURN NONE; };
        RETURN { source_id: $source.id, block_key: record::id($blocks[0].id), document_key: record::id($documents[0].id),
            created_at: $blocks[0].created_at, updated_at: $blocks[0].updated_at };
    }), |$link| { $link != NONE AND $link != NULL; });
    LET $canonical_links = array::distinct($resolved);
    RETURN SELECT source_id, block_key, document_key, created_at, updated_at FROM $canonical_links
        ORDER BY source_id ASC, block_key ASC, document_key ASC, created_at ASC, updated_at ASC;
};"#),
    ),
    (
        "DEFINE FUNCTION OVERWRITE fn::wp012_model_lane_navigation_memory_artifact_metadata_access(",
        Inverse::Previous(r#"DEFINE FUNCTION OVERWRITE fn::wp012_model_lane_navigation_memory_artifact_metadata_access($row: object) {
    LET $wp012_navigation_memory_metadata_only = true;
    LET $scope = { owner_account_id: record::id($auth.account_id), actor_principal_id: record::id($auth.principal_id),
        authenticated_session_id: record::id($auth.id), access_space_id: record::id($auth.access_space_id), workspace_id: $wp012_original_workspace };
    IF $wp012_original_purpose != 'navigation_read' OR $navigation_selection = NONE
        OR !fn::wp012_model_lane_original_operation($scope) OR $row.workspace_external_id != $scope.workspace_id
        OR !fn::wp012_artifact_publication_association($row) { RETURN false; };
    LET $packs = fn::wp012_model_lane_navigation_memory_metadata($scope, $navigation_selection);
    LET $sources = array::flatten(array::map($packs, |$pack| { $pack.source_membership; }));
    RETURN array::len(array::filter($sources, |$source| {
        $source.kind = 'artifact' AND type::is_string($source.id) AND type::is_string($source.hash)
            AND $source.id = $row.artifact_id;
    })) > 0;
};"#),
    ),
    (
        "DEFINE FUNCTION OVERWRITE fn::wp012_model_lane_navigation_memory_artifact_metadata(",
        Inverse::Previous(r#"DEFINE FUNCTION OVERWRITE fn::wp012_model_lane_navigation_memory_artifact_metadata($scope: object, $selection: object) {
    LET $wp012_navigation_memory_metadata_only = true;
    IF $selection = NONE OR $selection != $navigation_selection OR $wp012_original_purpose != 'navigation_read'
        OR !fn::wp012_model_lane_original_operation($scope) { RETURN []; };
    LET $packs = fn::wp012_model_lane_navigation_memory_metadata($scope, $selection);
    LET $sources = array::flatten(array::map($packs, |$pack| { $pack.source_membership; }));
    LET $artifacts = array::filter($sources, |$source| { $source.kind = 'artifact' AND type::is_string($source.id) AND type::is_string($source.hash); });
    LET $rows = array::filter(array::map($artifacts, |$source| {
        LET $publications = SELECT artifact_id, artifact_resource_id, workspace_external_id, workspace_resource_id,
            manifest_sha256, producer_operation_id, registration_version FROM artifact_publication
            WHERE id = type::record('artifact_publication', $source.id) AND artifact_id = $source.id
            AND workspace_external_id = $scope.workspace_id AND registration_version = 1 LIMIT 2;
        IF array::len($publications) != 1 { RETURN NONE; };
        RETURN $publications[0];
    }), |$row| { $row != NONE AND $row != NULL; });
    LET $canonical = array::distinct($rows);
    RETURN SELECT artifact_id, artifact_resource_id, workspace_external_id, workspace_resource_id,
        manifest_sha256, producer_operation_id, registration_version FROM $canonical ORDER BY artifact_id ASC;
};"#),
    ),
    (
        "DEFINE FUNCTION OVERWRITE fn::wp012_model_lane_navigation_memory_artifact_publications(",
        Inverse::Previous(r#"DEFINE FUNCTION OVERWRITE fn::wp012_model_lane_navigation_memory_artifact_publications($scope: object, $selection: object) {
    LET $wp012_navigation_memory_metadata_only = true;
    LET $metadata = fn::wp012_model_lane_navigation_memory_artifact_metadata($scope, $selection);
    LET $rows = array::filter(array::map($metadata, |$row| {
        LET $publications = SELECT artifact_id, artifact_resource_id, workspace_external_id, workspace_resource_id,
            manifest_json, manifest_sha256, producer_operation_id, registration_version FROM artifact_publication
            WHERE id = type::record('artifact_publication', $row.artifact_id)
            AND artifact_resource_id = $row.artifact_resource_id AND workspace_resource_id = $row.workspace_resource_id
            AND workspace_external_id = $scope.workspace_id AND manifest_sha256 = $row.manifest_sha256
            AND producer_operation_id = $row.producer_operation_id AND registration_version = 1
            AND fn::wp012_artifact_publication_full_read($this) LIMIT 2;
        IF array::len($publications) = 0 { RETURN NONE; };
        IF array::len($publications) != 1 { THROW 'ModelLane navigation Artifact publication is ambiguous'; };
        LET $publication = $publications[0];
        LET $manifest = encoding::json::decode($publication.manifest_json);
        IF crypto::sha256($publication.manifest_json) != $publication.manifest_sha256 OR $manifest.artifact_id != $publication.artifact_id {
            THROW 'ModelLane navigation Artifact manifest differs from immutable registration';
        };
        LET $packs = fn::wp012_model_lane_navigation_memory_metadata($scope, $selection);
        LET $sources = array::flatten(array::map($packs, |$pack| { $pack.source_membership; }));
        IF array::len(array::filter($sources, |$source| {
            $source.kind = 'artifact' AND $source.id = $publication.artifact_id
                AND type::is_string($source.hash) AND $source.hash = $manifest.content_hash;
        })) = 0 { RETURN NONE; };
        RETURN $publication;
    }), |$row| { $row != NONE AND $row != NULL; });
    RETURN SELECT artifact_id, artifact_resource_id, workspace_external_id, workspace_resource_id,
        manifest_json, manifest_sha256, producer_operation_id, registration_version FROM $rows ORDER BY artifact_id ASC;
};"#),
    ),
    (
        "DEFINE FUNCTION OVERWRITE fn::wp012_model_lane_navigation_memory_raw_access(",
        Inverse::Previous(r#"DEFINE FUNCTION OVERWRITE fn::wp012_model_lane_navigation_memory_raw_access($row: object, $scope: object, $selection: object) {
    IF $selection != $navigation_selection OR !fn::wp012_model_lane_navigation_memory_metadata_access($row)
        OR $row.workspace_id != type::record('workspaces', $scope.workspace_id)
        OR !fn::wp012_model_lane_original_operation($scope)
        OR !fn::mt109_has_grant('memory_pack', $scope.workspace_id, 'read', 'memory.read')
        OR !type::is_array($row.navigation_memory_source_membership) { RETURN false; };
    LET $links = fn::wp012_model_lane_navigation_memory_document_links($scope, $selection);
    LET $artifacts = fn::wp012_model_lane_navigation_memory_artifact_publications($scope, $selection);
    RETURN array::all(array::map($row.navigation_memory_source_membership, |$source| {
        IF $source.kind = 'doc_block' AND type::is_string($source.id) {
            RETURN array::len(array::filter($links, |$link| {
                $link.source_id = $source.id AND $link.block_key = $source.id
                    AND fn::mt120_document_access($link.document_key, $scope.workspace_id, 'read', 'fs.read');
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
};"#),
    ),
    (
        "DEFINE FUNCTION OVERWRITE fn::wp012_model_lane_navigation_memory_packs(",
        Inverse::Previous(r#"DEFINE FUNCTION OVERWRITE fn::wp012_model_lane_navigation_memory_packs($scope: object, $selection: object) {
    LET $metadata = fn::wp012_model_lane_navigation_memory_metadata($scope, $selection);
    RETURN array::map($metadata, |$source| {
        LET $raw = SELECT VALUE pack FROM fems_memory_packs WHERE id = $source.pack_record;
        RETURN { run_id: $source.run_id, source_event_id: $source.source_event_id, source_event_seq: $source.source_event_seq,
            memory_pack_ref: $source.memory_pack_ref, memory_pack_hash: $source.memory_pack_hash,
            record_pack_id: $source.record_pack_id, record_workspace_id: $source.record_workspace_id,
            source_membership: $source.source_membership, pack: IF array::len($raw) = 1 { $raw[0] } ELSE { NONE } };
    });
};"#),
    ),
    (
        "DEFINE FUNCTION OVERWRITE fn::wp012_model_lane_navigation_consulted_grant(",
        Inverse::Previous(r#"DEFINE FUNCTION OVERWRITE fn::wp012_model_lane_navigation_consulted_grant($grant: object) {
    LET $wp012_navigation_memory_metadata_only = true;
    IF $navigation_selection = NONE OR $wp012_original_purpose != 'navigation_read'
        OR $wp012_original_subject_kind != 'workspace' OR $wp012_original_action != 'read'
        OR $wp012_original_capability != 'model_lane.navigation.read' { RETURN false; };
    LET $scope = { owner_account_id: record::id($auth.account_id), actor_principal_id: record::id($auth.principal_id),
        authenticated_session_id: record::id($auth.id), access_space_id: record::id($auth.access_space_id),
        workspace_id: $wp012_original_workspace };
    IF !fn::wp012_model_lane_original_operation($scope) { RETURN false; };
    IF record::id($grant.id) = $wp012_original_grant {
        RETURN fn::wp012_model_lane_original_grant(type::record('protected_resources', $wp012_original_resource),
            $grant.id, 'model_lane.navigation.read', 'read');
    };
    LET $memory = fn::wp012_model_lane_navigation_memory_metadata($scope, $navigation_selection);
    LET $resource = $grant.resource_id;
    IF array::len($memory) > 0 AND $resource.resource_kind = 'memory_pack'
        AND $resource.external_resource_id = $scope.workspace_id AND $resource.lifecycle_state = 'active'
        AND $resource.owner_account_id = $auth.account_id AND $resource.access_space_id = $auth.access_space_id
        AND $resource.created_by_principal_id.status = 'enabled'
        AND fn::wp012_model_lane_original_grant($resource, $grant.id, 'memory.read', 'read') { RETURN true; };
    LET $artifact_publications = fn::wp012_model_lane_navigation_memory_artifact_metadata($scope, $navigation_selection);
    IF array::len(array::filter($artifact_publications, |$publication| {
        RETURN $resource = type::record('protected_resources', $publication.artifact_resource_id)
            AND $resource.resource_kind = 'artifact' AND $resource.external_resource_id = $publication.artifact_id
            AND $resource.parent_resource_id = type::record('protected_resources', $publication.workspace_resource_id)
            AND $resource.owner_account_id = $auth.account_id AND $resource.access_space_id = $auth.access_space_id
            AND $resource.lifecycle_state = 'active' AND $resource.created_by_principal_id.status = 'enabled'
            AND $grant.policy_version >= $resource.parent_resource_id.policy_version
            AND fn::wp012_model_lane_original_grant($resource, $grant.id, 'artifact.read', 'read');
    })) > 0 { RETURN true; };
    LET $memory_links = fn::wp012_model_lane_navigation_memory_document_links($scope, $navigation_selection);
    IF array::len(array::filter($memory_links, |$link| {
        LET $document = fn::wp012_model_lane_resource_domain($resource, $scope.workspace_id, 'rich_document', $link.document_key);
        LET $workspace = fn::wp012_model_lane_resource_domain($resource, $scope.workspace_id, 'workspace', $scope.workspace_id);
        RETURN ($document != NONE OR $workspace != NONE)
            AND fn::wp012_model_lane_original_grant($resource, $grant.id, 'fs.read', 'read');
    })) > 0 { RETURN true; };
    LET $sources = fn::wp012_model_lane_navigation_dependency_sources($scope);
    RETURN array::len(array::filter($sources, |$source| {
        IF $source.record_json = NONE { RETURN false; };
        LET $binding = encoding::json::decode($source.record_json).crdt_authority_binding;
        IF $binding = NONE OR $binding.workspace_id != $scope.workspace_id
            OR !fn::wp012_model_lane_navigation_document_read($scope, $binding.document_id) { RETURN false; };
        LET $resource = $grant.resource_id;
        LET $document = fn::wp012_model_lane_resource_domain($resource, $scope.workspace_id, 'rich_document', $binding.document_id);
        RETURN (($document != NONE AND $resource.resource_kind = 'rich_document')
                OR ($resource.resource_kind = 'workspace'
                    AND $resource = type::record('protected_resources', $wp012_original_resource)
                    AND $resource.external_resource_id = $scope.workspace_id))
            AND fn::wp012_model_lane_original_grant($resource, $grant.id, 'fs.read', 'read');
    })) > 0;
};"#),
    ),
    (
        "DEFINE FUNCTION OVERWRITE fn::wp012_model_lane_navigation_crdt_dependency(",
        Inverse::Previous(r#"DEFINE FUNCTION OVERWRITE fn::wp012_model_lane_navigation_crdt_dependency($row: object, $kind: string) {
    IF !fn::wp012_model_lane_original_operation($row) OR $wp012_original_purpose != 'navigation_read' { RETURN false; };
    LET $sources = fn::wp012_model_lane_navigation_dependency_sources($row);
    RETURN array::len(array::filter($sources, |$source| {
        IF $source.record_json = NONE { RETURN false; };
        LET $binding = encoding::json::decode($source.record_json).crdt_authority_binding;
        IF $binding = NONE OR $binding = NULL OR $binding.workspace_id != $row.workspace_id
            OR !fn::wp012_model_lane_navigation_document_read($row, $binding.document_id) { RETURN false; };
        IF $kind = 'lease' {
            RETURN $row.lease_id = $binding.lease_id AND fn::wp012_model_lane_crdt_lease_identity($row)
                AND (($row.scope_kind = 'workspace' AND $row.scope_id = $row.workspace_id)
                    OR ($row.scope_kind = 'document' AND $row.document_id = $binding.document_id
                        AND $row.crdt_document_id = $binding.crdt_document_id AND $row.scope_id = $binding.crdt_document_id));
        };
        IF $row.document_id != $binding.document_id OR $row.crdt_document_id != $binding.crdt_document_id { RETURN false; };
        IF $kind = 'update' {
            RETURN $row.update_seq <= $binding.update_seq AND fn::wp012_model_lane_crdt_document_identity($row, false);
        };
        IF $kind = 'snapshot' {
            RETURN $row.covered_update_seq <= $binding.update_seq AND fn::wp012_model_lane_crdt_document_identity($row, true);
        };
        RETURN $kind = 'proposal' AND $binding.crdt_proposal_ref = string::concat('crdt-proposal://', $row.proposal_id)
            AND fn::wp012_model_lane_proposal_identity($row);
    })) > 0;
};"#),
    ),
    (
        "DEFINE FUNCTION OVERWRITE fn::wp012_model_lane_navigation_crdt_receipt(",
        Inverse::Previous(r#"DEFINE FUNCTION OVERWRITE fn::wp012_model_lane_navigation_crdt_receipt($row: object) {
    IF !fn::wp012_model_lane_original_operation($row) OR $wp012_original_purpose != 'navigation_read'
        OR $row.event_version != 'kernel_event_v1' OR $row.event_id != record::id($row.id)
        OR $row.authority_session_id != $auth.id OR $row.wsids != [$row.workspace_id]
        OR crypto::sha256(encoding::json::encode($row.payload)) != $row.payload_hash { RETURN false; };
    IF $row.aggregate_type = 'knowledge_crdt_document' {
        IF $row.source_component != 'model_lane_crdt'
            OR $row.event_type NOT IN ['KNOWLEDGE_CRDT_UPDATE_RECORDED', 'KNOWLEDGE_CRDT_SNAPSHOT_RECORDED'] { RETURN false; };
        LET $snapshot = $row.event_type = 'KNOWLEDGE_CRDT_SNAPSHOT_RECORDED';
        LET $kind = IF $snapshot { 'crdt_snapshot' } ELSE { 'crdt_update' };
        LET $identity = IF $snapshot { $row.payload.snapshot_id } ELSE { $row.payload.update_id };
        LET $key = crypto::sha256(string::join(['handshake.model-lane.authority.v1', $kind, $identity,
            $row.owner_account_id, $row.actor_principal_id, $row.authenticated_session_id,
            $row.access_space_id, $row.workspace_id], '\u0000'));
        LET $source = (SELECT * FROM ONLY type::record(IF $snapshot { 'kernel_crdt_snapshots' } ELSE { 'kernel_crdt_updates' }, $key));
        RETURN $source.event_ledger_event_id = $row.id
            AND fn::wp012_model_lane_navigation_crdt_dependency($source, IF $snapshot { 'snapshot' } ELSE { 'update' });
    };
    IF $row.aggregate_type = 'knowledge_crdt_lease' {
        LET $leases = SELECT * FROM knowledge_crdt_agent_lane_leases
            WHERE owner_account_id = $row.owner_account_id AND actor_principal_id = $row.actor_principal_id
            AND authenticated_session_id = $row.authenticated_session_id AND access_space_id = $row.access_space_id
            AND workspace_id = $row.workspace_id AND (recorded_event_id = $row.id OR last_transition_event_id = $row.id);
        RETURN array::len($leases) = 1 AND fn::wp012_model_lane_navigation_crdt_dependency($leases[0], 'lease');
    };
    IF $row.aggregate_type NOT IN ['knowledge_crdt_ai_edit_proposal', 'knowledge_ai_edit_promotion'] { RETURN false; };
    LET $proposals = SELECT * FROM knowledge_crdt_ai_edit_proposals WHERE proposal_id = $row.aggregate_id
        AND owner_account_id = $row.owner_account_id AND actor_principal_id = $row.actor_principal_id
        AND authenticated_session_id = $row.authenticated_session_id AND access_space_id = $row.access_space_id
        AND workspace_id = $row.workspace_id;
    IF array::len($proposals) != 1 OR !fn::wp012_model_lane_navigation_crdt_dependency($proposals[0], 'proposal') { RETURN false; };
    LET $proposal = $proposals[0];
    IF $row.id NOT IN [$proposal.recorded_event_id, $proposal.decided_event_id, $proposal.applied_event_id,
        $proposal.promotion_requested_event_id, $proposal.promotion_accepted_event_id] { RETURN false; };
    IF $row.id != $proposal.applied_event_id { RETURN true; };
    LET $updates = SELECT * FROM kernel_crdt_updates WHERE update_id = $proposal.applied_update_id
        AND owner_account_id = $row.owner_account_id AND actor_principal_id = $row.actor_principal_id
        AND authenticated_session_id = $row.authenticated_session_id AND access_space_id = $row.access_space_id
        AND workspace_id = $row.workspace_id;
    RETURN array::len($updates) = 1 AND fn::wp012_model_lane_crdt_document_identity($updates[0], false)
        AND fn::wp012_model_lane_application_evidence($proposal, $updates[0], $row);
};"#),
    ),
    (
        "DEFINE FUNCTION OVERWRITE fn::wp012_model_lane_navigation_receipt_input_access(",
        Inverse::Previous(r#"DEFINE FUNCTION OVERWRITE fn::wp012_model_lane_navigation_receipt_input_access($row: object) {
    RETURN $row.navigation_semantic_input != NONE
        AND $row.navigation_semantic_input = fn::wp012_navigation_receipt_semantics($row)
        AND fn::wp012_model_lane_navigation_crdt_receipt($row);
};"#),
    ),
    (
        "DEFINE FIELD OVERWRITE grant_version ON TABLE resource_grants ",
        Inverse::Previous(r#"DEFINE FIELD OVERWRITE grant_version ON TABLE resource_grants TYPE int ASSERT $value >= 1
    PERMISSIONS FOR select WHERE $wp012_original_purpose != 'navigation_read'
        OR ($wp012_navigation_memory_metadata_only != true
            AND fn::wp012_model_lane_navigation_consulted_grant($this));"#),
    ),
    (
        "DEFINE FUNCTION OVERWRITE fn::wp012_model_lane_role_target_capture(",
        Inverse::Previous(r#"DEFINE FUNCTION OVERWRITE fn::wp012_model_lane_role_target_capture($row: object) {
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
};"#),
    ),
    (
        "DEFINE FUNCTION OVERWRITE fn::wp012_model_lane_role_consume(",
        Inverse::Previous(r#"DEFINE FUNCTION OVERWRITE fn::wp012_model_lane_role_consume($row: object) {
    LET $selection = $wp012_role_evidence_consume;
    IF $selection = NONE OR !type::is_string($selection.consumer_operation_id)
        OR !fn::mt109_live_session() { RETURN false; };
    LET $bindings = SELECT * FROM model_lane_authority
        WHERE record_kind = 'role_evidence_consumption' AND event_id = $selection.binding_event_id LIMIT 2;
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
};"#),
    ),
    (
        "DEFINE FUNCTION OVERWRITE fn::wp012_model_lane_role_create(",
        Inverse::Previous(r#"DEFINE FUNCTION OVERWRITE fn::wp012_model_lane_role_create($row: object) {
    LET $creation = $wp012_role_evidence_create;
    IF $creation = NONE OR $row.record_kind NOT IN ['role_evidence', 'validator_designation', 'role_evidence_consumption']
        OR $creation.record_kind != $row.record_kind OR $creation.record_id != <string>record::id($row.id)
        OR $creation.event_id != $row.event_id OR $creation.record_sha256 != crypto::sha256($row.record_json)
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
};"#),
    ),
    (
        "DEFINE FUNCTION OVERWRITE fn::wp012_model_lane_role_ledger_create(",
        Inverse::Previous(r#"DEFINE FUNCTION OVERWRITE fn::wp012_model_lane_role_ledger_create($row: object) {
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
        OR $creation.record_id != crypto::sha256(string::join([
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
};"#),
    ),
    (
        "DEFINE FUNCTION OVERWRITE fn::wp012_model_lane_source_access(",
        Inverse::Previous(r#"DEFINE FUNCTION OVERWRITE fn::wp012_model_lane_source_access($row: object, $write: bool) {
    IF $wp012_original_purpose IN ['final_promotion_read', 'final_promotion_record'] { RETURN fn::wp012_promotion_source_access($row, $write); };
    IF $wp012_original_purpose = 'run_attachment' { RETURN fn::wp012_run_attachment_authority($row, $write); };
    IF $row.record_kind = 'role_evidence' AND ($wp012_routing_prior != NONE OR $wp012_routing_ack != NONE) {
        RETURN !$write AND fn::wp012_routing_role_source_access($row);
    };
    IF $wp012_original_purpose IN ['routing_create', 'routing_transition', 'routing_diagnostics_read']
        OR ($wp012_original_purpose = 'source_read' AND $wp012_routing_original.action = 'read'
            AND $wp012_routing_original.execution_id != '' AND fn::wp012_routing_original($row)) {
        RETURN fn::wp012_routing_source_access($row, $write);
    };
    IF $wp012_original_purpose = 'profile_session_write' {
        RETURN !$write AND $row.record_kind IN ['run', 'lane', 'launch_admission']
            AND $wp012_original_subject_kind = 'workspace' AND $wp012_original_action IN ['create', 'update']
            AND $wp012_original_capability = 'fs.write' AND fn::wp012_model_lane_original_operation($row);
    };
    IF $wp012_original_purpose IN ['profile_admission_create', 'profile_admission_transition', 'profile_admission_finalization'] {
        IF !fn::wp012_model_lane_original_operation($row) OR $wp012_original_action != 'create'
            OR $wp012_original_subject_kind != 'workspace' OR $wp012_original_capability != 'fs.write' { RETURN false; };
        IF $wp012_original_purpose = 'profile_admission_create' {
            RETURN $row.record_kind IN ['run', 'launch_admission', 'selection_audit']
                AND (!$write OR fn::wp012_profile_admission_origin_piece($row));
        };
        IF !$write { RETURN $row.record_kind IN ['run', 'launch_admission', 'selection_audit', 'launch_admission_transition', 'lane']; };
        RETURN $row.record_kind = 'launch_admission_transition'
            AND record::tb($row.id) = 'kernel_event_ledger' AND fn::wp012_profile_admission_transition_record($row, true);
    };
    IF $wp012_original_purpose = 'navigation_read' {
        IF $write OR $navigation_selection = NONE OR !fn::wp012_model_lane_original_operation($row) { RETURN false; };
        LET $sources = SELECT * FROM model_lane_authority
            WHERE event_id = $row.event_id AND record_kind = $row.record_kind AND aggregate_id = $row.aggregate_id
            AND run_id = $row.run_id AND owner_account_id = $row.owner_account_id
            AND actor_principal_id = $row.actor_principal_id AND authenticated_session_id = $row.authenticated_session_id
            AND access_space_id = $row.access_space_id AND workspace_id = $row.workspace_id;
        RETURN array::len($sources) = 1
            AND encoding::json::decode($sources[0].record_json) = encoding::json::decode($row.record_json)
            AND fn::wp012_model_lane_navigation_selector($sources[0], $navigation_selection);
    };
    IF $wp012_original_purpose = 'recovery_execute' {
        IF !fn::wp012_model_lane_original_operation($row)
            OR $wp012_original_subject_kind != 'workspace' OR $wp012_original_action != 'update'
            OR $wp012_original_capability != 'model_lane.recovery.execute'
            OR !fn::wp012_context_coordination_fence($row, 'run', $row.run_id) { RETURN false; };
        LET $record = encoding::json::decode($row.record_json);
        LET $body = IF $row.record_kind = 'message' { $record.inner } ELSE { $record };
        IF type::is_string($body.document_id)
            AND !fn::mt120_document_access($body.document_id, $row.workspace_id, 'read', 'fs.read') { RETURN false; };
        LET $binding = $record.crdt_authority_binding;
        IF $binding != NONE AND $binding != NULL
            AND ($binding.workspace_id != $row.workspace_id
                OR !fn::mt120_document_access($binding.document_id, $row.workspace_id, 'read', 'fs.read')) { RETURN false; };
        IF !$write AND $row.record_kind = 'recovery_checkpoint'
            AND !fn::wp012_profile_checkpoint_runtime($row) { RETURN false; };
        IF $write {
            RETURN $row.record_kind = 'recovery_event'
                AND ($body.lane_id = NONE OR fn::wp012_context_coordination_fence($row, 'lane', $body.lane_id));
        };
        RETURN $row.record_kind IN ['run', 'lane', 'message', 'context_artifact',
            'recovery_checkpoint', 'recovery_event', 'lease', 'mt_runtime_status', 'launch_admission_transition'];
    };
    IF $wp012_original_purpose IN ['diagnostic_record', 'recovery_checkpoint_record'] {
        IF $write AND $row.record_kind = 'recovery_checkpoint'
            AND !fn::wp012_profile_checkpoint_runtime($row) { RETURN false; };
        RETURN fn::wp012_model_lane_original_operation($row)
            AND $wp012_original_subject_kind = 'workspace' AND $wp012_original_action = 'create'
            AND (fn::wp012_model_lane_recording_kind($row.record_kind)
                OR (!$write AND ($row.record_kind = 'run'
                    OR ($wp012_original_purpose = 'recovery_checkpoint_record' AND $row.record_kind IN ['lane', 'launch_admission_transition']))));
    };
    IF !fn::wp012_model_lane_original_operation($row)
        OR !fn::wp012_model_lane_source_kind($row.record_kind) { RETURN false; };
    IF $write AND $row.record_kind = 'message' AND !fn::wp012_model_lane_crdt_admission($row) { RETURN false; };
    IF $write AND $row.record_kind IN ['context_artifact', 'context_handoff'] {
        IF !fn::wp012_context_coordination_fence($row, 'run', $row.run_id) { RETURN false; };
        IF $row.record_kind = 'context_handoff' {
            LET $record = encoding::json::decode($row.record_json);
            IF !type::is_string($record.source_lane_id) OR !type::is_string($record.downstream_lane_id)
                OR !fn::wp012_context_coordination_fence($row, 'lane', $record.source_lane_id)
                OR !fn::wp012_context_coordination_fence($row, 'lane', $record.downstream_lane_id) { RETURN false; };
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
};"#),
    ),
    (
        "DEFINE FUNCTION OVERWRITE fn::wp012_model_lane_source_identity(",
        Inverse::Previous(r#"DEFINE FUNCTION OVERWRITE fn::wp012_model_lane_source_identity($row: object) {
    IF $row.record_kind = 'run' AND $row.event_ledger_event_id.event_type = 'MODEL_LANE_AUTHORITY_REPLACED' {
        RETURN fn::wp012_run_attachment_identity($row);
    };
    IF $row.record_kind = 'role_evidence' AND ($wp012_routing_prior != NONE OR $wp012_routing_ack != NONE) {
        RETURN fn::wp012_model_lane_role_record_identity($row, { owner_account_id: $row.owner_account_id, actor_principal_id: $row.actor_principal_id, authenticated_session_id: $row.authenticated_session_id, access_space_id: $row.access_space_id, workspace_id: $row.workspace_id });
    };
    IF $wp012_original_purpose IN ['routing_create', 'routing_transition', 'routing_diagnostics_read']
        OR ($wp012_original_purpose = 'source_read' AND $wp012_routing_original.action = 'read'
            AND $wp012_routing_original.execution_id != '' AND fn::wp012_routing_original($row)) {
        RETURN fn::wp012_routing_source_identity($row);
    };
    IF $wp012_original_purpose = 'recovery_execute' {
        IF $row.record_kind = 'recovery_checkpoint' {
            IF $row.run_id != $run_id OR !fn::wp012_model_lane_source_access($row, false) { RETURN false; };
            LET $key = crypto::sha256(string::join(['handshake.model-lane.authority.v1', 'recovery_checkpoint',
                $row.aggregate_id, $row.owner_account_id, $row.actor_principal_id,
                $row.authenticated_session_id, $row.access_space_id, $row.workspace_id], '\u0000'));
            RETURN record::tb($row.id) = 'model_lane_authority' AND record::id($row.id) = $key
                AND type::is_string($row.aggregate_id) AND string::trim($row.aggregate_id) != ''
                AND type::is_string($row.idempotency_key) AND string::trim($row.idempotency_key) != ''
                AND type::is_string($row.event_id) AND string::trim($row.event_id) != '';
        };
        RETURN fn::wp012_model_lane_canonical_record_identity($row);
    };
    IF $wp012_original_purpose IN ['diagnostic_record', 'recovery_checkpoint_record'] {
        RETURN (fn::wp012_model_lane_recording_kind($row.record_kind) OR $row.record_kind IN ['run', 'lane', 'launch_admission_transition'])
            AND fn::wp012_model_lane_canonical_record_identity($row);
    };
    IF !fn::wp012_model_lane_source_kind($row.record_kind)
        OR !type::is_string($row.aggregate_id) OR string::trim($row.aggregate_id) = ''
        OR !type::is_string($row.run_id) OR string::trim($row.run_id) = ''
        OR !type::is_string($row.idempotency_key) OR string::trim($row.idempotency_key) = '' { RETURN false; };
    LET $key = crypto::sha256(string::join([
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
};"#),
    ),
    (
        "DEFINE FUNCTION OVERWRITE fn::wp012_validator_association_snapshot(",
        Inverse::Fragments(&[(
            "$authority_session.expires_at,\n        administration_lifetime: $grant.resource_id.account_administration_lifetime\n",
            "$authority_session.expires_at\n",
        )]),
    ),
    (
        "DEFINE FUNCTION OVERWRITE fn::wp012_validator_association_authority(",
        Inverse::Previous(r#"DEFINE FUNCTION OVERWRITE fn::wp012_validator_association_authority($write: bool) {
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
    LET $key = crypto::sha256(string::join(['handshake.model-lane.authority.v1', 'producer_association',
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
};"#),
    ),
    (
        "DEFINE FUNCTION OVERWRITE fn::wp012_validator_association_ledger(",
        Inverse::Previous(r#"DEFINE FUNCTION OVERWRITE fn::wp012_validator_association_ledger($row: object, $write: bool) {
    IF !fn::wp012_validator_association_authority($write) { RETURN false; };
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
};"#),
    ),
    (
        "DEFINE FUNCTION OVERWRITE fn::wp012_validator_association_record(",
        Inverse::Previous(r#"DEFINE FUNCTION OVERWRITE fn::wp012_validator_association_record($row: object, $write: bool) {
    IF !fn::wp012_validator_association_authority($write) { RETURN false; };
    LET $binding = $wp012_validator_association;
    LET $scope = $binding.original_scope;
    LET $record = encoding::json::decode($binding.record_json);
    LET $ledger = $row.event_ledger_event_id;
    RETURN $row.record_kind = 'producer_association' AND record::id($row.id) = $binding.record_id
        AND $row.aggregate_id = $binding.operation_id AND $row.idempotency_key = $record.association.idempotency_key
        AND $row.run_id = $record.run_id AND $row.record_json = $binding.record_json
        AND $row.owner_account_id = $scope.owner_account_id AND $row.actor_principal_id = $scope.actor_principal_id
        AND $row.authenticated_session_id = $scope.authenticated_session_id
        AND $row.access_space_id = $scope.access_space_id AND $row.workspace_id = $scope.workspace_id
        AND $row.event_id = $binding.event_id AND $ledger = type::record('kernel_event_ledger', $binding.event_id)
        AND fn::wp012_validator_association_ledger($ledger, false)
        AND $row.event_seq = $ledger.event_sequence AND $row.transaction_seq = $row.event_seq
        AND $row.event_stream_version = 1;
};"#),
    ),
    (
        "DEFINE FUNCTION OVERWRITE fn::wp012_model_lane_crdt_dependency_access(",
        Inverse::Previous(r#"DEFINE FUNCTION OVERWRITE fn::wp012_model_lane_crdt_dependency_access($row: object) {
    IF $wp012_original_purpose = 'final_promotion_read' {
        IF !fn::wp012_promotion_frame($row.workspace_id, false)
            OR !fn::mt120_document_access($row.document_id, $row.workspace_id, 'read', 'fs.read') { RETURN false; };
        LET $input = encoding::json::decode($wp012_promotion_original.input_json);
        LET $sources = SELECT * FROM model_lane_authority WHERE record_kind = 'message' AND run_id = $input.run_id
            AND aggregate_id IN $input.input_refs AND owner_account_id = $row.owner_account_id
            AND actor_principal_id = $row.actor_principal_id AND authenticated_session_id = $row.authenticated_session_id
            AND access_space_id = $row.access_space_id AND workspace_id = $row.workspace_id LIMIT 4097;
        IF array::len($sources) > 4096 { RETURN false; };
        RETURN array::len(array::filter($sources, |$source| {
            LET $binding = encoding::json::decode($source.record_json).crdt_authority_binding;
            RETURN $binding != NONE AND $binding != NULL AND $binding.document_id = $row.document_id
                AND $binding.crdt_document_id = $row.crdt_document_id
                AND fn::wp012_promotion_source_access($source, false) AND fn::wp012_promotion_identity($source);
        })) > 0;
    };
    IF $wp012_original_purpose IN ['routing_create', 'routing_transition', 'routing_diagnostics_read'] {
        LET $origin = $wp012_routing_original;
        IF $origin.run_id = '' OR !fn::wp012_routing_original(object::extend($row, {
                run_id: $origin.run_id, execution_id: $origin.execution_id }))
            OR !fn::mt120_document_access($row.document_id, $row.workspace_id, 'read', 'fs.read') { RETURN false; };
        LET $sources = SELECT * FROM model_lane_authority WHERE record_kind = 'message' AND run_id = $origin.run_id
            AND owner_account_id = $row.owner_account_id AND actor_principal_id = $row.actor_principal_id
            AND authenticated_session_id = $row.authenticated_session_id AND access_space_id = $row.access_space_id
            AND workspace_id = $row.workspace_id LIMIT 4097;
        IF array::len($sources) > 4096 { RETURN false; };
        RETURN array::len(array::filter($sources, |$source| {
            LET $binding = encoding::json::decode($source.record_json).crdt_authority_binding;
            RETURN $binding != NONE AND $binding != NULL AND $binding.document_id = $row.document_id
                AND $binding.crdt_document_id = $row.crdt_document_id
                AND fn::wp012_routing_source_access($source, false)
                AND fn::wp012_routing_source_identity($source);
        })) > 0;
    };
    IF !fn::wp012_model_lane_original_operation($row) OR $wp012_original_subject_kind != 'workspace'
        OR !($wp012_original_purpose IN ['handoff', 'consume', 'guarded_message', 'source_read', 'recovery_execute']) { RETURN false; };
    IF $wp012_original_purpose = 'guarded_message' {
        RETURN fn::wp012_context_coordination_fence($row, 'workspace', $row.workspace_id)
            AND fn::wp012_model_lane_resource_domain($row.event_ledger_event_id.authority_resource_id,
                $row.workspace_id, 'rich_document', $row.document_id)
                = type::record('protected_resources', $wp012_original_resource);
    };
    LET $sources = SELECT * FROM model_lane_authority WHERE record_kind = IF $wp012_original_purpose = 'consume' { 'context_handoff' } ELSE { 'message' }
        AND owner_account_id = $row.owner_account_id AND actor_principal_id = $row.actor_principal_id
        AND authenticated_session_id = $row.authenticated_session_id AND access_space_id = $row.access_space_id
        AND workspace_id = $row.workspace_id;
    RETURN array::len(array::filter($sources, |$source| {
        LET $record = encoding::json::decode($source.record_json);
        LET $binding = IF $wp012_original_purpose = 'consume' { $record.crdt_payload } ELSE { $record.crdt_authority_binding };
        RETURN $binding != NONE AND $binding.document_id = $row.document_id
            AND ($wp012_original_purpose = 'consume' OR $binding.crdt_document_id = $row.crdt_document_id)
            AND fn::wp012_model_lane_source_identity($source)
            AND ($wp012_original_purpose != 'recovery_execute'
                OR fn::mt120_document_access($binding.document_id, $row.workspace_id, 'read', 'fs.read'))
            AND (($wp012_original_purpose = 'source_read' AND $wp012_original_action = 'read')
                OR (fn::wp012_context_coordination_fence($source, 'run', $source.run_id)
                    AND fn::wp012_context_coordination_fence($source, 'lane', IF $wp012_original_purpose = 'consume' { $record.downstream_lane_id } ELSE { $record.inner.from_lane_id })));
    })) > 0;
};"#),
    ),
    (
        "DEFINE FUNCTION OVERWRITE fn::wp012_model_lane_crdt_document_access(",
        Inverse::Previous(r#"DEFINE FUNCTION OVERWRITE fn::wp012_model_lane_crdt_document_access($row: object, $write: bool, $snapshot: bool) {
    IF !$write AND $wp012_original_purpose = 'navigation_read' {
        RETURN fn::wp012_model_lane_navigation_crdt_dependency($row, IF $snapshot { 'snapshot' } ELSE { 'update' });
    };
    LET $dependency = !$write AND fn::wp012_model_lane_crdt_dependency_access($row);
    IF !fn::wp012_model_lane_original_operation($row)
        OR (!$dependency AND ($wp012_original_subject_kind != 'rich_document'
            OR $wp012_original_subject_id != $row.document_id OR $wp012_original_action != 'update')) { RETURN false; };
    IF $write {
        IF ($snapshot AND $wp012_original_purpose != 'crdt_snapshot')
            OR (!$snapshot AND $wp012_original_purpose != 'crdt_update') { RETURN false; };
    } ELSE IF !$dependency AND !($wp012_original_purpose IN ['crdt_update', 'crdt_snapshot', 'document_claim', 'lease_renew', 'lease_release', 'lease_expiry', 'proposal_record', 'proposal_decide', 'proposal_apply']) { RETURN false; };
    RETURN fn::wp012_model_lane_crdt_document_identity($row, $snapshot);
};"#),
    ),
    (
        "DEFINE FUNCTION OVERWRITE fn::wp012_model_lane_crdt_lease_subject(",
        Inverse::Previous(r#"DEFINE FUNCTION OVERWRITE fn::wp012_model_lane_crdt_lease_subject($row: object) {
    RETURN ($row.scope_kind = 'document' AND $wp012_original_subject_kind = 'rich_document'
            AND $row.document_id = $wp012_original_subject_id AND $row.scope_id = $row.crdt_document_id)
        OR ($row.scope_kind IN ['workspace', 'index_run'] AND $wp012_original_subject_kind = 'workspace'
            AND $wp012_original_subject_id = $row.workspace_id
            AND ($row.scope_kind != 'workspace' OR $row.scope_id = $row.workspace_id));
};"#),
    ),
    (
        "DEFINE FUNCTION OVERWRITE fn::wp012_model_lane_crdt_lease_access(",
        Inverse::Previous(r#"DEFINE FUNCTION OVERWRITE fn::wp012_model_lane_crdt_lease_access($row: object, $write: bool) {
    IF !$write AND $wp012_original_purpose = 'navigation_read' { RETURN fn::wp012_model_lane_navigation_crdt_dependency($row, 'lease'); };
    IF !fn::wp012_model_lane_original_operation($row) { RETURN false; };
    IF !$write AND $wp012_original_purpose = 'recovery_execute' {
        RETURN fn::wp012_model_lane_crdt_dependency_access($row);
    };
    IF !$write AND $wp012_original_purpose IN ['consume', 'handoff', 'guarded_message', 'document_claim', 'workspace_claim', 'index_run_claim', 'crdt_update', 'crdt_snapshot', 'proposal_record', 'proposal_decide', 'proposal_apply'] {
        RETURN ($row.scope_kind = 'workspace' AND $row.scope_id = $row.workspace_id)
            OR ($row.scope_kind = 'document' AND $row.document_id != NONE AND $row.crdt_document_id = $row.scope_id
                AND ($wp012_original_subject_kind = 'workspace' OR $row.document_id = $wp012_original_subject_id))
            OR ($row.scope_kind = 'index_run' AND $wp012_original_purpose = 'index_run_claim');
    };
    RETURN fn::wp012_model_lane_crdt_lease_subject($row)
        AND fn::wp012_context_coordination_fence($row, 'workspace', $row.workspace_id)
        AND (($row.scope_kind = 'document' AND $wp012_original_purpose = 'document_claim')
            OR ($row.scope_kind = 'workspace' AND $wp012_original_purpose = 'workspace_claim')
            OR ($row.scope_kind = 'index_run' AND $wp012_original_purpose = 'index_run_claim')
            OR ($wp012_original_purpose IN ['lease_renew', 'lease_release', 'lease_expiry'] AND $wp012_original_action = 'update'));
};"#),
    ),
    (
        "DEFINE TABLE OVERWRITE knowledge_crdt_agent_lane_leases ",
        Inverse::Previous(r#"DEFINE TABLE OVERWRITE knowledge_crdt_agent_lane_leases SCHEMAFULL
    PERMISSIONS FOR select WHERE fn::wp012_model_lane_crdt_lease_access($this, false) AND fn::wp012_model_lane_crdt_lease_identity($this)
    FOR create WHERE fn::wp012_model_lane_crdt_lease_access($this, true) AND fn::wp012_model_lane_crdt_lease_identity($this)
        AND transition_revision = 1 AND renewal_count = 0 AND released_at_utc = NONE AND expired_at_utc = NONE
        AND authority_resource_id = type::record('protected_resources', $wp012_original_resource)
        AND authority_grant_id = type::record('resource_grants', $wp012_original_grant)
        AND authority_action = $wp012_original_action AND authority_capability_id = $wp012_original_capability
        AND authority_subject_kind = $wp012_original_subject_kind AND authority_subject_id = $wp012_original_subject_id
    FOR update WHERE fn::wp012_model_lane_crdt_lease_access($this, true) AND fn::wp012_model_lane_crdt_lease_identity($this)
    FOR delete NONE;"#),
    ),
    (
        "DEFINE EVENT OVERWRITE wp012_model_lane_crdt_lease_transition ON knowledge_crdt_agent_lane_leases\n",
        Inverse::Previous(r#"DEFINE EVENT OVERWRITE wp012_model_lane_crdt_lease_transition ON knowledge_crdt_agent_lane_leases
WHEN $event = 'UPDATE'
THEN {
    IF $before.owner_account_id = NONE AND $before.actor_principal_id = NONE AND $before.authenticated_session_id = NONE AND $before.access_space_id = NONE AND $before.workspace_id = NONE AND $after.owner_account_id = NONE AND $after.actor_principal_id = NONE AND $after.authenticated_session_id = NONE AND $after.access_space_id = NONE AND $after.workspace_id = NONE AND $before.authority_resource_id = NONE AND $after.authority_resource_id = NONE AND $before.authority_grant_id = NONE AND $after.authority_grant_id = NONE AND $before.transition_revision = NONE AND $after.transition_revision = NONE { RETURN NONE; };
    IF !fn::wp012_model_lane_crdt_lease_access($before, true)
        OR !fn::wp012_model_lane_crdt_lease_access($after, true)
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
};"#),
    ),
    (
        "DEFINE FUNCTION OVERWRITE fn::wp012_model_lane_proposal_access(",
        Inverse::Previous(r#"DEFINE FUNCTION OVERWRITE fn::wp012_model_lane_proposal_access($row: object, $write: bool) {
    IF !$write AND $wp012_original_purpose = 'navigation_read' { RETURN fn::wp012_model_lane_navigation_crdt_dependency($row, 'proposal'); };
    IF !fn::wp012_model_lane_original_operation($row) { RETURN false; };
    IF $wp012_original_subject_kind = 'rich_document' AND $wp012_original_subject_id = $row.document_id
        AND $wp012_original_action = 'update' AND $wp012_original_capability = 'fs.write'
        AND $wp012_original_purpose IN ['proposal_record', 'proposal_decide', 'proposal_apply'] {
        RETURN !$write OR fn::wp012_context_coordination_fence($row, 'workspace', $row.workspace_id);
    };
    RETURN !$write AND fn::wp012_model_lane_crdt_dependency_access(object::extend($row, {
        event_ledger_event_id: $row.recorded_event_id
    }));
};"#),
    ),
    (
        "DEFINE TABLE OVERWRITE knowledge_crdt_ai_edit_proposals ",
        Inverse::Previous(r#"DEFINE TABLE OVERWRITE knowledge_crdt_ai_edit_proposals SCHEMAFULL
    PERMISSIONS FOR select WHERE fn::wp012_model_lane_proposal_access($this, false) AND fn::wp012_model_lane_proposal_identity($this)
    FOR create WHERE $wp012_original_purpose = 'proposal_record'
        AND fn::wp012_model_lane_proposal_access($this, true) AND fn::wp012_model_lane_proposal_identity($this)
        AND review_state = 'proposed' AND decided_event_id = NONE AND applied_event_id = NONE
    FOR update WHERE $wp012_original_purpose IN ['proposal_decide', 'proposal_apply']
        AND fn::wp012_model_lane_proposal_access($this, true) AND fn::wp012_model_lane_proposal_identity($this)
    FOR delete NONE;"#),
    ),
    (
        "DEFINE FUNCTION OVERWRITE fn::wp012_profile_admission_origin_piece(",
        Inverse::Previous(r#"DEFINE FUNCTION OVERWRITE fn::wp012_profile_admission_origin_piece($row: object) {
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
    LET $run_key = crypto::sha256(string::join(['handshake.model-lane.authority.v1', 'run', $row.run_id,
        $row.owner_account_id, $row.actor_principal_id, $row.authenticated_session_id, $row.access_space_id, $row.workspace_id], '\u0000'));
    LET $run_rows = SELECT * FROM type::record('model_lane_authority', $run_key);
    IF array::len($run_rows) != 1 OR !fn::wp012_model_lane_source_identity($run_rows[0]) { RETURN false; };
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
    LET $admission_key = crypto::sha256(string::join(['handshake.model-lane.authority.v1', 'launch_admission', $row.run_id,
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
};"#),
    ),
    (
        "DEFINE FUNCTION OVERWRITE fn::wp012_profile_admission_current_head(",
        Inverse::Fragments(&[(
            "workspace_id = type::record('workspaces', $origin.scope.workspace_id);",
            "workspace_id = $origin.scope.workspace_id;",
        )]),
    ),
    (
        "DEFINE FUNCTION OVERWRITE fn::wp012_profile_admission_transition_record(",
        Inverse::Previous(r#"DEFINE FUNCTION OVERWRITE fn::wp012_profile_admission_transition_record($row: object, $write: bool) {
    LET $record = encoding::json::decode($row.record_json);
    LET $origin_key = crypto::sha256(string::join(['handshake.model-lane.authority.v1', 'launch_admission', $record.run_id,
        $row.owner_account_id, $row.actor_principal_id, $row.authenticated_session_id, $row.access_space_id, $row.workspace_id], '\u0000'));
    LET $origins = SELECT * FROM type::record('model_lane_authority', $origin_key);
    IF array::len($origins) != 1 OR !fn::wp012_model_lane_source_identity($origins[0]) { RETURN false; };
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
        AND ($record.after.status NOT IN ['expired', 'cancelled', 'failed'] OR $record.attached_lane_event_id != NONE) { RETURN false; };
    LET $states = SELECT * FROM type::record('model_lane_profile_admission_state', $origin_key);
    IF array::len($states) != 1 OR $states[0].generation != $record.before.generation
        OR $states[0].status != $record.before.status { RETURN false; };
    LET $allowed = ($record.before.status = 'staged' AND $record.after.status IN ['consumed', 'abandoned', 'failed', 'cancelled', 'expired'])
        OR ($record.before.status = 'consumed' AND $record.after.status IN ['runtime_attached', 'failed', 'cancelled', 'expired']);
    IF !$allowed { RETURN false; };
    IF $record.after.status = 'expired' { RETURN type::datetime($origin.expires_at_utc) <= time::now(); };
    IF $record.after.status = 'consumed' {
        IF type::datetime($origin.expires_at_utc) <= time::now() OR !fn::wp012_profile_admission_current_head($origin) { RETURN false; };
        LET $audit_key = crypto::sha256(string::join(['handshake.model-lane.authority.v1', 'selection_audit',
            string::concat('profile-selection:', $origin.run_id), $row.owner_account_id, $row.actor_principal_id,
            $row.authenticated_session_id, $row.access_space_id, $row.workspace_id], '\u0000'));
        LET $audits = SELECT * FROM type::record('model_lane_authority', $audit_key);
        RETURN array::len($audits) = 1 AND fn::wp012_model_lane_source_identity($audits[0])
            AND fn::wp012_profile_admission_origin_piece($audits[0]);
    };
    IF $record.after.status = 'runtime_attached' {
        LET $lane_key = crypto::sha256(string::join(['handshake.model-lane.authority.v1', 'lane', $origin.planned_lane_id,
            $row.owner_account_id, $row.actor_principal_id, $row.authenticated_session_id, $row.access_space_id, $row.workspace_id], '\u0000'));
        LET $lanes = SELECT * FROM type::record('model_lane_authority', $lane_key);
        IF array::len($lanes) != 1 OR !fn::wp012_model_lane_source_identity($lanes[0]) { RETURN false; };
        LET $lane = encoding::json::decode($lanes[0].record_json);
        RETURN $lane.run_id = $origin.run_id AND $lane.model_session_id = $origin.model_session_id
            AND $lane.engine_profile = $origin.engine_profile AND $lane.process_ownership_ref != NONE
            AND $lane.no_os_process_reason_ref = NONE AND $record.attached_lane_event_id = $lanes[0].event_id;
    };
    RETURN true;
};"#),
    ),
    (
        "DEFINE FUNCTION OVERWRITE fn::wp012_profile_admission_state_access(",
        Inverse::Previous(r#"DEFINE FUNCTION OVERWRITE fn::wp012_profile_admission_state_access($row: object, $write: bool) {
    LET $origin = $row.origin_id;
    IF $origin = NONE OR $origin.record_kind != 'launch_admission'
        OR record::id($row.id) != record::id($origin.id)
        OR !fn::wp012_model_lane_original_operation($origin)
        OR !fn::wp012_model_lane_source_identity($origin) { RETURN false; };
    IF $write { RETURN $wp012_original_action = 'create'
        AND $wp012_original_purpose IN ['profile_admission_create', 'profile_admission_transition', 'profile_admission_finalization']; };
    RETURN $wp012_original_purpose IN ['source_read', 'profile_admission_create', 'profile_admission_transition', 'profile_admission_finalization'];
};"#),
    ),
    (
        "DEFINE TABLE OVERWRITE model_lane_profile_admission_state ",
        Inverse::Previous(r#"DEFINE TABLE OVERWRITE model_lane_profile_admission_state SCHEMAFULL
    PERMISSIONS FOR select WHERE fn::wp012_profile_admission_state_access($this, false)
    FOR create, update WHERE fn::wp012_profile_admission_state_access($this, true)
    FOR delete NONE;"#),
    ),
    (
        "DEFINE EVENT OVERWRITE profile_admission_state_preimage_guard ON TABLE model_lane_profile_admission_state\n",
        Inverse::Previous(r#"DEFINE EVENT OVERWRITE profile_admission_state_preimage_guard ON TABLE model_lane_profile_admission_state
    WHEN $event IN ['CREATE', 'UPDATE'] THEN {
        IF $event = 'CREATE' {
            IF $wp012_original_purpose != 'profile_admission_create' OR $after.generation != 1 OR $after.status != 'staged'
                OR $after.receipt_id != $after.origin_id.event_ledger_event_id { THROW 'PROFILE_ADMISSION_INITIAL_STATE_INVALID'; };
        } ELSE {
            LET $receipt = $after.receipt_id;
            LET $record = encoding::json::decode($receipt.payload.event_payload_json).record;
            IF $wp012_original_purpose NOT IN ['profile_admission_transition', 'profile_admission_finalization'] OR $before.origin_id != $after.origin_id
                OR $before.generation >= 9223372036854775807 OR $after.generation != $before.generation + 1
                OR $before.receipt_id = $after.receipt_id OR $receipt.aggregate_type != 'launch_admission_transition'
                OR !fn::wp012_model_lane_receipt($receipt, false)
                OR $record.before != {generation: $before.generation, status: $before.status}
                OR $record.after != {generation: $after.generation, status: $after.status}
                OR $record.run_id != $after.origin_id.run_id { THROW 'PROFILE_ADMISSION_TRANSITION_PREIMAGE_MISMATCH'; };
        };
    };"#),
    ),
    (
        "DEFINE FUNCTION OVERWRITE fn::wp012_profile_checkpoint_runtime(",
        Inverse::Previous(r#"DEFINE FUNCTION OVERWRITE fn::wp012_profile_checkpoint_runtime($row: object) {
    LET $run_key = crypto::sha256(string::join(['handshake.model-lane.authority.v1', 'run', $row.run_id,
        $row.owner_account_id, $row.actor_principal_id, $row.authenticated_session_id, $row.access_space_id, $row.workspace_id], '\u0000'));
    LET $runs = SELECT * FROM type::record('model_lane_authority', $run_key);
    IF array::len($runs) != 1 OR !fn::wp012_model_lane_canonical_record_identity($runs[0]) { RETURN false; };
    LET $run = encoding::json::decode($runs[0].record_json);
    IF $run.engine_profile = NONE OR $run.engine_profile = NULL { RETURN true; };
    IF array::len($run.lane_ids) != 1 OR !fn::wp012_engine_profile_snapshot($run.engine_profile) { RETURN false; };
    LET $transition_key = crypto::sha256(string::join(['handshake.model-lane.authority.v1', 'launch_admission_transition',
        string::concat($row.run_id, ':3'), $row.owner_account_id, $row.actor_principal_id,
        $row.authenticated_session_id, $row.access_space_id, $row.workspace_id], '\u0000'));
    LET $transitions = SELECT * FROM type::record('model_lane_authority', $transition_key);
    IF array::len($transitions) != 1 OR !fn::wp012_model_lane_canonical_record_identity($transitions[0]) { RETURN false; };
    LET $transition = encoding::json::decode($transitions[0].record_json);
    IF $transition.run_id != $run.run_id OR $transition.engine_profile != $run.engine_profile
        OR $transition.before != {generation: 2, status: 'consumed'}
        OR $transition.after != {generation: 3, status: 'runtime_attached'} { RETURN false; };
    LET $lane_key = crypto::sha256(string::join(['handshake.model-lane.authority.v1', 'lane', $run.lane_ids[0],
        $row.owner_account_id, $row.actor_principal_id, $row.authenticated_session_id, $row.access_space_id, $row.workspace_id], '\u0000'));
    LET $lanes = SELECT * FROM type::record('model_lane_authority', $lane_key);
    IF array::len($lanes) != 1 OR !fn::wp012_model_lane_canonical_record_identity($lanes[0]) { RETURN false; };
    LET $lane = encoding::json::decode($lanes[0].record_json);
    RETURN $lane.run_id = $run.run_id AND $lane.engine_profile = $run.engine_profile
        AND $lane.process_ownership_ref != NONE AND string::trim($lane.process_ownership_ref) != ''
        AND $lane.no_os_process_reason_ref = NONE
        AND $transition.attached_lane_event_id = $lanes[0].event_id
        AND $lane.locus_binding.model_session_id = $run.locus_binding.model_session_id;
};"#),
    ),
    (
        "DEFINE FUNCTION OVERWRITE fn::wp012_routing_original(",
        Inverse::Previous(r#"DEFINE FUNCTION OVERWRITE fn::wp012_routing_original($row: object) {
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
        OR !fn::wp012_model_lane_original_operation($row) { RETURN false; };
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
};"#),
    ),
    (
        "DEFINE FUNCTION OVERWRITE fn::wp012_routing_selected(",
        Inverse::Previous(r#"DEFINE FUNCTION OVERWRITE fn::wp012_routing_selected($row: object) {
    LET $binding = $wp012_routing_original;
    IF !fn::wp012_routing_original($row)
        OR !type::is_string($binding.run_id) OR !type::is_string($binding.execution_id)
        OR ($binding.run_id = '' AND $binding.execution_id = '') { RETURN false; };
    RETURN ($binding.run_id = '' OR $binding.run_id = $row.run_id)
        AND ($binding.execution_id = '' OR $binding.execution_id = $row.execution_id);
};"#),
    ),
    (
        "DEFINE FUNCTION OVERWRITE fn::wp012_routing_write_fence(",
        Inverse::Previous(r#"DEFINE FUNCTION OVERWRITE fn::wp012_routing_write_fence($row: object) {
    RETURN fn::wp012_routing_selected($row)
        AND $wp012_routing_original.run_id = $row.run_id
        AND $wp012_routing_original.execution_id = $row.execution_id
        AND $wp012_original_purpose IN ['routing_create', 'routing_transition']
        AND (fn::wp012_context_coordination_fence($row, 'run', $row.run_id) OR fn::wp012_routing_ack_fence($row));
};"#),
    ),
    (
        "DEFINE FUNCTION OVERWRITE fn::wp012_routing_receipt(",
        Inverse::Previous(r#"DEFINE FUNCTION OVERWRITE fn::wp012_routing_receipt($row: object, $write: bool) {
    IF $row.aggregate_type NOT IN ['model_lane_routing_execution', 'model_lane_routing_stage_attempt', 'model_lane_routing_outbox'] {
        RETURN fn::wp012_routing_extra_receipt($row, $write);
    };
    LET $scope = object::extend($row, { run_id: $row.kernel_task_run_id, execution_id: $row.session_run_id });
    IF !fn::wp012_routing_selected($scope) OR $row.source_component != 'model_lane_routing_executor'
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
    IF !fn::wp012_routing_write_fence($scope)
        OR $row.authority_resource_id != type::record('protected_resources', $wp012_original_resource)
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
};"#),
    ),
    (
        "DEFINE FUNCTION OVERWRITE fn::wp012_routing_record_access(",
        Inverse::Previous(r#"DEFINE FUNCTION OVERWRITE fn::wp012_routing_record_access($row: object, $write: bool, $aggregate: string) {
    IF !fn::wp012_routing_selected($row) { RETURN false; };
    LET $ledger = (SELECT * FROM ONLY $row.event_ledger_event_id);
    IF $ledger = NONE OR $ledger.event_sequence != $row.event_ledger_seq
        OR $ledger.aggregate_type != $aggregate OR $ledger.kernel_task_run_id != $row.run_id
        OR $ledger.session_run_id != $row.execution_id
        OR $ledger.owner_account_id != $row.owner_account_id OR $ledger.actor_principal_id != $row.actor_principal_id
        OR $ledger.authenticated_session_id != $row.authenticated_session_id
        OR $ledger.access_space_id != $row.access_space_id OR $ledger.workspace_id != $row.workspace_id
        OR !fn::wp012_routing_receipt($ledger, false) { RETURN false; };
    IF $write AND (!fn::wp012_routing_write_fence($row) OR !fn::wp012_routing_receipt($ledger, true)) { RETURN false; };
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
            AND (IF $write {
                $row.stage_id = $outbox.stage_id AND $row.attempt = $outbox.attempt
                    AND $row.lease_owner = $outbox.lease_owner AND $row.fencing_token = $outbox.fencing_token
                    AND $row.lease_expires_at_unix_ms = $outbox.lease_expires_at_unix_ms
            } ELSE { true })
    };
};"#),
    ),
    (
        "DEFINE FUNCTION OVERWRITE fn::wp012_routing_source_access(",
        Inverse::Previous(r#"DEFINE FUNCTION OVERWRITE fn::wp012_routing_source_access($row: object, $write: bool) {
    LET $origin = $wp012_routing_original;
    LET $scope = object::extend($row, { execution_id: $origin.execution_id });
    IF !fn::wp012_routing_original($scope) OR $origin.run_id = '' OR $origin.run_id != $row.run_id { RETURN false; };
    LET $record = encoding::json::decode($row.record_json);
    LET $body = IF $row.record_kind = 'message' { $record.inner } ELSE { $record };
    IF type::is_string($body.document_id)
        AND !fn::mt120_document_access($body.document_id, $row.workspace_id, 'read', 'fs.read') { RETURN false; };
    LET $crdt = $record.crdt_authority_binding;
    IF $crdt != NONE AND $crdt != NULL
        AND ($crdt.workspace_id != $row.workspace_id
            OR !fn::mt120_document_access($crdt.document_id, $row.workspace_id, 'read', 'fs.read')) { RETURN false; };
    IF !$write AND $wp012_original_purpose = 'routing_diagnostics_read' {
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
        IF $wp012_original_purpose != 'routing_transition' OR $row.record_kind NOT IN ['message', 'context_artifact']
            OR !type::is_object($origin.source_create)
            OR !fn::wp012_routing_authority_snapshot($origin.source_create, $row, 'create', 'fs.write')
            OR !fn::wp012_routing_write_fence($scope)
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
    LET $executions = SELECT record_json FROM model_lane_routing_execution
        WHERE execution_id = $origin.execution_id AND run_id = $row.run_id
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
    LET $inputs = SELECT record_json FROM model_lane_authority
        WHERE record_kind = 'message' AND run_id = $row.run_id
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
};"#),
    ),
    (
        "DEFINE FUNCTION OVERWRITE fn::wp012_routing_extra_link_access(",
        Inverse::Previous(r#"DEFINE FUNCTION OVERWRITE fn::wp012_routing_extra_link_access($row: object, $write: bool) {
    IF !fn::wp012_routing_selected($row) { RETURN false; };
    LET $event = (SELECT * FROM ONLY $row.event_ledger_event_id);
    IF $event = NONE OR $row.event_ledger_seq != $event.event_sequence
        OR $row.idempotency_key != $event.idempotency_key OR $event.event_id != record::id($event.id)
        OR $event.event_version != 'kernel_event_v1' OR $event.kernel_task_run_id != $row.run_id
        OR $event.session_run_id != $row.execution_id OR $event.owner_account_id != $row.owner_account_id
        OR $event.actor_principal_id != $row.actor_principal_id
        OR $event.authenticated_session_id != $row.authenticated_session_id
        OR $event.access_space_id != $row.access_space_id OR $event.workspace_id != $row.workspace_id
        OR $event.authority_session_id != $auth.id OR !fn::wp012_routing_extra_receipt($event, false) { RETURN false; };
    IF !$write { RETURN true; };
    RETURN fn::wp012_routing_write_fence($row) AND fn::wp012_routing_extra_receipt($event, true)
        AND $row.execution_id = $execution.execution_id AND $row.run_id = $execution.run_id
        AND $row.revision = $execution.revision;
};"#),
    ),
    (
        "DEFINE FUNCTION OVERWRITE fn::wp012_routing_model_lane_receipt(",
        Inverse::Previous(r#"DEFINE FUNCTION OVERWRITE fn::wp012_routing_model_lane_receipt($row: object, $write: bool) {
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
        OR !fn::wp012_routing_source_access($candidate, $write) { RETURN false; };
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
};"#),
    ),
    (
        "DEFINE FUNCTION OVERWRITE fn::wp012_routing_source_identity(",
        Inverse::Previous(r#"DEFINE FUNCTION OVERWRITE fn::wp012_routing_source_identity($row: object) {
    IF $row.record_kind != 'promotion_decision' { RETURN fn::wp012_model_lane_canonical_record_identity($row); };
    LET $event = (SELECT * FROM ONLY $row.event_ledger_event_id);
    LET $record = encoding::json::decode($row.record_json);
    RETURN record::id($row.id) = crypto::sha256(string::join([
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
        AND fn::wp012_routing_model_lane_receipt($event, false);
};"#),
    ),
    (
        "DEFINE FUNCTION OVERWRITE fn::wp012_routing_role_source_access(",
        Inverse::Previous(r#"DEFINE FUNCTION OVERWRITE fn::wp012_routing_role_source_access($row: object) {
    LET $origin = $wp012_routing_original;
    IF $row.record_kind != 'role_evidence' OR !fn::wp012_routing_original($row)
        OR $origin.action != 'update' OR $origin.capability_id != 'fs.write'
        OR $origin.run_id != $row.run_id OR $origin.execution_id = ''
        OR !type::is_object($origin.source_read)
        OR !fn::wp012_routing_authority_snapshot($origin.source_read, $row, 'read', 'fs.read') { RETURN false; };
    LET $prior = $wp012_routing_prior;
    LET $ack = $wp012_routing_ack;
    LET $ack_mode = $wp012_original_purpose = 'routing_transition' AND type::is_object($ack)
        AND $ack.operation_id = $origin.operation_id AND $ack.execution_id = $origin.execution_id;
    IF !$ack_mode AND !($wp012_original_purpose = 'source_read' AND type::is_object($prior)
        AND $prior.operation_id = $origin.operation_id AND $prior.run_id = $origin.run_id
        AND $prior.execution_id = $origin.execution_id AND $row.event_id = $prior.event_id) { RETURN false; };
    LET $execution = IF $ack_mode {
        LET $events = SELECT * FROM ONLY type::record('kernel_event_ledger', $ack.observed_execution_event_id);
        IF $events = NONE OR !fn::wp012_routing_receipt($events, false)
            OR $events.aggregate_type != 'model_lane_routing_execution' { NONE } ELSE { $events.payload.record }
    } ELSE {
        LET $rows = SELECT record_json FROM model_lane_routing_execution
            WHERE execution_id = $origin.execution_id AND run_id = $row.run_id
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
};"#),
    ),
    (
        "DEFINE FUNCTION OVERWRITE fn::wp012_routing_role_receipt(",
        Inverse::Previous(r#"DEFINE FUNCTION OVERWRITE fn::wp012_routing_role_receipt($row: object, $write: bool) {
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
    IF !fn::wp012_routing_role_source_access($candidate) OR $row.aggregate_id != $body.action.action_id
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
};"#),
    ),
    (
        "DEFINE FUNCTION OVERWRITE fn::wp012_routing_ack_fence(",
        Inverse::Previous(r#"DEFINE FUNCTION OVERWRITE fn::wp012_routing_ack_fence($row: object) {
    LET $ack = $wp012_routing_ack;
    LET $origin = $wp012_routing_original;
    IF !fn::wp012_routing_selected($row) OR $wp012_original_purpose != 'routing_transition'
        OR !type::is_object($ack) OR $ack.operation_id != $origin.operation_id
        OR $ack.execution_id != $row.execution_id OR $origin.run_id != $row.run_id
        OR !type::is_object($origin.source_read) OR !type::is_object($origin.source_create)
        OR !fn::wp012_routing_authority_snapshot($origin.source_read, $row, 'read', 'fs.read')
        OR !fn::wp012_routing_authority_snapshot($origin.source_create, $row, 'create', 'fs.write')
        OR $expected_revision != $ack.observed_revision OR !$has_expected_claim
        OR $expected_claim.stage_id != $ack.stage_id OR $expected_claim.attempt != $ack.attempt
        OR $expected_claim.lease_owner != $ack.lease_owner OR $expected_claim.fencing_token != $ack.fencing_token
        OR $expected_claim.observed_at_unix_ms >= $ack.lease_expires_at_unix_ms
        OR $execution.execution_id != $row.execution_id OR $execution.run_id != $row.run_id
        OR $execution.revision != $ack.observed_revision + 1 OR $attempt.stage_id != $ack.stage_id
        OR $attempt.attempt != $ack.attempt OR $outbox.status != 'acked' { RETURN false; };
    LET $old_event = SELECT * FROM ONLY type::record('kernel_event_ledger', $ack.observed_execution_event_id);
    LET $attempt_event = SELECT * FROM ONLY type::record('kernel_event_ledger', $ack.observed_attempt_event_id);
    IF $old_event = NONE OR $attempt_event = NONE
        OR !fn::wp012_routing_receipt($old_event, false) OR !fn::wp012_routing_receipt($attempt_event, false)
        OR $old_event.aggregate_type != 'model_lane_routing_execution' OR $old_event.aggregate_id != $row.execution_id
        OR $attempt_event.aggregate_type != 'model_lane_routing_stage_attempt'
        OR $attempt_event.aggregate_id != $row.execution_id + ':' + $ack.stage_id + ':' + <string>$ack.attempt { RETURN false; };
    LET $old = $old_event.payload.record;
    LET $stage = $attempt_event.payload.record;
    IF $old.revision != $ack.observed_revision OR $old.run_id != $row.run_id
        OR $stage.stage_id != $ack.stage_id OR $stage.state != 'awaiting_authority' OR $stage.attempt != $ack.attempt
        OR $stage.lease_owner != $ack.lease_owner OR $stage.fencing_token != $ack.fencing_token
        OR $stage.lease_expires_at_unix_ms != $ack.lease_expires_at_unix_ms { RETURN false; };
    LET $mutable = ['status', 'failure_reason', 'cancel_reason', 'revision', 'stages', 'event_ledger_event_id', 'event_ledger_seq'];
    IF object::from_entries(array::filter(object::entries($old), |$entry| { $entry[0] NOT IN $mutable }))
        != object::from_entries(array::filter(object::entries($execution.record_json), |$entry| { $entry[0] NOT IN $mutable }))
        OR object::from_entries(array::filter(object::entries(fn::wp012_routing_execution_projection($old).stages), |$entry| { $entry[0] != $ack.stage_id }))
        != object::from_entries(array::filter(object::entries($execution.record_json.stages), |$entry| { $entry[0] != $ack.stage_id })) { RETURN false; };
    LET $current = SELECT record_json FROM model_lane_routing_execution
        WHERE execution_id = $row.execution_id AND run_id = $row.run_id
        AND owner_account_id = $row.owner_account_id AND actor_principal_id = $row.actor_principal_id
        AND authenticated_session_id = $row.authenticated_session_id AND access_space_id = $row.access_space_id
        AND workspace_id = $row.workspace_id LIMIT 2;
    IF array::len($current) != 1 OR !($current[0].record_json = fn::wp012_routing_execution_projection($old)
        OR $current[0].record_json = $execution.record_json) { RETURN false; };
    LET $messages = SELECT record_json FROM model_lane_authority WHERE record_kind = 'message'
        AND aggregate_id = $ack.message_id AND run_id = $row.run_id
        AND owner_account_id = $row.owner_account_id AND actor_principal_id = $row.actor_principal_id
        AND authenticated_session_id = $row.authenticated_session_id AND access_space_id = $row.access_space_id
        AND workspace_id = $row.workspace_id LIMIT 2;
    IF array::len($messages) != 1 { RETURN false; };
    LET $message = encoding::json::decode($messages[0].record_json).inner;
    IF !fn::wp012_routing_response_message($message, $stage, $old) { RETURN false; };
    LET $artifacts = SELECT record_json FROM model_lane_authority WHERE record_kind = 'context_artifact'
        AND run_id = $row.run_id AND encoding::json::decode(record_json).artifact_ref = $message.payload_ref
        AND owner_account_id = $row.owner_account_id AND actor_principal_id = $row.actor_principal_id
        AND authenticated_session_id = $row.authenticated_session_id AND access_space_id = $row.access_space_id
        AND workspace_id = $row.workspace_id LIMIT 2;
    IF array::len($artifacts) != 1 { RETURN false; };
    LET $artifact = encoding::json::decode($artifacts[0].record_json);
    LET $hash = crypto::sha256(encoding::json::encode($artifact.payload_json));
    LET $ack_event = SELECT * FROM ONLY type::record('kernel_event_ledger', $ack.acknowledgement_event_id);
    LET $prior_event = SELECT * FROM ONLY type::record('kernel_event_ledger', $ack.prior_event_id);
    IF $ack_event = NONE OR $prior_event = NONE OR !fn::wp012_routing_role_receipt($prior_event, false)
        OR !fn::wp012_routing_role_receipt($ack_event, false)
        OR $artifact.artifact_sha256 != $hash OR $artifact.content_hash != $hash OR $message.payload_sha256 != $hash { RETURN false; };
    LET $body = encoding::json::decode($ack_event.payload.event_payload_json).body;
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
};"#),
    ),
    (
        "DEFINE FUNCTION OVERWRITE fn::wp012_run_attachment_authority(",
        Inverse::Previous(r#"DEFINE FUNCTION OVERWRITE fn::wp012_run_attachment_authority($row: object, $write: bool) {
    LET $origin = $wp012_routing_original;
    IF $wp012_original_purpose != 'run_attachment' OR $wp012_original_action != 'create'
        OR $wp012_original_capability != 'fs.write' OR !fn::wp012_routing_original($row)
        OR $origin.run_id != $row.run_id OR $row.record_kind NOT IN ['run', 'lane'] { RETURN false; };
    IF !$write { RETURN true; };
    LET $selection = $run_attachment;
    RETURN $row.record_kind = 'run' AND type::is_object($selection)
        AND $selection.run_id = $row.run_id AND $selection.run_id = $origin.run_id
        AND type::is_object($origin.source_update)
        AND fn::wp012_routing_authority_snapshot($origin.source_update, $row, 'update', 'fs.write')
        AND fn::wp012_context_coordination_fence($row, 'run', $row.run_id);
};"#),
    ),
    (
        "DEFINE FUNCTION OVERWRITE fn::wp012_run_attachment_receipt(",
        Inverse::Previous(r#"DEFINE FUNCTION OVERWRITE fn::wp012_run_attachment_receipt($row: object, $write: bool) {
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
        OR !fn::wp012_model_lane_source_access($candidate, false) { RETURN false; };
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
    IF !fn::wp012_run_attachment_authority($candidate, true)
        OR $row.authority_action != 'update' OR $row.authority_capability_id != 'fs.write'
        OR $row.authority_resource_id != $update.resource_id OR $row.authority_grant_id != $update.grant_id
        OR $payload.record != encoding::json::decode($selection.next_record_json)
        OR $payload.run_attachment_run != encoding::json::decode($selection.input_run_record_json)
        OR $payload.run_attachment_lane != encoding::json::decode($selection.lane_record_json)
        OR $payload.run_attachment_lane.lane_id != $selection.lane_id { RETURN false; };
    LET $current = SELECT * FROM model_lane_authority WHERE record_kind = 'run' AND aggregate_id = $row.kernel_task_run_id
        AND run_id = $row.kernel_task_run_id AND owner_account_id = $row.owner_account_id AND actor_principal_id = $row.actor_principal_id
        AND authenticated_session_id = $row.authenticated_session_id AND access_space_id = $row.access_space_id
        AND workspace_id = $row.workspace_id LIMIT 2;
    RETURN array::len($current) = 1 AND $current[0].record_json = $selection.expected_record_json
        AND $current[0].event_stream_version = $selection.expected_event_stream_version
        AND $current[0].event_stream_version = $payload.predecessor_event_stream_version
        AND $current[0].event_id = $row.causation_id
        AND fn::wp012_run_attachment_merge(encoding::json::decode($current[0].record_json),
            $payload.run_attachment_run, $payload.run_attachment_lane, $payload.record);
};"#),
    ),
    (
        "DEFINE FUNCTION OVERWRITE fn::wp012_run_attachment_identity(",
        Inverse::Previous(r#"DEFINE FUNCTION OVERWRITE fn::wp012_run_attachment_identity($row: object) {
    LET $event = SELECT * FROM ONLY $row.event_ledger_event_id;
    IF $row.record_kind != 'run' OR $event = NONE OR $event.event_type != 'MODEL_LANE_AUTHORITY_REPLACED'
        OR !fn::wp012_run_attachment_receipt($event, false) OR $row.event_id != $event.event_id
        OR $row.event_seq != $event.event_sequence OR $row.transaction_seq != $row.event_seq
        OR $row.event_stream_version != $event.payload.event_stream_version
        OR $row.aggregate_id != $row.run_id OR $event.aggregate_id != $row.aggregate_id
        OR $event.owner_account_id != $row.owner_account_id OR $event.actor_principal_id != $row.actor_principal_id
        OR $event.authenticated_session_id != $row.authenticated_session_id
        OR $event.access_space_id != $row.access_space_id OR $event.workspace_id != $row.workspace_id
        OR record::id($row.id) != crypto::sha256(string::join(['handshake.model-lane.authority.v1', 'run', $row.aggregate_id,
            $row.owner_account_id, $row.actor_principal_id, $row.authenticated_session_id, $row.access_space_id, $row.workspace_id], '\u0000')) { RETURN false; };
    LET $payload = encoding::json::decode($event.payload.event_payload_json);
    LET $previous = SELECT * FROM ONLY type::record('kernel_event_ledger', $event.causation_id);
    IF $previous = NONE OR !fn::wp012_run_attachment_receipt($previous, false)
        OR $previous.event_id != $event.causation_id OR $previous.aggregate_id != $row.aggregate_id
        OR $previous.kernel_task_run_id != $row.run_id OR $previous.session_run_id != $event.session_run_id
        OR $previous.owner_account_id != $row.owner_account_id OR $previous.actor_principal_id != $row.actor_principal_id
        OR $previous.authenticated_session_id != $row.authenticated_session_id
        OR $previous.access_space_id != $row.access_space_id OR $previous.workspace_id != $row.workspace_id
        OR $previous.payload.event_stream_version != $payload.predecessor_event_stream_version { RETURN false; };
    LET $before = encoding::json::decode($previous.payload.event_payload_json).record;
    LET $after = encoding::json::decode($row.record_json);
    RETURN $payload.record = $after AND $row.idempotency_key = $before.idempotency_key
        AND fn::wp012_run_attachment_merge($before, $payload.run_attachment_run, $payload.run_attachment_lane, $after);
};"#),
    ),
    ("DEFINE EVENT OVERWRITE wp012_run_summary_follow ", Inverse::Added),
    (
        "DEFINE EVENT OVERWRITE wp012_run_attachment_update ON TABLE model_lane_authority\n",
        Inverse::Previous(r#"DEFINE EVENT OVERWRITE wp012_run_attachment_update ON TABLE model_lane_authority
    WHEN $event = 'UPDATE' AND ($before.record_kind = 'run' OR $after.record_kind = 'run') THEN {
        LET $mutable = ['record_json', 'search_terms', 'event_id', 'event_ledger_event_id', 'event_seq', 'event_stream_version', 'transaction_seq'];
        IF !fn::wp012_run_attachment_authority($before, true)
            OR $before.record_json != $run_attachment.expected_record_json
            OR $before.event_stream_version != $run_attachment.expected_event_stream_version
            OR $after.record_json != $run_attachment.next_record_json OR $after.search_terms != $search_terms
            OR $after.event_stream_version != $before.event_stream_version + 1
            OR object::from_entries(array::filter(object::entries($before), |$entry| { $entry[0] NOT IN $mutable }))
                != object::from_entries(array::filter(object::entries($after), |$entry| { $entry[0] NOT IN $mutable }))
            OR !fn::wp012_run_attachment_identity($after) {
            THROW 'HSK-403-RUN-ATTACHMENT';
        };
    };"#),
    ),
    (
        "DEFINE FUNCTION OVERWRITE fn::wp012_routing_extra_receipt(",
        Inverse::Previous(r#"DEFINE FUNCTION OVERWRITE fn::wp012_routing_extra_receipt($row: object, $write: bool) {
    LET $scope = object::extend($row, { run_id: $row.kernel_task_run_id, execution_id: $row.session_run_id });
    IF !fn::wp012_routing_selected($scope) OR $row.source_component != 'model_lane_routing_executor'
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
    IF !fn::wp012_routing_write_fence($scope) OR !type::is_array($extra_events) OR array::len($extra_events) > 4093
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
};"#),
    ),
    (
        "DEFINE FUNCTION OVERWRITE fn::wp012_promotion_frame(",
        Inverse::Previous(r#"DEFINE FUNCTION OVERWRITE fn::wp012_promotion_frame($workspace: string, $write: bool) {
    LET $frame = $wp012_promotion_original;
    IF !type::is_object($frame) OR !type::is_string($frame.operation_id) OR !string::is_uuid($frame.operation_id)
        OR $frame.operation_id = '00000000-0000-0000-0000-000000000000'
        OR $frame.operation_id = $frame.initial_consumer_operation_id
        OR $wp012_original_subject_kind != 'workspace'
        OR $wp012_original_purpose NOT IN ['final_promotion_read', 'final_promotion_record'] { RETURN false; };
    LET $input = encoding::json::decode($frame.input_json);
    LET $scope = fn::wp012_promotion_scope($frame.creator, $workspace);
    IF $input.run_id != $frame.run_id OR $input.decision_id != $frame.decision_id
        OR !fn::wp012_model_lane_original_operation($scope)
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
};"#),
    ),
    (
        "DEFINE FUNCTION OVERWRITE fn::wp012_promotion_source_access(",
        Inverse::Previous(r#"DEFINE FUNCTION OVERWRITE fn::wp012_promotion_source_access($row: object, $write: bool) {
    LET $frame = $wp012_promotion_original;
    IF !fn::wp012_promotion_frame($row.workspace_id, $write) { RETURN false; };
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
            AND fn::wp012_promotion_current_body($record, $write);
    };
    IF $write AND $row.record_kind != 'promotion_decision' { RETURN false; };
    IF $row.record_kind = 'validator_designation' {
        RETURN !$write AND fn::wp012_promotion_scope_matches($row, $owner)
            AND $selectors.validator.designation_ref = 'eventledger://validator-designation/' + $row.event_id;
    };
    IF $row.record_kind = 'role_evidence' {
        IF $write { RETURN false; };
        LET $lineage = fn::wp012_promotion_lineage($row.workspace_id);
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
            OR !fn::wp012_promotion_current($row.workspace_id) { RETURN false; };
        LET $prepared = encoding::json::decode($frame.prepared_record_json);
        RETURN $record = object::extend($prepared, { event_ledger_event_id: '', event_ledger_seq: 0,
            event_stream_version: 0, transaction_seq: 0 })
            AND ($record.outcome != 'approved' OR ($record.operator_authority_ref = $selectors.operator.evidence_ref
                AND $record.validator_authority_ref = $selectors.validator.evidence_ref));
    };
    IF $write OR $row.run_id != $frame.run_id { RETURN false; };
    IF $row.record_kind IN ['run', 'lane'] { RETURN true; };
    IF $row.record_kind = 'message' {
        RETURN $input.input_refs CONTAINS $row.aggregate_id
            AND ($record.crdt_authority_binding = NONE OR $record.crdt_authority_binding = NULL
                OR ($record.crdt_authority_binding.workspace_id = $row.workspace_id
                    AND fn::mt120_document_access($record.crdt_authority_binding.document_id, $row.workspace_id, 'read', 'fs.read')));
    };
    IF $row.record_kind = 'context_artifact' {
        RETURN $record.artifact_ref = $input.promoted_artifact_ref
            OR $record.artifact_ref = $selectors.operator.expectation.subject.artifact_ref;
    };
    RETURN false;
};"#),
    ),
    (
        "DEFINE FUNCTION OVERWRITE fn::wp012_promotion_lineage(",
        Inverse::Previous(r#"DEFINE FUNCTION OVERWRITE fn::wp012_promotion_lineage($workspace: string) {
    LET $frame = $wp012_promotion_original;
    IF !fn::wp012_promotion_frame($workspace, false) { RETURN NONE; };
    LET $owner = fn::wp012_promotion_scope($frame.owner_read, $workspace);
    LET $rows = SELECT * FROM model_lane_authority WHERE record_kind = 'role_evidence_consumption'
        AND event_id = $frame.protected_binding_event_id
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
};"#),
    ),
    (
        "DEFINE FUNCTION OVERWRITE fn::wp012_promotion_current_body(",
        Inverse::Previous(r#"DEFINE FUNCTION OVERWRITE fn::wp012_promotion_current_body($body: object, $write: bool) {
    LET $frame = $wp012_promotion_original;
    LET $workspace = $body.exact_consumer_scope.workspace_id;
    IF !fn::wp012_promotion_frame($workspace, $write)
        OR $body.schema_id != 'handshake.role-promotion-consumption@1'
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
    LET $lineage = fn::wp012_promotion_lineage($workspace);
    LET $input = encoding::json::decode($frame.input_json);
    LET $selectors = encoding::json::decode($frame.selectors_json);
    IF $lineage = NONE OR $body.producer != $lineage.producer OR $body.designation_ref != $lineage.designation_ref
        OR $body.run != $lineage.run OR $body.subject != $lineage.subject
        OR $input.trace_id != $body.run.trace_id OR $input.coordinator_session_id != $body.run.coordinator_session_id
        OR $input.owner_session != $body.run.owner_session OR $input.work_packet_id != $body.run.work_packet_id
        OR $input.micro_task_id != $body.run.micro_task_id OR $input.task_board_id != $body.run.task_board_id { RETURN false; };
    LET $operator = SELECT * FROM model_lane_authority WHERE record_kind = 'role_evidence'
        AND event_id = string::replace($selectors.operator.evidence_ref, 'eventledger://role-authority/', '') LIMIT 2;
    LET $validator = SELECT * FROM model_lane_authority WHERE record_kind = 'role_evidence'
        AND event_id = $frame.initial_validator_event_id LIMIT 2;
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
};"#),
    ),
    (
        "DEFINE FUNCTION OVERWRITE fn::wp012_promotion_current(",
        Inverse::Previous(r#"DEFINE FUNCTION OVERWRITE fn::wp012_promotion_current($workspace: string) {
    LET $frame = $wp012_promotion_original;
    IF !type::is_string($frame.current_consumption_event_id) OR !type::is_string($frame.current_consumption_body_json) { RETURN false; };
    LET $scope = fn::wp012_promotion_scope($frame.creator, $workspace);
    LET $rows = SELECT * FROM model_lane_authority WHERE record_kind = 'role_evidence_consumption'
        AND event_id = $frame.current_consumption_event_id AND aggregate_id = $frame.operation_id
        AND owner_account_id = $scope.owner_account_id AND actor_principal_id = $scope.actor_principal_id
        AND authenticated_session_id = $scope.authenticated_session_id AND access_space_id = $scope.access_space_id
        AND workspace_id = $workspace LIMIT 2;
    RETURN array::len($rows) = 1 AND $rows[0].record_json = $frame.current_consumption_body_json
        AND fn::wp012_promotion_identity($rows[0])
        AND fn::wp012_promotion_current_body(encoding::json::decode($rows[0].record_json), false);
};"#),
    ),
    (
        "DEFINE FUNCTION OVERWRITE fn::wp012_promotion_identity(",
        Inverse::Previous(r#"DEFINE FUNCTION OVERWRITE fn::wp012_promotion_identity($row: object) {
    LET $scope = { owner_account_id: $row.owner_account_id, actor_principal_id: $row.actor_principal_id,
        authenticated_session_id: $row.authenticated_session_id, access_space_id: $row.access_space_id, workspace_id: $row.workspace_id };
    IF $row.record_kind IN ['role_evidence', 'validator_designation'] { RETURN fn::wp012_model_lane_role_record_identity($row, $scope); };
    LET $record = encoding::json::decode($row.record_json);
    IF $row.record_kind = 'role_evidence_consumption' AND $record.schema_id = 'handshake.role-evidence-consumption@1' {
        RETURN fn::wp012_model_lane_role_consumption_identity($row);
    };
    IF $row.record_kind NOT IN ['role_evidence_consumption', 'promotion_decision'] { RETURN fn::wp012_model_lane_canonical_record_identity($row); };
    LET $event = SELECT * FROM ONLY $row.event_ledger_event_id;
    LET $key = crypto::sha256(string::join(['handshake.model-lane.authority.v1', $row.record_kind, $row.aggregate_id,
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
};"#),
    ),
    (
        "DEFINE FUNCTION OVERWRITE fn::wp012_promotion_receipt(",
        Inverse::Previous(r#"DEFINE FUNCTION OVERWRITE fn::wp012_promotion_receipt($row: object, $write: bool) {
    IF !$write AND $row.aggregate_type = 'run' AND $row.event_type = 'MODEL_LANE_AUTHORITY_REPLACED' { RETURN fn::wp012_run_attachment_receipt($row, false); };
    IF !fn::wp012_promotion_ledger_identity($row) { RETURN false; };
    LET $decoded = encoding::json::decode($row.payload.event_payload_json);
    LET $raw = IF $row.aggregate_type IN ['role_evidence', 'validator_designation', 'role_evidence_consumption'] {
        $row.payload.event_payload_json } ELSE { encoding::json::encode($decoded.record) };
    IF $row.aggregate_type NOT IN ['role_evidence', 'validator_designation', 'role_evidence_consumption']
        AND ($decoded.dexterity_kernel != 'Dexterity' OR $decoded.owner_account_id != $row.owner_account_id
            OR $decoded.actor_principal_id != $row.actor_principal_id
            OR $decoded.authenticated_session_id != $row.authenticated_session_id
            OR $decoded.access_space_id != $row.access_space_id OR $decoded.workspace_id != $row.workspace_id) { RETURN false; };
    LET $candidate = object::extend($row, { record_kind: $row.aggregate_type, aggregate_id: $row.aggregate_id,
        run_id: $row.kernel_task_run_id, record_json: $raw, event_id: $row.event_id,
        idempotency_key: IF $row.aggregate_type = 'promotion_decision' { $decoded.record.idempotency_key } ELSE IF $row.aggregate_type = 'role_evidence_consumption' { <string>$decoded.operation_id } ELSE { $row.idempotency_key } });
    IF !fn::wp012_promotion_source_access($candidate, $write) { RETURN false; };
    IF !$write { RETURN true; };
    RETURN $row.authority_resource_id = $wp012_promotion_original.creator.resource_id
        AND $row.authority_grant_id = $wp012_promotion_original.creator.grant_id
        AND $row.authority_session_id = $wp012_promotion_original.creator.session_id
        AND IF $row.aggregate_type = 'role_evidence_consumption' {
            $row.event_id = $wp012_promotion_original.current_consumption_event_id
                AND $row.payload.event_payload_json = $wp012_promotion_original.current_consumption_body_json
                AND $row.aggregate_id = $wp012_promotion_original.operation_id
                AND $row.session_run_id = $decoded.run.run_id
        } ELSE { $row.aggregate_type = 'promotion_decision'
            AND $decoded.promotion_consumption_event_id = $wp012_promotion_original.current_consumption_event_id
            AND $decoded.promotion_consumption_operation_id = $wp012_promotion_original.operation_id };
};"#),
    ),
    (
        "DEFINE FUNCTION OVERWRITE fn::wp012_promotion_selected_read(",
        Inverse::Previous(r#"DEFINE FUNCTION OVERWRITE fn::wp012_promotion_selected_read($row: object) {
    LET $origin = $wp012_routing_original;
    RETURN $wp012_original_purpose = 'promotion_decision_read' AND $wp012_original_action = 'read'
        AND $wp012_original_capability = 'fs.read' AND $origin.action = 'read' AND $origin.capability_id = 'fs.read'
        AND $origin.execution_id = '' AND $origin.run_id != '' AND $origin.run_id = $row.run_id
        AND fn::wp012_routing_original($row);
};"#),
    ),
    (
        "DEFINE FUNCTION OVERWRITE fn::wp012_promotion_durable_decision(",
        Inverse::Previous(r#"DEFINE FUNCTION OVERWRITE fn::wp012_promotion_durable_decision($row: object, $payload: object, $decision_event: object) {
    LET $record = encoding::json::decode($row.record_json);
    LET $operation = $payload.promotion_consumption_operation_id;
    LET $event = $payload.promotion_consumption_event_id;
    IF !type::is_string($operation) OR !string::is_uuid($operation) OR !type::is_string($event) { RETURN false; };
    LET $key = crypto::sha256(string::join(['handshake.model-lane.authority.v1', 'role_evidence_consumption', $operation,
        $row.owner_account_id, $row.actor_principal_id, $row.authenticated_session_id, $row.access_space_id, $row.workspace_id], '\u0000'));
    IF $event != 'evt-' + $key { RETURN false; };
    LET $rows = SELECT * FROM type::record('model_lane_authority', $key);
    IF array::len($rows) != 1 OR $rows[0].event_id != $event
        OR !fn::wp012_promotion_durable_body($rows[0]) OR !fn::wp012_promotion_identity($rows[0]) { RETURN false; };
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
};"#),
    ),
    (
        "DEFINE FUNCTION OVERWRITE fn::wp012_promotion_public_record(",
        Inverse::Previous(r#"DEFINE FUNCTION OVERWRITE fn::wp012_promotion_public_record($row: object) {
    IF !fn::wp012_promotion_selected_read($row) { RETURN false; };
    IF $row.record_kind = 'role_evidence_consumption' { RETURN fn::wp012_promotion_durable_body($row); };
    IF $row.record_kind != 'promotion_decision' { RETURN false; };
    LET $event = SELECT * FROM ONLY $row.event_ledger_event_id;
    RETURN fn::wp012_promotion_durable_decision($row, encoding::json::decode($event.payload.event_payload_json), $event);
};"#),
    ),
    (
        "DEFINE FUNCTION OVERWRITE fn::wp012_promotion_public_receipt(",
        Inverse::Previous(r#"DEFINE FUNCTION OVERWRITE fn::wp012_promotion_public_receipt($row: object) {
    IF !fn::wp012_promotion_ledger_identity($row) { RETURN false; };
    LET $payload = encoding::json::decode($row.payload.event_payload_json);
    LET $body = IF $row.aggregate_type = 'role_evidence_consumption' { $payload } ELSE { $payload.record };
    LET $candidate = object::extend($row, { record_kind: $row.aggregate_type, run_id: $row.kernel_task_run_id,
        record_json: encoding::json::encode($body), idempotency_key: IF $row.aggregate_type = 'role_evidence_consumption' {
            <string>$body.operation_id } ELSE { $body.idempotency_key } });
    IF !fn::wp012_promotion_selected_read($candidate) { RETURN false; };
    RETURN IF $row.aggregate_type = 'role_evidence_consumption' {
        fn::wp012_promotion_durable_body($candidate)
    } ELSE { $row.aggregate_type = 'promotion_decision' AND fn::wp012_promotion_durable_decision($candidate, $payload, $row) };
};"#),
    ),
    (
        "DEFINE FUNCTION OVERWRITE fn::wp012_routing_ack_read_source(",
        Inverse::Previous(r#"DEFINE FUNCTION OVERWRITE fn::wp012_routing_ack_read_source($row: object, $selected_execution: string, $selected_stage: string) {
    LET $origin = $wp012_routing_original;
    IF $wp012_original_purpose != 'source_read' OR $wp012_original_action != 'read'
        OR $wp012_original_capability != 'fs.read' OR $origin.action != 'read' OR $origin.capability_id != 'fs.read'
        OR $origin.execution_id = '' OR $origin.execution_id != $selected_execution
        OR !fn::wp012_routing_original($row) OR $row.record_kind != 'role_evidence' { RETURN false; };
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
    LET $messages = SELECT record_json FROM model_lane_authority WHERE record_kind = 'message'
        AND aggregate_id = $stage.output_message_ref AND run_id = $row.run_id
        AND owner_account_id = $row.owner_account_id AND actor_principal_id = $row.actor_principal_id
        AND authenticated_session_id = $row.authenticated_session_id AND access_space_id = $row.access_space_id
        AND workspace_id = $row.workspace_id LIMIT 2;
    IF array::len($messages) != 1 { RETURN false; };
    LET $message = encoding::json::decode($messages[0].record_json).inner;
    IF !fn::wp012_routing_response_message($message, $stage, $execution)
        OR $message.payload_ref != $stage.output_ref OR $message.payload_sha256 != $stage.output_sha256 { RETURN false; };
    LET $artifacts = SELECT record_json FROM model_lane_authority WHERE record_kind = 'context_artifact' AND run_id = $row.run_id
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
};"#),
    ),
    (
        "DEFINE FUNCTION OVERWRITE fn::wp012_routing_ack_receipt_read(",
        Inverse::Previous(r#"DEFINE FUNCTION OVERWRITE fn::wp012_routing_ack_receipt_read($row: object, $selected_execution: string, $selected_stage: string) {
    IF !fn::wp012_routing_ack_read_source($row, $selected_execution, $selected_stage) { RETURN false; };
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
};"#),
    ),
    (
        "DEFINE FUNCTION OVERWRITE fn::wp012_routing_ack_read_receipt(",
        Inverse::Previous(r#"DEFINE FUNCTION OVERWRITE fn::wp012_routing_ack_read_receipt($row: object) {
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
    RETURN fn::wp012_routing_ack_read_source($candidate, $execution_id, $stage_id)
        AND $row.aggregate_id = $record.body.action.action_id AND $record.event.event_id = $row.event_id
        AND $record.event.event_seq = $row.event_sequence AND $record.event.transaction_seq = $row.event_sequence
        AND $record.event.stream_id = $row.session_run_id AND $row.session_run_id = 'role-authority:' + $record.body.run.run_id;
};"#),
    ),
    // DX-172-STRING-JOIN-01: array-first string::join returned only the separator in
    // SurrealDB 3.2.0; these declarations now use array::join.
    (
        "DEFINE FUNCTION OVERWRITE fn::wp012_model_lane_role_record_identity(",
        Inverse::Previous(r#"DEFINE FUNCTION OVERWRITE fn::wp012_model_lane_role_record_identity($row: object, $issuer: object) {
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
        OR record::id($row.id) != crypto::sha256(string::join([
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
};"#),
    ),
    (
        "DEFINE FUNCTION OVERWRITE fn::wp012_model_lane_role_consumption_identity(",
        Inverse::Previous(r#"DEFINE FUNCTION OVERWRITE fn::wp012_model_lane_role_consumption_identity($row: object) {
    IF $row.record_kind != 'role_evidence_consumption' { RETURN false; };
    LET $body = encoding::json::decode($row.record_json);
    LET $scope = $body.issuer_scope;
    LET $operation = <string>$body.operation_id;
    LET $key = crypto::sha256(string::join(['handshake.model-lane.authority.v1',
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
};"#),
    ),
    (
        "DEFINE FUNCTION OVERWRITE fn::wp012_model_lane_role_source_identity(",
        Inverse::Previous(r#"DEFINE FUNCTION OVERWRITE fn::wp012_model_lane_role_source_identity($row: object) {
    IF $row.record_kind NOT IN ['context_artifact', 'message', 'lane']
        OR !type::is_string($row.aggregate_id) OR string::trim($row.aggregate_id) = ''
        OR !type::is_string($row.run_id) OR string::trim($row.run_id) = ''
        OR !type::is_string($row.idempotency_key) OR string::trim($row.idempotency_key) = '' { RETURN false; };
    LET $key = crypto::sha256(string::join([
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
};"#),
    ),
    (
        "DEFINE FUNCTION OVERWRITE fn::wp012_model_lane_crdt_lease_identity(",
        Inverse::Previous(r#"DEFINE FUNCTION OVERWRITE fn::wp012_model_lane_crdt_lease_identity($row: object) {
    LET $key = crypto::sha256(string::join(['handshake.model-lane.authority.v1', 'crdt_lease', $row.lease_id,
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
        AND $first.actor_kind = $row.actor_kind AND $last.actor_kind = $row.actor_kind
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
};"#),
    ),
    (
        "DEFINE FIELD OVERWRITE active_scope_key ON knowledge_crdt_agent_lane_leases ",
        Inverse::Previous(r#"DEFINE FIELD OVERWRITE active_scope_key ON knowledge_crdt_agent_lane_leases TYPE string
    VALUE IF $this.owner_account_id = NONE AND $this.actor_principal_id = NONE AND $this.authenticated_session_id = NONE AND $this.access_space_id = NONE AND $this.workspace_id = NONE {
        IF $this.released_at_utc = NONE { 'active:' + type::string($this.scope_kind) + ':' + $this.scope_id } ELSE { 'released:' + $this.lease_id }
    } ELSE IF $this.released_at_utc = NONE AND $this.expired_at_utc = NONE {
        crypto::sha256(string::join(['handshake.model-lane.crdt-lease.active.v1', $this.owner_account_id,
            $this.actor_principal_id, $this.authenticated_session_id, $this.access_space_id, $this.workspace_id,
            $this.scope_kind, $this.scope_id], '\u0000'))
    } ELSE {
        crypto::sha256(string::join(['handshake.model-lane.crdt-lease.closed.v1', $this.owner_account_id,
            $this.actor_principal_id, $this.authenticated_session_id, $this.access_space_id, $this.workspace_id,
            $this.lease_id], '\u0000'))
    };"#),
    ),
    (
        "DEFINE FUNCTION OVERWRITE fn::wp012_model_lane_promotion_identity(",
        Inverse::Previous(r#"DEFINE FUNCTION OVERWRITE fn::wp012_model_lane_promotion_identity($row: object) {
    LET $requested = $row.promotion_requested_event_id;
    LET $accepted = $row.promotion_accepted_event_id;
    IF $requested = NONE OR $accepted = NONE OR $requested = $accepted
        OR $row.applied_event_id = NONE OR $row.applied_update_id = NONE
        OR $row.last_transition_event_id != $accepted OR $requested.causation_id != NONE
        OR $accepted.causation_id != record::id($requested)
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
};"#),
    ),
    (
        "DEFINE FUNCTION OVERWRITE fn::wp012_model_lane_proposal_identity(",
        Inverse::Previous(r#"DEFINE FUNCTION OVERWRITE fn::wp012_model_lane_proposal_identity($row: object) {
    LET $key = crypto::sha256(string::join(['handshake.model-lane.authority.v1', 'crdt_proposal', $row.proposal_id,
        $row.owner_account_id, $row.actor_principal_id, $row.authenticated_session_id,
        $row.access_space_id, $row.workspace_id], '\u0000'));
    LET $first = $row.recorded_event_id;
    IF record::id($row.id) != $key OR $first = NONE
        OR $first.source_component != 'model_lane_crdt' OR $first.aggregate_type != 'knowledge_crdt_ai_edit_proposal'
        OR $first.aggregate_id != $row.proposal_id OR $first.event_type != 'AI_EDIT_PROPOSAL_RECORDED'
        OR $first.owner_account_id != $row.owner_account_id OR $first.actor_principal_id != $row.actor_principal_id
        OR $first.authenticated_session_id != $row.authenticated_session_id OR $first.access_space_id != $row.access_space_id
        OR $first.workspace_id != $row.workspace_id OR $first.actor_id != $row.actor_id OR $first.actor_kind != $row.actor_kind
        OR $first.session_run_id != $row.session_id OR $first.correlation_id != $row.correlation_id
        OR $first.payload.proposal_id != $row.proposal_id OR $first.payload.document_id != $row.document_id
        OR $first.payload.crdt_document_id != $row.crdt_document_id OR $first.payload.base_update_seq != $row.base_update_seq
        OR $first.payload.base_state_vector != $row.base_state_vector OR $first.payload.proposed_diff != $row.proposed_diff
        OR $first.payload.diff_sha256 != $row.diff_sha256 OR $first.payload.source_span_citations != $row.source_span_citations
        OR $first.payload.lease_id != $row.lease_id.lease_id
        OR crypto::sha256(encoding::json::encode($first.payload)) != $first.payload_hash
        OR !fn::wp012_model_lane_crdt_lease_identity($row.lease_id) { RETURN false; };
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
        AND $apply.actor_id = $row.actor_id AND $apply.actor_kind = $row.actor_kind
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
};"#),
    ),
];

const CLOUD_MODEL_LANE_DECLARATIONS: &[(&str, Inverse)] = &[
    (
        "DEFINE FUNCTION OVERWRITE fn::wp012_cloud_schema_access(",
        Inverse::Previous(r#"DEFINE FUNCTION OVERWRITE fn::wp012_cloud_schema_access() {
    LET $scope = { owner_account_id: record::id($auth.account_id), actor_principal_id: record::id($auth.principal_id), authenticated_session_id: record::id($auth.id), access_space_id: record::id($auth.access_space_id), workspace_id: $wp012_original_workspace };
    RETURN fn::wp012_model_lane_original_operation($scope)
        AND (($wp012_original_action = 'read' AND $wp012_original_purpose = 'source_read')
            OR ($wp012_original_action = 'create' AND $wp012_original_purpose IN ['cloud_projection_plan', 'cloud_consent_receipt', 'cloud_run', 'cloud_lane', 'cloud_consent_denial']));
};"#),
    ),
    (
        "DEFINE FUNCTION OVERWRITE fn::wp012_cloud_source_access(",
        Inverse::Previous(r#"DEFINE FUNCTION OVERWRITE fn::wp012_cloud_source_access($row: object) {
    IF $row.kind NOT IN ['projection_plan', 'consent_receipt', 'cloud_run', 'cloud_lane', 'consent_denial']
        OR !fn::wp012_model_lane_original_operation($row) { RETURN false; };
    RETURN ($wp012_original_action = 'read' AND $wp012_original_purpose = 'source_read')
        OR ($wp012_original_action = 'create' AND $wp012_original_purpose IN ['cloud_projection_plan', 'cloud_consent_receipt', 'cloud_run', 'cloud_lane', 'cloud_consent_denial']);
};"#),
    ),
    (
        "DEFINE FUNCTION OVERWRITE fn::wp012_cloud_receipt_create(",
        Inverse::Previous(r#"DEFINE FUNCTION OVERWRITE fn::wp012_cloud_receipt_create($row: object) {
    LET $scoped = object::extend($row, { kind: $row.aggregate_kind });
    IF !fn::wp012_cloud_source_access($scoped)
        OR $wp012_original_action != 'create' OR ($row.aggregate_kind = 'consent_denial' AND $wp012_original_purpose != 'cloud_consent_denial') OR ($row.aggregate_kind = 'projection_plan' AND $wp012_original_purpose != 'cloud_projection_plan') OR ($row.aggregate_kind = 'consent_receipt' AND $wp012_original_purpose != 'cloud_consent_receipt') OR ($row.aggregate_kind IN ['cloud_run', 'cloud_lane'] AND $row.aggregate_kind != $wp012_original_purpose)
        OR !fn::wp012_context_coordination_fence($row, 'workspace', $row.workspace_id)
        OR $row.authority_resource_id != type::record('protected_resources', $wp012_original_resource)
        OR $row.authority_grant_id != type::record('resource_grants', $wp012_original_grant)
        OR $row.authority_session_id != $auth.id OR $row.authority_action != $wp012_original_action
        OR $row.authority_capability_id != $wp012_original_capability OR $row.authority_purpose != $wp012_original_purpose
        OR $row.event_id != record::id($row.id) OR $row.event_seq <= 0
        OR $row.payload_hash != crypto::sha256($row.payload_json)
        OR $row.allocation.event_seq != $row.event_seq OR $row.allocation.payload_json != $row.payload_json
        OR $row.allocation.payload_hash != $row.payload_hash { RETURN false; };
    LET $payload = encoding::json::decode($row.payload_json);
    LET $record = $payload.record;
    RETURN type::is_object($record) AND $payload.dexterity_kernel = 'Dexterity'
        AND $record.run_id = $row.run_id AND $record.event_ledger_event_id = $row.event_id
        AND $record.event_ledger_seq = $row.event_seq
        AND ($row.aggregate_kind NOT IN ['projection_plan', 'consent_receipt'] OR ($record.event_stream_version = $row.event_seq AND $record.transaction_seq = $row.event_seq))
        AND $record.event_ledger_stream_id = $row.event_ledger_stream_id
        AND (($row.aggregate_kind = 'projection_plan' AND $record.projection_plan_id = $row.aggregate_id AND $payload.schema_id = 'hsk.model_lane_cloud_projection_plan@2')
            OR ($row.aggregate_kind = 'consent_receipt' AND $record.consent_receipt_id = $row.aggregate_id AND $payload.schema_id = 'hsk.model_lane_cloud_consent_receipt@2')
            OR ($row.aggregate_kind = 'cloud_run' AND $record.run_id = $row.aggregate_id AND $payload.schema_id = 'hsk.model_lane_run@1')
            OR ($row.aggregate_kind = 'cloud_lane' AND $record.lane_id = $row.aggregate_id AND $payload.schema_id = 'hsk.model_lane@1')
            OR ($row.aggregate_kind = 'consent_denial' AND $record.lane_id = $row.aggregate_id AND $payload.schema_id = 'hsk.model_lane_cloud_consent_denial@1' AND $record.provider_call_attempted = false AND $record.partial_authority_state_created = false));
};"#),
    ),
    (
        "DEFINE FUNCTION OVERWRITE fn::wp012_cloud_authority_create(",
        Inverse::Previous(r#"DEFINE FUNCTION OVERWRITE fn::wp012_cloud_authority_create($row: object) {
    IF !fn::wp012_cloud_source_access($row) OR $wp012_original_action != 'create'
        OR ($row.kind = 'consent_denial' AND $wp012_original_purpose != 'cloud_consent_denial') OR ($row.kind = 'projection_plan' AND $wp012_original_purpose != 'cloud_projection_plan') OR ($row.kind = 'consent_receipt' AND $wp012_original_purpose != 'cloud_consent_receipt') OR ($row.kind IN ['cloud_run', 'cloud_lane'] AND $row.kind != $wp012_original_purpose)
        OR !fn::wp012_context_coordination_fence($row, 'workspace', $row.workspace_id) { RETURN false; };
    LET $key = crypto::sha256(string::join(['handshake.model-lane.cloud-authority.v1', $row.kind, $row.idempotency_key, $row.owner_account_id, $row.actor_principal_id, $row.authenticated_session_id, $row.access_space_id, $row.workspace_id], '\u0000'));
    IF record::id($row.id) != $key { RETURN false; };
    LET $ledger = (SELECT * FROM ONLY $row.receipt_id);
    LET $record = encoding::json::decode($row.record_json);
    RETURN $ledger != NONE AND $row.event_id = $ledger.event_id AND $row.event_seq = $ledger.event_seq
        AND $row.kind = $ledger.aggregate_kind AND $row.aggregate_id = $ledger.aggregate_id AND $row.run_id = $ledger.run_id
        AND $row.event_payload_json = $ledger.payload_json AND $ledger.payload_hash = crypto::sha256($ledger.payload_json)
        AND fn::wp012_cloud_record_identity($row, $record) AND $record = encoding::json::decode($ledger.payload_json).record
        AND (($row.kind = 'cloud_lane' AND $row.idempotency_key = string::concat('model-lane:', $record.run_id, ':', $record.lane_id))
            OR ($row.kind != 'cloud_lane' AND $row.idempotency_key = $record.idempotency_key))
        AND $row.owner_account_id = $ledger.owner_account_id AND $row.actor_principal_id = $ledger.actor_principal_id
        AND $row.authenticated_session_id = $ledger.authenticated_session_id AND $row.access_space_id = $ledger.access_space_id
        AND $row.workspace_id = $ledger.workspace_id AND $row.authority_resource_id = $ledger.authority_resource_id
        AND $row.authority_grant_id = $ledger.authority_grant_id AND $row.authority_session_id = $ledger.authority_session_id
        AND $row.authority_action = $ledger.authority_action AND $row.authority_capability_id = $ledger.authority_capability_id
        AND $row.authority_purpose = $ledger.authority_purpose;
};"#),
    ),
    (
        "DEFINE FUNCTION OVERWRITE fn::wp012_cloud_record_identity(",
        Inverse::Previous(r#"DEFINE FUNCTION OVERWRITE fn::wp012_cloud_record_identity($row: object, $record: object) {
    IF $record.run_id != $row.run_id OR $record.event_ledger_event_id != $row.event_id
        OR $record.event_ledger_seq != $row.event_seq OR string::trim($record.event_ledger_stream_id) = ''
        OR ($row.kind IN ['projection_plan', 'consent_receipt'] AND ($record.event_stream_version != $row.event_seq OR $record.transaction_seq != $row.event_seq)) { RETURN false; };
    // The pinned canonical consent_scope/target_bindings algorithm returns None.
    // Its derived field is omitted by serde; a supplied derived hash is noncanonical.
    IF $row.kind IN ['projection_plan', 'consent_receipt'] AND $record.target_bindings_hash != NONE { RETURN false; };
    IF $row.kind = 'projection_plan' {
        LET $body = object::from_entries(array::filter(object::entries($record), |$entry| $entry[0] NOT IN ['event_ledger_event_id', 'event_ledger_seq', 'event_stream_version', 'transaction_seq', 'target_bindings_hash', 'projection_plan_hash']));
        RETURN $record.projection_plan_id = $row.aggregate_id AND $row.projection_plan_id = $row.aggregate_id
            AND $record.status = 'active' AND fn::wp012_cloud_attribution($record.export_delegation.source_scope, $row)
            AND $record.projection_plan_hash = crypto::sha256(encoding::json::encode($body));
    };
    IF $row.kind = 'consent_receipt' {
        LET $body = object::from_entries(array::filter(object::entries($record), |$entry| $entry[0] NOT IN ['event_ledger_event_id', 'event_ledger_seq', 'event_stream_version', 'transaction_seq', 'target_bindings_hash', 'consent_receipt_hash']));
        LET $plans = SELECT * FROM model_lane_cloud_authority WHERE kind = 'projection_plan' AND aggregate_id = $record.projection_plan_id
            AND owner_account_id = $row.owner_account_id AND actor_principal_id = $row.actor_principal_id
            AND authenticated_session_id = $row.authenticated_session_id AND access_space_id = $row.access_space_id AND workspace_id = $row.workspace_id;
        IF array::len($plans) != 1 { RETURN false; };
        LET $plan = encoding::json::decode($plans[0].record_json);
        RETURN $record.consent_receipt_id = $row.aggregate_id AND $row.consent_receipt_id = $row.aggregate_id
            AND $row.projection_plan_id = $record.projection_plan_id AND $record.approved = true AND $record.status = 'approved'
            AND fn::wp012_cloud_attribution($record.approver, $row)
            AND $record.consent_receipt_hash = crypto::sha256(encoding::json::encode($body))
            AND $record.projection_plan_hash = $plan.projection_plan_hash AND $record.run_id = $plan.run_id
            AND $record.lane_id = $plan.lane_id AND $record.model_session_id = $plan.model_session_id
            AND $record.provider_kind = $plan.provider_kind AND $record.requested_model_id = $plan.requested_model_id
            AND $record.scope_hash = $plan.scope_hash AND $record.consent_scope = $plan.consent_scope
            AND $record.target_bindings = $plan.target_bindings AND $record.export_posture = $plan.export_posture
            AND $record.retention_policy = $plan.retention_policy AND $record.fan_out_targets = $plan.fan_out_targets
            AND type::datetime($record.valid_from_utc) <= time::now() AND type::datetime($record.valid_until_utc) > time::now();
    };
    IF $row.kind IN ['cloud_run', 'cloud_lane'] {
        LET $consents = SELECT * FROM model_lane_cloud_authority WHERE kind = 'consent_receipt' AND aggregate_id = $record.consent_receipt_ref
            AND owner_account_id = $row.owner_account_id AND actor_principal_id = $row.actor_principal_id
            AND authenticated_session_id = $row.authenticated_session_id AND access_space_id = $row.access_space_id AND workspace_id = $row.workspace_id;
        IF array::len($consents) != 1 { RETURN false; };
        LET $consent = encoding::json::decode($consents[0].record_json);
        IF $consent.run_id != $record.run_id OR $consent.projection_plan_id != $record.projection_plan_ref
            OR $row.projection_plan_id != $record.projection_plan_ref OR $row.consent_receipt_id != $record.consent_receipt_ref { RETURN false; };
        IF $row.kind = 'cloud_run' { RETURN $record.run_id = $row.aggregate_id AND $consent.lane_id IN $record.lane_ids; };
        RETURN $record.lane_id = $row.aggregate_id AND (($consent.consent_scope = 'single_lane'
            AND $record.lane_id = $consent.lane_id AND $record.model_session_id = $consent.model_session_id
            AND $record.provider_kind = $consent.provider_kind AND $record.model_id = $consent.requested_model_id)
            OR ($consent.consent_scope != 'single_lane' AND array::len(array::filter($consent.target_bindings, |$target|
                $target.lane_id = $record.lane_id AND $target.model_session_id = $record.model_session_id
                AND $target.provider_kind = $record.provider_kind AND $target.requested_model_id = $record.model_id
                AND $target.capability_snapshot_ref = $record.effective_capability_snapshot_ref
                AND $target.provider_endpoint_ref = $record.adapter_id)) = 1));
    };
    RETURN $row.kind = 'consent_denial' AND $record.lane_id = $row.aggregate_id
        AND $record.provider_call_attempted = false AND $record.partial_authority_state_created = false;
};"#),
    ),
    (
        "DEFINE FIELD OVERWRITE allocation ON model_lane_cloud_event_ledger ",
        Inverse::Previous(r#"DEFINE FIELD OVERWRITE allocation ON model_lane_cloud_event_ledger TYPE object FLEXIBLE VALUE {
    IF $input != NONE { THROW 'HSK-CLOUD-CALLER-ALLOCATION-DENIED'; };
    LET $prepared = encoding::json::decode($this.payload_json);
    LET $record = $prepared.record;
    IF !type::is_object($record) OR $record.event_ledger_event_id != NONE OR $record.event_ledger_seq != NONE
        OR $record.event_stream_version != NONE OR $record.transaction_seq != NONE { THROW 'HSK-CLOUD-CALLER-METADATA-DENIED'; };
    LET $seq = sequence::nextval('kernel_event_sequence');
    LET $metadata = object::extend({ event_ledger_event_id: record::id($this.id), event_ledger_seq: $seq },
        IF $this.aggregate_kind IN ['projection_plan', 'consent_receipt'] { { event_stream_version: $seq, transaction_seq: $seq } } ELSE { {} });
    LET $payload = encoding::json::encode(object::extend($prepared, { record: object::extend($record, $metadata) }));
    RETURN { event_seq: $seq, payload_json: $payload, payload_hash: crypto::sha256($payload) };
} PERMISSIONS FOR select NONE;"#),
    ),
    // DX-172-FN-ISOLATED-VARS-01: SurrealDB 3.2.0 isolates custom-function bodies on the compute
    // path, so these declarations pass formerly ambient query bindings as explicit
    // trailing `any` parameters. Each inverse is the unchanged revision 171 text.
    (
        "DEFINE TABLE OVERWRITE model_lane_cloud_authority ",
        Inverse::Previous(r#"DEFINE TABLE OVERWRITE model_lane_cloud_authority SCHEMAFULL
    PERMISSIONS FOR select WHERE fn::wp012_cloud_authority_read($this)
    FOR create WHERE fn::wp012_cloud_authority_create($this)
    FOR update, delete NONE;"#),
    ),
    (
        "DEFINE TABLE OVERWRITE model_lane_cloud_event_ledger ",
        Inverse::Previous(r#"DEFINE TABLE OVERWRITE model_lane_cloud_event_ledger SCHEMAFULL
    PERMISSIONS FOR select WHERE fn::wp012_cloud_source_access(object::extend($this, { kind: $this.aggregate_kind }))
        OR fn::wp012_cloud_checkpoint_dependency_read(object::extend($this, { kind: $this.aggregate_kind }))
    FOR create WHERE fn::wp012_cloud_receipt_create($this)
    FOR update, delete NONE;"#),
    ),
    (
        "DEFINE FUNCTION OVERWRITE fn::wp012_cloud_checkpoint_dependency_read(",
        Inverse::Previous(r#"DEFINE FUNCTION OVERWRITE fn::wp012_cloud_checkpoint_dependency_read($row: object) {
    IF $row.kind != 'consent_denial' OR !fn::wp012_model_lane_original_operation($row)
        OR $wp012_original_subject_kind != 'workspace' { RETURN false; };
    IF !(($wp012_original_purpose = 'recovery_checkpoint_record' AND $wp012_original_action = 'create')
        OR ($wp012_original_purpose = 'recovery_execute' AND $wp012_original_action = 'update'
            AND $wp012_original_capability = 'model_lane.recovery.execute')) { RETURN false; };
    IF $wp012_original_purpose = 'recovery_checkpoint_record'
        AND type::is_int($expected_last_event_seq) AND $row.event_seq > $expected_last_event_seq {
        RETURN false;
    };
    IF !fn::wp012_context_coordination_fence($row, 'workspace', $row.workspace_id)
        OR !fn::wp012_context_coordination_fence($row, 'run', $row.run_id)
        OR !fn::wp012_context_coordination_fence($row, 'lane', $row.aggregate_id) {
        THROW 'HSK-CLOUD-CHECKPOINT-PROVENANCE-UNVERIFIABLE';
    };
    LET $lanes = SELECT * FROM model_lane_authority WHERE record_kind = 'lane'
        AND aggregate_id = $row.aggregate_id AND run_id = $row.run_id
        AND owner_account_id = $row.owner_account_id AND actor_principal_id = $row.actor_principal_id
        AND authenticated_session_id = $row.authenticated_session_id AND access_space_id = $row.access_space_id
        AND workspace_id = $row.workspace_id;
    IF array::len($lanes) != 1 { THROW 'HSK-CLOUD-CHECKPOINT-PROVENANCE-UNVERIFIABLE'; };
    LET $lane = encoding::json::decode($lanes[0].record_json);
    IF (type::is_string($lane.document_id) AND !fn::mt120_document_access($lane.document_id, $row.workspace_id, 'read', 'fs.read'))
        OR ($lane.crdt_authority_binding != NONE AND $lane.crdt_authority_binding != NULL
            AND ($lane.crdt_authority_binding.workspace_id != $row.workspace_id
                OR !fn::mt120_document_access($lane.crdt_authority_binding.document_id, $row.workspace_id, 'read', 'fs.read'))) {
        THROW 'HSK-CLOUD-CHECKPOINT-PROVENANCE-UNVERIFIABLE';
    };
    RETURN true;
};"#),
    ),
    (
        "DEFINE FUNCTION OVERWRITE fn::wp012_cloud_checkpoint_denial_membership(",
        Inverse::Previous(r#"DEFINE FUNCTION OVERWRITE fn::wp012_cloud_checkpoint_denial_membership(
    $run_id: string, $event_ledger_stream_id: string, $expected_last_event_seq: int, $checkpoint_id: string,
    $owner_account_id: string, $actor_principal_id: string, $authenticated_session_id: string,
    $access_space_id: string, $workspace_id: string
) {
    LET $scope = { owner_account_id: $owner_account_id, actor_principal_id: $actor_principal_id,
        authenticated_session_id: $authenticated_session_id, access_space_id: $access_space_id, workspace_id: $workspace_id };
    IF $wp012_original_subject_kind != 'workspace' OR $wp012_original_action != 'create'
        OR $wp012_original_purpose != 'recovery_checkpoint_record'
        OR !fn::wp012_model_lane_original_operation($scope) OR $expected_last_event_seq <= 0
        OR string::trim($run_id) = '' OR string::trim($event_ledger_stream_id) = '' OR string::trim($checkpoint_id) = ''
        OR !fn::wp012_context_coordination_fence($scope, 'workspace', $workspace_id)
        OR !fn::wp012_context_coordination_fence($scope, 'run', $run_id) {
        THROW 'HSK-CLOUD-CHECKPOINT-PROVENANCE-UNVERIFIABLE';
    };
    LET $ledgers = SELECT * FROM model_lane_cloud_event_ledger WHERE aggregate_kind = 'consent_denial'
        AND run_id = $run_id AND owner_account_id = $owner_account_id AND actor_principal_id = $actor_principal_id
        AND authenticated_session_id = $authenticated_session_id AND access_space_id = $access_space_id
        AND workspace_id = $workspace_id AND event_seq <= $expected_last_event_seq ORDER BY event_seq ASC, event_id ASC;
    LET $receipts = array::map($ledgers, |$ledger| {
        LET $candidate = object::extend($ledger, { kind: $ledger.aggregate_kind });
        IF !fn::wp012_cloud_checkpoint_dependency_read($candidate) {
            THROW 'HSK-CLOUD-CHECKPOINT-PROVENANCE-UNVERIFIABLE';
        };
        LET $payload = encoding::json::decode($ledger.payload_json);
        LET $record = $payload.record;
        IF $ledger.event_id != record::id($ledger.id) OR $ledger.event_seq <= 0
            OR $ledger.payload_hash != crypto::sha256($ledger.payload_json)
            OR $ledger.event_ledger_stream_id != $event_ledger_stream_id
            OR !type::is_object($record) OR $payload.dexterity_kernel != 'Dexterity'
            OR $payload.schema_id != 'hsk.model_lane_cloud_consent_denial@1'
            OR $record.run_id != $run_id OR $record.lane_id != $ledger.aggregate_id
            OR $record.event_ledger_stream_id != $event_ledger_stream_id
            OR $record.event_ledger_event_id != $ledger.event_id OR $record.event_ledger_seq != $ledger.event_seq
            OR $record.provider_call_attempted != false OR $record.partial_authority_state_created != false {
            THROW 'HSK-CLOUD-CHECKPOINT-PROVENANCE-UNVERIFIABLE';
        };
        LET $authorities = SELECT * FROM model_lane_cloud_authority WHERE kind = 'consent_denial'
            AND event_id = $ledger.event_id AND run_id = $run_id
            AND owner_account_id = $owner_account_id AND actor_principal_id = $actor_principal_id
            AND authenticated_session_id = $authenticated_session_id AND access_space_id = $access_space_id
            AND workspace_id = $workspace_id;
        IF array::len($authorities) != 1 { THROW 'HSK-CLOUD-CHECKPOINT-PROVENANCE-UNVERIFIABLE'; };
        LET $authority = $authorities[0];
        IF $authority.receipt_id != $ledger.id OR $authority.aggregate_id != $ledger.aggregate_id
            OR $authority.event_seq != $ledger.event_seq OR $authority.event_payload_json != $ledger.payload_json
            OR encoding::json::decode($authority.record_json) != $record
            OR !fn::wp012_cloud_authority_read($authority) {
            THROW 'HSK-CLOUD-CHECKPOINT-PROVENANCE-UNVERIFIABLE';
        };
        RETURN { event_id: $ledger.event_id, event_seq: $ledger.event_seq, payload_hash: $ledger.payload_hash,
            run_id: $run_id, lane_id: $ledger.aggregate_id, event_ledger_stream_id: $ledger.event_ledger_stream_id,
            owner_account_id: $owner_account_id, actor_principal_id: $actor_principal_id,
            authenticated_session_id: $authenticated_session_id, access_space_id: $access_space_id, workspace_id: $workspace_id };
    });
    IF array::len(array::distinct(array::map($receipts, |$receipt| $receipt.event_id))) != array::len($receipts) {
        THROW 'HSK-CLOUD-CHECKPOINT-PROVENANCE-UNVERIFIABLE';
    };
    RETURN { schema_version: 1, observation: 'checkpoint_prewrite', checkpoint_id: $checkpoint_id, run_id: $run_id,
        event_ledger_stream_id: $event_ledger_stream_id, last_event_ledger_seq: $expected_last_event_seq,
        owner_account_id: $owner_account_id, actor_principal_id: $actor_principal_id,
        authenticated_session_id: $authenticated_session_id, access_space_id: $access_space_id, workspace_id: $workspace_id,
        receipts: $receipts };
};"#),
    ),
    (
        "DEFINE FUNCTION OVERWRITE fn::wp012_cloud_authority_read(",
        Inverse::Previous(r#"DEFINE FUNCTION OVERWRITE fn::wp012_cloud_authority_read($row: object) {
    IF !(fn::wp012_cloud_source_access($row) OR fn::wp012_cloud_checkpoint_dependency_read($row)) { RETURN false; };
    LET $record = encoding::json::decode($row.record_json);
    LET $ledger = (SELECT * FROM ONLY $row.receipt_id);
    RETURN fn::wp012_cloud_record_identity($row, $record) AND $ledger != NONE
        AND $ledger.aggregate_kind = $row.kind AND $ledger.aggregate_id = $row.aggregate_id AND $ledger.run_id = $row.run_id
        AND $ledger.event_id = $row.event_id AND $ledger.event_seq = $row.event_seq
        AND $ledger.payload_json = $row.event_payload_json AND $ledger.payload_hash = crypto::sha256($ledger.payload_json)
        AND encoding::json::decode($ledger.payload_json).record = $record
        AND $ledger.owner_account_id = $row.owner_account_id AND $ledger.actor_principal_id = $row.actor_principal_id
        AND $ledger.authenticated_session_id = $row.authenticated_session_id AND $ledger.access_space_id = $row.access_space_id
        AND $ledger.workspace_id = $row.workspace_id;
};"#),
    ),
];

// DX-172-FN-ISOLATED-VARS-01: model registry declarations that now take explicit binding parameters.
const MODEL_REGISTRY_DECLARATIONS: &[(&str, Inverse)] = &[
    (
        "DEFINE FUNCTION OVERWRITE fn::wp012_model_registry_request(",
        Inverse::Previous(r#"DEFINE FUNCTION OVERWRITE fn::wp012_model_registry_request($scope: object, $write: bool) {
    IF !fn::wp012_exact_loom_scope($scope.owner_account_id, $scope.actor_principal_id,
            $scope.authenticated_session_id, $scope.access_space_id, $scope.workspace_id)
        OR $wp012_original_session != $scope.authenticated_session_id
        OR $wp012_original_workspace != $scope.workspace_id
        OR $wp012_original_grant = NONE { RETURN false; };
    LET $resource = type::record('protected_resources', $wp012_original_resource);
    LET $grant = type::record('resource_grants', $wp012_original_grant);
    LET $write_request = $wp012_original_capability = 'fs.write' AND $wp012_original_action IN ['create', 'update'];
    IF ($write AND !$write_request)
        OR (!$write AND !$write_request AND !($wp012_original_capability = 'fs.read' AND $wp012_original_action = 'read'))
        OR $resource.resource_kind != 'workspace' OR $resource.external_resource_id != $scope.workspace_id
        OR $resource.lifecycle_state != 'active' OR $resource.created_by_principal_id.status != 'enabled'
        OR $resource.owner_account_id != $auth.account_id OR $resource.access_space_id != $auth.access_space_id
        OR $grant.resource_id != $resource OR $grant.account_id != $auth.account_id
        OR $grant.principal_id != $auth.principal_id OR $grant.access_space_id != $auth.access_space_id
        OR $grant.status != 'active' OR $grant.revoked_at != NONE
        OR ($grant.expires_at != NONE AND $grant.expires_at <= time::now())
        OR $grant.delegation_chain != $auth.delegation_chain
        OR $grant.policy_version < $resource.policy_version OR $grant.policy_version > $auth.policy_version
        OR $wp012_original_action NOT IN $grant.actions OR $wp012_original_capability NOT IN $grant.capability_ids { RETURN false; };
    RETURN fn::mt109_ledger_access($resource, $auth.id, $wp012_original_capability, $wp012_original_action)
        AND fn::mt109_has_workspace_access($scope.workspace_id, $wp012_original_action, $wp012_original_capability);
};"#),
    ),
    (
        "DEFINE FUNCTION OVERWRITE fn::wp012_model_registry_active_payload(",
        Inverse::Previous(r#"DEFINE FUNCTION OVERWRITE fn::wp012_model_registry_active_payload($payload: object, $event: string, $validate_target: bool) {
    IF array::sort(object::keys($payload)) != ['access_space_id', 'action', 'actor_principal_id',
            'authenticated_session_id', 'mutation_fingerprint', 'owner_account_id', 'previous_artifact_sha256',
            'previous_selection_revision', 'purpose', 'reason', 'runtime_role', 'schema_id', 'selection_revision',
            'target_artifact_sha256', 'workspace_id']
        OR $payload.schema_id != 'hsk.model_runtime.active_selection_event@1'
        OR !(($payload.purpose = 'application/default' AND $payload.runtime_role = 'completion')
            OR ($payload.purpose = 'embeddings/default' AND $payload.runtime_role = 'embedding'))
        OR !type::is_int($payload.selection_revision) OR $payload.selection_revision < 1
        OR string::len($payload.target_artifact_sha256) != 64 OR string::len($payload.mutation_fingerprint) != 64
        OR !type::is_string($payload.reason) OR string::trim($payload.reason) = '' { RETURN false; };
    IF $validate_target {
        IF !fn::wp012_model_registry_request($payload, false) { RETURN false; };
        LET $targets = SELECT runtime_role, lifecycle_state FROM model_runtime_registry
            WHERE owner_account_id = $payload.owner_account_id AND actor_principal_id = $payload.actor_principal_id
            AND authenticated_session_id = $payload.authenticated_session_id AND access_space_id = $payload.access_space_id
            AND workspace_id = type::record('workspaces', $payload.workspace_id)
            AND artifact_sha256 = $payload.target_artifact_sha256 LIMIT 2;
        IF array::len($targets) != 1 OR $targets[0].lifecycle_state != 'active'
            OR $targets[0].runtime_role != $payload.runtime_role { RETURN false; };
    };
    RETURN IF $event = 'MODEL_RUNTIME_SELECTION_RECORDED' {
        $payload.action = 'active_default_initialized' AND $payload.selection_revision = 1
            AND $payload.previous_artifact_sha256 = NULL AND $payload.previous_selection_revision = NULL
    } ELSE {
        $event = 'MODEL_RUNTIME_SELECTION_REBOUND' AND $payload.action = 'active_default_changed'
            AND type::is_int($payload.previous_selection_revision) AND $payload.previous_selection_revision > 0
            AND $payload.selection_revision = $payload.previous_selection_revision + 1
            AND string::len($payload.previous_artifact_sha256) = 64
            AND $payload.previous_artifact_sha256 != $payload.target_artifact_sha256
    };
};"#),
    ),
    (
        "DEFINE FUNCTION OVERWRITE fn::wp012_model_registry_active_event(",
        Inverse::Previous(r#"DEFINE FUNCTION OVERWRITE fn::wp012_model_registry_active_event($event: object, $row: object) {
    RETURN $event.event_id = record::id($event.id)
        AND $event.kernel_task_run_id = 'MODELREG-ACTIVE-' + $event.payload.mutation_fingerprint
        AND $event.session_run_id = $row.authenticated_session_id
        AND $event.idempotency_key = 'model-runtime-active:' + $event.payload.mutation_fingerprint
        AND $event.event_version = 'kernel_event_v1' AND $event.source_component = 'model_runtime_registry'
        AND $event.aggregate_type = 'model_runtime_active_selection' AND $event.aggregate_id = $row.purpose
        AND $event.payload.purpose = $row.purpose AND $event.payload.runtime_role = $row.runtime_role
        AND $event.owner_account_id = $row.owner_account_id AND $event.actor_principal_id = $row.actor_principal_id
        AND $event.authenticated_session_id = $row.authenticated_session_id AND $event.access_space_id = $row.access_space_id
        AND $event.workspace_id = record::id($row.workspace_id)
        AND $event.payload.owner_account_id = $row.owner_account_id AND $event.payload.actor_principal_id = $row.actor_principal_id
        AND $event.payload.authenticated_session_id = $row.authenticated_session_id AND $event.payload.access_space_id = $row.access_space_id
        AND $event.payload.workspace_id = record::id($row.workspace_id)
        AND $event.actor_kind = $event.authority_session_id.principal_id.actor_kind
        AND $event.actor_id = $event.authority_session_id.principal_id.actor_id
        AND $event.authority_session_id = type::record('authenticated_sessions', $row.authenticated_session_id)
        AND $event.authority_resource_id.resource_kind = 'workspace'
        AND $event.authority_resource_id.external_resource_id = record::id($row.workspace_id)
        AND $event.authority_capability_id = 'fs.write' AND $event.authority_action IN ['create', 'update']
        AND $event.wsids = [record::id($row.workspace_id)]
        AND $event.payload_hash = crypto::sha256(encoding::json::encode($event.payload))
        AND fn::wp012_model_registry_active_payload($event.payload, $event.event_type, false);
};"#),
    ),
    (
        "DEFINE FUNCTION OVERWRITE fn::wp012_model_registry_active_row(",
        Inverse::Previous(r#"DEFINE FUNCTION OVERWRITE fn::wp012_model_registry_active_row($row: object) {
    LET $key = 'MRAS-' + crypto::sha256(string::join([$row.owner_account_id, $row.actor_principal_id,
        $row.authenticated_session_id, $row.access_space_id, record::id($row.workspace_id), $row.purpose], '\u0000'));
    LET $created = (SELECT * FROM ONLY $row.selection_created_event_id);
    LET $latest = (SELECT * FROM ONLY $row.selection_updated_event_id);
    RETURN $row.selection_id = $key AND record::id($row.id) = $key
        AND fn::wp012_model_registry_active_event($created, $row)
        AND fn::wp012_model_registry_active_event($latest, $row)
        AND fn::wp012_model_registry_active_payload($latest.payload, $latest.event_type, true)
        AND $created.event_type = 'MODEL_RUNTIME_SELECTION_RECORDED' AND $created.payload.selection_revision = 1
        AND $latest.payload.selection_revision = $row.selection_revision
        AND $latest.payload.target_artifact_sha256 = $row.artifact_sha256
        AND $latest.payload.mutation_fingerprint = $row.latest_mutation_fingerprint
        AND $row.selection_created_at_utc = $created.created_at AND $row.selection_updated_at_utc = $latest.created_at
        AND IF $row.selection_revision = 1 {
            $created.id = $latest.id AND $row.last_request_fingerprint = NONE
        } ELSE {
            $latest.event_type = 'MODEL_RUNTIME_SELECTION_REBOUND' AND $latest.correlation_id = record::id($created.id)
                AND $row.last_request_fingerprint = $row.latest_mutation_fingerprint
        };
};"#),
    ),
    ("DEFINE FUNCTION OVERWRITE fn::wp012_model_registry_prior_selection(", Inverse::Added),
    (
        "DEFINE FUNCTION OVERWRITE fn::wp012_model_registry_process_read(",
        Inverse::Previous(r#"DEFINE FUNCTION OVERWRITE fn::wp012_model_registry_process_read($row: object) {
    IF !(($wp012_original_action = 'read' AND $wp012_original_capability = 'fs.read')
            OR ($wp012_original_action = 'update' AND $wp012_original_capability = 'fs.write'
                AND $auth.principal_id.actor_kind = 'operator'))
        OR !fn::wp012_model_registry_request($row, false)
        OR $row.process_uuid = NONE OR record::id($row.id) != <string>$row.process_uuid
        OR string::len($row.model_artifact_sha256) != 64
        OR $row.owner_runtime_instance_id = NONE OR string::trim($row.owner_host_scope_id) = ''
        OR string::trim($row.owner_lease_schema_id) = '' OR string::trim($row.owner_lease_protocol) = ''
        OR string::trim($row.owner_lease_address) = '' OR $row.owner_lease_port < 1 OR $row.owner_lease_port > 65535
        OR $row.metadata.owner_account_id != $row.owner_account_id
        OR $row.metadata.actor_principal_id != $row.actor_principal_id
        OR $row.metadata.authenticated_session_id != $row.authenticated_session_id
        OR $row.metadata.access_space_id != $row.access_space_id OR $row.metadata.workspace_id != $row.workspace_id { RETURN false; };
    RETURN ($row.metadata.source = 'wp1_mt013_embedded_model_load' AND $row.owner_role = 'handshake-embedded-default'
        AND $row.engine_kind IN ['llamacpp', 'candle'] AND $row.os_pid = NONE AND $row.metadata.in_process = true
        AND $row.metadata.os_pid_absent_reason = 'in_process_library_load_no_os_process'
        AND $row.metadata.model_id = <string>$row.process_uuid AND $row.metadata.identity_contract_violation = NONE
        AND $row.metadata.runtime_instance_schema_id = $row.owner_lease_schema_id
        AND $row.metadata.runtime_instance_id = <string>$row.owner_runtime_instance_id
        AND $row.metadata.runtime_host_scope_id = $row.owner_host_scope_id
        AND $row.metadata.runtime_lease_protocol = $row.owner_lease_protocol
        AND $row.metadata.runtime_lease_address = $row.owner_lease_address
        AND $row.metadata.runtime_lease_port = $row.owner_lease_port)
        OR ($row.engine_kind = 'genie_x' AND $row.owner_role = 'handshake-configured-model'
            AND $row.os_pid = NONE AND $row.metadata.runtime_binding = 'genie_x'
            AND $row.metadata.lifecycle_kind = 'in_process_genie_x_configured_adapter'
            AND $row.metadata.execution_model = 'on_demand_one_shot_no_residency_claim'
            AND $row.metadata.model_id = <string>$row.process_uuid)
        OR (type::is_string($row.metadata.model_id) AND string::trim($row.metadata.model_id) != ''
            AND $row.metadata.process_engine_kind = $row.engine_kind
            AND (($row.metadata.runtime_binding = 'llama_cpp' AND $row.engine_kind = 'llamacpp')
                OR ($row.metadata.runtime_binding = 'candle' AND $row.engine_kind = 'candle')));
};"#),
    ),
    (
        "DEFINE FUNCTION OVERWRITE fn::wp012_model_registry_process_receipt_read(",
        Inverse::Previous(r#"DEFINE FUNCTION OVERWRITE fn::wp012_model_registry_process_receipt_read($event: object) {
    IF $event.source_component != 'process_ledger' OR $event.aggregate_type != 'process_ownership'
        OR $event.event_version != 'hsk.process_ownership@1' OR $event.event_type NOT IN ['PROCESS_START', 'PROCESS_STOP']
        OR $event.event_id != record::id($event.id)
        OR $event.event_id != 'process-lifecycle-' + $event.aggregate_id + (IF $event.event_type = 'PROCESS_START' { '-start' } ELSE { '-stop' })
        OR $event.idempotency_key != 'process-lifecycle:' + $event.aggregate_id + (IF $event.event_type = 'PROCESS_START' { ':START' } ELSE { ':STOP' })
        OR $event.payload_hash != crypto::sha256(encoding::json::encode($event.payload)) { RETURN false; };
    LET $rows = SELECT * FROM type::record('kernel_process_lifecycle', $event.aggregate_id);
    IF array::len($rows) != 1 OR !fn::wp012_model_registry_process_read($rows[0]) { RETURN false; };
    LET $row = $rows[0];
    LET $owner = { runtime_instance_id: <string>$row.owner_runtime_instance_id, host_scope_id: $row.owner_host_scope_id,
        lease_schema_id: $row.owner_lease_schema_id, lease_protocol: $row.owner_lease_protocol,
        lease_address: $row.owner_lease_address, lease_port: $row.owner_lease_port };
    RETURN $row.event_ledger_event_id = $event.id AND $event.actor_kind = 'kernel_role' AND $event.actor_id = $row.owner_role
        AND $event.owner_account_id = $row.owner_account_id AND $event.actor_principal_id = $row.actor_principal_id
        AND $event.authenticated_session_id = $row.authenticated_session_id AND $event.access_space_id = $row.access_space_id
        AND $event.workspace_id = $row.workspace_id AND $event.payload.process_uuid = <string>$row.process_uuid
        AND $event.payload.model_artifact_sha256 = $row.model_artifact_sha256 AND $event.payload.runtime_owner = $owner
        AND $event.payload.engine_kind = $row.engine_kind AND $event.payload.owner_role = $row.owner_role
        AND type::is_string($event.payload.started_at) AND type::datetime($event.payload.started_at) = $row.started_at
        AND fn::wp012_model_registry_optional($event.payload.os_pid, $row.os_pid)
        AND fn::wp012_model_registry_optional($event.payload.parent_session_id, $row.parent_session_id)
        AND fn::wp012_model_registry_optional($event.payload.parent_process_id, IF $row.parent_process_id = NONE { NONE } ELSE { <string>$row.parent_process_id })
        AND fn::wp012_model_registry_optional($event.payload.sandbox_adapter_id, $row.sandbox_adapter_id)
        AND fn::wp012_model_registry_optional($event.payload.sandbox_internal_id, $row.sandbox_internal_id)
        AND fn::wp012_model_registry_optional($event.payload.owner_wp, $row.owner_wp)
        AND fn::wp012_model_registry_optional($event.payload.work_profile_id, $row.work_profile_id)
        AND $event.payload.metadata_jsonb = $row.metadata
        AND $event.kernel_task_run_id = (IF $row.parent_session_id = NONE { 'process-ledger' } ELSE { $row.parent_session_id })
        AND $event.session_run_id = $event.kernel_task_run_id
        AND IF $event.event_type = 'PROCESS_START' {
            $row.stopped_at = NONE AND $event.payload.event_kind = 'START'
        } ELSE {
            $row.stopped_at != NONE AND $event.payload.event_kind = 'STOP'
                AND type::is_string($event.payload.stopped_at) AND type::datetime($event.payload.stopped_at) = $row.stopped_at
                AND fn::wp012_model_registry_optional($event.payload.exit_code, $row.exit_code)
                AND fn::wp012_model_registry_optional($event.payload.stop_reason, $row.stop_reason)
        };
};"#),
    ),
    (
        "DEFINE TABLE OVERWRITE model_runtime_registry ",
        Inverse::Previous(r#"DEFINE TABLE OVERWRITE model_runtime_registry SCHEMAFULL PERMISSIONS
    FOR select WHERE fn::wp012_exact_loom_scope(owner_account_id, actor_principal_id, authenticated_session_id, access_space_id, record::id(workspace_id))
        AND fn::wp012_model_registry_registration_row($this)
        AND (fn::mt109_has_workspace_access(record::id(workspace_id), 'read', 'fs.read')
            OR ($wp012_original_action IN ['create', 'update'] AND $wp012_original_capability = 'fs.write'
                AND fn::wp012_model_registry_request(object::extend($this, { workspace_id: record::id(workspace_id) }), true)))
    FOR create WHERE $wp012_original_action = 'create' AND $wp012_original_capability = 'fs.write'
        AND fn::wp012_model_registry_request(object::extend($this, { workspace_id: record::id(workspace_id) }), true)
        AND selection_revision = 1 AND fn::wp012_model_registry_registration_row($this)
        AND selection_created_event_id.payload.base_model_tag = base_model_tag
        AND selection_created_event_id.payload.last_observed_by = last_observed_by
    FOR update WHERE fn::wp012_model_registry_request(object::extend($this, { workspace_id: record::id(workspace_id) }), true)
        AND ($wp012_original_action = 'create' OR ($wp012_original_action = 'update' AND $auth.principal_id.actor_kind = 'operator'))
        AND fn::wp012_model_registry_registration_row($this)
    FOR delete NONE;"#),
    ),
    (
        "DEFINE TABLE OVERWRITE model_runtime_active_selection ",
        Inverse::Previous(r#"DEFINE TABLE OVERWRITE model_runtime_active_selection SCHEMAFULL PERMISSIONS
    FOR select WHERE fn::wp012_model_registry_request(object::extend($this, { workspace_id: record::id(workspace_id) }), false)
        AND fn::wp012_model_registry_active_row($this)
    FOR create, update WHERE fn::wp012_model_registry_request(object::extend($this, { workspace_id: record::id(workspace_id) }), true)
        AND fn::wp012_model_registry_active_row($this)
    FOR delete NONE;"#),
    ),
    (
        "DEFINE EVENT OVERWRITE model_runtime_active_selection_transition_guard\nON TABLE model_runtime_active_selection\n",
        Inverse::Previous(r#"DEFINE EVENT OVERWRITE model_runtime_active_selection_transition_guard
ON TABLE model_runtime_active_selection
WHEN $event IN ['CREATE', 'UPDATE']
THEN {
    IF !fn::wp012_model_registry_active_row($after) { THROW 'MODEL_RUNTIME_ACTIVE_SELECTION_RECEIPT_INVALID'; };
    IF $event = 'CREATE' {
        IF $after.selection_revision != 1 { THROW 'MODEL_RUNTIME_ACTIVE_SELECTION_INITIAL_REVISION_INVALID'; };
    } ELSE {
        LET $receipt = $after.selection_updated_event_id;
        IF $before.id != $after.id OR $before.selection_id != $after.selection_id OR $before.schema_id != $after.schema_id
            OR $before.owner_account_id != $after.owner_account_id OR $before.actor_principal_id != $after.actor_principal_id
            OR $before.authenticated_session_id != $after.authenticated_session_id OR $before.access_space_id != $after.access_space_id
            OR $before.workspace_id != $after.workspace_id OR $before.purpose != $after.purpose OR $before.runtime_role != $after.runtime_role
            OR $before.lifecycle_state != 'active' OR $after.lifecycle_state != $before.lifecycle_state
            OR $after.selection_created_event_id != $before.selection_created_event_id
            OR $after.selection_created_at_utc != $before.selection_created_at_utc
            OR $after.selection_revision != $before.selection_revision + 1
            OR $after.artifact_sha256 = $before.artifact_sha256 OR $after.selection_updated_event_id = $before.selection_updated_event_id
            OR $receipt.payload.previous_selection_revision != $before.selection_revision
            OR $receipt.payload.previous_artifact_sha256 != $before.artifact_sha256
            OR $receipt.causation_id != record::id($before.selection_updated_event_id)
            OR $receipt.correlation_id != record::id($before.selection_created_event_id) {
            THROW 'MODEL_RUNTIME_ACTIVE_SELECTION_CAS_INVALID';
        };
    };
};"#),
    ),
    (
        "DEFINE FUNCTION OVERWRITE fn::wp012_engine_profile_row(",
        Inverse::Previous(r#"DEFINE FUNCTION OVERWRITE fn::wp012_engine_profile_row($row: object, $write: bool) {
    LET $event = $row.receipt_id;
    RETURN fn::wp012_engine_profile_current_owner($row.owner_account_id,
        $row.actor_principal_id, $row.access_space_id, record::id($row.workspace_id), false)
        AND $event != NONE AND $event.event_type = 'ENGINE_PROFILE_MUTATION_RECORDED'
        AND $event.source_component = 'engine_profiles'
        AND $event.aggregate_type = 'engine_profile_registry'
        AND $event.aggregate_id = record::id($row.id)
        AND $event.owner_account_id = $row.owner_account_id
        AND $event.actor_principal_id = $row.actor_principal_id
        AND $event.authenticated_session_id = $row.authenticated_session_id
        AND $event.access_space_id = $row.access_space_id
        AND $event.workspace_id = record::id($row.workspace_id)
        AND $event.payload.owner_account_id = $row.owner_account_id
        AND $event.payload.actor_principal_id = $row.actor_principal_id
        AND $event.payload.authenticated_session_id = $row.authenticated_session_id
        AND $event.payload.access_space_id = $row.access_space_id
        AND $event.payload.workspace_id = record::id($row.workspace_id)
        AND $event.payload.after = $row.data
        AND crypto::sha256(encoding::json::encode($event.payload)) = $event.payload_hash
        AND fn::wp012_engine_profile_ledger_read($event)
        AND IF $write {
            $row.authenticated_session_id = record::id($auth.id)
            AND $event.authority_session_id = $auth.id
            AND fn::mt109_ledger_access($event.authority_resource_id, $event.authority_session_id,
                $event.authority_capability_id, $event.authority_action)
            AND fn::mt109_has_workspace_access(record::id($row.workspace_id), 'update', 'fs.write')
        } ELSE {
            fn::mt109_has_workspace_access(record::id($row.workspace_id), 'read', 'fs.read')
        };
};"#),
    ),
];

// DX-172-FN-ISOLATED-VARS-01: the cloud module state table permission passes explicit binding parameters.
const CLOUD_MODEL_LANE_STATE_DECLARATIONS: &[(&str, Inverse)] = &[
    (
        "DEFINE TABLE OVERWRITE model_lane_cloud_schema_state ",
        Inverse::Previous(r#"DEFINE TABLE OVERWRITE model_lane_cloud_schema_state SCHEMAFULL PERMISSIONS FOR select WHERE record::id($this.id) = 'primary' AND schema_version = 'mt006-cloud-authority-v1' AND schema_revision = 1 AND apply_state = 'complete' AND fn::wp012_cloud_schema_access() FOR create, update, delete NONE;"#),
    ),
];
