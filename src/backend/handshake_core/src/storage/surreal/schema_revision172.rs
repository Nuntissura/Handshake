use super::*;

pub(super) const REVISION: i64 = 172;
const BASE_GENERATED: &str = "5c647c4ab548cea004d3004c1f270f23e7129e5d7a07dd7a2d17ca8e0d3ee176";
const PRODUCTION_GENERATED: &str = "ba1925d1a3bc8bf43d5b5943de2b53e477b8f5c5396eedfc133a1d6f53c6ce54";
const PRODUCTION_SOURCE: &str = "b60b63a0232018e8f4a69f7a9cec76a1c90d08f9027dbd134b74bb8364f17fa3";
const BASE_CATALOG: (&str, usize, usize, usize) =
    ("15145f740bae38e2aaf9ed479f2f6b40446c22c2d7050b197c9b45b4be2b0242", 316, 4049, 863);
const PRODUCTION_CATALOG: (&str, usize, usize, usize) =
    ("45ade0987cf96eeaf9ac88e2e8a6d09ca90ec9bba5d6a0e8f63c4d217e8c437d", 346, 4650, 943);

/// The three functions that revision 173 changes, each with its new text and the text of revision 172.
const CHANGED_FUNCTIONS: [(&str, (&str, &str)); 3] = [
    (MEMBER_PARENT_FUNCTION, MEMBER_PARENT_CHANGE),
    (DOCUMENT_DELETE_FUNCTION, DOCUMENT_DELETE_CHANGE),
    ("mt154_workspace_event", WORKSPACE_EVENT_CHANGE),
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
/// The index, the six fields and the function that revision 173 adds.
const ADDED: [&str; 8] = [
    "DEFINE INDEX OVERWRITE idx_knowledge_sources_rich_document ON TABLE knowledge_sources ",
    "DEFINE FIELD OVERWRITE atelier_refs ON TABLE loom_canvas_placements ",
    "DEFINE FUNCTION OVERWRITE fn::mt154_workflow_event(",
    "DEFINE FIELD OVERWRITE claim_generation ON TABLE kernel_micro_task_job ",
    "DEFINE FIELD OVERWRITE owner_account_id ON TABLE kernel_micro_task_job ",
    "DEFINE FIELD OVERWRITE actor_principal_id ON TABLE kernel_micro_task_job ",
    "DEFINE FIELD OVERWRITE access_space_id ON TABLE kernel_micro_task_job ",
    "DEFINE FIELD OVERWRITE workspace_id ON TABLE kernel_micro_task_job ",
];

fn added(header: &'static str) -> &'static str {
    let spans = canonical_upgrade_spans(SCHEMA, &[header]);
    let (&start, &end) = spans.first_key_value().expect("a declaration of revision 173");
    &SCHEMA[start..end]
}

/// What revision 173 changes: what is new first, then the functions that change, then the rows.
pub(super) fn upgrade_statements() -> String {
    ADDED.into_iter().map(added)
        .chain(CHANGED_FUNCTIONS.into_iter().map(|(name, _)| schema_function_definition(name)))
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
pub(super) fn previous_function(name: &str) -> String {
    let (_, (current, previous)) = CHANGED_FUNCTIONS.into_iter().find(|(changed, _)| *changed == name)
        .expect("a function that revision 173 changes");
    let function = schema_function_definition(name);
    assert_eq!(function.matches(current).count(), 1, "the text of revision 173 is there once");
    function.replacen(current, previous, 1)
}

#[cfg(test)]
pub(super) fn restore_shared_schema(source: String) -> String {
    let source = ADDED.into_iter().fold(source, |source, header| {
        source.replacen(&format!("{}\n\n", added(header)), "", 1)
    });
    CHANGED_FUNCTIONS.into_iter().fold(source, |source, (name, _)| {
        source.replacen(schema_function_definition(name), &previous_function(name), 1)
    })
}
