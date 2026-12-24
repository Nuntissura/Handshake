use super::*;

pub(super) const REVISION: i64 = 172;
const BASE_GENERATED: &str = "5c647c4ab548cea004d3004c1f270f23e7129e5d7a07dd7a2d17ca8e0d3ee176";
const PRODUCTION_GENERATED: &str = "ba1925d1a3bc8bf43d5b5943de2b53e477b8f5c5396eedfc133a1d6f53c6ce54";
const PRODUCTION_SOURCE: &str = "b60b63a0232018e8f4a69f7a9cec76a1c90d08f9027dbd134b74bb8364f17fa3";
const BASE_CATALOG: (&str, usize, usize, usize) =
    ("15145f740bae38e2aaf9ed479f2f6b40446c22c2d7050b197c9b45b4be2b0242", 316, 4049, 863);
const PRODUCTION_CATALOG: (&str, usize, usize, usize) =
    ("45ade0987cf96eeaf9ac88e2e8a6d09ca90ec9bba5d6a0e8f63c4d217e8c437d", 346, 4650, 943);

/// The two functions that revision 173 changes, each with the index that it now names.
const CHANGED_FUNCTIONS: [(&str, &str); 2] = [
    (MEMBER_PARENT_FUNCTION, " WITH INDEX protected_resources_external_unique"),
    (DOCUMENT_DELETE_FUNCTION, " WITH INDEX idx_knowledge_sources_rich_document"),
];
pub(super) const MEMBER_PARENT_FUNCTION: &str = "wp012_member_parent_metadata";
pub(super) const DOCUMENT_DELETE_FUNCTION: &str = "mt120_document_delete";
/// The index that revision 173 adds.
const ADDED_INDEX: &str =
    "DEFINE INDEX OVERWRITE idx_knowledge_sources_rich_document ON TABLE knowledge_sources ";

fn added_index() -> &'static str {
    let spans = canonical_upgrade_spans(SCHEMA, &[ADDED_INDEX]);
    let (&start, &end) = spans.first_key_value().expect("the index of revision 173");
    &SCHEMA[start..end]
}

/// What revision 173 changes: the new index first, then the functions.
pub(super) fn upgrade_statements() -> String {
    let mut statements = format!("{}\n", added_index());
    for (name, _) in CHANGED_FUNCTIONS {
        statements.push_str(schema_function_definition(name));
        statements.push('\n');
    }
    statements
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
    let (_, index_choice) = CHANGED_FUNCTIONS.into_iter().find(|(changed, _)| *changed == name)
        .expect("a function that revision 173 changes");
    let current = schema_function_definition(name);
    assert_eq!(current.matches(index_choice).count(), 1, "revision 173 names the index once");
    current.replacen(index_choice, "", 1)
}

#[cfg(test)]
pub(super) fn restore_shared_schema(source: String) -> String {
    let source = source.replacen(&format!("{}\n\n", added_index()), "", 1);
    CHANGED_FUNCTIONS.into_iter().fold(source, |source, (name, _)| {
        source.replacen(schema_function_definition(name), &previous_function(name), 1)
    })
}
